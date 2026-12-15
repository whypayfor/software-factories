//! Turn token usage into cost in micro-dollars.

use sf_core::session::TokenUsage;

use crate::usage::RawUsage;

/// Prices in micro-dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModelPrice {
    /// Price for uncached input tokens.
    pub input_micros_per_mtok: u64,
    /// Price for cached input tokens.
    pub cached_input_micros_per_mtok: u64,
    /// Price for output tokens.
    pub output_micros_per_mtok: u64,
}

/// Compute the cost of usage in micro-dollars, rounded up and saturating.
pub fn cost_micros(usage: &RawUsage, price: &ModelPrice) -> u64 {
    let components = [
        (usage.input_tokens, price.input_micros_per_mtok),
        (
            usage.cached_input_tokens,
            price.cached_input_micros_per_mtok,
        ),
        (usage.output_tokens, price.output_micros_per_mtok),
    ];
    let mut numerator = 0u128;
    for (tokens, rate) in components {
        numerator = numerator.saturating_add(u128::from(tokens).saturating_mul(u128::from(rate)));
    }
    let micros = numerator.div_ceil(1_000_000);
    u64::try_from(micros).unwrap_or(u64::MAX)
}

/// Convert raw usage and a price into the session's token usage record.
pub fn to_token_usage(usage: &RawUsage, price: &ModelPrice) -> TokenUsage {
    TokenUsage {
        input_tokens: usage.input_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        output_tokens: usage.output_tokens,
        cost_micros: cost_micros(usage, price),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_token_at_one_micro_per_mtok_rounds_up_to_one_micro() {
        let usage = RawUsage {
            input_tokens: 1,
            cached_input_tokens: 0,
            output_tokens: 0,
        };
        let price = ModelPrice {
            input_micros_per_mtok: 1,
            cached_input_micros_per_mtok: 0,
            output_micros_per_mtok: 0,
        };
        assert_eq!(cost_micros(&usage, &price), 1);
    }

    #[test]
    fn zero_tokens_cost_zero() {
        let usage = RawUsage::default();
        let price = ModelPrice {
            input_micros_per_mtok: 3_000_000,
            cached_input_micros_per_mtok: 300_000,
            output_micros_per_mtok: 15_000_000,
        };
        assert_eq!(cost_micros(&usage, &price), 0);
    }

    #[test]
    fn components_are_summed_before_rounding_up() {
        let usage = RawUsage {
            input_tokens: 500_000,
            cached_input_tokens: 500_000,
            output_tokens: 0,
        };
        let price = ModelPrice {
            input_micros_per_mtok: 1,
            cached_input_micros_per_mtok: 1,
            output_micros_per_mtok: 1,
        };
        assert_eq!(cost_micros(&usage, &price), 1);
    }

    #[test]
    fn exact_million_tokens_does_not_round_up() {
        let usage = RawUsage {
            input_tokens: 1_000_000,
            cached_input_tokens: 0,
            output_tokens: 0,
        };
        let price = ModelPrice {
            input_micros_per_mtok: 3,
            cached_input_micros_per_mtok: 0,
            output_micros_per_mtok: 0,
        };
        assert_eq!(cost_micros(&usage, &price), 3);
    }

    #[test]
    fn all_components_use_their_own_rate() {
        let usage = RawUsage {
            input_tokens: 2_000_000,
            cached_input_tokens: 4_000_000,
            output_tokens: 1_000_000,
        };
        let price = ModelPrice {
            input_micros_per_mtok: 3,
            cached_input_micros_per_mtok: 1,
            output_micros_per_mtok: 15,
        };
        assert_eq!(cost_micros(&usage, &price), 6 + 4 + 15);
    }

    #[test]
    fn large_usage_saturates_without_overflow() {
        let usage = RawUsage {
            input_tokens: u64::MAX,
            cached_input_tokens: u64::MAX,
            output_tokens: u64::MAX,
        };
        let price = ModelPrice {
            input_micros_per_mtok: u64::MAX,
            cached_input_micros_per_mtok: u64::MAX,
            output_micros_per_mtok: u64::MAX,
        };
        assert_eq!(cost_micros(&usage, &price), u64::MAX);
    }

    #[test]
    fn max_tokens_at_million_rate_fits_u64() {
        let usage = RawUsage {
            input_tokens: u64::MAX,
            cached_input_tokens: 0,
            output_tokens: 0,
        };
        let price = ModelPrice {
            input_micros_per_mtok: 1_000_000,
            cached_input_micros_per_mtok: 0,
            output_micros_per_mtok: 0,
        };
        assert_eq!(cost_micros(&usage, &price), u64::MAX);
    }

    #[test]
    fn to_token_usage_copies_counts_and_computes_cost() {
        let usage = RawUsage {
            input_tokens: 100,
            cached_input_tokens: 300,
            output_tokens: 50,
        };
        let price = ModelPrice {
            input_micros_per_mtok: 3_000_000,
            cached_input_micros_per_mtok: 300_000,
            output_micros_per_mtok: 15_000_000,
        };
        let token_usage = to_token_usage(&usage, &price);
        assert_eq!(
            token_usage,
            TokenUsage {
                input_tokens: 100,
                cached_input_tokens: 300,
                output_tokens: 50,
                cost_micros: 300 + 90 + 750,
            }
        );
    }
}
