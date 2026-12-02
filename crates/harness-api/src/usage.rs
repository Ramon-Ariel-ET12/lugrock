//! Usage accounting, cost, credits, and context metrics.
//!
//! Unavailable information is modelled as `None`/[`CostClass::Unknown`] instead of
//! zero, so a provider that reports no pricing can never be displayed as free.

use serde::{Deserialize, Serialize};

/// Token usage of one provider response.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Prompt (input) tokens.
    pub input: u64,
    /// Completion (output) tokens.
    pub output: u64,
    /// Prompt tokens served from the provider cache.
    pub cache_read: u64,
    /// Tokens written to the provider cache, when the provider reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    /// Reasoning tokens, a subset of `output`, when the provider breaks them out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    /// Total tokens reported by the provider, or the sum of the parts when absent.
    pub total_tokens: u64,
}

impl Usage {
    /// Builds usage from the counters most providers report.
    #[must_use]
    pub fn new(input: u64, output: u64, total_tokens: u64) -> Self {
        Self {
            input,
            output,
            total_tokens,
            ..Self::default()
        }
    }

    /// Token count used for context accounting: Pi's
    /// `totalTokens || input + output + cacheRead + cacheWrite`.
    #[must_use]
    pub fn context_tokens(&self) -> u64 {
        if self.total_tokens > 0 {
            self.total_tokens
        } else {
            self.input + self.output + self.cache_read + self.cache_write.unwrap_or(0)
        }
    }
}

/// Accumulated usage of a session or run.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct UsageTotals {
    /// Sum of input tokens.
    pub input: u64,
    /// Sum of output tokens.
    pub output: u64,
    /// Sum of cache-read tokens.
    pub cache_read: u64,
    /// Sum of cache-write tokens over the responses that reported them.
    pub cache_write: u64,
    /// Sum of total tokens.
    pub total_tokens: u64,
    /// Sum of reasoning tokens over the responses that reported them.
    pub reasoning: u64,
    /// Estimated cost, `None` when any contributing pricing was unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
}

impl UsageTotals {
    /// Adds one response's usage.
    ///
    /// `cost` stays `None` when the first response has no known pricing and
    /// becomes `None` again as soon as any later response lacks it: an estimate
    /// is only reported when every contributing response was priced.
    pub fn add(&mut self, usage: &Usage, cost: Option<Cost>) {
        let first_response = self.input == 0 && self.output == 0 && self.total_tokens == 0;
        self.input += usage.input;
        self.output += usage.output;
        self.cache_read += usage.cache_read;
        self.cache_write += usage.cache_write.unwrap_or(0);
        self.total_tokens += usage.total_tokens;
        self.reasoning += usage.reasoning.unwrap_or(0);
        self.cost = if first_response {
            cost
        } else {
            match (self.cost, cost) {
                (Some(a), Some(b)) => Some(a.plus(b)),
                _ => None,
            }
        };
    }
}

/// Money amount in US dollars.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Cost {
    /// Input-token cost.
    pub input: f64,
    /// Output-token cost.
    pub output: f64,
    /// Cache-read cost.
    pub cache_read: f64,
    /// Cache-write cost.
    pub cache_write: f64,
    /// Total cost.
    pub total: f64,
}

impl Cost {
    /// Adds two costs field by field.
    #[must_use]
    pub fn plus(self, other: Self) -> Self {
        Self {
            input: self.input + other.input,
            output: self.output + other.output,
            cache_read: self.cache_read + other.cache_read,
            cache_write: self.cache_write + other.cache_write,
            total: self.total + other.total,
        }
    }
}

/// Unit a provider's prices are expressed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PricingUnit {
    /// Price per one million tokens (the usual catalog unit).
    #[default]
    PerMillionTokens,
    /// Price per one token.
    PerToken,
}

impl PricingUnit {
    /// Divides a price by its unit to get a per-token amount.
    #[must_use]
    fn per_token(self, price: f64) -> f64 {
        match self {
            Self::PerMillionTokens => price / 1_000_000.0,
            Self::PerToken => price,
        }
    }
}

fn default_currency() -> String {
    "USD".to_string()
}

/// Prices reported by a provider catalog.
///
/// Every tier is optional: a provider that publishes only input and output
/// prices leaves the cache tiers `None`, and [`ModelPricing::estimate`] returns
/// `None` when the usage actually needs an unpublished tier. Missing pricing is
/// never turned into zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    /// ISO currency code the prices are denominated in.
    #[serde(default = "default_currency")]
    pub currency: String,
    /// Unit the prices use.
    #[serde(default)]
    pub unit: PricingUnit,
    /// Input-token price, when published.
    ///
    /// `input_per_mtok` is the field name earlier descriptors used; it is still
    /// accepted so a stored session reads back without inventing a price.
    #[serde(default, alias = "input_per_mtok")]
    pub input: Option<f64>,
    /// Output-token price, when published.
    #[serde(default, alias = "output_per_mtok")]
    pub output: Option<f64>,
    /// Cache-read price, when published.
    #[serde(default, alias = "cache_read_per_mtok")]
    pub cache_read: Option<f64>,
    /// Cache-write price, when published.
    #[serde(default, alias = "cache_write_per_mtok")]
    pub cache_write: Option<f64>,
    /// Provider-specific billing dimensions (per-token prices in `currency`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra: std::collections::BTreeMap<String, f64>,
}

impl Default for ModelPricing {
    fn default() -> Self {
        Self {
            currency: default_currency(),
            unit: PricingUnit::PerMillionTokens,
            input: None,
            output: None,
            cache_read: None,
            cache_write: None,
            extra: std::collections::BTreeMap::new(),
        }
    }
}

impl ModelPricing {
    /// Builds per-million-token USD pricing from the four usual tiers.
    #[must_use]
    pub fn per_mtok_usd(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Self {
        Self {
            input: Some(input),
            output: Some(output),
            cache_read: Some(cache_read),
            cache_write: Some(cache_write),
            ..Self::default()
        }
    }

    /// Estimates the cost of one response, `None` when a needed tier is unpublished.
    ///
    /// A token bucket with zero tokens needs no price; a bucket the usage actually
    /// uses requires one, or the whole estimate is unavailable.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn estimate(&self, usage: &Usage) -> Option<Cost> {
        let cost = |tokens: u64, price: Option<f64>| -> Option<f64> {
            if tokens == 0 {
                return Some(0.0);
            }
            price.map(|price| (tokens as f64) * self.unit.per_token(price))
        };
        let input = cost(usage.input, self.input)?;
        let output = cost(usage.output, self.output)?;
        let cache_read = cost(usage.cache_read, self.cache_read)?;
        let cache_write = cost(usage.cache_write.unwrap_or(0), self.cache_write)?;
        Some(Cost {
            input,
            output,
            cache_read,
            cache_write,
            total: input + output + cache_read + cache_write,
        })
    }

    /// True when at least one tier is published and every published tier is zero.
    #[must_use]
    pub fn is_all_zero(&self) -> bool {
        let published = [self.input, self.output, self.cache_read, self.cache_write]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        !published.is_empty() && published.iter().all(|price| *price == 0.0)
    }

    /// True when any published tier is non-zero.
    #[must_use]
    pub fn is_priced(&self) -> bool {
        [self.input, self.output, self.cache_read, self.cache_write]
            .into_iter()
            .flatten()
            .any(|price| price > 0.0)
    }
}

/// What a provider can prove about a model's price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostClass {
    /// The provider explicitly marks the model as free.
    VerifiedFree,
    /// The provider reports a non-zero price.
    Priced,
    /// The provider reports nothing; neither free nor priced may be assumed.
    #[default]
    Unknown,
}

/// Account credit balance, when the provider exposes one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountCredits {
    /// Remaining amount, `None` when the provider exposes an account but no balance.
    pub remaining: Option<f64>,
    /// ISO currency code.
    pub currency: String,
    /// Where the number comes from, for display (`"command-code/account"`).
    pub source: String,
}

/// How much of the model's context window the transcript occupies.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ContextUsage {
    /// Tokens used by the last successful response, `None` before the first one.
    pub tokens: Option<u64>,
    /// The model's context window in tokens.
    pub context_window: u64,
    /// `tokens / context_window` as a percentage, `None` when either side is unknown.
    pub percent: Option<f64>,
}

impl ContextUsage {
    /// Context metrics derived from the last assistant usage and the model window.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn from_usage(usage: Option<&Usage>, context_window: u64) -> Self {
        let tokens = usage
            .map(super::usage::Usage::context_tokens)
            .filter(|t| *t > 0);
        let percent = match (tokens, context_window) {
            (Some(t), w) if w > 0 => Some((t as f64) / (w as f64) * 100.0),
            _ => None,
        };
        Self {
            tokens,
            context_window,
            percent,
        }
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    #[test]
    fn context_tokens_prefers_reported_total() {
        let mut usage = Usage::new(10, 20, 42);
        usage.cache_read = 5;
        assert_eq!(usage.context_tokens(), 42);
        usage.total_tokens = 0;
        assert_eq!(usage.context_tokens(), 35);
    }

    #[test]
    fn totals_keep_cost_unavailable() {
        let mut totals = UsageTotals::default();
        let usage = Usage {
            input: 10,
            output: 20,
            cache_write: Some(4),
            total_tokens: 30,
            ..Usage::default()
        };
        totals.add(
            &usage,
            Some(Cost {
                total: 1.0,
                ..Cost::default()
            }),
        );
        assert_eq!(totals.cache_write, 4);
        assert_eq!(totals.cost.map(|c| c.total), Some(1.0));
        totals.add(
            &usage,
            Some(Cost {
                total: 2.0,
                ..Cost::default()
            }),
        );
        assert_eq!(totals.cost.map(|c| c.total), Some(3.0));
        totals.add(&usage, None);
        assert_eq!(totals.cost, None, "unknown pricing poisons the estimate");

        let mut unpriced = UsageTotals::default();
        unpriced.add(&usage, None);
        assert_eq!(
            unpriced.cost, None,
            "a first unpriced response stays unknown"
        );
    }

    #[test]
    fn zero_pricing_is_free_and_estimate_is_zero() {
        let pricing = ModelPricing::per_mtok_usd(0.0, 0.0, 0.0, 0.0);
        assert!(pricing.is_all_zero());
        assert!(!pricing.is_priced());
        assert_eq!(
            pricing
                .estimate(&Usage::new(1000, 1000, 2000))
                .map(|cost| cost.total),
            Some(0.0)
        );
    }

    #[test]
    fn a_missing_tier_is_unavailable_not_zero() {
        let pricing = ModelPricing {
            input: Some(3.0),
            output: Some(5.0),
            ..ModelPricing::default()
        };
        assert!(
            pricing.estimate(&Usage::new(1000, 1000, 2000)).is_some(),
            "input and output cover this usage"
        );
        assert!(
            pricing
                .estimate(&Usage {
                    cache_read: 10,
                    ..Usage::new(1, 0, 1)
                })
                .is_none(),
            "a cache read needs the cache-read price"
        );
        assert!(!pricing.is_all_zero());
        assert!(pricing.is_priced());
    }

    #[test]
    fn pricing_accepts_the_earlier_per_mtok_field_names() {
        let pricing: ModelPricing = serde_json::from_value(serde_json::json!({
            "input_per_mtok": 1.0,
            "output_per_mtok": 2.0,
            "cache_read_per_mtok": 0.0,
            "cache_write_per_mtok": 0.0
        }))
        .expect("parses");
        assert_eq!(pricing.currency, "USD");
        assert_eq!(pricing.unit, PricingUnit::PerMillionTokens);
        assert_eq!(pricing.input, Some(1.0));
        assert_eq!(pricing.output, Some(2.0));
    }

    #[test]
    fn per_token_pricing_is_not_scaled() {
        let pricing = ModelPricing {
            unit: PricingUnit::PerToken,
            input: Some(0.000_001),
            output: Some(0.000_002),
            ..ModelPricing::default()
        };
        let cost = pricing
            .estimate(&Usage::new(1000, 1000, 2000))
            .expect("priced");
        assert!((cost.total - 0.003).abs() < 1e-12);
    }

    #[test]
    fn context_usage_percent_and_unavailable() {
        let ctx = ContextUsage::from_usage(Some(&Usage::new(10, 32, 42)), 262_144);
        assert_eq!(ctx.tokens, Some(42));
        assert!((ctx.percent.unwrap() - 0.016_021).abs() < 1e-4);

        let empty = ContextUsage::from_usage(None, 262_144);
        assert_eq!(empty.tokens, None);
        assert_eq!(empty.percent, None);

        let no_window = ContextUsage::from_usage(Some(&Usage::new(1, 1, 2)), 0);
        assert_eq!(no_window.percent, None);
    }
}
