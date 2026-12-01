use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditProfile {
    Skyblock,
    Smp,
}

impl AuditProfile {
    pub fn from_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "skyblock" | "sb" => Ok(Self::Skyblock),
            "smp" | "survival" => Ok(Self::Smp),
            other => Err(format!(
                "HATA: Bilinmeyen profil '{}'. Gecerli profiller: skyblock, smp",
                other
            )),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Skyblock => "Skyblock 1.21.4",
            Self::Smp => "SMP 1.21.4",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Ok,
    Warn,
    Critical,
    Missing,
}

impl Severity {
    pub fn tag(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "UYARI",
            Self::Critical => "KRITIK",
            Self::Missing => "EKSIK",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditFinding {
    pub file: &'static str,
    pub key: &'static str,
    pub current: String,
    pub recommended: String,
    pub severity: Severity,
    pub reason: &'static str,
}

#[derive(Debug, Clone)]
pub struct AuditReport {
    pub profile: AuditProfile,
    pub files_scanned: Vec<&'static str>,
    pub findings: Vec<AuditFinding>,
}

impl AuditReport {
    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let mut ok = 0;
        let mut warn = 0;
        let mut critical = 0;
        let mut missing = 0;
        for f in &self.findings {
            match f.severity {
                Severity::Ok => ok += 1,
                Severity::Warn => warn += 1,
                Severity::Critical => critical += 1,
                Severity::Missing => missing += 1,
            }
        }
        (ok, warn, critical, missing)
    }

    pub fn format_section(&self) -> String {
        let (ok, warn, critical, missing) = self.counts();
        let mut out = String::with_capacity(2048);
        let _ = writeln!(
            out,
            "===================================================================="
        );
        let _ = writeln!(
            out,
            "Salt-Okunur Yapilandirma Denetimi (Profil: {})",
            self.profile.label()
        );
        let _ = writeln!(
            out,
            "Taranan Dosyalar: {}",
            if self.files_scanned.is_empty() {
                "bulunamadi".to_string()
            } else {
                self.files_scanned.join(", ")
            }
        );
        let _ = writeln!(
            out,
            "Ozet: {} KRITIK | {} UYARI | {} OK | {} EKSIK",
            critical, warn, ok, missing
        );
        let _ = writeln!(
            out,
            "===================================================================="
        );

        if self.findings.is_empty() {
            let _ = writeln!(
                out,
                "Calisma dizininde henuz sunucu yapilandirma dosyalari bulunamadi."
            );
            return out;
        }

        for finding in &self.findings {
            let _ = writeln!(
                out,
                "[{:<6}] {} :: {}",
                finding.severity.tag(),
                finding.file,
                finding.key
            );
            let _ = writeln!(
                out,
                "         Mevcut: {} | Onerilen: {}",
                finding.current, finding.recommended
            );
            if finding.severity != Severity::Ok {
                let _ = writeln!(out, "         Sebep : {}", finding.reason);
            }
        }
        out
    }
}

/// Parses a `server.properties` file into a key -> trimmed value map.
pub fn parse_properties(content: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

/// Lightweight indentation-based YAML key-path lookup (`["a", "b", "c"]` -> scalar value).
/// Handles `#` comments and quoted strings without external YAML dependencies.
pub fn yaml_get(content: &str, path: &[&str]) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let mut stack: Vec<(usize, String)> = Vec::new();
    for raw_line in content.lines() {
        let stripped_cr = raw_line.trim_end_matches('\r');
        let trimmed_start = stripped_cr.trim_start();
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') || trimmed_start.starts_with('-')
        {
            continue;
        }
        let indent = stripped_cr.len() - trimmed_start.len();
        let Some((raw_key, raw_rest)) = trimmed_start.split_once(':') else {
            continue;
        };
        let key = raw_key.trim().trim_matches('"').trim_matches('\'');
        if key.is_empty() {
            continue;
        }
        while let Some((top_indent, _)) = stack.last() {
            if *top_indent >= indent {
                stack.pop();
            } else {
                break;
            }
        }

        // Strip trailing inline comment outside quotes
        let val_clean = strip_yaml_inline_comment(raw_rest).trim();
        if val_clean.is_empty() {
            stack.push((indent, key.to_string()));
        } else {
            let matches = stack.len() + 1 == path.len()
                && stack
                    .iter()
                    .zip(path.iter())
                    .all(|((_, k), expected)| k == expected)
                && path.last().is_some_and(|expected| *expected == key);
            if matches {
                let unquoted = val_clean.trim_matches('"').trim_matches('\'').to_string();
                return Some(unquoted);
            }
        }
    }
    None
}

fn strip_yaml_inline_comment(raw: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = raw.as_bytes();
    for i in 0..bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double => {
                if i == 0 || bytes[i - 1].is_ascii_whitespace() {
                    return &raw[..i];
                }
            }
            _ => {}
        }
    }
    raw
}

fn check_bool(
    findings: &mut Vec<AuditFinding>,
    file: &'static str,
    key: &'static str,
    val: Option<String>,
    expected: bool,
    fail_severity: Severity,
    reason: &'static str,
) {
    let rec = if expected { "true" } else { "false" }.to_string();
    match val {
        Some(raw) => {
            let parsed = raw.eq_ignore_ascii_case("true");
            let is_bool = parsed || raw.eq_ignore_ascii_case("false");
            let severity = if is_bool && parsed == expected {
                Severity::Ok
            } else {
                fail_severity
            };
            findings.push(AuditFinding {
                file,
                key,
                current: raw,
                recommended: rec,
                severity,
                reason,
            });
        }
        None => findings.push(AuditFinding {
            file,
            key,
            current: "<tanimsiz>".to_string(),
            recommended: rec,
            severity: Severity::Missing,
            reason,
        }),
    }
}

fn check_max_i64(
    findings: &mut Vec<AuditFinding>,
    file: &'static str,
    key: &'static str,
    val: Option<String>,
    max_ok: i64,
    rec_label: &str,
    fail_severity: Severity,
    reason: &'static str,
) {
    match val {
        Some(raw) => {
            let severity = match raw.parse::<i64>() {
                Ok(n) if n <= max_ok && n > 0 => Severity::Ok,
                _ => fail_severity,
            };
            findings.push(AuditFinding {
                file,
                key,
                current: raw,
                recommended: rec_label.to_string(),
                severity,
                reason,
            });
        }
        None => findings.push(AuditFinding {
            file,
            key,
            current: "<tanimsiz>".to_string(),
            recommended: rec_label.to_string(),
            severity: Severity::Missing,
            reason,
        }),
    }
}

fn check_min_f64(
    findings: &mut Vec<AuditFinding>,
    file: &'static str,
    key: &'static str,
    val: Option<String>,
    min_ok: f64,
    rec_label: &str,
    fail_severity: Severity,
    reason: &'static str,
) {
    match val {
        Some(raw) => {
            let severity = match raw.parse::<f64>() {
                Ok(n) if n.is_finite() && n >= min_ok => Severity::Ok,
                _ => fail_severity,
            };
            findings.push(AuditFinding {
                file,
                key,
                current: raw,
                recommended: rec_label.to_string(),
                severity,
                reason,
            });
        }
        None => findings.push(AuditFinding {
            file,
            key,
            current: "<tanimsiz>".to_string(),
            recommended: rec_label.to_string(),
            severity: Severity::Missing,
            reason,
        }),
    }
}

/// Audits existing Purpur / Paper / Spigot / Pufferfish / Leaf configuration files under `work_dir`
/// strictly read-only, surfacing Skyblock or SMP bottlenecks.
pub fn audit_server_configs(work_dir: &Path, profile: AuditProfile) -> AuditReport {
    let mut files_scanned = Vec::new();
    let mut findings = Vec::new();
    let is_skyblock = profile == AuditProfile::Skyblock;

    // 1. server.properties
    let props_path = work_dir.join("server.properties");
    if let Ok(content) = fs::read_to_string(&props_path) {
        files_scanned.push("server.properties");
        let props = parse_properties(&content);

        check_bool(
            &mut findings,
            "server.properties",
            "sync-chunk-writes",
            props.get("sync-chunk-writes").cloned(),
            false,
            Severity::Critical,
            "sync-chunk-writes=true her chunk yaziminda fsync bekleyerek p99 tick sicramalarina yol acar.",
        );

        let vd_max = if is_skyblock { 7 } else { 10 };
        let vd_rec = if is_skyblock { "6 (<=7)" } else { "8-10" };
        check_max_i64(
            &mut findings,
            "server.properties",
            "view-distance",
            props.get("view-distance").cloned(),
            vd_max,
            vd_rec,
            Severity::Warn,
            "Yuksek view-distance gereksiz chunk yukleme, bellek ve ag trafigi olusturur.",
        );

        let sd_max = if is_skyblock { 5 } else { 8 };
        let sd_rec = if is_skyblock { "4 (<=5)" } else { "6-8" };
        check_max_i64(
            &mut findings,
            "server.properties",
            "simulation-distance",
            props.get("simulation-distance").cloned(),
            sd_max,
            sd_rec,
            Severity::Warn,
            "Yuksek simulation-distance aktif mob/redstone/hopper tick alanini karesel olarak buyutur.",
        );

        let bcast_max = if is_skyblock { 75 } else { 85 };
        let bcast_rec = if is_skyblock { "65 (<=75)" } else { "75-85" };
        check_max_i64(
            &mut findings,
            "server.properties",
            "entity-broadcast-range-percentage",
            props.get("entity-broadcast-range-percentage").cloned(),
            bcast_max,
            bcast_rec,
            Severity::Warn,
            "Eklentisiz mob tracking menzilini global daraltarak Netty CPU ve paket firtinasini keser.",
        );

        if let Some(raw) = props.get("network-compression-threshold") {
            let sev = match raw.parse::<i64>() {
                Ok(n) if (256..=512).contains(&n) => Severity::Ok,
                Ok(-1) => Severity::Warn,
                _ => Severity::Warn,
            };
            findings.push(AuditFinding {
                file: "server.properties",
                key: "network-compression-threshold",
                current: raw.clone(),
                recommended: "256-512".to_string(),
                severity: sev,
                reason: "Dusuk esik kucuk hareket paketlerinde gereksiz zlib CPU harcar; 256-512 dengelidir.",
            });
        }
    }

    // 2. spigot.yml
    let spigot_path = work_dir.join("spigot.yml");
    if let Ok(content) = fs::read_to_string(&spigot_path) {
        files_scanned.push("spigot.yml");

        check_min_f64(
            &mut findings,
            "spigot.yml",
            "world-settings.default.merge-radius.item",
            yaml_get(&content, &["world-settings", "default", "merge-radius", "item"]),
            if is_skyblock { 3.5 } else { 2.5 },
            if is_skyblock { "4.0 (>=3.5)" } else { "3.0-4.0" },
            Severity::Warn,
            "Skyblock farmlarindaki kaktus/mob droplarini eklentisiz olarak yerde birlestirir.",
        );

        let track_mob_max = if is_skyblock { 32 } else { 48 };
        let track_mob_rec = if is_skyblock { "32" } else { "32-48" };
        check_max_i64(
            &mut findings,
            "spigot.yml",
            "world-settings.default.entity-tracking-range.monsters",
            yaml_get(
                &content,
                &["world-settings", "default", "entity-tracking-range", "monsters"],
            ),
            track_mob_max,
            track_mob_rec,
            Severity::Warn,
            "Mob tracking menzilini 48->32 blok yapmak takip alanini %55 kucultur.",
        );
        check_max_i64(
            &mut findings,
            "spigot.yml",
            "world-settings.default.entity-tracking-range.animals",
            yaml_get(
                &content,
                &["world-settings", "default", "entity-tracking-range", "animals"],
            ),
            track_mob_max,
            track_mob_rec,
            Severity::Warn,
            "Hayvan farmlarinda gereksiz hareket/rotasyon tracking paketlerini azaltir.",
        );
        check_max_i64(
            &mut findings,
            "spigot.yml",
            "world-settings.default.entity-tracking-range.misc",
            yaml_get(
                &content,
                &["world-settings", "default", "entity-tracking-range", "misc"],
            ),
            if is_skyblock { 24 } else { 32 },
            if is_skyblock { "20 (<=24)" } else { "24-32" },
            Severity::Warn,
            "Yerdeki item ve XP kurelerinin uzak oyunculara paket gondermesini sinirlar.",
        );
        check_bool(
            &mut findings,
            "spigot.yml",
            "world-settings.default.entity-activation-range.tick-inactive-villagers",
            yaml_get(
                &content,
                &[
                    "world-settings",
                    "default",
                    "entity-activation-range",
                    "tick-inactive-villagers",
                ],
            ),
            false,
            Severity::Warn,
            "Uzak koylulerin her tick AI calistirmasini engelleyerek MSPT kazandirir.",
        );
    }

    // 3. config/paper-world-defaults.yml
    let paper_world_path = work_dir.join("config").join("paper-world-defaults.yml");
    if let Ok(content) = fs::read_to_string(&paper_world_path) {
        files_scanned.push("config/paper-world-defaults.yml");

        check_bool(
            &mut findings,
            "config/paper-world-defaults.yml",
            "hopper.disable-move-event",
            yaml_get(&content, &["hopper", "disable-move-event"]),
            true,
            if is_skyblock {
                Severity::Critical
            } else {
                Severity::Warn
            },
            "Skyblock'ta binlerce hopper'in her esya transferinde Bukkit InventoryMoveItemEvent atmasini keser.",
        );
        check_max_i64(
            &mut findings,
            "config/paper-world-defaults.yml",
            "collisions.max-entity-collisions",
            yaml_get(&content, &["collisions", "max-entity-collisions"]),
            2,
            "2",
            Severity::Critical,
            "Mob farmlarinda itisme (collision) kaynakli hareket paketi firtinasini ve main-thread CPU'sunu keser.",
        );
        check_max_i64(
            &mut findings,
            "config/paper-world-defaults.yml",
            "chunks.max-auto-save-chunks-per-tick",
            yaml_get(&content, &["chunks", "max-auto-save-chunks-per-tick"]),
            8,
            "4-8",
            Severity::Warn,
            "Otomatik kayit sirasindaki toplu chunk yazim spike'larini yumusatir.",
        );
        check_bool(
            &mut findings,
            "config/paper-world-defaults.yml",
            "entities.spawning.per-player-mob-spawns",
            yaml_get(&content, &["entities", "spawning", "per-player-mob-spawns"]),
            true,
            Severity::Warn,
            "Mob cap'i adalara/oyunculara dengeli dagitir.",
        );
        check_bool(
            &mut findings,
            "config/paper-world-defaults.yml",
            "environment.optimize-explosions",
            yaml_get(&content, &["environment", "optimize-explosions"]),
            true,
            Severity::Warn,
            "Patlama hesaplamalarini Paper'in optimize edilmis algoritmasiyla calistirir.",
        );
    }

    // 4. pufferfish.yml
    let pufferfish_path = work_dir.join("pufferfish.yml");
    if let Ok(content) = fs::read_to_string(&pufferfish_path) {
        files_scanned.push("pufferfish.yml");
        check_bool(
            &mut findings,
            "pufferfish.yml",
            "dab.enabled",
            yaml_get(&content, &["dab", "enabled"]),
            true,
            Severity::Critical,
            "DAB (Dynamic Activation of Brain) uzak moblarin AI ve tracking paket sikligini eklentisiz azaltir.",
        );
    }

    // 5. purpur.yml
    let purpur_path = work_dir.join("purpur.yml");
    if let Ok(content) = fs::read_to_string(&purpur_path) {
        files_scanned.push("purpur.yml");
        check_bool(
            &mut findings,
            "purpur.yml",
            "settings.use-alternate-keepalive",
            yaml_get(&content, &["settings", "use-alternate-keepalive"]),
            true,
            Severity::Warn,
            "Yuksek gecikmeli baglantilarda yanlis timeout kopmalarini azaltir.",
        );
        check_bool(
            &mut findings,
            "purpur.yml",
            "world-settings.default.mobs.villager.lobotomize.enabled",
            yaml_get(
                &content,
                &[
                    "world-settings",
                    "default",
                    "mobs",
                    "villager",
                    "lobotomize",
                    "enabled",
                ],
            ),
            true,
            Severity::Warn,
            "1x1 kutudaki trading-hall koylulerinin gereksiz pathfinding CPU'sunu eklentisiz durdurur.",
        );
    }

    // 6. leaf_config/leaf-global.yml (optional Leaf 1.21.4 detection)
    let leaf_path = work_dir.join("leaf_config").join("leaf-global.yml");
    if let Ok(content) = fs::read_to_string(&leaf_path) {
        files_scanned.push("leaf_config/leaf-global.yml");
        check_bool(
            &mut findings,
            "leaf_config/leaf-global.yml",
            "async.async-entity-tracker.enabled",
            yaml_get(&content, &["async", "async-entity-tracker", "enabled"]),
            true,
            Severity::Warn,
            "Leaf cekirdeginde entity tracking taramasini main thread'den yan cekirdeklere tasir.",
        );
    }

    AuditReport {
        profile,
        files_scanned,
        findings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_get_reads_nested_keys_and_ignores_comments() {
        let yaml = "\
world-settings:
  default:
    merge-radius:
      item: 4.0 # skyblock merge
    entity-tracking-range:
      monsters: 32
      animals: 48
";
        assert_eq!(
            yaml_get(yaml, &["world-settings", "default", "merge-radius", "item"]),
            Some("4.0".to_string())
        );
        assert_eq!(
            yaml_get(
                yaml,
                &["world-settings", "default", "entity-tracking-range", "monsters"]
            ),
            Some("32".to_string())
        );
        assert_eq!(
            yaml_get(
                yaml,
                &["world-settings", "default", "entity-tracking-range", "misc"]
            ),
            None
        );
    }

    #[test]
    fn skyblock_audit_flags_critical_bottlenecks_read_only() {
        let dir = std::env::temp_dir().join(format!("spica-audit-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("config")).unwrap();
        fs::create_dir_all(dir.join("leaf_config")).unwrap();

        fs::write(
            dir.join("server.properties"),
            "sync-chunk-writes=true\nview-distance=10\nsimulation-distance=8\nentity-broadcast-range-percentage=100\nnetwork-compression-threshold=256\n",
        )
        .unwrap();
        fs::write(
            dir.join("config/paper-world-defaults.yml"),
            "hopper:\n  disable-move-event: false\ncollisions:\n  max-entity-collisions: 8\nchunks:\n  max-auto-save-chunks-per-tick: 24\n",
        )
        .unwrap();
        fs::write(dir.join("pufferfish.yml"), "dab:\n  enabled: false\n").unwrap();
        fs::write(
            dir.join("leaf_config/leaf-global.yml"),
            "async:\n  async-entity-tracker:\n    enabled: true\n",
        )
        .unwrap();

        let report = audit_server_configs(&dir, AuditProfile::Skyblock);
        let (ok, warn, critical, _missing) = report.counts();
        assert!(critical >= 4, "Expected sync-chunk-writes, hopper, collisions, dab as critical; got {critical}");
        assert!(warn >= 4);
        assert!(ok >= 2);
        let rendered = report.format_section();
        assert!(rendered.contains("hopper.disable-move-event"));
        assert!(rendered.contains("async.async-entity-tracker.enabled"));

        let _ = fs::remove_dir_all(&dir);
    }
}
