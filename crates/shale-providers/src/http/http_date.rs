//! Parser for the date formats of the `Retry-After` header.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_month(mon: &str) -> Option<u8> {
    if mon.eq_ignore_ascii_case("jan") {
        Some(1)
    } else if mon.eq_ignore_ascii_case("feb") {
        Some(2)
    } else if mon.eq_ignore_ascii_case("mar") {
        Some(3)
    } else if mon.eq_ignore_ascii_case("apr") {
        Some(4)
    } else if mon.eq_ignore_ascii_case("may") {
        Some(5)
    } else if mon.eq_ignore_ascii_case("jun") {
        Some(6)
    } else if mon.eq_ignore_ascii_case("jul") {
        Some(7)
    } else if mon.eq_ignore_ascii_case("aug") {
        Some(8)
    } else if mon.eq_ignore_ascii_case("sep") {
        Some(9)
    } else if mon.eq_ignore_ascii_case("oct") {
        Some(10)
    } else if mon.eq_ignore_ascii_case("nov") {
        Some(11)
    } else if mon.eq_ignore_ascii_case("dec") {
        Some(12)
    } else {
        None
    }
}

fn is_short_weekday(s: &str) -> bool {
    ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
        .iter()
        .any(|d| s.eq_ignore_ascii_case(d))
}

fn is_long_weekday(s: &str) -> bool {
    [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ]
    .iter()
    .any(|d| s.eq_ignore_ascii_case(d))
}

fn parse_hms(s: &str) -> Option<(u8, u8, u8)> {
    let mut it = s.split(':');
    let h_s = it.next()?;
    let m_s = it.next()?;
    let s_s = it.next()?;
    if it.next().is_some() || h_s.len() != 2 || m_s.len() != 2 || s_s.len() != 2 {
        return None;
    }
    let h: u8 = h_s.parse().ok()?;
    let m: u8 = m_s.parse().ok()?;
    let sec: u8 = s_s.parse().ok()?;
    if h > 23 || m > 59 || sec > 60 {
        return None;
    }
    Some((h, m, sec))
}

/// Converts a validated UTC Gregorian civil date/time (year >= 1970) to [`SystemTime`].
pub(super) fn utc_to_system_time(
    year: i64,
    month: u8,
    day: u8,
    hour: u8,
    min: u8,
    sec: u8,
) -> Option<SystemTime> {
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse algorithm (days since 1970-01-01).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = u64::try_from(y.rem_euclid(400)).ok()?;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_i64 = era * 146_097 + i64::try_from(doe).ok()? - 719_468;
    let days = u64::try_from(days_i64).ok()?;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(u64::from(hour) * 3600 + u64::from(min) * 60 + u64::from(sec))?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

/// Parses an RFC 9110 HTTP-date (IMF-fixdate, RFC 850, or `asctime` format).
pub(super) fn parse_http_date(raw: &str) -> Option<SystemTime> {
    let parts: Vec<&str> = raw.split_ascii_whitespace().collect();
    match parts.as_slice() {
        // IMF-fixdate: "Sun, 06 Nov 1994 08:49:37 GMT"
        [dow, day_s, mon_s, year_s, hms_s, tz]
            if (tz.eq_ignore_ascii_case("gmt") || tz.eq_ignore_ascii_case("utc"))
                && dow.ends_with(',')
                && is_short_weekday(&dow[..dow.len() - 1])
                && year_s.len() == 4
                && (1..=2).contains(&day_s.len()) =>
        {
            let day: u8 = day_s.parse().ok()?;
            let mon = parse_month(mon_s)?;
            let year: i64 = year_s.parse().ok()?;
            let (h, m, s) = parse_hms(hms_s)?;
            utc_to_system_time(year, mon, day, h, m, s)
        }
        // RFC 850: "Sunday, 06-Nov-94 08:49:37 GMT"
        [dow, dmy, hms_s, tz]
            if (tz.eq_ignore_ascii_case("gmt") || tz.eq_ignore_ascii_case("utc"))
                && dow.ends_with(',')
                && is_long_weekday(&dow[..dow.len() - 1]) =>
        {
            let mut it = dmy.split('-');
            let day_s = it.next()?;
            let mon_s = it.next()?;
            let yy_s = it.next()?;
            if it.next().is_some() || yy_s.len() != 2 || !(1..=2).contains(&day_s.len()) {
                return None;
            }
            let day: u8 = day_s.parse().ok()?;
            let mon = parse_month(mon_s)?;
            let yy: i64 = yy_s.parse().ok()?;
            let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
            let (h, m, s) = parse_hms(hms_s)?;
            utc_to_system_time(year, mon, day, h, m, s)
        }
        // ANSI C asctime(): "Sun Nov  6 08:49:37 1994"
        [dow, mon_s, day_s, hms_s, year_s]
            if is_short_weekday(dow) && year_s.len() == 4 && (1..=2).contains(&day_s.len()) =>
        {
            let day: u8 = day_s.parse().ok()?;
            let mon = parse_month(mon_s)?;
            let year: i64 = year_s.parse().ok()?;
            let (h, m, s) = parse_hms(hms_s)?;
            utc_to_system_time(year, mon, day, h, m, s)
        }
        _ => None,
    }
}
