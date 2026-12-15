//! `export-subst`: expand `$Format:<placeholders>$` with archived commit data.
//!
//! Placeholders follow the `git log --pretty=format:` spelling. Supported:
//! `%H %h %T %t %P %p`, author/committer `n e N E l L d D i I t s`, `%d %D`,
//! `%s %f %b %B %e`, `%n %% %m %x<hh>`, the `+`, `-` and space modifiers,
//! colors (expanded to nothing) and reflog selectors (empty in an archive).
//! Placeholders that would need unsupported machinery (relative or human
//! dates, signatures, layout, describe options, trailers) are refused; spellings that
//! are not placeholders stay literal.

use crate::{
    Error, ObjectId, Repository,
    log_show::{Abbreviations, Commit, Decorate, Person, commit_subject, split_message},
    mailmap::Mailmap,
};

const MARKER: &[u8] = b"$Format:";

pub(super) struct Substitution<'a> {
    repo: &'a Repository,
    id: ObjectId,
    data: Vec<u8>,
    abbreviations: Option<Abbreviations>,
    described: bool,
    decorations: Option<Vec<Vec<u8>>>,
    mailmap: Option<Mailmap>,
}

fn unsupported() -> Error {
    Error::UnsupportedCapability("export-subst placeholder")
}

impl<'a> Substitution<'a> {
    pub(super) fn new(repo: &'a Repository, id: ObjectId, data: Vec<u8>) -> Self {
        Self {
            repo,
            id,
            data,
            abbreviations: None,
            described: false,
            decorations: None,
            mailmap: None,
        }
    }

    /// Replace each `$Format:...$` with its expansion. The format text runs to
    /// the next `$`, across newlines; an unterminated marker stays verbatim.
    pub(super) fn expand(&mut self, input: &[u8]) -> Result<Vec<u8>, Error> {
        if find(input, MARKER).is_none() {
            return Ok(input.to_vec());
        }
        let data = std::mem::take(&mut self.data);
        let result = self.expand_with(input, &data);
        self.data = data;
        result
    }

    fn expand_with(&mut self, input: &[u8], data: &[u8]) -> Result<Vec<u8>, Error> {
        let commit = Commit::parse(data, self.repo.object_hash())?;
        let (headers, _) = split_message(data)?;
        let mut output = Vec::with_capacity(input.len());
        let mut rest = input;
        while let Some(start) = find(rest, MARKER) {
            let text = &rest[start + MARKER.len()..];
            let Some(end) = text.iter().position(|&byte| byte == b'$') else {
                break;
            };
            output.extend_from_slice(&rest[..start]);
            let expanded = self.format(&text[..end], &commit, headers)?;
            output.extend_from_slice(&expanded);
            rest = &text[end + 1..];
        }
        output.extend_from_slice(rest);
        Ok(output)
    }

    fn format(
        &mut self,
        mut text: &[u8],
        commit: &Commit<'_>,
        headers: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let mut output = Vec::new();
        while let Some(position) = text.iter().position(|&byte| byte == b'%') {
            output.extend_from_slice(&text[..position]);
            let after = &text[position + 1..];
            let (modifier, token) = match after.first() {
                Some(&byte @ (b'+' | b'-' | b' ')) => (Some(byte), &after[1..]),
                _ => (None, after),
            };
            let mut value = Vec::new();
            match self.placeholder(&mut value, token, commit, headers)? {
                Some(length) => {
                    match modifier {
                        Some(b'+') if !value.is_empty() => output.push(b'\n'),
                        Some(b' ') if !value.is_empty() => output.push(b' '),
                        Some(b'-') if value.is_empty() => {
                            while output.last() == Some(&b'\n') {
                                output.pop();
                            }
                        }
                        _ => {}
                    }
                    output.extend_from_slice(&value);
                    text = &token[length..];
                }
                None => {
                    output.push(b'%');
                    text = after;
                }
            }
        }
        output.extend_from_slice(text);
        Ok(output)
    }

    /// Expand one placeholder into `out`, returning the bytes it consumed, or
    /// `None` when `token` does not start a placeholder.
    fn placeholder(
        &mut self,
        out: &mut Vec<u8>,
        token: &[u8],
        commit: &Commit<'_>,
        headers: &[u8],
    ) -> Result<Option<usize>, Error> {
        Ok(Some(match token {
            [b'H', ..] => {
                out.extend_from_slice(self.id.to_string().as_bytes());
                1
            }
            [b'h', ..] => {
                let short = self.abbreviate(self.id)?;
                out.extend_from_slice(short.as_bytes());
                1
            }
            [b'T', ..] => {
                out.extend_from_slice(commit.tree.to_string().as_bytes());
                1
            }
            [b't', ..] => {
                let short = self.abbreviate(commit.tree)?;
                out.extend_from_slice(short.as_bytes());
                1
            }
            [token @ (b'P' | b'p'), ..] => {
                for (index, &parent) in commit.parents.iter().enumerate() {
                    if index > 0 {
                        out.push(b' ');
                    }
                    let name = if *token == b'p' {
                        self.abbreviate(parent)?
                    } else {
                        parent.to_string()
                    };
                    out.extend_from_slice(name.as_bytes());
                }
                1
            }
            [identity @ (b'a' | b'c'), field, ..] => {
                let person = if *identity == b'a' {
                    &commit.author
                } else {
                    &commit.committer
                };
                match field {
                    b'n' => out.extend_from_slice(person.name),
                    b'e' => out.extend_from_slice(person.email),
                    b'l' => out.extend_from_slice(local_part(person.email)),
                    b'N' | b'E' | b'L' => {
                        let mapped = self.mailmap()?.map_person(person);
                        out.extend_from_slice(match field {
                            b'N' => mapped.name,
                            b'E' => mapped.email,
                            _ => local_part(mapped.email),
                        });
                    }
                    b'd' | b'D' | b'i' | b'I' | b't' | b's' => {
                        out.extend_from_slice(date(person, *field).as_bytes());
                    }
                    b'r' | b'h' => return Err(unsupported()),
                    _ => return Ok(None),
                }
                2
            }
            [b'd' | b'D', ..] => {
                let wrapped = token[0] == b'd';
                let decorations = self.decorations()?;
                if !decorations.is_empty() {
                    if wrapped {
                        out.extend_from_slice(b" (");
                    }
                    out.extend_from_slice(&decorations.join(b", ".as_slice()));
                    if wrapped {
                        out.push(b')');
                    }
                }
                1
            }
            [b's', ..] => {
                out.extend_from_slice(&commit_subject(commit.message));
                1
            }
            [b'f', ..] => {
                out.extend_from_slice(&sanitized_subject(&commit_subject(commit.message)));
                1
            }
            [b'b', ..] => {
                out.extend_from_slice(body(commit.message));
                1
            }
            [b'B', ..] => {
                out.extend_from_slice(commit.message);
                1
            }
            [b'e', ..] => {
                out.extend_from_slice(header(headers, b"encoding").unwrap_or_default());
                1
            }
            [b'n', ..] => {
                out.push(b'\n');
                1
            }
            [b'%', ..] => {
                out.push(b'%');
                1
            }
            [b'm', ..] => {
                out.push(b'>');
                1
            }
            [b'x', high, low, ..] if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() => {
                out.push(hex_value(*high) * 16 + hex_value(*low));
                3
            }
            // Archive output is never colored.
            [b'C', b'(', rest @ ..] => match rest.iter().position(|&byte| byte == b')') {
                Some(end) => end + 3,
                None => return Ok(None),
            },
            [b'C', rest @ ..] => {
                match [b"red".as_slice(), b"green", b"blue", b"reset"]
                    .into_iter()
                    .find(|name| rest.starts_with(name))
                {
                    Some(name) => name.len() + 1,
                    None => return Ok(None),
                }
            }
            // No reflog walk runs while archiving.
            [b'g', b'd' | b'D' | b's' | b'n' | b'N' | b'e' | b'E', ..] => 2,
            [b'G', ..] | [b'w' | b'<' | b'>', b'(', ..] | [b'>', b'<' | b'>', b'(', ..] => {
                return Err(unsupported());
            }
            token if token.starts_with(b"(describe)") => {
                // Git permits one describe expansion across the whole archive.
                if self.described {
                    return Ok(None);
                }
                self.described = true;
                let revision = self.id.to_string();
                if let Some(description) = self.repo.try_describe(
                    Some(crate::BStr::new(revision.as_bytes())),
                    &Default::default(),
                )? {
                    out.extend_from_slice(&description);
                }
                b"(describe)".len()
            }
            [b'(', rest @ ..]
                if [b"describe".as_slice(), b"decorate", b"trailers"]
                    .iter()
                    .any(|name| {
                        rest.strip_prefix(*name)
                            .is_some_and(|tail| matches!(tail.first(), Some(b')' | b':')))
                    }) =>
            {
                return Err(unsupported());
            }
            _ => return Ok(None),
        }))
    }

    fn abbreviate(&mut self, id: ObjectId) -> Result<String, Error> {
        if self.abbreviations.is_none() {
            self.abbreviations = Some(self.repo.abbreviations(None)?);
        }
        match &mut self.abbreviations {
            Some(abbreviations) => abbreviations.abbreviate(id),
            None => Ok(id.to_string()),
        }
    }

    fn decorations(&mut self) -> Result<&[Vec<u8>], Error> {
        if self.decorations.is_none() {
            let mut all = self.repo.log_decorations(Decorate::Short)?;
            self.decorations = Some(all.remove(&self.id).unwrap_or_default());
        }
        Ok(self.decorations.as_deref().unwrap_or_default())
    }

    fn mailmap(&mut self) -> Result<&Mailmap, Error> {
        if self.mailmap.is_none() {
            let directory = self
                .repo
                .work_dir()
                .unwrap_or_else(|| self.repo.git_dir())
                .to_path_buf();
            self.mailmap = Some(Mailmap::from_config(
                self.repo,
                &directory,
                &[],
                Some(true),
                None,
            )?);
        }
        Ok(self.mailmap.get_or_insert_with(Mailmap::default))
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn hex_value(byte: u8) -> u8 {
    if byte.is_ascii_digit() {
        byte - b'0'
    } else {
        byte.to_ascii_lowercase() - b'a' + 10
    }
}

fn local_part(email: &[u8]) -> &[u8] {
    email
        .iter()
        .position(|&byte| byte == b'@')
        .map_or(email, |at| &email[..at])
}

fn header<'h>(headers: &'h [u8], name: &[u8]) -> Option<&'h [u8]> {
    headers.split(|&byte| byte == b'\n').find_map(|line| {
        line.strip_prefix(name)
            .and_then(|rest| rest.strip_prefix(b" "))
    })
}

/// The message after the subject paragraph and the blank lines that follow it.
fn body(mut message: &[u8]) -> &[u8] {
    let mut in_subject = false;
    while !message.is_empty() {
        let end = message
            .iter()
            .position(|&byte| byte == b'\n')
            .unwrap_or(message.len());
        let blank = message[..end].trim_ascii().is_empty();
        if blank && in_subject {
            break;
        }
        in_subject |= !blank;
        message = message.get(end + 1..).unwrap_or_default();
    }
    while let Some(end) = message.iter().position(|&byte| byte == b'\n') {
        if !message[..end].trim_ascii().is_empty() {
            break;
        }
        message = &message[end + 1..];
    }
    message
}

/// `%f`: the subject reduced to a file-name-safe spelling.
fn sanitized_subject(subject: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    let mut separator = false;
    for &byte in subject {
        if byte.is_ascii_alphanumeric() || b"._".contains(&byte) {
            if separator && !result.is_empty() && !result.ends_with(b"-") {
                result.push(b'-');
            }
            if byte != b'.' || !result.ends_with(b".") {
                result.push(byte);
            }
            separator = false;
        } else {
            separator = true;
        }
    }
    while result.last() == Some(&b'.') {
        result.pop();
    }
    if result.last() == Some(&b'-') {
        result.pop();
    }
    result
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Render a stored timestamp in its own offset: `d` default, `D` RFC 2822,
/// `i` ISO-like, `I` strict ISO 8601, `t` Unix seconds, `s` short date.
fn date(person: &Person<'_>, mode: u8) -> String {
    if mode == b't' {
        return person.seconds.to_string();
    }
    let zone = person.zone;
    let digits = zone.get(1..).and_then(|digits| digits.parse::<i64>().ok());
    let offset = digits.map_or(0, |value| {
        (value / 100 * 60 + value % 100) * if zone.starts_with('-') { -60 } else { 60 }
    });
    let stamp = person.seconds.saturating_add(offset);
    let days = stamp.div_euclid(86_400);
    let clock = stamp.rem_euclid(86_400);
    let (year, month, day) = civil_date(days);
    let (hour, minute, second) = (clock / 3600, clock % 3600 / 60, clock % 60);
    let weekday = WEEKDAYS[(days + 4).rem_euclid(7) as usize];
    let month_name = MONTHS[(month - 1).clamp(0, 11) as usize];
    match mode {
        b'D' => format!(
            "{weekday}, {day} {month_name} {year:04} {hour:02}:{minute:02}:{second:02} {zone}"
        ),
        b'i' => {
            format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} {zone}")
        }
        b'I' if offset == 0 => {
            format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
        }
        b'I' => format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{}:{}",
            zone.get(..3).unwrap_or("+00"),
            zone.get(3..).unwrap_or("00")
        ),
        b's' => format!("{year:04}-{month:02}-{day:02}"),
        _ => format!(
            "{weekday} {month_name} {day} {hour:02}:{minute:02}:{second:02} {year:04} {zone}"
        ),
    }
}

/// Proleptic Gregorian (year, month, day) for days since 1970-01-01.
fn civil_date(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let within = days.rem_euclid(146_097);
    let year = (within - within / 1460 + within / 36524 - within / 146_096) / 365;
    let ordinal = within - (365 * year + year / 4 - year / 100);
    let march_month = (5 * ordinal + 2) / 153;
    let day = ordinal - (153 * march_month + 2) / 5 + 1;
    let month = (march_month + 2) % 12 + 1;
    (year + era * 400 + i64::from(month < 3), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(seconds: i64, zone: &str) -> Person<'_> {
        Person {
            raw: b"",
            name: b"A",
            email: b"a@x",
            seconds,
            zone,
        }
    }

    #[test]
    fn dates_render_in_the_stored_offset() {
        let author = person(1_700_000_000, "+0100");
        assert_eq!(date(&author, b'd'), "Tue Nov 14 23:13:20 2023 +0100");
        assert_eq!(date(&author, b'D'), "Tue, 14 Nov 2023 23:13:20 +0100");
        assert_eq!(date(&author, b'i'), "2023-11-14 23:13:20 +0100");
        assert_eq!(date(&author, b'I'), "2023-11-14T23:13:20+01:00");
        assert_eq!(date(&author, b's'), "2023-11-14");
        assert_eq!(date(&author, b't'), "1700000000");
        let committer = person(1_700_000_100, "-0230");
        assert_eq!(date(&committer, b'd'), "Tue Nov 14 19:45:00 2023 -0230");
        assert_eq!(
            date(&person(0, "+0000"), b'd'),
            "Thu Jan 1 00:00:00 1970 +0000"
        );
        assert_eq!(
            date(&person(1_700_000_000, "+0000"), b'I'),
            "2023-11-14T22:13:20Z"
        );
        assert_eq!(date(&person(951_782_400, "+0000"), b's'), "2000-02-29");
    }

    #[test]
    fn message_parts_follow_pretty_format_rules() {
        assert_eq!(body(b"subject\n\nbody 1\nbody 2\n"), b"body 1\nbody 2\n");
        assert_eq!(body(b"second\n"), b"");
        assert_eq!(body(b"a\nb\n\n\nc\n"), b"c\n");
        assert_eq!(sanitized_subject(b"Fix: the  thing..."), b"Fix-the-thing");
        assert_eq!(
            sanitized_subject(b"Subj: with/odd.. chars!!"),
            b"Subj-with-odd.-chars"
        );
        assert_eq!(local_part(b"a.u@x.org"), b"a.u");
        assert_eq!(local_part(b"nobody"), b"nobody");
        assert_eq!(
            header(b"tree x\nencoding ISO-8859-1\n", b"encoding"),
            Some(b"ISO-8859-1".as_slice())
        );
    }
}
