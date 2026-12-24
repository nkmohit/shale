//! Numbers, costs and sizes as text.

use shale_core::usage_by_day::CostKnowledge;

/// Formats a token count with comma separators (e.g. `12,480`).
#[must_use]
pub fn format_number(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        let remaining = s.len() - i;
        if i > 0 && remaining.is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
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

/// Formats a count with its noun, such as `1 request` or `1,500 tokens`.
#[must_use]
pub(crate) fn format_count(n: u64, noun: &str) -> String {
    let plural = if n == 1 { "" } else { "s" };
    format!("{} {noun}{plural}", format_number(n))
}

/// Formats USD currency concisely (`$4.82`, `$0.0041`, `$0.00`).
#[must_use]
pub fn format_usd(cost: f64) -> String {
    if cost == 0.0 {
        "$0.00".into()
    } else if cost < 0.01 {
        format!("${cost:.4}")
    } else {
        format!("${cost:.2}")
    }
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
