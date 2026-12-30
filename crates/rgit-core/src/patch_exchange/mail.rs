//! In-process parsing of Git's single-part patch mail.

use base64::{Engine, engine::general_purpose::STANDARD};
use bstr::ByteSlice;

use crate::{Error, inspection::store_corrupt, plumbing::split_once, write::Signature};

pub(crate) struct Mail {
    pub(crate) flowed: bool,
    pub(crate) author: Signature,
    pub(crate) message: Vec<u8>,
    pub(crate) files: Vec<super::FilePatch>,
    /// The `Message-ID` header without surrounding whitespace.
    pub(crate) message_id: Option<Vec<u8>>,
}

/// Mailbox splitting and message extraction choices (`git am` flags).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MailOptions {
    /// Keep a carriage return before each line feed (`--keep-cr`).
    pub keep_cr: bool,
    /// Drop the message body up to and including a scissors line.
    pub scissors: bool,
}

/// The RFC 2047 context of a header value: an address phrase must also
/// encode punctuation, while a subject keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderKind {
    Subject,
    Address,
}

/// Encode a header value as Git's patch mail does. Plain ASCII stays as is
/// (an address phrase with specials is quoted). Other text becomes UTF-8
/// `Q` encoded words, folded so no line exceeds 76 columns, counting from
/// `column` on the first line.
pub fn encode_header(bytes: &[u8], kind: HeaderKind, column: usize) -> Result<Vec<u8>, Error> {
    if bytes.iter().any(|&b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(invalid());
    }
    if bytes.is_ascii() && !bytes.windows(2).any(|pair| pair == b"=?") {
        if kind == HeaderKind::Address && bytes.iter().any(|byte| b"()<>[]:;@\\,.\"".contains(byte))
        {
            let mut quoted = vec![b'"'];
            for &byte in bytes {
                if matches!(byte, b'"' | b'\\') {
                    quoted.push(b'\\');
                }
                quoted.push(byte);
            }
            quoted.push(b'"');
            return Ok(quoted);
        }
        return Ok(bytes.to_vec());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    const START: &[u8] = b"=?UTF-8?q?";
    let mut output = START.to_vec();
    let mut line = column + START.len();
    let special = |byte: u8| {
        !(0x20..0x7f).contains(&byte)
            || b"=?_ ".contains(&byte)
            || (kind == HeaderKind::Address
                && !(byte.is_ascii_alphanumeric() || b"!*+-/".contains(&byte)))
    };
    let mut buffer = [0u8; 4];
    for character in text.chars() {
        let mut chunk = Vec::new();
        for &byte in character.encode_utf8(&mut buffer).as_bytes() {
            if special(byte) {
                chunk.extend_from_slice(format!("={byte:02X}").as_bytes());
            } else {
                chunk.push(byte);
            }
        }
        if line + chunk.len() + 2 > 76 {
            output.extend_from_slice(b"?=\n ");
            output.extend_from_slice(START);
            line = 1 + START.len();
        }
        output.extend_from_slice(&chunk);
        line += chunk.len();
    }
    output.extend_from_slice(b"?=");
    Ok(output)
}

/// Encode a subject that starts right after `Subject: `.
pub fn mail_header(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    encode_header(bytes, HeaderKind::Subject, b"Subject: ".len())
}

pub(crate) fn read_mbox_with(input: &[u8], options: MailOptions) -> Result<Vec<Mail>, Error> {
    if input.len() > super::PATCH_LIMIT || input.contains(&0) {
        return Err(invalid());
    }
    split_mailbox(input, options.keep_cr, true)?
        .iter()
        .map(|raw| {
            let info = mail_info(raw, options.scissors)?;
            // Unlike mailinfo, am needs a dated author for the commit.
            if info.date.is_empty() {
                return Err(invalid());
            }
            let mut message = info.subject;
            if !info.body.is_empty() {
                message.extend_from_slice(b"\n\n");
                for line in info.body.split_inclusive(|&byte| byte == b'\n') {
                    message.extend_from_slice(
                        line.strip_prefix(b">")
                            .filter(|rest| rest.trim_start_with(|c| c == '>').starts_with(b"From "))
                            .unwrap_or(line),
                    );
                }
            }
            message.push(b'\n');
            let files = if info.diff_start < info.patch.len() {
                super::parse(&info.patch[info.diff_start..], 1, false)?
            } else {
                Vec::new()
            };
            Ok(Mail {
                flowed: info.flowed,
                author: info.author,
                message: stripspace(&message),
                files,
                message_id: info.message_id,
            })
        })
        .collect()
}

fn envelope(line: &[u8]) -> bool {
    let Some(rest) = line.strip_prefix(b"From ") else {
        return false;
    };
    // Require a ctime-style date. A body line mentioning a time alone
    // (e.g. "From noon to 12:30:00 ...") is not a record boundary.
    let mut words = rest
        .split(|b| b.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let Some(year) = words.next_back() else {
        return false;
    };
    if year.len() != 4 || !year.iter().all(u8::is_ascii_digit) {
        return false;
    }
    words.skip(4).any(|field| {
        matches!(field.len(), 5 | 8)
            && field.iter().enumerate().all(|(i, c)| {
                if i == 2 || i == 5 {
                    *c == b':'
                } else {
                    c.is_ascii_digit()
                }
            })
    })
}

/// Split mbox records without decoding transfer encodings. Retain the envelope.
pub fn split_mailbox(input: &[u8], keep_cr: bool, bare: bool) -> Result<Vec<Vec<u8>>, Error> {
    if input.is_empty() || input.len() > super::PATCH_LIMIT {
        return Err(invalid());
    }
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in input.split_inclusive(|&b| b == b'\n') {
        if envelope(line) {
            if starts.len() >= 10_000 {
                return Err(invalid());
            }
            starts.push(offset);
        } else if offset == 0 {
            if !bare {
                return Err(invalid());
            }
            starts.push(0);
        }
        offset += line.len();
    }
    starts.push(offset);
    Ok(starts
        .windows(2)
        .map(|range| {
            let bytes = &input[range[0]..range[1]];
            if keep_cr {
                bytes.to_vec()
            } else {
                strip_cr(bytes)
            }
        })
        .collect())
}

fn strip_cr(input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    for line in input.split_inclusive(|&byte| byte == b'\n') {
        match line.strip_suffix(b"\r\n") {
            Some(body) => {
                output.extend_from_slice(body);
                output.push(b'\n');
            }
            None => output.extend_from_slice(line),
        }
    }
    output
}

/// A scissors line: a run of dashes with at least one `>8`, `8<`, `>%` or
/// `%<` mark that spans at least eight columns, whose blank gaps are short
/// next to the perforation. Text around the run is a comment.
pub(crate) fn is_scissors(line: &[u8]) -> bool {
    let line = line.trim_ascii();
    let (mut marks, mut perforation) = (0usize, 0usize);
    let (mut gap, mut widest) = (0usize, 0usize);
    let (mut start, mut end) = (None, 0usize);
    let mut index = 0;
    while index < line.len() {
        let width = if matches!(
            line.get(index..index + 2),
            Some(b">8" | b"8<" | b">%" | b"%<")
        ) {
            marks += 1;
            2
        } else if line[index] == b'-' {
            1
        } else {
            if line[index].is_ascii_whitespace() {
                gap += usize::from(start.is_some());
            } else {
                gap = 0;
            }
            index += 1;
            continue;
        };
        perforation += width;
        start.get_or_insert(index);
        widest = widest.max(gap);
        gap = 0;
        index += width;
        end = index;
    }
    marks > 0 && start.is_some_and(|start| end - start >= 8) && widest * 2 < perforation
}

/// Git's `stripspace`: trim trailing whitespace, collapse blank-line runs,
/// drop leading and trailing blank lines and end with one newline.
pub(crate) fn stripspace(message: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(message.len() + 1);
    let mut blank = false;
    for line in message.split(|&byte| byte == b'\n') {
        let line = line.trim_ascii_end();
        if line.is_empty() {
            blank = !output.is_empty();
            continue;
        }
        if blank {
            output.push(b'\n');
            blank = false;
        }
        output.extend_from_slice(line);
        output.push(b'\n');
    }
    output
}

/// Decoded single-part patch mail, before parsing the diff or cleaning the log.
pub struct MailInfo {
    pub flowed: bool,
    pub author: Signature,
    pub subject: Vec<u8>,
    pub date: Vec<u8>,
    pub body: Vec<u8>,
    pub patch: Vec<u8>,
    diff_start: usize,
    message_id: Option<Vec<u8>>,
}

// Flowing applies after transfer decoding, including the patch itself.
// An extra leading space protects a literal diff context prefix in transit.
fn flowed_body(body: Vec<u8>, content_type: &[u8]) -> (Vec<u8>, bool) {
    let mut flowed = false;
    let mut delsp = false;
    for parameter in content_type.split(|&b| b == b';').skip(1) {
        let Some((key, value)) = split_once(parameter, b'=') else {
            continue;
        };
        let value = value.trim_ascii();
        let value = value
            .strip_prefix(b"\"")
            .and_then(|v| v.strip_suffix(b"\""))
            .unwrap_or(value);
        if key.trim_ascii().eq_ignore_ascii_case(b"format") {
            flowed = value.eq_ignore_ascii_case(b"flowed");
        } else if key.trim_ascii().eq_ignore_ascii_case(b"delsp") {
            delsp = value.eq_ignore_ascii_case(b"yes");
        }
    }
    if !flowed {
        return (body, false);
    }
    let mut out = Vec::with_capacity(body.len());
    for line in body.split_inclusive(|&b| b == b'\n') {
        let line = line.strip_prefix(b" ").unwrap_or(line);
        if let Some(text) = line.strip_suffix(b" \n")
            && text != b"--"
        {
            out.extend_from_slice(text);
            if !delsp {
                out.push(b' ');
            }
        } else {
            out.extend_from_slice(line);
        }
    }
    (out, true)
}

pub fn mail_info(raw: &[u8], scissors: bool) -> Result<MailInfo, Error> {
    if raw.len() > super::PATCH_LIMIT || raw.contains(&0) {
        return Err(invalid());
    }
    let raw = match split_once(raw, b'\n') {
        Some((first, rest)) if envelope(first) => rest,
        _ => raw,
    };
    let mut headers = Vec::<(&[u8], Vec<u8>)>::new();
    let mut offset = 0;
    let mut ended = false;
    for line in raw.split_inclusive(|&byte| byte == b'\n') {
        offset += line.len();
        let line = line.trim_end_with(|b| matches!(b, '\r' | '\n'));
        if line.is_empty() {
            ended = true;
            break;
        }
        if line.starts_with(b" ") || line.starts_with(b"\t") {
            let (_, value) = headers.last_mut().ok_or_else(invalid)?;
            value.push(b' ');
            value.extend_from_slice(line.trim_ascii());
        } else {
            let (key, value) = split_once(line, b':').ok_or_else(invalid)?;
            headers.push((key, value.trim_ascii().to_vec()));
        }
        if offset > 64 * 1024 {
            return Err(invalid());
        }
    }
    if !ended {
        return Err(invalid());
    }
    let header = |key: &[u8]| {
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_slice())
    };
    if header(b"Content-Type")
        .is_some_and(|value| !value.to_ascii_lowercase().starts_with(b"text/plain"))
    {
        return Err(Error::UnsupportedCapability(
            "multipart or non-text patch mail",
        ));
    }
    let body = match header(b"Content-Transfer-Encoding")
        .map(<[u8]>::to_ascii_lowercase)
        .as_deref()
    {
        None | Some(b"8bit" | b"7bit" | b"binary") => raw[offset..].to_vec(),
        Some(b"quoted-printable") => quoted_printable(&raw[offset..], false)?,
        Some(b"base64") => decode_base64(
            &raw[offset..]
                .iter()
                .copied()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect::<Vec<_>>(),
        )?,
        Some(_) => return Err(Error::UnsupportedCapability("patch mail transfer encoding")),
    };
    let (body, flowed) = flowed_body(body, header(b"Content-Type").unwrap_or_default());
    let mut date = header(b"Date").unwrap_or_default().to_vec();
    let (seconds, offset_minutes) = header(b"Date")
        .map(rfc_date)
        .transpose()?
        .unwrap_or_default();
    let sender = decode_header(header(b"From").ok_or_else(invalid)?)?;
    let open = sender
        .iter()
        .rposition(|&b| b == b'<')
        .ok_or_else(invalid)?;
    let close = sender
        .iter()
        .rposition(|&b| b == b'>')
        .filter(|&index| index > open)
        .ok_or_else(invalid)?;
    let name = unquote_phrase(sender[..open].trim_ascii());
    let mut author = Signature {
        name,
        email: sender[open + 1..close].to_vec(),
        seconds,
        offset_minutes,
    };
    let decoded = decode_header(header(b"Subject").ok_or_else(invalid)?)?;
    let mut subject = strip_subject(&decoded).to_vec();
    let message_id = header(b"Message-ID")
        .map(|value| value.trim_ascii().to_vec())
        .filter(|value| !value.is_empty());
    let mut start = 0;
    let mut separator = None;
    let mut diff_start = None;
    for line in body.split_inclusive(|&byte| byte == b'\n') {
        if line.starts_with(b"diff --git ") {
            diff_start = Some(start);
            break;
        }
        if line == b"---\n" {
            separator = Some(start);
        }
        start += line.len();
    }
    // A mail without a diff is an empty patch; `am --empty` decides.
    let start = diff_start.unwrap_or(body.len());
    let mut text = &body[..separator.unwrap_or(start)];
    if scissors {
        let mut offset = 0;
        let mut cut = None;
        for line in text.split_inclusive(|&byte| byte == b'\n') {
            offset += line.len();
            if is_scissors(line) {
                cut = Some(offset);
            }
        }
        if let Some(cut) = cut {
            text = &text[cut..];
        }
    }
    text = in_body_headers(text, &mut subject, &mut author, &mut date)?;
    let patch_start = separator.unwrap_or(start);
    Ok(MailInfo {
        flowed,
        author,
        subject,
        date,
        body: text.to_vec(),
        patch: body[patch_start..].to_vec(),
        diff_start: start - patch_start,
        message_id,
    })
}

fn strip_subject(decoded: &[u8]) -> &[u8] {
    let mut subject = decoded.trim_ascii();
    while subject.starts_with(b"[") {
        let Some(end) = subject.find_byte(b']') else {
            break;
        };
        subject = subject[end + 1..].trim_ascii_start();
    }
    subject
}

/// Apply `From:`, `Subject:` and `Date:` lines at the start of the body, as
/// Git's mailinfo does, and return the remaining body.
fn in_body_headers<'a>(
    mut text: &'a [u8],
    subject: &mut Vec<u8>,
    author: &mut Signature,
    date: &mut Vec<u8>,
) -> Result<&'a [u8], Error> {
    while let Some(rest) = text.strip_prefix(b"\n") {
        text = rest;
    }
    let mut seen = false;
    loop {
        let end = text
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(text.len(), |index| index + 1);
        let line = text[..end].trim_ascii_end();
        if let Some(value) = line.strip_prefix(b"Subject:") {
            *subject = strip_subject(&decode_header(value.trim_ascii())?).to_vec();
        } else if let Some(value) = line.strip_prefix(b"From:") {
            let sender = decode_header(value.trim_ascii())?;
            let open = sender
                .iter()
                .rposition(|&b| b == b'<')
                .ok_or_else(invalid)?;
            let close = sender
                .iter()
                .rposition(|&b| b == b'>')
                .filter(|&index| index > open)
                .ok_or_else(invalid)?;
            author.name = unquote_phrase(sender[..open].trim_ascii());
            author.email = sender[open + 1..close].to_vec();
        } else if let Some(value) = line.strip_prefix(b"Date:") {
            *date = value.trim_ascii().to_vec();
            (author.seconds, author.offset_minutes) = rfc_date(date)?;
        } else {
            break;
        }
        seen = true;
        text = &text[end..];
    }
    if seen && let Some(rest) = text.strip_prefix(b"\n") {
        text = rest;
    }
    Ok(text)
}

fn unquote_phrase(name: &[u8]) -> Vec<u8> {
    let Some(inner) = name.strip_prefix(b"\"").and_then(|n| n.strip_suffix(b"\"")) else {
        return name.to_vec();
    };
    let mut out = Vec::with_capacity(inner.len());
    let mut iter = inner.iter();
    while let Some(&byte) = iter.next() {
        if byte == b'\\'
            && let Some(&escaped) = iter.next()
        {
            out.push(escaped);
        } else {
            out.push(byte);
        }
    }
    out
}

fn decode_base64(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    STANDARD.decode(bytes).map_err(|_| invalid())
}

fn decode_header(mut rest: &[u8]) -> Result<Vec<u8>, Error> {
    let mut result = Vec::new();
    let mut previous_encoded = false;
    while let Some(begin) = rest.find(b"=?") {
        let plain = &rest[..begin];
        if !previous_encoded || !plain.trim_ascii().is_empty() {
            result.extend_from_slice(plain);
        }
        let (charset, tail) = split_once(&rest[begin + 2..], b'?').ok_or_else(invalid)?;
        let (encoding, tail) = split_once(tail, b'?').ok_or_else(invalid)?;
        let end = tail.find(b"?=").ok_or_else(invalid)?;
        if !charset.eq_ignore_ascii_case(b"UTF-8") && !charset.eq_ignore_ascii_case(b"US-ASCII") {
            return Err(Error::UnsupportedCapability("patch mail header charset"));
        }
        match encoding.to_ascii_lowercase().as_slice() {
            b"q" => result.extend_from_slice(&quoted_printable(&tail[..end], true)?),
            b"b" => result.extend_from_slice(&decode_base64(&tail[..end])?),
            _ => return Err(invalid()),
        }
        rest = &tail[end + 2..];
        previous_encoded = true;
    }
    result.extend_from_slice(rest);
    Ok(result)
}

fn quoted_printable(mut input: &[u8], header: bool) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    while let Some((&byte, rest)) = input.split_first() {
        input = rest;
        match byte {
            b'_' if header => out.push(b' '),
            b'=' => {
                if let Some(rest) = input
                    .strip_prefix(b"\r\n")
                    .or_else(|| input.strip_prefix(b"\n"))
                {
                    input = rest;
                } else {
                    let (hex, rest) = input.split_at_checked(2).ok_or_else(invalid)?;
                    out.push(
                        u8::from_str_radix(std::str::from_utf8(hex).map_err(|_| invalid())?, 16)
                            .map_err(|_| invalid())?,
                    );
                    input = rest;
                }
            }
            byte => out.push(byte),
        }
    }
    Ok(out)
}

fn rfc_date(bytes: &[u8]) -> Result<(i64, i32), Error> {
    let bytes = bytes
        .iter()
        .position(|&b| b == b',')
        .map_or(bytes, |i| &bytes[i + 1..]);
    let parts = bytes
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>();
    let [day, month, year, time, zone] = parts.as_slice() else {
        return Err(invalid());
    };
    let num = |bytes: &[u8]| {
        std::str::from_utf8(bytes)
            .map_err(|_| invalid())?
            .parse::<i64>()
            .map_err(|_| invalid())
    };
    let year = num(year)?;
    let month = [
        b"Jan", b"Feb", b"Mar", b"Apr", b"May", b"Jun", b"Jul", b"Aug", b"Sep", b"Oct", b"Nov",
        b"Dec",
    ]
    .iter()
    .position(|m| m.eq_ignore_ascii_case(month))
    .ok_or_else(invalid)? as i64
        + 1;
    let day = num(day)?;
    let time = time
        .split(|&b| b == b':')
        .map(num)
        .collect::<Result<Vec<_>, _>>()?;
    let [hour, minute, second] = time.as_slice() else {
        return Err(invalid());
    };
    let [sign @ (b'+' | b'-'), zone @ ..] = zone else {
        return Err(invalid());
    };
    if !(1..=9999).contains(&year)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(hour)
        || !(0..=59).contains(minute)
        || !(0..=60).contains(second)
        || zone.len() != 4
        || !zone.iter().all(u8::is_ascii_digit)
    {
        return Err(invalid());
    }
    let zone = num(zone)?;
    if zone % 100 > 59 || zone / 100 > 23 {
        return Err(invalid());
    }
    let offset = (zone / 100 * 60 + zone % 100) * if *sign == b'-' { -1 } else { 1 };
    let year = year - i64::from(month <= 2);
    let march_month = if month <= 2 { month + 9 } else { month - 3 };
    let era = year.div_euclid(400);
    let within = year.rem_euclid(400);
    let days = era * 146_097 + within * 365 + within / 4 - within / 100
        + (153 * march_month + 2) / 5
        + day
        - 1
        - 719_468;
    Ok((
        days * 86400 + hour * 3600 + minute * 60 + second - offset * 60,
        offset as i32,
    ))
}

fn invalid() -> Error {
    store_corrupt("Malformed patch mail")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scissors_lines_match_git_mailinfo_observations() {
        for (line, expected) in [
            ("-- >8 --", true),
            ("->8-", false),
            ("-->8--", false),
            ("--->8", false),
            (" -- 8< -- ", true),
            (">8", false),
            ("-- >8 -- cut here -- >8 --", true),
            ("- - >8 - -", true),
            ("--------", false),
            ("-- >% --", true),
            ("abc -- >8 -- def", true),
            ("--    >8    --", false),
            ("--   >8   --", false),
            ("abcdefghijklmnop -- >8 --", true),
            ("-- >8 --   tail   text", true),
        ] {
            assert_eq!(is_scissors(line.as_bytes()), expected, "{line:?}");
        }
    }

    #[test]
    fn stripspace_trims_and_collapses() {
        assert_eq!(
            stripspace(b"\n\nsubject  \n\n\n\nbody\t\n\n"),
            b"subject\n\nbody\n"
        );
        assert_eq!(stripspace(b""), b"");
    }

    #[test]
    fn mbox_header_folding_and_encoding_matrix() -> Result<(), Error> {
        let separator =
            |oid: &[u8]| [b"From ".as_slice(), oid, b" Mon Sep 17 00:00:00 2001\n"].concat();
        let prefix = b"From: Test <test@example.invalid>\nDate: Thu, 1 Jan 2026 00:00:00 +0000\nSubject: [PATCH] ";
        let patch =
            b"\n\ndiff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n";
        for width in [40, 64] {
            let envelope = separator(&vec![b'1'; width]);
            for (subject, expected) in [
                (b"plain".as_slice(), Some(b"plain\n".as_slice())),
                (b"plain\n continued", Some(b"plain continued\n")),
                (
                    b"=?UTF-8?Q?first_word?=\n\t=?US-ASCII?B?IHNlY29uZA==?=",
                    Some(b"first word second\n"),
                ),
                (b"=?UTF-8?Q?bad=ZZ?=", None),
                (b"=?UTF-8?B?bad!base64?=", None),
                (b"=?UTF-8?X?unknown?=", None),
                (b"=?ISO-8859-1?Q?unsupported?=", None),
            ] {
                let input = [envelope.as_slice(), prefix, subject, patch].concat();
                let parsed = read_mbox_with(&input, MailOptions::default());
                if let Some(expected) = expected {
                    let mails = parsed?;
                    assert_eq!(mails.len(), 1);
                    assert_eq!(mails[0].message, expected);
                    assert_eq!(mails[0].files[0].edit(b"old\n", b"file")?, b"new\n");
                } else {
                    assert!(parsed.is_err(), "{subject:?}");
                }
            }
        }
        Ok(())
    }
}
