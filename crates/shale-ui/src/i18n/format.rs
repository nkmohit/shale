//! Locale-aware numbers, currency amounts, and relative times.

use chrono::{DateTime, Utc};
use shale_core::UiLocale;

use super::Translate as _;
use crate::theme::format_usd;

/// Value formatting for a [`UiLocale`].
///
/// English output is identical to the locale-independent helpers in
/// [`crate::theme`], so views that are not translated yet stay consistent.
pub trait LocaleFormat {
    /// Formats `value` with a fixed number of decimals (`1.55`, `1,55`).
    #[must_use]
    fn decimal(self, value: f64, decimals: usize) -> String;

    /// Formats a US dollar amount (`$4.82`, `4,82 $`, `US$4.82`).
    #[must_use]
    fn usd(self, amount: f64) -> String;

    /// Formats a percentage given in points, without decimals (`82%`, `82 %`).
    #[must_use]
    fn percent(self, points: f64) -> String;

    /// Formats the time since `ts` for narrow columns (`now`, `2h`, `2 Std.`).
    #[must_use]
    fn relative_time(self, ts: DateTime<Utc>, now: DateTime<Utc>) -> String;
}

/// Whether the locale writes `1,5` rather than `1.5`, and puts a no-break space
/// before a unit sign that follows the number.
const fn uses_decimal_comma(locale: UiLocale) -> bool {
    match locale {
        UiLocale::De | UiLocale::Es => true,
        UiLocale::En | UiLocale::ZhCn | UiLocale::Ja => false,
    }
}

impl LocaleFormat for UiLocale {
    fn decimal(self, value: f64, decimals: usize) -> String {
        let plain = format!("{value:.decimals$}");
        if uses_decimal_comma(self) {
            plain.replace('.', ",")
        } else {
            plain
        }
    }

    fn usd(self, amount: f64) -> String {
        // `format_usd` decides the precision: four decimals below one cent.
        let plain = format_usd(amount);
        let digits = plain.trim_start_matches('$');
        match self {
            Self::En | Self::Ja => plain,
            // `¥` is the local currency, so a bare `$` would be ambiguous.
            Self::ZhCn => format!("US${digits}"),
            Self::Es => format!("{}\u{a0}US$", digits.replace('.', ",")),
            Self::De => format!("{}\u{a0}$", digits.replace('.', ",")),
        }
    }

    fn percent(self, points: f64) -> String {
        if uses_decimal_comma(self) {
            format!("{points:.0}\u{a0}%")
        } else {
            format!("{points:.0}%")
        }
    }

    fn relative_time(self, ts: DateTime<Utc>, now: DateTime<Utc>) -> String {
        let secs = (now - ts).num_seconds().max(0);
        let (key, count) = match secs {
            0..60 => return self.t("time-now").to_string(),
            60..3600 => ("time-minutes", secs / 60),
            3600..86_400 => ("time-hours", secs / 3600),
            _ => ("time-days", secs / 86_400),
        };
        self.t_with(key, &[("count", count.into())]).to_string()
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::state::relative_time_short_at;

    #[test]
    fn currency_and_numbers_follow_the_locale() {
        for (locale, usd, tiny, decimal, percent) in [
            (UiLocale::En, "$4.82", "$0.0041", "1.55", "82%"),
            (UiLocale::Ja, "$4.82", "$0.0041", "1.55", "82%"),
            (UiLocale::ZhCn, "US$4.82", "US$0.0041", "1.55", "82%"),
            (
                UiLocale::Es,
                "4,82\u{a0}US$",
                "0,0041\u{a0}US$",
                "1,55",
                "82\u{a0}%",
            ),
            (
                UiLocale::De,
                "4,82\u{a0}$",
                "0,0041\u{a0}$",
                "1,55",
                "82\u{a0}%",
            ),
        ] {
            assert_eq!(locale.usd(4.82), usd);
            assert_eq!(locale.usd(0.0041), tiny);
            assert_eq!(locale.decimal(1.55, 2), decimal);
            assert_eq!(locale.percent(81.6), percent);
        }
    }

    #[test]
    fn relative_time_keeps_english_output_and_translates_units() {
        let now = Utc::now();
        for age in [
            Duration::seconds(-5),
            Duration::seconds(59),
            Duration::minutes(2),
            Duration::hours(5),
            Duration::days(1234),
        ] {
            let ts = now - age;
            assert_eq!(
                UiLocale::En.relative_time(ts, now),
                relative_time_short_at(ts, now)
            );
        }
        let two_hours_ago = now - Duration::hours(2);
        assert_eq!(UiLocale::De.relative_time(two_hours_ago, now), "2 Std.");
        assert_eq!(UiLocale::ZhCn.relative_time(two_hours_ago, now), "2 小时");
    }
}
