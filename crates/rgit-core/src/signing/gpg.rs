//! Detached signatures and the GnuPG machine-readable status boundary.

use std::io;

use crate::Error;

use super::input;

pub const OUTPUT_LIMIT: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    OpenPgp,
    X509,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenPgp => "OpenPGP",
            Self::X509 => "X.509",
        }
    }
}

pub enum Operation<'a> {
    Sign { key: Option<&'a [u8]> },
    Verify { armor: &'a [u8] },
}

pub struct Output {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub trait Runner {
    fn run(&self, format: Format, operation: Operation<'_>, payload: &[u8]) -> io::Result<Output>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Trust {
    Never,
    #[default]
    Undefined,
    Marginal,
    Fully,
    Ultimate,
}

#[derive(Default)]
struct Status<'a> {
    good_key: Option<&'a [u8]>,
    principal: &'a [u8],
    fingerprint: Option<&'a [u8]>,
    primary: Option<&'a [u8]>,
    trust: Option<Trust>,
    created: Option<&'a [u8]>,
    signatures: u8,
}

pub(super) fn records(raw: &[u8]) -> impl Iterator<Item = &[u8]> {
    raw.split_inclusive(|&byte| byte == b'\n')
        .filter_map(|line| line.strip_suffix(b"\n"))
        .filter_map(|line| line.strip_prefix(b"[GNUPG:] "))
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
}

fn split_field(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    let separator = raw.iter().position(|&byte| byte == b' ')?;
    Some((&raw[..separator], &raw[separator + 1..]))
}

fn parse(raw: &[u8]) -> Result<Status<'_>, Error> {
    if raw.len() > OUTPUT_LIMIT {
        return Err(input("GnuPG status output exceeds size limit"));
    }
    if !raw.ends_with(b"\n")
        && raw
            .rsplit(|&byte| byte == b'\n')
            .next()
            .is_some_and(|line| line.starts_with(b"[GNUPG:]"))
    {
        return Err(input("incomplete GnuPG status record"));
    }
    let mut status = Status::default();
    for record in records(raw) {
        let (code, fields) = split_field(record).unwrap_or((record, b""));
        match code {
            b"NEWSIG" => {
                status.signatures = status.signatures.saturating_add(1);
                if status.signatures > 1
                    || status.good_key.is_some()
                    || status.fingerprint.is_some()
                {
                    return Err(input("GnuPG returned multiple signature results"));
                }
            }
            b"GOODSIG" => {
                let (key, principal) =
                    split_field(fields).ok_or_else(|| input("malformed GnuPG GOODSIG record"))?;
                if !(key.len() == 16 || fingerprint(key))
                    || !key.iter().all(u8::is_ascii_hexdigit)
                    || status.good_key.replace(key).is_some()
                {
                    return Err(input("invalid or duplicate GnuPG GOODSIG record"));
                }
                status.principal = principal;
            }
            b"VALIDSIG" => {
                let mut fields = fields.split(|&b| b == b' ');
                let key = fields.next().filter(|key| fingerprint(key));
                if fields
                    .by_ref()
                    .take(8)
                    .filter(|field| !field.is_empty())
                    .count()
                    != 8
                    || status.fingerprint.is_some()
                    || key.is_none()
                {
                    return Err(input("invalid or duplicate GnuPG VALIDSIG record"));
                }
                status.fingerprint = key;
                status.primary = fields.next().filter(|value| fingerprint(value));
            }
            b"SIG_CREATED" => {
                let mut fields = fields.split(|&b| b == b' ');
                let detached = fields.next() == Some(b"D");
                let key = fields.nth(4).filter(|key| fingerprint(key));
                if !detached || key.is_none() || status.created.is_some() {
                    return Err(input("invalid or duplicate GnuPG SIG_CREATED record"));
                }
                status.created = key;
            }
            b"BADSIG" => return Err(input("bad GnuPG signature")),
            b"ERRSIG" | b"ERROR" | b"FAILURE" => return Err(input("GnuPG reported an error")),
            b"EXPSIG" => return Err(input("expired GnuPG signature")),
            b"EXPKEYSIG" => return Err(input("expired GnuPG signing key")),
            b"REVKEYSIG" => return Err(input("revoked GnuPG signing key")),
            b"TRUST_NEVER" | b"TRUST_UNDEFINED" | b"TRUST_MARGINAL" | b"TRUST_FULLY"
            | b"TRUST_ULTIMATE" => {
                let trust = match code {
                    b"TRUST_NEVER" => Trust::Never,
                    b"TRUST_MARGINAL" => Trust::Marginal,
                    b"TRUST_FULLY" => Trust::Fully,
                    b"TRUST_ULTIMATE" => Trust::Ultimate,
                    _ => Trust::Undefined,
                };
                if trust >= Trust::Marginal
                    && fields.split(|&byte| byte == b' ').next() != Some(b"0")
                {
                    return Err(input("invalid GnuPG positive trust record"));
                }
                if status.trust.replace(trust).is_some() {
                    return Err(input("duplicate GnuPG trust record"));
                }
            }
            _ => {}
        }
    }
    Ok(status)
}

fn fingerprint(bytes: &[u8]) -> bool {
    matches!(bytes.len(), 40 | 64) && bytes.iter().all(u8::is_ascii_hexdigit)
}

pub(super) struct Verification<'a> {
    pub key: &'a [u8],
    pub fingerprint: &'a [u8],
    pub primary: &'a [u8],
    pub principal: &'a [u8],
    pub trust: Trust,
}

pub(super) fn verified(raw: &[u8], minimum_trust: Trust) -> Result<Verification<'_>, Error> {
    let status = parse(raw)?;
    let (Some(key), Some(fingerprint)) = (status.good_key, status.fingerprint) else {
        return Err(input("GnuPG did not report a valid detached signature"));
    };
    let trust = status.trust.unwrap_or_default();
    if status.created.is_some()
        || !fingerprint
            .get(fingerprint.len().saturating_sub(key.len())..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(key))
        || trust == Trust::Never
        || trust < minimum_trust
    {
        return Err(input("GnuPG signature key or trust check failed"));
    }
    Ok(Verification {
        key,
        fingerprint,
        primary: status.primary.unwrap_or_default(),
        principal: status.principal,
        trust,
    })
}

pub(super) fn signed(mut output: Output, format: Format) -> Result<Vec<u8>, Error> {
    let status = parse(&output.stderr)?;
    if !output.success
        || status.created.is_none()
        || status.fingerprint.is_some()
        || status.good_key.is_some()
        || kind(&output.stdout) != Some(format)
        || output.stdout.len() > OUTPUT_LIMIT
    {
        return Err(input(
            "GnuPG did not produce the requested detached signature",
        ));
    }
    // GnuPG can use platform line endings. Object headers always use LF.
    output.stdout.retain(|&byte| byte != b'\r');
    if !output.stdout.ends_with(b"\n") {
        output.stdout.push(b'\n');
    }
    let begin = first_line(&output.stdout);
    let end = match begin {
        b"-----BEGIN PGP SIGNATURE-----" => b"-----END PGP SIGNATURE-----".as_slice(),
        b"-----BEGIN PGP MESSAGE-----" => b"-----END PGP MESSAGE-----".as_slice(),
        _ => b"-----END SIGNED MESSAGE-----".as_slice(),
    };
    let mut lines = output
        .stdout
        .strip_suffix(b"\n")
        .unwrap_or_default()
        .split(|&byte| byte == b'\n')
        .skip(1);
    if !output
        .stdout
        .iter()
        .all(|&byte| byte == b'\n' || (32..=126).contains(&byte))
        || !lines.any(|line| line == end)
        || lines.next().is_some()
    {
        return Err(input("invalid GnuPG signature armor"));
    }
    Ok(output.stdout)
}

fn first_line(armor: &[u8]) -> &[u8] {
    let begin = armor
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default();
    begin.strip_suffix(b"\r").unwrap_or(begin)
}

pub(super) fn kind(armor: &[u8]) -> Option<Format> {
    match first_line(armor) {
        b"-----BEGIN PGP SIGNATURE-----" | b"-----BEGIN PGP MESSAGE-----" => Some(Format::OpenPgp),
        b"-----BEGIN SIGNED MESSAGE-----" => Some(Format::X509),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &[u8] = b"[GNUPG:] GOODSIG 89ABCDEF01234567 user\n";
    const VALID: &[u8] = b"[GNUPG:] VALIDSIG 89ABCDEF0123456789ABCDEF89ABCDEF01234567 2023-11-14 1700000000 0 4 0 22 8 00\n";
    const TRUST: &[u8] = b"[GNUPG:] TRUST_FULLY 0 pgp\n";

    #[test]
    fn status_requires_complete_coherent_success_records() {
        let complete = [GOOD, VALID, TRUST].concat();
        assert!(verified(&complete, Trust::Fully).is_ok());
        for length in 0..complete.len() {
            assert!(
                verified(&complete[..length], Trust::Fully).is_err(),
                "{length}"
            );
        }
        for bad in [
            b"BADSIG".as_slice(),
            b"ERRSIG",
            b"EXPSIG",
            b"EXPKEYSIG",
            b"REVKEYSIG",
            b"TRUST_NEVER",
            b"TRUST_UNDEFINED",
            b"TRUST_MARGINAL",
            b"TRUST_FULLY",
            b"TRUST_ULTIMATE",
            b"NEWSIG",
            b"SIG_CREATED D 22 8 00 0 1234",
        ] {
            let before = [b"[GNUPG:] ".as_slice(), bad, b"\n", &complete].concat();
            let after = [complete.as_slice(), b"[GNUPG:] ", bad, b"\n"].concat();
            if bad != b"NEWSIG" {
                assert!(verified(&before, Trust::Undefined).is_err(), "{bad:?}");
            }
            assert!(verified(&after, Trust::Undefined).is_err(), "{bad:?}");
        }
        for duplicate in [GOOD, VALID, TRUST] {
            assert!(
                verified(&[complete.as_slice(), duplicate].concat(), Trust::Undefined).is_err()
            );
        }
        let mut mismatch = complete;
        mismatch[b"[GNUPG:] GOODSIG ".len()] = b'0';
        assert!(verified(&mismatch, Trust::Undefined).is_err());
    }

    #[test]
    fn status_accepts_informational_records_and_requires_zero_for_positive_trust() {
        let advice = b"world\n[GNUPG:] NEWSIG\r\n[GNUPG:] FUTURE_INFORMATION fields\n";
        let success = [advice, GOOD, VALID].concat();
        for (record, trust) in [
            (b"TRUST_UNDEFINED 123 shell".as_slice(), Trust::Undefined),
            (b"TRUST_MARGINAL 0 pgp", Trust::Marginal),
            (b"TRUST_FULLY 0 shell", Trust::Fully),
            (
                b"TRUST_ULTIMATE 0 direct user@example.invalid",
                Trust::Ultimate,
            ),
        ] {
            let stream = [success.as_slice(), b"[GNUPG:] ", record, b"\r\n"].concat();
            assert!(verified(&stream, trust).is_ok(), "{record:?}");
        }
        for record in [
            b"TRUST_MARGINAL 1 pgp".as_slice(),
            b"TRUST_FULLY 153 shell",
            b"TRUST_ULTIMATE",
        ] {
            let stream = [success.as_slice(), b"[GNUPG:] ", record, b"\n"].concat();
            assert!(verified(&stream, Trust::Undefined).is_err(), "{record:?}");
        }
    }
}
