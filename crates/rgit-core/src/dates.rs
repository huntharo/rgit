use std::time::{SystemTime, UNIX_EPOCH};

/// Accept Git's internal `[@]<seconds> <±hhmm>`, ISO 8601
/// `YYYY-MM-DD[T ]HH:MM:SS[.fraction]` with `Z`, `±HH:MM` or `±HHMM`,
/// and RFC 2822 dates such as `Mon, 14 Dec 2026 12:34:56 -0500`.
pub fn parse_date(date: &str) -> Option<(i64, i32)> {
    let date = date.trim();
    if date.is_empty() {
        return None;
    }
    let internal = date.strip_prefix('@').unwrap_or(date);
    if let Some((seconds, zone)) = internal.split_once(' ')
        && !seconds.is_empty()
        && seconds.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(seconds) = seconds.parse::<i64>()
    {
        return Some((seconds, parse_numeric_offset(zone)?));
    }
    if let Some(parsed) = parse_iso_strict(date) {
        return Some(parsed);
    }
    parse_rfc2822(date)
}

/// Deterministic approxidate parser relative to an injected Unix timestamp `now`.
///
/// Accepts raw Unix seconds (`[@]<seconds>`), strict Git internal / ISO 8601 /
/// RFC 2822 dates, relaxed `YYYY-MM-DD` / `YYYY/MM/DD` / `YYYY-MM-DD HH:MM[:SS]`
/// forms, and natural/relative phrases (`now`, `today`, `yesterday`,
/// `last week|month|year`, `N <unit> [... <unit>] [ago]`, `N.days[.ago]`).
/// Never reads the system wall clock.
pub fn parse_approxidate_at(value: &str, now: i64) -> Option<i64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Some(raw) = value.strip_prefix('@') {
        if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
            return raw.parse::<i64>().ok();
        }
        if let Some((seconds, _)) = parse_date(value) {
            return Some(seconds);
        }
        return None;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse::<i64>().ok();
    }
    if let Some((seconds, _)) = parse_date(value) {
        return Some(seconds);
    }
    if let Some(seconds) = parse_calendar_date(value) {
        return Some(seconds);
    }
    if let Some(seconds) = parse_relative_at(value, now) {
        return Some(seconds);
    }
    None
}

/// Parse a history date filter (`--since`, `--until`, `--expire`, `--prune`,
/// `rev-parse --since/--until`) using the current Unix timestamp as `now`.
pub fn history_date(value: &str) -> Option<i64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    parse_approxidate_at(value, now)
}

/// Deterministic variant of [`history_date`] with an explicit `now` timestamp.
pub fn history_date_at(value: &str, now: i64) -> Option<i64> {
    parse_approxidate_at(value, now)
}

fn parse_numeric_offset(zone: &str) -> Option<i32> {
    if zone == "Z" {
        return Some(0);
    }
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits: String = zone[1..].chars().filter(|c| *c != ':').collect();
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes) = (
        digits[..2].parse::<i32>().ok()?,
        digits[2..].parse::<i32>().ok()?,
    );
    (hours <= 23 && minutes < 60).then_some(sign * (hours * 60 + minutes))
}

fn parse_rfc_zone(zone: &str) -> Option<i32> {
    if let Some(minutes) = parse_numeric_offset(zone) {
        return Some(minutes);
    }
    match zone.to_ascii_uppercase().as_str() {
        "UT" | "UTC" | "GMT" | "Z" => Some(0),
        "EST" => Some(-5 * 60),
        "EDT" => Some(-4 * 60),
        "CST" => Some(-6 * 60),
        "CDT" => Some(-5 * 60),
        "MST" => Some(-7 * 60),
        "MDT" => Some(-6 * 60),
        "PST" => Some(-8 * 60),
        "PDT" => Some(-7 * 60),
        _ => None,
    }
}

fn is_leap_year(year: i64) -> bool {
    year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0)
}

fn days_in_month(year: i64, month: i64) -> Option<i64> {
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + i64::from(is_leap_year(year)),
        _ => return None,
    };
    Some(days)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let day_of_year = (153 * m + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m, d)
}

fn timestamp_from_parts(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
    zone: i32,
) -> Option<(i64, i32)> {
    let max_day = days_in_month(year, month)?;
    if !(1..=max_day).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let local = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?;
    let utc = local.checked_sub(i64::from(zone) * 60)?;
    Some((utc, zone))
}

fn parse_iso_strict(date: &str) -> Option<(i64, i32)> {
    let bytes = date.as_bytes();
    if bytes.len() < 20 || !matches!(bytes[10], b'T' | b' ') {
        return None;
    }
    let number = |range: std::ops::Range<usize>| {
        let field = date.get(range)?;
        if !field.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        field.parse::<i64>().ok()
    };
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let separators = [bytes[4], bytes[7], bytes[13], bytes[16]];
    if separators != *b"--::" {
        return None;
    }
    // Git identities record whole seconds. Discard a decimal fraction
    // before parsing the optional whitespace and mandatory numeric zone.
    let suffix = &date[19..];
    let suffix = if let Some(fraction) = suffix.strip_prefix('.') {
        let rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.len() == fraction.len() {
            return None;
        }
        rest
    } else {
        suffix
    };
    let zone = parse_numeric_offset(suffix.trim_start())?;
    timestamp_from_parts(year, month, day, hour, minute, second, zone)
}

fn parse_month_name(word: &str) -> Option<i64> {
    match word.to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn is_weekday_name(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "sun"
            | "sunday"
            | "mon"
            | "monday"
            | "tue"
            | "tues"
            | "tuesday"
            | "wed"
            | "wednesday"
            | "thu"
            | "thur"
            | "thurs"
            | "thursday"
            | "fri"
            | "friday"
            | "sat"
            | "saturday"
    )
}

/// Parse RFC 2822 dates: `[Day, ]DD Mon YYYY HH:MM[:SS] <zone>`.
pub fn parse_rfc2822(date: &str) -> Option<(i64, i32)> {
    let rest = if let Some((prefix, after)) = date.split_once(',') {
        let day_name = prefix.trim();
        if !is_weekday_name(day_name) {
            return None;
        }
        after.trim()
    } else {
        date.trim()
    };
    let parts: Vec<&str> = rest.split_ascii_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let day = parse_ascii_int(parts[0])?;
    let month = parse_month_name(parts[1])?;
    if parts[2].len() != 4 {
        return None;
    }
    let year = parse_ascii_int(parts[2])?;
    let (hour, minute, second) = parse_hms(parts[3])?;
    let zone = parse_rfc_zone(parts[4])?;
    timestamp_from_parts(year, month, day, hour, minute, second, zone)
}

fn parse_ascii_int(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok()
}

fn parse_hms(text: &str) -> Option<(i64, i64, i64)> {
    let mut parts = text.split(':');
    let hour = parts.next()?;
    let minute = parts.next()?;
    let second = parts.next();
    if parts.next().is_some() || hour.len() != 2 || minute.len() != 2 {
        return None;
    }
    let second = match second {
        Some(sec) => {
            if sec.len() != 2 {
                return None;
            }
            parse_ascii_int(sec)?
        }
        None => 0,
    };
    Some((parse_ascii_int(hour)?, parse_ascii_int(minute)?, second))
}

/// Parse `YYYY-MM-DD`, `YYYY/MM/DD`, or `YYYY.MM.DD` with optional
/// `[T ]HH:MM[:SS][.fraction][ <zone>|<zone>]`.
fn parse_calendar_date(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    let sep = bytes[4];
    if !matches!(sep, b'-' | b'/' | b'.') || bytes[7] != sep {
        return None;
    }
    let year = parse_ascii_int(value.get(0..4)?)?;
    let month = parse_ascii_int(value.get(5..7)?)?;
    let day = parse_ascii_int(value.get(8..10)?)?;
    let rest = &value[10..];
    if rest.is_empty() {
        return timestamp_from_parts(year, month, day, 0, 0, 0, 0).map(|(s, _)| s);
    }
    let first = *rest.as_bytes().first()?;
    if !matches!(first, b'T' | b' ') {
        return None;
    }
    let rest = rest[1..].trim_start();
    let (clock, mut zone) = if rest.as_bytes().get(5) == Some(&b':') {
        (rest.get(..8)?, rest.get(8..)?)
    } else {
        (rest.get(..5)?, rest.get(5..)?)
    };
    let (hour, minute, second) = parse_hms(clock)?;
    if let Some(fraction) = zone.strip_prefix('.') {
        let end = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if end == 0 {
            return None;
        }
        zone = &fraction[end..];
    }
    let zone = zone.trim();
    let offset = if zone.is_empty() {
        0
    } else {
        parse_rfc_zone(zone)?
    };
    timestamp_from_parts(year, month, day, hour, minute, second, offset).map(|(s, _)| s)
}

#[derive(Clone, Copy)]
enum RelativeUnit {
    Seconds(i64),
    Months,
    Years,
}

fn parse_relative_unit(word: &str) -> Option<RelativeUnit> {
    match word {
        "s" | "sec" | "secs" | "second" | "seconds" => Some(RelativeUnit::Seconds(1)),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(RelativeUnit::Seconds(60)),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(RelativeUnit::Seconds(3_600)),
        "d" | "day" | "days" => Some(RelativeUnit::Seconds(86_400)),
        "w" | "wk" | "wks" | "week" | "weeks" => Some(RelativeUnit::Seconds(604_800)),
        "month" | "months" => Some(RelativeUnit::Months),
        "y" | "yr" | "yrs" | "year" | "years" => Some(RelativeUnit::Years),
        _ => None,
    }
}

fn subtract_months(timestamp: i64, months: i64) -> Option<i64> {
    let days = timestamp.div_euclid(86_400);
    let clock = timestamp.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let total_months = year
        .checked_mul(12)?
        .checked_add(month - 1)?
        .checked_sub(months)?;
    let new_year = total_months.div_euclid(12);
    let new_month = total_months.rem_euclid(12) + 1;
    let max_day = days_in_month(new_year, new_month)?;
    let new_day = day.min(max_day);
    let new_days = days_from_civil(new_year, new_month, new_day);
    new_days.checked_mul(86_400)?.checked_add(clock)
}

fn apply_relative_step(current: i64, count: i64, unit: RelativeUnit) -> Option<i64> {
    match unit {
        RelativeUnit::Seconds(scale) => current.checked_sub(count.checked_mul(scale)?),
        RelativeUnit::Months => subtract_months(current, count),
        RelativeUnit::Years => subtract_months(current, count.checked_mul(12)?),
    }
}

fn parse_relative_at(value: &str, now: i64) -> Option<i64> {
    let lower = value.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|ch: char| ch.is_ascii_whitespace() || ch == '.' || ch == ',')
        .filter(|part| !part.is_empty())
        .collect();
    match tokens.as_slice() {
        ["now"] => return Some(now),
        ["today"] => return now.div_euclid(86_400).checked_mul(86_400),
        ["yesterday"] => return now.checked_sub(86_400),
        ["last", unit] => {
            let unit = parse_relative_unit(unit)?;
            return apply_relative_step(now, 1, unit);
        }
        _ => {}
    }
    let prefix = if tokens.last() == Some(&"ago") {
        &tokens[..tokens.len() - 1]
    } else {
        tokens.as_slice()
    };
    if prefix.is_empty() {
        return None;
    }
    let mut current = now;
    let mut index = 0;
    let mut terms = 0usize;
    while index < prefix.len() {
        if prefix[index] == "and" {
            if terms == 0 || index + 1 >= prefix.len() {
                return None;
            }
            index += 1;
            continue;
        }
        let count = parse_ascii_int(prefix[index])?;
        let unit = parse_relative_unit(prefix.get(index + 1)?)?;
        current = apply_relative_step(current, count, unit)?;
        terms += 1;
        index += 2;
    }
    (terms > 0).then_some(current)
}

#[cfg(test)]
mod tests {
    use super::{history_date_at, parse_approxidate_at, parse_date};

    #[test]
    fn explicit_zones_follow_whole_or_fractional_seconds() {
        assert_eq!(
            parse_date("2024-02-29 23:59:59 +0545"),
            Some((1709230499, 345))
        );
        assert_eq!(
            parse_date("2024-02-29T23:59:59.999-03:30"),
            Some((1709263799, -210))
        );
        for invalid in [
            "2024-02-29T23:59:59.Z",
            "2024-02-29T23:59:59.1xZ",
            "2024-02-29T23:59:59.1",
        ] {
            assert_eq!(parse_date(invalid), None);
        }
    }

    #[test]
    fn parses_rfc2822_and_natural_relative_dates_deterministically() {
        // Mon, 14 Dec 2026 12:34:56 -0500 == 2026-12-14T17:34:56Z == 1797269696
        let anchor = 1_797_269_696_i64;
        assert_eq!(
            parse_date("Mon, 14 Dec 2026 12:34:56 -0500"),
            Some((anchor, -300))
        );
        assert_eq!(parse_approxidate_at("now", anchor), Some(anchor));
        assert_eq!(
            parse_approxidate_at("yesterday", anchor),
            Some(anchor - 86_400)
        );
        assert_eq!(
            parse_approxidate_at("today", anchor),
            Some(anchor.div_euclid(86_400) * 86_400)
        );
        assert_eq!(
            parse_approxidate_at("2 weeks ago", anchor),
            Some(anchor - 14 * 86_400)
        );
        assert_eq!(
            parse_approxidate_at("2.weeks.ago", anchor),
            Some(anchor - 14 * 86_400)
        );
        assert_eq!(
            parse_approxidate_at("1 hour 30 minutes ago", anchor),
            Some(anchor - 5_400)
        );
        assert_eq!(
            parse_approxidate_at("last week", anchor),
            Some(anchor - 7 * 86_400)
        );
        assert_eq!(
            parse_approxidate_at("last month", anchor),
            Some(anchor - 30 * 86_400)
        );
        assert_eq!(
            parse_approxidate_at("last year", anchor),
            Some(anchor - 365 * 86_400)
        );
        assert_eq!(history_date_at("2026/01/01", anchor), Some(1_767_225_600));
        assert_eq!(
            history_date_at("2026-01-01 01:02:03", anchor),
            Some(1_767_225_600 + 3723)
        );
    }
}
