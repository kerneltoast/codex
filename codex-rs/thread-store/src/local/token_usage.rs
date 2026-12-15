//! Reads API receipts omitted from the bounded model context on resume

mod related;

use std::collections::HashSet;
use std::io;
use std::io::BufRead;
use std::io::Read;

use codex_protocol::ThreadId;
use codex_protocol::protocol::TokenUsageRecord;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::value::RawValue;

use super::LocalThreadStore;
use super::rollout_lineage::RolloutLineage;
use super::rollout_lineage::RolloutLineageSegment;
use super::rollout_migration::MAX_ROLLOUT_LINE_BYTES;
use crate::CompactedApiQuery;
use crate::CompactedApiUsage;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(super) async fn load_compacted_api_usage(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    query: CompactedApiQuery,
) -> ThreadStoreResult<CompactedApiUsage> {
    let path = store.live_rollout_path(thread_id).await?;
    let lineage = store.resolve_rollout_lineage(thread_id, Some(path)).await?;
    lineage
        .read_with_fallback(store, |lineage| {
            let query = query.clone();
            async move {
                let lineage = lineage.for_history_page().await?.into_owned();
                let (stop, keep_running) = tokio::sync::oneshot::channel::<()>();
                let result = tokio::task::spawn_blocking(move || {
                    scan_usage(&lineage, thread_id, &query, || stop.is_closed())
                })
                .await;
                drop(keep_running);
                result
                    .map_err(io::Error::other)
                    .and_then(|v| v)
                    .map_err(|err| ThreadStoreError::Internal {
                        message: format!("failed to read API usage for {thread_id}: {err}"),
                    })
            }
        })
        .await
}

// Borrow the payload so messages and tool results never need to be decoded
#[derive(Deserialize)]
struct Record<'a> {
    ordinal: u64,
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    payload: &'a RawValue,
}

#[derive(Deserialize)]
struct Header {
    id: ThreadId,
    forked_from_id: Option<ThreadId>,
    history_base: Option<IgnoredAny>,
    subagent_history_start_ordinal: Option<u64>,
}

#[derive(Deserialize)]
struct Checkpoint {
    latest_token_usage_record: Option<TokenUsageRecord>,
    resume_metadata: Option<Resume>,
    compaction_response_id: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct Resume {
    last_started_turn_id: Option<String>,
    turn_attribution: Option<Attribution>,
}

#[derive(Deserialize)]
struct Attribution {
    turn_id: String,
}

#[derive(Deserialize)]
struct TurnEvent {
    #[serde(rename = "type")]
    kind: String,
    turn_id: Option<String>,
    thread_id: Option<ThreadId>,
}

// A paginated checkpoint can omit a turn's start even when the process crashed
// before its terminal event. A later completed turn doesn't close that gap.
// Check only the owned ranges and never put the discarded input back into model
// history.
fn scan_usage(
    lineage: &RolloutLineage,
    thread_id: ThreadId,
    query: &CompactedApiQuery,
    cancelled: impl Fn() -> bool,
) -> io::Result<CompactedApiUsage> {
    let mut scan = UsageScan {
        thread_id,
        records: Vec::new(),
        archived: None,
        open: HashSet::new(),
    };
    // Bound the additional work for old checkpoints. Repairing a known pricing
    // gap already requires all the old receipts and mustn't be cut short just
    // because a long thread has more than 64 MiB of text.
    let mut remaining = match query {
        CompactedApiQuery::Pricing => u64::MAX,
        CompactedApiQuery::Resume => 64 * 1024 * 1024,
    };
    let mut compressed_remaining = remaining;
    let limit = || io::Error::other("API history scan limit reached");
    let mut segments = lineage.segments();
    if let Some(parent) = segments.iter().rposition(|segment| {
        lineage
            .reads
            .owner(&segment.rollout_path)
            .is_some_and(|owner| owner != thread_id)
    }) {
        segments = &segments[parent + 1..];
    }
    for segment in segments {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let path = &segment.rollout_path;
        let failed = |_: &io::Error| lineage.reads.record_failure(path);
        let file = std::fs::File::open(path).inspect_err(failed)?;
        let size = file.metadata().inspect_err(failed)?.len();
        let bytes = segment.end.map_or(size, |end| end.end_byte_offset);
        remaining = remaining.checked_sub(bytes).ok_or_else(limit)?;
        let compressed = path.extension().is_some_and(|ext| ext == "zst");
        if compressed {
            compressed_remaining = compressed_remaining.checked_sub(size).ok_or_else(limit)?;
        }
        scan.read_segment(segment, file.take(size), bytes, compressed, &cancelled)
            .inspect_err(|error| {
                if error.kind() != io::ErrorKind::Interrupted {
                    failed(error);
                }
            })?;
    }
    // The last checkpoint and its suffix are already in model replay
    scan.records
        .truncate(scan.archived.ok_or(io::ErrorKind::InvalidData)?);
    Ok(CompactedApiUsage {
        records: scan.records,
        unfinished_turn: !scan.open.is_empty(),
    })
}

struct UsageScan {
    thread_id: ThreadId,
    records: Vec<TokenUsageRecord>,
    archived: Option<usize>,
    open: HashSet<String>,
}

impl UsageScan {
    fn read_segment(
        &mut self,
        segment: &RolloutLineageSegment,
        file: io::Take<std::fs::File>,
        bytes: u64,
        compressed: bool,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<()> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        let input: Box<dyn Read> = if compressed {
            // The live writer materializes the leaf. Only frozen ancestors
            // supply a decoded byte boundary for compressed input.
            if segment.end.is_none() {
                return Err(invalid());
            }
            let mut decoder = zstd::stream::read::Decoder::new(file)?;
            decoder.window_log_max(25)?;
            Box::new(decoder)
        } else {
            Box::new(file)
        };
        let mut reader = io::BufReader::new(input.take(bytes));
        let mut line = Vec::new();
        let thread_id = self.thread_id;
        let mut next = None;
        let mut owned = false;
        let mut copied_until = None;
        loop {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            line.clear();
            let len = reader
                .by_ref()
                .take(MAX_ROLLOUT_LINE_BYTES as u64 + 1)
                .read_until(b'\n', &mut line)?;
            if len == 0 {
                break;
            }
            if len > MAX_ROLLOUT_LINE_BYTES {
                return Err(invalid());
            }
            // Reopening a rollout terminates a torn write with a newline
            // without consuming an ordinal. Skip rejected JSON, not valid
            // records with missing fields or a gap in the ordinal sequence.
            let record: Record<'_> = match serde_json::from_slice(&line) {
                Ok(record) => record,
                Err(err) if next.is_some() && (err.is_eof() || err.is_syntax()) => continue,
                Err(err) => return Err(err.into()),
            };
            if next.is_some_and(|expected| expected != record.ordinal) {
                return Err(invalid());
            }
            let first = next.is_none();
            next = Some(record.ordinal.checked_add(1).ok_or_else(invalid)?);
            if first {
                if record.kind != "session_meta" || record.ordinal >= segment.start_ordinal {
                    return Err(invalid());
                }
                let meta: Header = serde_json::from_str(record.payload.get())?;
                if meta.id != thread_id {
                    return Err(invalid());
                }
                copied_until = meta.subagent_history_start_ordinal;
                owned = copied_until.is_none()
                    && (meta.forked_from_id.is_none() || meta.history_base.is_some());
                continue;
            }
            if let Some(start) = copied_until {
                if record.ordinal < start {
                    continue;
                }
                copied_until = None;
                owned = true;
            }
            if record.ordinal < segment.start_ordinal {
                continue;
            }
            let receipt = match record.kind {
                "token_usage_record" => Some(serde_json::from_str(record.payload.get())?),
                "compacted" => {
                    let checkpoint: Checkpoint = serde_json::from_str(record.payload.get())?;
                    self.archived = Some(self.records.len());
                    // A local reset can finish installing its checkpoint before
                    // its terminal event. It won't sample after the reset.
                    // Require positive attribution to a different regular turn,
                    // not just the absence of a receipt.
                    if owned
                        && checkpoint.compaction_response_id.is_none()
                        && let Some(Resume {
                            last_started_turn_id: Some(id),
                            turn_attribution: Some(regular),
                        }) = checkpoint.resume_metadata
                        && regular.turn_id != id
                    {
                        self.open.remove(&id);
                    }
                    checkpoint.latest_token_usage_record
                }
                _ => None,
            };
            if let Some(receipt) = receipt
                && receipt.thread_id == thread_id
            {
                self.records.push(receipt);
            }
            if record.kind != "event_msg" {
                continue;
            }
            let event: TurnEvent = serde_json::from_str(record.payload.get())?;
            match event.kind.as_str() {
                "thread_settings_applied" => {
                    if let Some(owner) = event.thread_id {
                        owned = owner == thread_id;
                    }
                }
                "task_started" | "turn_started" if owned => {
                    self.open.insert(event.turn_id.ok_or_else(invalid)?);
                }
                "task_complete" | "turn_complete" if owned => {
                    self.open.remove(&event.turn_id.ok_or_else(invalid)?);
                }
                "turn_aborted" if owned => match event.turn_id {
                    Some(id) => {
                        self.open.remove(&id);
                    }
                    None => self.open.clear(),
                },
                _ => {}
            }
        }
        if reader.into_inner().limit() != 0
            || next.is_none()
            || segment
                .end
                .is_some_and(|end| Some(end.end_ordinal_exclusive) != next)
        {
            return Err(invalid());
        }
        Ok(())
    }
}
