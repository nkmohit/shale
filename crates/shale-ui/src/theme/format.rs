//! Numbers, costs and sizes as text.

use shale_core::usage_by_day::CostKnowledge;

/// Formats a token count with comma separators (e.g. `12,480`).
#[must_use]
pub fn format_number(n: u64) -> String {
    shale_core::format::number(n)
}

/// [`format_usd`] for a total that leaves out `unknown_costs` requests of unknown cost.
#[must_use]
pub fn format_known_usd(cost: f64, unknown_costs: u64) -> String {
    if unknown_costs == 0 {
        format_usd(cost)
    } else {
        format!("{} + unknown", format_usd(cost))
    }
}

/// Formats a count with its singular or plural noun and thousands separators
/// (e.g. `0 files`, `1 file`, `1,000 files`).
#[must_use]
pub fn count_label(n: u64, singular: &str, plural: &str) -> String {
    let noun = if n == 1 { singular } else { plural };
    format!("{} {noun}", format_number(n))
}

/// Formats USD currency concisely (`$4.82`, `$1,234.50`, `$0.0041`, `$0.00`).
#[must_use]
pub fn format_usd(cost: f64) -> String {
    shale_core::format::usd(cost)
}

/// Formats a sum of request costs. Requests without a known price never look free: the result is
/// `Unknown` if none has a price, and `≥ $4.82` if some have none.
#[must_use]
pub fn format_cost(cost_usd: f64, request_count: u64, unpriced_requests: u64) -> String {
    match CostKnowledge::of(request_count, unpriced_requests) {
        CostKnowledge::Known => format_usd(cost_usd),
        CostKnowledge::AtLeast => format!("≥ {}", format_usd(cost_usd)),
        CostKnowledge::Unknown => "Unknown".into(),
    }
}

/// Formats byte sizes concisely (`14.2 KB`, `2.1 MB`).
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatters_group_thousands_and_keep_sub_cent_precision() {
        assert_eq!(format_number(12_480), "12,480");
        assert_eq!(format_usd(0.0041), "$0.0041");
        assert_eq!(format_usd(1234.5), "$1,234.50");
        assert_eq!(format_usd(1_000_000.0), "$1,000,000.00");
        assert_eq!(format_known_usd(1234.5, 2), "$1,234.50 + unknown");
        assert_eq!(format_cost(1234.5, 3, 1), "≥ $1,234.50");
    }
}
