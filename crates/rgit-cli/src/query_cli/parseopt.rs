//! Parse the option descriptions supplied on stdin to rev-parse --parseopt.
//! Output is shell-quoted data. Nothing is evaluated.
use super::{Result, os_bytes, quote_revision_args};
use std::{
    ffi::OsString,
    io::{BufRead, Write},
};

struct OptionSpec {
    short: Option<u8>,
    long: Vec<u8>,
    argument: Option<u8>,
    negatable: bool,
}

impl OptionSpec {
    fn parse(line: &[u8]) -> Option<Self> {
        let token = line.split(u8::is_ascii_whitespace).next()?;
        let end = token
            .iter()
            .position(|c| b"=?!*".contains(c))
            .unwrap_or(token.len());
        let (names, flags) = token.split_at(end);
        let (short, long) = match names {
            [] => return None,
            [c] => (Some(*c), &[][..]),
            [c, b',', rest @ ..] => (Some(*c), rest),
            _ => (None, names),
        };
        Some(Self {
            short,
            long: long.to_vec(),
            argument: flags.iter().copied().find(|c| matches!(c, b'=' | b'?')),
            negatable: !flags.contains(&b'!'),
        })
    }

    fn emit(&self, out: &mut Vec<u8>, stuck: bool, negative: bool, value: Option<&[u8]>) {
        out.push(b' ');
        let long = negative || self.short.is_none() || stuck && !self.long.is_empty();
        if long {
            out.extend_from_slice(if negative { b"--no-" } else { b"--" });
            out.extend_from_slice(&self.long);
        } else if let Some(c) = self.short {
            out.extend_from_slice(&[b'-', c]);
        }
        if let Some(value) = value {
            if !stuck {
                out.push(b' ')
            } else if long {
                out.push(b'=')
            }
            super::quote_arg(out, value);
        }
    }
}

pub(super) fn run(out: &mut impl Write, args: &[OsString]) -> Result<u8> {
    let Some(split) = args.iter().position(|s| s == "--") else {
        return Ok(129);
    };
    let (mut keep, mut stop, mut stuck) = (false, false, false);
    for flag in &args[..split] {
        match flag.to_str() {
            Some("--keep-dashdash") => keep = true,
            Some("--stop-at-non-option") => stop = true,
            Some("--stuck-long") => stuck = true,
            _ => return Ok(129),
        }
    }
    let mut lines = crate::runner::stdin().split(b'\n');
    loop {
        let line = lines.next().ok_or("premature end of input")??;
        if line.trim_ascii_end() == b"--" {
            break;
        }
    }
    let mut specs = Vec::new();
    for line in lines {
        if let Some(spec) = OptionSpec::parse(&line?) {
            specs.push(spec)
        }
    }
    let mut parsed = b"set --".to_vec();
    let mut operands = Vec::new();
    let mut args = args[split + 1..].iter();
    while let Some(arg) = args.next() {
        let raw: &[u8] = os_bytes(arg)?.as_ref();
        if raw == b"--" {
            if keep {
                operands.push(arg.clone())
            }
            operands.extend(args.cloned());
            break;
        }
        if raw == b"-" || !raw.starts_with(b"-") {
            operands.push(arg.clone());
            if stop {
                operands.extend(args.cloned());
                break;
            }
            continue;
        }
        let mut rest = &raw[1..];
        while !rest.is_empty() {
            let (spec, negative, mut value) = if let Some(long) = rest.strip_prefix(b"-") {
                let mut pair = long.splitn(2, |&c| c == b'=');
                let name = pair.next().unwrap_or_default();
                let found = specs
                    .iter()
                    .find(|s| !s.long.is_empty() && s.long == name)
                    .map(|s| (s, false))
                    .or_else(|| {
                        specs
                            .iter()
                            .find(|s| {
                                s.negatable && name.strip_prefix(b"no-") == Some(s.long.as_slice())
                            })
                            .map(|s| (s, true))
                    });
                let Some((spec, negative)) = found else {
                    diagnostic!("error: unknown option `{}'", rgit_core::BStr::new(name));
                    return Ok(129);
                };
                rest = &[];
                (spec, negative, pair.next())
            } else {
                let Some(spec) = specs.iter().find(|s| s.short == Some(rest[0])) else {
                    diagnostic!("error: unknown switch `{}'", char::from(rest[0]));
                    return Ok(129);
                };
                rest = &rest[1..];
                let value = if spec.argument.is_some() && !rest.is_empty() {
                    Some(std::mem::take(&mut rest))
                } else {
                    None
                };
                (spec, false, value)
            };
            if value.is_some() && (negative || spec.argument.is_none()) {
                return Ok(129);
            }
            if !negative && spec.argument == Some(b'=') && value.is_none() {
                let Some(next) = args.next() else {
                    return Ok(129);
                };
                value = Some(os_bytes(next)?.as_ref());
            }
            spec.emit(&mut parsed, stuck, negative, value);
        }
    }
    out.write_all(&parsed)?;
    out.write_all(b" --")?;
    quote_revision_args(out, &operands)?;
    Ok(0)
}
