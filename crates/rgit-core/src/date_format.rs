//! Locale-independent formatting of Git's stored timestamp and numeric offset.

use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{Error, log_show::Person};

/// A date presentation shared by `log --date`, pretty formats and ref formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Date<'a> {
    Default,
    Iso,
    Strict,
    Short,
    Unix,
    Raw,
    Rfc,
    Relative,
    Custom(&'a str),
}

impl<'a> Date<'a> {
    pub fn parse(value: Option<&'a str>) -> Result<Self, Error> {
        Ok(match value.unwrap_or("default") {
            "default" => Self::Default,
            "iso" | "iso8601" => Self::Iso,
            "iso-strict" | "iso8601-strict" => Self::Strict,
            "short" => Self::Short,
            "unix" => Self::Unix,
            "raw" => Self::Raw,
            "rfc" | "rfc2822" => Self::Rfc,
            "relative" => Self::Relative,
            value if value.starts_with("format:") => Self::Custom(&value[7..]),
            value => {
                return Err(Error::Other(
                    format!("unsupported date format '{value}'").into(),
                ));
            }
        })
    }

    pub fn render(self, person: &Person<'_>) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        self.render_at(person, now)
    }

    /// Deterministic date rendering relative to an explicit `now` timestamp.
    pub fn render_at(self, person: &Person<'_>, now: i64) -> String {
        let (seconds, hhmm) = person.display_zone().map_or((0, 0), |zone| {
            (person.seconds, zone.parse::<i32>().unwrap_or_default())
        });
        // The offset in seconds is a signed 32-bit quantity in Git.
        let offset = (hhmm / 100 * 60 + hhmm % 100).wrapping_mul(60);
        let stamp = seconds.saturating_add(i64::from(offset));
        let days = stamp.div_euclid(86400);
        let clock = stamp.rem_euclid(86400);
        let (year, month, day) = civil_date(days);
        let (hour, minute, second) = (clock / 3600, clock % 3600 / 60, clock % 60);
        let clock = format!("{hour:02}:{minute:02}:{second:02}");
        let weekday = (days + 4).rem_euclid(7) as usize;
        let month_index = (month - 1) as usize;
        let values = Calendar {
            days,
            year,
            month,
            day,
            hour,
            minute,
            second,
            weekday,
            month_index,
            zone: hhmm,
            clock: &clock,
            seconds,
        };
        match self {
            Self::Default => values.custom("%a %b %-d %T %Y %z"),
            Self::Iso => values.custom("%F %T %z"),
            Self::Strict if hhmm == 0 => format!("{year:04}-{month:02}-{day:02}T{clock}Z"),
            Self::Strict => format!(
                "{year:04}-{month:02}-{day:02}T{clock}{}{:02}:{:02}",
                if hhmm < 0 { '-' } else { '+' },
                hhmm.unsigned_abs() / 100,
                hhmm.unsigned_abs() % 100
            ),
            Self::Short => values.custom("%F"),
            Self::Unix => seconds.to_string(),
            Self::Raw => format!("{seconds} {hhmm:+05}"),
            Self::Rfc => values.custom("%a, %-d %b %Y %T %z"),
            Self::Relative => relative_at(seconds, now),
            Self::Custom(pattern) => values.custom(pattern),
        }
    }
}

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

struct Calendar<'a> {
    days: i64,
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
    weekday: usize,
    month_index: usize,
    zone: i32,
    clock: &'a str,
    seconds: i64,
}

impl Calendar<'_> {
    fn custom(&self, pattern: &str) -> String {
        let mut result = String::new();
        let mut chars = pattern.chars();
        while let Some(ch) = chars.next() {
            if ch != '%' {
                result.push(ch);
                continue;
            }
            let Some(mut directive) = chars.next() else {
                result.push('%');
                break;
            };
            let modifier = if matches!(directive, '-' | '_' | '0' | '^' | '#' | 'E' | 'O') {
                let modifier = directive;
                directive = chars.next().unwrap_or(directive);
                Some(modifier)
            } else {
                None
            };
            let start = result.len();
            self.directive(&mut result, directive);
            if let Some(modifier) = modifier {
                let value = &result[start..];
                let adjusted = match modifier {
                    '-' if value.len() > 1 => value.trim_start_matches([' ', '0']).to_owned(),
                    '_' => format!(
                        "{:>width$}",
                        value.trim_start_matches('0'),
                        width = value.len()
                    ),
                    '0' => value.replace(' ', "0"),
                    '^' | '#' => value.to_ascii_uppercase(),
                    _ => continue,
                };
                result.truncate(start);
                result.push_str(if adjusted.is_empty() { "0" } else { &adjusted });
            }
        }
        result
    }

    fn directive(&self, out: &mut String, directive: char) {
        let weekday = WEEKDAYS[self.weekday];
        let month = MONTHS[self.month_index];
        let hour = (self.hour + 11) % 12 + 1;
        let meridian = if self.hour < 12 { "AM" } else { "PM" };
        let (year, mon, day) = (self.year, self.month, self.day);
        let ordinal = self.days - days_from_civil(year, 1, 1);
        let iso_day = (self.weekday + 6) % 7 + 1;
        let thursday = self.days + 4 - iso_day as i64;
        let iso_year = civil_date(thursday).0;
        let iso_week = (thursday - days_from_civil(iso_year, 1, 1)) / 7 + 1;
        let result = match directive {
            'a' => out.write_str(&weekday[..3]),
            'A' => out.write_str(weekday),
            'b' | 'h' => out.write_str(&month[..3]),
            'B' => out.write_str(month),
            'c' => write!(
                out,
                "{} {} {day:2} {} {year:04}",
                &weekday[..3],
                &month[..3],
                self.clock
            ),
            'C' => write!(out, "{:02}", year.div_euclid(100)),
            'd' => write!(out, "{day:02}"),
            'D' | 'x' => write!(out, "{mon:02}/{day:02}/{:02}", year.rem_euclid(100)),
            'e' => write!(out, "{day:2}"),
            'F' => write!(out, "{year:04}-{mon:02}-{day:02}"),
            'g' => write!(out, "{:02}", iso_year.rem_euclid(100)),
            'G' => write!(out, "{iso_year:04}"),
            'H' => write!(out, "{:02}", self.hour),
            'I' => write!(out, "{hour:02}"),
            'j' => write!(out, "{:03}", ordinal + 1),
            'k' => write!(out, "{:2}", self.hour),
            'l' => write!(out, "{hour:2}"),
            'm' => write!(out, "{mon:02}"),
            'M' => write!(out, "{:02}", self.minute),
            'n' => out.write_char('\n'),
            'p' => out.write_str(meridian),
            'P' => out.write_str(if self.hour < 12 { "am" } else { "pm" }),
            'r' => write!(
                out,
                "{hour:02}:{:02}:{:02} {meridian}",
                self.minute, self.second
            ),
            'R' => write!(out, "{:02}:{:02}", self.hour, self.minute),
            's' => write!(out, "{}", self.seconds),
            'S' => write!(out, "{:02}", self.second),
            't' => out.write_char('\t'),
            'T' | 'X' => out.write_str(self.clock),
            'u' => write!(out, "{iso_day}"),
            'U' => write!(out, "{:02}", (ordinal + 7 - self.weekday as i64) / 7),
            'V' => write!(out, "{iso_week:02}"),
            'w' => write!(out, "{}", self.weekday),
            'W' => write!(out, "{:02}", (ordinal + 8 - iso_day as i64) / 7),
            'y' => write!(out, "{:02}", year.rem_euclid(100)),
            'Y' => write!(out, "{year:04}"),
            'z' => write!(out, "{:+05}", self.zone),
            'Z' => Ok(()),
            '%' => out.write_char('%'),
            other => write!(out, "%{other}"),
        };
        // Formatting into a String cannot fail.
        debug_assert!(result.is_ok());
    }
}

fn relative_at(seconds: i64, now: i64) -> String {
    let seconds = now.saturating_sub(seconds);
    if seconds < 0 {
        return "in the future".to_owned();
    }
    let unit = |count, name| format!("{count} {name}{} ago", if count == 1 { "" } else { "s" });
    if seconds < 90 {
        return unit(seconds, "second");
    }
    let minutes = (seconds + 30) / 60;
    if minutes < 90 {
        return unit(minutes, "minute");
    }
    let hours = (minutes + 30) / 60;
    if hours < 36 {
        return unit(hours, "hour");
    }
    let days = (hours + 12) / 24;
    if days < 14 {
        return unit(days, "day");
    }
    if days < 70 {
        return unit((days + 3) / 7, "week");
    }
    if days < 365 {
        return unit((days + 15) / 30, "month");
    }
    if days < 1825 {
        let months = (days * 12 + 182) / 365;
        let (years, months) = (months / 12, months % 12);
        if months > 0 {
            return format!(
                "{years} year{}, {}",
                if years == 1 { "" } else { "s" },
                unit(months, "month")
            );
        }
        return unit(years, "year");
    }
    unit((days + 182) / 365, "year")
}

fn civil_date(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let within = days.rem_euclid(146_097);
    let year = (within - within / 1460 + within / 36524 - within / 146096) / 365;
    let ordinal = within - (365 * year + year / 4 - year / 100);
    let march_month = (5 * ordinal + 2) / 153;
    let day = ordinal - (153 * march_month + 2) / 5 + 1;
    let month = (march_month + 2) % 12 + 1;
    (year + era * 400 + i64::from(month < 3), month, day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year = year.rem_euclid(400);
    let month = if month > 2 { month - 3 } else { month + 9 };
    era * 146_097 + 365 * year + year / 4 - year / 100 + (153 * month + 2) / 5 + day - 1 - 719_468
}
