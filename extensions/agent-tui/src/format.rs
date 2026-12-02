//! Pure formatting of the metrics the status panel shows.
//!
//! Rule: a value the runtime could not determine is rendered as `unavailable`,
//! never as zero. A published zero price is the only zero that is displayed.
//!
//! The footer uses the `*_compact` forms: they return `None` for a value the
//! provider never reported, so an unknown metric is left out of the line instead
//! of spending width on the word `unavailable`. The labelled forms stay for the
//! places that must say it out loud.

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

/// Compact token count: `842`, `12.3k`, `1.2m`.
///
/// Width is the point: the footer shows five counters beside three metrics on one
/// line, so the numbers must not carry thousand separators.
#[must_use]
pub fn compact(value: u64) -> String {
    if value < 1_000 {
        return value.to_string();
    }
    let (unit, suffix) = if value < 1_000_000 {
        (1_000, "k")
    } else {
        (1_000_000, "m")
    };
    // Integer arithmetic, so a huge counter cannot lose a digit to a float.
    let whole = value / unit;
    let tenth = (value % unit) * 10 / unit;
    // Three significant digits keep every counter short without inventing
    // precision: `262k` for a context window, `12.3k` for a spend.
    if whole >= 100 || tenth == 0 {
        format!("{whole}{suffix}")
    } else {
        format!("{whole}.{tenth}{suffix}")
    }
}

/// `12.3k/200k (6%)`, or nothing when the provider never reported the size.
#[must_use]
pub fn context_compact(usage: &ContextUsage) -> Option<String> {
    let used = usage.tokens?;
    if usage.context_window == 0 {
        return None;
    }
    let window = compact(usage.context_window);
    Some(match usage.percent {
        Some(percent) => format!("{}/{window} ({percent:.0}%)", compact(used)),
        None => format!("{}/{window}", compact(used)),
    })
}

/// `free`, a dollar amount, or nothing when no price is known.
#[must_use]
pub fn cost_compact(cost: Option<&Cost>, class: CostClass) -> Option<String> {
    match class {
        CostClass::VerifiedFree => Some("free".to_string()),
        CostClass::Priced => cost.map(|cost| format_dollars(cost.total)),
        CostClass::Unknown => None,
    }
}

/// A remaining credit balance, or nothing when there is none to report.
#[must_use]
pub fn credits_compact(credits: Option<&AccountCredits>) -> Option<String> {
    let remaining = credits?.remaining?;
    Some(format_dollars(remaining))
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
    fn compact_counts_stay_readable_and_short() {
        assert_eq!(compact(0), "0");
        assert_eq!(compact(999), "999");
        assert_eq!(compact(1_000), "1k");
        assert_eq!(compact(12_345), "12.3k");
        assert_eq!(compact(200_000), "200k");
        assert_eq!(compact(1_200_000), "1.2m");
    }

    #[test]
    fn the_compact_metrics_leave_out_what_was_never_reported() {
        let unknown = ContextUsage {
            tokens: None,
            context_window: 0,
            percent: None,
        };
        assert_eq!(context_compact(&unknown), None, "no size, no claim");
        let known = ContextUsage {
            tokens: Some(12_345),
            context_window: 200_000,
            percent: Some(6.17),
        };
        assert_eq!(context_compact(&known).as_deref(), Some("12.3k/200k (6%)"));
        assert_eq!(cost_compact(None, CostClass::Unknown), None);
        assert_eq!(
            cost_compact(Some(&Cost::default()), CostClass::VerifiedFree).as_deref(),
            Some("free")
        );
        assert_eq!(credits_compact(None), None);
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
