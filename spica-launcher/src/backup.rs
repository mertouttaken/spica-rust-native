use crate::config::BackupConfig;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression as GzCompression;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicU64, AtomicU8, Ordering},
    Arc,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use walkdir::WalkDir;

const BACKUP_PREFIX: &str = "spica-backup-";
const GZIP_SUFFIX: &str = ".tar.gz";
const ZSTD_SUFFIX: &str = ".tar.zst";
const MANIFEST_ENTRY_NAME: &str = ".spica-manifest.json";
const LAST_MANIFEST_FILE: &str = ".spica-last-manifest.json";
const CHAIN_INDEX_FILE: &str = ".spica-chains.json";

pub const BACKUP_CANCELLED_ERR: &str =
    "Yedekleme iptal edildi (sunucu durduruluyor veya yeniden baslatiliyor).";

const STATE_RUNNING: u8 = 0;
const STATE_PUBLISHING: u8 = 1;
const STATE_CANCELLED: u8 = 2;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveCodec {
    Zstd,
    Gzip,
}

impl ArchiveCodec {
    fn from_config(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gzip" | "gz" => Self::Gzip,
            _ => Self::Zstd,
        }
    }

    fn from_path(path: &Path) -> Result<Self, String> {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if name.ends_with(ZSTD_SUFFIX) || name.ends_with(".tar.zst.tmp") {
            Ok(Self::Zstd)
        } else if name.ends_with(GZIP_SUFFIX) || name.ends_with(".tar.gz.tmp") {
            Ok(Self::Gzip)
        } else {
            Err(format!(
                "Desteklenmeyen yedek arsiv uzantisi: {}",
                path.display()
            ))
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Zstd => ZSTD_SUFFIX,
            Self::Gzip => GZIP_SUFFIX,
        }
    }
}

fn is_backup_archive_name(name: &str) -> bool {
    name.starts_with(BACKUP_PREFIX)
        && (name.ends_with(ZSTD_SUFFIX) || name.ends_with(GZIP_SUFFIX))
}

/// RAII guard that lowers the current blocking worker thread's CPU and disk I/O priority
/// during backup archiving so Minecraft's main tick thread is protected from CPU/IO contention.
struct LowPriorityGuard {
    active: bool,
    #[cfg(unix)]
    prev_nice: i32,
}

impl LowPriorityGuard {
    fn enter(enabled: bool) -> Self {
        if !enabled {
            return Self {
                active: false,
                #[cfg(unix)]
                prev_nice: 0,
            };
        }

        #[cfg(windows)]
        {
            const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;
            extern "system" {
                fn GetCurrentThread() -> *mut std::ffi::c_void;
                fn SetThreadPriority(h_thread: *mut std::ffi::c_void, n_priority: i32) -> i32;
            }
            let ok = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) != 0 };
            Self { active: ok }
        }

        #[cfg(unix)]
        {
            let prev_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
            let ok = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) == 0 };
            #[cfg(target_os = "linux")]
            {
                // Best-effort Linux IOPRIO_CLASS_IDLE (3 << 13) for calling thread
                const IOPRIO_WHO_PROCESS: libc::c_int = 1;
                const IOPRIO_IDLE_CLASS: libc::c_int = 3 << 13;
                unsafe {
                    let _ = libc::syscall(
                        libc::SYS_ioprio_set,
                        IOPRIO_WHO_PROCESS,
                        0 as libc::c_int,
                        IOPRIO_IDLE_CLASS,
                    );
                }
            }
            Self {
                active: ok,
                prev_nice,
            }
        }

        #[cfg(not(any(windows, unix)))]
        {
            Self { active: false }
        }
    }
}

impl Drop for LowPriorityGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        #[cfg(windows)]
        {
            const THREAD_MODE_BACKGROUND_END: i32 = 0x0002_0000;
            extern "system" {
                fn GetCurrentThread() -> *mut std::ffi::c_void;
                fn SetThreadPriority(h_thread: *mut std::ffi::c_void, n_priority: i32) -> i32;
            }
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
            }
        }
        #[cfg(unix)]
        {
            unsafe {
                let _ = libc::setpriority(libc::PRIO_PROCESS, 0, self.prev_nice);
            }
            #[cfg(target_os = "linux")]
            {
                // Restore default best-effort I/O priority class (2 << 13 | 4)
                const IOPRIO_WHO_PROCESS: libc::c_int = 1;
                const IOPRIO_DEFAULT_BE: libc::c_int = (2 << 13) | 4;
                unsafe {
                    let _ = libc::syscall(
                        libc::SYS_ioprio_set,
                        IOPRIO_WHO_PROCESS,
                        0 as libc::c_int,
                        IOPRIO_DEFAULT_BE,
                    );
                }
            }
        }
    }
}

enum ArchiveEncoder<W: Write> {
    Zstd(zstd::stream::write::Encoder<'static, W>),
    Gzip(GzEncoder<W>),
}

impl<W: Write> Write for ArchiveEncoder<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Zstd(enc) => enc.write(buf),
            Self::Gzip(enc) => enc.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Zstd(enc) => enc.flush(),
            Self::Gzip(enc) => enc.flush(),
        }
    }
}

impl<W: Write> ArchiveEncoder<W> {
    fn finish(self) -> io::Result<W> {
        match self {
            Self::Zstd(enc) => enc.finish(),
            Self::Gzip(enc) => enc.finish(),
        }
    }
}

enum ArchiveDecoder<R: Read> {
    Zstd(zstd::stream::read::Decoder<'static, BufReader<R>>),
    Gzip(GzDecoder<R>),
}

impl<R: Read> Read for ArchiveDecoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Zstd(dec) => dec.read(buf),
            Self::Gzip(dec) => dec.read(buf),
        }
    }
}

fn open_decoder<R: Read>(codec: ArchiveCodec, reader: R) -> Result<ArchiveDecoder<R>, String> {
    match codec {
        ArchiveCodec::Zstd => zstd::stream::read::Decoder::new(reader)
            .map(ArchiveDecoder::Zstd)
            .map_err(|e| format!("Zstd cozumleyici baslatilamadi: {}", e)),
        ArchiveCodec::Gzip => Ok(ArchiveDecoder::Gzip(GzDecoder::new(reader))),
    }
}

/// Metadata for a single file stored in a full or incremental backup manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ManifestFileEntry {
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    source_archive: String,
}

/// Manifest embedded inside incremental/baseline archives and cached as `.spica-last-manifest.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupManifest {
    version: u32,
    mode: String,
    archive_name: String,
    base_archive: Option<String>,
    parent_archive: Option<String>,
    chain_depth: usize,
    worlds: Vec<String>,
    files: BTreeMap<String, ManifestFileEntry>,
}

/// Atomic publish/cancellation gate shared between the supervisor and the blocking archiver.
#[derive(Debug)]
pub struct BackupCancelGate {
    state: AtomicU8,
}

impl BackupCancelGate {
    pub fn new() -> Self {
        Self {
            state: AtomicU8::new(STATE_RUNNING),
        }
    }

    pub fn request_cancel(&self) -> bool {
        self.state
            .compare_exchange(
                STATE_RUNNING,
                STATE_CANCELLED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::SeqCst) == STATE_CANCELLED
    }

    pub fn try_begin_publish(&self) -> bool {
        self.state
            .compare_exchange(
                STATE_RUNNING,
                STATE_PUBLISHING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }
}

impl Default for BackupCancelGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Summary returned after a successful zero-JVM-overhead Rust world backup.
#[derive(Debug, Clone)]
pub struct BackupOutcome {
    pub archive_path: PathBuf,
    pub size_bytes: u64,
    pub files_archived: usize,
    pub files_skipped_unchanged: usize,
    pub is_incremental: bool,
    pub duration_ms: u64,
    pub worlds_included: Vec<String>,
    pub rotated_deleted: usize,
}

/// Reader wrapper that aborts mid-file when `cancel_gate` is cancelled so `:stop`/`:restart`/crash
/// terminates archiving AND integrity verification promptly without waiting for large `.mca` files.
struct CancellableFileReader<'a> {
    inner: File,
    cancel_gate: &'a BackupCancelGate,
}

impl<'a> Read for CancellableFileReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel_gate.is_cancelled() {
            // R2 CRITICAL: MUST NOT return ErrorKind::Interrupted because std::io::copy
            // (used inside tar::Builder::append_data and decompression drain) retries Interrupted forever!
            return Err(io::Error::new(io::ErrorKind::Other, BACKUP_CANCELLED_ERR));
        }
        self.inner.read(buf)
    }
}

/// Converts Unix epoch seconds into a sortable UTC timestamp (`YYYYMMDD-HHMMSS`)
/// without external date/time dependencies (Howard Hinnant civil-from-days algorithm).
fn format_utc_timestamp(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = epoch_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }

    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        y, m, d, hour, minute, second
    )
}

fn system_time_parts(t: Option<SystemTime>) -> (u64, u32) {
    t.and_then(|st| st.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0))
}

fn resolve_backup_dir(work_dir: &Path, backup_dir: &str) -> PathBuf {
    let p = Path::new(backup_dir);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        work_dir.join(p)
    }
}

fn snapshot_worlds(work_dir: &Path, cfg: &BackupConfig) -> Result<Vec<String>, String> {
    let mut worlds = Vec::new();
    for world in &cfg.worlds {
        let name = world.trim();
        let path = Path::new(name);
        if name.is_empty()
            || !path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(format!("Snapshot dunya yolu goreli olmalidir: {world}"));
        }
        if work_dir.join(path).is_dir() {
            if !worlds.iter().any(|previous| previous == name) {
                worlds.push(name.to_string());
            }
        } else if cfg.require_all_worlds {
            return Err(format!("Snapshot icin gerekli dunya eksik: {name}"));
        }
    }
    if worlds.is_empty() {
        return Err("Snapshot icin dunya dizini bulunamadi.".into());
    }
    Ok(worlds)
}

fn validate_snapshot(
    work_dir: &Path,
    snapshot_dir: &Path,
    worlds: &[String],
) -> Result<PathBuf, String> {
    let root = fs::canonicalize(snapshot_dir)
        .map_err(|err| format!("Snapshot dizini acilamadi: {err}"))?;
    for name in worlds {
        let live = fs::canonicalize(work_dir.join(name))
            .map_err(|err| format!("Canli dunya dogrulanamadi ({name}): {err}"))?;
        let saved = fs::canonicalize(root.join(name))
            .map_err(|err| format!("Snapshot dunyasi eksik ({name}): {err}"))?;
        if !saved.is_dir()
            || saved == root
            || !saved.starts_with(&root)
            || saved.starts_with(&live)
            || live.starts_with(&saved)
        {
            return Err(format!("Snapshot dunyasi ayri bir kaynak degil: {name}"));
        }
        if !saved.join("level.dat").is_file() {
            return Err(format!("Snapshot dunyasinda level.dat eksik: {name}"));
        }
        for entry in WalkDir::new(&saved).follow_links(false) {
            let entry = entry.map_err(|err| format!("Snapshot taranamadi ({name}): {err}"))?;
            if entry.file_type().is_symlink() {
                return Err(format!(
                    "Snapshot kaynakta sembolik baglanti var: {}",
                    entry.path().display()
                ));
            }
        }
    }
    Ok(root)
}

async fn snapshot_provider(
    command: &[String],
    operation: &str,
    source: &Path,
    snapshot: &Path,
    worlds: &[String],
) -> Result<(), String> {
    let (program, args) = command
        .split_first()
        .ok_or("Canli yedek icin backup.snapshot_command gerekli.")?;
    let mut child = Command::new(program)
        .args(args)
        .arg(operation)
        .arg(source)
        .arg(snapshot)
        .args(worlds)
        .current_dir(source)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| format!("Snapshot saglayici ({operation}) baslatilamadi: {err}"))?;
    match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!(
            "Snapshot saglayici ({operation}) basarisiz: {status}"
        )),
        Ok(Err(err)) => Err(format!(
            "Snapshot saglayici ({operation}) beklenemedi: {err}"
        )),
        Err(_) => {
            let _ = child.kill().await;
            Err(format!(
                "Snapshot saglayici ({operation}) zaman asimina ugradi."
            ))
        }
    }
}

/// The provider owns the immutable point-in-time view. The archive worker only reads that view.
pub async fn create_snapshot_backup(
    work_dir: &Path,
    config: &BackupConfig,
    checkpoint_id: &str,
    cancel_gate: Arc<BackupCancelGate>,
) -> Result<BackupOutcome, String> {
    if config.snapshot_command.is_empty() {
        return Err("Canli yedek icin backup.snapshot_command gerekli.".into());
    }
    let work_dir = fs::canonicalize(work_dir).map_err(|err| err.to_string())?;
    let worlds = snapshot_worlds(&work_dir, config)?;
    let backup_dir = resolve_backup_dir(&work_dir, &config.backup_dir);
    fs::create_dir_all(&backup_dir).map_err(|err| err.to_string())?;
    let backup_dir = fs::canonicalize(backup_dir).map_err(|err| err.to_string())?;
    let snapshot_dir = backup_dir.join(format!(".spica-snapshot-{checkpoint_id}"));
    for world in &worlds {
        let live = fs::canonicalize(work_dir.join(world)).map_err(|err| err.to_string())?;
        if backup_dir.starts_with(&live) {
            return Err(format!("backup_dir canli dunya dizininde olamaz: {world}"));
        }
    }
    fs::create_dir(&snapshot_dir).map_err(|err| err.to_string())?;

    let capture = snapshot_provider(
        &config.snapshot_command,
        "create",
        &work_dir,
        &snapshot_dir,
        &worlds,
    );
    let cancelled = async {
        while !cancel_gate.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(BACKUP_CANCELLED_ERR.to_string())
    };
    let result = match tokio::select! { result = capture => result, result = cancelled => result } {
        Ok(()) if !cancel_gate.is_cancelled() => {
            let mut archive_cfg = config.clone();
            archive_cfg.backup_dir = backup_dir.to_string_lossy().into_owned();
            archive_cfg.worlds = worlds.clone();
            archive_cfg.require_all_worlds = true;
            let live = work_dir.clone();
            let mounted = snapshot_dir.clone();
            tokio::task::spawn_blocking(move || {
                let snapshot =
                    validate_snapshot(&live, &mounted.join("view"), &archive_cfg.worlds)?;
                create_world_backup_cancellable(&snapshot, &archive_cfg, &cancel_gate)
            })
            .await
            .unwrap_or_else(|err| Err(format!("Snapshot arsivleme gorevi basarisiz: {err}")))
        }
        Ok(()) => Err(BACKUP_CANCELLED_ERR.to_string()),
        Err(err) => Err(err),
    };

    let release = snapshot_provider(
        &config.snapshot_command,
        "release",
        &work_dir,
        &snapshot_dir,
        &worlds,
    )
    .await;
    if let Err(err) = release {
        eprintln!(
            "[SpicaBackup] Snapshot temizlenemedi ({}): {err}",
            snapshot_dir.display()
        );
    } else if let Err(err) = fs::remove_dir(&snapshot_dir) {
        if err.kind() != io::ErrorKind::NotFound {
            eprintln!(
                "[SpicaBackup] Snapshot dizini silinemedi ({}): {err}",
                snapshot_dir.display()
            );
        }
    }
    result
}

fn is_session_lock(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.eq_ignore_ascii_case("session.lock"))
        .unwrap_or(false)
}

fn verify_archive_integrity(
    archive_path: &Path,
    codec: ArchiveCodec,
    expected_entries: usize,
    cancel_gate: &BackupCancelGate,
) -> Result<(), String> {
    if cancel_gate.is_cancelled() {
        return Err(BACKUP_CANCELLED_ERR.to_string());
    }
    let file = File::open(archive_path)
        .map_err(|e| format!("Yedek butunluk kontrolunde acilamadi: {}", e))?;
    let cancellable = CancellableFileReader {
        inner: file,
        cancel_gate,
    };
    let decoder = open_decoder(codec, cancellable)?;
    let mut archive = tar::Archive::new(decoder);
    let mut count = 0usize;
    let entries = archive.entries().map_err(|e| {
        if cancel_gate.is_cancelled() {
            BACKUP_CANCELLED_ERR.to_string()
        } else {
            format!("Yedek TAR akisi bozuk: {}", e)
        }
    })?;
    for entry_res in entries {
        if cancel_gate.is_cancelled() {
            return Err(BACKUP_CANCELLED_ERR.to_string());
        }
        let _entry = entry_res.map_err(|e| {
            if cancel_gate.is_cancelled() {
                BACKUP_CANCELLED_ERR.to_string()
            } else {
                format!("Yedek icinde bozuk kayit: {}", e)
            }
        })?;
        count += 1;
    }
    if count != expected_entries {
        return Err(format!(
            "Yedek butunluk uyusmazligi: beklenen={}, bulunan={}",
            expected_entries, count
        ));
    }
    // Drain the remaining compressed stream to EOF so Zstd/GZIP verifies frame checksums/CRC32
    let mut decoder = archive.into_inner();
    io::copy(&mut decoder, &mut io::sink()).map_err(|e| {
        if cancel_gate.is_cancelled() {
            BACKUP_CANCELLED_ERR.to_string()
        } else {
            format!("Yedek sikistirma butunluk/kuyruk dogrulamasi basarisiz: {}", e)
        }
    })?;
    Ok(())
}

fn load_valid_previous_manifest(
    backup_dir: &Path,
    worlds: &[String],
    full_backup_every: usize,
) -> Option<BackupManifest> {
    let raw = fs::read_to_string(backup_dir.join(LAST_MANIFEST_FILE)).ok()?;
    let prev: BackupManifest = serde_json::from_str(&raw).ok()?;
    if prev.version != 1 || prev.worlds != worlds {
        return None;
    }
    if prev.chain_depth + 1 >= full_backup_every.max(1) {
        return None;
    }
    if !backup_dir.join(&prev.archive_name).is_file() {
        return None;
    }
    if let Some(base) = &prev.base_archive {
        if !backup_dir.join(base).is_file() {
            return None;
        }
    }
    // Ensure every archive referenced by the previous manifest still exists on disk
    let mut checked: BTreeSet<&str> = BTreeSet::new();
    for entry in prev.files.values() {
        if checked.insert(entry.source_archive.as_str())
            && !backup_dir.join(&entry.source_archive).is_file()
        {
            return None;
        }
    }
    Some(prev)
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), seq));
    let payload = serde_json::to_vec_pretty(value)
        .map_err(|e| format!("JSON serilestirme hatasi: {}", e))?;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("Gecici JSON olusturulamadi ({}): {}", tmp.display(), e))?;
    f.write_all(&payload)
        .and_then(|_| f.sync_all())
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Gecici JSON yazilamadi ({}): {}", tmp.display(), e)
        })?;
    drop(f);
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("JSON tasinamadi ({}): {}", path.display(), e)
    })
}

fn load_chain_index(backup_dir: &Path) -> BTreeMap<String, Vec<String>> {
    fs::read_to_string(backup_dir.join(CHAIN_INDEX_FILE))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Non-cancellable convenience wrapper used by tests and offline utilities.
#[allow(dead_code)]
pub fn create_world_backup(work_dir: &Path, cfg: &BackupConfig) -> Result<BackupOutcome, String> {
    let never_cancel = BackupCancelGate::new();
    create_world_backup_cancellable(work_dir, cfg, &never_cancel)
}

/// Archives configured Minecraft world directories under `work_dir` into a collision-proof,
/// strictly sortable, fsynced, integrity-verified `.tar.zst` or `.tar.gz` file inside `cfg.backup_dir`.
///
/// Features:
/// - Low CPU & disk I/O thread priority guard (`cfg.low_priority`) to protect Minecraft tick p99
/// - Fast `zstd` (default) or `gzip` compression
/// - Optional incremental mode (`cfg.incremental`) skipping unchanged `.mca`/world files via stat check
/// - Chain-aware rotation so incremental ancestors are never orphaned
/// - Mid-read TOCTOU-safe cancellation and fail-closed torn-snapshot detection
pub fn create_world_backup_cancellable(
    work_dir: &Path,
    cfg: &BackupConfig,
    cancel_gate: &BackupCancelGate,
) -> Result<BackupOutcome, String> {
    if cancel_gate.is_cancelled() {
        return Err(BACKUP_CANCELLED_ERR.to_string());
    }

    let _prio_guard = LowPriorityGuard::enter(cfg.low_priority);
    let started = Instant::now();
    let backup_dir = resolve_backup_dir(work_dir, &cfg.backup_dir);
    fs::create_dir_all(&backup_dir).map_err(|e| {
        format!(
            "Yedek dizini olusturulamadi ({}): {}",
            backup_dir.display(),
            e
        )
    })?;

    let canon_backup_dir = fs::canonicalize(&backup_dir).unwrap_or_else(|_| backup_dir.clone());

    let mut existing_worlds: Vec<(String, PathBuf)> = Vec::new();
    let mut missing_worlds: Vec<String> = Vec::new();
    for world_name in &cfg.worlds {
        let trimmed = world_name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let world_path = work_dir.join(trimmed);
        if world_path.is_dir() {
            let canon_world = fs::canonicalize(&world_path).unwrap_or_else(|_| world_path.clone());
            if canon_backup_dir.starts_with(&canon_world) {
                return Err(format!(
                    "Guvenlik hatasi: backup_dir ('{}') kaynak dunya dizini ('{}') icinde olamaz.",
                    backup_dir.display(),
                    world_path.display()
                ));
            }
            existing_worlds.push((trimmed.to_string(), world_path));
        } else {
            missing_worlds.push(trimmed.to_string());
        }
    }

    if cfg.require_all_worlds && !missing_worlds.is_empty() {
        return Err(format!(
            "Yedekleme iptal edildi: require_all_worlds=true ancak eksik dunya klasorleri var: {:?}",
            missing_worlds
        ));
    }

    if existing_worlds.is_empty() {
        return Err(format!(
            "Yedeklenecek dunya klasoru bulunamadi (work_dir={}, arananlar={:?}).",
            work_dir.display(),
            cfg.worlds
        ));
    }

    let codec = ArchiveCodec::from_config(&cfg.compression);
    let world_names: Vec<String> = existing_worlds.iter().map(|(n, _)| n.clone()).collect();
    let prev_manifest = if cfg.incremental {
        load_valid_previous_manifest(&backup_dir, &world_names, cfg.full_backup_every)
    } else {
        None
    };
    let is_incremental = prev_manifest.is_some();

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let epoch_secs = now.as_secs();
    let millis = now.subsec_millis();
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = format_utc_timestamp(epoch_secs);

    let mode_tag = if cfg.incremental {
        if is_incremental {
            "-inc"
        } else {
            "-full"
        }
    } else {
        ""
    };

    let final_filename = format!(
        "{}{}-{:03}-{:06}{}{}",
        BACKUP_PREFIX,
        stamp,
        millis,
        seq,
        mode_tag,
        codec.suffix()
    );
    let final_path = backup_dir.join(&final_filename);

    let tmp_path = backup_dir.join(format!(
        ".spica-tmp-{}-{}-{}{}.tmp",
        std::process::id(),
        epoch_secs,
        seq,
        codec.suffix()
    ));

    let mut files_archived = 0usize;
    let mut files_skipped_unchanged = 0usize;
    let mut tar_entries_written = 0usize;
    let mut worlds_included = Vec::with_capacity(existing_worlds.len());
    let mut manifest_files: BTreeMap<String, ManifestFileEntry> = BTreeMap::new();

    let write_res: Result<Option<BackupManifest>, String> = (|| {
        let tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| {
                format!(
                    "Gecici yedek dosyasi olusturulamadi ({}): {}",
                    tmp_path.display(),
                    e
                )
            })?;
        let buffered = BufWriter::with_capacity(256 * 1024, tmp_file);
        let encoder = match codec {
            ArchiveCodec::Zstd => {
                let level = cfg.compression_level.clamp(1, 19) as i32;
                let mut enc = zstd::stream::write::Encoder::new(buffered, level)
                    .map_err(|e| format!("Zstd kodlayici baslatilamadi: {}", e))?;
                let _ = enc.include_checksum(true);
                ArchiveEncoder::Zstd(enc)
            }
            ArchiveCodec::Gzip => {
                let level = cfg.compression_level.clamp(1, 9);
                ArchiveEncoder::Gzip(GzEncoder::new(buffered, GzCompression::new(level)))
            }
        };
        let mut tar_builder = tar::Builder::new(encoder);

        for (world_name, world_path) in &existing_worlds {
            if cancel_gate.is_cancelled() {
                return Err(BACKUP_CANCELLED_ERR.to_string());
            }
            worlds_included.push(world_name.clone());
            for entry_res in WalkDir::new(world_path).follow_links(false) {
                if cancel_gate.is_cancelled() {
                    return Err(BACKUP_CANCELLED_ERR.to_string());
                }
                let entry = entry_res.map_err(|e| {
                    format!(
                        "Dunya dizini taranirken okuma hatasi ({}): {}",
                        world_path.display(),
                        e
                    )
                })?;
                let entry_path = entry.path();
                if is_session_lock(entry_path) {
                    continue;
                }
                if !entry.file_type().is_file() {
                    continue;
                }
                let rel = entry_path.strip_prefix(world_path).map_err(|e| {
                    format!(
                        "Goreli dosya yolu hesaplanamadi ({}): {}",
                        entry_path.display(),
                        e
                    )
                })?;
                let archive_rel = Path::new(world_name).join(rel);
                let rel_key = archive_rel.to_string_lossy().replace('\\', "/");

                // Incremental fast path: check stat metadata before even opening the file
                if let Some(prev) = &prev_manifest {
                    let meta = fs::metadata(entry_path).map_err(|e| {
                        format!(
                            "Dosya metadatasi okunamadi ({}): {}",
                            entry_path.display(),
                            e
                        )
                    })?;
                    let len = meta.len();
                    let (m_secs, m_nanos) = system_time_parts(meta.modified().ok());
                    if let Some(prev_entry) = prev.files.get(&rel_key) {
                        if prev_entry.size == len
                            && prev_entry.mtime_secs == m_secs
                            && prev_entry.mtime_nanos == m_nanos
                        {
                            manifest_files.insert(rel_key, prev_entry.clone());
                            files_skipped_unchanged += 1;
                            continue;
                        }
                    }
                }

                let src_file = File::open(entry_path)
                    .map_err(|e| format!("Dosya acilamadi ({}): {}", entry_path.display(), e))?;
                let meta = src_file.metadata().map_err(|e| {
                    format!(
                        "Dosya metadatasi okunamadi ({}): {}",
                        entry_path.display(),
                        e
                    )
                })?;
                let pre_len = meta.len();
                let pre_mtime = meta.modified().ok();

                let mut header = tar::Header::new_gnu();
                header.set_metadata(&meta);
                header.set_cksum();

                let mut reader = CancellableFileReader {
                    inner: src_file,
                    cancel_gate,
                };
                if let Err(err) = tar_builder.append_data(&mut header, &archive_rel, &mut reader) {
                    if cancel_gate.is_cancelled() {
                        return Err(BACKUP_CANCELLED_ERR.to_string());
                    }
                    return Err(format!(
                        "Dosya arsivlenemedi ({}): {}",
                        entry_path.display(),
                        err
                    ));
                }

                // R3: Detect concurrent third-party world writes or file deletion/replacement mid-copy
                let post_meta = fs::metadata(entry_path).map_err(|e| {
                    format!(
                        "Tutarsiz snapshot tespit edildi: '{}' arsivleme sirasinda silindi veya erisilemez oldu ({}); yedek iptal edildi.",
                        entry_path.display(),
                        e
                    )
                })?;
                let post_len = post_meta.len();
                let post_mtime = post_meta.modified().ok();
                if post_len != pre_len || post_mtime != pre_mtime {
                    return Err(format!(
                        "Tutarsiz snapshot tespit edildi: '{}' arsivleme sirasinda degisti (len {}->{}); yedek iptal edildi.",
                        entry_path.display(),
                        pre_len,
                        post_len
                    ));
                }

                if cfg.incremental {
                    let (m_secs, m_nanos) = system_time_parts(pre_mtime);
                    manifest_files.insert(
                        rel_key,
                        ManifestFileEntry {
                            size: pre_len,
                            mtime_secs: m_secs,
                            mtime_nanos: m_nanos,
                            source_archive: final_filename.clone(),
                        },
                    );
                }
                files_archived += 1;
                tar_entries_written += 1;
            }
        }

        if cancel_gate.is_cancelled() {
            return Err(BACKUP_CANCELLED_ERR.to_string());
        }

        let built_manifest = if cfg.incremental {
            let (base_archive, parent_archive, chain_depth) = match &prev_manifest {
                Some(prev) => (
                    Some(
                        prev.base_archive
                            .clone()
                            .unwrap_or_else(|| prev.archive_name.clone()),
                    ),
                    Some(prev.archive_name.clone()),
                    prev.chain_depth + 1,
                ),
                None => (None, None, 0),
            };
            let manifest = BackupManifest {
                version: 1,
                mode: if is_incremental {
                    "incremental".to_string()
                } else {
                    "full".to_string()
                },
                archive_name: final_filename.clone(),
                base_archive,
                parent_archive,
                chain_depth,
                worlds: worlds_included.clone(),
                files: manifest_files,
            };
            let manifest_bytes = serde_json::to_vec_pretty(&manifest)
                .map_err(|e| format!("Manifest serilestirilemedi: {}", e))?;
            let mut m_header = tar::Header::new_gnu();
            m_header.set_size(manifest_bytes.len() as u64);
            m_header.set_mode(0o644);
            m_header.set_mtime(epoch_secs);
            m_header.set_cksum();
            tar_builder
                .append_data(&mut m_header, MANIFEST_ENTRY_NAME, manifest_bytes.as_slice())
                .map_err(|e| format!("Manifest arsivlenemedi: {}", e))?;
            tar_entries_written += 1;
            Some(manifest)
        } else {
            None
        };

        let encoder = tar_builder
            .into_inner()
            .map_err(|e| format!("TAR akisi sonlandirilamadi: {}", e))?;
        let mut buffered = encoder
            .finish()
            .map_err(|e| format!("Sikistirma sonlandirilamadi: {}", e))?;
        buffered
            .flush()
            .map_err(|e| format!("Yedek tamponu diske yazilamadi: {}", e))?;
        let raw_file = buffered
            .into_inner()
            .map_err(|e| format!("Yedek dosya tutamaci alinamadi: {}", e))?;
        raw_file
            .sync_all()
            .map_err(|e| format!("Yedek dosyasi diske esitlenemedi (fsync): {}", e))?;
        Ok(built_manifest)
    })();

    let built_manifest = match write_res {
        Ok(m) => m,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    if cancel_gate.is_cancelled() {
        let _ = fs::remove_file(&tmp_path);
        return Err(BACKUP_CANCELLED_ERR.to_string());
    }

    // Verify full archive readability & exact entry count BEFORE publishing and BEFORE rotating
    if let Err(verify_err) =
        verify_archive_integrity(&tmp_path, codec, tar_entries_written, cancel_gate)
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(verify_err);
    }

    // Atomic TOCTOU-free publish gate: if supervisor already cancelled, abort and delete .tmp
    if !cancel_gate.try_begin_publish() {
        let _ = fs::remove_file(&tmp_path);
        return Err(BACKUP_CANCELLED_ERR.to_string());
    }

    fs::rename(&tmp_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "Gecici yedek nihai ada tasinamadi ({} -> {}): {}",
            tmp_path.display(),
            final_path.display(),
            e
        )
    })?;

    if let Some(manifest) = &built_manifest {
        let deps: Vec<String> = manifest
            .files
            .values()
            .map(|f| f.source_archive.clone())
            .filter(|a| a != &manifest.archive_name)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut chain_index = load_chain_index(&backup_dir);
        chain_index.insert(manifest.archive_name.clone(), deps);
        let _ = atomic_write_json(&backup_dir.join(CHAIN_INDEX_FILE), &chain_index);
        let _ = atomic_write_json(&backup_dir.join(LAST_MANIFEST_FILE), manifest);
    }

    // R11: Sync backup directory entry on Unix BEFORE rotating/deleting older archives
    #[cfg(unix)]
    {
        let dir_handle = File::open(&backup_dir).map_err(|e| {
            format!(
                "Yedek dizini fsync icin acilamadi (eski yedekler korundu): {}",
                e
            )
        })?;
        dir_handle.sync_all().map_err(|e| {
            format!(
                "Yedek dizini diske esitlenemedi (eski yedekler korundu): {}",
                e
            )
        })?;
    }

    let size_bytes = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
    let rotated_deleted = rotate_old_backups(&backup_dir, cfg.keep_last);
    let duration_ms = started.elapsed().as_millis() as u64;

    Ok(BackupOutcome {
        archive_path: final_path,
        size_bytes,
        files_archived,
        files_skipped_unchanged,
        is_incremental,
        duration_ms,
        worlds_included,
        rotated_deleted,
    })
}

/// Keeps at most `keep_last` newest `spica-backup-*.tar.{zst,gz}` archives in `backup_dir`
/// while preserving any older baseline/parent archives still referenced by a retained incremental
/// backup chain. Never touches unrelated files.
pub fn rotate_old_backups(backup_dir: &Path, keep_last: usize) -> usize {
    let keep = keep_last.max(1);
    let Ok(entries) = fs::read_dir(backup_dir) else {
        return 0;
    };

    let mut archives: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if is_backup_archive_name(name) {
            archives.push((name.to_string(), path));
        }
    }

    // Lexicographical descending order places newest YYYYMMDD-HHMMSS-mmm-SSSSSS archives first
    archives.sort_by(|a, b| b.0.cmp(&a.0));

    let mut chain_index = load_chain_index(backup_dir);
    let mut protected: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = Vec::new();
    for (name, _) in archives.iter().take(keep) {
        if protected.insert(name.clone()) {
            queue.push(name.clone());
        }
    }
    // Transitive closure of dependencies for retained incremental backups
    while let Some(name) = queue.pop() {
        if let Some(deps) = chain_index.get(&name) {
            for dep in deps {
                if protected.insert(dep.clone()) {
                    queue.push(dep.clone());
                }
            }
        }
    }

    let mut deleted = 0usize;
    for (name, old_path) in archives {
        if protected.contains(&name) {
            continue;
        }
        if fs::remove_file(old_path).is_ok() {
            chain_index.remove(&name);
            deleted += 1;
        }
    }
    if deleted > 0 && backup_dir.join(CHAIN_INDEX_FILE).is_file() {
        let _ = atomic_write_json(&backup_dir.join(CHAIN_INDEX_FILE), &chain_index);
    }
    deleted
}

fn safe_relative_extract_path(dest_dir: &Path, rel_path: &Path) -> Result<PathBuf, String> {
    let mut out = dest_dir.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "Guvenlik hatasi: arsiv icinde gecersiz yol tespit edildi: {}",
                    rel_path.display()
                ))
            }
        }
    }
    Ok(out)
}

fn read_manifest_from_archive(archive_path: &Path) -> Result<Option<BackupManifest>, String> {
    let codec = ArchiveCodec::from_path(archive_path)?;
    let file = File::open(archive_path)
        .map_err(|e| format!("Yedek arsivi acilamadi ({}): {}", archive_path.display(), e))?;
    let decoder = open_decoder(codec, file)?;
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|e| format!("TAR kayitlari okunamadi: {}", e))?;
    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("TAR kaydi bozuk: {}", e))?;
        let path = entry
            .path()
            .map_err(|e| format!("TAR yolu okunamadi: {}", e))?;
        if path.to_string_lossy() == MANIFEST_ENTRY_NAME {
            let mut raw = Vec::new();
            entry
                .read_to_end(&mut raw)
                .map_err(|e| format!("Manifest okunamadi: {}", e))?;
            let manifest: BackupManifest = serde_json::from_slice(&raw)
                .map_err(|e| format!("Manifest ayristirilamadi: {}", e))?;
            return Ok(Some(manifest));
        }
    }
    Ok(None)
}

/// Restores a full or incremental `.tar.zst` / `.tar.gz` backup archive into `dest_dir`.
/// For incremental archives, automatically resolves unchanged files from ancestor archives
/// in the same backup directory to reconstruct the exact point-in-time world state.
pub fn restore_backup_archive(archive_path: &Path, dest_dir: &Path) -> Result<usize, String> {
    fs::create_dir_all(dest_dir).map_err(|e| {
        format!(
            "Hedef geri yukleme dizini olusturulamadi ({}): {}",
            dest_dir.display(),
            e
        )
    })?;

    if let Some(manifest) = read_manifest_from_archive(archive_path)? {
        let backup_dir = archive_path
            .parent()
            .ok_or_else(|| "Yedek arsiv dizini belirlenemedi.".to_string())?;
        let mut wanted_by_archive: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (rel_key, entry) in &manifest.files {
            wanted_by_archive
                .entry(entry.source_archive.clone())
                .or_default()
                .insert(rel_key.clone());
        }

        let mut extracted = 0usize;
        for (src_name, wanted) in wanted_by_archive {
            let src_path = backup_dir.join(&src_name);
            let codec = ArchiveCodec::from_path(&src_path)?;
            let file = File::open(&src_path).map_err(|e| {
                format!(
                    "Artimli zincir arsivi bulunamadi veya acilamadi ({}): {}",
                    src_path.display(),
                    e
                )
            })?;
            let decoder = open_decoder(codec, file)?;
            let mut archive = tar::Archive::new(decoder);
            let entries = archive
                .entries()
                .map_err(|e| format!("Arsiv kayitlari okunamadi ({}): {}", src_name, e))?;
            for entry_res in entries {
                let mut entry = entry_res.map_err(|e| format!("Arsiv kaydi bozuk: {}", e))?;
                let rel_path = entry
                    .path()
                    .map_err(|e| format!("Arsiv yolu okunamadi: {}", e))?
                    .into_owned();
                let key = rel_path.to_string_lossy().replace('\\', "/");
                if !wanted.contains(&key) {
                    continue;
                }
                let out_path = safe_relative_extract_path(dest_dir, &rel_path)?;
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("Dizin olusturulamadi: {}", e))?;
                }
                let mut out_file = File::create(&out_path)
                    .map_err(|e| format!("Dosya yazilamadi ({}): {}", out_path.display(), e))?;
                io::copy(&mut entry, &mut out_file)
                    .map_err(|e| format!("Dosya cikarilamadi ({}): {}", out_path.display(), e))?;
                extracted += 1;
            }
        }
        if extracted != manifest.files.len() {
            return Err(format!(
                "Geri yukleme eksik kaldi: beklenen={}, cikarilan={}",
                manifest.files.len(),
                extracted
            ));
        }
        return Ok(extracted);
    }

    // Standard full archive (no embedded manifest)
    let codec = ArchiveCodec::from_path(archive_path)?;
    let file = File::open(archive_path)
        .map_err(|e| format!("Yedek arsivi acilamadi ({}): {}", archive_path.display(), e))?;
    let decoder = open_decoder(codec, file)?;
    let mut archive = tar::Archive::new(decoder);
    let mut extracted = 0usize;
    let entries = archive
        .entries()
        .map_err(|e| format!("TAR kayitlari okunamadi: {}", e))?;
    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("TAR kaydi bozuk: {}", e))?;
        let rel_path = entry
            .path()
            .map_err(|e| format!("TAR yolu okunamadi: {}", e))?
            .into_owned();
        if rel_path.to_string_lossy() == MANIFEST_ENTRY_NAME {
            continue;
        }
        let out_path = safe_relative_extract_path(dest_dir, &rel_path)?;
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Dizin olusturulamadi: {}", e))?;
        }
        let mut out_file = File::create(&out_path)
            .map_err(|e| format!("Dosya yazilamadi ({}): {}", out_path.display(), e))?;
        io::copy(&mut entry, &mut out_file)
            .map_err(|e| format!("Dosya cikarilamadi ({}): {}", out_path.display(), e))?;
        extracted += 1;
    }
    Ok(extracted)
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    fn make_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "spica-backup-test-{}-{}-{}",
            label,
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_backup_creates_tar_gz_and_skips_session_lock() {
        let work_dir = make_temp_dir("archive-gz");
        let world_dir = work_dir.join("world");
        let region_dir = world_dir.join("region");
        fs::create_dir_all(&region_dir).expect("create world/region");

        fs::write(world_dir.join("level.dat"), b"fake-level-nbt-payload").expect("write level.dat");
        fs::write(region_dir.join("r.0.0.mca"), vec![0x5Au8; 4096]).expect("write region");
        fs::write(world_dir.join("session.lock"), b"LOCKED").expect("write session.lock");

        let cfg = BackupConfig {
            enabled: true,
            interval_minutes: 60,
            keep_last: 3,
            backup_dir: "backups".to_string(),
            worlds: vec!["world".to_string(), "world_nether".to_string()],
            require_all_worlds: false,
            compression: "gzip".to_string(),
            compression_level: 3,
            flush_wait_ms: 500,
            ..BackupConfig::default()
        };

        let outcome = create_world_backup(&work_dir, &cfg).expect("backup should succeed");
        assert!(outcome.archive_path.exists());
        assert!(outcome.archive_path.to_string_lossy().ends_with(".tar.gz"));
        assert_eq!(outcome.files_archived, 2);
        assert_eq!(outcome.worlds_included, vec!["world".to_string()]);
        assert!(outcome.size_bytes > 0);

        let file = File::open(&outcome.archive_path).expect("open archive");
        let gz = GzDecoder::new(file);
        let mut archive = tar::Archive::new(gz);
        let mut names = Vec::new();
        for entry in archive.entries().expect("read entries") {
            let e = entry.expect("valid entry");
            let p = e
                .path()
                .expect("entry path")
                .to_string_lossy()
                .replace('\\', "/");
            names.push(p);
        }
        assert!(names.contains(&"world/level.dat".to_string()));
        assert!(names.contains(&"world/region/r.0.0.mca".to_string()));
        assert!(!names.iter().any(|n| n.contains("session.lock")));

        let _ = fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn test_backup_creates_zstd_archive_by_default_and_restores_cleanly() {
        let work_dir = make_temp_dir("archive-zstd");
        let world_dir = work_dir.join("world");
        let region_dir = world_dir.join("region");
        fs::create_dir_all(&region_dir).unwrap();
        fs::write(world_dir.join("level.dat"), b"zstd-level-payload").unwrap();
        fs::write(region_dir.join("r.0.0.mca"), vec![0x3Cu8; 8192]).unwrap();

        let cfg = BackupConfig {
            worlds: vec!["world".to_string()],
            require_all_worlds: true,
            ..BackupConfig::default()
        };
        let outcome = create_world_backup(&work_dir, &cfg).expect("zstd backup should succeed");
        assert!(outcome.archive_path.to_string_lossy().ends_with(".tar.zst"));
        assert_eq!(outcome.files_archived, 2);
        assert!(!outcome.is_incremental);

        let restore_dir = work_dir.join("restored");
        let restored = restore_backup_archive(&outcome.archive_path, &restore_dir)
            .expect("restore zstd archive");
        assert_eq!(restored, 2);
        assert_eq!(
            fs::read(restore_dir.join("world/level.dat")).unwrap(),
            b"zstd-level-payload"
        );
        assert_eq!(
            fs::read(restore_dir.join("world/region/r.0.0.mca")).unwrap(),
            vec![0x3Cu8; 8192]
        );

        let _ = fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn test_incremental_backup_skips_unchanged_preserves_chain_and_restores_exact_state() {
        let work_dir = make_temp_dir("incremental-chain");
        let world_dir = work_dir.join("world");
        let region_dir = world_dir.join("region");
        fs::create_dir_all(&region_dir).unwrap();

        fs::write(world_dir.join("level.dat"), b"level-v1").unwrap();
        fs::write(region_dir.join("r.0.0.mca"), vec![0x11u8; 4096]).unwrap();
        fs::write(region_dir.join("r.1.0.mca"), vec![0x22u8; 4096]).unwrap();

        let cfg = BackupConfig {
            worlds: vec!["world".to_string()],
            require_all_worlds: true,
            compression: "zstd".to_string(),
            compression_level: 1,
            incremental: true,
            full_backup_every: 4,
            keep_last: 1,
            ..BackupConfig::default()
        };

        // 1) Full baseline backup
        let full = create_world_backup(&work_dir, &cfg).expect("baseline full backup");
        assert!(!full.is_incremental);
        assert_eq!(full.files_archived, 3);
        assert_eq!(full.files_skipped_unchanged, 0);

        // 2) Modify level.dat, delete r.1.0.mca, add r.2.0.mca, keep r.0.0.mca untouched
        fs::write(world_dir.join("level.dat"), b"level-v2-longer").unwrap();
        fs::remove_file(region_dir.join("r.1.0.mca")).unwrap();
        fs::write(region_dir.join("r.2.0.mca"), vec![0x33u8; 2048]).unwrap();

        let inc = create_world_backup(&work_dir, &cfg).expect("incremental backup");
        assert!(inc.is_incremental);
        assert_eq!(inc.files_archived, 2, "Only changed/new files should be archived");
        assert_eq!(
            inc.files_skipped_unchanged, 1,
            "Unchanged r.0.0.mca must be skipped"
        );
        // keep_last=1 MUST NOT delete the full baseline archive while inc depends on it!
        assert!(
            full.archive_path.exists(),
            "Chain-aware rotation must preserve base archive referenced by retained incremental backup"
        );
        assert!(inc.archive_path.exists());

        // 3) Restore from incremental archive and assert bit-exact world state
        let restore_dir = work_dir.join("restored-inc");
        let restored_count =
            restore_backup_archive(&inc.archive_path, &restore_dir).expect("restore incremental");
        assert_eq!(restored_count, 3);
        assert_eq!(
            fs::read(restore_dir.join("world/level.dat")).unwrap(),
            b"level-v2-longer"
        );
        assert_eq!(
            fs::read(restore_dir.join("world/region/r.0.0.mca")).unwrap(),
            vec![0x11u8; 4096]
        );
        assert_eq!(
            fs::read(restore_dir.join("world/region/r.2.0.mca")).unwrap(),
            vec![0x33u8; 2048]
        );
        assert!(
            !restore_dir.join("world/region/r.1.0.mca").exists(),
            "Deleted file must not reappear after incremental restore"
        );

        let _ = fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn test_backup_rotation_keeps_last_n() {
        let backup_dir = make_temp_dir("rotate");
        let names = [
            "spica-backup-20260101-010000-001-000001.tar.gz",
            "spica-backup-20260101-020000-001-000002.tar.zst",
            "spica-backup-20260101-030000-001-000003.tar.gz",
            "spica-backup-20260101-040000-001-000004.tar.zst",
            "spica-backup-20260101-050000-001-000005.tar.zst",
        ];
        for n in &names {
            fs::write(backup_dir.join(n), b"dummy").expect("write dummy backup");
        }
        fs::write(backup_dir.join("notes.txt"), b"keep-me").expect("write notes");

        let deleted = rotate_old_backups(&backup_dir, 2);
        assert_eq!(deleted, 3);
        assert!(backup_dir
            .join("spica-backup-20260101-050000-001-000005.tar.zst")
            .exists());
        assert!(backup_dir
            .join("spica-backup-20260101-040000-001-000004.tar.zst")
            .exists());
        assert!(!backup_dir
            .join("spica-backup-20260101-030000-001-000003.tar.gz")
            .exists());
        assert!(backup_dir.join("notes.txt").exists());

        let _ = fs::remove_dir_all(&backup_dir);
    }

    #[test]
    fn test_same_second_backup_rotation_keeps_newest() {
        let work_dir = make_temp_dir("same-second");
        let world_dir = work_dir.join("world");
        fs::create_dir_all(&world_dir).expect("create world");
        fs::write(world_dir.join("level.dat"), b"v1").expect("write v1");

        let cfg = BackupConfig {
            enabled: true,
            interval_minutes: 60,
            keep_last: 1,
            backup_dir: "backups".to_string(),
            worlds: vec!["world".to_string()],
            require_all_worlds: false,
            compression_level: 1,
            flush_wait_ms: 500,
            ..BackupConfig::default()
        };

        let first = create_world_backup(&work_dir, &cfg).expect("first backup");
        fs::write(world_dir.join("level.dat"), b"v2").expect("write v2");
        let second = create_world_backup(&work_dir, &cfg).expect("second backup");

        assert_ne!(first.archive_path, second.archive_path);
        assert!(
            !first.archive_path.exists(),
            "Older same-second backup must be rotated out"
        );
        assert!(
            second.archive_path.exists(),
            "Newer same-second backup must be preserved"
        );

        let _ = fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn test_backup_cancellation_cleans_tmp_and_preserves_old_backups() {
        let work_dir = make_temp_dir("cancel");
        let world_dir = work_dir.join("world");
        let backup_dir = work_dir.join("backups");
        fs::create_dir_all(&world_dir).expect("create world");
        fs::create_dir_all(&backup_dir).expect("create backups");
        fs::write(world_dir.join("level.dat"), b"data").expect("write level");
        let existing = backup_dir.join("spica-backup-20260101-010000-000-000001.tar.zst");
        fs::write(&existing, b"good-old-backup").expect("write old backup");

        let cfg = BackupConfig {
            enabled: true,
            interval_minutes: 60,
            keep_last: 1,
            backup_dir: "backups".to_string(),
            worlds: vec!["world".to_string()],
            require_all_worlds: false,
            compression_level: 3,
            flush_wait_ms: 500,
            ..BackupConfig::default()
        };

        let gate = BackupCancelGate::new();
        assert!(gate.request_cancel());
        assert!(!gate.try_begin_publish());
        let res = create_world_backup_cancellable(&work_dir, &cfg, &gate);
        assert!(res.is_err());
        assert!(
            existing.exists(),
            "Cancelled backup must never rotate/delete old backups"
        );
        let has_tmp = fs::read_dir(&backup_dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(
            !has_tmp,
            "Cancelled backup must leave zero .tmp files behind"
        );

        let _ = fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn test_backup_rejects_backup_dir_inside_world_dir_and_missing_required_worlds() {
        let work_dir = make_temp_dir("nested");
        let world_dir = work_dir.join("world");
        fs::create_dir_all(&world_dir).expect("create world");
        fs::write(world_dir.join("level.dat"), b"data").expect("write level");

        let nested_cfg = BackupConfig {
            enabled: true,
            interval_minutes: 60,
            keep_last: 3,
            backup_dir: "world/backups".to_string(),
            worlds: vec!["world".to_string()],
            require_all_worlds: false,
            compression_level: 3,
            flush_wait_ms: 500,
            ..BackupConfig::default()
        };
        let res = create_world_backup(&work_dir, &nested_cfg);
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("backup_dir"));

        let strict_cfg = BackupConfig {
            enabled: true,
            interval_minutes: 60,
            keep_last: 3,
            backup_dir: "backups".to_string(),
            worlds: vec!["world".to_string(), "world_nether".to_string()],
            require_all_worlds: true,
            compression_level: 3,
            flush_wait_ms: 500,
            ..BackupConfig::default()
        };
        let res_strict = create_world_backup(&work_dir, &strict_cfg);
        assert!(res_strict.is_err());
        assert!(res_strict.unwrap_err().contains("require_all_worlds"));

        let _ = fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn test_mid_read_cancellation_aborts_io_copy_immediately() {
        let work_dir = make_temp_dir("mid-cancel");
        let src_path = work_dir.join("big.bin");
        fs::write(&src_path, vec![0xABu8; 256 * 1024]).expect("write big file");

        let gate = BackupCancelGate::new();
        let file = File::open(&src_path).expect("open big file");
        let mut reader = CancellableFileReader {
            inner: file,
            cancel_gate: &gate,
        };

        let mut first = [0u8; 4096];
        assert_eq!(reader.read(&mut first).expect("initial read"), 4096);
        assert!(gate.request_cancel());

        let started = Instant::now();
        let copy_res = io::copy(&mut reader, &mut io::sink());
        assert!(
            copy_res.is_err(),
            "Mid-read cancel MUST error out of std::io::copy"
        );
        assert_eq!(copy_res.unwrap_err().kind(), io::ErrorKind::Other);
        assert!(
            started.elapsed().as_millis() < 250,
            "Mid-read cancel must abort immediately without retry spin"
        );

        let _ = fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn archives_validated_snapshot_bytes_instead_of_live_world() {
        let root = make_temp_dir("snapshot-source");
        let live = root.join("live");
        let mounted = root.join("snapshot");
        fs::create_dir_all(live.join("world")).unwrap();
        fs::create_dir_all(mounted.join("world")).unwrap();
        fs::write(live.join("world/level.dat"), b"new live state").unwrap();
        fs::write(mounted.join("world/level.dat"), b"snapshot checkpoint").unwrap();
        let config = BackupConfig {
            backup_dir: root.join("backups").to_string_lossy().into_owned(),
            worlds: vec!["world".into()],
            compression: "zstd".to_string(),
            ..BackupConfig::default()
        };
        let worlds = snapshot_worlds(&live, &config).unwrap();
        assert!(validate_snapshot(&live, &live, &worlds).is_err());
        let snapshot = validate_snapshot(&live, &mounted, &worlds).unwrap();
        let result = create_world_backup(&snapshot, &config).unwrap();
        let restore_dir = root.join("restored");
        restore_backup_archive(&result.archive_path, &restore_dir).unwrap();
        assert_eq!(
            fs::read(restore_dir.join("world/level.dat")).unwrap(),
            b"snapshot checkpoint"
        );
    }

    #[tokio::test]
    async fn live_backup_fails_closed_without_a_snapshot_provider() {
        let root = make_temp_dir("no-snapshot-provider");
        let config = BackupConfig::default();
        let error = create_snapshot_backup(
            &root,
            &config,
            &"a".repeat(64),
            Arc::new(BackupCancelGate::new()),
        )
        .await
        .unwrap_err();
        assert!(error.contains("snapshot_command"));
        assert!(!root.join("backups").exists());
    }
}
