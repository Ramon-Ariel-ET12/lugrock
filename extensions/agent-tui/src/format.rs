//! Pure formatting of the metrics the status panel shows.
//!
//! Rule: a value the runtime could not determine is rendered as `unavailable`,
//! never as zero. A published zero price is the only zero that is displayed.

use harness_api::{AccountCredits, ContextUsage, Cost, CostClass, Usage, UsageTotals};

/// Formats an always-known token count.
#[must_use]
pub fn tokens(value: u64) -> String {
    format_thousands(value)
}

/// Formats a token count the provider may not report.
#[must_use]
pub fn optional_tokens(value: Option<u64>) -> String {
    value.map_or_else(|| "unavailable".to_string(), format_thousands)
}

/// Formats accumulated usage as the five counters the panel shows.
#[must_use]
pub fn usage_line(usage: &UsageTotals) -> String {
    format!(
        "Input {}   Output {}   Cache read {}   Cache write {}   Total {}",
        tokens(usage.input),
        tokens(usage.output),
        tokens(usage.cache_read),
        tokens(usage.cache_write),
        tokens(usage.total_tokens)
    )
}

/// Formats context usage as `used / window (percent)`.
#[must_use]
pub fn context(usage: &ContextUsage) -> String {
    match (usage.tokens, usage.percent) {
        (Some(tokens), Some(percent)) if usage.context_window > 0 => format!(
            "{} / {} ({percent:.2}%)",
            format_thousands(tokens),
            format_thousands(usage.context_window)
        ),
        (Some(tokens), None) if usage.context_window > 0 => format!(
            "{} / {} (percent unavailable)",
            format_thousands(tokens),
            format_thousands(usage.context_window)
        ),
        _ => "unavailable".to_string(),
    }
}

/// Formats the estimated cost, honouring the provider's price evidence.
#[must_use]
pub fn cost(cost: Option<&Cost>, class: CostClass) -> String {
    if class == CostClass::VerifiedFree {
        return "free (verified by provider)".to_string();
    }
    match cost {
        Some(cost) if class == CostClass::Priced => format_dollars(cost.total),
        _ => "unavailable".to_string(),
    }
}

/// Formats an account credit balance.
#[must_use]
pub fn credits(credits: Option<&AccountCredits>) -> String {
    match credits {
        Some(credits) => match credits.remaining {
            Some(remaining) => format_dollars(remaining),
            None => "unavailable".to_string(),
        },
        None => "unavailable".to_string(),
    }
}

/// Formats one usage counter for a one-line summary.
#[must_use]
pub fn usage_summary(usage: &Usage) -> String {
    format!(
        "in {} / out {} / total {}",
        usage.input, usage.output, usage.total_tokens
    )
}

fn format_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_dollars(amount: f64) -> String {
    if amount == 0.0 {
        return "$0.00".to_string();
    }
    if amount < 0.01 {
        return format!("${amount:.6}");
    }
    format!("${amount:.4}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_counts_get_thousands_separators() {
        assert_eq!(tokens(0), "0");
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1_000), "1,000");
        assert_eq!(tokens(262_144), "262,144");
        assert_eq!(tokens(1_234_567), "1,234,567");
    }

    #[test]
    fn unavailable_is_never_zero() {
        assert_eq!(optional_tokens(None), "unavailable");
        assert_eq!(optional_tokens(Some(0)), "0");
        assert_eq!(
            cost(None, CostClass::Unknown),
            "unavailable",
            "an unknown price is not $0"
        );
        assert_eq!(credits(None), "unavailable");
        let no_balance = AccountCredits {
            remaining: None,
            currency: "USD".into(),
            source: "test".into(),
        };
        assert_eq!(credits(Some(&no_balance)), "unavailable");
    }

    #[test]
    fn verified_free_and_priced_models_render_differently() {
        let zero = Cost::default();
        assert_eq!(
            cost(Some(&zero), CostClass::VerifiedFree),
            "free (verified by provider)"
        );
        let priced = Cost {
            total: 0.0123,
            ..Cost::default()
        };
        assert_eq!(cost(Some(&priced), CostClass::Priced), "$0.0123");
        assert_eq!(
            cost(Some(&zero), CostClass::Unknown),
            "unavailable",
            "a zero estimate with unknown pricing is not evidence of free"
        );
    }

    #[test]
    fn context_shows_used_window_and_percent() {
        let usage = ContextUsage {
            tokens: Some(42),
            context_window: 262_144,
            percent: Some(0.016),
        };
        assert_eq!(context(&usage), "42 / 262,144 (0.02%)");

        let unknown = ContextUsage {
            tokens: None,
            context_window: 262_144,
            percent: None,
        };
        assert_eq!(context(&unknown), "unavailable");

        let no_window = ContextUsage {
            tokens: Some(10),
            context_window: 0,
            percent: None,
        };
        assert_eq!(context(&no_window), "unavailable");
    }

    #[test]
    fn usage_line_lists_every_counter() {
        let usage = UsageTotals {
            input: 10,
            output: 32,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 42,
            ..UsageTotals::default()
        };
        assert_eq!(
            usage_line(&usage),
            "Input 10   Output 32   Cache read 0   Cache write 0   Total 42"
        );
    }
}
