/// Accept Git's internal `[@]<seconds> <±hhmm>` and ISO 8601
/// `YYYY-MM-DD[T ]HH:MM:SS[.fraction]` with `Z`, `±HH:MM` or `±HHMM`.
pub fn parse_date(date: &str) -> Option<(i64, i32)> {
    let date = date.trim();
    let offset = |zone: &str| -> Option<i32> {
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
        (minutes < 60).then_some(sign * (hours * 60 + minutes))
    };
    let internal = date.strip_prefix('@').unwrap_or(date);
    if let Some((seconds, zone)) = internal.split_once(' ')
        && !seconds.is_empty()
        && seconds.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(seconds) = seconds.parse::<i64>()
    {
        return Some((seconds, offset(zone)?));
    }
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
    if separators != [b'-', b'-', b':', b':']
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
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
    let zone = offset(suffix.trim_start())?;
    // Days since the Unix epoch for a proleptic Gregorian date.
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let day_of_year = (153 * m + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let local = days * 86_400 + hour * 3600 + minute * 60 + second;
    Some((local - i64::from(zone) * 60, zone))
}

pub fn history_date(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Ok(seconds) = value.strip_prefix('@').unwrap_or(value).parse() {
        return Some(seconds);
    }
    iso_seconds(value)
}

fn iso_seconds(value: &str) -> Option<i64> {
    if value
        .as_bytes()
        .get(0..10)
        .is_some_and(|part| part[4] == b'-' && part[7] == b'-')
    {
        let (year, month, day) = (
            value.get(..4)?.parse::<u32>().ok()?,
            value.get(5..7)?.parse::<usize>().ok()?,
            value.get(8..10)?.parse::<u32>().ok()?,
        );
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = [
            31,
            28 + u32::from(leap),
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        if day == 0 || day > *days.get(month.checked_sub(1)?)? {
            return None;
        }
        if value.len() == 10 {
            return parse_date(&format!("{value}T00:00:00Z")).map(|(seconds, _)| seconds);
        }
        let (clock, mut zone) = if value.as_bytes().get(16) == Some(&b':') {
            (value.get(..19)?, value.get(19..)?)
        } else {
            (value.get(..16)?, value.get(16..)?)
        };
        if let Some(fraction) = zone.strip_prefix('.') {
            let end = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if end == 0 {
                return None;
            }
            zone = &fraction[end..];
        }
        let zone = if zone.is_empty() { "Z" } else { zone };
        let suffix = if clock.len() == 16 { ":00" } else { "" };
        parse_date(&format!("{clock}{suffix}{zone}")).map(|(seconds, _)| seconds)
    } else if value.starts_with('@') {
        parse_date(value).map(|(seconds, _)| seconds)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::parse_date;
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
}
