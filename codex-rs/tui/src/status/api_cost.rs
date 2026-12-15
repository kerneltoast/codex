//! Local prices for retained model usage, independent of account credits

use codex_protocol::ApiCostTree;
use codex_protocol::ApiModelCost;
use codex_protocol::ApiTokenCost;
use codex_protocol::ApiTokenCostBreakdown;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Text;

fn dollars(nanos: u64) -> String {
    let value = nanos as f64 / 1_000_000_000.0;
    if nanos == 0 {
        "$0.00".to_owned()
    } else if nanos < 100_000 {
        "<$0.0001".to_owned()
    } else if nanos < 10_000_000 {
        format!("${value:.4}")
    } else {
        format!("${value:.2}")
    }
}

fn subtotal(priced: &ApiTokenCostBreakdown, known: u64, partial: bool) -> String {
    let Some(total) = priced.total_usd_nanos().filter(|_| known > 0) else {
        return "cost unavailable".to_owned();
    };
    let amount = dollars(total);
    let approximation = if amount.starts_with('<') { "" } else { "~" };
    let qualifier = if partial { " (partial)" } else { "" };
    format!("{approximation}{amount}{qualifier}")
}

pub(crate) fn format_api_token_cost(
    own: Option<&ApiTokenCost>,
    tree: Option<&ApiCostTree>,
) -> Option<String> {
    let (scope, cost) = match tree {
        Some(tree) => ("API tree", &tree.total),
        None => ("API thread", own?),
    };
    if cost.priced_responses == 0 && cost.unpriced_responses == 0 {
        return None;
    }
    let amount = subtotal(
        &cost.priced,
        cost.priced_responses,
        cost.history_incomplete || cost.unpriced_responses != 0,
    );
    Some(format!("{scope} {amount}"))
}

pub(crate) fn format_api_token_cost_detail(
    own: Option<&ApiTokenCost>,
    tree: Option<&ApiCostTree>,
) -> Option<String> {
    let mut text = format_api_token_cost(own, tree)?;
    let cost = match tree {
        Some(tree) => &tree.total,
        None => own?,
    };
    if cost.priced_responses > 0 && cost.priced.total_usd_nanos().is_some() {
        text.push_str(&format!(
            "; input {}, cached input {}, cache writes {}, output {}",
            dollars(cost.priced.input_usd_nanos),
            dollars(cost.priced.cached_input_usd_nanos),
            dollars(cost.priced.cache_write_usd_nanos),
            dollars(cost.priced.output_usd_nanos),
        ));
    }
    text.push_str(". Retained model usage, not key spend. See /cost for details.");
    // The reasons cover both API requests and subscription equivalents
    if cost.unpriced_responses != 0
        && !cost.unavailable_reasons.is_empty()
        && cost
            .subscription
            .as_ref()
            .is_none_or(|s| s.unpriced_responses == 0)
    {
        text.push_str(&format!(
            " Unavailable: {}.",
            cost.unavailable_reasons.join(", ")
        ));
    }
    if cost.history_incomplete {
        text.push_str(" Earlier usage or linked threads may be missing.");
    }
    Some(text)
}

struct Prices<'a> {
    priced: &'a ApiTokenCostBreakdown,
    responses: u64,
    missing: u64,
    models: &'a [ApiModelCost],
}

fn prices(cost: &ApiTokenCost, equivalent: bool) -> Option<Prices<'_>> {
    if equivalent {
        let plan = cost.subscription.as_ref()?;
        Some(Prices {
            priced: &plan.priced,
            responses: plan.priced_responses,
            missing: plan.unpriced_responses,
            models: &plan.models,
        })
    } else {
        Some(Prices {
            priced: &cost.priced,
            responses: cost.priced_responses,
            missing: cost.unpriced_responses,
            models: &cost.models,
        })
    }
}

fn add_section(
    lines: &mut Vec<Line<'static>>,
    own: Option<&ApiTokenCost>,
    tree: Option<&ApiCostTree>,
    temporary: Option<&ApiTokenCost>,
    total: &ApiTokenCost,
    equivalent: bool,
) {
    let Some(group) = prices(total, equivalent) else {
        return;
    };
    if group.responses == 0 && group.missing == 0 {
        return;
    }
    let label = if equivalent {
        "Codex login at API rates"
    } else {
        "API token estimate"
    };
    let price = subtotal(
        group.priced,
        group.responses,
        group.missing != 0 || total.history_incomplete,
    );
    lines.push(vec![label.bold(), "  ".into(), price.bold()].into());
    if equivalent {
        lines.push("For subscription plans, these are standard API cost equivalents for your usage, not charges against your plan.".into());
    }
    if group.missing > 0 {
        let count = group.missing;
        let noun = if count == 1 { "request" } else { "requests" };
        lines.push(format!("No price for {count} {noun}.").into());
    }
    let Some(amount) = group
        .priced
        .total_usd_nanos()
        .filter(|_| group.responses != 0)
    else {
        return;
    };
    let mut models = group.models.iter().collect::<Vec<_>>();
    models.sort_by_key(|m| (std::cmp::Reverse(m.usd_nanos), &m.model));
    let mut attributed = 0_u128;
    let mut count = 0_u128;
    let mut long = 0_u128;
    let mut long_count = 0_u128;
    let mut compact = 0_u128;
    let mut compact_count = 0_u128;
    for m in models {
        let calls = m.responses;
        let noun = if calls == 1 { "response" } else { "responses" };
        let mut row = format!("  {}  {}  ({calls} {noun})", m.model, dollars(m.usd_nanos));
        if m.long_context_responses != 0 {
            row.push_str(&format!(
                "  long context: {}",
                dollars(m.long_context_usd_nanos)
            ));
        }
        lines.push(row.into());
        attributed += u128::from(m.usd_nanos);
        count += u128::from(calls);
        long += u128::from(m.long_context_usd_nanos);
        long_count += u128::from(m.long_context_responses);
        compact += u128::from(m.compaction_usd_nanos);
        compact_count += u128::from(m.compaction_responses);
    }
    if attributed < u128::from(amount) || count < u128::from(group.responses) {
        let other = u128::from(amount).saturating_sub(attributed);
        lines.push(
            format!(
                "  Older usage without a model breakdown  {}",
                dollars(other as u64)
            )
            .into(),
        );
    }
    if long_count != 0 && long <= u128::from(amount) {
        let noun = if long_count == 1 {
            "response"
        } else {
            "responses"
        };
        lines.push(
            format!(
                "Long context: {} in {long_count} {noun} (full price, included above)",
                dollars(long as u64)
            )
            .into(),
        );
    }
    if compact_count != 0 && compact <= u128::from(amount) {
        let noun = if compact_count == 1 {
            "response"
        } else {
            "responses"
        };
        lines.push(
            format!(
                "Compaction: {} in {compact_count} {noun} (included above)",
                dollars(compact as u64)
            )
            .into(),
        );
    }
    let parts = group.priced;
    lines.push(
        format!(
            "Input {}   Cache reads {}   Cache writes {}   Output {}",
            dollars(parts.input_usd_nanos),
            dollars(parts.cached_input_usd_nanos),
            dollars(parts.cache_write_usd_nanos),
            dollars(parts.output_usd_nanos)
        )
        .into(),
    );
    if let Some(tree) = tree {
        lines.push("By thread (included above):".into());
        if let Some(here) = own.and_then(|cost| prices(cost, equivalent))
            && here.responses != 0
            && let Some(amount) = here.priced.total_usd_nanos()
        {
            lines.push(format!("  This thread  {}", dollars(amount)).into());
        }
        if let Some(helper) = temporary.and_then(|cost| prices(cost, equivalent))
            && (helper.responses > 0 || helper.missing > 0)
        {
            let price = subtotal(helper.priced, helper.responses, helper.missing > 0);
            lines.push(format!("  Temporary helpers  {price}").into());
        }
        for (name, linked) in [
            ("Subagents", &tree.subagents),
            ("Approval reviews", &tree.reviews),
            ("Attached threads", &tree.attached),
        ] {
            let share = if equivalent {
                linked.equivalent_usd_nanos
            } else {
                linked.usd_nanos
            };
            if share > 0 {
                lines.push(format!("  {name}  {}", dollars(share)).into());
            }
        }
    }
}

pub(crate) fn cost_report(
    own: Option<&ApiTokenCost>,
    tree: Option<&ApiCostTree>,
    temporary: Option<&ApiTokenCost>,
    plan_login: bool,
) -> Text<'static> {
    let title = if tree.is_some() {
        "Cost of this thread and linked threads"
    } else {
        "Cost of this thread"
    };
    let mut lines = vec![Line::from(title.bold())];
    let Some(cost) = tree.map(|tree| &tree.total).or(own) else {
        lines.push("No retained cost records are available yet.".into());
        if plan_login {
            lines.push(
                "For subscription plans, the report shows API cost equivalents, not plan charges."
                    .into(),
            );
        }
        return Text::from(lines);
    };
    if let Some(tree) = tree {
        let agents = tree.subagents.threads;
        let reviews = tree.reviews.threads;
        let attached = tree.attached.threads;
        if agents != 0 || reviews != 0 || attached != 0 {
            lines.push(format!(
                "Linked threads with records: subagents {agents}, reviews {reviews}, attached {attached}."
            ).into());
        }
    }
    add_section(&mut lines, own, tree, temporary, cost, false);
    add_section(&mut lines, own, tree, temporary, cost, true);
    if plan_login && cost.subscription.is_none() {
        lines.push("No Codex login receipts yet. For subscription plans, the report shows API cost equivalents, not plan charges.".into());
    }
    if cost
        .models
        .iter()
        .chain(cost.subscription.iter().flat_map(|s| &s.models))
        .any(|m| m.long_context_responses != 0)
    {
        lines.push(Line::from("Long context means more than 272,000 input tokens in one request, including cached tokens. Compaction can overlap.".dim()));
    }
    if cost.history_incomplete {
        lines.push("Earlier usage or linked threads may be missing.".into());
    }
    if !cost.unavailable_reasons.is_empty() {
        lines.push(format!("Missing prices: {}.", cost.unavailable_reasons.join(", ")).into());
    }
    if !cost.rate_dates.is_empty() {
        lines.push(Line::from(
            format!("List prices dated {}.", cost.rate_dates.join(", ")).dim(),
        ));
    }
    if temporary.is_some() {
        lines.push(Line::from("Temporary helpers include only title and recap receipts seen in this view. Their costs aren't saved.".dim()));
    }
    lines.push(Line::from("Retained model usage, including summaries. Excludes tool fees and independent API calls. Not a key balance.".dim()));
    Text::from(lines)
}
