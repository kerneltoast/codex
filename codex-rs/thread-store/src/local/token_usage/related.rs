//! Recover the latest owned receipts of related threads without resuming them

use super::Checkpoint;
use crate::LinkedApiCost;
use crate::LinkedApiCosts;
use crate::LinkedThreadKind;
use crate::LoadThreadHistoryParams;
use crate::LocalThreadStore;
use crate::local::thread_rollout_resolver;
use codex_protocol::ApiTokenCost;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::TokenUsageRecord;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::HashSet;
use std::io;
use std::io::Read;
use std::io::Seek;

// Don't turn one resume into an unbounded scan of the entire agent tree. A
// cumulative receipt normally fits near the end of a single JSONL file.
const MAX_THREADS: usize = 1024;
const MAX_TAIL: usize = 4 * 1024 * 1024;
const MAX_BYTES: usize = 64 * 1024 * 1024;

impl LocalThreadStore {
    /// Prices belong to the selected rollout, including for archived agents.
    /// The spawn index doesn't cover attached conversations or review calls.
    pub async fn linked_api_costs(&self, root: ThreadId) -> LinkedApiCosts {
        let mut result = LinkedApiCosts::default();
        let Some(db) = self.state_db().await else {
            result.incomplete = true;
            return result;
        };
        let mut pending = vec![root];
        let mut seen = HashSet::from([root]);
        let mut accepted = HashSet::from([root]);
        let mut budget = MAX_BYTES;
        while let Some(parent) = pending.pop() {
            // Leave room for one extra row to detect truncation
            let limit = (MAX_THREADS - seen.len() + 1) as u32;
            let Ok(children) = db.list_linked_thread_ids(parent, limit).await else {
                result.incomplete = true;
                continue;
            };
            for (id, attached) in children {
                let kind = if attached {
                    LinkedThreadKind::Attached
                } else {
                    LinkedThreadKind::Subagent
                };
                if !seen.insert(id) {
                    result.incomplete = true;
                    continue;
                }
                if seen.len() > MAX_THREADS || budget == 0 {
                    result.incomplete = true;
                    return result;
                }
                let Some((meta, path)) = self.cost_source(id).await else {
                    result.incomplete = true;
                    continue;
                };
                if kind.parent(&meta) != Some(parent) {
                    result.incomplete = true;
                    continue;
                }
                accepted.insert(id);
                result
                    .threads
                    .push(read_cost(path, parent, id, kind, &mut budget).await);
                pending.push(id);
            }
        }

        // A shared turn identifies candidates, not owners. A child can have its
        // own root turns. Query once for all verified parents and check the
        // review role and parent in the selected header.
        let Ok(pool) = self.thread_history_db().await else {
            result.incomplete = true;
            return result;
        };
        let mut query = sqlx::QueryBuilder::new(
            "SELECT DISTINCT thread_id FROM thread_turns
             WHERE root_turn_id IN (SELECT turn_id FROM thread_turns WHERE thread_id IN (",
        );
        let mut ids = query.separated(", ");
        for id in &accepted {
            ids.push_bind(id.to_string());
        }
        query.push(")) LIMIT ").push_bind(MAX_THREADS as i64);
        let Ok(reviews) = query.build_query_scalar::<String>().fetch_all(pool).await else {
            result.incomplete = true;
            return result;
        };
        result.incomplete |= reviews.len() >= MAX_THREADS;
        for candidate in reviews {
            let Ok(id) = ThreadId::try_from(candidate) else {
                result.incomplete = true;
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            if budget == 0 || seen.len() > MAX_THREADS {
                result.incomplete = true;
                break;
            }
            let Some((meta, path)) = self.cost_source(id).await else {
                result.incomplete = true;
                continue;
            };
            let kind = LinkedThreadKind::Review;
            if let Some(parent) = kind.parent(&meta)
                && accepted.contains(&parent)
            {
                result
                    .threads
                    .push(read_cost(path, parent, id, kind, &mut budget).await);
            }
        }
        result
    }

    async fn cost_source(&self, id: ThreadId) -> Option<(SessionMeta, std::path::PathBuf)> {
        let selected = thread_rollout_resolver::resolve_for_session_meta(
            self,
            &LoadThreadHistoryParams {
                thread_id: id,
                include_archived: true,
            },
        )
        .await
        .ok()??;
        let meta = match selected.session_meta {
            Some(meta) => meta,
            None => {
                codex_rollout::read_session_meta_line(&selected.path)
                    .await
                    .ok()?
                    .meta
            }
        };
        (meta.id == id).then_some((meta, selected.path))
    }
}

impl LinkedThreadKind {
    fn parent(self, meta: &SessionMeta) -> Option<ThreadId> {
        match self {
            Self::Subagent if !meta.attached_thread => meta
                .source
                .parent_thread_id()
                .filter(|id| meta.parent_thread_id.is_none_or(|parent| parent == *id)),
            Self::Attached if meta.attached_thread => meta.forked_from_id,
            Self::Review if codex_state::is_guardian_review_source(&meta.source) => {
                meta.parent_thread_id
            }
            _ => None,
        }
    }
}

async fn read_cost(
    path: std::path::PathBuf,
    parent: ThreadId,
    id: ThreadId,
    kind: LinkedThreadKind,
    budget: &mut usize,
) -> LinkedApiCost {
    let allowance = (*budget).min(MAX_TAIL);
    let receipt = tokio::task::spawn_blocking(move || tail(&path, id, allowance))
        .await
        .ok()
        .and_then(Result::ok);
    let (cost, incomplete, bytes) = receipt.unwrap_or((None, true, allowance));
    *budget -= bytes;
    LinkedApiCost {
        kind,
        parent,
        id,
        cost,
        incomplete,
    }
}

// Limit bytes read, not just the size of a single JSONL record. A large pending
// tool result can otherwise hide the last receipt behind an arbitrarily long
// scan.
struct LimitedTail {
    file: std::fs::File,
    left: usize,
}

impl Read for LimitedTail {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.left.min(buf.len());
        let n = self.file.read(&mut buf[..len])?;
        self.left -= n;
        Ok(n)
    }
}

impl Seek for LimitedTail {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: String,
    payload: Box<RawValue>,
}

fn tail(
    path: &std::path::Path,
    id: ThreadId,
    allowance: usize,
) -> io::Result<(Option<ApiTokenCost>, bool, usize)> {
    let file = std::fs::File::open(path)?;
    if path.extension().is_some_and(|s| s == "zst") {
        let size = file.metadata()?.len();
        if size > allowance as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = Vec::new();
        let mut decoder = zstd::stream::read::Decoder::new(file.take(size))?;
        decoder.window_log_max(25)?;
        decoder.take(allowance as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > allowance {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (cost, incomplete) = latest(io::Cursor::new(&bytes), id)?;
        return Ok((cost, incomplete, bytes.len().max(size as usize)));
    }
    let mut reader = LimitedTail {
        file,
        left: allowance,
    };
    let (cost, incomplete) = latest(&mut reader, id)?;
    Ok((cost, incomplete, allowance - reader.left))
}

fn latest(reader: impl Read + Seek, id: ThreadId) -> io::Result<(Option<ApiTokenCost>, bool)> {
    let mut scanner = codex_rollout::ReverseJsonlScanner::new(reader)?;
    let mut records = Vec::new();
    let mut incomplete = false;
    let mut unmetered = 0;
    let mut priced_ids = HashSet::new();
    let mut best = None;
    loop {
        let line = match scanner.scan_next::<Line>() {
            Ok(Some(codex_rollout::ScanOutcome::Parsed(line))) => line,
            Ok(Some(codex_rollout::ScanOutcome::Rejected(_))) => {
                incomplete = true;
                continue;
            }
            Ok(None) => break,
            Err(_) => {
                incomplete = true;
                break;
            }
        };
        let receipt = match line.kind.as_str() {
            "token_usage_record" => {
                serde_json::from_str::<TokenUsageRecord>(line.payload.get()).map(Some)
            }
            "compacted" => serde_json::from_str::<Checkpoint>(line.payload.get())
                .map(|saved| saved.latest_token_usage_record),
            _ => continue,
        };
        let Ok(receipt) = receipt else {
            // The outer line can be intact even if its payload is invalid
            incomplete = true;
            continue;
        };
        let Some(record) = receipt.filter(|r| r.thread_id == id) else {
            continue;
        };
        let Some(cost) = &record.api_cost else {
            if record.usage.total_tokens > 0 {
                unmetered = unmetered.max(record.thread_token_usage.total_tokens);
            }
            continue;
        };
        // A background response can land between capture and publication of an
        // older checkpoint. Look back to the standalone receipt.
        let total = &cost.total;
        let key = (
            total.response_count(),
            record.thread_token_usage.total_tokens,
            total.history_incomplete,
        );
        if best.as_ref().is_none_or(|(previous, _)| key > *previous) {
            best = Some((key, total.clone()));
        }
        let standalone = line.kind == "token_usage_record";
        if cost
            .response
            .as_ref()
            .is_some_and(|response| !response.subscription && response.cost.is_some())
        {
            priced_ids.insert(record.response_id.clone());
        }
        let attributed = best.as_ref().is_some_and(|(_, saved)| {
            !saved.models.is_empty() || priced_ids.len() as u64 >= saved.priced_responses
        });
        records.push(record);
        // Older clients saved model names on individual receipts only. Stay
        // within the tail budget even when we can't group all of them.
        if standalone && attributed {
            break;
        }
    }
    let tokens = best.as_ref().map_or(0, |(key, _)| key.1);
    let cost = best.map(|(_, mut total)| {
        total.recover_models(id, records.iter().rev());
        total
    });
    Ok((cost, incomplete || unmetered > tokens))
}
