//! Number and currency formatting helpers.
//!
//! Callers pass a [`NumberFormat`] to control the decimal mark and thousands
//! separator. The default ([`NumberFormat::EN_US`]) uses `.` and `,` until OS
//! locale detection provides a different format.

/// Separators used when formatting decimal numbers for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumberFormat {
    /// Character placed between the integer and fractional parts (e.g. `'.'`).
    pub decimal: char,
    /// Character placed between groups of three integer digits (e.g. `','`).
    pub group: char,
}

impl NumberFormat {
    /// Default en-US separators: `,` for thousands and `.` for decimals.
    pub const EN_US: Self = Self {
        decimal: '.',
        group: ',',
    };
}

impl Default for NumberFormat {
    fn default() -> Self {
        Self::EN_US
    }
}

/// Inserts `separator` every three digits in an ASCII digit string.
fn group_digits(digits: &str, separator: char) -> String {
    let len = digits.len();
    if len <= 3 {
        return digits.to_owned();
    }
    let mut out = String::with_capacity(len + ((len - 1) / 3) * separator.len_utf8());
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(separator);
        }
        out.push(ch);
    }
    out
}

/// Formats a non-negative integer with `format`'s group separator (e.g. `12,480`).
#[must_use]
pub fn number_with(value: u64, format: NumberFormat) -> String {
    group_digits(&value.to_string(), format.group)
}

/// Formats a non-negative integer using [`NumberFormat::EN_US`] (e.g. `12,480`).
#[must_use]
pub fn number(value: u64) -> String {
    number_with(value, NumberFormat::EN_US)
}

/// Formats a finite USD amount into `(is_negative, grouped_digits)` using `format`.
///
/// Amounts with `0 < |cost| < 0.01` keep four decimal places so sub-cent spend stays visible;
/// all other finite amounts use two decimal places. Non-finite values return `None`.
#[must_use]
pub fn usd_digits_with(cost: f64, format: NumberFormat) -> Option<(bool, String)> {
    if !cost.is_finite() {
        return None;
    }
    if cost == 0.0 {
        return Some((false, format!("0{}00", format.decimal)));
    }
    let abs = cost.abs();
    let decimals = if abs < 0.01 { 4 } else { 2 };
    let plain = format!("{abs:.decimals$}");
    let (int_part, frac_part) = plain.split_once('.').unwrap_or((plain.as_str(), ""));
    let is_zero = int_part == "0" && frac_part.bytes().all(|b| b == b'0');
    let grouped = group_digits(int_part, format.group);
    let digits = if frac_part.is_empty() {
        grouped
    } else {
        format!("{grouped}{}{frac_part}", format.decimal)
    };
    Some((cost.is_sign_negative() && !is_zero, digits))
}

/// Formats USD currency using `format` (`$4.82`, `$1,234.50`, `$0.0041`, `-$1.50`, `$0.00`).
///
/// Amounts with `0 < |cost| < 0.01` keep four decimal places so sub-cent spend stays visible;
/// all other finite amounts use two decimal places. Non-finite values format as `"—"`.
#[must_use]
pub fn usd_with(cost: f64, format: NumberFormat) -> String {
    match usd_digits_with(cost, format) {
        Some((true, digits)) => format!("-${digits}"),
        Some((false, digits)) => format!("${digits}"),
        None => "—".to_owned(),
    }
}

/// Formats USD currency using [`NumberFormat::EN_US`] (`$4.82`, `$1,234.50`, `$0.0041`, `$0.00`).
#[must_use]
pub fn usd(cost: f64) -> String {
    usd_with(cost, NumberFormat::EN_US)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sub_cent_and_standard_usd_amounts() {
        assert_eq!(usd(0.0), "$0.00");
        assert_eq!(usd(-0.0), "$0.00");
        assert_eq!(usd(0.0001), "$0.0001");
        assert_eq!(usd(0.0041), "$0.0041");
        assert_eq!(usd(0.0042), "$0.0042");
        assert_eq!(usd(0.0083), "$0.0083");
        assert_eq!(usd(0.0099), "$0.0099");
        assert_eq!(usd(0.00999), "$0.0100");
        assert_eq!(usd(0.01), "$0.01");
        assert_eq!(usd(0.00001), "$0.0000");
        assert_eq!(usd(4.82), "$4.82");
        assert_eq!(usd(999.99), "$999.99");
    }

    #[test]
    fn formats_large_usd_amounts_with_group_separators() {
        assert_eq!(usd(999.999), "$1,000.00");
        assert_eq!(usd(1000.0), "$1,000.00");
        assert_eq!(usd(1234.5), "$1,234.50");
        assert_eq!(usd(1234.56), "$1,234.56");
        assert_eq!(usd(1_000_000.0), "$1,000,000.00");
        assert_eq!(usd(1_234_567_890.12), "$1,234,567,890.12");
    }

    #[test]
    fn formats_negative_and_non_finite_usd_amounts() {
        assert_eq!(usd(-0.00001), "$0.0000");
        assert_eq!(usd(-0.0041), "-$0.0041");
        assert_eq!(usd(-0.01), "-$0.01");
        assert_eq!(usd(-1.5), "-$1.50");
        assert_eq!(usd(-1234.5), "-$1,234.50");
        assert_eq!(usd(f64::NAN), "—");
        assert_eq!(usd(f64::INFINITY), "—");
        assert_eq!(usd(f64::NEG_INFINITY), "—");
    }

    #[test]
    fn respects_custom_number_format() {
        let de = NumberFormat {
            decimal: ',',
            group: '.',
        };
        assert_eq!(NumberFormat::default(), NumberFormat::EN_US);
        assert_eq!(number(0), "0");
        assert_eq!(number(999), "999");
        assert_eq!(number(1000), "1,000");
        assert_eq!(number(12_480_000), "12,480,000");
        assert_eq!(number_with(12_480, de), "12.480");
        assert_eq!(
            usd_digits_with(1234.5, de),
            Some((false, "1.234,50".into()))
        );
        assert_eq!(usd_digits_with(-0.0041, de), Some((true, "0,0041".into())));
        assert_eq!(usd_digits_with(f64::NAN, de), None);
        assert_eq!(usd_with(1234.5, de), "$1.234,50");
        let fr = NumberFormat {
            decimal: ',',
            group: '\u{202f}',
        };
        assert_eq!(number_with(1_000_000, fr), "1\u{202f}000\u{202f}000");
    }
}
