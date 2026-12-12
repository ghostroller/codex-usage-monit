use std::collections::{BTreeMap, BTreeSet};

use crate::domain::{
    ApiCostAmount, ApiEquivalentCost, ApiModelCost, ApiPricingMetadata, PicoUsd, TokenUsage,
    UsageCall,
};
use crate::model_catalog::{
    ApiLongContextRates as LongContextRates, ApiModelRates as ModelRates,
    ApiTokenRates as TokenRates, PricingTier, api_model_rates, api_pricing_catalog_revision,
    api_pricing_rates_as_of, api_pricing_source_url, long_context_input_threshold,
};

pub const API_PRICING_CATALOG_REVISION: u32 =
    crate::model_catalog::BUNDLED_API_PRICING_CATALOG_REVISION;
pub const API_PRICING_RATES_AS_OF: &str = crate::model_catalog::BUNDLED_API_PRICING_RATES_AS_OF;
pub const API_PRICING_SOURCE_URL: &str = crate::model_catalog::BUNDLED_API_PRICING_SOURCE_URL;

const PICO_USD_PER_USD: u128 = 1_000_000_000_000;

const MODEL_UNKNOWN: &str = "api_price_model_unknown";
const AUTO_REVIEW_LUNA_PROXY: &str = "api_price_codex_auto_review_luna_proxy";
const SERVICE_TIER_UNKNOWN: &str = "api_price_service_tier_unknown";
const SERVICE_TIER_UNAVAILABLE: &str = "api_price_service_tier_unavailable";
const TOKEN_BREAKDOWN_MISSING: &str = "api_price_token_breakdown_missing";
const TOKEN_BREAKDOWN_INCONSISTENT: &str = "api_price_token_breakdown_inconsistent";
const CACHE_WRITE_RATE_UNAVAILABLE: &str = "api_price_cache_write_rate_unavailable";
const LONG_CONTEXT_UNAVAILABLE: &str = "api_price_long_context_unavailable";
const LONG_CONTEXT_AMBIGUOUS: &str = "api_price_long_context_ambiguous";

pub fn current_api_pricing_catalog_revision() -> u32 {
    api_pricing_catalog_revision()
}

#[derive(Clone, Copy)]
struct CallCost {
    minimum_pico_usd: u128,
    maximum_pico_usd: u128,
    observed_tokens: u64,
    priced: bool,
    partial_reason: Option<&'static str>,
    assumption_reason: Option<&'static str>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ApiCostAccumulator {
    minimum_pico_usd: u128,
    maximum_pico_usd: u128,
    observed_samples: u64,
    priced_samples: u64,
    observed_tokens: u64,
    priced_tokens: u64,
    partial_reasons: BTreeSet<String>,
}

impl ApiCostAccumulator {
    pub(crate) fn add_call(&mut self, call: &UsageCall) {
        self.add(price_call(call));
    }

    fn add(&mut self, cost: CallCost) {
        self.observed_samples = self.observed_samples.saturating_add(1);
        self.observed_tokens = self.observed_tokens.saturating_add(cost.observed_tokens);
        if cost.priced {
            self.priced_samples = self.priced_samples.saturating_add(1);
            self.priced_tokens = self.priced_tokens.saturating_add(cost.observed_tokens);
            self.minimum_pico_usd = self.minimum_pico_usd.saturating_add(cost.minimum_pico_usd);
            self.maximum_pico_usd = self.maximum_pico_usd.saturating_add(cost.maximum_pico_usd);
        }
        if let Some(reason) = cost.partial_reason {
            self.partial_reasons.insert(reason.to_string());
        }
        if let Some(reason) = cost.assumption_reason {
            self.partial_reasons.insert(reason.to_string());
        }
    }

    pub(crate) fn summary(&self) -> ApiEquivalentCost {
        ApiEquivalentCost {
            amount: self.amount(),
            partial_reasons: self.partial_reasons.iter().cloned().collect(),
            model_breakdown: Vec::new(),
        }
    }

    pub(crate) fn amount(&self) -> ApiCostAmount {
        ApiCostAmount {
            minimum_pico_usd: PicoUsd::new(self.minimum_pico_usd),
            maximum_pico_usd: PicoUsd::new(self.maximum_pico_usd),
            observed_samples: self.observed_samples,
            priced_samples: self.priced_samples,
            observed_tokens: self.observed_tokens,
            priced_tokens: self.priced_tokens,
        }
    }
}

#[derive(Default)]
pub(crate) struct ApiCostAggregation {
    total: ApiCostAccumulator,
    threads: BTreeMap<String, ApiCostAccumulator>,
    turns: BTreeMap<(String, String), ApiCostAccumulator>,
    models: BTreeMap<String, ApiCostAccumulator>,
}

impl ApiCostAggregation {
    pub(crate) fn add_call(&mut self, call: &UsageCall) {
        let cost = price_call(call);
        self.total.add(cost);
        self.threads
            .entry(call.thread_id.clone())
            .or_default()
            .add(cost);
        if let Some(turn_id) = &call.turn_id {
            self.turns
                .entry((call.thread_id.clone(), turn_id.clone()))
                .or_default()
                .add(cost);
        }
        self.models
            .entry(model_name(call).to_string())
            .or_default()
            .add(cost);
    }

    pub(crate) fn total(&self) -> ApiEquivalentCost {
        let mut total = self.total.summary();
        total.model_breakdown = self
            .models
            .iter()
            .map(|(model, cost)| ApiModelCost {
                model: model.clone(),
                amount: cost.amount(),
            })
            .collect();
        total
    }

    pub(crate) fn thread(&self, thread_id: &str) -> ApiCostAmount {
        self.threads
            .get(thread_id)
            .map(ApiCostAccumulator::amount)
            .unwrap_or_default()
    }

    pub(crate) fn turn(&self, thread_id: &str, turn_id: &str) -> ApiCostAmount {
        self.turns
            .get(&(thread_id.to_string(), turn_id.to_string()))
            .map(ApiCostAccumulator::amount)
            .unwrap_or_default()
    }

    pub(crate) fn model(&self, model: &str) -> ApiCostAmount {
        self.models
            .get(model)
            .map(ApiCostAccumulator::amount)
            .unwrap_or_default()
    }
}

pub fn pricing_metadata() -> ApiPricingMetadata {
    ApiPricingMetadata {
        catalog_revision: api_pricing_catalog_revision(),
        rates_as_of: api_pricing_rates_as_of().to_string(),
        source_url: api_pricing_source_url().to_string(),
        basis: "current_api_rates_model_tokens_only".to_string(),
    }
}

pub fn format_api_cost_amount(cost: ApiCostAmount) -> String {
    if (cost.observed_samples > 0 || cost.observed_tokens > 0) && cost.priced_samples == 0 {
        return "-".to_string();
    }
    let minimum = format_pico_usd(cost.minimum_pico_usd);
    let mut formatted = if cost.range_is_exact() {
        minimum
    } else {
        format!("{minimum}–{}", format_pico_usd(cost.maximum_pico_usd))
    };
    if cost.priced_samples < cost.observed_samples || cost.priced_tokens < cost.observed_tokens {
        formatted.push('+');
    }
    formatted
}

pub fn format_api_equivalent_cost(cost: &ApiEquivalentCost) -> String {
    format_api_cost_amount(cost.amount)
}

pub fn format_pico_usd(value: PicoUsd) -> String {
    let value = value.value();
    if value > 0 && value < PICO_USD_PER_USD / 1_000_000 {
        return "<$0.000001".to_string();
    }
    let decimals = if value > 0 && value < PICO_USD_PER_USD / 10_000 {
        6
    } else if value < PICO_USD_PER_USD * 1_000 {
        4
    } else {
        2
    };
    let divisor = 10_u128.pow(12 - decimals);
    let rounded = value.saturating_add(divisor / 2) / divisor;
    let scale = 10_u128.pow(decimals);
    format!(
        "${}.{:0width$}",
        rounded / scale,
        rounded % scale,
        width = decimals as usize
    )
}

fn price_call(call: &UsageCall) -> CallCost {
    let mut cost = price_call_inner(call);
    if auto_review_uses_luna_api_rates(call.model.as_deref()) {
        cost.assumption_reason = Some(AUTO_REVIEW_LUNA_PROXY);
    }
    cost
}

fn price_call_inner(call: &UsageCall) -> CallCost {
    let observed_tokens = coverage_tokens(call.tokens);
    let Some(model_rates) = api_model_rates(call.model.as_deref()) else {
        return unpriced(observed_tokens, MODEL_UNKNOWN);
    };
    let Some(service_tier) = service_tier_for_call(call) else {
        return unpriced(observed_tokens, SERVICE_TIER_UNKNOWN);
    };
    // The rollout's usage timestamp selects any date-dependent price.
    let Some(tier_rates) = model_rates.rates_for(service_tier, call.timestamp) else {
        return unpriced(observed_tokens, SERVICE_TIER_UNAVAILABLE);
    };
    let tokens = call.tokens;
    if tokens.unclassified() > 0 {
        return unpriced(observed_tokens, TOKEN_BREAKDOWN_MISSING);
    }
    if tokens.total_tokens > 0
        && tokens.total_tokens != tokens.input_tokens.saturating_add(tokens.output_tokens)
    {
        return unpriced(observed_tokens, TOKEN_BREAKDOWN_INCONSISTENT);
    }
    let Some(regular_input_tokens) = tokens
        .input_tokens
        .checked_sub(tokens.cached_input_tokens)
        .and_then(|value| value.checked_sub(tokens.cache_write_input_tokens))
    else {
        return unpriced(observed_tokens, TOKEN_BREAKDOWN_INCONSISTENT);
    };

    let Some(short_cost) = price_tokens(
        regular_input_tokens,
        tokens.cached_input_tokens,
        tokens.cache_write_input_tokens,
        tokens.output_tokens,
        tier_rates.short,
    ) else {
        return unpriced(observed_tokens, CACHE_WRITE_RATE_UNAVAILABLE);
    };
    if tokens.input_tokens <= long_context_input_threshold() {
        return priced(observed_tokens, short_cost, short_cost, None);
    }

    let long_rates = match tier_rates.long {
        LongContextRates::Published(rates) => rates,
        LongContextRates::Flat => {
            return priced(observed_tokens, short_cost, short_cost, None);
        }
        LongContextRates::Unavailable => {
            return unpriced(observed_tokens, LONG_CONTEXT_UNAVAILABLE);
        }
    };
    let Some(long_cost) = price_tokens(
        regular_input_tokens,
        tokens.cached_input_tokens,
        tokens.cache_write_input_tokens,
        tokens.output_tokens,
        long_rates,
    ) else {
        return unpriced(observed_tokens, CACHE_WRITE_RATE_UNAVAILABLE);
    };
    if call.request_usage_exact {
        priced(observed_tokens, long_cost, long_cost, None)
    } else {
        priced(
            observed_tokens,
            short_cost.min(long_cost),
            short_cost.max(long_cost),
            Some(LONG_CONTEXT_AMBIGUOUS),
        )
    }
}

fn coverage_tokens(tokens: TokenUsage) -> u64 {
    tokens
        .input_tokens
        .saturating_add(tokens.output_tokens)
        .max(tokens.total_tokens)
}

fn price_tokens(
    input: u64,
    cached_input: u64,
    cache_write: u64,
    output: u64,
    rates: TokenRates,
) -> Option<u128> {
    let cache_write_cost = match (cache_write, rates.cache_write) {
        (0, _) => 0,
        (_, Some(rate)) => u128::from(cache_write).saturating_mul(rate),
        (_, None) => return None,
    };
    Some(
        u128::from(input)
            .saturating_mul(rates.input)
            .saturating_add(u128::from(cached_input).saturating_mul(rates.cached_input))
            .saturating_add(cache_write_cost)
            .saturating_add(u128::from(output).saturating_mul(rates.output)),
    )
}

fn priced(
    observed_tokens: u64,
    minimum_pico_usd: u128,
    maximum_pico_usd: u128,
    partial_reason: Option<&'static str>,
) -> CallCost {
    CallCost {
        minimum_pico_usd,
        maximum_pico_usd,
        observed_tokens,
        priced: true,
        partial_reason,
        assumption_reason: None,
    }
}

fn unpriced(observed_tokens: u64, partial_reason: &'static str) -> CallCost {
    CallCost {
        minimum_pico_usd: 0,
        maximum_pico_usd: 0,
        observed_tokens,
        priced: false,
        partial_reason: Some(partial_reason),
        assumption_reason: None,
    }
}

fn service_tier_for_call(call: &UsageCall) -> Option<PricingTier> {
    let recorded = call
        .service_tier
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match recorded {
        None if is_codex_auto_review(call.model.as_deref()) => Some(PricingTier::Standard),
        _ => PricingTier::from_recorded(recorded),
    }
}

fn model_name(call: &UsageCall) -> &str {
    call.model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or("unknown")
}

fn is_codex_auto_review(model: Option<&str>) -> bool {
    model.is_some_and(|model| model.trim().eq_ignore_ascii_case("codex-auto-review"))
}

fn auto_review_uses_luna_api_rates(model: Option<&str>) -> bool {
    is_codex_auto_review(model)
        && api_rates_match_luna_proxy(
            api_model_rates(Some("codex-auto-review")),
            api_model_rates(Some("gpt-5.6-luna")),
        )
}

fn api_rates_match_luna_proxy(
    auto_review_rates: Option<&ModelRates>,
    luna_rates: Option<&ModelRates>,
) -> bool {
    matches!(
        (auto_review_rates, luna_rates),
        (Some(auto_review_rates), Some(luna_rates)) if auto_review_rates == luna_rates
    )
}

#[cfg(test)]
mod tests {
    use crate::time::{Duration, UtcTimestamp};

    use super::*;

    const MIXED_SHORT_TOKENS: TokenUsage = TokenUsage {
        unclassified_tokens: 0,
        input_tokens: 100_000,
        cached_input_tokens: 20_000,
        cache_write_input_tokens: 10_000,
        output_tokens: 5_000,
        reasoning_output_tokens: 3_000,
        total_tokens: 105_000,
    };
    const MIXED_LONG_TOKENS: TokenUsage = TokenUsage {
        unclassified_tokens: 0,
        input_tokens: 300_000,
        cached_input_tokens: 100_000,
        cache_write_input_tokens: 50_000,
        output_tokens: 20_000,
        reasoning_output_tokens: 10_000,
        total_tokens: 320_000,
    };

    fn call(model: &str, service_tier: Option<&str>, tokens: TokenUsage) -> UsageCall {
        UsageCall {
            timestamp: UtcTimestamp::now(),
            thread_id: "thread".to_string(),
            turn_id: Some("turn".to_string()),
            usage_event_id: None,
            usage_event_identity_exact: false,
            model: Some(model.to_string()),
            service_tier: Some(service_tier.unwrap_or("default").to_string()),
            tokens,
            request_usage_exact: true,
        }
    }

    fn assert_exact_price(
        model: &str,
        service_tier: Option<&str>,
        tokens: TokenUsage,
        expected_pico_usd: u128,
    ) {
        assert_exact_call_price(&call(model, service_tier, tokens), expected_pico_usd);
    }

    fn assert_exact_call_price(call: &UsageCall, expected_pico_usd: u128) {
        let model = call.model.as_deref();
        let service_tier = call.service_tier.as_deref();
        let timestamp = call.timestamp;
        let context = format!("{model:?} {service_tier:?} at {timestamp}");
        let cost = price_call(call);
        assert!(cost.priced, "{context} should be priced");
        assert_eq!(
            cost.minimum_pico_usd, expected_pico_usd,
            "{context} minimum"
        );
        assert_eq!(
            cost.maximum_pico_usd, expected_pico_usd,
            "{context} maximum"
        );
        assert_eq!(cost.partial_reason, None, "{context} reason");
    }

    fn assert_unpriced_price(
        model: &str,
        service_tier: Option<&str>,
        tokens: TokenUsage,
        expected_reason: &'static str,
    ) {
        let cost = price_call(&call(model, service_tier, tokens));
        assert!(!cost.priced, "{model} {service_tier:?} should be unpriced");
        assert_eq!(
            cost.partial_reason,
            Some(expected_reason),
            "{model} {service_tier:?} reason"
        );
    }

    #[test]
    fn standard_sol_prices_each_disjoint_token_component() {
        let priced = price_call(&call("gpt-5.6-sol", None, MIXED_SHORT_TOKENS));

        // 70k regular input + 20k cached + 10k cache write + 5k output.
        assert_eq!(priced.minimum_pico_usd, 572_500_000_000);
        assert_eq!(priced.maximum_pico_usd, priced.minimum_pico_usd);
    }

    #[test]
    fn current_models_short_and_long_prices_match_the_published_matrix() {
        let cases = [
            (
                "gpt-6.3-astra",
                868_000_000_000,
                1_736_000_000_000,
                4_680_000_000_000,
                9_360_000_000_000,
            ),
            (
                "gpt-6.2-astra",
                868_000_000_000,
                1_736_000_000_000,
                4_680_000_000_000,
                9_360_000_000_000,
            ),
            (
                "gpt-6.2-sol",
                217_000_000_000,
                434_000_000_000,
                1_170_000_000_000,
                2_340_000_000_000,
            ),
            (
                "gpt-6-astra",
                1_095_000_000_000,
                2_190_000_000_000,
                5_950_000_000_000,
                11_900_000_000_000,
            ),
            (
                "gpt-6.1-sol",
                217_000_000_000,
                434_000_000_000,
                1_170_000_000_000,
                2_340_000_000_000,
            ),
            (
                "gpt-6.1-terra",
                108_500_000_000,
                217_000_000_000,
                585_000_000_000,
                1_170_000_000_000,
            ),
            (
                "gpt-6-sol",
                219_000_000_000,
                438_000_000_000,
                1_190_000_000_000,
                2_380_000_000_000,
            ),
            (
                "gpt-6-luna",
                10_950_000_000,
                21_900_000_000,
                59_500_000_000,
                119_000_000_000,
            ),
            (
                "gpt-5.6-sol",
                572_500_000_000,
                1_145_000_000_000,
                3_125_000_000_000,
                6_250_000_000_000,
            ),
            (
                "gpt-5.6-terra",
                229_000_000_000,
                458_000_000_000,
                1_250_000_000_000,
                2_500_000_000_000,
            ),
            (
                "gpt-5.6-luna",
                22_900_000_000,
                45_800_000_000,
                125_000_000_000,
                250_000_000_000,
            ),
        ];

        for (model, standard_short, fast_short, standard_long, fast_long) in cases {
            assert_exact_price(model, None, MIXED_SHORT_TOKENS, standard_short);
            assert_exact_price(model, Some("priority"), MIXED_SHORT_TOKENS, fast_short);
            assert_exact_price(model, None, MIXED_LONG_TOKENS, standard_long);
            assert_exact_price(model, Some("fast"), MIXED_LONG_TOKENS, fast_long);
        }
    }

    #[test]
    fn ultrafast_prices_match_the_published_matrix_at_the_pacific_promotion_cutoff() {
        // March 1 starts at 08:00 UTC in Pacific standard time in 2027.
        let cutoff = UtcTimestamp::from_utc(2027, 3, 1, 8, 0, 0).unwrap();
        let cases = [
            (
                " GPT-6.2-ASTRA ",
                [2_604_000_000_000, 14_040_000_000_000],
                [5_208_000_000_000, 28_080_000_000_000],
            ),
            (
                "gpt-6.2-sol",
                [651_000_000_000, 3_510_000_000_000],
                [1_302_000_000_000, 7_020_000_000_000],
            ),
            (
                "gpt-6-astra",
                [6_570_000_000_000, 35_700_000_000_000],
                [6_570_000_000_000, 35_700_000_000_000],
            ),
            (
                "gpt-6.1-sol",
                [1_302_000_000_000, 7_020_000_000_000],
                [1_302_000_000_000, 7_020_000_000_000],
            ),
        ];
        for (model, before_cutoff, from_cutoff) in cases {
            for (timestamp, prices) in [
                (cutoff - Duration::nanoseconds(1), before_cutoff),
                (cutoff, from_cutoff),
                (cutoff + Duration::nanoseconds(1), from_cutoff),
            ] {
                for (tokens, expected) in [MIXED_SHORT_TOKENS, MIXED_LONG_TOKENS]
                    .into_iter()
                    .zip(prices)
                {
                    let mut request = call(model, Some(" ULTRAFAST "), tokens);
                    request.timestamp = timestamp;
                    assert_exact_call_price(&request, expected);
                }
            }
        }
    }

    #[test]
    fn historical_models_use_their_published_standard_and_fast_short_prices() {
        let tokens = TokenUsage {
            input_tokens: 250_000,
            cached_input_tokens: 100_000,
            output_tokens: 20_000,
            total_tokens: 270_000,
            ..TokenUsage::default()
        };
        let cases = [
            ("gpt-5.5", 1_400_000_000_000, Some(3_500_000_000_000)),
            ("gpt-5.4", 700_000_000_000, Some(1_400_000_000_000)),
            ("gpt-5.4-mini", 210_000_000_000, Some(420_000_000_000)),
            ("gpt-5.3-codex", 560_000_000_000, Some(1_120_000_000_000)),
            ("gpt-5.2", 560_000_000_000, Some(1_120_000_000_000)),
            ("gpt-5.2-codex", 560_000_000_000, None),
        ];

        for (model, standard, fast) in cases {
            assert_exact_price(model, None, tokens, standard);
            if let Some(fast) = fast {
                assert_exact_price(model, Some("priority"), tokens, fast);
            } else {
                assert_unpriced_price(model, Some("priority"), tokens, SERVICE_TIER_UNAVAILABLE);
            }
        }
    }

    #[test]
    fn long_context_surcharges_and_flat_price_profiles_are_distinct() {
        let tokens = TokenUsage {
            input_tokens: 300_000,
            cached_input_tokens: 100_000,
            output_tokens: 20_000,
            total_tokens: 320_000,
            ..TokenUsage::default()
        };

        assert_exact_price("gpt-5.5", None, tokens, 3_000_000_000_000);
        assert_exact_price("gpt-5.4", None, tokens, 1_500_000_000_000);

        for (model, service_tier) in [("gpt-5.5", Some("priority")), ("gpt-5.4", Some("fast"))] {
            assert_unpriced_price(model, service_tier, tokens, LONG_CONTEXT_UNAVAILABLE);
        }

        for (model, service_tier, expected) in [
            ("gpt-5.4-mini", None, 247_500_000_000),
            ("gpt-5.4-mini", Some("fast"), 495_000_000_000),
            ("gpt-5.3-codex", None, 647_500_000_000),
            ("gpt-5.3-codex", Some("fast"), 1_295_000_000_000),
            ("gpt-5.2", None, 647_500_000_000),
            ("gpt-5.2", Some("fast"), 1_295_000_000_000),
            ("gpt-5.2-codex", None, 647_500_000_000),
        ] {
            assert_exact_price(model, service_tier, tokens, expected);
            let mut cumulative = call(model, service_tier, tokens);
            cumulative.request_usage_exact = false;
            let cost = price_call(&cumulative);
            assert_eq!(cost.minimum_pico_usd, expected);
            assert_eq!(cost.maximum_pico_usd, expected);
            assert_eq!(cost.partial_reason, None);
        }
    }

    #[test]
    fn cache_write_support_and_cyber_profiles_follow_the_public_rows() {
        assert_exact_price(" GPT-6-CYBER ", None, MIXED_SHORT_TOKENS, 2_190_000_000_000);
        assert_exact_price("gpt-6-cyber", None, MIXED_LONG_TOKENS, 11_900_000_000_000);
        for tier in ["fast", "priority", "ultrafast"] {
            assert_unpriced_price(
                "gpt-6-cyber",
                Some(tier),
                MIXED_SHORT_TOKENS,
                SERVICE_TIER_UNAVAILABLE,
            );
        }

        let with_cache_write = TokenUsage {
            input_tokens: 250_000,
            cached_input_tokens: 100_000,
            cache_write_input_tokens: 50_000,
            output_tokens: 20_000,
            total_tokens: 270_000,
            ..TokenUsage::default()
        };
        assert_exact_price("gpt-5.6-cyber", None, with_cache_write, 3_656_250_000_000);
        assert_exact_price(
            "daybreak-red-latest",
            None,
            with_cache_write,
            3_656_250_000_000,
        );

        for model in ["gpt-5.5", "gpt-5.5-cyber"] {
            assert_unpriced_price(model, None, with_cache_write, CACHE_WRITE_RATE_UNAVAILABLE);
        }

        let without_cache_write = TokenUsage {
            cache_write_input_tokens: 0,
            ..with_cache_write
        };
        assert_exact_price(
            "gpt-5.5-cyber",
            None,
            without_cache_write,
            3_500_000_000_000,
        );
        assert_unpriced_price(
            "gpt-5.6-cyber",
            Some("priority"),
            without_cache_write,
            SERVICE_TIER_UNAVAILABLE,
        );

        let long = TokenUsage {
            input_tokens: 300_000,
            cached_input_tokens: 100_000,
            cache_write_input_tokens: 50_000,
            output_tokens: 20_000,
            total_tokens: 320_000,
            ..TokenUsage::default()
        };
        assert_unpriced_price("gpt-5.6-cyber", None, long, LONG_CONTEXT_UNAVAILABLE);
    }

    #[test]
    fn current_aliases_resolve_case_insensitively_without_reclassifying_legacy_cyber() {
        let sol_tokens = TokenUsage {
            input_tokens: 100_000,
            cached_input_tokens: 20_000,
            cache_write_input_tokens: 10_000,
            output_tokens: 5_000,
            total_tokens: 105_000,
            ..TokenUsage::default()
        };
        for alias in [
            "  GPT-5.6  ",
            "  DAYBREAK-BLUE-LATEST  ",
            "  GPT-DAYBREAK-BLUE-LATEST  ",
        ] {
            assert_exact_price(alias, None, sol_tokens, 572_500_000_000);
            assert_exact_price(alias, Some("FAST"), sol_tokens, 1_145_000_000_000);
        }

        let cyber_tokens = TokenUsage {
            input_tokens: 250_000,
            cached_input_tokens: 100_000,
            cache_write_input_tokens: 50_000,
            output_tokens: 20_000,
            total_tokens: 270_000,
            ..TokenUsage::default()
        };
        assert_exact_price(
            "  DAYBREAK-RED-LATEST  ",
            None,
            cyber_tokens,
            3_656_250_000_000,
        );
        assert_exact_price(
            "  GPT-DAYBREAK-RED-LATEST  ",
            None,
            cyber_tokens,
            3_656_250_000_000,
        );
        assert_unpriced_price(
            "gpt-5.5-cyber",
            None,
            cyber_tokens,
            CACHE_WRITE_RATE_UNAVAILABLE,
        );
    }

    #[test]
    fn strict_long_context_boundary_and_ambiguous_range_are_preserved() {
        let tokens = |input_tokens| TokenUsage {
            input_tokens,
            total_tokens: input_tokens,
            ..TokenUsage::default()
        };
        for (model, short_price, long_price, ambiguous_min) in [
            (
                "gpt-6.3-astra",
                2_176_000_000_000,
                4_352_016_000_000,
                2_176_008_000_000,
            ),
            (
                "gpt-6-cyber",
                5_440_000_000_000,
                10_880_040_000_000,
                5_440_020_000_000,
            ),
            (
                "gpt-6.2-astra",
                2_176_000_000_000,
                4_352_016_000_000,
                2_176_008_000_000,
            ),
            (
                "gpt-6.2-sol",
                544_000_000_000,
                1_088_004_000_000,
                544_002_000_000,
            ),
            (
                "gpt-6.1-terra",
                272_000_000_000,
                544_002_000_000,
                272_001_000_000,
            ),
            (
                "gpt-5.6-sol",
                1_360_000_000_000,
                2_720_010_000_000,
                1_360_005_000_000,
            ),
            (
                "gpt-6-sol",
                544_000_000_000,
                1_088_004_000_000,
                544_002_000_000,
            ),
            (
                "gpt-6.1-sol",
                544_000_000_000,
                1_088_004_000_000,
                544_002_000_000,
            ),
            ("gpt-6-luna", 27_200_000_000, 54_400_200_000, 27_200_100_000),
        ] {
            let short = price_call(&call(model, None, tokens(272_000)));
            let long = price_call(&call(model, None, tokens(272_001)));
            let mut ambiguous_call = call(model, None, tokens(272_001));
            ambiguous_call.request_usage_exact = false;
            let ambiguous = price_call(&ambiguous_call);

            assert_eq!(short.minimum_pico_usd, short_price, "{model}");
            assert_eq!(long.minimum_pico_usd, long_price, "{model}");
            assert_eq!(ambiguous.minimum_pico_usd, ambiguous_min, "{model}");
            assert_eq!(ambiguous.maximum_pico_usd, long_price, "{model}");
            assert_eq!(ambiguous.partial_reason, Some(LONG_CONTEXT_AMBIGUOUS));
        }
    }

    #[test]
    fn gpt_6_1_sol_cached_input_prices_preserve_exact_boundary_and_ambiguous_range() {
        for (tier, short_price, long_price, ambiguous_min) in [
            (None, 27_200_000_000, 54_400_200_000, 27_200_100_000),
            (
                Some("fast"),
                54_400_000_000,
                108_800_400_000,
                54_400_200_000,
            ),
            (
                Some("ultrafast"),
                163_200_000_000,
                326_401_200_000,
                163_200_600_000,
            ),
        ] {
            let tokens = |input_tokens| TokenUsage {
                input_tokens,
                cached_input_tokens: input_tokens,
                total_tokens: input_tokens,
                ..TokenUsage::default()
            };
            assert_exact_price("gpt-6.1-sol", tier, tokens(272_000), short_price);
            assert_exact_price("gpt-6.1-sol", tier, tokens(272_001), long_price);
            let mut call = call("gpt-6.1-sol", tier, tokens(272_001));
            call.request_usage_exact = false;
            let cost = price_call(&call);
            assert!(cost.priced);
            assert_eq!(cost.minimum_pico_usd, ambiguous_min);
            assert_eq!(cost.maximum_pico_usd, long_price);
            assert_eq!(cost.partial_reason, Some(LONG_CONTEXT_AMBIGUOUS));
        }
    }

    #[test]
    fn gpt_6_mapping_does_not_price_guessed_aliases_unsupported_tiers_or_incomplete_breakdowns() {
        let cached = TokenUsage {
            input_tokens: 1,
            cached_input_tokens: 1,
            total_tokens: 1,
            ..TokenUsage::default()
        };
        for (model, standard, fast) in [
            (" GPT-6.3-ASTRA ", 400_000, 800_000),
            (" GPT-6.2-ASTRA ", 400_000, 800_000),
            (" GPT-6.2-SOL ", 100_000, 200_000),
            (" GPT-6.1-SOL ", 100_000, 200_000),
            (" GPT-6.1-TERRA ", 50_000, 100_000),
        ] {
            assert_exact_price(model, None, cached, standard);
            assert_exact_price(model, Some("priority"), cached, fast);
        }
        for model in [
            "gpt-6.3-astra",
            "gpt-6.1-terra",
            "gpt-6-sol",
            "gpt-6-luna",
            "gpt-5.6-sol",
            "codex-auto-review",
        ] {
            assert_unpriced_price(model, Some("ultrafast"), cached, SERVICE_TIER_UNAVAILABLE);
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
            assert_unpriced_price(model, None, cached, MODEL_UNKNOWN);
        }
        assert_unpriced_price(
            "gpt-6.1-sol",
            None,
            TokenUsage {
                unclassified_tokens: 100,
                total_tokens: 100,
                ..TokenUsage::default()
            },
            TOKEN_BREAKDOWN_MISSING,
        );
        assert_unpriced_price(
            "gpt-6.1-sol",
            Some("fast"),
            TokenUsage {
                cached_input_tokens: 2,
                ..cached
            },
            TOKEN_BREAKDOWN_INCONSISTENT,
        );
    }

    #[test]
    fn fast_tier_uses_api_prices_and_unknown_inputs_remain_unpriced() {
        let tokens = TokenUsage {
            input_tokens: 1_000_000,
            total_tokens: 1_000_000,
            ..TokenUsage::default()
        };
        let fast = price_call(&call("gpt-5.6-terra", Some("priority"), tokens));
        assert_eq!(fast.minimum_pico_usd, 8_000_000_000_000);

        let unknown_model = price_call(&call("unknown-model", None, tokens));
        assert!(!unknown_model.priced);
        assert_eq!(unknown_model.partial_reason, Some(MODEL_UNKNOWN));

        let unknown_tier = price_call(&call("gpt-5.6-terra", Some("future"), tokens));
        assert!(!unknown_tier.priced);
        assert_eq!(unknown_tier.partial_reason, Some(SERVICE_TIER_UNKNOWN));

        let mut missing_tier = call("gpt-5.6-terra", None, tokens);
        missing_tier.service_tier = None;
        let missing_tier = price_call(&missing_tier);
        assert!(!missing_tier.priced);
        assert_eq!(missing_tier.partial_reason, Some(SERVICE_TIER_UNKNOWN));
    }

    #[test]
    fn auto_review_uses_the_luna_proxy_and_defaults_only_a_missing_tier() {
        let tokens = TokenUsage {
            input_tokens: 100_000,
            cached_input_tokens: 20_000,
            cache_write_input_tokens: 10_000,
            output_tokens: 5_000,
            total_tokens: 105_000,
            ..TokenUsage::default()
        };
        let luna_standard = price_call(&call("gpt-5.6-luna", None, tokens));
        let luna_fast = price_call(&call("gpt-5.6-luna", Some("priority"), tokens));

        let mut missing_tier = call("codex-auto-review", None, tokens);
        missing_tier.service_tier = None;
        let auto_review_standard = price_call(&missing_tier);
        assert!(auto_review_standard.priced);
        assert_eq!(
            auto_review_standard.minimum_pico_usd,
            luna_standard.minimum_pico_usd
        );
        assert_eq!(
            auto_review_standard.assumption_reason,
            Some(AUTO_REVIEW_LUNA_PROXY)
        );

        let auto_review_fast = price_call(&call("codex-auto-review", Some("priority"), tokens));
        assert_eq!(
            auto_review_fast.minimum_pico_usd,
            luna_fast.minimum_pico_usd
        );

        let unknown_tier = price_call(&call("codex-auto-review", Some("future-tier"), tokens));
        assert!(!unknown_tier.priced);
        assert_eq!(unknown_tier.partial_reason, Some(SERVICE_TIER_UNKNOWN));
        assert_eq!(unknown_tier.assumption_reason, Some(AUTO_REVIEW_LUNA_PROXY));

        let unknown_tier_call = call("codex-auto-review", Some("future-tier"), tokens);
        let mut unknown_tier_aggregation = ApiCostAggregation::default();
        unknown_tier_aggregation.add_call(&unknown_tier_call);
        let unknown_tier_summary = unknown_tier_aggregation.total();
        assert_eq!(unknown_tier_summary.amount.priced_samples, 0);
        assert_eq!(unknown_tier_summary.amount.priced_tokens, 0);
        assert_eq!(
            unknown_tier_summary.partial_reasons,
            vec![
                AUTO_REVIEW_LUNA_PROXY.to_string(),
                SERVICE_TIER_UNKNOWN.to_string()
            ]
        );
        assert_eq!(format_api_equivalent_cost(&unknown_tier_summary), "-");

        let mut aggregation = ApiCostAggregation::default();
        aggregation.add_call(&missing_tier);
        let summary = aggregation.total();
        assert_eq!(summary.amount.observed_samples, 1);
        assert_eq!(summary.amount.priced_samples, 1);
        assert_eq!(summary.amount.priced_token_percent(), 100.0);
        assert_eq!(
            summary.partial_reasons,
            vec![AUTO_REVIEW_LUNA_PROXY.to_string()]
        );
        assert_eq!(summary.model_breakdown.len(), 1);
        assert_eq!(summary.model_breakdown[0].model, "codex-auto-review");
        assert_eq!(summary.model_breakdown[0].amount, summary.amount);
        assert_eq!(format_api_equivalent_cost(&summary), "$0.0229");

        let long_tokens = TokenUsage {
            input_tokens: 300_000,
            cached_input_tokens: 100_000,
            cache_write_input_tokens: 50_000,
            output_tokens: 20_000,
            total_tokens: 320_000,
            ..TokenUsage::default()
        };
        let luna_long = price_call(&call("gpt-5.6-luna", None, long_tokens));
        let mut auto_review_long = call("codex-auto-review", None, long_tokens);
        auto_review_long.service_tier = None;
        let exact_long = price_call(&auto_review_long);
        assert_eq!(exact_long.minimum_pico_usd, luna_long.minimum_pico_usd);
        assert_eq!(exact_long.maximum_pico_usd, luna_long.maximum_pico_usd);

        auto_review_long.request_usage_exact = false;
        let ambiguous_long = price_call(&auto_review_long);
        assert!(ambiguous_long.minimum_pico_usd < ambiguous_long.maximum_pico_usd);
        assert_eq!(ambiguous_long.partial_reason, Some(LONG_CONTEXT_AMBIGUOUS));
        let mut aggregation = ApiCostAggregation::default();
        aggregation.add_call(&auto_review_long);
        assert_eq!(
            aggregation.total().partial_reasons,
            vec![
                AUTO_REVIEW_LUNA_PROXY.to_string(),
                LONG_CONTEXT_AMBIGUOUS.to_string()
            ]
        );
    }

    #[test]
    fn auto_review_luna_proxy_assumption_requires_matching_active_rates() {
        let luna = api_model_rates(Some("gpt-5.6-luna")).expect("bundled Luna API rates");
        let auto_review =
            api_model_rates(Some("codex-auto-review")).expect("bundled auto-review API rates");
        assert!(api_rates_match_luna_proxy(Some(auto_review), Some(luna)));

        let different_luna =
            api_model_rates(Some("gpt-6-luna")).expect("bundled GPT-6 Luna API rates");
        assert!(!api_rates_match_luna_proxy(
            Some(different_luna),
            Some(luna)
        ));
        assert!(!api_rates_match_luna_proxy(None, Some(luna)));
        assert!(!api_rates_match_luna_proxy(Some(auto_review), None));
        assert!(!api_rates_match_luna_proxy(None, None));
    }

    #[test]
    fn missing_and_inconsistent_breakdowns_are_not_fabricated() {
        let missing = price_call(&call(
            "gpt-5.6-luna",
            None,
            TokenUsage {
                total_tokens: 1_000,
                ..TokenUsage::default()
            },
        ));
        assert!(!missing.priced);
        assert_eq!(missing.partial_reason, Some(TOKEN_BREAKDOWN_MISSING));

        let inconsistent = price_call(&call(
            "gpt-5.6-luna",
            None,
            TokenUsage {
                input_tokens: 100,
                cached_input_tokens: 80,
                cache_write_input_tokens: 30,
                total_tokens: 100,
                ..TokenUsage::default()
            },
        ));
        assert!(!inconsistent.priced);
        assert_eq!(
            inconsistent.partial_reason,
            Some(TOKEN_BREAKDOWN_INCONSISTENT)
        );

        let mismatched_total = price_call(&call(
            "gpt-5.6-luna",
            None,
            TokenUsage {
                input_tokens: 100,
                output_tokens: 20,
                total_tokens: 100,
                ..TokenUsage::default()
            },
        ));
        assert!(!mismatched_total.priced);
        assert_eq!(
            mismatched_total.partial_reason,
            Some(TOKEN_BREAKDOWN_INCONSISTENT)
        );
    }

    #[test]
    fn zero_token_coverage_falls_back_to_sample_coverage() {
        let empty = ApiCostAmount::default();
        assert_eq!(empty.priced_token_percent(), 100.0);

        let unpriced_zero_token_call = ApiCostAmount {
            observed_samples: 1,
            ..ApiCostAmount::default()
        };
        assert_eq!(unpriced_zero_token_call.priced_token_percent(), 0.0);
    }

    #[test]
    fn aggregation_reports_coverage_without_turning_unknown_cost_into_zero() {
        let tokens = TokenUsage {
            input_tokens: 1_000,
            total_tokens: 1_000,
            ..TokenUsage::default()
        };
        let mut aggregation = ApiCostAggregation::default();
        aggregation.add_call(&call("gpt-5.6-luna", None, tokens));
        aggregation.add_call(&call("unknown", None, tokens));
        let summary = aggregation.total();

        assert_eq!(summary.amount.observed_samples, 2);
        assert_eq!(summary.amount.priced_samples, 1);
        assert_eq!(summary.amount.priced_token_percent(), 50.0);
        assert!(summary.is_partial());
        assert_eq!(summary.partial_reasons, vec![MODEL_UNKNOWN.to_string()]);
        assert_eq!(summary.model_breakdown.len(), 2);
        assert_eq!(summary.model_breakdown[0].model, "gpt-5.6-luna");
        assert_eq!(summary.model_breakdown[0].amount.priced_samples, 1);
        assert_eq!(summary.model_breakdown[1].model, "unknown");
        assert_eq!(summary.model_breakdown[1].amount.priced_samples, 0);
        let mut reconciled = ApiCostAmount::default();
        for model in &summary.model_breakdown {
            reconciled.add_assign(model.amount);
        }
        assert_eq!(reconciled, summary.amount);
        assert_eq!(format_api_equivalent_cost(&summary), "$0.0002+");
    }

    #[test]
    fn money_format_distinguishes_tiny_zero_normal_and_large_values() {
        assert_eq!(format_pico_usd(PicoUsd::new(0)), "$0.0000");
        assert_eq!(format_pico_usd(PicoUsd::new(1)), "<$0.000001");
        assert_eq!(format_pico_usd(PicoUsd::new(1_234_567)), "$0.000001");
        assert_eq!(
            format_pico_usd(PicoUsd::new(12_345_600_000_000)),
            "$12.3456"
        );
        assert_eq!(
            format_pico_usd(PicoUsd::new(12_345_678_000_000_000)),
            "$12345.68"
        );
    }

    #[test]
    fn pico_usd_serializes_as_an_exact_decimal_string() {
        let value = PicoUsd::new(u64::MAX as u128 + 1);
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(json, format!("\"{}\"", value.value()));
        assert_eq!(serde_json::from_str::<PicoUsd>(&json).unwrap(), value);
    }
}
