//! Read-only, bounded collection of one session family and shared transport evidence

use anyhow::Context;
use chrono::DateTime;
use chrono::Utc;
use codex_state::SqliteConfig;
use codex_utils_absolute_path::AbsolutePathBuf;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use sqlx::Column;
use sqlx::Row;
use sqlx::Sqlite;
use sqlx::SqliteConnection;
use sqlx::Transaction;
use sqlx::TypeInfo;
use sqlx::ValueRef;
use sqlx::sqlite::SqliteRow;
use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fs;
use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use walkdir::WalkDir;

const MIB: usize = 1024 * 1024;
const MAX_LINE: usize = 32 * MIB;
const MAX_FILE: usize = 64 * MIB;
const MAX_DECOMPRESSED_SCAN: u64 = (512 * MIB) as u64;
const MANIFEST_BUDGET: usize = 256 * 1024;
const MANIFEST_NOTICE_BUDGET: usize = 128 * 1024;
const MANIFEST_FILES_BUDGET: usize = 120 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EvidenceClass {
    Metadata,
    GuardianFeedback,
    Harness,
    Logs,
    RootRollouts,
    ChildRollouts,
    RawLogs,
}

const EVIDENCE_CLASSES: [EvidenceClass; 7] = [
    EvidenceClass::Metadata,
    EvidenceClass::GuardianFeedback,
    EvidenceClass::Harness,
    EvidenceClass::Logs,
    EvidenceClass::RootRollouts,
    EvidenceClass::ChildRollouts,
    EvidenceClass::RawLogs,
];

impl EvidenceClass {
    fn name(self) -> &'static str {
        match self {
            Self::Metadata => "metadata",
            Self::GuardianFeedback => "guardian_feedback",
            Self::Harness => "harness",
            Self::Logs => "logs",
            Self::RootRollouts => "root_rollouts",
            Self::ChildRollouts => "child_rollouts",
            Self::RawLogs => "raw_logs",
        }
    }
}

#[derive(Default)]
struct ClassCoverage {
    reserved_bytes: usize,
    reserved_index_bytes: usize,
    archive_bytes: usize,
    index_bytes: usize,
    notice_events: u64,
    scanned_files: u64,
    parsed_records: u64,
    selected_records: u64,
    retained_records: u64,
    retained_bytes: u64,
    earliest_retained: Option<String>,
    latest_retained: Option<String>,
    selected_size_omitted_records: u64,
    oversized_scanned_records: u64,
}

impl ClassCoverage {
    fn observe(&mut self, coverage: &Value) {
        self.scanned_files = self.scanned_files.saturating_add(1);
        for (counter, key) in [
            (&mut self.parsed_records, "parsed_records"),
            (&mut self.selected_records, "selected_records"),
            (&mut self.retained_records, "archive_retained_records"),
            (&mut self.retained_bytes, "archive_retained_bytes"),
            (
                &mut self.selected_size_omitted_records,
                "selected_size_omitted_records",
            ),
            (
                &mut self.oversized_scanned_records,
                "oversized_scanned_records",
            ),
        ] {
            *counter = counter.saturating_add(coverage[key].as_u64().unwrap_or(0));
        }
        // Fixed-size aggregate coverage must not inherit arbitrary timestamp
        // strings from attachment content or consume the manifest reservation.
        if let Some(time) = normalized_timestamp(&coverage["earliest_archive_retained_timestamp"])
            && self
                .earliest_retained
                .as_ref()
                .is_none_or(|first| &time < first)
        {
            self.earliest_retained = Some(time);
        }
        if let Some(time) = normalized_timestamp(&coverage["latest_archive_retained_timestamp"])
            && self
                .latest_retained
                .as_ref()
                .is_none_or(|last| &time > last)
        {
            self.latest_retained = Some(time);
        }
    }
}

pub struct ExportOptions {
    pub codex_home: PathBuf,
    pub sqlite_home: Option<PathBuf>,
    pub logs_home: Option<PathBuf>,
    pub session: String,
    pub since: DateTime<Utc>,
    pub include_content: bool,
    pub max_bytes: usize,
    pub output: PathBuf,
}

pub struct ExportResult {
    pub output: PathBuf,
    pub files: usize,
    pub bytes: u64,
    pub notices: usize,
}

struct Bundle {
    archive: tar::Builder<GzEncoder<File>>,
    remaining: usize,
    files: Vec<Value>,
    notices: Vec<Value>,
    notice_bytes: usize,
    file_metadata_bytes: usize,
    notice_events: u64,
    duplicate_notice_events: u64,
    omitted_notice_events: u64,
    class: EvidenceClass,
    classes: [ClassCoverage; EVIDENCE_CLASSES.len()],
}

impl Bundle {
    fn new(file: File, budget: usize, include_content: bool) -> Self {
        let remaining = budget.saturating_sub(MANIFEST_BUDGET);
        // Reserve both payload and file-index space: many tiny harness files
        // must not exhaust the index before later evidence can be admitted.
        // Unused earlier reservations flow forward. We do not rescan earlier
        // sources to fill unused reservations from later classes.
        let weights = if include_content {
            [2, 2, 16, 2, 8, 1, 1]
        } else {
            [4, 0, 26, 2, 0, 0, 0]
        };
        Self {
            archive: tar::Builder::new(GzEncoder::new(file, Compression::fast())),
            remaining,
            files: Vec::new(),
            notices: Vec::new(),
            notice_bytes: 0,
            file_metadata_bytes: 0,
            notice_events: 0,
            duplicate_notice_events: 0,
            omitted_notice_events: 0,
            class: EvidenceClass::Metadata,
            classes: weights.map(|weight| ClassCoverage {
                reserved_bytes: remaining / 32 * weight,
                reserved_index_bytes: MANIFEST_FILES_BUDGET / 32 * weight,
                ..Default::default()
            }),
        }
    }

    fn begin_class(&mut self, class: EvidenceClass) {
        assert!(
            class >= self.class,
            "evidence classes must be collected in order"
        );
        self.class = class;
    }

    fn available(&self) -> usize {
        let reserved_for_later = self.classes[self.class as usize + 1..]
            .iter()
            .map(|class| class.reserved_bytes)
            .sum::<usize>();
        self.remaining.saturating_sub(reserved_for_later)
    }

    fn available_file_index(&self) -> usize {
        let reserved_for_later = self.classes[self.class as usize + 1..]
            .iter()
            .map(|class| class.reserved_index_bytes)
            .sum::<usize>();
        MANIFEST_FILES_BUDGET
            .saturating_sub(self.file_metadata_bytes)
            .saturating_sub(reserved_for_later)
    }

    fn add_json_lines(
        &mut self,
        path: &Path,
        name: &str,
        read_error: &str,
        select: impl Fn(&Value) -> bool,
    ) -> anyhow::Result<()> {
        match filtered_json_lines(path, self.available().min(MAX_FILE), select) {
            Ok((bytes, stats)) => {
                let admitted = !bytes.is_empty() && self.add(name, &bytes)?;
                self.coverage(path, stats, admitted);
            }
            Err(_) => self.notice(path, read_error),
        }
        Ok(())
    }

    fn coverage(&mut self, source: &Path, mut coverage: Value, admitted: bool) {
        coverage["archive_admitted"] = json!(admitted);
        for (archive_key, scanner_key, omitted) in [
            (
                "archive_retained_records",
                "scanner_retained_records",
                json!(0),
            ),
            ("archive_retained_bytes", "scanner_retained_bytes", json!(0)),
            (
                "earliest_archive_retained_timestamp",
                "earliest_scanner_retained_timestamp",
                Value::Null,
            ),
            (
                "latest_archive_retained_timestamp",
                "latest_scanner_retained_timestamp",
                Value::Null,
            ),
        ] {
            coverage[archive_key] = if admitted {
                coverage[scanner_key].clone()
            } else {
                omitted
            };
        }
        self.classes[self.class as usize].observe(&coverage);
        self.record_notice(json!({"source": source, "coverage": coverage}));
    }

    fn notice(&mut self, source: impl AsRef<Path>, reason: &str) {
        self.record_notice(json!({"source": source.as_ref(), "reason": reason}));
    }

    fn record_notice(&mut self, value: Value) {
        self.notice_events = self.notice_events.saturating_add(1);
        let class = &mut self.classes[self.class as usize];
        class.notice_events = class.notice_events.saturating_add(1);
        if self.notices.contains(&value) {
            self.duplicate_notice_events = self.duplicate_notice_events.saturating_add(1);
            return;
        }
        // Account for the exact compact JSON plus its array separator. Both the
        // stored notices and the final serialized manifest have a fixed bound.
        let bytes = value.to_string().len().saturating_add(1);
        if bytes > MANIFEST_NOTICE_BUDGET.saturating_sub(self.notice_bytes) {
            self.omitted_notice_events = self.omitted_notice_events.saturating_add(1);
            return;
        }
        self.notice_bytes += bytes;
        self.notices.push(value);
    }

    fn add(&mut self, name: &str, bytes: &[u8]) -> anyhow::Result<bool> {
        if bytes.len() > self.available() {
            self.record_notice(json!({
                "source": name,
                "reason": if bytes.len() > self.remaining { "bundle_byte_budget_exhausted" } else { "evidence_class_byte_budget_exhausted" },
                "evidence_class": self.class.name(),
                "record_bytes": bytes.len(),
                "available_bytes": self.available(),
            }));
            return Ok(false);
        }
        let metadata = json!({
            "path": name, "bytes": bytes.len(), "sha256": format!("{:x}", Sha256::digest(bytes)),
        });
        let metadata_bytes = metadata.to_string().len().saturating_add(1);
        if metadata_bytes > self.available_file_index() {
            self.record_notice(json!({
                "source": name,
                "reason": if metadata_bytes > MANIFEST_FILES_BUDGET.saturating_sub(self.file_metadata_bytes) {
                    "manifest_file_index_budget_exhausted"
                } else {
                    "evidence_class_file_index_budget_exhausted"
                },
                "evidence_class": self.class.name(),
                "file_index_bytes": metadata_bytes,
                "available_file_index_bytes": self.available_file_index(),
            }));
            return Ok(false);
        }
        self.append(name, bytes)?;
        self.remaining -= bytes.len();
        let class = &mut self.classes[self.class as usize];
        class.archive_bytes += bytes.len();
        class.index_bytes += metadata_bytes;
        self.file_metadata_bytes += metadata_bytes;
        self.files.push(metadata);
        Ok(true)
    }

    fn append(&mut self, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        self.archive.append_data(&mut header, name, bytes)?;
        Ok(())
    }

    fn write_manifest(&mut self) -> anyhow::Result<()> {
        let classes = EVIDENCE_CLASSES.map(|class| {
            let coverage = &self.classes[class as usize];
            json!({
                "class": class.name(),
                "initial_reservation_bytes": coverage.reserved_bytes,
                "archive_bytes": coverage.archive_bytes,
                "initial_file_index_reservation_bytes": coverage.reserved_index_bytes,
                "file_index_bytes": coverage.index_bytes,
                "notice_events": coverage.notice_events,
                "scanned_jsonl_files": coverage.scanned_files,
                "parsed_records": coverage.parsed_records,
                "selected_records": coverage.selected_records,
                "archive_retained_records": coverage.retained_records,
                "archive_retained_jsonl_bytes": coverage.retained_bytes,
                "earliest_archive_retained_timestamp": coverage.earliest_retained,
                "latest_archive_retained_timestamp": coverage.latest_retained,
                "selected_size_omitted_records": coverage.selected_size_omitted_records,
                "oversized_scanned_records": coverage.oversized_scanned_records,
            })
        });
        let manifest = json!({"files": self.files, "notices": self.notices,
            "notice_summary": {"events": self.notice_events, "duplicate_events": self.duplicate_notice_events,
                "omitted_events": self.omitted_notice_events, "recorded": self.notices.len(),
                "omission_reason": "bounded manifest; omitted notice details are unavailable"},
            "budget": {"manifest_max_bytes": MANIFEST_BUDGET, "meaning": "sum of archive file payload bytes, including manifest; tar/gzip framing excluded",
                "class_policy": "later classes retain their initial payload and file-index reservations; unused earlier bytes become available to subsequent classes", "classes": classes,
                "coverage_meaning": "JSONL scanner and archive-admitted record totals survive omitted notice details; selected_size_omitted_records excludes unparsed oversized scan records"},
            "retention": {"harness_days": crate::harness::RETENTION_DAYS, "harness_total_bytes": crate::harness::MAX_TOTAL_BYTES},
            "limitations": ["No client can infer server billing when the provider returns no usage.", "Dedicated credential files, raw request headers and entire history databases are excluded. Content opt-in may include credentials already present in conversation/tool text and other sessions in shared raw log tails.", "Omissions are listed while the manifest budget permits; additional notice events are counted in notice_summary.", "Historical phase timing cannot be reconstructed before durable instrumentation was installed."]});
        // Content cannot consume this reservation. Unlike setting remaining to an
        // unlimited value, this also bounds exports with many missing source files.
        let manifest = serde_json::to_vec(&manifest)?;
        anyhow::ensure!(
            manifest.len() <= MANIFEST_BUDGET,
            "manifest byte budget exceeded"
        );
        self.append("manifest.json", &manifest)
    }

    fn json(&mut self, name: &str, value: &Value) -> anyhow::Result<()> {
        self.add(name, &serde_json::to_vec_pretty(value)?)
            .map(|_| ())
    }
}

struct Rollout {
    path: PathBuf,
    id: String,
    parent: Option<String>,
}

/// Snapshot each input independently. Concurrently appended data after a file's
/// captured length is excluded, and an unfinished last JSON line is reported.
pub async fn collect(options: ExportOptions) -> anyhow::Result<ExportResult> {
    anyhow::ensure!(valid_session_id(&options.session), "session must be a UUID");
    anyhow::ensure!(
        options.max_bytes >= MIB,
        "export budget must be at least 1 MiB"
    );
    let home = options
        .codex_home
        .canonicalize()
        .context("open CODEX_HOME")?;
    let parent = options
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent.canonicalize().context("open output directory")?;
    let output = parent.join(
        options
            .output
            .file_name()
            .context("output needs a filename")?,
    );
    anyhow::ensure!(
        !output.starts_with(&home),
        "choose an output outside CODEX_HOME"
    );
    anyhow::ensure!(
        !output.exists(),
        "output already exists; choose a unique filename"
    );
    let temporary = tempfile::NamedTempFile::new_in(&parent)?;
    let mut bundle = Bundle::new(
        temporary.reopen()?,
        options.max_bytes,
        options.include_content,
    );
    let (sqlite_home, logs_home) = collect_metadata(&options, &home, &mut bundle)?;
    // Export only opens existing files read-only. It never migrates their journal mode.
    let sqlite = SqliteConfig::from_sqlite_home_with_nfs_enforcement(
        sqlite_home.try_into()?,
        /*enforce_delete_on_nfs*/ false,
    );
    let (family, rollouts) = {
        // Snapshot volatile process and socket evidence before scanning rollouts
        let processes = serde_json::to_vec_pretty(&process_evidence(&home, options.max_bytes))?;
        collect_session(&options, &home, &sqlite, &processes, &mut bundle).await?
    };
    collect_harness(&home, &family, options.since, &mut bundle)?;
    let log_paths = BTreeSet::from([
        logs_home.join("logs_2.sqlite"),
        sqlite.home().join("logs_2.sqlite"),
        home.join("log/logs_2.sqlite"),
    ]);
    collect_logs(&options, &sqlite, log_paths, &family, &mut bundle).await?;
    if options.include_content {
        collect_rollouts(&options, &home, rollouts, &mut bundle)?;
        collect_raw_logs(&home, &logs_home, &mut bundle)?;
    }
    let count = bundle.files.len();
    let notices = bundle.notices.len();
    bundle.write_manifest()?;
    bundle.archive.into_inner()?.finish()?.sync_all()?;
    let persisted = temporary
        .persist_noclobber(&output)
        .context("publish diagnostic archive")?;
    Ok(ExportResult {
        output,
        files: count + 1,
        bytes: persisted.metadata()?.len(),
        notices,
    })
}

fn collect_metadata(
    options: &ExportOptions,
    home: &Path,
    bundle: &mut Bundle,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let captured_at = Utc::now();
    let config_path = home.join("config.toml");
    let config = match fs::read_to_string(&config_path) {
        Ok(text) => match toml::from_str::<toml::Value>(&text) {
            Ok(config) => Some(config),
            Err(_) => {
                bundle.notice(&config_path, "config_parse_failed");
                None
            }
        },
        Err(_) => {
            bundle.notice(&config_path, "config_unavailable");
            None
        }
    };
    let cwd = std::env::current_dir()?;
    let configured_path = |key: &str| {
        config
            .as_ref()
            .and_then(|c| c.get(key))
            .and_then(toml::Value::as_str)
            .map(|path| resolve_export_path(Path::new(path), home))
    };
    let sqlite_home = options
        .sqlite_home
        .as_ref()
        .map(|path| resolve_export_path(path, &cwd))
        .or_else(|| configured_path("sqlite_home"))
        .or_else(|| {
            std::env::var("CODEX_SQLITE_HOME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .map(|s| resolve_export_path(Path::new(&s), &cwd))
        })
        .unwrap_or_else(|| home.to_path_buf());
    let logs_home = options
        .logs_home
        .as_ref()
        .map(|path| resolve_export_path(path, &cwd))
        .or_else(|| configured_path("log_dir"))
        .unwrap_or_else(|| sqlite_home.clone());
    bundle.json("capture.json", &json!({
        "schema_version": 1, "captured_at": captured_at.to_rfc3339(), "since": options.since.to_rfc3339(),
        "codex_home": home, "sqlite_home": sqlite_home, "logs_home": logs_home,
        "session": options.session, "include_content": options.include_content,
        "max_uncompressed_bytes": options.max_bytes,
        "collector_build": codex_build_info::BuildInfo::get(),
        "collector_source_id": codex_build_info::harness_source_id(),
        "collector_version": codex_build_info::cli_version(),
        "consistency": "per-file length snapshots and read-only SQLite transactions; not a global atomic snapshot",
        "backend_usage": "observed provider usage only; missing usage does not establish zero consumption",
        "configuration": "Selected scalar home settings and boolean features, not all effective managed, CLI, or profile settings.",
        "shared_metadata": "All exports can include paths and home-wide process, diagnostic, log, and remote-control metadata.",
        "excluded": ["auth.json", "environment variables", "raw request headers", "complete history databases", "unrelated session rollouts"],
        "content_scope": "Content opt-in can include credentials present in conversation/tool text and other sessions in shared raw log tails.",
    }))?;
    if let Some(config) = config {
        let mut safe = serde_json::Map::new();
        for key in [
            "model",
            "model_provider",
            "model_reasoning_effort",
            "model_pro_reasoning",
            "model_auto_compact_token_limit",
            "model_context_window",
            "api_long_context",
            "approval_policy",
            "sqlite_home",
            "log_dir",
        ] {
            // A key in a hand-edited TOML file can name a whole table
            let Some(value) = config.get(key) else {
                continue;
            };
            let valid = match key {
                "model_context_window" | "model_auto_compact_token_limit" => value.is_integer(),
                "model_pro_reasoning" | "api_long_context" => value.is_bool(),
                _ => value.is_str(),
            };
            if valid {
                safe.insert(key.to_string(), serde_json::to_value(value)?);
            }
        }
        if let Some(features) = config.get("features").and_then(toml::Value::as_table) {
            safe.insert(
                "features".into(),
                Value::Object(
                    features
                        .iter()
                        .filter_map(|(k, v)| v.as_bool().map(|v| (k.clone(), json!(v))))
                        .collect(),
                ),
            );
        }
        bundle.json("configuration.json", &Value::Object(safe))?;
    }
    Ok((sqlite_home, logs_home))
}

async fn collect_session(
    options: &ExportOptions,
    home: &Path,
    sqlite: &SqliteConfig,
    processes: &[u8],
    bundle: &mut Bundle,
) -> anyhow::Result<(BTreeSet<String>, Vec<Rollout>)> {
    let mut rollouts = discover_rollouts(home, bundle);
    let mut family = BTreeSet::from([options.session.clone()]);
    let mut state = open_database(sqlite, &sqlite.home().join("state_5.sqlite"), bundle).await;
    let (edges, attached) = if let Some(state) = state.as_mut() {
        let edges = query_json(
            state,
            "SELECT parent_thread_id, child_thread_id, status FROM thread_spawn_edges",
            &[],
            bundle,
        )
        .await;
        // An attached reviewer can have neither a rollout nor a spawn edge
        let attached = query_json(
            state,
            "SELECT attached_thread_parent_id AS parent_thread_id, id AS child_thread_id \
             FROM threads WHERE attached_thread_parent_id IS NOT NULL",
            &[],
            bundle,
        )
        .await;
        (edges, attached)
    } else {
        (Vec::new(), Vec::new())
    };
    loop {
        let before = family.len();
        for rollout in &rollouts {
            if rollout
                .parent
                .as_ref()
                .is_some_and(|id| family.contains(id))
            {
                family.insert(rollout.id.clone());
            }
        }
        for edge in edges.iter().chain(&attached) {
            if edge["parent_thread_id"]
                .as_str()
                .is_some_and(|id| family.contains(id))
                && let Some(id) = edge["child_thread_id"].as_str()
            {
                family.insert(id.to_string());
            }
        }
        if family.len() == before {
            break;
        }
    }
    rollouts.retain(|rollout| family.contains(&rollout.id));
    bundle.json(
        "session-family.json",
        &json!({
            "root": options.session,
            "threads": family,
            "rollouts_found": rollouts.iter().map(|r| json!({
                "id": r.id, "parent": r.parent, "path": r.path,
            })).collect::<Vec<_>>(),
        }),
    )?;
    if !rollouts.iter().any(|r| r.id == options.session) {
        bundle.notice(
            home,
            "root_rollout_not_found; history-only sessions still have state and harness evidence",
        );
    }

    bundle.json("ownership-locks.json", &ownership_locks(home, &family))?;
    let feedback = if let Some(state) = state.as_mut() {
        collect_state(state, &family, edges, bundle).await?
    } else {
        Vec::new()
    };
    // Reserve space for session records before adding process details
    bundle.add("processes.json", processes)?;
    if let Some(mut state) = state {
        if options.include_content {
            collect_feedback(&mut state, &feedback, bundle).await?;
        }
        // Close the read transaction before scanning large files
        let _ = state.rollback().await;
    }
    Ok((family, rollouts))
}

fn ownership_locks(home: &Path, family: &BTreeSet<String>) -> Value {
    let mut locks = Vec::new();
    for directory in ["app-server-control", "thread-writer-locks"] {
        if let Ok(entries) = fs::read_dir(home.join(directory)) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let selected = if directory == "thread-writer-locks" {
                    name.strip_suffix(".lock")
                        .is_some_and(|id| family.contains(id))
                } else {
                    name.starts_with("remote-control-") && name.ends_with(".lock")
                };
                if selected && entry.file_type().is_ok_and(|t| t.is_file()) {
                    let owner = file_tail(&entry.path(), 4096).ok();
                    locks.push(json!({
                        "path": entry.path(),
                        "stored_owner": owner.as_deref().map(String::from_utf8_lossy),
                        "meaning": "persistent owner metadata; content alone does not prove the OS lock is currently held",
                    }));
                }
            }
        }
    }
    Value::Array(locks)
}

async fn collect_state(
    state: &mut SqliteConnection,
    family: &BTreeSet<String>,
    mut edges: Vec<Value>,
    bundle: &mut Bundle,
) -> anyhow::Result<Vec<Value>> {
    // Explicit columns avoid credential tables and user-text previews
    let columns = "id, rollout_path, created_at, updated_at, source, model_provider, cli_version, model, reasoning_effort, agent_path, thread_source, history_mode, attached_thread_parent_id";
    let placeholders = vec!["?"; family.len()].join(",");
    let ids: Vec<_> = family.iter().map(String::as_str).collect();
    let rows = query_json(
        state,
        &format!("SELECT {columns} FROM threads WHERE id IN ({placeholders})"),
        &ids,
        bundle,
    )
    .await;
    bundle.json("state/threads.json", &Value::Array(rows))?;
    edges.retain(|edge| {
        edge["child_thread_id"]
            .as_str()
            .is_some_and(|id| family.contains(id))
    });
    bundle.json("state/spawn-edges.json", &Value::Array(edges))?;
    let enrollments = query_json(state, "SELECT app_server_client_name, server_id, environment_id, updated_at, remote_control_enabled FROM remote_control_enrollments", &[], bundle).await;
    bundle.json("state/remote-enrollments.json", &Value::Array(enrollments))?;
    let preferences = query_json(state, "SELECT app_server_client_name, remote_control_enabled, updated_at FROM remote_control_preferences", &[], bundle).await;
    bundle.json("state/remote-preferences.json", &Value::Array(preferences))?;
    let feedback_sql = format!(
        "SELECT id, thread_id, length(record) AS record_bytes FROM guardian_review_feedback WHERE thread_id IN ({placeholders}) ORDER BY id DESC LIMIT 65"
    );
    let mut feedback = query_json(state, &feedback_sql, &ids, bundle).await;
    if feedback.len() > 64 {
        feedback.truncate(64);
        bundle.notice(
            "guardian_review_feedback",
            "feedback_record_limit; newest 64 selected",
        );
    }
    bundle.json("state/guardian-feedback.json", &json!(feedback))?;
    Ok(feedback)
}

async fn collect_feedback(
    state: &mut SqliteConnection,
    feedback: &[Value],
    bundle: &mut Bundle,
) -> anyhow::Result<()> {
    bundle.begin_class(EvidenceClass::GuardianFeedback);
    for (index, record) in feedback.iter().enumerate() {
        let Some(id) = record["id"].as_str() else {
            continue;
        };
        let length = record["record_bytes"].as_u64().unwrap_or(u64::MAX);
        if length > bundle.available().min(8 * MIB) as u64 {
            bundle.record_notice(json!({"guardian_review_id": id, "reason": "feedback_record_byte_budget", "record_bytes": length}));
            continue;
        }
        let rows = query_json(state, "SELECT id, thread_id, CAST(record AS TEXT) AS record FROM guardian_review_feedback WHERE id = ? AND length(record) <= 8388608", &[id], bundle).await;
        bundle.json(
            &format!("state/guardian-feedback/{index:04}.json"),
            &Value::Array(rows),
        )?;
    }
    Ok(())
}

fn collect_harness(
    home: &Path,
    family: &BTreeSet<String>,
    since: DateTime<Utc>,
    bundle: &mut Bundle,
) -> anyhow::Result<()> {
    bundle.begin_class(EvidenceClass::Harness);
    // Keep shared connection/ownership events even when they have no thread ID
    let diagnostic_dir = crate::harness::directory(home);
    let mut diagnostic_files: Vec<_> = WalkDir::new(&diagnostic_dir)
        .max_depth(1)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_type().is_file() && e.file_name().to_string_lossy().starts_with("harness-")
        })
        .map(walkdir::DirEntry::into_path)
        .collect();
    diagnostic_files.sort_by_key(|path| {
        std::cmp::Reverse((
            fs::metadata(path)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
            path.clone(),
        ))
    });
    if diagnostic_files.is_empty() {
        bundle.notice(&diagnostic_dir, "no_durable_harness_records_found");
    }
    for path in diagnostic_files {
        let filename = path.file_name().unwrap_or_default().to_string_lossy();
        bundle.add_json_lines(
            &path,
            &format!("diagnostics/{filename}"),
            "diagnostic_file_read_failed",
            |value| {
                let thread = value["fields"]["thread_id"]
                    .as_str()
                    .or_else(|| value["fields"]["conversation_id"].as_str());
                let shared = value["event"].as_str().is_some_and(|name| {
                    name.starts_with("process.") || name.starts_with("diagnostics.")
                });
                shared || (in_window(value, since) && thread.is_none_or(|id| family.contains(id)))
            },
        )?;
    }
    Ok(())
}

async fn collect_logs(
    options: &ExportOptions,
    sqlite: &SqliteConfig,
    log_paths: BTreeSet<PathBuf>,
    family: &BTreeSet<String>,
    bundle: &mut Bundle,
) -> anyhow::Result<()> {
    bundle.begin_class(EvidenceClass::Logs);
    let since = options.since.timestamp().to_string();
    let mut binds = vec![since.as_str()];
    binds.extend(family.iter().map(String::as_str));
    let placeholders = vec!["?"; family.len()].join(",");
    for (index, path) in log_paths.into_iter().filter(|p| p.exists()).enumerate() {
        let Some(mut logs) = open_database(sqlite, &path, bundle).await else {
            continue;
        };
        let columns = if options.include_content {
            "id, ts, ts_nanos, level, target, thread_id, process_uuid, substr(feedback_log_body, 1, 16384) AS feedback_log_body, length(feedback_log_body) AS original_body_chars"
        } else {
            "id, ts, ts_nanos, level, target, thread_id, process_uuid"
        };
        let coverage = query_json(&mut logs, "SELECT min(ts) AS earliest_ts, max(ts) AS latest_ts, count(*) AS retained_rows FROM logs", &[], bundle).await;
        bundle.json(&format!("logs/{index}-coverage.json"), &json!({"source": path, "coverage": coverage, "requested_since": options.since.to_rfc3339(), "row_limit": 20000}))?;
        let mut retained = Vec::new();
        let mut body_truncations = 0;
        'pages: for page in 0..20 {
            // Bound intermediate allocations even when old logs contain huge tool bodies
            let offset = page * 1000;
            let rows = query_json(&mut logs, &format!("SELECT {columns} FROM logs WHERE ts >= CAST(? AS INTEGER) AND (thread_id IS NULL OR thread_id IN ({placeholders})) ORDER BY ts DESC, ts_nanos DESC, id DESC LIMIT 1000 OFFSET {offset}"), &binds, bundle).await;
            let row_count = rows.len();
            for row in rows {
                if row["original_body_chars"]
                    .as_u64()
                    .is_some_and(|n| n > 16384)
                {
                    body_truncations += 1;
                }
                let mut bytes = serde_json::to_vec(&row)?;
                bytes.push(b'\n');
                if retained.len() + bytes.len() > bundle.available().min(MAX_FILE) {
                    bundle.notice(
                        &path,
                        "log_byte_budget_reached; newest selected rows included",
                    );
                    break 'pages;
                }
                retained.extend(bytes);
            }
            if row_count < 1000 {
                break;
            }
            if page == 19 {
                bundle.notice(
                    &path,
                    "log_row_limit_reached; newest 20000 selected rows included",
                );
            }
        }
        if body_truncations > 0 {
            bundle.record_notice(json!({"source": path, "reason": "log_bodies_truncated_at_16384_characters", "count": body_truncations}));
        }
        bundle.add(&format!("logs/{index}-rows.jsonl"), &retained)?;
        let _ = logs.rollback().await;
    }
    Ok(())
}

fn collect_rollouts(
    options: &ExportOptions,
    home: &Path,
    mut selected: Vec<Rollout>,
    bundle: &mut Bundle,
) -> anyhow::Result<()> {
    selected.sort_by_key(|r| (r.id != options.session, std::cmp::Reverse(r.path.clone())));
    bundle.begin_class(EvidenceClass::RootRollouts);
    for rollout in selected {
        if rollout.id != options.session {
            bundle.begin_class(EvidenceClass::ChildRollouts);
        }
        let relative = rollout
            .path
            .strip_prefix(home)
            .context("rollout outside CODEX_HOME")?
            .to_string_lossy();
        // A separate namespace keeps decoded records from colliding with
        // a plaintext source ending in .zst.decoded.jsonl.
        let name = if is_compressed_rollout(&rollout.path) {
            format!("rollouts-decoded/{relative}.decoded.jsonl")
        } else {
            format!("rollouts/{relative}")
        };
        // Preserve original user instructions even outside the time window
        bundle.add_json_lines(&rollout.path, &name, "rollout_read_failed", |value| {
            value["type"] == "session_meta"
                || in_window(value, options.since)
                || (value["type"] == "response_item" && value["payload"]["role"] == "user")
        })?;
    }
    Ok(())
}

fn collect_raw_logs(home: &Path, logs_home: &Path, bundle: &mut Bundle) -> anyhow::Result<()> {
    bundle.begin_class(EvidenceClass::RawLogs);
    // Tails can contain tool text; they are included only with explicit content opt-in
    for relative in [
        "log/codex-tui.log",
        "app-server-daemon/daemon.stderr.log",
        "app-server-daemon/daemon.stderr.log.previous",
        "app-server-daemon/daemon-updater.stderr.log",
        "app-server-daemon/app-server.stderr.log",
    ] {
        let path = home.join(relative);
        if path.is_file() {
            let bytes = match file_tail(&path, bundle.available().min(4 * MIB)) {
                Ok(bytes) => bytes,
                Err(_) => {
                    bundle.notice(&path, "raw_log_read_failed");
                    continue;
                }
            };
            bundle.notice(
                &path,
                "bounded raw log tail; may start mid-record and may contain session content",
            );
            bundle.add(&format!("raw-logs/{}", relative.replace('/', "-")), &bytes)?;
        }
    }
    let extra_tui_log = logs_home.join("codex-tui.log");
    if extra_tui_log != home.join("log/codex-tui.log") && extra_tui_log.is_file() {
        match file_tail(&extra_tui_log, bundle.available().min(4 * MIB)) {
            Ok(bytes) => {
                bundle.notice(&extra_tui_log, "bounded configured log tail; may start mid-record and may contain session content");
                bundle.add("raw-logs/configured-codex-tui.log", &bytes)?;
            }
            Err(_) => bundle.notice(&extra_tui_log, "configured_log_read_failed"),
        }
    }
    Ok(())
}

fn resolve_export_path(path: &Path, base: &Path) -> PathBuf {
    AbsolutePathBuf::resolve_path_against_base(path, base).to_path_buf()
}

fn valid_session_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

fn discover_rollouts(home: &Path, bundle: &mut Bundle) -> Vec<Rollout> {
    let mut found = Vec::new();
    for root in [home.join("sessions"), home.join("archived_sessions")] {
        if !root.exists() {
            continue;
        }
        for entry in WalkDir::new(&root).follow_links(false) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    bundle.notice(&root, "rollout_directory_read_failed");
                    continue;
                }
            };
            if !entry.file_type().is_file()
                || (entry.path().extension().is_none_or(|e| e != "jsonl")
                    && !is_compressed_rollout(entry.path()))
            {
                continue;
            }
            let first = snapshot_reader(entry.path()).and_then(|(reader, _, _)| {
                let mut bytes = Vec::new();
                reader
                    .take(MAX_LINE as u64)
                    .read_until(b'\n', &mut bytes)
                    .map(|_| bytes)
            });
            if let Ok(bytes) = first
                && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
                && value["type"] == "session_meta"
                && let Some(id) = value["payload"]["id"].as_str()
            {
                let payload = &value["payload"];
                let parent = payload["parent_thread_id"]
                    .as_str()
                    .or_else(|| payload["source"]["subagent"]["spawn"]["parent_thread_id"].as_str())
                    .or_else(|| {
                        if payload["attached_thread"] == true {
                            payload["forked_from_id"].as_str()
                        } else {
                            None
                        }
                    });
                found.push(Rollout {
                    path: entry.into_path(),
                    id: id.to_string(),
                    parent: parent.map(str::to_string),
                });
            } else {
                bundle.notice(entry.path(), "rollout_header_unreadable");
            }
        }
    }
    found
}

fn in_window(value: &Value, since: DateTime<Utc>) -> bool {
    value["timestamp"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .is_none_or(|t| t >= since)
}

fn normalized_timestamp(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| text.len() <= 64)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| {
            time.with_timezone(&Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
        })
}

fn filtered_json_lines(
    path: &Path,
    budget: usize,
    select: impl Fn(&Value) -> bool,
) -> anyhow::Result<(Vec<u8>, Value)> {
    filtered_json_lines_with_scan_limit(path, budget, MAX_DECOMPRESSED_SCAN, select)
}

fn is_compressed_rollout(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with(".jsonl.zst"))
}

fn snapshot_reader(path: &Path) -> std::io::Result<(Box<dyn BufRead>, u64, bool)> {
    let file = File::open(path)?;
    let length = file.metadata()?.len();
    let compressed = is_compressed_rollout(path);
    let reader: Box<dyn BufRead> = if compressed {
        let mut decoder = zstd::stream::read::Decoder::new(file.take(length))?;
        // Cold rollout compression uses much smaller windows. Refuse an
        // unexpectedly large window without allocating it during collection.
        decoder.window_log_max(27)?;
        Box::new(BufReader::new(decoder))
    } else {
        Box::new(BufReader::new(file.take(length)))
    };
    Ok((reader, length, compressed))
}

fn filtered_json_lines_with_scan_limit(
    path: &Path,
    budget: usize,
    compressed_scan_limit: u64,
    select: impl Fn(&Value) -> bool,
) -> anyhow::Result<(Vec<u8>, Value)> {
    let (source, length, compressed) = snapshot_reader(path)?;
    let scan_limit = if compressed {
        compressed_scan_limit
    } else {
        length
    };
    let mut reader = source.take(scan_limit);
    let mut lines: VecDeque<(Vec<u8>, Option<String>)> = VecDeque::new();
    let mut kept_bytes = 0;
    let mut parsed = 0u64;
    let mut selected = 0u64;
    let mut malformed = 0u64;
    let mut unfinished = 0u64;
    let mut oversized_scanned = 0u64;
    let mut earliest = None::<String>;
    let mut latest = None::<String>;
    loop {
        let mut line = Vec::new();
        let read = (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        if line.len() > MAX_LINE {
            let terminated = line.ends_with(b"\n") || skip_record_tail(&mut reader)?;
            oversized_scanned += 1;
            if !terminated {
                unfinished += 1;
                break;
            }
            continue;
        }
        if !line.ends_with(b"\n") {
            unfinished += 1;
            break;
        }
        let value = match serde_json::from_slice::<Value>(&line) {
            Ok(value) => value,
            Err(_) => {
                malformed += 1;
                continue;
            }
        };
        parsed += 1;
        let timestamp = normalized_timestamp(&value["timestamp"]);
        if let Some(time) = timestamp.as_deref() {
            if earliest.as_deref().is_none_or(|s| time < s) {
                earliest = Some(time.into());
            }
            if latest.as_deref().is_none_or(|s| time > s) {
                latest = Some(time.into());
            }
        }
        if !select(&value) {
            continue;
        }
        selected += 1;
        if line.len() > budget {
            continue;
        }
        while kept_bytes + line.len() > budget
            && let Some((old, _)) = lines.pop_front()
        {
            kept_bytes -= old.len();
        }
        kept_bytes += line.len();
        lines.push_back((line, timestamp));
    }
    let scanned_bytes = scan_limit - reader.limit();
    let scan_limit_reached =
        compressed && reader.limit() == 0 && !reader.get_mut().fill_buf()?.is_empty();
    let partial_scan_record = if scan_limit_reached { unfinished } else { 0 };
    if scan_limit_reached {
        unfinished = 0;
    }
    let retained_records = lines.len() as u64;
    // Oversized scan records could not be parsed, so selection never saw them
    let selected_size_omitted = selected - retained_records;
    let omitted = selected_size_omitted + oversized_scanned;
    let earliest_retained = lines
        .iter()
        .filter_map(|(_, time)| time.as_ref())
        .min()
        .cloned();
    let latest_retained = lines
        .iter()
        .filter_map(|(_, time)| time.as_ref())
        .max()
        .cloned();
    let bytes: Vec<_> = lines.into_iter().flat_map(|(line, _)| line).collect();
    Ok((
        bytes,
        json!({"snapshot_bytes": length, "parsed_records": parsed, "selected_records": selected,
        "source_encoding": if compressed { "zstd" } else { "plain" },
        "decoded_scanned_bytes": scanned_bytes, "decoded_scan_limit_bytes": if compressed { Some(scan_limit) } else { None },
        "decoded_scan_limit_reached": scan_limit_reached, "scan_limit_partial_records": partial_scan_record,
        "malformed_records": malformed, "unfinished_tail_records": unfinished, "size_omitted_records": omitted,
        "selected_size_omitted_records": selected_size_omitted, "oversized_scanned_records": oversized_scanned,
        "scanner_retained_records": retained_records, "scanner_retained_bytes": kept_bytes, "effective_byte_budget": budget,
        "earliest_scanner_retained_timestamp": earliest_retained, "latest_scanner_retained_timestamp": latest_retained,
        "earliest_scanned_source_timestamp": earliest, "latest_scanned_source_timestamp": latest,
        "selection_policy": "newest matching scanned records within file and remaining bundle byte budgets; later records are unavailable if decoded_scan_limit_reached"}),
    ))
}

/// Drain an oversized record without allocating its tail, retaining whether a
/// newline was reached before the source snapshot or decoded scan limit ended.
fn skip_record_tail(reader: &mut impl BufRead) -> std::io::Result<bool> {
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(false);
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(available.len(), |index| index + 1);
        reader.consume(count);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

async fn open_database(
    sqlite: &SqliteConfig,
    path: &Path,
    bundle: &mut Bundle,
) -> Option<Transaction<'static, Sqlite>> {
    if !path.is_file() {
        bundle.notice(path, "database_missing");
        return None;
    }
    let pool = sqlite
        .open_read_only_pool(path, Some(Duration::from_secs(2)))
        .await
        .inspect_err(|_| bundle.notice(path, "read_only_database_open_failed"))
        .ok()?;
    pool.begin()
        .await
        .inspect_err(|_| bundle.notice(path, "read_transaction_failed"))
        .ok()
}

async fn query_json(
    connection: &mut SqliteConnection,
    sql: &str,
    binds: &[&str],
    bundle: &mut Bundle,
) -> Vec<Value> {
    // SQL is assembled only from fixed column names, fixed limits and placeholders.
    // Every session ID and record ID is bound separately.
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()));
    for value in binds {
        query = query.bind(*value);
    }
    match query.fetch_all(connection).await {
        Ok(rows) => rows.iter().map(row_json).collect(),
        Err(_) => {
            bundle.record_notice(json!({"query": sql, "reason": "query_failed; missing or incompatible schema or database read error"}));
            Vec::new()
        }
    }
}

fn row_json(row: &SqliteRow) -> Value {
    Value::Object(
        row.columns()
            .iter()
            .map(|column| {
                let name = column.name();
                let value = match row.try_get_raw(name) {
                    Ok(raw) if raw.is_null() => Value::Null,
                    Ok(raw) if raw.type_info().name() == "INTEGER" => row
                        .try_get::<i64, _>(name)
                        .map(|v| json!(v))
                        .unwrap_or(Value::Null),
                    _ => row
                        .try_get::<String, _>(name)
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                };
                (name.to_string(), value)
            })
            .collect(),
    )
}

fn file_tail(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Seek;
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    file.seek(std::io::SeekFrom::Start(size.saturating_sub(limit as u64)))?;
    let mut bytes = Vec::new();
    file.take(limit as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn hash_file(path: &Path, remaining: &mut u64) -> Option<String> {
    let file = File::open(path).ok()?;
    let before = file.metadata().ok()?;
    if !before.is_file() {
        return None;
    }
    *remaining = remaining.checked_sub(before.len())?;
    let mut input = (&file).take(before.len());
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    while input.limit() != 0 {
        let n = input.read(&mut buffer).ok()?;
        if n == 0 {
            return None;
        }
        hasher.update(&buffer[..n]);
    }
    let after = file.metadata().ok()?;
    if before.len() != after.len() || before.modified().ok()? != after.modified().ok()? {
        return None;
    }
    Some(format!("{:x}", hasher.finalize()))
}

fn process_evidence(home: &Path, max_bytes: usize) -> Value {
    let collector_executable = std::env::current_exe().ok();
    #[cfg(target_os = "linux")]
    let mut processes = Vec::new();
    #[cfg(not(target_os = "linux"))]
    let processes = {
        let _ = home;
        Vec::<Value>::new()
    };
    // This snapshot precedes archive admission. Bound the scan itself and only
    // include Codex processes with a file open in this home. The local CLI
    // alone can exceed the default 128 MiB archive size. Allow up to 512 MiB
    // across all executables, scaling the read budget down for small exports.
    // Count a shared binary just once.
    let hash_limit = max_bytes.saturating_mul(4).min(512 * MIB) as u64;
    let mut remaining = hash_limit;
    #[cfg(target_os = "linux")]
    let mut hashes = HashMap::<(u64, u64), Option<String>>::new();
    #[cfg(target_os = "linux")]
    let mut executable_hash = |path: &Path| {
        use std::os::unix::fs::MetadataExt;
        let info = fs::metadata(path).ok()?;
        hashes
            .entry((info.dev(), info.ino()))
            .or_insert_with(|| hash_file(path, &mut remaining))
            .clone()
    };
    #[cfg(target_os = "linux")]
    let collector_executable_sha256 = executable_hash(Path::new("/proc/self/exe"));
    #[cfg(not(target_os = "linux"))]
    let collector_executable_sha256 = collector_executable
        .as_deref()
        .and_then(|path| hash_file(path, &mut remaining));
    #[cfg(target_os = "linux")]
    if let Ok(entries) = fs::read_dir("/proc") {
        let mut candidates = 0;
        for entry in entries.take(8192).flatten() {
            if processes.len() >= 16 || candidates >= 64 {
                break;
            }
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let path = entry.path();
            let exe = fs::read_link(path.join("exe")).ok();
            let Some(name) = exe
                .as_deref()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
            else {
                continue;
            };
            if !matches!(
                name.strip_suffix(" (deleted)").unwrap_or(name),
                "codex"
                    | "codex-app-server"
                    | "codex-app-server-daemon"
                    | "codex-code-mode-host"
                    | "codex-exec-server"
                    | "codex-voice-host"
            ) {
                continue;
            }
            candidates += 1;
            let mut open_files = Vec::new();
            let mut sockets = Vec::new();
            if let Ok(fds) = fs::read_dir(path.join("fd")) {
                for fd in fds.take(1024).flatten() {
                    if let Ok(target) = fs::read_link(fd.path()) {
                        if open_files.len() < 32 && target.starts_with(home) {
                            open_files.push(
                                json!({"fd": fd.file_name().to_string_lossy(), "path": target}),
                            );
                        }
                        if sockets.len() < 64
                            && let Some(inode) = target
                                .to_str()
                                .and_then(|s| s.strip_prefix("socket:["))
                                .and_then(|s| s.strip_suffix(']'))
                                .and_then(|s| s.parse::<u64>().ok())
                        {
                            sockets.push(json!({"fd": fd.file_name().to_string_lossy(), "socket_inode": inode}));
                        }
                    }
                }
            }
            if open_files.is_empty() || fs::read_link(path.join("exe")).ok() != exe {
                continue;
            }
            let hash = executable_hash(&path.join("exe"));
            // The TCP tables belong to the network namespace, not this process.
            // Don't collect unrelated connections or credentials from the
            // command line or environment.
            processes.push(
                json!({"pid": pid, "executable": exe, "executable_sha256": hash,
                "status": fs::read_to_string(path.join("status")).ok(),
                "stat": fs::read_to_string(path.join("stat")).ok(),
                "open_codex_home_files": open_files,
                "socket_fds": sockets}),
            );
        }
    }
    json!({"platform": std::env::consts::OS, "processes": processes,
        "process_scope": "Bounded sample of Codex processes with open files under this home, not just the selected session. Socket inodes only.",
        "collector_executable": collector_executable,
        "collector_executable_sha256": collector_executable_sha256,
        "linux_proc_available": Path::new("/proc/self").exists(),
        "meminfo": fs::read_to_string("/proc/meminfo").ok(), "loadavg": fs::read_to_string("/proc/loadavg").ok(),
        "uptime": fs::read_to_string("/proc/uptime").ok(),
        "executable_hash_read_limit": hash_limit,
        "missing_process_fields": "null means unavailable, exited, changed, access denied, or over the executable read budget"})
}
