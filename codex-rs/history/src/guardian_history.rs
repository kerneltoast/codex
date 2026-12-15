//! Model-invisible Guardian transcript checkpoints and retained-section delivery proof.
//! Entries preserve rollback provenance and allocation ordinals. Readers also accept
//! metadata-free checkpoints and legacy string IDs.

use std::borrow::Cow;

use codex_protocol::models::ResponseItem;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use crate::CodexHarnessMetadata;
use crate::ResponseItemEnvelope;
use crate::rollout_payload::ItemPayload;

/// Host omission notices delivered by a complete retained-instructions section.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GuardianRetainedOmissions {
    pub user_instructions: bool,
    pub assistant_context: bool,
}

/// Content-free accounting for the bounded original transcript currently held by the host.
/// Omission counters cover this capture only; old checkpoints do not prove earlier coverage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GuardianHistoryRetention {
    pub user_messages: usize,
    pub user_bytes: usize,
    pub other_items: usize,
    pub other_bytes: usize,
    pub user_messages_evicted: u64,
    pub other_items_evicted: u64,
    pub oversized_user_messages: u64,
    pub oversized_other_items: u64,
    pub user_messages_reduced_to_text: u64,
    pub prior_coverage_unknown: bool,
    pub bytes_limit_per_kind: usize,
}

/// Original review evidence, separate from the compacted model conversation.
/// Hosts enforce transcript retention limits both when saving and restoring it.
#[derive(Clone, PartialEq)]
pub struct GuardianHistoryCheckpoint(pub Vec<ResponseItemEnvelope>);

#[derive(Serialize, Deserialize, JsonSchema)]
struct Entry<'a> {
    #[serde(flatten)]
    item: ItemPayload<'a, ResponseItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guardian_metadata: Option<Cow<'a, CodexHarnessMetadata>>,
}

impl Serialize for GuardianHistoryCheckpoint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|entry| Entry {
            item: (&entry.item).into(),
            guardian_metadata: entry.metadata.as_ref().map(Cow::Borrowed),
        }))
    }
}

impl<'de> Deserialize<'de> for GuardianHistoryCheckpoint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(
            Vec::<Entry<'_>>::deserialize(deserializer)?
                .into_iter()
                .map(|entry| ResponseItemEnvelope {
                    item: entry.item.into(),
                    metadata: entry.guardian_metadata.map(Cow::into_owned),
                })
                .collect(),
        ))
    }
}

impl JsonSchema for GuardianHistoryCheckpoint {
    fn schema_name() -> String {
        "GuardianHistoryCheckpoint".to_owned()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::schema::Schema {
        Vec::<Entry<'_>>::json_schema(generator)
    }
}

impl std::fmt::Debug for GuardianHistoryCheckpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GuardianHistoryCheckpoint")
            .field("items", &self.0.len())
            .finish()
    }
}
