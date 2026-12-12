use std::collections::BTreeMap;

use crate::api_cost::{ApiCostAggregation, pricing_metadata};
use crate::domain::{
    AttributionSummary, Confidence, LimitBucket, LimitWindow, ModelUsage, Provenance,
    RateObservation, TaskRecord, ThreadWindowUsage, TokenUsage, TurnRecord, TurnWindowUsage,
    UsageCall, WindowAnalysis, WindowDescriptor, WindowUsage,
};
use crate::model_catalog::{
    PricingTier, credit_rates, fallback_credit_rates, long_context_input_threshold,
    model_supports_credit_long_context,
};
use crate::time::{Duration, UtcTimestamp};

const FIVE_HOURS_MINS: i64 = 300;
const WEEK_MINS: i64 = 10_080;
const ANALYZED_WINDOW_DURATIONS: [i64; 2] = [FIVE_HOURS_MINS, WEEK_MINS];
const RESET_DRIFT_SECS: i64 = 120;
const DEFAULT_CODEX_BUCKET: &str = "codex";
const SPARK_MODEL: &str = "gpt-5.3-codex-spark";
pub(crate) const ESTIMATOR_REVISION: u32 = crate::model_catalog::BUNDLED_ESTIMATOR_REVISION;
/// Raw estimator units that represent one published Codex credit-rate unit.
/// Token rates are expressed in eighths of a credit per million tokens, so
/// both scales must be removed before an absolute weight is shown to users.
pub(crate) const ESTIMATED_COST_UNITS_PER_CREDIT: u128 = 8_000_000;

pub(crate) fn current_estimator_revision() -> u32 {
    crate::model_catalog::estimator_revision()
}

#[derive(Clone, Copy)]
pub(crate) struct EstimatedUsageWeight {
    /// Base Codex credit-card proxy without API long-context multipliers.
    pub(crate) units: u128,
    /// Additional units produced only by the optional API long-context rule.
    pub(crate) api_long_context_extra_units: u128,
    /// The model did not have an estimate for the selected tier.
    pub(crate) used_model_fallback: bool,
    pub(crate) used_token_breakdown_fallback: bool,
    pub(crate) used_long_context_pricing: bool,
    pub(crate) used_long_context_detection_fallback: bool,
}

impl EstimatedUsageWeight {
    #[cfg(test)]
    pub(crate) fn units_with_api_long_context(self) -> u128 {
        self.units.saturating_add(self.api_long_context_extra_units)
    }
}

#[derive(Clone, Copy, Default)]
struct UsageAccumulator {
    tokens: TokenUsage,
    estimated_cost_units: u128,
    api_long_context_extra_cost_units: u128,
}

impl UsageAccumulator {
    fn add_call(&mut self, call: &UsageCall, estimated: EstimatedUsageWeight) {
        self.tokens.add_assign(call.tokens);
        self.estimated_cost_units = self.estimated_cost_units.saturating_add(estimated.units);
        self.api_long_context_extra_cost_units = self
            .api_long_context_extra_cost_units
            .saturating_add(estimated.api_long_context_extra_units);
    }

    fn projected_cost_units(self, api_long_context: bool) -> u128 {
        if api_long_context {
            self.estimated_cost_units
                .saturating_add(self.api_long_context_extra_cost_units)
        } else {
            self.estimated_cost_units
        }
    }
}

#[derive(Default)]
struct WindowAggregation {
    local_usage: UsageAccumulator,
    task_usage: BTreeMap<String, UsageAccumulator>,
    turn_usage: BTreeMap<(String, String), UsageAccumulator>,
    model_usage: BTreeMap<String, UsageAccumulator>,
    used_model_fallback: bool,
    used_token_breakdown_fallback: bool,
    used_long_context_detection_fallback: bool,
    api_cost: ApiCostAggregation,
}

#[derive(Clone, Copy)]
struct SelectedWindow<'a> {
    bucket: &'a LimitBucket,
    window: &'a LimitWindow,
    starts_at: UtcTimestamp,
    ends_at: UtcTimestamp,
}

/// Calculates raw local-token shares and low-confidence quota estimates for
/// the current normal Codex five-hour and weekly rate-limit windows.
///
/// Spark calls are excluded. EST uses the published Standard, Fast, or Ultrafast
/// token weights for included Codex usage. Raw token totals and TOKEN% shares
/// are independent of those weights.
pub fn analyze_windows(
    tasks: &[TaskRecord],
    _turns: &[TurnRecord],
    calls: &[UsageCall],
    _observations: &[RateObservation],
    limits: &[LimitBucket],
    now: UtcTimestamp,
) -> Vec<WindowAnalysis> {
    let settled = is_settled(tasks);
    select_windows(limits, now)
        .into_iter()
        .map(|selected| analyze_selected_window(calls, selected, now, settled))
        .collect()
}

/// Preserves the original five-hour API and projects its result onto the legacy
/// per-task, per-turn, model and attribution fields.
pub fn analyze_current_window(
    tasks: &mut [TaskRecord],
    turns: &mut [TurnRecord],
    calls: &[UsageCall],
    observations: &[RateObservation],
    limits: &[LimitBucket],
    now: UtcTimestamp,
) -> (Vec<ModelUsage>, AttributionSummary) {
    let analyses = analyze_windows(tasks, turns, calls, observations, limits, now);
    project_five_hour_analysis(tasks, turns, &analyses)
}

pub(crate) fn project_five_hour_analysis(
    tasks: &mut [TaskRecord],
    turns: &mut [TurnRecord],
    analyses: &[WindowAnalysis],
) -> (Vec<ModelUsage>, AttributionSummary) {
    reset_records(tasks, turns);
    let Some(analysis) = analyses.iter().find(|analysis| {
        analysis.duration_mins == FIVE_HOURS_MINS
            && analysis.attribution.window.as_ref().is_some_and(|window| {
                window
                    .limit_id
                    .trim()
                    .eq_ignore_ascii_case(DEFAULT_CODEX_BUCKET)
            })
    }) else {
        return (
            Vec::new(),
            AttributionSummary {
                settled: is_settled(tasks),
                ..AttributionSummary::default()
            },
        );
    };

    let thread_usage = analysis
        .threads
        .iter()
        .map(|thread| (thread.thread_id.as_str(), thread.usage))
        .collect::<BTreeMap<_, _>>();
    let turn_usage = analysis
        .turns
        .iter()
        .map(|turn| ((turn.thread_id.as_str(), turn.turn_id.as_str()), turn.usage))
        .collect::<BTreeMap<_, _>>();

    for task in tasks {
        if let Some(usage) = thread_usage.get(task.thread_id.as_str()).copied() {
            task.window_token_usage = usage.token_usage;
            task.local_token_share_percent = usage.local_token_share_percent;
            task.estimated_quota_percent = usage.estimated_quota_percent;
            task.quota_confidence = usage.quota_confidence;
            task.api_equivalent_cost = Some(usage.api_equivalent_cost);
        }
    }
    for turn in turns {
        if let Some(usage) = turn_usage
            .get(&(turn.thread_id.as_str(), turn.turn_id.as_str()))
            .copied()
        {
            turn.window_token_usage = usage.token_usage;
            turn.local_token_share_percent = usage.local_token_share_percent;
            turn.estimated_quota_percent = usage.estimated_quota_percent;
            turn.quota_confidence = usage.quota_confidence;
            turn.api_equivalent_cost = Some(usage.api_equivalent_cost);
        }
    }

    (analysis.models.clone(), analysis.attribution.clone())
}

fn is_settled(tasks: &[TaskRecord]) -> bool {
    tasks.iter().all(|task| {
        matches!(
            task.status,
            crate::domain::TaskStatus::Idle
                | crate::domain::TaskStatus::Completed
                | crate::domain::TaskStatus::Interrupted
                | crate::domain::TaskStatus::Failed
        )
    })
}

fn analyze_selected_window(
    calls: &[UsageCall],
    selected: SelectedWindow<'_>,
    now: UtcTimestamp,
    settled: bool,
) -> WindowAnalysis {
    let quota_window_stale = matches!(
        selected.bucket.provenance,
        Provenance::Stale | Provenance::Unknown
    );
    let mut aggregation = WindowAggregation::default();

    for call in calls.iter().filter(|call| {
        call.timestamp >= selected.starts_at
            && call.timestamp <= now
            && call.timestamp <= selected.ends_at
    }) {
        aggregation.api_cost.add_call(call);
        if is_spark_model(call.model.as_deref()) {
            aggregation
                .task_usage
                .entry(call.thread_id.clone())
                .or_default();
            if let Some(turn_id) = &call.turn_id {
                aggregation
                    .turn_usage
                    .entry((call.thread_id.clone(), turn_id.clone()))
                    .or_default();
            }
            continue;
        }
        let estimated_cost = estimate_call_weight(call);
        aggregation.used_model_fallback |= estimated_cost.used_model_fallback;
        aggregation.used_token_breakdown_fallback |= estimated_cost.used_token_breakdown_fallback;
        aggregation.used_long_context_detection_fallback |=
            estimated_cost.used_long_context_detection_fallback;
        aggregation.local_usage.add_call(call, estimated_cost);
        aggregation
            .task_usage
            .entry(call.thread_id.clone())
            .or_default()
            .add_call(call, estimated_cost);
        if let Some(turn_id) = &call.turn_id {
            aggregation
                .turn_usage
                .entry((call.thread_id.clone(), turn_id.clone()))
                .or_default()
                .add_call(call, estimated_cost);
        }
        aggregation
            .model_usage
            .entry(model_name(call))
            .or_default()
            .add_call(call, estimated_cost);
    }

    let api_long_context =
        build_window_analysis(selected, settled, true, &aggregation, quota_window_stale);
    let mut base =
        build_window_analysis(selected, settled, false, &aggregation, quota_window_stale);
    base.api_long_context = Some(Box::new(api_long_context));
    base
}

fn build_window_analysis(
    selected: SelectedWindow<'_>,
    settled: bool,
    api_long_context: bool,
    aggregation: &WindowAggregation,
    quota_window_stale: bool,
) -> WindowAnalysis {
    let local_token_usage = aggregation.local_usage.tokens;
    let total_tokens = local_token_usage.total_tokens;
    let total_estimated_cost_units = aggregation
        .local_usage
        .projected_cost_units(api_long_context);

    let used_percent = selected.window.used_percent.clamp(0.0, 100.0);
    let confidence = if total_tokens == 0 {
        Confidence::Unknown
    } else {
        Confidence::Low
    };
    let usage_for = |usage: UsageAccumulator, api_equivalent_cost| {
        let local_token_share_percent = token_share(usage.tokens, total_tokens);
        let quota_confidence = if usage.tokens.is_zero() {
            Confidence::Unknown
        } else {
            confidence
        };
        WindowUsage {
            token_usage: usage.tokens,
            local_token_share_percent,
            estimated_quota_percent: used_percent
                * cost_share(
                    usage.projected_cost_units(api_long_context),
                    total_estimated_cost_units,
                )
                / 100.0,
            quota_confidence,
            api_equivalent_cost,
        }
    };

    let threads = aggregation
        .task_usage
        .iter()
        .map(|(thread_id, usage)| ThreadWindowUsage {
            thread_id: thread_id.clone(),
            usage: usage_for(*usage, aggregation.api_cost.thread(thread_id)),
        })
        .collect();
    let turns = aggregation
        .turn_usage
        .iter()
        .map(|((thread_id, turn_id), usage)| TurnWindowUsage {
            thread_id: thread_id.clone(),
            turn_id: turn_id.clone(),
            usage: usage_for(*usage, aggregation.api_cost.turn(thread_id, turn_id)),
        })
        .collect();
    let models = aggregation
        .model_usage
        .iter()
        .map(|(model, usage)| ModelUsage {
            local_token_share_percent: token_share(usage.tokens, total_tokens),
            estimated_quota_percent: used_percent
                * cost_share(
                    usage.projected_cost_units(api_long_context),
                    total_estimated_cost_units,
                )
                / 100.0,
            quota_confidence: confidence,
            model: model.clone(),
            token_usage: usage.tokens,
            api_equivalent_cost: aggregation.api_cost.model(model),
        })
        .collect();

    let summary = AttributionSummary {
        window: Some(WindowDescriptor {
            limit_id: selected.bucket.limit_id.clone(),
            label: selected.window.label(),
            starts_at: selected.starts_at,
            ends_at: selected.ends_at,
            used_percent,
        }),
        local_token_usage,
        observed_delta_percent: 0.0,
        estimated_assigned_percent: 0.0,
        proxy_projected_percent: if total_tokens == 0 { 0.0 } else { used_percent },
        unattributed_percent: used_percent,
        attribution_coverage_percent: 0.0,
        external_activity_possible: true,
        confidence,
        method: if total_tokens == 0 {
            "codex_gauge_without_local_tokens".to_string()
        } else {
            "current_codex_gauge_credit_rate_weighted_proxy".to_string()
        },
        settled,
    };

    let mut partial_reasons = Vec::new();
    if quota_window_stale {
        partial_reasons.push("quota_window_stale".to_string());
    }
    if aggregation.used_model_fallback {
        partial_reasons.push("unpriced_model_rate_fallback".to_string());
    }
    if aggregation.used_token_breakdown_fallback {
        partial_reasons.push("token_breakdown_missing".to_string());
    }
    if api_long_context && aggregation.used_long_context_detection_fallback {
        partial_reasons.push("long_context_usage_unknown".to_string());
    }

    WindowAnalysis {
        duration_mins: selected
            .window
            .window_duration_mins
            .expect("selected windows always have a duration"),
        partial: !partial_reasons.is_empty(),
        partial_reasons,
        attribution: summary,
        threads,
        turns,
        models,
        api_equivalent_cost: aggregation.api_cost.total(),
        api_pricing: pricing_metadata(),
        api_long_context: None,
    }
}

fn reset_records(tasks: &mut [TaskRecord], turns: &mut [TurnRecord]) {
    for task in tasks {
        task.window_token_usage = TokenUsage::default();
        task.local_token_share_percent = 0.0;
        task.estimated_quota_percent = 0.0;
        task.quota_confidence = Confidence::Unknown;
        task.api_equivalent_cost = None;
    }
    for turn in turns {
        turn.window_token_usage = TokenUsage::default();
        turn.local_token_share_percent = 0.0;
        turn.estimated_quota_percent = 0.0;
        turn.quota_confidence = Confidence::Unknown;
        turn.api_equivalent_cost = None;
    }
}

fn select_windows(limits: &[LimitBucket], now: UtcTimestamp) -> Vec<SelectedWindow<'_>> {
    let mut usable = Vec::new();
    let mut invalid_windows = 0;
    for bucket in limits {
        if !bucket
            .limit_id
            .trim()
            .eq_ignore_ascii_case(DEFAULT_CODEX_BUCKET)
        {
            continue;
        }
        for window in [&bucket.primary, &bucket.secondary].into_iter().flatten() {
            if !window
                .window_duration_mins
                .is_some_and(|duration| ANALYZED_WINDOW_DURATIONS.contains(&duration))
            {
                continue;
            }
            match usable_window(bucket, window) {
                Some(selected) if is_current_window(&selected, now) => usable.push(selected),
                Some(_) => {}
                None => invalid_windows += 1,
            }
        }
    }
    if invalid_windows > 0 {
        use crate::trace::{TraceFields, TraceOutcome, process_trace_log};
        process_trace_log()
            .span("attribution.invalid_windows", TraceFields::new())
            .finish(
                TraceOutcome::Skipped,
                TraceFields::new().usize("count", invalid_windows),
            );
    }
    usable.sort_by(|left, right| {
        left.window
            .window_duration_mins
            .cmp(&right.window.window_duration_mins)
            .then_with(|| bucket_priority(left.bucket).cmp(&bucket_priority(right.bucket)))
            .then_with(|| right.bucket.as_of.cmp(&left.bucket.as_of))
            .then_with(|| left.ends_at.cmp(&right.ends_at))
    });
    let mut selected: Vec<SelectedWindow<'_>> = Vec::new();
    for window in usable {
        let already_selected = selected.iter().any(|previous| {
            previous.window.window_duration_mins == window.window.window_duration_mins
        });
        if !already_selected {
            selected.push(window);
        }
    }
    selected
}

fn bucket_priority(bucket: &LimitBucket) -> u8 {
    match bucket.provenance {
        Provenance::ServerSnapshot => 0,
        Provenance::Live => 1,
        Provenance::LocalExact => 2,
        Provenance::Inferred => 3,
        Provenance::Estimated => 4,
        Provenance::Stale => 5,
        Provenance::Unknown => 6,
    }
}

pub(crate) fn is_spark_model(model: Option<&str>) -> bool {
    model.is_some_and(|model| model.trim().eq_ignore_ascii_case(SPARK_MODEL))
}

fn is_current_window(window: &SelectedWindow<'_>, now: UtcTimestamp) -> bool {
    let earliest = window
        .starts_at
        .checked_sub_signed(Duration::seconds(RESET_DRIFT_SECS))
        .unwrap_or(UtcTimestamp::MIN);
    now >= earliest && now < window.ends_at
}

fn usable_window<'a>(
    bucket: &'a LimitBucket,
    window: &'a LimitWindow,
) -> Option<SelectedWindow<'a>> {
    let duration = window.window_duration_mins.filter(|minutes| *minutes > 0)?;
    let ends_at = window.resets_at?;
    Some(SelectedWindow {
        bucket,
        window,
        starts_at: ends_at.checked_sub_signed(Duration::try_minutes(duration)?)?,
        ends_at,
    })
}

fn token_share(tokens: TokenUsage, total_tokens: u64) -> f64 {
    if total_tokens == 0 {
        0.0
    } else {
        tokens.total_tokens as f64 / total_tokens as f64 * 100.0
    }
}

fn cost_share(estimated_cost_units: u128, total_estimated_cost_units: u128) -> f64 {
    if total_estimated_cost_units == 0 {
        0.0
    } else {
        estimated_cost_units as f64 / total_estimated_cost_units as f64 * 100.0
    }
}

pub(crate) fn estimate_call_weight(call: &UsageCall) -> EstimatedUsageWeight {
    let tier =
        PricingTier::from_recorded(call.service_tier.as_deref()).unwrap_or(PricingTier::Standard);
    let published_rates = credit_rates(call.model.as_deref(), tier);
    let used_model_fallback = published_rates.is_none() && !call.tokens.is_zero();
    let base_rates = published_rates.unwrap_or_else(|| fallback_credit_rates(tier));

    let tokens = call.tokens;
    let used_token_breakdown_fallback = tokens.unclassified() > 0;
    let cached_input_tokens = tokens.cached_input_tokens.min(tokens.input_tokens);
    let input_tokens =
        (tokens.input_tokens - cached_input_tokens).saturating_add(tokens.unclassified());
    let output_tokens = tokens.output_tokens;

    // The surcharge is decided per model request, never from a turn/thread
    // aggregate. A missing request sample is still provably short when its
    // aggregate input upper bound does not exceed the threshold.
    let supports_long_context_pricing =
        published_rates.is_some() && model_supports_long_context_pricing(call.model.as_deref());
    let exact_request_input_tokens =
        (call.request_usage_exact && !used_token_breakdown_fallback).then_some(tokens.input_tokens);
    let aggregate_input_upper_bound = if used_token_breakdown_fallback {
        tokens.total_tokens
    } else {
        tokens.input_tokens
    };
    let (used_long_context_pricing, used_long_context_detection_fallback) =
        if !supports_long_context_pricing || tokens.is_zero() {
            (false, false)
        } else if let Some(request_input_tokens) = exact_request_input_tokens {
            (request_input_tokens > long_context_input_threshold(), false)
        } else if aggregate_input_upper_bound <= long_context_input_threshold() {
            (false, false)
        } else {
            (false, true)
        };
    let long_context_rates = if used_long_context_pricing {
        base_rates.long_context()
    } else {
        base_rates
    };

    let units = u128::from(input_tokens)
        .saturating_mul(base_rates.input)
        .saturating_add(u128::from(cached_input_tokens).saturating_mul(base_rates.cached_input))
        .saturating_add(u128::from(output_tokens).saturating_mul(base_rates.output));
    let api_long_context_units = u128::from(input_tokens)
        .saturating_mul(long_context_rates.input)
        .saturating_add(
            u128::from(cached_input_tokens).saturating_mul(long_context_rates.cached_input),
        )
        .saturating_add(u128::from(output_tokens).saturating_mul(long_context_rates.output));

    EstimatedUsageWeight {
        units,
        api_long_context_extra_units: api_long_context_units.saturating_sub(units),
        used_model_fallback,
        used_token_breakdown_fallback,
        used_long_context_pricing,
        used_long_context_detection_fallback,
    }
}

fn model_supports_long_context_pricing(model: Option<&str>) -> bool {
    model_supports_credit_long_context(model)
}

fn model_name(call: &UsageCall) -> String {
    call.model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_windows_rejects_invalid_input_and_checks_datetime_boundaries() {
        fn bucket(id: &str, duration: i64, reset: UtcTimestamp) -> LimitBucket {
            LimitBucket {
                limit_id: id.to_owned(),
                limit_name: None,
                plan_type: None,
                primary: Some(LimitWindow::new(10.0, Some(duration), Some(reset))),
                secondary: None,
                credits: None,
                rate_limit_reached_type: None,
                provenance: Provenance::ServerSnapshot,
                as_of: reset,
            }
        }
        let now = UtcTimestamp::now();
        for id in ["codex", "unrelated"] {
            for duration in [i64::MAX, 0, -1, 301] {
                assert!(select_windows(&[bucket(id, duration, now)], now).is_empty());
            }
        }
        for duration in ANALYZED_WINDOW_DURATIONS {
            let reset = now + Duration::minutes(60);
            let limits = [bucket("codex", duration, reset)];
            let selected = select_windows(&limits, now);
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].starts_at, reset - Duration::minutes(duration));

            let min = UtcTimestamp::MIN;
            assert!(select_windows(&[bucket("codex", duration, min)], min).is_empty());
            let limits = [bucket("codex", duration, min + Duration::minutes(duration))];
            assert_eq!(select_windows(&limits, min).len(), 1);
            let max = UtcTimestamp::MAX;
            let limits = [bucket("codex", duration, max)];
            assert_eq!(select_windows(&limits, max - Duration::seconds(1)).len(), 1);
            assert!(select_windows(&limits, max).is_empty());
        }
    }

    fn rated_call(model: &str, fast: bool, tokens: TokenUsage) -> UsageCall {
        UsageCall {
            timestamp: UtcTimestamp::now(),
            thread_id: "thread".to_string(),
            turn_id: Some("turn".to_string()),
            usage_event_id: None,
            usage_event_identity_exact: false,
            model: Some(model.to_string()),
            service_tier: fast.then(|| "priority".to_string()),
            tokens,
            request_usage_exact: true,
        }
    }

    #[test]
    fn published_codex_credit_rate_matrix_uses_each_model_and_tier() {
        let tokens = TokenUsage {
            unclassified_tokens: 0,
            input_tokens: 13,
            cached_input_tokens: 3,
            cache_write_input_tokens: 0,
            output_tokens: 2,
            reasoning_output_tokens: 1,
            total_tokens: 999,
        };
        let cases = [
            ("gpt-6.3-astra", 32_240, 64_480),
            ("gpt-6.2-astra", 32_240, 64_480),
            ("gpt-6.2-sol", 8_060, 16_120),
            ("gpt-6-astra", 40_600, 101_500),
            ("gpt-6.1-sol", 8_060, 20_150),
            ("gpt-6.1-terra", 4_030, 10_075),
            ("gpt-6-sol", 8_120, 20_300),
            ("gpt-6-luna", 406, 1_015),
            ("gpt-5.6-sol", 22_300, 55_750),
            ("gpt-5.6", 22_300, 55_750),
            ("daybreak-blue-latest", 22_300, 55_750),
            ("gpt-daybreak-blue-latest", 22_300, 55_750),
            ("gpt-5.6-terra", 8_920, 22_300),
            ("gpt-5.6-luna", 892, 2_230),
            ("gpt-5.5", 22_300, 55_750),
            ("daybreak-red-latest", 55_750, 139_375),
            ("gpt-daybreak-red-latest", 55_750, 139_375),
            ("gpt-5.6-cyber", 55_750, 139_375),
            ("gpt-5.5-cyber", 55_750, 139_375),
            ("gpt-5.4", 11_150, 22_300),
            ("gpt-5.4-mini", 3_353, 6_706),
            ("gpt-5.3-codex", 9_205, 9_205),
            ("gpt-5.2", 9_205, 9_205),
            ("gpt-5.2-codex", 9_205, 9_205),
        ];

        for (model, standard, fast) in cases {
            let standard_cost = estimate_call_weight(&rated_call(model, false, tokens));
            assert_eq!(standard_cost.units, standard, "{model} Standard");
            assert!(!standard_cost.used_model_fallback);
            assert!(!standard_cost.used_token_breakdown_fallback);

            let fast_cost = estimate_call_weight(&rated_call(model, true, tokens));
            assert_eq!(fast_cost.units, fast, "{model} Fast");
            assert!(!fast_cost.used_model_fallback);
            assert!(!fast_cost.used_token_breakdown_fallback);
        }
    }

    #[test]
    fn current_daybreak_aliases_are_case_insensitive_and_do_not_fallback() {
        let tokens = TokenUsage {
            input_tokens: 13,
            cached_input_tokens: 3,
            output_tokens: 2,
            total_tokens: 15,
            ..TokenUsage::default()
        };
        let cases = [
            ("  DAYBREAK-BLUE-LATEST  ", "gpt-5.6-sol"),
            ("  GPT-DAYBREAK-BLUE-LATEST  ", "gpt-5.6-sol"),
            ("  DAYBREAK-RED-LATEST  ", "gpt-5.6-cyber"),
            ("  GPT-DAYBREAK-RED-LATEST  ", "gpt-5.6-cyber"),
            ("  GPT-5.5-CYBER  ", "gpt-5.6-cyber"),
        ];

        for (alias, canonical) in cases {
            for fast in [false, true] {
                let alias_cost = estimate_call_weight(&rated_call(alias, fast, tokens));
                let canonical_cost = estimate_call_weight(&rated_call(canonical, fast, tokens));
                assert_eq!(alias_cost.units, canonical_cost.units, "{alias}");
                assert!(!alias_cost.used_model_fallback, "{alias}");
                assert!(!alias_cost.used_token_breakdown_fallback, "{alias}");
            }
        }
    }

    #[test]
    fn pricing_fallbacks_are_explicit_and_keep_a_nonzero_denominator() {
        let unknown = rated_call(
            "unknown-model",
            true,
            TokenUsage {
                input_tokens: 10,
                total_tokens: 10,
                ..TokenUsage::default()
            },
        );
        let unknown_cost = estimate_call_weight(&unknown);
        assert_eq!(unknown_cost.units, 1_000);
        assert!(unknown_cost.used_model_fallback);
        assert!(!unknown_cost.used_token_breakdown_fallback);

        let total_only = rated_call(
            "gpt-5.6-luna",
            false,
            TokenUsage {
                total_tokens: 7,
                ..TokenUsage::default()
            },
        );
        let total_only_cost = estimate_call_weight(&total_only);
        assert_eq!(total_only_cost.units, 280);
        assert!(!total_only_cost.used_model_fallback);
        assert!(total_only_cost.used_token_breakdown_fallback);
    }

    #[test]
    fn cached_input_is_clamped_to_input_tokens() {
        let cost = estimate_call_weight(&rated_call(
            "gpt-5.6-luna",
            false,
            TokenUsage {
                input_tokens: 5,
                cached_input_tokens: 8,
                total_tokens: 5,
                ..TokenUsage::default()
            },
        ));

        assert_eq!(cost.units, 20);
    }

    #[test]
    fn long_context_pricing_uses_the_strict_per_request_threshold() {
        let short = estimate_call_weight(&rated_call(
            "gpt-5.6-luna",
            false,
            TokenUsage {
                input_tokens: 272_000,
                output_tokens: 10,
                total_tokens: 272_010,
                ..TokenUsage::default()
            },
        ));
        let long = estimate_call_weight(&rated_call(
            "gpt-5.6-luna",
            false,
            TokenUsage {
                input_tokens: 272_001,
                output_tokens: 10,
                total_tokens: 272_011,
                ..TokenUsage::default()
            },
        ));

        assert_eq!(short.units, 10_882_400);
        assert!(!short.used_long_context_pricing);
        assert_eq!(long.units, 10_882_440);
        assert_eq!(long.units_with_api_long_context(), 21_763_680);
        assert!(long.used_long_context_pricing);
        assert!(!long.used_long_context_detection_fallback);
    }

    #[test]
    fn long_context_multiplier_covers_cached_input_and_composes_with_fast() {
        let tokens = TokenUsage {
            input_tokens: 272_001,
            cached_input_tokens: 200_000,
            cache_write_input_tokens: 50_000,
            output_tokens: 10,
            total_tokens: 272_011,
            ..TokenUsage::default()
        };

        let standard = estimate_call_weight(&rated_call("gpt-5.6-luna", false, tokens));
        let fast = estimate_call_weight(&rated_call("gpt-5.6-luna", true, tokens));

        assert_eq!(standard.units, 3_682_440);
        assert_eq!(standard.units_with_api_long_context(), 7_363_680);
        assert_eq!(fast.units, 9_206_100);
        assert_eq!(fast.units_with_api_long_context(), 18_409_200);
        assert!(standard.used_long_context_pricing);
        assert!(fast.used_long_context_pricing);
    }

    #[test]
    fn model_profiles_preserve_fractional_credits_with_optional_long_context() {
        let tokens = TokenUsage {
            input_tokens: 272_001,
            cached_input_tokens: 200_000,
            cache_write_input_tokens: 50_000,
            output_tokens: 1,
            total_tokens: 272_002,
            ..TokenUsage::default()
        };
        // Cache writes remain regular input for credits. These totals use
        // eighth-credit units, including Luna Fast's 0.625 cached rate and
        // its optional long-context 46.875 output rate.
        for (model, fast, base, with_long) in [
            ("gpt-6.3-astra", false, 131_209_600, 262_415_200),
            ("gpt-6.3-astra", true, 262_419_200, 524_830_400),
            ("gpt-6.2-astra", false, 131_209_600, 262_415_200),
            ("gpt-6.2-astra", true, 262_419_200, 524_830_400),
            ("gpt-6.2-sol", false, 32_802_400, 65_603_800),
            ("gpt-6.2-sol", true, 65_604_800, 131_207_600),
            ("gpt-6.1-sol", false, 32_802_400, 65_603_800),
            ("gpt-6.1-sol", true, 82_006_000, 164_009_500),
            ("gpt-6.1-terra", false, 16_401_200, 32_801_900),
            ("gpt-6.1-terra", true, 41_003_000, 82_004_750),
            ("gpt-6-sol", false, 36_802_400, 73_603_800),
            ("gpt-6-sol", true, 92_006_000, 184_009_500),
            ("gpt-6-luna", false, 1_840_120, 3_680_190),
            ("gpt-6-luna", true, 4_600_300, 9_200_475),
            ("gpt-6-cyber", false, 368_024_000, 736_038_000),
            ("gpt-5.6-sol", false, 92_007_000, 184_011_000),
            ("gpt-5.6-sol", true, 230_017_500, 460_027_500),
        ] {
            let weight = estimate_call_weight(&rated_call(model, fast, tokens));
            assert_eq!(weight.units, base, "{model} fast={fast}");
            assert_eq!(weight.units_with_api_long_context(), with_long);
            assert!(weight.used_long_context_pricing);
            assert!(!weight.used_model_fallback);
            assert!(!weight.used_long_context_detection_fallback);
        }
    }

    #[test]
    fn gpt_6_exact_ids_use_fractional_fast_cache_rates_without_guessed_aliases() {
        let tokens = TokenUsage {
            input_tokens: 1,
            cached_input_tokens: 1,
            total_tokens: 1,
            ..TokenUsage::default()
        };
        for (model, standard, fast) in [
            (" GPT-6.3-ASTRA ", 80, 160),
            (" GPT-6.2-ASTRA ", 80, 160),
            (" GPT-6.2-SOL ", 20, 40),
            (" GPT-6.1-SOL ", 20, 50),
            (" GPT-6.1-TERRA ", 10, 25),
        ] {
            for (tier, expected) in [
                (None, standard),
                (Some("fast"), fast),
                (Some("priority"), fast),
            ] {
                let mut call = rated_call(model, false, tokens);
                call.service_tier = tier.map(str::to_owned);
                let weight = estimate_call_weight(&call);
                assert_eq!(weight.units, expected, "{model} {tier:?}");
                assert!(!weight.used_model_fallback);
                assert!(!weight.used_token_breakdown_fallback);
            }
        }
        for model in [
            "gpt-6.3",
            "gpt-6.3-astra-latest",
            "gpt-6-cyber-latest",
            "gpt-6.2",
            "gpt-6.2-astra-latest",
            "gpt-6.2-sol-latest",
            "gpt-6.1",
            "gpt-6.1-sol-latest",
            "gpt-6.1-terra-latest",
        ] {
            let weight = estimate_call_weight(&rated_call(model, false, tokens));
            assert!(weight.used_model_fallback, "{model}");
            // Unknown slugs retain the GPT-5.6 Luna fallback's 0.5 cached rate.
            assert_eq!(weight.units, 4, "{model}");
        }
    }

    #[test]
    fn ultrafast_credits_use_included_usage_weights_across_the_api_price_change() {
        let tokens = TokenUsage {
            input_tokens: 272_001,
            cached_input_tokens: 200_000,
            cache_write_input_tokens: 50_000,
            output_tokens: 1,
            total_tokens: 272_002,
            ..TokenUsage::default()
        };
        let api_price_change = UtcTimestamp::parse_from_rfc3339("2027-03-01T08:00:00Z").unwrap();
        for (model, included_multiplier) in [
            ("gpt-6.2-astra", 6),
            ("gpt-6.2-sol", 6),
            ("gpt-6-astra", 8),
            ("gpt-6.1-sol", 8),
        ] {
            let mut call = rated_call(model, false, tokens);
            let standard = estimate_call_weight(&call);
            call.service_tier = Some(" UlTrAfAsT ".to_owned());
            for timestamp in [api_price_change - Duration::seconds(1), api_price_change] {
                call.timestamp = timestamp;
                let ultrafast = estimate_call_weight(&call);
                assert_eq!(
                    ultrafast.units,
                    standard.units * included_multiplier,
                    "{model}"
                );
                assert_eq!(
                    ultrafast.units_with_api_long_context(),
                    standard.units_with_api_long_context() * included_multiplier,
                    "{model}"
                );
                assert!(ultrafast.used_long_context_pricing, "{model}");
                assert!(!ultrafast.used_model_fallback, "{model}");
            }
        }
    }

    #[test]
    fn unsupported_credit_tiers_use_the_partial_luna_fallback_without_long_context() {
        let tokens = TokenUsage {
            input_tokens: 300_000,
            total_tokens: 300_000,
            ..TokenUsage::default()
        };
        let standard = estimate_call_weight(&rated_call("gpt-5.6-luna", false, tokens));
        let fast = estimate_call_weight(&rated_call("gpt-5.6-luna", true, tokens));
        for (model, tier, fallback) in [
            ("gpt-6.3-astra", "ultrafast", standard.units),
            ("gpt-6.1-terra", "ultrafast", standard.units),
            ("gpt-6.2-sol-latest", "ultrafast", standard.units),
            ("gpt-6-cyber", "ultrafast", standard.units),
            ("gpt-6-cyber", "fast", fast.units),
            ("gpt-6-cyber", "priority", fast.units),
            ("gpt-5.6-sol", "ultrafast", standard.units),
        ] {
            let mut call = rated_call(model, false, tokens);
            call.service_tier = Some(tier.to_owned());
            let weight = estimate_call_weight(&call);
            assert_eq!(weight.units, fallback, "{model} {tier}");
            assert!(weight.used_model_fallback, "{model} {tier}");
            assert!(!weight.used_long_context_pricing, "{model} {tier}");
            assert!(
                !weight.used_long_context_detection_fallback,
                "{model} {tier}"
            );
        }
    }

    #[test]
    fn cached_long_context_requires_exact_request_above_the_strict_threshold() {
        for (model, fast, at_boundary, above_boundary, with_long) in [
            ("gpt-6.3-astra", false, 21_760_000, 21_760_080, 43_520_160),
            ("gpt-6.3-astra", true, 43_520_000, 43_520_160, 87_040_320),
            ("gpt-6.1-sol", false, 5_440_000, 5_440_020, 10_880_040),
            ("gpt-6.1-sol", true, 13_600_000, 13_600_050, 27_200_100),
            (
                " GPT-6-CYBER ",
                false,
                108_800_000,
                108_800_400,
                217_600_800,
            ),
            ("gpt-5.6-sol", false, 27_200_000, 27_200_100, 54_400_200),
            ("gpt-5.6-sol", true, 68_000_000, 68_000_250, 136_000_500),
        ] {
            let tokens = |input_tokens| TokenUsage {
                input_tokens,
                cached_input_tokens: input_tokens,
                total_tokens: input_tokens,
                ..TokenUsage::default()
            };
            let boundary = estimate_call_weight(&rated_call(model, fast, tokens(272_000)));
            assert_eq!(boundary.units, at_boundary, "{model} fast={fast}");
            assert!(!boundary.used_long_context_pricing);
            let mut above = rated_call(model, fast, tokens(272_001));
            let exact = estimate_call_weight(&above);
            assert_eq!(exact.units, above_boundary);
            assert_eq!(exact.units_with_api_long_context(), with_long);
            assert!(exact.used_long_context_pricing);
            above.request_usage_exact = false;
            let ambiguous = estimate_call_weight(&above);
            assert_eq!(ambiguous.units, above_boundary);
            assert_eq!(ambiguous.units_with_api_long_context(), above_boundary);
            assert!(!ambiguous.used_long_context_pricing);
            assert!(ambiguous.used_long_context_detection_fallback);
        }
    }

    #[test]
    fn request_boundaries_prevent_aggregate_input_from_triggering_the_surcharge() {
        let mut first = rated_call(
            "gpt-5.6-luna",
            false,
            TokenUsage {
                input_tokens: 200_000,
                total_tokens: 200_000,
                ..TokenUsage::default()
            },
        );
        let second = first.clone();

        let first_weight = estimate_call_weight(&first);
        let second_weight = estimate_call_weight(&second);
        assert_eq!(
            first_weight.units.saturating_add(second_weight.units),
            16_000_000
        );
        assert!(!first_weight.used_long_context_pricing);
        assert!(!second_weight.used_long_context_pricing);

        first.request_usage_exact = false;
        let safely_short_aggregate = estimate_call_weight(&first);
        assert_eq!(safely_short_aggregate.units, 8_000_000);
        assert!(!safely_short_aggregate.used_long_context_pricing);
        assert!(!safely_short_aggregate.used_long_context_detection_fallback);

        first.tokens.input_tokens = 400_000;
        first.tokens.total_tokens = 400_000;
        let unverified_aggregate = estimate_call_weight(&first);
        assert_eq!(unverified_aggregate.units, 16_000_000);
        assert!(!unverified_aggregate.used_long_context_pricing);
        assert!(unverified_aggregate.used_long_context_detection_fallback);
    }

    #[test]
    fn long_context_rules_are_limited_to_published_model_profiles() {
        let tokens = TokenUsage {
            input_tokens: 272_001,
            output_tokens: 1,
            total_tokens: 272_002,
            ..TokenUsage::default()
        };

        for model in [
            "gpt-6.3-astra",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6-astra",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6-sol",
            "gpt-6-luna",
            "gpt-6-cyber",
            "gpt-5.6",
            "gpt-5.6-sol",
            "daybreak-blue-latest",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-5.5",
            "daybreak-red-latest",
            "gpt-5.6-cyber",
            "gpt-5.4",
        ] {
            let weight = estimate_call_weight(&rated_call(model, false, tokens));
            assert!(weight.used_long_context_pricing, "{model}");
        }

        for model in ["gpt-5.5-cyber", "gpt-5.4-mini", "gpt-5.3-codex", "gpt-5.2"] {
            let weight = estimate_call_weight(&rated_call(model, false, tokens));
            assert!(!weight.used_long_context_pricing, "{model}");
            assert!(!weight.used_long_context_detection_fallback, "{model}");
        }
    }

    #[test]
    fn unknown_models_do_not_infer_long_context_pricing_from_the_luna_fallback() {
        let weight = estimate_call_weight(&rated_call(
            "future-model",
            false,
            TokenUsage {
                input_tokens: 300_000,
                total_tokens: 300_000,
                ..TokenUsage::default()
            },
        ));

        assert_eq!(weight.units, 12_000_000);
        assert!(weight.used_model_fallback);
        assert!(!weight.used_long_context_pricing);
        assert!(!weight.used_long_context_detection_fallback);
    }

    #[test]
    fn cache_write_is_an_input_subset_not_an_additional_credit_component() {
        let base = TokenUsage {
            input_tokens: 10_000,
            cached_input_tokens: 2_000,
            output_tokens: 100,
            total_tokens: 10_100,
            ..TokenUsage::default()
        };
        let with_cache_write = TokenUsage {
            cache_write_input_tokens: 7_000,
            ..base
        };

        let without = estimate_call_weight(&rated_call("gpt-5.6-sol", false, base));
        let with = estimate_call_weight(&rated_call("gpt-5.6-sol", false, with_cache_write));
        assert_eq!(with.units, without.units);
    }
}
