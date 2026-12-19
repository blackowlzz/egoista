//! Token and cost totals from `store.ts` (`usageSummary` and its helpers).

use egoista_contracts::Usage;
use serde::Serialize;

/// A usage report's counts, without the context meter and model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct UsageTotal {
    #[serde(rename = "inputTokens")]
    pub input_tokens: f64,
    #[serde(rename = "cachedInputTokens")]
    pub cached_input_tokens: f64,
    #[serde(rename = "outputTokens")]
    pub output_tokens: f64,
    #[serde(rename = "reasoningTokens")]
    pub reasoning_tokens: f64,
    #[serde(rename = "totalTokens")]
    pub total_tokens: f64,
    #[serde(rename = "costUsd", skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// The thread's own total, and the day's total.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct UsageSummary {
    pub session: UsageTotal,
    pub today: UsageTotal,
}

pub(crate) struct UsageSample {
    pub total: UsageTotal,
    pub cumulative: bool,
}

/// ACP can report context occupancy and cumulative cost without end-turn token
/// accounting. Keep the cost, but don't turn "tokens currently in context" into
/// tokens processed by the session summary.
pub fn without_context(usage: &Usage) -> UsageTotal {
    let total = UsageTotal {
        input_tokens: usage.input_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        output_tokens: usage.output_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        total_tokens: usage.total_tokens,
        cost_usd: usage.cost_usd,
    };
    let context_only = usage.context_window.is_some_and(|window| window != 0.0)
        && total.input_tokens == 0.0
        && total.cached_input_tokens == 0.0
        && total.output_tokens == 0.0
        && total.reasoning_tokens == 0.0;
    if context_only { UsageTotal { total_tokens: 0.0, ..total } } else { total }
}

pub fn add_usage(left: UsageTotal, right: UsageTotal) -> UsageTotal {
    let has_cost = left.cost_usd.is_some() || right.cost_usd.is_some();
    UsageTotal {
        input_tokens: left.input_tokens + right.input_tokens,
        cached_input_tokens: left.cached_input_tokens + right.cached_input_tokens,
        output_tokens: left.output_tokens + right.output_tokens,
        reasoning_tokens: left.reasoning_tokens + right.reasoning_tokens,
        total_tokens: left.total_tokens + right.total_tokens,
        cost_usd: has_cost.then(|| left.cost_usd.unwrap_or(0.0) + right.cost_usd.unwrap_or(0.0)),
    }
}

/// A running total that reports no cost leaves the cost where the previous one put it.
pub fn running_total(current: UsageTotal, previous: Option<&UsageTotal>) -> UsageTotal {
    match previous.and_then(|previous| previous.cost_usd) {
        Some(cost) if current.cost_usd.is_none() => UsageTotal { cost_usd: Some(cost), ..current },
        _ => current,
    }
}

/// What a running total added since the previous one; a counter that went back restarted.
pub fn usage_increment(current: UsageTotal, previous: Option<&UsageTotal>) -> UsageTotal {
    let previous = previous.copied().unwrap_or_default();
    let delta = |now: f64, before: f64| if now >= before { now - before } else { now };
    UsageTotal {
        input_tokens: delta(current.input_tokens, previous.input_tokens),
        cached_input_tokens: delta(current.cached_input_tokens, previous.cached_input_tokens),
        output_tokens: delta(current.output_tokens, previous.output_tokens),
        reasoning_tokens: delta(current.reasoning_tokens, previous.reasoning_tokens),
        total_tokens: delta(current.total_tokens, previous.total_tokens),
        cost_usd: current.cost_usd.map(|cost| delta(cost, previous.cost_usd.unwrap_or(0.0))),
    }
}
