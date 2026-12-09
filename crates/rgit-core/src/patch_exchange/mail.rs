//! In-process parsing of Git's single-part patch mail.

use base64::{Engine, engine::general_purpose::STANDARD};
use bstr::ByteSlice;

use crate::{Error, inspection::store_corrupt, plumbing::split_once, write::Signature};

pub(crate) struct Mail {
    pub(crate) author: Signature,
    pub(crate) message: Vec<u8>,
    pub(crate) files: Vec<super::FilePatch>,
}

pub fn mail_header(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    if bytes.iter().any(|&b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(invalid());
    }
    if bytes.is_ascii() && !bytes.windows(2).any(|pair| pair == b"=?") {
        return Ok(bytes.to_vec());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let mut output = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(42);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        if !output.is_empty() {
            output.extend_from_slice(b"\n ");
        }
        output.extend_from_slice(
            format!("=?UTF-8?B?{}?=", STANDARD.encode(&rest.as_bytes()[..end])).as_bytes(),
        );
        rest = &rest[end..];
    }
    Ok(output)
}

pub(crate) fn read_mbox(input: &[u8]) -> Result<Vec<Mail>, Error> {
    if input.len() > super::PATCH_LIMIT || input.contains(&0) {
        return Err(invalid());
    }
    let mut mail = Vec::new();
    let mut position = 0;
    let mut begin = 0;
    for line in input.split_inclusive(|&byte| byte == b'\n') {
        if line
            .strip_prefix(b"From ")
            .and_then(|rest| split_once(rest, b' '))
            .is_some_and(|(id, date)| {
                matches!(id.len(), 40 | 64)
                    && id.iter().all(u8::is_ascii_hexdigit)
                    && date.starts_with(b"Mon Sep 17 ")
            })
        {
            if position > begin {
                mail.push(parse_mail(&input[begin..position])?);
                if mail.len() >= 10_000 {
                    return Err(invalid());
                }
            }
            begin = position + line.len();
        }
        position += line.len();
    }
    if begin < input.len() {
        mail.push(parse_mail(&input[begin..])?);
    }
    if mail.is_empty() {
        return Err(invalid());
    }
    Ok(mail)
}

fn parse_mail(raw: &[u8]) -> Result<Mail, Error> {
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
    let (seconds, offset_minutes) = rfc_date(header(b"Date").ok_or_else(invalid)?)?;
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
    let name = sender[..open].trim_ascii();
    let name = name
        .strip_prefix(b"\"")
        .and_then(|n| n.strip_suffix(b"\""))
        .unwrap_or(name);
    let author = Signature {
        name: name.to_vec(),
        email: sender[open + 1..close].to_vec(),
        seconds,
        offset_minutes,
    };
    let decoded = decode_header(header(b"Subject").ok_or_else(invalid)?)?;
    let mut subject = decoded.trim_ascii();
    while subject.starts_with(b"[") {
        let Some(end) = subject.find_byte(b']') else {
            break;
        };
        subject = subject[end + 1..].trim_ascii_start();
    }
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
    let start = diff_start.ok_or_else(invalid)?;
    let text = body[..separator.unwrap_or(start)].trim_ascii_end();
    let mut message = subject.to_vec();
    if !text.is_empty() {
        message.extend_from_slice(b"\n\n");
        for line in text.split_inclusive(|&byte| byte == b'\n') {
            message.extend_from_slice(
                line.strip_prefix(b">")
                    .filter(|rest| rest.trim_start_with(|c| c == '>').starts_with(b"From "))
                    .unwrap_or(line),
            );
        }
    }
    message.push(b'\n');
    Ok(Mail {
        author,
        message,
        files: super::parse(&body[start..], 1, false)?,
    })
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
                let parsed = read_mbox(&input);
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
