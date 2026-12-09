//! Anchored worktree attributes with per-attribute precedence (gitattributes).
use std::{borrow::Cow, collections::BTreeMap};

use super::{
    Error, METADATA_LIMIT, Repository,
    glob::{self, Pattern},
    read_optional,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Attribute {
    Set,
    Unset,
    Unspecified,
    Value(Vec<u8>),
}

type Assignment = (Vec<u8>, Attribute);
type Attributes = BTreeMap<Vec<u8>, Attribute>;

struct Source<'a> {
    start: usize,
    macros_allowed: bool,
    bytes: Cow<'a, [u8]>,
}

impl Repository {
    /// Read attributes from the worktree and common info/attributes.
    /// Unspecified assignments are returned explicitly, while keys with no
    /// assignment are absent. Paths ending in / name directories.
    pub fn attributes(&self, path: &[u8]) -> Result<BTreeMap<Vec<u8>, Attribute>, Error> {
        self.attribute_query(path, false, |_| Ok(None))
            .map(|(values, _)| values)
    }

    pub(crate) fn attribute_query(
        &self,
        path: &[u8],
        ordered: bool,
        mut fallback: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>, Error>,
    ) -> Result<(Attributes, Vec<Vec<u8>>), Error> {
        let directory = path.ends_with(b"/");
        let path = path.strip_suffix(b"/").unwrap_or(path);
        glob::validate_path(path)?;
        if self
            .config()
            .get(b"core", None, b"attributesfile")
            .is_some()
            || self
                .worktree_config()
                .is_some_and(|cfg| cfg.get(b"core", None, b"attributesfile").is_some())
        {
            return Err(Error::Unsupported("core.attributesFile"));
        }
        let mut sources = Vec::new();
        let mut byte_budget = METADATA_LIMIT;
        if let Some(worktree) = &self.worktree {
            for parent in std::iter::once(0).chain(glob::parents(path)) {
                let name = glob::metadata_path(&path[..parent], b".gitattributes");
                let bytes = match read_optional(worktree, &name, byte_budget)? {
                    Some(bytes) => Some(bytes),
                    None => fallback(&name)?,
                };
                if let Some(bytes) = bytes {
                    byte_budget = byte_budget
                        .checked_sub(bytes.len())
                        .ok_or(Error::Limit("attribute bytes"))?;
                    sources.push(Source {
                        start: if parent == 0 { 0 } else { parent + 1 },
                        macros_allowed: parent == 0,
                        bytes: Cow::Owned(bytes),
                    });
                }
            }
        }
        if let Some(bytes) = read_optional(self.shared(), b"info/attributes", byte_budget)? {
            sources.push(Source {
                start: 0,
                macros_allowed: true,
                bytes: Cow::Owned(bytes),
            });
        }

        let values = evaluate(path, directory, self.settings().ignore_case, &sources)?;
        if !ordered {
            return Ok((values, Vec::new()));
        }
        let mut names = vec![
            b"binary".to_vec(),
            b"diff".to_vec(),
            b"merge".to_vec(),
            b"text".to_vec(),
        ];
        for source in &sources {
            for line in glob::strip_bom(&source.bytes).split(|&byte| byte == b'\n') {
                if let Some((pattern, tail)) = token(line)
                    && !pattern.starts_with(b"!")
                    && let Some(assignments) = assignments(tail)
                {
                    if let Some(name) = pattern.strip_prefix(b"[attr]")
                        && source.macros_allowed
                        && valid_name(name)
                    {
                        names.push(name.to_vec());
                    }
                    names.extend(assignments.into_iter().map(|(name, _)| name));
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        names.retain(|name| values.contains_key(name) && seen.insert(name.clone()));
        Ok((values, names))
    }
}

/// Evaluate a pre-read metadata snapshot without reopening files by name.
pub(crate) fn from_snapshot<'a>(
    path: &[u8],
    fold: bool,
    info: Option<&'a [u8]>,
    mut get: impl FnMut(&[u8]) -> Option<&'a [u8]>,
) -> Result<Attributes, Error> {
    let mut sources = Vec::new();
    for parent in std::iter::once(0).chain(glob::parents(path)) {
        let name = glob::metadata_path(&path[..parent], b".gitattributes");
        if let Some(bytes) = get(&name) {
            sources.push(Source {
                start: if parent == 0 { 0 } else { parent + 1 },
                macros_allowed: parent == 0,
                bytes: Cow::Borrowed(bytes),
            });
        }
    }
    if let Some(bytes) = info {
        sources.push(Source {
            start: 0,
            macros_allowed: true,
            bytes: Cow::Borrowed(bytes),
        });
    }
    evaluate(path, false, fold, &sources)
}

fn evaluate(
    path: &[u8],
    directory: bool,
    fold: bool,
    sources: &[Source<'_>],
) -> Result<Attributes, Error> {
    let mut macros = BTreeMap::from([(
        b"binary".to_vec(),
        vec![
            (b"diff".to_vec(), Attribute::Unset),
            (b"merge".to_vec(), Attribute::Unset),
            (b"text".to_vec(), Attribute::Unset),
        ],
    )]);
    for source in sources {
        if source.macros_allowed {
            for line in glob::strip_bom(&source.bytes).split(|&b| b == b'\n') {
                if let Some((name, tail)) = token(line)
                    && let Some(name) = name.strip_prefix(b"[attr]")
                    && valid_name(name)
                    && let Some(assignments) = assignments(tail)
                {
                    macros.insert(name.to_vec(), assignments);
                }
            }
        }
    }
    let mut attributes = Attributes::new();
    let mut budget = glob::budget();
    for source in sources.iter().rev() {
        for line in glob::strip_bom(&source.bytes).rsplit(|&b| b == b'\n') {
            let Some((pattern, tail)) = token(line) else {
                continue;
            };
            if pattern.starts_with(b"!") || pattern.starts_with(b"[attr]") {
                continue;
            }
            if Pattern::new(&pattern).matches(
                &path[source.start..],
                directory,
                fold,
                &mut budget,
            )? && let Some(assignments) = assignments(tail)
            {
                assign(&assignments, &macros, &mut attributes, &mut budget)?;
            }
        }
    }
    Ok(attributes)
}

fn assign(
    assignments: &[Assignment],
    macros: &BTreeMap<Vec<u8>, Vec<Assignment>>,
    attributes: &mut Attributes,
    budget: &mut usize,
) -> Result<(), Error> {
    let mut work = vec![assignments.iter().rev()];
    while let Some(row) = work.last_mut() {
        let Some((name, attr)) = row.next() else {
            work.pop();
            continue;
        };
        *budget = budget
            .checked_sub(1)
            .ok_or(Error::Limit("attribute macro expansion"))?;
        if let std::collections::btree_map::Entry::Vacant(entry) = attributes.entry(name.clone()) {
            entry.insert(attr.clone());
            if *attr == Attribute::Set
                && let Some(expansion) = macros.get(name)
            {
                work.push(expansion.iter().rev());
            }
        }
    }
    Ok(())
}

pub(crate) fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name[0] != b'-'
        && name
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn assignments(tail: &[u8]) -> Option<Vec<Assignment>> {
    let mut result = Vec::new();
    for field in tail
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
    {
        let (name, attr) = if let Some(name) = field.strip_prefix(b"-") {
            (name, Attribute::Unset)
        } else if let Some(name) = field.strip_prefix(b"!") {
            (name, Attribute::Unspecified)
        } else if let Some(equal) = field.iter().position(|&b| b == b'=') {
            (
                &field[..equal],
                Attribute::Value(field[equal + 1..].to_vec()),
            )
        } else {
            (field, Attribute::Set)
        };
        if !valid_name(name) {
            return None;
        }
        result.push((name.to_vec(), attr));
    }
    Some(result)
}

fn token(line: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let line = line.trim_ascii_start();
    if line.is_empty() || line.starts_with(b"#") || line.contains(&0) {
        return None;
    }
    if let Some(line) = line.strip_prefix(b"\"") {
        unquote(line)
    } else {
        let end = line
            .iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(line.len());
        Some((line[..end].to_vec(), &line[end..]))
    }
}

/// The leading pattern can use Git's C-style double-quoted path syntax.
pub(crate) fn unquote(mut line: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut bytes = Vec::new();
    while let Some((&b, remaining)) = line.split_first() {
        line = remaining;
        match b {
            b'"' => return Some((bytes, line)),
            b'\\' => {
                let (&escaped, remaining) = line.split_first()?;
                line = remaining;
                bytes.push(match escaped {
                    b'a' => 7,
                    b'b' => 8,
                    b't' => 9,
                    b'n' => 10,
                    b'v' => 11,
                    b'f' => 12,
                    b'r' => 13,
                    b'\\' | b'"' => escaped,
                    b'0'..=b'3' => {
                        let ([a @ b'0'..=b'7', b @ b'0'..=b'7'], rest) =
                            line.split_first_chunk::<2>()?
                        else {
                            return None;
                        };
                        line = rest;
                        (escaped - b'0') * 64 + (*a - b'0') * 8 + (*b - b'0')
                    }
                    _ => return None,
                });
            }
            _ => bytes.push(b),
        }
    }
    None
}
