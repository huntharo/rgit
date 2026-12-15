//! Interactive instructions and their bounded journal representation.

use std::{collections::BTreeMap, io};

use rgit_kernel::oid::{HashKind, Oid};

use super::{LIMIT, MAX_COMMITS, ReplayAction};
use crate::{Error, write::branch::parse_oid};

/// Effects supplied by the caller. The engine owns validation and publication.
pub trait Runner {
    fn edit_todo(&self, initial: &[u8]) -> io::Result<Vec<u8>>;
    fn edit_message(&self, initial: &[u8]) -> io::Result<Vec<u8>>;
    fn validate_exec(&self, command: &[u8]) -> io::Result<()>;
    fn exec(&self, command: &[u8]) -> io::Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::write) enum Pause {
    Break,
    Edit,
    Exec,
}

impl Pause {
    pub(super) fn encode(self) -> &'static [u8] {
        match self {
            Self::Break => b"break",
            Self::Edit => b"edit",
            Self::Exec => b"exec",
        }
    }

    pub(super) fn decode(raw: &[u8]) -> Result<Self, Error> {
        match raw {
            b"break" => Ok(Self::Break),
            b"edit" => Ok(Self::Edit),
            b"exec" => Ok(Self::Exec),
            _ => Err(invalid()),
        }
    }
}

#[derive(Clone)]
pub(in crate::write) enum Control {
    Break,
    Exec(Vec<u8>),
    Label(Vec<u8>),
    Reset(Vec<u8>),
    UpdateRef(Vec<u8>),
    Merge {
        labels: Vec<Vec<u8>>,
        original: Option<Oid>,
        edit: bool,
    },
}

impl Control {
    pub(in crate::write) fn write(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        match self {
            Self::Break => out.extend_from_slice(b"break"),
            Self::Exec(command) => {
                out.extend_from_slice(b"exec ");
                out.extend_from_slice(command);
            }
            Self::Label(label) => {
                out.extend_from_slice(b"label ");
                out.extend_from_slice(label);
            }
            Self::Reset(label) => {
                out.extend_from_slice(b"reset ");
                out.extend_from_slice(label);
            }
            Self::UpdateRef(name) => {
                out.extend_from_slice(b"update-ref ");
                out.extend_from_slice(name);
            }
            Self::Merge {
                labels,
                original,
                edit,
            } => {
                out.extend_from_slice(b"merge ");
                if let Some(original) = original {
                    out.extend_from_slice(if *edit { b"-c " } else { b"-C " });
                    out.extend_from_slice(&original.to_hex()?);
                    out.push(b' ');
                }
                for (index, label) in labels.iter().enumerate() {
                    if index > 0 {
                        out.push(b' ');
                    }
                    out.extend_from_slice(label);
                }
            }
        }
        Ok(())
    }
}

pub(in crate::write) enum Step<'a> {
    Commit(ReplayAction, &'a [u8]),
    Control(Control),
}

fn invalid() -> Error {
    Error::UnsupportedHistory("invalid interactive rebase todo or journal")
}

fn word(raw: &[u8]) -> (&[u8], &[u8]) {
    let raw = raw.trim_ascii_start();
    let end = raw
        .iter()
        .position(u8::is_ascii_whitespace)
        .unwrap_or(raw.len());
    (&raw[..end], raw[end..].trim_ascii_start())
}

fn label(raw: &[u8]) -> Result<Vec<u8>, Error> {
    if raw.is_empty()
        || raw.len() > 255
        || raw.starts_with(b"-")
        || !raw
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || b"/-._".contains(&byte))
    {
        return Err(invalid());
    }
    rgit_kernel::refname::validate_refname(&[b"refs/rewritten/", raw].concat())?;
    Ok(raw.to_vec())
}

fn parse_line<'a>(
    line: &'a [u8],
    resolve: &mut impl FnMut(&[u8]) -> Result<Oid, Error>,
) -> Result<Step<'a>, Error> {
    if line
        .iter()
        .any(|&byte| byte.is_ascii_control() && byte != b'\t')
    {
        return Err(invalid());
    }
    let (command, raw) = word(line);
    let (arg, rest) = word(raw);
    let control = match command {
        b"b" | b"break" if raw.is_empty() => Control::Break,
        b"x" | b"exec" if !raw.is_empty() && !raw.iter().any(u8::is_ascii_control) => {
            Control::Exec(raw.to_vec())
        }
        b"l" | b"label" if rest.is_empty() => Control::Label(label(arg)?),
        b"t" | b"reset" if rest.is_empty() => Control::Reset(label(arg)?),
        b"u" | b"update-ref" if rest.is_empty() && arg.starts_with(b"refs/heads/") => {
            rgit_kernel::refname::validate_refname(arg)?;
            Control::UpdateRef(arg.to_vec())
        }
        b"m" | b"merge" => {
            let (mut tail, original, edit) = if matches!(arg, b"-c" | b"-C") {
                let (original, rest) = word(rest);
                (rest, Some(resolve(original)?), arg == b"-c")
            } else {
                (raw, None, false)
            };
            let mut labels = Vec::new();
            while !tail.is_empty() && !tail.starts_with(b"#") {
                let (item, next) = word(tail);
                labels.push(label(item)?);
                if labels.len() > crate::write::merge::MAX_MERGE_HEADS {
                    return Err(invalid());
                }
                tail = next;
            }
            if labels.is_empty() {
                return Err(invalid());
            }
            Control::Merge {
                labels,
                original,
                edit,
            }
        }
        _ => {
            let (action, commit) = match command {
                b"p" | b"pick" => (ReplayAction::Pick, arg),
                b"r" | b"reword" => (ReplayAction::Reword, arg),
                b"e" | b"edit" => (ReplayAction::Edit, arg),
                b"s" | b"squash" => (ReplayAction::Squash, arg),
                b"f" | b"fixup" if arg == b"-c" => (ReplayAction::FixupEdit, word(rest).0),
                b"f" | b"fixup" if arg == b"-C" => (ReplayAction::FixupReplace, word(rest).0),
                b"f" | b"fixup" => (ReplayAction::Fixup, arg),
                b"d" | b"drop" => (ReplayAction::Drop, arg),
                _ => return Err(invalid()),
            };
            if commit.len() < 4 || !commit.iter().all(u8::is_ascii_hexdigit) {
                return Err(invalid());
            }
            return Ok(Step::Commit(action, commit));
        }
    };
    Ok(Step::Control(control))
}

pub(in crate::write) fn parse<'a>(
    text: &'a [u8],
    mut resolve: impl FnMut(&[u8]) -> Result<Oid, Error>,
) -> Result<Vec<Step<'a>>, Error> {
    if text.len() > LIMIT || text.contains(&0) {
        return Err(invalid());
    }
    let mut steps = Vec::new();
    for line in text.split(|&byte| byte == b'\n').map(<[u8]>::trim_ascii) {
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        if steps.len() == MAX_COMMITS {
            return Err(invalid());
        }
        steps.push(parse_line(line, &mut resolve)?);
    }
    Ok(steps)
}

#[derive(Default)]
pub(in crate::write) struct Interactive {
    pub controls: BTreeMap<usize, Control>,
    pub labels: BTreeMap<Vec<u8>, Oid>,
    pub refs: BTreeMap<Vec<u8>, RefUpdate>,
}

#[derive(Clone, Copy)]
pub(in crate::write) struct RefUpdate {
    pub old: Oid,
    pub new: Option<Oid>,
}

impl Interactive {
    pub(super) fn encode(&self, out: &mut Vec<u8>, count: usize) -> Result<(), Error> {
        if self.controls.len() > count || self.labels.len() > count {
            return Err(invalid());
        }
        for index in 0..count {
            if let Some(control) = self.controls.get(&index) {
                control.write(out)?;
            }
            out.push(b'\n');
        }
        out.extend_from_slice(format!("{}\n", self.labels.len()).as_bytes());
        for (label, id) in &self.labels {
            out.extend_from_slice(label);
            out.push(b' ');
            out.extend_from_slice(&id.to_hex()?);
            out.push(b'\n');
        }
        if !self.refs.is_empty() {
            if self.refs.len() > super::MAX_REF_UPDATES {
                return Err(invalid());
            }
            out.extend_from_slice(format!("{}\n", self.refs.len()).as_bytes());
            for (name, update) in &self.refs {
                out.extend_from_slice(name);
                out.push(b' ');
                out.extend_from_slice(&update.old.to_hex()?);
                out.push(b' ');
                out.extend_from_slice(&super::hex(update.new)?);
                out.push(b'\n');
            }
        }
        Ok(())
    }

    pub(super) fn decode<'a>(
        rows: &mut impl Iterator<Item = &'a [u8]>,
        hash: HashKind,
        count: usize,
        position: usize,
        root: bool,
        with_refs: bool,
    ) -> Result<Self, Error> {
        let mut state = Self::default();
        let mut published = std::collections::BTreeSet::new();
        let mut refs = BTreeMap::new();
        for index in 0..count {
            let line = rows.next().ok_or_else(invalid)?;
            if line.is_empty() {
                continue;
            }
            if index == 0 {
                return Err(invalid());
            }
            let Step::Control(control) = parse_line(line, &mut |id| parse_oid(hash, id))? else {
                return Err(invalid());
            };
            if index < position
                && let Control::Label(label) = &control
            {
                published.insert(label.clone());
            }
            if let Control::UpdateRef(name) = &control
                && (!with_refs || refs.insert(name.clone(), index < position).is_some())
            {
                return Err(invalid());
            }
            state.controls.insert(index, control);
        }
        let length = super::number(rows.next().ok_or_else(invalid)?)?;
        if length != published.len() || position < usize::from(root) && length != 0 {
            return Err(invalid());
        }
        for _ in 0..length {
            let (name, oid) = word(rows.next().ok_or_else(invalid)?);
            let name = label(name)?;
            if !published.remove(&name) {
                return Err(invalid());
            }
            state.labels.insert(name, parse_oid(hash, oid)?);
        }
        if with_refs {
            let length = super::number(rows.next().ok_or_else(invalid)?)?;
            if length == 0 || length != refs.len() || length > super::MAX_REF_UPDATES {
                return Err(invalid());
            }
            for _ in 0..length {
                let (name, rest) = word(rows.next().ok_or_else(invalid)?);
                let (old, new) = word(rest);
                let old = parse_oid(hash, old)?;
                let new = super::optional_oid(hash, new)?;
                if refs.remove(name) != Some(new.is_some()) {
                    return Err(invalid());
                }
                state.refs.insert(name.to_vec(), RefUpdate { old, new });
            }
        }
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todo_abbreviations_and_control_bytes_follow_the_same_grammar() -> Result<(), Error> {
        let hash = HashKind::Sha1;
        let mut resolver = |bytes: &[u8]| parse_oid(hash, bytes);
        for (aliases, args) in [
            (
                (b"pick".as_slice(), b"p".as_slice()),
                b"a0b1 subject".as_slice(),
            ),
            ((b"reword", b"r"), b"a0b1 subject"),
            ((b"edit", b"e"), b"a0b1"),
            ((b"squash", b"s"), b"a0b1"),
            ((b"fixup", b"f"), b"-c a0b1"),
            ((b"fixup", b"f"), b"-C a0b1"),
            ((b"drop", b"d"), b"a0b1"),
            ((b"break", b"b"), b""),
            ((b"exec", b"x"), b"/usr/bin/example argument"),
            ((b"label", b"l"), b"side"),
            ((b"reset", b"t"), b"side"),
            ((b"merge", b"m"), b"side # branch"),
        ] {
            for name in [aliases.0, aliases.1] {
                let record = [name, b" ", args].concat();
                assert!(
                    parse_line(record.trim_ascii(), &mut resolver).is_ok(),
                    "{record:?}"
                );
                for byte in (0..32).chain([127]) {
                    if byte == b'\t' {
                        continue;
                    }
                    let mut invalid = record.clone();
                    invalid.insert(name.len(), byte);
                    assert!(parse_line(&invalid, &mut resolver).is_err(), "{invalid:?}");
                }
            }
        }
        for raw in [
            b"pick -x".as_slice(),
            b"x tool\targ",
            b"break extra",
            b"l foo/..",
            b"m -c a0b1 side",
        ] {
            assert!(parse(raw, &mut resolver).is_err(), "{raw:?}");
        }
        Ok(())
    }
}
