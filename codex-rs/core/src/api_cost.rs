//! Estimates API token charges at the request boundary, before model settings can change.
//!
//! Published list prices checked 2026-12-17:
//! https://developers.openai.com/api/docs/pricing.md
//! https://developers.openai.com/api/docs/guides/prompt-caching.md
//! https://developers.openai.com/api/docs/guides/reasoning#reasoning-mode
//! Tool fees, negotiated discounts, taxes, and unrelated API calls are not included.

pub(crate) mod linked;

use codex_api::ReasoningMode;
use codex_api::ResponsesApiRequest;
use codex_protocol::ApiCostRecord;
use codex_protocol::ApiModelCost;
use codex_protocol::ApiResponseCost;
use codex_protocol::ApiTokenCost;
use codex_protocol::ApiTokenCostBreakdown;
use codex_protocol::ResponseUsageMetadata;
use codex_protocol::ThreadId;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::TokenUsageRecord;
use codex_protocol::turn_input::PromptCacheTtl;
use std::collections::HashSet;

const RATE_DATE: &str = "2026-12-17";
const LEGACY_RATE_DATE: &str = "2026-12-02";
// 2027-03-01 00:00:00 America/Los_Angeles, when the published 6.2 promotion ends
const ULTRAFAST_PROMOTION_END: i64 = 1_803_888_000;

#[derive(Clone)]
pub(crate) struct ApiCostRequest {
    model: String,
    requested_tier: Option<String>,
    pro: bool,
    twelve_hour_cache: bool,
    official_endpoint: bool,
    subscription: bool,
    compaction: bool,
    timestamp: i64,
}

impl ApiCostRequest {
    pub(crate) fn capture(
        api_request: bool,
        base_url: &str,
        request: &ResponsesApiRequest,
        timestamp: i64,
        kind: Option<crate::responses_metadata::CodexResponsesRequestKind>,
    ) -> Self {
        Self {
            subscription: !api_request,
            compaction: matches!(
                kind,
                Some(crate::responses_metadata::CodexResponsesRequestKind::Compaction(_))
            ),
            model: request.model.clone(),
            requested_tier: request.service_tier.clone(),
            pro: request
                .reasoning
                .as_ref()
                .and_then(|reasoning| reasoning.mode.as_ref())
                == Some(&ReasoningMode::Pro),
            twelve_hour_cache: request
                .prompt_cache_options
                .is_some_and(|options| options.ttl == PromptCacheTtl::TwelveHours),
            // Do not silently apply OpenAI prices to a proxy, Azure, or a regional endpoint
            official_endpoint: base_url.trim_end_matches('/') == "https://api.openai.com/v1",
            timestamp,
        }
    }

    // A transport rewrite can disqualify the configured endpoint, but an OpenAI
    // response doesn't establish the rates a proxy charges.
    pub(crate) fn restrict_http_origin(&mut self, origin: &url::Origin) {
        self.official_endpoint &= origin.ascii_serialization() == "https://api.openai.com";
    }

    pub(crate) fn restrict_to_dispatched_endpoint(&mut self, dispatched: &Self) {
        self.official_endpoint &= dispatched.official_endpoint;
    }

    pub(crate) fn estimate(
        &self,
        usage: Option<&TokenUsage>,
        metadata: Option<&ResponseUsageMetadata>,
    ) -> ApiResponseCost {
        let model = metadata
            .and_then(|meta| meta.response_model.clone())
            .unwrap_or_else(|| self.model.clone());
        let tier = metadata
            .and_then(|meta| meta.service_tier.clone())
            .or_else(|| {
                // Other requested tiers can fall back. Only an explicit default is unambiguous
                // when an older service omits its applied tier from the response.
                self.requested_tier
                    .as_deref()
                    .filter(|tier| *tier == "default")
                    .map(str::to_owned)
            });
        // A subscription tier doesn't identify an API service tier. Compare its
        // reported usage to the same standard API rates across plans.
        let pricing_tier = if self.subscription {
            Some("default")
        } else {
            tier.as_deref()
        };
        let result = if !self.subscription && !self.official_endpoint {
            Err("provider pricing unavailable")
        } else if let Some(usage) = usage {
            Self::price(
                &model,
                pricing_tier,
                usage,
                metadata,
                self.twelve_hour_cache,
                Some(self.timestamp),
            )
        } else {
            Err("response usage unavailable")
        };
        ApiResponseCost {
            model,
            service_tier: tier,
            pro: self.pro,
            subscription: self.subscription,
            compaction: self.compaction,
            rate_date: RATE_DATE.to_owned(),
            cost: result.as_ref().ok().cloned(),
            unavailable_reason: result.err().map(str::to_owned),
        }
    }

    // Pro reports the aggregate tokens used to produce the answer. The model's
    // usual token rates apply to that usage without a separate Pro multiplier.
    fn price(
        model: &str,
        tier: Option<&str>,
        usage: &TokenUsage,
        metadata: Option<&ResponseUsageMetadata>,
        twelve_hour_cache: bool,
        timestamp: Option<i64>,
    ) -> Result<ApiTokenCostBreakdown, &'static str> {
        let model = match model {
            "gpt-5.5-2026-04-23" => "gpt-5.5",
            "gpt-5.6" => "gpt-5.6-sol",
            _ => model,
        };
        let input = u64::try_from(usage.input_tokens).map_err(|_| "invalid usage breakdown")?;
        let cached =
            u64::try_from(usage.cached_input_tokens).map_err(|_| "invalid usage breakdown")?;
        let writes =
            u64::try_from(usage.cache_write_input_tokens).map_err(|_| "invalid usage breakdown")?;
        let output = u64::try_from(usage.output_tokens).map_err(|_| "invalid usage breakdown")?;
        let ordinary = input
            .checked_sub(cached)
            .and_then(|n| n.checked_sub(writes))
            .ok_or("invalid usage breakdown")?;
        // Before GPT-5.6, cache writes cost the same as ordinary input
        let (ordinary, writes) = if model == "gpt-5.5" {
            (ordinary + writes, 0)
        } else {
            (ordinary, writes)
        };
        if usage.reasoning_output_tokens < 0 || usage.reasoning_output_tokens > usage.output_tokens
        {
            return Err("invalid usage breakdown");
        }
        // Nanodollars per token: a published $1 per million is 1,000 nanodollars.
        // Exact known IDs only; a new or custom model must not inherit another model's rates.
        let (input_rate, cached_rate, output_rate): (u64, u64, u64) = match model {
            "gpt-6.3-astra" | "gpt-6.2-astra" => (8_000, 400, 40_000),
            "gpt-6.2-sol" | "gpt-6.1-sol" => (2_000, 100, 10_000),
            "gpt-6-astra" => (10_000, 1_000, 50_000),
            "gpt-6.1-terra" => (1_000, 50, 5_000),
            "gpt-6-luna" => (100, 10, 500),
            "gpt-6-sol" => (2_000, 200, 10_000),
            "gpt-5.6-sol" | "gpt-5.5" => (5_000, 500, 30_000),
            "gpt-5.6-terra" => (2_000, 200, 12_000),
            "gpt-5.6-luna" => (200, 20, 1_200),
            _ => return Err("model pricing unavailable"),
        };
        let long = input > ApiModelCost::SHORT_CONTEXT_LIMIT;
        let (tier_num, tier_den) = match tier {
            Some("default" | "standard") => (1_u64, 1_u64),
            Some("priority" | "fast") if model == "gpt-5.5" => {
                if long {
                    return Err("service tier pricing unavailable");
                }
                (5, 2)
            }
            Some("priority" | "fast") => (2, 1),
            Some("flex") => match model {
                "gpt-6.3-astra" | "gpt-6.2-astra" | "gpt-6.2-sol" => {
                    return Err("service tier pricing unavailable");
                }
                _ => (1, 2),
            },
            Some("ultrafast") => match model {
                "gpt-6.2-astra" | "gpt-6.2-sol" => (
                    if timestamp.ok_or("request time unavailable")? < ULTRAFAST_PROMOTION_END {
                        3
                    } else {
                        6
                    },
                    1,
                ),
                "gpt-6-astra" | "gpt-6.1-sol" => (6, 1),
                _ => return Err("service tier pricing unavailable"),
            },
            _ => return Err("applied service tier unavailable"),
        };
        let input_rate = input_rate * if long { 2 } else { 1 };
        let cached_rate = cached_rate * if long { 2 } else { 1 };
        let output_rate = output_rate * if long { 3 } else { 2 } / 2;
        let write_details = metadata
            .and_then(|meta| meta.metadata.as_ref())
            .and_then(|raw| raw.get("input_tokens_details"))
            .and_then(|raw| raw.get("cache_write_tokens_details"));
        let (short_writes, long_writes) = if writes == 0 {
            (0, 0)
        } else if let Some(details) = write_details {
            let short = details
                .get("ttl_30m_tokens")
                .and_then(serde_json::Value::as_u64)
                .ok_or("cache-write lifetime breakdown unavailable")?;
            let long = details
                .get("ttl_12h_tokens")
                .and_then(serde_json::Value::as_u64)
                .ok_or("cache-write lifetime breakdown unavailable")?;
            if short.checked_add(long) != Some(writes) {
                return Err("invalid cache-write lifetime breakdown");
            }
            (short, long)
        } else if twelve_hour_cache {
            (0, writes)
        } else {
            (writes, 0)
        };
        let charge = |count: u64, rate: u64, numerator: u64, denominator: u64| {
            let amount = u128::from(count) * u128::from(rate) * u128::from(numerator);
            u64::try_from((amount + u128::from(denominator) / 2) / u128::from(denominator))
                .map_err(|_| "cost exceeds supported range")
        };
        let cost = ApiTokenCostBreakdown {
            input_usd_nanos: charge(ordinary, input_rate, tier_num, tier_den)?,
            cached_input_usd_nanos: charge(cached, cached_rate, tier_num, tier_den)?,
            cache_write_usd_nanos: charge(short_writes, input_rate, tier_num * 5, tier_den * 4)?
                .checked_add(charge(long_writes, input_rate, tier_num * 5, tier_den * 2)?)
                .ok_or("cost exceeds supported range")?,
            // Reasoning is already included in output_tokens; do not charge it twice
            output_usd_nanos: charge(output, output_rate, tier_num, tier_den)?,
        };
        cost.total_usd_nanos()
            .ok_or("cost exceeds supported range")?;
        Ok(cost)
    }
}

// The notification targets a turn, but its price covers the thread. Keep the
// published count with its target even as new responses change the ledger or
// the context manager starts measuring another request.
#[derive(Default)]
pub(crate) enum UsageReplay {
    #[default]
    Unattributed,
    Invalidated,
    Receipt(String),
    Count(String, TokenUsageInfo),
}

impl UsageReplay {
    pub(crate) fn turn_id(&self) -> Option<&str> {
        match self {
            Self::Count(id, _) | Self::Receipt(id) => Some(id),
            Self::Unattributed | Self::Invalidated => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct ApiCostLedger {
    total: Option<ApiTokenCost>,
    seen_responses: HashSet<String>,
    history_incomplete: bool,
}

impl ApiCostLedger {
    pub(crate) fn total(&self) -> Option<ApiTokenCost> {
        self.total.clone()
    }

    pub(crate) fn history_incomplete(&self) -> bool {
        self.history_incomplete
            || self
                .total
                .as_ref()
                .is_some_and(|total| total.history_incomplete)
    }

    pub(crate) fn mark_history_incomplete(&mut self) {
        self.history_incomplete = true;
        if let Some(total) = &mut self.total {
            total.history_incomplete = true;
        }
    }

    fn missing_rate(reason: &str) -> bool {
        matches!(
            reason,
            "model pricing unavailable" | "Pro reasoning pricing unavailable"
        )
    }

    pub(crate) fn has_legacy_pricing_gap(total: &ApiTokenCost) -> bool {
        total.unpriced_responses != 0
            && total.rate_dates.iter().any(|date| date == LEGACY_RATE_DATE)
            && total
                .unavailable_reasons
                .iter()
                .any(|reason| Self::missing_rate(reason))
    }

    pub(crate) fn restore<'a>(
        &mut self,
        owner: ThreadId,
        record: Option<&TokenUsageRecord>,
        records: impl Iterator<Item = &'a TokenUsageRecord>,
    ) {
        // A history reset cannot refund requests already made in this runtime
        if self.total.is_some() {
            return;
        }
        let Some(record) = record.filter(|record| record.thread_id == owner) else {
            return;
        };
        self.seen_responses.insert(record.response_id.clone());
        if let Some(cost) = &record.api_cost {
            let owned = records
                .filter(|record| record.thread_id == owner)
                .collect::<Vec<_>>();
            // Match the old charges before pricing any gaps. Their individual
            // receipts still lack the prices we'll add to the subtotal.
            let mut total = cost.total.clone();
            total.recover_models(owner, owned.iter().copied());
            self.total = Some(Self::restore_total(total, owned.into_iter()));
        } else if record.usage.total_tokens > 0 {
            self.history_incomplete = true;
        }
    }

    fn restore_total<'a>(
        total: ApiTokenCost,
        records: impl Iterator<Item = &'a TokenUsageRecord>,
    ) -> ApiTokenCost {
        if !Self::has_legacy_pricing_gap(&total) {
            return total;
        }

        let mut seen = HashSet::new();
        let mut gaps = Vec::new();
        let mut priced = ApiTokenCostBreakdown::default();
        let mut priced_dates = Vec::new();
        for record in records {
            let Some(response) = record
                .api_cost
                .as_ref()
                .and_then(|cost| cost.response.as_ref())
            else {
                continue;
            };
            if response.subscription || !seen.insert(record.response_id.as_str()) {
                continue;
            }
            if let Some(cost) = &response.cost {
                let Some(sum) = priced.checked_add(cost) else {
                    return total;
                };
                priced = sum;
                if !priced_dates.contains(&response.rate_date) {
                    priced_dates.push(response.rate_date.clone());
                }
            } else {
                gaps.push((record, response));
            }
        }

        // A repaired total doesn't rewrite the old receipts. Once the thread has used
        // both tables, a truncated set of those receipts can match the remaining gap
        // count by accident. Match the existing charges and their amounts too.
        let mixed = total.rate_dates != [LEGACY_RATE_DATE];
        if gaps.len() as u64 != total.unpriced_responses
            || (mixed
                && ((seen.len() - gaps.len()) as u64 != total.priced_responses
                    || priced != total.priced))
        {
            return total;
        }

        // Keep previously priced responses at their original rates. Replay only
        // the gaps, since the old table omitted GPT-6.3 Astra and all Pro usage.
        let mut base = total.clone();
        base.unpriced_responses = 0;
        base.unavailable_reasons.clear();
        if mixed || base.priced_responses == 0 {
            base.rate_dates = priced_dates;
        }
        let mut recovered = Self {
            total: Some(base),
            ..Self::default()
        };
        for (record, response) in gaps {
            let mut response = response.clone();
            // Only the official endpoint could produce these two errors. Old
            // records lack the write lifetime and request time, so use Codex's
            // default 30-minute writes and skip time-dependent prices.
            if response.rate_date == LEGACY_RATE_DATE
                && response
                    .unavailable_reason
                    .as_deref()
                    .is_some_and(Self::missing_rate)
                && record.usage.total_tokens > 0
                && let Ok(cost) = ApiCostRequest::price(
                    &response.model,
                    response.service_tier.as_deref(),
                    &record.usage,
                    /*metadata*/ None,
                    /*twelve_hour_cache*/ false,
                    /*timestamp*/ None,
                )
            {
                response.cost = Some(cost);
                response.rate_date = RATE_DATE.to_owned();
                response.unavailable_reason = None;
            }
            recovered.record(&record.response_id, response, record.usage.input_tokens);
        }

        if let Some(recovered) = recovered.total
            && recovered.priced_responses > total.priced_responses
        {
            return recovered;
        }
        total
    }

    pub(crate) fn record(
        &mut self,
        response_id: &str,
        response: ApiResponseCost,
        input_tokens: i64,
    ) -> Option<ApiCostRecord> {
        if !self.seen_responses.insert(response_id.to_owned()) {
            return None;
        }
        let total = self.total.get_or_insert_with(|| ApiTokenCost {
            history_incomplete: self.history_incomplete,
            ..Default::default()
        });
        if !total.rate_dates.contains(&response.rate_date) {
            total.rate_dates.push(response.rate_date.clone());
        }
        let (priced, known, unknown, models) = if response.subscription {
            let sub = total.subscription.get_or_insert_default();
            (
                &mut sub.priced,
                &mut sub.priced_responses,
                &mut sub.unpriced_responses,
                &mut sub.models,
            )
        } else {
            (
                &mut total.priced,
                &mut total.priced_responses,
                &mut total.unpriced_responses,
                &mut total.models,
            )
        };
        if let Some(cost) = &response.cost
            && let Some(sum) = priced.checked_add(cost)
            && let Some(count) = known.checked_add(1)
            && let Some(nanos) = cost.total_usd_nanos()
            && ApiModelCost::response(&response.model, input_tokens, nanos, response.compaction)
                .merge(models)
                .is_some()
        {
            *priced = sum;
            *known = count;
        } else {
            *unknown = unknown.saturating_add(1);
            let reason = response
                .unavailable_reason
                .as_deref()
                .unwrap_or("cost exceeds supported range")
                .to_owned();
            if !total.unavailable_reasons.contains(&reason) {
                total.unavailable_reasons.push(reason);
            }
        }
        Some(ApiCostRecord {
            response: Some(response),
            total: total.clone(),
        })
    }
}
