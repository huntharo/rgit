//! Byte-oriented tracked-file search. Patterns are compiled once per query.

use std::{collections::BTreeSet, io::Read};

use bstr::ByteSlice;

use crate::{
    Error, ObjectKind, Repository, diff::validate_literal_paths, fsx::Kind,
    inspection::InspectionObjects, log_show::matches_path,
};

pub struct Query<'a> {
    pub patterns: &'a [Vec<u8>],
    pub fixed: bool,
    pub ignore_case: bool,
    pub paths: &'a [Vec<u8>],
    pub revisions: &'a [Vec<u8>],
}

pub struct Matches {
    pub name: Vec<u8>,
    pub lines: Vec<(usize, Vec<u8>)>,
}

impl Repository {
    pub fn grep(
        &self,
        query: &Query<'_>,
        mut visit: impl FnMut(Matches) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        validate_literal_paths(query.paths)?;
        let patterns = query
            .patterns
            .iter()
            .map(|raw| Pattern::compile(raw, query.fixed, query.ignore_case))
            .collect::<Result<Vec<_>, _>>()?;
        let common = self.common_anchor()?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let mut budget = 512 * 1024 * 1024usize;
        let mut found = false;
        let worktree = if query.revisions.is_empty() {
            Some(self.worktree_anchor()?)
        } else {
            None
        };
        let revisions = if query.revisions.is_empty() {
            &[Vec::new()][..]
        } else {
            query.revisions
        };
        for rev in revisions {
            let entries = match &worktree {
                Some(_) => self.index_entries()?,
                None => self.tree_entries_at(&common, self.resolve(rev.as_bstr())?)?,
            };
            let mut seen = BTreeSet::new();
            for entry in entries {
                if !matches!(entry.mode, 0o100644 | 0o100755)
                    || (!query.paths.is_empty()
                        && !query
                            .paths
                            .iter()
                            .any(|spec| matches_path(spec, &entry.path)))
                    || !seen.insert(entry.path.clone())
                {
                    continue;
                }
                let mut data = match &worktree {
                    Some(root) => {
                        let meta = match root.lstat(&entry.path) {
                            Ok(Some(meta)) => meta,
                            Ok(None) => continue,
                            Err(Error::Io(error))
                                if error.kind() == std::io::ErrorKind::NotFound =>
                            {
                                continue;
                            }
                            Err(error) => return Err(error),
                        };
                        match meta.kind {
                            Kind::File { .. } => {
                                let mut data = Vec::new();
                                root.open_read(&entry.path)?
                                    .0
                                    .take(512 * 1024 * 1024 + 1)
                                    .read_to_end(&mut data)?;
                                if data.len() > 512 * 1024 * 1024 {
                                    return Err(Error::UnsupportedCapability(
                                        "grep input exceeds file size limit",
                                    ));
                                }
                                data
                            }
                            Kind::Dir | Kind::Symlink => continue,
                            _ => return Err(Error::InvalidPath(entry.path)),
                        }
                    }
                    None => {
                        let (kind, data) = objects.read(entry.id)?;
                        if kind != ObjectKind::Blob {
                            return Err(Error::UnexpectedKind {
                                expected: ObjectKind::Blob,
                                actual: kind,
                            });
                        }
                        data
                    }
                };
                if data.contains(&0) {
                    continue;
                }
                let mut lines = Vec::new();
                let mut folded = Vec::new();
                let mut states = Vec::new();
                for (i, line) in data.split_inclusive(|&byte| byte == b'\n').enumerate() {
                    let line = line.strip_suffix(b"\n").unwrap_or(line);
                    let needle = if query.ignore_case {
                        folded.clear();
                        folded.extend(line.iter().map(u8::to_ascii_lowercase));
                        &folded
                    } else {
                        line
                    };
                    for pattern in &patterns {
                        if pattern.matches(needle, &mut states, &mut budget)? {
                            lines.push((i + 1, line.to_vec()));
                            break;
                        }
                    }
                }
                if !lines.is_empty() {
                    found = true;
                    if rev.is_empty() {
                        visit(Matches {
                            name: entry.path,
                            lines,
                        })?;
                    } else {
                        data.clear();
                        data.extend_from_slice(rev);
                        data.push(b':');
                        data.extend_from_slice(&entry.path);
                        visit(Matches { name: data, lines })?;
                    }
                }
            }
        }
        Ok(found)
    }
}

pub(crate) enum Pattern {
    Fixed(Vec<u8>),
    Basic {
        start: bool,
        end: bool,
        atoms: Vec<(Atom, bool)>,
    },
}

#[derive(Clone)]
pub(crate) enum Atom {
    Any,
    Byte(u8),
    Class(Box<[bool; 256]>),
}

impl Atom {
    fn accepts(&self, byte: u8) -> bool {
        match self {
            Self::Any => true,
            Self::Byte(expected) => *expected == byte,
            Self::Class(members) => members[usize::from(byte)],
        }
    }
}

fn invalid() -> Error {
    Error::UnsupportedCapability("invalid or unsupported basic grep expression")
}

impl Pattern {
    pub(crate) fn compile(raw: &[u8], fixed: bool, fold: bool) -> Result<Self, Error> {
        let normalize = |b: u8| if fold { b.to_ascii_lowercase() } else { b };
        if fixed || !raw.iter().any(|byte| b".*^$[\\".contains(byte)) {
            return Ok(Self::Fixed(raw.iter().copied().map(normalize).collect()));
        }
        if raw.len() > 4096 {
            return Err(invalid());
        }
        let start = raw.starts_with(b"^");
        let mut rest = &raw[usize::from(start)..];
        let mut atoms = Vec::new();
        let mut end = false;
        while let Some((&byte, tail)) = rest.split_first() {
            rest = tail;
            let atom = match byte {
                b'.' => Atom::Any,
                b'$' if rest.is_empty() => {
                    end = true;
                    break;
                }
                b'\\' => {
                    let (&escaped, tail) = rest.split_first().ok_or_else(invalid)?;
                    if matches!(
                        escaped,
                        b'(' | b')' | b'{' | b'}' | b'+' | b'?' | b'|' | b'0'..=b'9'
                    ) {
                        return Err(invalid());
                    }
                    rest = tail;
                    Atom::Byte(normalize(escaped))
                }
                b'[' => {
                    let negated = rest.starts_with(b"^");
                    rest = &rest[usize::from(negated)..];
                    let mut members = Box::new([negated; 256]);
                    let mut first = true;
                    loop {
                        let (&low, tail) = rest.split_first().ok_or_else(invalid)?;
                        rest = tail;
                        if low == b']' && !first {
                            break;
                        }
                        first = false;
                        if low == b'[' {
                            if let Some(class) = rest.strip_prefix(b":") {
                                let end = class.find(b":]").ok_or_else(invalid)?;
                                let test = ascii_class(&class[..end])?;
                                for value in 0..=u8::MAX {
                                    if test(&value) {
                                        members[usize::from(normalize(value))] = !negated;
                                    }
                                }
                                rest = &class[end + 2..];
                                continue;
                            }
                            if matches!(rest.first(), Some(b'.' | b'=')) {
                                return Err(invalid());
                            }
                        }
                        let mut high = low;
                        if let [b'-', last, tail @ ..] = rest
                            && *last != b']'
                        {
                            high = *last;
                            rest = tail;
                        }
                        if high < low {
                            return Err(invalid());
                        }
                        for value in low..=high {
                            members[usize::from(normalize(value))] = !negated;
                        }
                    }
                    Atom::Class(members)
                }
                byte => Atom::Byte(normalize(byte)),
            };
            let star = byte != b'*' && rest.starts_with(b"*");
            rest = &rest[usize::from(star)..];
            atoms.push((atom, star));
        }
        Ok(Self::Basic { start, end, atoms })
    }

    pub(crate) fn matches(
        &self,
        line: &[u8],
        states: &mut Vec<bool>,
        budget: &mut usize,
    ) -> Result<bool, Error> {
        let cost = match self {
            Self::Fixed(needle) => line.len().saturating_add(needle.len()),
            Self::Basic { atoms, .. } => (line.len() + 1).saturating_mul(atoms.len() + 1),
        };
        *budget = budget
            .checked_sub(cost)
            .ok_or(Error::UnsupportedCapability("grep pattern work limit"))?;
        match self {
            Self::Fixed(needle) => Ok(line.find(needle).is_some()),
            Self::Basic { start, end, atoms } => {
                states.clear();
                states.resize(atoms.len() + 1, false);
                states[0] = true;
                for index in 0..=line.len() {
                    if !start {
                        states[0] = true;
                    }
                    for (i, (_, star)) in atoms.iter().enumerate() {
                        if *star && states[i] {
                            states[i + 1] = true;
                        }
                    }
                    if states[atoms.len()] && (!end || index == line.len()) {
                        return Ok(true);
                    }
                    let Some(&byte) = line.get(index) else { break };
                    for i in (0..states.len()).rev() {
                        let repeat = atoms
                            .get(i)
                            .is_some_and(|(atom, star)| *star && states[i] && atom.accepts(byte));
                        let advance = i > 0
                            && !atoms[i - 1].1
                            && states[i - 1]
                            && atoms[i - 1].0.accepts(byte);
                        states[i] = repeat || advance;
                    }
                }
                Ok(false)
            }
        }
    }
}

fn ascii_class(name: &[u8]) -> Result<fn(&u8) -> bool, Error> {
    Ok(match name {
        b"alnum" => u8::is_ascii_alphanumeric,
        b"alpha" => u8::is_ascii_alphabetic,
        b"blank" => |b| matches!(b, b' ' | b'\t'),
        b"cntrl" => u8::is_ascii_control,
        b"digit" => u8::is_ascii_digit,
        b"graph" => u8::is_ascii_graphic,
        b"lower" => u8::is_ascii_lowercase,
        b"print" => |b| *b == b' ' || b.is_ascii_graphic(),
        b"punct" => u8::is_ascii_punctuation,
        b"space" => |b| b.is_ascii_whitespace() || *b == 11,
        b"upper" => u8::is_ascii_uppercase,
        b"xdigit" => u8::is_ascii_hexdigit,
        _ => return Err(invalid()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_basic_matching_scales_with_line_length() -> Result<(), Error> {
        let pattern = Pattern::compile(b"^a*a*a*b$", false, false)?;
        let mut states = Vec::new();
        let costs = [10, 100, 1_000].map(|n| {
            let mut budget = 100_000;
            let matched = pattern.matches(&vec![b'a'; n], &mut states, &mut budget)?;
            assert!(!matched);
            let work = 100_000 - budget;
            eprintln!("{n} input bytes: {work} charged pattern states");
            Ok::<_, Error>(work)
        });
        let [first, second, third] = costs;
        let first = first?;
        let second = second?;
        assert!(second <= first * 10);
        assert!(third? <= second * 10);
        Ok(())
    }
}
