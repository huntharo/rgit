//! Byte-oriented worktree, index and object database search.

use std::{collections::BTreeSet, io::Read, path::Path};

use bstr::ByteSlice;

use crate::{
    Error, ObjectKind, Repository,
    diff::validate_literal_paths,
    fsx::{Anchor, Kind, Root},
    inspection::{InspectionObjects, validate_git_path},
    log_show::matches_path,
    status::{UntrackedMode, untracked_paths, walk_worktree},
    store::{glob, ignore::IgnoreCache},
};

pub(crate) mod extended;

const FILE_LIMIT: usize = 512 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Worktree,
    Index,
    Untracked,
}

pub struct Query<'a> {
    pub patterns: &'a [Vec<u8>],
    pub fixed: bool,
    pub extended: bool,
    pub ignore_case: bool,
    pub invert: bool,
    pub word: bool,
    pub without_match: bool,
    pub summary: bool,
    pub before: usize,
    pub after: usize,
    pub paths: &'a [Vec<u8>],
    pub revisions: &'a [Vec<u8>],
}

pub struct Matches {
    pub revision: Vec<u8>,
    pub path: Vec<u8>,
    pub binary: bool,
    pub count: usize,
    pub lines: Vec<Line>,
}

pub struct Line {
    pub number: usize,
    pub selected: bool,
    pub bytes: Vec<u8>,
}

impl Repository {
    pub fn grep(
        &self,
        query: &Query<'_>,
        source: Source,
        mut visit: impl FnMut(Matches) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let mut search = Search::new(query, &mut visit)?;
        let common = self.common_anchor()?;
        let mut objects = InspectionObjects::new(self, &common)?;
        if query.revisions.is_empty() {
            let entries = self.index_entries()?;
            if source == Source::Index {
                let mut seen = BTreeSet::new();
                for entry in entries {
                    if entry.stage != 0 || !regular(entry.mode) || !search.includes(&entry.path)? {
                        continue;
                    }
                    if seen.insert(entry.path.clone()) {
                        search.file(&[], entry.path, blob(&mut objects, entry.id)?)?;
                    }
                }
            } else {
                let root = self.worktree_anchor()?;
                let mut paths: BTreeSet<_> = entries
                    .iter()
                    .filter(|entry| regular(entry.mode))
                    .map(|entry| entry.path.clone())
                    .collect();
                if source == Source::Untracked {
                    let mut ignored = IgnoreCache::default();
                    let (others, _) = untracked_paths(
                        &entries,
                        UntrackedMode::All,
                        false,
                        &walk_worktree(&root)?,
                        self.inner.settings().ignore_case,
                        |path, directory| {
                            Ok(ignored
                                .matching(&self.inner, path, directory)?
                                .is_some_and(|rule| rule.ignored))
                        },
                    )?;
                    paths.extend(others);
                }
                search.worktree(&root, paths)?;
            }
        } else {
            for rev in query.revisions {
                let id = self.resolve(rev.as_bstr())?;
                for entry in self.tree_entries_at(&common, id)? {
                    if regular(entry.mode) && search.includes(&entry.path)? {
                        search.file(rev, entry.path, blob(&mut objects, entry.id)?)?;
                    }
                }
            }
        }
        Ok(search.found)
    }
}

/// Search ordinary files beneath a held directory without consulting a Git index.
pub fn no_index(
    directory: &Path,
    query: &Query<'_>,
    mut visit: impl FnMut(Matches) -> Result<(), Error>,
) -> Result<bool, Error> {
    let mut search = Search::new(query, &mut visit)?;
    let root = Anchor::open(directory, Root::Worktree)?;
    let paths: BTreeSet<_> = walk_worktree(&root)?
        .into_iter()
        .filter(|entry| matches!(entry.kind, Kind::File { .. }))
        .map(|entry| entry.path)
        .collect();
    search.worktree(&root, paths)?;
    Ok(search.found)
}

fn regular(mode: u32) -> bool {
    matches!(mode, 0o100644 | 0o100755)
}

fn blob(objects: &mut InspectionObjects, id: crate::ObjectId) -> Result<Vec<u8>, Error> {
    let (kind, bytes) = objects.read(id)?;
    if kind != ObjectKind::Blob {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Blob,
            actual: kind,
        });
    }
    Ok(bytes)
}

fn path_is_glob(path: &[u8]) -> bool {
    path.iter().any(|byte| b"*?[\\".contains(byte))
}

fn validate_pathspecs(paths: &[Vec<u8>]) -> Result<(), Error> {
    for path in paths {
        if !path_is_glob(path) || path.starts_with(b":") {
            validate_literal_paths(std::slice::from_ref(path))?;
            continue;
        }
        // These patterns select enumerated Git paths without acting as native paths.
        validate_git_path(path.strip_suffix(b"/").unwrap_or(path))?;
    }
    Ok(())
}

struct Search<'a, 'visit, F> {
    query: &'a Query<'a>,
    visit: &'visit mut F,
    patterns: Vec<Pattern>,
    found: bool,
    budget: usize,
}

impl<'a, 'visit, F: FnMut(Matches) -> Result<(), Error>> Search<'a, 'visit, F> {
    fn new(query: &'a Query<'a>, visit: &'visit mut F) -> Result<Self, Error> {
        validate_pathspecs(query.paths)?;
        let patterns = query
            .patterns
            .iter()
            .map(|raw| {
                if query.extended && !query.fixed {
                    Ok(Pattern::Extended(extended::Regex::compile(
                        raw,
                        query.ignore_case,
                    )?))
                } else {
                    let pattern = Pattern::compile(raw, query.fixed, query.ignore_case)?;
                    match pattern {
                        Pattern::Basic { start, end, atoms } if query.word => Ok(
                            Pattern::Extended(extended::Regex::from_basic(start, end, atoms)?),
                        ),
                        pattern => Ok(pattern),
                    }
                }
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(Self {
            query,
            visit,
            patterns,
            found: false,
            budget: FILE_LIMIT,
        })
    }

    fn includes(&mut self, path: &[u8]) -> Result<bool, Error> {
        if self.query.paths.is_empty() {
            return Ok(true);
        }
        for spec in self.query.paths {
            if matches_path(spec, path) {
                return Ok(true);
            }
            if path_is_glob(spec) {
                charge(&mut self.budget, spec.len().saturating_mul(path.len() + 1))?;
                if glob::wild(spec, path, false, false) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn worktree(&mut self, root: &Anchor, paths: BTreeSet<Vec<u8>>) -> Result<(), Error> {
        for path in paths {
            if !self.includes(&path)? {
                continue;
            }
            match root.lstat(&path) {
                Ok(Some(meta)) if matches!(meta.kind, Kind::File { .. }) => {}
                Ok(_) => continue,
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
            let mut bytes = Vec::new();
            root.open_read(&path)?
                .0
                .take(FILE_LIMIT as u64 + 1)
                .read_to_end(&mut bytes)?;
            self.file(&[], path, bytes)?;
        }
        Ok(())
    }

    fn file(&mut self, revision: &[u8], path: Vec<u8>, data: Vec<u8>) -> Result<(), Error> {
        if data.len() > FILE_LIMIT {
            return Err(Error::UnsupportedCapability(
                "grep input exceeds file size limit",
            ));
        }
        let binary = data.contains(&0);
        let mut spans = Vec::<(usize, usize)>::new();
        let mut hits = Vec::new();
        let mut count = 0;
        let mut folded = Vec::new();
        let mut states = Vec::new();
        for (index, line) in lines(&data).enumerate() {
            let line = if self.query.ignore_case {
                folded.clear();
                folded.extend(line.iter().map(u8::to_ascii_lowercase));
                folded.as_slice()
            } else {
                line
            };
            let mut selected = false;
            for pattern in &self.patterns {
                if pattern.matches_word(line, &mut states, &mut self.budget, self.query.word)? {
                    selected = true;
                    break;
                }
            }
            if selected == self.query.invert {
                continue;
            }
            count += 1;
            if self.query.without_match {
                return Ok(());
            }
            if !(self.query.summary || binary) {
                charge(&mut self.budget, size_of::<usize>())?;
                hits.push(index);
                let start = index.saturating_sub(self.query.before);
                let end = index.saturating_add(self.query.after);
                if let Some(last) = spans
                    .last_mut()
                    .filter(|last| start <= last.1.saturating_add(1))
                {
                    last.1 = end;
                } else {
                    charge(&mut self.budget, size_of::<(usize, usize)>())?;
                    spans.push((start, end));
                }
            }
        }
        if (count == 0) != self.query.without_match {
            return Ok(());
        }
        let mut spans = spans.into_iter().peekable();
        let mut hits = hits.into_iter().peekable();
        let mut selected_lines = Vec::new();
        for (index, bytes) in lines(&data).enumerate() {
            while spans.peek().is_some_and(|&(_, end)| end < index) {
                spans.next();
            }
            let Some(&(start, _)) = spans.peek() else {
                break;
            };
            if start <= index {
                charge(
                    &mut self.budget,
                    size_of::<Line>().saturating_add(bytes.len()),
                )?;
                selected_lines.push(Line {
                    number: index + 1,
                    selected: hits.next_if_eq(&index).is_some(),
                    bytes: bytes.to_vec(),
                });
            }
        }
        (self.visit)(Matches {
            revision: revision.to_vec(),
            path,
            binary,
            count,
            lines: selected_lines,
        })?;
        self.found = true;
        Ok(())
    }
}

fn lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split_inclusive(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\n").unwrap_or(line))
}

fn charge(budget: &mut usize, work: usize) -> Result<(), Error> {
    *budget = budget
        .checked_sub(work)
        .ok_or(Error::UnsupportedCapability("grep pattern work limit"))?;
    Ok(())
}

/// Escapes whose meaning depends on the platform regex library: GNU word and
/// space classes (`\w`, `\s`), anchors (`\b`, `\<`, `` \` ``), macOS enhanced
/// classes (`\d`) and back-references. A literal reading would silently select
/// different lines than Git, so callers refuse them.
fn platform_escape(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'<' | b'>' | b'`' | b'\'')
}

fn word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn word_start(line: &[u8], offset: usize) -> bool {
    offset == 0 || !word(line[offset - 1])
}

fn word_end(line: &[u8], offset: usize) -> bool {
    line.get(offset).is_none_or(|&byte| !word(byte))
}

pub(crate) enum Pattern {
    Fixed(Vec<u8>),
    Extended(extended::Regex),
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
    /// A POSIX extended expression, as used by `config --get-regexp`.
    pub(crate) fn extended(raw: &[u8]) -> Result<Self, Error> {
        Ok(Self::Extended(extended::Regex::compile(raw, false)?))
    }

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
                    if matches!(escaped, b'(' | b')' | b'{' | b'}' | b'+' | b'?' | b'|')
                        || platform_escape(escaped)
                    {
                        return Err(invalid());
                    }
                    rest = tail;
                    Atom::Byte(normalize(escaped))
                }
                b'[' => parse_class(&mut rest, normalize)?,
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
        self.matches_word(line, states, budget, false)
    }

    fn matches_word(
        &self,
        line: &[u8],
        states: &mut Vec<bool>,
        budget: &mut usize,
        whole_word: bool,
    ) -> Result<bool, Error> {
        match self {
            Self::Fixed(needle) => {
                charge(budget, line.len().saturating_add(needle.len()).max(1))?;
                if !whole_word {
                    return Ok(line.find(needle).is_some());
                }
                if needle.is_empty() {
                    return Ok(false);
                }
                let finder = bstr::Finder::new(needle);
                let mut offset = 0;
                while let Some(relative) = finder.find(&line[offset..]) {
                    let start = offset + relative;
                    if word_start(line, start) && word_end(line, start + needle.len()) {
                        return Ok(true);
                    }
                    charge(budget, needle.len())?;
                    offset = start + 1;
                }
                Ok(false)
            }
            Self::Extended(regex) => regex.matches(line, states, budget, whole_word),
            Self::Basic { start, end, atoms } => {
                charge(budget, (line.len() + 1).saturating_mul(atoms.len() + 1))?;
                states.clear();
                states.resize(atoms.len() + 1, false);
                for index in 0..=line.len() {
                    if !start || index == 0 {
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

fn parse_class(input: &mut &[u8], normalize: impl Fn(u8) -> u8) -> Result<Atom, Error> {
    let mut rest = *input;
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
    *input = rest;
    Ok(Atom::Class(members))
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
