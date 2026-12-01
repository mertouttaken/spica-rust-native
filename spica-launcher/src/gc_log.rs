use crate::brain::BrainState;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const GC_POLL_INTERVAL: Duration = Duration::from_millis(500);
const MAX_LINES_PER_POLL: usize = 512;

/// Parsed JVM garbage collection pause or collection summary from `-Xlog:gc`.
#[derive(Debug, Clone, PartialEq)]
pub struct GcPauseEvent {
    pub uptime_secs: f64,
    pub pause_ms: f64,
    pub cause: String,
    pub heap_after_mb: Option<u64>,
    pub heap_max_mb: Option<u64>,
}

fn parse_size_to_mb(raw: &str) -> Option<u64> {
    let token = raw.split('(').next()?.trim();
    if token.len() < 2 {
        return None;
    }
    let (num_str, unit) = token.split_at(token.len() - 1);
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let mb = match unit {
        "B" => val / (1024.0 * 1024.0),
        "K" | "k" => val / 1024.0,
        "M" | "m" => val,
        "G" | "g" => val * 1024.0,
        _ => return None,
    };
    Some(mb.round() as u64)
}

fn parse_heap_transition(token: &str) -> Option<(Option<u64>, Option<u64>)> {
    let (_, right) = token.split_once("->")?;
    // G1GC format: "512M->128M(2048M)"
    // ZGC format:  "512M(25%)->256M(12%)"
    let after_mb = parse_size_to_mb(right)?;
    let max_mb = if let Some((_, paren_rest)) = right.split_once('(') {
        let inside = paren_rest.strip_suffix(')')?;
        if inside.ends_with('%') {
            None
        } else {
            parse_size_to_mb(inside)
        }
    } else {
        None
    };
    Some((Some(after_mb), max_mb))
}

fn parse_uptime_secs(prefix: &str) -> f64 {
    // Supports "[12.345s][info][gc]" or "[2026-...][12.345s][info][gc]"
    for segment in prefix.split(']') {
        let trimmed = segment.trim().trim_start_matches('[');
        if let Some(secs_str) = trimmed.strip_suffix('s') {
            if let Ok(val) = secs_str.replace(',', ".").parse::<f64>() {
                if val.is_finite() && val >= 0.0 {
                    return val;
                }
            }
        }
    }
    0.0
}

fn extract_cause(body_between_id_and_metrics: &str) -> String {
    let trimmed = body_between_id_and_metrics.trim();
    if trimmed.is_empty() {
        return "GC Pause".to_string();
    }
    // Keep concise cause label (up to 48 chars)
    if trimmed.len() <= 48 {
        trimmed.to_string()
    } else {
        format!("{}...", &trimmed[..45])
    }
}

/// Parses a single OpenJDK Unified Logging `-Xlog:gc` line into a `GcPauseEvent`.
///
/// Supports both G1GC (`Pause Young`, `Pause Remark`, `Pause Cleanup`, `Pause Full`) and
/// Generational ZGC (`Pause Mark Start/End`, `Pause Relocate Start`, `Minor/Major Collection`)
/// while ignoring non-pause concurrent cycle summaries (e.g. `Concurrent Mark Cycle`).
pub fn parse_gc_log_line(line: &str) -> Option<GcPauseEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Must contain a GC event identifier like "GC(14) "
    let gc_pos = trimmed.find("GC(")?;
    let prefix = &trimmed[..gc_pos];
    let after_gc = &trimmed[gc_pos..];
    let close_paren = after_gc.find(") ")?;
    let body = after_gc[close_paren + 2..].trim();

    // Skip concurrent background cycles — those are NOT stop-the-world pauses
    if body.starts_with("Concurrent ") || body.contains("Concurrent Mark Cycle") {
        return None;
    }

    // Must be a pause or ZGC collection summary ending with "<number>ms"
    let last_token = body.split_whitespace().last()?;
    let ms_raw = last_token.strip_suffix("ms")?;
    let pause_ms: f64 = ms_raw.replace(',', ".").parse().ok()?;
    if !pause_ms.is_finite() || pause_ms < 0.0 {
        return None;
    }

    let is_pause_or_collection = body.contains("Pause ")
        || body.contains("Minor Collection")
        || body.contains("Major Collection")
        || body.contains("Garbage Collection");
    if !is_pause_or_collection {
        return None;
    }

    let body_without_ms = body[..body.len().saturating_sub(last_token.len())].trim_end();
    let mut heap_after_mb = None;
    let mut heap_max_mb = None;
    let mut cause_end = body_without_ms.len();

    if let Some(last_before_ms) = body_without_ms.split_whitespace().last() {
        if let Some((after, max)) = parse_heap_transition(last_before_ms) {
            heap_after_mb = after;
            heap_max_mb = max;
            cause_end = body_without_ms
                .len()
                .saturating_sub(last_before_ms.len());
        }
    }

    let cause = extract_cause(&body_without_ms[..cause_end]);
    let uptime_secs = parse_uptime_secs(prefix);

    Some(GcPauseEvent {
        uptime_secs,
        pause_ms,
        cause,
        heap_after_mb,
        heap_max_mb,
    })
}

/// Spawns a lightweight background watcher that tails `logs/spica-gc.log` without any Bukkit
/// plugin, feeding live JVM GC pause timings (and optional heap usage) into `BrainState`.
pub fn spawn_gc_log_watcher(
    log_path: PathBuf,
    brain: Arc<Mutex<BrainState>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut offset: u64 = 0;
        let mut ticker = tokio::time::interval(GC_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    let path_clone = log_path.clone();
                    let cur_offset = offset;
                    let read_res = tokio::task::spawn_blocking(move || {
                        read_new_gc_events(&path_clone, cur_offset)
                    })
                    .await;

                    if let Ok((new_offset, events)) = read_res {
                        offset = new_offset;
                        if !events.is_empty() {
                            match brain.lock() {
                                Ok(mut guard) => {
                                    for ev in &events {
                                        guard.record_gc_pause(ev);
                                    }
                                }
                                Err(poisoned) => {
                                    let mut guard = poisoned.into_inner();
                                    for ev in &events {
                                        guard.record_gc_pause(ev);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

fn read_new_gc_events(path: &PathBuf, mut offset: u64) -> (u64, Vec<GcPauseEvent>) {
    let Ok(file) = File::open(path) else {
        return (0, Vec::new());
    };
    let Ok(meta) = file.metadata() else {
        return (offset, Vec::new());
    };
    let file_len = meta.len();
    if file_len < offset {
        // Log rotated or truncated on Purpur restart
        offset = 0;
    }
    if file_len == offset {
        return (offset, Vec::new());
    }

    let mut reader = BufReader::new(file);
    if reader.seek(SeekFrom::Start(offset)).is_err() {
        return (offset, Vec::new());
    }

    let mut events = Vec::new();
    let mut line = String::new();
    for _ in 0..MAX_LINES_PER_POLL {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => {
                // Only advance past complete lines so partial writes are re-read cleanly
                if !line.ends_with('\n') {
                    break;
                }
                offset += n as u64;
                if let Some(ev) = parse_gc_log_line(&line) {
                    events.push(ev);
                }
            }
            Err(_) => break,
        }
    }

    (offset, events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_g1gc_young_full_and_remark_pauses() {
        let young = "[12.345s][info][gc] GC(14) Pause Young (Normal) (G1 Evacuation Pause) 512M->128M(2048M) 8.421ms";
        let ev = parse_gc_log_line(young).expect("should parse G1 young pause");
        assert!((ev.uptime_secs - 12.345).abs() < 1e-6);
        assert!((ev.pause_ms - 8.421).abs() < 1e-6);
        assert_eq!(ev.heap_after_mb, Some(128));
        assert_eq!(ev.heap_max_mb, Some(2048));
        assert!(ev.cause.starts_with("Pause Young"));

        let full = "[45.102s][info][gc] GC(15) Pause Full (System.gc()) 1024M->256M(2048M) 142.500ms";
        let ev_full = parse_gc_log_line(full).expect("should parse G1 full pause");
        assert!((ev_full.pause_ms - 142.5).abs() < 1e-6);
        assert_eq!(ev_full.heap_after_mb, Some(256));
        assert_eq!(ev_full.heap_max_mb, Some(2048));

        let remark = "[20.001s][info][gc] GC(16) Pause Remark 410M->395M(2048M) 3.120ms";
        let ev_remark = parse_gc_log_line(remark).expect("should parse G1 remark pause");
        assert!((ev_remark.pause_ms - 3.12).abs() < 1e-6);
    }

    #[test]
    fn parses_zgc_pauses_and_skips_concurrent_cycles() {
        let z_pause = "[15.202s][info][gc] GC(5) Pause Mark Start 0.042ms";
        let ev = parse_gc_log_line(z_pause).expect("should parse ZGC mark pause");
        assert!((ev.pause_ms - 0.042).abs() < 1e-6);
        assert_eq!(ev.heap_after_mb, None);

        let z_major = "[15.200s][info][gc] GC(5) Major Collection (Warmup) 512M(25%)->256M(12%) 12.345ms";
        let ev_m = parse_gc_log_line(z_major).expect("should parse ZGC major collection");
        assert!((ev_m.pause_ms - 12.345).abs() < 1e-6);
        assert_eq!(ev_m.heap_after_mb, Some(256));
        assert_eq!(ev_m.heap_max_mb, None);

        let concurrent = "[18.000s][info][gc] GC(9) Concurrent Mark Cycle 48.200ms";
        assert!(parse_gc_log_line(concurrent).is_none());

        let banner = "[0.012s][info][gc] Using G1";
        assert!(parse_gc_log_line(banner).is_none());
    }

    #[test]
    fn read_new_gc_events_handles_append_and_truncation() {
        let dir = std::env::temp_dir().join(format!("spica-gc-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spica-gc.log");

        std::fs::write(
            &path,
            "[1.000s][info][gc] GC(0) Pause Young (Normal) 200M->80M(2048M) 5.500ms\n",
        )
        .unwrap();

        let (off1, ev1) = read_new_gc_events(&path, 0);
        assert_eq!(ev1.len(), 1);
        assert!((ev1[0].pause_ms - 5.5).abs() < 1e-6);

        // Append a second pause -> reads only the newly appended line
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(
                f,
                "[2.000s][info][gc] GC(1) Pause Young (Normal) 300M->90M(2048M) 6.250ms"
            )
            .unwrap();
        }
        let (off2, ev2) = read_new_gc_events(&path, off1);
        assert!(off2 > off1);
        assert_eq!(ev2.len(), 1);
        assert!((ev2[0].pause_ms - 6.25).abs() < 1e-6);

        // No new bytes -> empty
        let (off2_same, ev2_same) = read_new_gc_events(&path, off2);
        assert_eq!(off2_same, off2);
        assert!(ev2_same.is_empty());

        // Truncate on server restart (shorter than off2) -> resets offset and reads new entry
        std::fs::write(
            &path,
            "[0.500s][info][gc] GC(0) Pause Young (Normal) 120M->40M(2048M) 2.100ms\n",
        )
        .unwrap();
        let (off3, ev3) = read_new_gc_events(&path, off2);
        assert!(off3 > 0 && off3 < off2);
        assert_eq!(ev3.len(), 1);
        assert!((ev3[0].pause_ms - 2.1).abs() < 1e-6);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
