//! Local list-price estimates for reported API token usage, not account invoices

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// Integer nanodollars retain sub-cent charges until the UI formats the total
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApiTokenCostBreakdown {
    #[ts(type = "number")]
    pub input_usd_nanos: u64,
    #[ts(type = "number")]
    pub cached_input_usd_nanos: u64,
    #[ts(type = "number")]
    pub cache_write_usd_nanos: u64,
    #[ts(type = "number")]
    pub output_usd_nanos: u64,
}

impl ApiTokenCostBreakdown {
    pub fn total_usd_nanos(&self) -> Option<u64> {
        self.input_usd_nanos
            .checked_add(self.cached_input_usd_nanos)?
            .checked_add(self.cache_write_usd_nanos)?
            .checked_add(self.output_usd_nanos)
    }

    pub fn checked_add(&self, other: &Self) -> Option<Self> {
        let sum = Self {
            input_usd_nanos: self.input_usd_nanos.checked_add(other.input_usd_nanos)?,
            cached_input_usd_nanos: self
                .cached_input_usd_nanos
                .checked_add(other.cached_input_usd_nanos)?,
            cache_write_usd_nanos: self
                .cache_write_usd_nanos
                .checked_add(other.cache_write_usd_nanos)?,
            output_usd_nanos: self.output_usd_nanos.checked_add(other.output_usd_nanos)?,
        };
        sum.total_usd_nanos()?;
        Some(sum)
    }
}

/// Pricing identity captured for one request; switching models cannot reprice it
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApiResponseCost {
    pub model: String,
    pub service_tier: Option<String>,
    pub pro: bool,
    /// This is a standard API equivalent, not an API charge
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<bool>")]
    pub subscription: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<bool>")]
    pub compaction: bool,
    pub rate_date: String,
    pub cost: Option<ApiTokenCostBreakdown>,
    pub unavailable_reason: Option<String>,
}

/// The long-context figures include the full cost of those requests, not just
/// the premium over short-context pricing.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApiModelCost {
    pub model: String,
    #[ts(type = "number")]
    pub responses: u64,
    #[ts(type = "number")]
    pub usd_nanos: u64,
    #[ts(type = "number")]
    pub long_context_responses: u64,
    #[ts(type = "number")]
    pub long_context_usd_nanos: u64,
    #[ts(type = "number")]
    pub compaction_responses: u64,
    #[ts(type = "number")]
    pub compaction_usd_nanos: u64,
}

impl ApiModelCost {
    pub const SHORT_CONTEXT_LIMIT: u64 = 272_000;

    pub fn response(model: &str, input_tokens: i64, usd_nanos: u64, compaction: bool) -> Self {
        let long = input_tokens > Self::SHORT_CONTEXT_LIMIT as i64;
        Self {
            model: model.to_owned(),
            responses: 1,
            usd_nanos,
            long_context_responses: u64::from(long),
            long_context_usd_nanos: if long { usd_nanos } else { 0 },
            compaction_responses: u64::from(compaction),
            compaction_usd_nanos: if compaction { usd_nanos } else { 0 },
        }
    }

    pub fn merge(&self, models: &mut Vec<Self>) -> Option<()> {
        if let Some(entry) = models.iter_mut().find(|entry| entry.model == self.model) {
            *entry = Self {
                model: self.model.clone(),
                responses: entry.responses.checked_add(self.responses)?,
                usd_nanos: entry.usd_nanos.checked_add(self.usd_nanos)?,
                long_context_responses: entry
                    .long_context_responses
                    .checked_add(self.long_context_responses)?,
                long_context_usd_nanos: entry
                    .long_context_usd_nanos
                    .checked_add(self.long_context_usd_nanos)?,
                compaction_responses: entry
                    .compaction_responses
                    .checked_add(self.compaction_responses)?,
                compaction_usd_nanos: entry
                    .compaction_usd_nanos
                    .checked_add(self.compaction_usd_nanos)?,
            };
        } else {
            models.push(self.clone());
        }
        Some(())
    }
}

/// What the reported subscription usage would cost at standard API rates. This
/// never contributes to the API spend estimate.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApiSubscriptionCost {
    pub priced: ApiTokenCostBreakdown,
    #[ts(type = "number")]
    pub priced_responses: u64,
    #[ts(type = "number")]
    pub unpriced_responses: u64,
    pub models: Vec<ApiModelCost>,
}

/// Cumulative costs belonging to this thread, excluding separately billed child threads
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApiTokenCost {
    pub priced: ApiTokenCostBreakdown,
    #[serde(default)]
    pub rate_dates: Vec<String>,
    #[ts(type = "number")]
    pub priced_responses: u64,
    #[ts(type = "number")]
    pub unpriced_responses: u64,
    pub unavailable_reasons: Vec<String>,
    /// Older usage, missing response records, or a previous client may leave a gap
    pub history_incomplete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<Vec<ApiModelCost>>")]
    pub models: Vec<ApiModelCost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub subscription: Option<Box<ApiSubscriptionCost>>,
}

impl ApiTokenCost {
    /// Old checkpoints saved a subtotal but no model groups. Reconstruct those
    /// groups only if the unique receipts explain the whole subtotal.
    pub fn recover_models<'a>(
        &mut self,
        owner: crate::ThreadId,
        records: impl Iterator<Item = &'a crate::protocol::TokenUsageRecord>,
    ) {
        if self
            .models
            .iter()
            .map(|model| u128::from(model.responses))
            .sum::<u128>()
            >= u128::from(self.priced_responses)
        {
            return;
        }
        let mut ids = std::collections::HashMap::new();
        let mut sum = ApiTokenCostBreakdown::default();
        let mut models = Vec::new();
        for record in records.filter(|r| r.thread_id == owner) {
            let Some(response) = record.api_cost.as_ref().and_then(|c| c.response.as_ref()) else {
                continue;
            };
            let Some(cost) = response.cost.as_ref() else {
                continue;
            };
            if response.subscription {
                continue;
            }
            // Checkpoints can repeat a receipt. A conflicting copy leaves its
            // attribution ambiguous even if the dollar amounts agree.
            let evidence = (response, record.usage.input_tokens);
            if let Some(previous) = ids.insert(&record.response_id, evidence) {
                if previous != evidence {
                    return;
                }
                continue;
            }
            let Some(next) = sum.checked_add(cost) else {
                return;
            };
            sum = next;
            let Some(nanos) = cost.total_usd_nanos() else {
                return;
            };
            let entry = ApiModelCost::response(
                &response.model,
                record.usage.input_tokens,
                nanos,
                response.compaction,
            );
            if entry.merge(&mut models).is_none() {
                return;
            }
        }
        if ids.len() as u64 == self.priced_responses && sum == self.priced {
            self.models = models;
        }
    }

    /// Add a separate subtotal, returning the API and equivalent amounts added.
    /// On overflow, leave both totals unchanged.
    pub fn include(&mut self, own: &Self) -> Option<(u64, u64)> {
        // Don't commit a partial addition if a stored counter overflows
        let mut next = self.clone();
        next.priced = next.priced.checked_add(&own.priced)?;
        next.priced_responses = next.priced_responses.checked_add(own.priced_responses)?;
        next.unpriced_responses = next
            .unpriced_responses
            .checked_add(own.unpriced_responses)?;
        for model in &own.models {
            model.merge(&mut next.models)?;
        }
        let mut equivalent = 0;
        if let Some(sub) = &own.subscription {
            let subtotal = next.subscription.get_or_insert_default();
            subtotal.priced = subtotal.priced.checked_add(&sub.priced)?;
            subtotal.priced_responses = subtotal
                .priced_responses
                .checked_add(sub.priced_responses)?;
            subtotal.unpriced_responses = subtotal
                .unpriced_responses
                .checked_add(sub.unpriced_responses)?;
            for model in &sub.models {
                model.merge(&mut subtotal.models)?;
            }
            equivalent = sub.priced.total_usd_nanos()?;
        }
        next.history_incomplete |= own.history_incomplete;
        for (list, items) in [
            (&mut next.rate_dates, &own.rate_dates),
            (&mut next.unavailable_reasons, &own.unavailable_reasons),
        ] {
            for item in items {
                if !list.contains(item) {
                    list.push(item.clone());
                }
            }
        }
        *self = next;
        Some((own.priced.total_usd_nanos()?, equivalent))
    }

    /// Order checkpoints by receipts, including requests with unknown usage
    pub fn response_count(&self) -> u128 {
        let api = u128::from(self.priced_responses) + u128::from(self.unpriced_responses);
        api + self.subscription.as_ref().map_or(0, |s| {
            u128::from(s.priced_responses) + u128::from(s.unpriced_responses)
        })
    }
}

/// Stored with the ordinary token-usage record and retained by compaction checkpoints
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApiCostRecord {
    pub response: Option<ApiResponseCost>,
    pub total: ApiTokenCost,
}

/// Costs incurred by one class of linked threads, excluding the viewed thread
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApiLinkedCost {
    #[ts(type = "number")]
    pub threads: u64,
    #[ts(type = "number")]
    pub usd_nanos: u64,
    #[ts(type = "number")]
    pub equivalent_usd_nanos: u64,
}

/// Display-only totals for a thread and its known related threads. Rollouts
/// store only the owning thread's cost, not this combined value.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApiCostTree {
    pub total: ApiTokenCost,
    pub subagents: ApiLinkedCost,
    pub reviews: ApiLinkedCost,
    pub attached: ApiLinkedCost,
}
