//! Durable, content-free records for diagnosing request and ownership failures

use chrono::SecondsFormat;
use chrono::Utc;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

pub const SCHEMA_VERSION: u32 = 1;
pub const RETENTION_DAYS: u64 = 30;
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_EVENT_BYTES: usize = 256 * 1024;

static LOGS: OnceLock<Mutex<HashMap<PathBuf, DiagnosticsLog>>> = OnceLock::new();
static PROCESS_INSTANCE: OnceLock<String> = OnceLock::new();
static PROCESS_START: OnceLock<Instant> = OnceLock::new();
static BUILD: OnceLock<(codex_build_info::BuildInfo, Option<String>)> = OnceLock::new();

#[derive(Clone)]
pub struct DiagnosticsLog(Arc<LogState>);

impl std::fmt::Debug for DiagnosticsLog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DiagnosticsLog")
            .field("directory", &self.0.directory)
            .field("write_failures", &self.write_failures())
            .finish()
    }
}

struct LogState {
    directory: PathBuf,
    writer: Mutex<WriterState>,
    write_failures: AtomicU64,
}

#[derive(Default)]
struct WriterState {
    date: String,
    part: u32,
    initialized: bool,
    last_prune: Option<Instant>,
}

/// Keep provider-supplied identifiers bounded and exclude free-form text
pub fn identifier(value: &str) -> Option<String> {
    (value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:".contains(&b)))
    .then(|| value.to_owned())
}

pub fn directory(codex_home: &Path) -> PathBuf {
    codex_home.join("diagnostics")
}

pub fn process_instance() -> &'static str {
    PROCESS_INSTANCE.get_or_init(|| {
        format!(
            "{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        )
    })
}

impl DiagnosticsLog {
    pub fn new(codex_home: impl AsRef<Path>) -> Self {
        let home = codex_home.as_ref();
        let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
        let mut logs = LOGS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        logs.entry(home.clone())
            .or_insert_with(|| {
                Self(Arc::new(LogState {
                    directory: directory(&home),
                    writer: Mutex::new(WriterState::default()),
                    write_failures: AtomicU64::new(0),
                }))
            })
            .clone()
    }

    /// Callers supply identifiers, counters and classifications, never content
    pub fn record(&self, event: &str, fields: Value) {
        if let Err(error) = self.try_record(event, fields) {
            let failures = self.0.write_failures.fetch_add(1, Ordering::Relaxed) + 1;
            // A broken diagnostic path must neither abort work nor flood stderr
            if failures == 1 || failures.is_power_of_two() {
                tracing::warn!(
                    target: "codex_harness_diagnostics",
                    %error,
                    failures,
                    "durable harness diagnostic write failed"
                );
            }
        }
    }

    pub fn write_failures(&self) -> u64 {
        self.0.write_failures.load(Ordering::Relaxed)
    }

    fn try_record(&self, event: &str, mut fields: Value) -> io::Result<()> {
        redact_content(&mut fields);
        let mut writer = self
            .0
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        create_private_directory(&self.0.directory)?;
        if !writer.initialized {
            self.append(
                &mut writer,
                "process.started",
                json!({
                    "executable": std::env::current_exe().ok(),
                    "diagnostic_directory": self.0.directory,
                    "retention_days": RETENTION_DAYS,
                    "max_file_bytes": MAX_FILE_BYTES,
                    "max_total_bytes": MAX_TOTAL_BYTES,
                    "content_recorded": false,
                }),
            )?;
            writer.initialized = true;
        }
        let previous_date = writer.date.clone();
        let previous_part = writer.part;
        self.append(&mut writer, event, fields)?;
        if previous_date != writer.date
            || previous_part != writer.part
            || writer
                .last_prune
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(3600))
        {
            writer.last_prune = Some(Instant::now());
            let current = self.path_for(&writer);
            let removed = match prune(&self.0.directory, &current, SystemTime::now()) {
                Ok(removed) => removed,
                Err(error) => {
                    // The original record already reached the log
                    tracing::warn!(target: "codex_harness_diagnostics", %error, "diagnostic cleanup failed");
                    return Ok(());
                }
            };
            if removed.0 > 0 {
                self.append(
                    &mut writer,
                    "diagnostics.pruned",
                    json!({
                        "files_removed": removed.0,
                        "bytes_removed": removed.1,
                        "retention_days": RETENTION_DAYS,
                        "max_total_bytes": MAX_TOTAL_BYTES,
                    }),
                )?;
            }
        }
        Ok(())
    }

    fn path_for(&self, writer: &WriterState) -> PathBuf {
        self.0.directory.join(format!(
            "harness-{}-{}-{:04}.jsonl",
            writer.date,
            process_instance(),
            writer.part,
        ))
    }

    fn append(&self, writer: &mut WriterState, event: &str, fields: Value) -> io::Result<()> {
        let now = Utc::now();
        let date = now.format("%Y%m%d").to_string();
        if date != writer.date {
            writer.date = date;
            writer.part = 0;
        }
        let (build, build_id) = BUILD.get_or_init(|| {
            let info = codex_build_info::BuildInfo::get();
            let id = info
                .target()
                .and_then(|target| codex_build_info::build_id(info.build_commit(), target));
            (info, id)
        });
        let mut record = json!({
            "schema_version": SCHEMA_VERSION,
            "timestamp": now.to_rfc3339_opts(SecondsFormat::Millis, true),
            "timestamp_ms": now.timestamp_millis(),
            "monotonic_ms": PROCESS_START.get_or_init(Instant::now).elapsed().as_millis(),
            "pid": std::process::id(),
            "process_instance": process_instance(),
            "build": build,
            "build_id": build_id,
            "source_id": codex_build_info::harness_source_id(),
            "event": event,
            "prior_write_failures": self.write_failures(),
        });
        record["fields"] = fields;
        let mut bytes = serde_json::to_vec(&record)?;
        if bytes.len() > MAX_EVENT_BYTES {
            record["fields"] = json!({
                "omitted": true,
                "reason": "event_size_limit",
                "original_record_bytes": bytes.len(),
                "max_event_bytes": MAX_EVENT_BYTES,
            });
            bytes = serde_json::to_vec(&record)?;
        }
        bytes.push(b'\n');
        let mut path = self.path_for(writer);
        if fs::metadata(&path)
            .is_ok_and(|metadata| metadata.len() + bytes.len() as u64 > MAX_FILE_BYTES)
        {
            writer.part += 1;
            path = self.path_for(writer);
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Some filesystems require read access for a shared lock
            options
                .read(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let mut file = options.open(path)?;
        // Another process may have pruned the file between open and lock. Don't
        // report a successful append to an unlinked file.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            file.try_lock_shared()?;
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.nlink() != 1 {
                return Err(io::ErrorKind::NotFound.into());
            }
        }
        file.write_all(&bytes)
    }
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn redact_content(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                let lower;
                let name = if key.bytes().any(|byte| byte.is_ascii_uppercase()) {
                    lower = key.to_ascii_lowercase();
                    lower.as_str()
                } else {
                    key.as_str()
                };
                if matches!(
                    name,
                    "authorization"
                        | "api_key"
                        | "access_token"
                        | "refresh_token"
                        | "token"
                        | "password"
                        | "secret"
                        | "headers"
                        | "prompt"
                        | "messages"
                        | "body"
                        | "text"
                        | "delta"
                        | "raw_error"
                        | "request_body"
                        | "response_body"
                ) {
                    *value = Value::String("[omitted]".to_string());
                } else {
                    redact_content(value);
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(redact_content),
        _ => {}
    }
}

fn prune(directory: &Path, current: &Path, now: SystemTime) -> io::Result<(u64, u64)> {
    let mut files = Vec::new();
    let mut skipped = 0;
    for entry in fs::read_dir(directory)? {
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("harness-") || !name.ends_with(".jsonl") {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if metadata.is_file() {
            match metadata.modified() {
                Ok(modified) => files.push((modified, entry.path(), metadata.len())),
                Err(_) => skipped += 1,
            }
        }
    }
    if skipped != 0 {
        tracing::warn!(target: "codex_harness_diagnostics", skipped, "couldn't inspect some diagnostic logs");
    }
    prune_files(files, current, now)
}

fn prune_files(
    mut files: Vec<(SystemTime, PathBuf, u64)>,
    current: &Path,
    now: SystemTime,
) -> io::Result<(u64, u64)> {
    files.sort_unstable();
    let mut total = files.iter().map(|(_, _, size)| *size).sum::<u64>();
    let mut removed = (0, 0);
    let mut failed = 0;
    for (modified, path, size) in files {
        let expired = now
            .duration_since(modified)
            .is_ok_and(|age| age >= Duration::from_secs(RETENTION_DAYS * 86400));
        if path == current || (!expired && total <= MAX_TOTAL_BYTES) {
            continue;
        }
        match remove_idle_part(&path, modified, size) {
            Ok(true) => {
                removed.0 += 1;
                removed.1 += size;
            }
            Ok(false) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {
                failed += 1;
                continue;
            }
        }
        // A concurrent pruner's removal also counts against our stale total
        total = total.saturating_sub(size);
    }
    if failed != 0 {
        tracing::warn!(target: "codex_harness_diagnostics", failed, "couldn't prune some diagnostic logs");
    }
    Ok(removed)
}

fn remove_idle_part(path: &Path, modified: SystemTime, size: u64) -> io::Result<bool> {
    #[cfg(not(unix))]
    let _ = (modified, size);
    // Hold the lock through unlink. A second pruner may have removed this inode
    // and a writer may already be reusing the same pathname.
    #[cfg(unix)]
    let _guard = {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(false),
            Err(fs::TryLockError::Error(err)) => return Err(err),
        }
        let current = file.metadata()?;
        if current.nlink() != 1 || current.len() != size || current.modified()? != modified {
            return Ok(false);
        }
        file
    };
    fs::remove_file(path)?;
    Ok(true)
}
