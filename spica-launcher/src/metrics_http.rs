use crate::brain::{BrainSnapshot, BrainState, GcPauseSample, TelemetrySample};
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::Serialize;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;

const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HTTP_REQ_BYTES: usize = 4096;
const MAX_CONCURRENT_HTTP_CONNS: usize = 32;
const CACHE_REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const DASHBOARD_HTML: &str = include_str!("dashboard.html");

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoryResponse<'a> {
    snapshot: &'a BrainSnapshot,
    history: &'a [TelemetrySample],
    gc_history: &'a [GcPauseSample],
}

/// Pre-rendered immutable HTTP response payloads shared lock-free across all HTTP connections.
struct CachedHttpPayloads {
    status_json: String,
    history_json: String,
    prometheus_text: String,
}

/// Pre-compressed static dashboard assets computed once at metrics server startup.
struct DashboardAssets {
    etag: String,
    gzip_bytes: Vec<u8>,
}

impl DashboardAssets {
    fn build() -> Self {
        // Deterministic 64-bit FNV-1a ETag for DASHBOARD_HTML
        let mut hash: u64 = 0xcbf29ce484222325;
        for &b in DASHBOARD_HTML.as_bytes() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let etag = format!("\"spica-dash-{:016x}\"", hash);

        let mut encoder = GzEncoder::new(Vec::with_capacity(DASHBOARD_HTML.len() / 3), Compression::fast());
        let gzip_bytes = if encoder.write_all(DASHBOARD_HTML.as_bytes()).is_ok() {
            encoder.finish().unwrap_or_default()
        } else {
            Vec::new()
        };

        Self { etag, gzip_bytes }
    }
}

fn build_cached_payloads(brain: &Arc<Mutex<BrainState>>) -> CachedHttpPayloads {
    let (snapshot, history, gc_history) = match brain.lock() {
        Ok(guard) => (
            guard.snapshot(),
            guard.history_snapshot(),
            guard.gc_history_snapshot(),
        ),
        Err(poisoned) => {
            let guard = poisoned.into_inner();
            (
                guard.snapshot(),
                guard.history_snapshot(),
                guard.gc_history_snapshot(),
            )
        }
    };
    let status_json = serde_json::to_string_pretty(&snapshot)
        .unwrap_or_else(|_| "{\"error\":\"serialization_failed\"}".to_string());
    let history_json = render_history_json_with_gc(&snapshot, &history, &gc_history);
    let prometheus_text = render_prometheus_metrics(&snapshot);
    CachedHttpPayloads {
        status_json,
        history_json,
        prometheus_text,
    }
}

/// Binds the lightweight HTTP/1.1 metrics & status server on `127.0.0.1:<port>`.
pub async fn start_metrics_server(
    port: u16,
    brain: Arc<Mutex<BrainState>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<JoinHandle<()>, String> {
    let addr = format!("127.0.0.1:{}", port);
    let listener = TcpListener::bind(&addr).await.map_err(|e| {
        format!(
            "HATA: Metrik HTTP sunucusu '{}' adresine baglanamadi: {}",
            addr, e
        )
    })?;

    let conn_limiter = Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP_CONNS));
    let dashboard_assets = Arc::new(DashboardAssets::build());
    let initial_payloads = Arc::new(build_cached_payloads(&brain));
    let (cache_tx, cache_rx) = watch::channel(initial_payloads);

    // Single lightweight background refresher: HTTP handlers never contend on BrainState mutex.
    let refresher_brain = Arc::clone(&brain);
    let mut refresher_shutdown = shutdown_rx.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(CACHE_REFRESH_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = refresher_shutdown.changed() => {
                    if *refresher_shutdown.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    let next = Arc::new(build_cached_payloads(&refresher_brain));
                    cache_tx.send_replace(next);
                }
            }
        }
    });

    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _peer)) => {
                            let Ok(permit) = Arc::clone(&conn_limiter).try_acquire_owned() else {
                                drop(stream);
                                continue;
                            };
                            let rx = cache_rx.clone();
                            let assets = Arc::clone(&dashboard_assets);
                            tokio::spawn(async move {
                                let _permit = permit;
                                handle_http_connection(stream, rx, assets).await;
                            });
                        }
                        Err(err) => {
                            eprintln!("[SpicaMetrics HTTP] Baglanti kabul hatasi: {}", err);
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            }
        }
    });

    Ok(handle)
}

fn parse_request_headers(req_text: &str) -> (bool, Option<&str>) {
    let mut accepts_gzip = false;
    let mut if_none_match = None;
    for line in req_text.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            let val = val.trim();
            if name.eq_ignore_ascii_case("accept-encoding") {
                if val
                    .split(',')
                    .any(|enc| enc.trim().split(';').next().unwrap_or("").eq_ignore_ascii_case("gzip"))
                {
                    accepts_gzip = true;
                }
            } else if name.eq_ignore_ascii_case("if-none-match") {
                if_none_match = Some(val);
            }
        }
    }
    (accepts_gzip, if_none_match)
}

async fn handle_http_connection(
    mut stream: TcpStream,
    cache_rx: watch::Receiver<Arc<CachedHttpPayloads>>,
    dashboard_assets: Arc<DashboardAssets>,
) {
    // Y8: Loop until full HTTP headers (\r\n\r\n) arrive within MAX_HTTP_REQ_BYTES & HTTP_READ_TIMEOUT
    let mut req_buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    let read_res = tokio::time::timeout(HTTP_READ_TIMEOUT, async {
        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            if req_buf.len() + n > MAX_HTTP_REQ_BYTES {
                return Err(tokio::io::Error::new(
                    tokio::io::ErrorKind::InvalidData,
                    "request_too_large",
                ));
            }
            req_buf.extend_from_slice(&chunk[..n]);
            if req_buf.windows(4).any(|w| w == b"\r\n\r\n")
                || req_buf.windows(2).any(|w| w == b"\n\n")
            {
                break;
            }
        }
        Ok::<(), tokio::io::Error>(())
    })
    .await;

    match read_res {
        Ok(Ok(())) if !req_buf.is_empty() => {}
        Ok(Err(ref e)) if e.kind() == tokio::io::ErrorKind::InvalidData => {
            let _ = write_http_response(
                &mut stream,
                "413 Payload Too Large",
                "text/plain; charset=utf-8",
                b"HTTP request header exceeds 4096 bytes.\n",
                false,
                None,
                None,
            )
            .await;
            return;
        }
        _ => return,
    }

    let req_text = String::from_utf8_lossy(&req_buf);
    let request_line = req_text.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");
    if method.is_empty() || raw_target.is_empty() {
        let _ = write_http_response(
            &mut stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            b"Malformed HTTP request line.\n",
            false,
            None,
            None,
        )
        .await;
        return;
    }
    let path = raw_target.split('?').next().unwrap_or("/");

    if method != "GET" && method != "HEAD" {
        let _ = write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            b"Only GET is supported.\n",
            false,
            None,
            None,
        )
        .await;
        return;
    }

    let head_only = method == "HEAD";
    let (accepts_gzip, if_none_match) = parse_request_headers(&req_text);

    match path {
        "/" | "/dashboard" => {
            if if_none_match.is_some_and(|tag| tag == dashboard_assets.etag || tag == "*") {
                let _ = write_not_modified(&mut stream, &dashboard_assets.etag).await;
                return;
            }
            if accepts_gzip && !dashboard_assets.gzip_bytes.is_empty() {
                let _ = write_http_response(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    &dashboard_assets.gzip_bytes,
                    head_only,
                    Some("gzip"),
                    Some(&dashboard_assets.etag),
                )
                .await;
            } else {
                let _ = write_http_response(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    DASHBOARD_HTML.as_bytes(),
                    head_only,
                    None,
                    Some(&dashboard_assets.etag),
                )
                .await;
            }
        }
        "/history" => {
            let cached = Arc::clone(&*cache_rx.borrow());
            let _ = write_http_response(
                &mut stream,
                "200 OK",
                "application/json",
                cached.history_json.as_bytes(),
                head_only,
                None,
                None,
            )
            .await;
        }
        "/status" => {
            let cached = Arc::clone(&*cache_rx.borrow());
            let _ = write_http_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                cached.status_json.as_bytes(),
                head_only,
                None,
                None,
            )
            .await;
        }
        "/metrics" => {
            let cached = Arc::clone(&*cache_rx.borrow());
            let _ = write_http_response(
                &mut stream,
                "200 OK",
                "text/plain; version=0.0.4; charset=utf-8",
                cached.prometheus_text.as_bytes(),
                head_only,
                None,
                None,
            )
            .await;
        }
        _ => {
            let _ = write_http_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                b"Spica Launcher Metrics HTTP\nEndpoints:\n  GET /\n  GET /dashboard\n  GET /history\n  GET /status\n  GET /metrics\n",
                head_only,
                None,
                None,
            )
            .await;
        }
    }
}

async fn write_not_modified(stream: &mut TcpStream, etag: &str) -> tokio::io::Result<()> {
    let header = format!(
        "HTTP/1.1 304 Not Modified\r\n\
         ETag: {}\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n\
         \r\n",
        etag
    );
    match tokio::time::timeout(HTTP_WRITE_TIMEOUT, async {
        stream.write_all(header.as_bytes()).await?;
        stream.flush().await
    })
    .await
    {
        Ok(res) => res,
        Err(_) => Err(tokio::io::Error::new(
            tokio::io::ErrorKind::TimedOut,
            "HTTP write timeout",
        )),
    }
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
    content_encoding: Option<&str>,
    etag: Option<&str>,
) -> tokio::io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n",
        status,
        content_type,
        body.len()
    );
    if let Some(enc) = content_encoding {
        header.push_str("Content-Encoding: ");
        header.push_str(enc);
        header.push_str("\r\nVary: Accept-Encoding\r\n");
    }
    if let Some(tag) = etag {
        header.push_str("ETag: ");
        header.push_str(tag);
        header.push_str("\r\nCache-Control: no-cache\r\n");
    } else {
        header.push_str("Cache-Control: no-store\r\n");
    }
    header.push_str("Connection: close\r\n\r\n");
    match tokio::time::timeout(HTTP_WRITE_TIMEOUT, async {
        stream.write_all(header.as_bytes()).await?;
        if !head_only {
            stream.write_all(body).await?;
        }
        stream.flush().await
    })
    .await
    {
        Ok(res) => res,
        Err(_) => Err(tokio::io::Error::new(
            tokio::io::ErrorKind::TimedOut,
            "HTTP write timeout",
        )),
    }
}

/// Serializes the combined live `BrainSnapshot` and 120-second `TelemetrySample` history for `/history`.
pub fn render_history_json(snapshot: &BrainSnapshot, history: &[TelemetrySample]) -> String {
    render_history_json_with_gc(snapshot, history, &[])
}

/// Serializes `/history` including live JVM `-Xlog:gc` pause samples.
pub fn render_history_json_with_gc(
    snapshot: &BrainSnapshot,
    history: &[TelemetrySample],
    gc_history: &[GcPauseSample],
) -> String {
    let payload = HistoryResponse {
        snapshot,
        history,
        gc_history,
    };
    serde_json::to_string(&payload)
        .unwrap_or_else(|_| "{\"error\":\"serialization_failed\"}".to_string())
}

/// Formats `BrainSnapshot` into standard Prometheus exposition format.
pub fn render_prometheus_metrics(s: &BrainSnapshot) -> String {
    let connected_val = if s.connected { 1 } else { 0 };
    format!(
        "# HELP spica_mspt Latest raw Purpur tick duration in milliseconds.\n\
         # TYPE spica_mspt gauge\n\
         spica_mspt {:.2}\n\
         # HELP spica_ewma_mspt Exponentially weighted moving average MSPT computed by Rust Brain.\n\
         # TYPE spica_ewma_mspt gauge\n\
         spica_ewma_mspt {:.2}\n\
         # HELP spica_tps Latest server ticks per second.\n\
         # TYPE spica_tps gauge\n\
         spica_tps {:.2}\n\
         # HELP spica_entities Total active entities reported by Purpur.\n\
         # TYPE spica_entities gauge\n\
         spica_entities {}\n\
         # HELP spica_hibernated_mobs Total hibernated mobs managed by SpicaRustNative.\n\
         # TYPE spica_hibernated_mobs gauge\n\
         spica_hibernated_mobs {}\n\
         # HELP spica_farm_throttled_mobs Total dense farm mobs currently throttled by Rust Farm Governor.\n\
         # TYPE spica_farm_throttled_mobs gauge\n\
         spica_farm_throttled_mobs {}\n\
         # HELP spica_villagers_throttled Total trading-hall/crowded villagers currently throttled by Rust Farm Governor.\n\
         # TYPE spica_villagers_throttled gauge\n\
         spica_villagers_throttled {}\n\
         # HELP spica_players Online player count.\n\
         # TYPE spica_players gauge\n\
         spica_players {}\n\
         # HELP spica_brain_state Adaptive Brain governor severity (0=GREEN, 1=YELLOW, 2=ORANGE, 3=RED, 4=EMERGENCY).\n\
         # TYPE spica_brain_state gauge\n\
         spica_brain_state {}\n\
         # HELP spica_host_cpu_percent Host global CPU usage percentage.\n\
         # TYPE spica_host_cpu_percent gauge\n\
         spica_host_cpu_percent {:.2}\n\
         # HELP spica_heap_used_mb JVM heap memory currently used in megabytes.\n\
         # TYPE spica_heap_used_mb gauge\n\
         spica_heap_used_mb {}\n\
         # HELP spica_heap_max_mb JVM maximum heap memory in megabytes.\n\
         # TYPE spica_heap_max_mb gauge\n\
         spica_heap_max_mb {}\n\
         # HELP spica_loaded_chunks Total loaded chunks reported by Purpur.\n\
         # TYPE spica_loaded_chunks gauge\n\
         spica_loaded_chunks {}\n\
         # HELP spica_host_ram_used_mb Host physical RAM used in megabytes.\n\
         # TYPE spica_host_ram_used_mb gauge\n\
         spica_host_ram_used_mb {}\n\
         # HELP spica_host_ram_total_mb Host total physical RAM in megabytes.\n\
         # TYPE spica_host_ram_total_mb gauge\n\
         spica_host_ram_total_mb {}\n\
         # HELP spica_ipc_connected Whether Purpur BrainIpcClient is currently connected (1 or 0).\n\
         # TYPE spica_ipc_connected gauge\n\
         spica_ipc_connected {}\n\
         # HELP spica_uptime_seconds Launcher daemon uptime in seconds.\n\
         # TYPE spica_uptime_seconds gauge\n\
         spica_uptime_seconds {}\n\
         # HELP spica_elytra_clamps_total Cumulative Elytra speed clamps enforced by Surge Guard.\n\
         # TYPE spica_elytra_clamps_total counter\n\
         spica_elytra_clamps_total {}\n\
         # HELP spica_explosion_items_merged_total Cumulative dropped items pre-merged by Explosion Guard.\n\
         # TYPE spica_explosion_items_merged_total counter\n\
         spica_explosion_items_merged_total {}\n\
         # HELP spica_tracked_pairs_hidden Total player-mob tracking pairs currently culled by Rust Mob Tracking Optimizer.\n\
         # TYPE spica_tracked_pairs_hidden gauge\n\
         spica_tracked_pairs_hidden {}\n\
         # HELP spica_tracking_transitions_per_sec Mob visibility hide/show delta transitions per second.\n\
         # TYPE spica_tracking_transitions_per_sec gauge\n\
         spica_tracking_transitions_per_sec {}\n\
         # HELP spica_redstone_chunks_throttled Total chunks currently throttled by Rust Redstone & Hopper Governor.\n\
         # TYPE spica_redstone_chunks_throttled gauge\n\
         spica_redstone_chunks_throttled {}\n\
         # HELP spica_redstone_ops_blocked_total Cumulative redstone & hopper operations blocked by Rust Redstone Governor.\n\
         # TYPE spica_redstone_ops_blocked_total counter\n\
         spica_redstone_ops_blocked_total {}\n\
         # HELP spica_backups_completed_total Cumulative world backups completed by Rust Backup Engine.\n\
         # TYPE spica_backups_completed_total counter\n\
         spica_backups_completed_total {}\n\
         # HELP spica_last_backup_duration_ms Duration of the most recent Rust world backup in milliseconds.\n\
         # TYPE spica_last_backup_duration_ms gauge\n\
         spica_last_backup_duration_ms {}\n\
         # HELP spica_last_backup_size_mb Compressed size of the most recent Rust world backup in megabytes.\n\
         # TYPE spica_last_backup_size_mb gauge\n\
         spica_last_backup_size_mb {:.2}\n\
         # HELP spica_gc_pauses_total Cumulative JVM GC pauses observed from -Xlog:gc.\n\
         # TYPE spica_gc_pauses_total counter\n\
         spica_gc_pauses_total {}\n\
         # HELP spica_gc_last_pause_ms Duration of the most recent JVM GC pause in milliseconds.\n\
         # TYPE spica_gc_last_pause_ms gauge\n\
         spica_gc_last_pause_ms {:.2}\n\
         # HELP spica_gc_p95_pause_ms Rolling p95 JVM GC pause duration in milliseconds.\n\
         # TYPE spica_gc_p95_pause_ms gauge\n\
         spica_gc_p95_pause_ms {:.2}\n\
         # HELP spica_gc_max_pause_ms Maximum JVM GC pause observed in milliseconds.\n\
         # TYPE spica_gc_max_pause_ms gauge\n\
         spica_gc_max_pause_ms {:.2}\n\
         # HELP spica_gc_pause_time_ms_total Cumulative JVM GC pause time in milliseconds.\n\
         # TYPE spica_gc_pause_time_ms_total counter\n\
         spica_gc_pause_time_ms_total {:.2}\n",
        s.mspt,
        s.ewma_mspt,
        s.tps,
        s.entities,
        s.hibernated,
        s.farm_throttled,
        s.villagers_throttled,
        s.players,
        s.state_code,
        s.host_cpu_pct,
        s.heap_used_mb,
        s.heap_max_mb,
        s.loaded_chunks,
        s.host_ram_used_mb,
        s.host_ram_total_mb,
        connected_val,
        s.uptime_secs,
        s.elytra_clamps,
        s.explosion_items_merged,
        s.tracked_pairs_hidden,
        s.tracking_transitions_per_sec,
        s.redstone_chunks_throttled,
        s.redstone_ops_blocked,
        s.backups_completed,
        s.last_backup_duration_ms,
        s.last_backup_size_mb,
        s.gc_pause_count,
        s.gc_last_pause_ms,
        s.gc_p95_pause_ms,
        s.gc_max_pause_ms,
        s.gc_total_pause_ms,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brain::{BrainState, TelemetryPayload};
    use crate::config::BrainConfig;

    #[test]
    fn prometheus_output_contains_all_required_metrics() {
        let mut brain = BrainState::new(BrainConfig::default(), 4096, 16384);
        brain.update_host_metrics(37.5, 6000, 16384);
        brain.ingest_telemetry(&TelemetryPayload {
            mspt: 21.4,
            tps: 20.0,
            entities: 310,
            hibernated: 85,
            farm_throttled: 42,
            villagers_throttled: 18,
            elytra_clamps: 7,
            explosion_items_merged: 315,
            tracked_pairs_hidden: 1240,
            tracking_transitions_per_sec: 64,
            redstone_chunks_throttled: 9,
            redstone_ops_blocked: 15420,
            players: 12,
            loaded_chunks: 1200,
            heap_used_mb: 2048,
            heap_max_mb: 8192,
        });
        brain.record_backup(420, 12 * 1024 * 1024);
        let text = render_prometheus_metrics(&brain.snapshot());
        for metric in [
            "spica_mspt ",
            "spica_ewma_mspt ",
            "spica_tps ",
            "spica_entities ",
            "spica_hibernated_mobs ",
            "spica_farm_throttled_mobs 42",
            "spica_villagers_throttled 18",
            "spica_players ",
            "spica_brain_state ",
            "spica_host_cpu_percent ",
            "spica_heap_used_mb ",
            "# TYPE spica_elytra_clamps_total counter",
            "spica_elytra_clamps_total 7",
            "# TYPE spica_explosion_items_merged_total counter",
            "spica_explosion_items_merged_total 315",
            "# TYPE spica_tracked_pairs_hidden gauge",
            "spica_tracked_pairs_hidden 1240",
            "# TYPE spica_tracking_transitions_per_sec gauge",
            "spica_tracking_transitions_per_sec 64",
            "# TYPE spica_redstone_chunks_throttled gauge",
            "spica_redstone_chunks_throttled 9",
            "# TYPE spica_redstone_ops_blocked_total counter",
            "spica_redstone_ops_blocked_total 15420",
            "# TYPE spica_backups_completed_total counter",
            "spica_backups_completed_total 1",
            "# TYPE spica_last_backup_duration_ms gauge",
            "spica_last_backup_duration_ms 420",
            "# TYPE spica_last_backup_size_mb gauge",
            "spica_last_backup_size_mb 12.00",
        ] {
            assert!(text.contains(metric), "Missing metric: {}", metric);
        }
    }

    #[test]
    fn embedded_dashboard_contains_brand_and_history_endpoint() {
        assert!(
            DASHBOARD_HTML.contains("SpicaRustNative"),
            "Dashboard HTML must contain SpicaRustNative branding"
        );
        assert!(
            DASHBOARD_HTML.contains("/history"),
            "Dashboard HTML must poll /history endpoint"
        );
    }

    #[test]
    fn render_history_json_contains_snapshot_and_history_keys() {
        let mut brain = BrainState::new(BrainConfig::default(), 4096, 16384);
        brain.update_host_metrics(22.5, 5000, 16384);
        brain.ingest_telemetry(&TelemetryPayload {
            mspt: 19.2,
            tps: 20.0,
            entities: 250,
            hibernated: 60,
            farm_throttled: 12,
            villagers_throttled: 6,
            elytra_clamps: 3,
            explosion_items_merged: 95,
            tracked_pairs_hidden: 860,
            tracking_transitions_per_sec: 42,
            redstone_chunks_throttled: 5,
            redstone_ops_blocked: 8420,
            players: 8,
            loaded_chunks: 900,
            heap_used_mb: 1800,
            heap_max_mb: 8192,
        });

        let snap = brain.snapshot();
        let history = brain.history_snapshot();
        let json_str = render_history_json(&snap, &history);
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("render_history_json must produce valid JSON");

        assert!(parsed.get("snapshot").is_some(), "Missing snapshot key");
        assert!(parsed.get("history").is_some(), "Missing history key");
        assert_eq!(parsed["snapshot"]["entities"], 250);
        assert_eq!(parsed["snapshot"]["farmThrottled"], 12);
        assert_eq!(parsed["snapshot"]["elytraClamps"], 3);
        assert_eq!(parsed["snapshot"]["explosionItemsMerged"], 95);
        assert_eq!(parsed["snapshot"]["trackedPairsHidden"], 860);
        assert_eq!(parsed["snapshot"]["trackingTransitionsPerSec"], 42);
        assert_eq!(parsed["snapshot"]["redstoneChunksThrottled"], 5);
        assert_eq!(parsed["snapshot"]["redstoneOpsBlocked"], 8420);
        let hist_arr = parsed["history"]
            .as_array()
            .expect("history must be a JSON array");
        assert_eq!(hist_arr.len(), 1);
        assert_eq!(hist_arr[0]["entities"], 250);
        assert_eq!(hist_arr[0]["farmThrottled"], 12);
        assert_eq!(hist_arr[0]["villagersThrottled"], 6);
        assert!(parsed.get("gcHistory").is_some(), "Missing gcHistory key");
    }

    #[test]
    fn dashboard_assets_builds_valid_etag_and_smaller_gzip() {
        let assets = DashboardAssets::build();
        assert!(assets.etag.starts_with("\"spica-dash-"));
        assert!(!assets.gzip_bytes.is_empty());
        assert!(
            assets.gzip_bytes.len() < DASHBOARD_HTML.len(),
            "Pre-compressed gzip dashboard should be smaller than raw HTML"
        );
    }

    #[test]
    fn gc_pause_metrics_appear_in_prometheus_and_pluginless_heap() {
        let mut brain = BrainState::new(BrainConfig::default(), 4096, 16384);
        brain.record_gc_pause(&crate::gc_log::GcPauseEvent {
            uptime_secs: 10.5,
            pause_ms: 12.4,
            cause: "Pause Young".to_string(),
            heap_after_mb: Some(720),
            heap_max_mb: Some(4096),
        });
        brain.record_gc_pause(&crate::gc_log::GcPauseEvent {
            uptime_secs: 20.5,
            pause_ms: 54.8,
            cause: "Pause Full".to_string(),
            heap_after_mb: Some(512),
            heap_max_mb: Some(4096),
        });
        let snap = brain.snapshot();
        assert_eq!(snap.heap_used_mb, 512);
        assert_eq!(snap.heap_max_mb, 4096);
        assert_eq!(snap.gc_pause_count, 2);
        assert!((snap.gc_max_pause_ms - 54.8).abs() < 1e-6);

        let prom = render_prometheus_metrics(&snap);
        assert!(prom.contains("spica_gc_pauses_total 2"));
        assert!(prom.contains("spica_gc_max_pause_ms 54.80"));
        assert!(prom.contains("spica_gc_p95_pause_ms "));
    }
}
