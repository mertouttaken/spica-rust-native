use crate::config::{LauncherConfig, ServerConfig};
use crate::config_audit::{audit_server_configs, AuditProfile, AuditReport};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

#[derive(Debug, Clone)]
pub struct HostHardware {
    pub total_ram_mb: u64,
    pub used_ram_mb: u64,
    pub logical_cores: usize,
    pub os: &'static str,
    pub arch: &'static str,
}

#[derive(Debug, Clone)]
pub struct JvmPlan {
    pub java_bin: String,
    pub args: Vec<String>,
    pub ipc_token: String,
    pub min_ram_mb: u64,
    pub max_ram_mb: u64,
    pub resolved_gc: String,
    pub resolved_native_threads: usize,
    pub jar_path: PathBuf,
    pub work_dir: PathBuf,
    pub gc_log_path: Option<PathBuf>,
    pub java_major: Option<u32>,
}

/// Detects host physical memory, logical CPU core count, OS, and architecture
/// without enumerating OS processes, disks, or network interfaces.
pub fn detect_hardware() -> HostHardware {
    let sys = System::new_with_specifics(
        RefreshKind::new()
            .with_cpu(CpuRefreshKind::new())
            .with_memory(MemoryRefreshKind::new().with_ram()),
    );
    let total_ram_mb = sys.total_memory() / (1024 * 1024);
    let used_ram_mb = sys.used_memory() / (1024 * 1024);
    let logical_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or_else(|_| sys.cpus().len().max(1));

    HostHardware {
        total_ram_mb,
        used_ram_mb,
        logical_cores,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
    }
}

/// Computes `(min_ram_mb, max_ram_mb)` leaving safe OS headroom when auto-sized (`0`).
pub fn compute_ram_mb(server: &ServerConfig, hw: &HostHardware) -> (u64, u64) {
    let max_ram = if server.max_ram_mb == 0 {
        if hw.total_ram_mb >= 16384 {
            8192
        } else if hw.total_ram_mb >= 8192 {
            4096
        } else {
            (hw.total_ram_mb / 2).max(2048)
        }
    } else {
        server.max_ram_mb.max(512)
    };

    let min_ram = if server.min_ram_mb == 0 {
        max_ram
    } else {
        server.min_ram_mb.min(max_ram).max(256)
    };

    (min_ram, max_ram)
}

/// Parses the major Java version from `java -version` output (e.g. `21.0.13`, `24`, `17.0.9`).
pub fn parse_java_major_version(output: &str) -> Option<u32> {
    for line in output.lines() {
        if let Some((_, after_quote)) = line.split_once('"') {
            if let Some((ver_str, _)) = after_quote.split_once('"') {
                let first = ver_str.split(['.', '-', '+', '_']).next()?;
                if let Ok(major) = first.parse::<u32>() {
                    if major > 0 {
                        return Some(major);
                    }
                }
            }
        }
    }
    None
}

/// Probes `<java_bin> -version` to tailor JVM flags (e.g. JDK 24+ ZGC deprecation handling).
pub fn detect_java_major_version(java_bin: &str) -> Option<u32> {
    let out = StdCommand::new(java_bin).arg("-version").output().ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    parse_java_major_version(&stderr)
        .or_else(|| parse_java_major_version(&String::from_utf8_lossy(&out.stdout)))
}

/// Builds the complete Java 21+ Purpur/Leaf launch plan using default Java 21+ flag compatibility.
pub fn build_jvm_plan(cfg: &LauncherConfig, hw: &HostHardware, ipc_token: &str) -> JvmPlan {
    build_jvm_plan_with_java_version(cfg, hw, ipc_token, None)
}

/// Builds the complete Java 21+ Purpur/Leaf launch plan with dynamic heap-aware G1GC/ZGC flags,
/// optional `-Xlog:gc` pause telemetry, optional SIMD Vector API, and Brain IPC properties.
pub fn build_jvm_plan_with_java_version(
    cfg: &LauncherConfig,
    hw: &HostHardware,
    ipc_token: &str,
    java_major: Option<u32>,
) -> JvmPlan {
    let (min_ram_mb, max_ram_mb) = compute_ram_mb(&cfg.server, hw);

    let use_zgc = match cfg.server.gc_mode.trim().to_ascii_lowercase().as_str() {
        "zgc" => true,
        "g1gc" => false,
        _ => max_ram_mb >= 6144 && hw.logical_cores >= 4,
    };

    let is_large_g1_heap = max_ram_mb >= 12_288;
    let is_jdk24_plus = java_major.is_some_and(|v| v >= 24);

    let resolved_gc = if use_zgc {
        if is_jdk24_plus {
            "Generational ZGC (JDK 24+)".to_string()
        } else {
            "Generational ZGC".to_string()
        }
    } else if is_large_g1_heap {
        "Aikar Tuned G1GC (12GB+)".to_string()
    } else {
        "Aikar Tuned G1GC".to_string()
    };

    let resolved_native_threads = if cfg.native.worker_threads == 0 {
        (hw.logical_cores / 2).clamp(1, 8)
    } else {
        cfg.native.worker_threads
    };

    let work_dir = PathBuf::from(&cfg.server.work_dir);
    let jar_candidate = Path::new(&cfg.server.jar);
    let jar_path = if jar_candidate.is_absolute() {
        jar_candidate.to_path_buf()
    } else {
        work_dir.join(jar_candidate)
    };

    let mut args: Vec<String> = Vec::with_capacity(44);
    args.push(format!("-Xms{}M", min_ram_mb));
    args.push(format!("-Xmx{}M", max_ram_mb));

    if use_zgc {
        args.push("-XX:+UseZGC".to_string());
        if !is_jdk24_plus {
            args.push("-XX:+ZGenerational".to_string());
        }
        args.push("-XX:+AlwaysPreTouch".to_string());
        args.push("-XX:+ZUncommit".to_string());
        args.push("-XX:ZUncommitDelay=300".to_string());
    } else if is_large_g1_heap {
        let g1_large_flags = [
            "-XX:+UseG1GC",
            "-XX:+ParallelRefProcEnabled",
            "-XX:MaxGCPauseMillis=200",
            "-XX:+UnlockExperimentalVMOptions",
            "-XX:+DisableExplicitGC",
            "-XX:+AlwaysPreTouch",
            "-XX:G1NewSizePercent=40",
            "-XX:G1MaxNewSizePercent=50",
            "-XX:G1HeapRegionSize=16M",
            "-XX:G1ReservePercent=15",
            "-XX:G1HeapWastePercent=5",
            "-XX:G1MixedGCCountTarget=4",
            "-XX:InitiatingHeapOccupancyPercent=20",
            "-XX:G1MixedGCLiveThresholdPercent=90",
            "-XX:G1RSetUpdatingPauseTimePercent=5",
            "-XX:SurvivorRatio=32",
            "-XX:+PerfDisableSharedMem",
            "-XX:MaxTenuringThreshold=1",
        ];
        for flag in g1_large_flags {
            args.push(flag.to_string());
        }
    } else {
        let g1_flags = [
            "-XX:+UseG1GC",
            "-XX:+ParallelRefProcEnabled",
            "-XX:MaxGCPauseMillis=150",
            "-XX:+UnlockExperimentalVMOptions",
            "-XX:+DisableExplicitGC",
            "-XX:+AlwaysPreTouch",
            "-XX:G1NewSizePercent=30",
            "-XX:G1MaxNewSizePercent=40",
            "-XX:G1HeapRegionSize=8M",
            "-XX:G1ReservePercent=20",
            "-XX:G1HeapWastePercent=5",
            "-XX:G1MixedGCCountTarget=4",
            "-XX:InitiatingHeapOccupancyPercent=15",
            "-XX:G1MixedGCLiveThresholdPercent=90",
            "-XX:G1RSetUpdatingPauseTimePercent=5",
            "-XX:SurvivorRatio=32",
            "-XX:+PerfDisableSharedMem",
            "-XX:MaxTenuringThreshold=1",
        ];
        for flag in g1_flags {
            args.push(flag.to_string());
        }
    }

    if cfg.server.enable_simd_vector {
        args.push("--add-modules=jdk.incubator.vector".to_string());
    }

    let gc_log_path = if cfg.server.enable_gc_log {
        args.push(
            "-Xlog:gc:file=logs/spica-gc.log:uptime,level,tags:filecount=3,filesize=4M".to_string(),
        );
        Some(work_dir.join("logs").join("spica-gc.log"))
    } else {
        None
    };

    // Spica Brain IPC & Native bridge system properties (Y7: IPC token is passed via child env SPICA_IPC_TOKEN, never CLI args)
    args.push(format!("-Dspica.ipc.host={}", cfg.brain.ipc_host));
    args.push(format!("-Dspica.ipc.port={}", cfg.brain.ipc_port));
    args.push(format!("-Dspica.native.threads={}", resolved_native_threads));
    if !cfg.native.native_dir.trim().is_empty() {
        args.push(format!("-Dspica.native.dir={}", cfg.native.native_dir));
    }

    // Clean piped console output for Purpur/Paper/Leaf
    args.push("-Dterminal.jline=false".to_string());
    args.push("-Dterminal.ansi=true".to_string());

    // User extra JVM args (placed before -jar)
    for extra in &cfg.server.extra_jvm_args {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            args.push(trimmed.to_string());
        }
    }

    args.push("-jar".to_string());
    args.push(cfg.server.jar.clone());
    args.push("nogui".to_string());
    if cfg.proxy.enabled {
        args.extend([
            "--host".to_string(),
            cfg.proxy.backend().ip().to_string(),
            "--port".to_string(),
            cfg.proxy.backend_port.to_string(),
        ]);
    }

    JvmPlan {
        java_bin: cfg.server.java_bin.clone(),
        args,
        ipc_token: ipc_token.to_string(),
        min_ram_mb,
        max_ram_mb,
        resolved_gc,
        resolved_native_threads,
        jar_path,
        work_dir,
        gc_log_path,
        java_major,
    }
}

impl JvmPlan {
    /// Renders a human-readable command line for logs or `--dry-run`.
    pub fn format_command(&self, mask_token: bool) -> String {
        let mut parts = Vec::with_capacity(self.args.len() + 1);
        parts.push(self.java_bin.clone());
        for arg in &self.args {
            if mask_token && arg.starts_with("-Dspica.ipc.token=") {
                parts.push("-Dspica.ipc.token=<redacted>".to_string());
            } else if arg.contains(' ') {
                parts.push(format!("\"{}\"", arg));
            } else {
                parts.push(arg.clone());
            }
        }
        parts.join(" ")
    }
}

/// Validates work directory, Purpur JAR presence, and `eula.txt` state.
/// Returns a list of non-fatal warnings on success, or a clear Turkish error message on failure.
pub fn validate_environment(cfg: &LauncherConfig, plan: &JvmPlan) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();

    if !plan.work_dir.exists() {
        return Err(format!(
            "HATA: Sunucu calisma dizini bulunamadi: '{}'. Lutfen spica-launcher.toml icindeki 'work_dir' ayarini kontrol edin.",
            plan.work_dir.display()
        ));
    }

    if !plan.jar_path.is_file() {
        return Err(format!(
            "HATA: Purpur sunucu JAR dosyasi bulunamadi: '{}'.\n\
             Cozum: Purpur 1.21.4 JAR dosyasini bu konuma yerlestirin, spica-launcher.toml icindeki 'jar' alanini guncelleyin veya '--jar <dosya_yolu>' parametresini kullanin.",
            plan.jar_path.display()
        ));
    }

    let eula_path = plan.work_dir.join("eula.txt");
    let eula_accepted = if eula_path.is_file() {
        match fs::read_to_string(&eula_path) {
            Ok(content) => content.lines().any(|line| {
                let t = line.trim().to_ascii_lowercase();
                t == "eula=true"
            }),
            Err(_) => false,
        }
    } else {
        false
    };

    if !eula_accepted {
        if cfg.server.accept_eula {
            let eula_content = "# Minecraft EULA - Spica Launcher tarafindan accept_eula=true ayari ile onaylandi\n\
                                # https://aka.ms/MinecraftEULA\n\
                                eula=true\n";
            fs::write(&eula_path, eula_content).map_err(|e| {
                format!(
                    "HATA: eula.txt dosyasi yazilamadi ({}): {}",
                    eula_path.display(),
                    e
                )
            })?;
            warnings.push(format!(
                "eula.txt dosyasi 'accept_eula = true' ayari nedeniyle otomatik olarak onaylandi ({}).",
                eula_path.display()
            ));
        } else {
            warnings.push(format!(
                "UYARI: '{}' icinde eula=true bulunamadi. Sunucunun acilabilmesi icin eula.txt dosyasini onaylayin veya spica-launcher.toml icinde 'accept_eula = true' yapin.",
                eula_path.display()
            ));
        }
    }

    Ok(warnings)
}

/// Audits existing server configs read-only and writes a safe, non-destructive
/// `spica-purpur-tuning.txt` guide tailored to detected hardware and `profile`.
/// Never overwrites existing server configs or worlds.
pub fn write_tuning_guide(
    cfg: &LauncherConfig,
    hw: &HostHardware,
    plan: &JvmPlan,
    profile: AuditProfile,
) -> Result<(PathBuf, AuditReport), String> {
    let out_path = plan.work_dir.join("spica-purpur-tuning.txt");
    let audit = audit_server_configs(&plan.work_dir, profile);

    let chunk_worker_threads = (hw.logical_cores / 2).clamp(2, 8);
    let (rec_vd, rec_sd, rec_bcast, rec_track_mob, rec_track_misc, rec_merge) = match profile {
        AuditProfile::Skyblock => (6, 4, 65, 32, 20, "4.0"),
        AuditProfile::Smp => (
            cfg.brain.max_view_distance,
            cfg.brain.max_sim_distance,
            80,
            40,
            24,
            "3.0",
        ),
    };
    let java_ver_label = plan
        .java_major
        .map(|v| format!("Java {}", v))
        .unwrap_or_else(|| "Java 21+".to_string());

    let content = format!(
        "====================================================================\n\
         SpicaRustNative + Purpur/Leaf 1.21.4 Donanim & {} Rehberi\n\
         (spica-launcher v{} --tune tarafindan salt-okunur olarak olusturuldu)\n\
         ====================================================================\n\n\
         Algilanan Donanim:\n\
         - Isletim Sistemi : {} ({})\n\
         - Mantiksal CPU   : {} cekirdek\n\
         - Toplam RAM      : {} MB (Kullanilan: {} MB)\n\
         - Java Surumu     : {}\n\
         - Onerilen JVM    : -Xms{}M -Xmx{}M | GC: {}\n\
         - Native Threads  : {}\n\n\
         Not: Bu dosya mevcut dunyalarinizi veya yapilandirma dosyalarinizi\n\
         DEGISTIRMEZ. Asagidaki denetim bulgulari ve onerileri guvenle uygulayabilirsiniz.\n\n\
         {}\n\
         1) server.properties\n\
            view-distance={}\n\
            simulation-distance={}\n\
            entity-broadcast-range-percentage={}\n\
            network-compression-threshold=256\n\
            sync-chunk-writes=false\n\
            max-tick-time=60000\n\n\
         2) spigot.yml\n\
            world-settings:\n\
              default:\n\
                merge-radius:\n\
                  item: {}\n\
                entity-tracking-range:\n\
                  players: 48\n\
                  animals: {}\n\
                  monsters: {}\n\
                  misc: {}\n\
                entity-activation-range:\n\
                  animals: 16\n\
                  monsters: 24\n\
                  misc: 8\n\
                  tick-inactive-villagers: false\n\n\
         3) config/paper-global.yml\n\
            chunk-system:\n\
              io-threads: {}\n\
              worker-threads: {}\n\
            misc:\n\
              use-alternative-luck-formula: true\n\n\
         4) config/paper-world-defaults.yml\n\
            hopper:\n\
              disable-move-event: true\n\
            collisions:\n\
              max-entity-collisions: 2\n\
            chunks:\n\
              delay-chunk-unloads-by: 10s\n\
              max-auto-save-chunks-per-tick: 8\n\
              prevent-moving-into-unloaded-chunks: true\n\
            entities:\n\
              spawning:\n\
                per-player-mob-spawns: true\n\
                alt-item-despawn-rate:\n\
                  enabled: true\n\
            environment:\n\
              optimize-explosions: true\n\n\
         5) pufferfish.yml & purpur.yml (eklentisiz AI/tracking azaltimi)\n\
            pufferfish.yml -> dab.enabled: true | max-tick-freq: 20 | activation-dist-mod: 7\n\
            purpur.yml     -> settings.use-alternate-keepalive: true\n\
            purpur.yml     -> world-settings.default.mobs.villager.lobotomize.enabled: true\n\n\
         6) Leaf 1.21.4 (opsiyonel - async entity tracker)\n\
            leaf_config/leaf-global.yml -> async.async-entity-tracker.enabled: true (compat-mode: true)\n\n\
         7) Spica Launcher Metrik & Yedekleme\n\
            - Metrik HTTP        : 127.0.0.1:{} (/, /status, /history, /metrics)\n\
            - Canli GC Logu      : {} (eklentisiz pause grafigi)\n\
            - Yedekleme Kodegi   : {} (seviye={}, artimli={}, dusuk oncelik={})\n",
        profile.label(),
        env!("CARGO_PKG_VERSION"),
        hw.os,
        hw.arch,
        hw.logical_cores,
        hw.total_ram_mb,
        hw.used_ram_mb,
        java_ver_label,
        plan.min_ram_mb,
        plan.max_ram_mb,
        plan.resolved_gc,
        plan.resolved_native_threads,
        audit.format_section(),
        rec_vd,
        rec_sd,
        rec_bcast,
        rec_merge,
        rec_track_mob,
        rec_track_mob,
        rec_track_misc,
        (hw.logical_cores / 4).clamp(1, 4),
        chunk_worker_threads,
        cfg.brain.metrics_port,
        if cfg.server.enable_gc_log {
            "logs/spica-gc.log"
        } else {
            "kapali"
        },
        cfg.backup.compression,
        cfg.backup.compression_level,
        cfg.backup.incremental,
        cfg.backup.low_priority,
    );

    fs::write(&out_path, content).map_err(|e| {
        format!(
            "HATA: Tuning rehberi yazilamadi ({}): {}",
            out_path.display(),
            e
        )
    })?;

    Ok((out_path, audit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_ram_and_zgc_selection_on_high_spec_host() {
        let cfg = LauncherConfig::default();
        let hw = HostHardware {
            total_ram_mb: 32768,
            used_ram_mb: 8192,
            logical_cores: 8,
            os: "linux",
            arch: "x86_64",
        };
        let plan = build_jvm_plan(&cfg, &hw, "0123456789abcdef0123456789abcdef");
        assert_eq!(plan.min_ram_mb, 8192);
        assert_eq!(plan.max_ram_mb, 8192);
        assert!(plan.args.contains(&"-XX:+UseZGC".to_string()));
        assert!(plan.args.contains(&"-XX:+ZGenerational".to_string()));
        assert_eq!(plan.ipc_token, "0123456789abcdef0123456789abcdef");
        assert!(
            !plan.args.iter().any(|a| a.contains("ipc.token")),
            "IPC token must never appear in JVM CLI args"
        );
    }

    #[test]
    fn auto_ram_and_g1gc_selection_on_mid_spec_host() {
        let cfg = LauncherConfig::default();
        let hw = HostHardware {
            total_ram_mb: 8192,
            used_ram_mb: 2048,
            logical_cores: 4,
            os: "linux",
            arch: "x86_64",
        };
        let plan = build_jvm_plan(&cfg, &hw, "deadbeef");
        assert_eq!(plan.max_ram_mb, 4096);
        assert!(plan.args.contains(&"-XX:+UseG1GC".to_string()));
        assert!(plan.args.contains(&"-XX:G1HeapRegionSize=8M".to_string()));
        assert!(plan.gc_log_path.is_some());
    }

    #[test]
    fn large_heap_g1gc_uses_16m_regions_and_jdk24_zgc_omits_deprecated_flag() {
        let mut cfg = LauncherConfig::default();
        cfg.server.gc_mode = "g1gc".to_string();
        cfg.server.max_ram_mb = 16384;
        cfg.server.enable_simd_vector = true;
        let hw = HostHardware {
            total_ram_mb: 32768,
            used_ram_mb: 4096,
            logical_cores: 8,
            os: "linux",
            arch: "x86_64",
        };
        let plan_g1 = build_jvm_plan_with_java_version(&cfg, &hw, "tok", Some(21));
        assert!(plan_g1.args.contains(&"-XX:G1HeapRegionSize=16M".to_string()));
        assert!(plan_g1.args.contains(&"-XX:G1NewSizePercent=40".to_string()));
        assert!(plan_g1.args.contains(&"--add-modules=jdk.incubator.vector".to_string()));
        assert!(plan_g1.resolved_gc.contains("12GB+"));

        cfg.server.gc_mode = "zgc".to_string();
        let plan_zgc24 = build_jvm_plan_with_java_version(&cfg, &hw, "tok", Some(24));
        assert!(plan_zgc24.args.contains(&"-XX:+UseZGC".to_string()));
        assert!(!plan_zgc24.args.contains(&"-XX:+ZGenerational".to_string()));
        assert!(plan_zgc24.args.contains(&"-XX:+ZUncommit".to_string()));
    }

    #[test]
    fn parses_openjdk_major_versions() {
        assert_eq!(
            parse_java_major_version("openjdk version \"21.0.13\" 2026-10-20 LTS\n"),
            Some(21)
        );
        assert_eq!(
            parse_java_major_version("openjdk version \"24\" 2025-03-18\n"),
            Some(24)
        );
    }
}
