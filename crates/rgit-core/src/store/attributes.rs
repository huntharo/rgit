//! Anchored worktree attributes with per-attribute precedence (gitattributes).
use std::{borrow::Borrow, collections::BTreeMap, sync::LazyLock};

use super::{
    Error, METADATA_LIMIT, Repository, config_stack,
    glob::{self, Pattern, RuleCache, RuleIndex},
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

#[derive(Default)]
pub(crate) struct AttributeRules {
    index: RuleIndex,
    rules: Vec<(Vec<u8>, Vec<Assignment>)>,
    macros: BTreeMap<Vec<u8>, Vec<Assignment>>,
    name_order: BTreeMap<Vec<u8>, usize>,
}

const BUILTIN_NAMES: [&[u8]; 4] = [b"binary", b"diff", b"merge", b"text"];
static BINARY: LazyLock<Vec<Assignment>> = LazyLock::new(|| {
    BUILTIN_NAMES[1..]
        .iter()
        .map(|&name| (name.to_vec(), Attribute::Unset))
        .collect()
});

impl AttributeRules {
    pub(crate) fn new(bytes: &[u8], fold: bool, macros_allowed: bool) -> Self {
        #[cfg(test)]
        glob::METADATA_WORK.with(|work| work.set(work.get() + bytes.len()));
        let mut source = Self::default();
        for line in glob::strip_bom(bytes).split(|&b| b == b'\n') {
            let Some((pattern, tail)) = token(line) else {
                continue;
            };
            if pattern.starts_with(b"!") {
                continue;
            }
            let Some(assignments) = assignments(tail) else {
                continue;
            };
            let macro_name = pattern.strip_prefix(b"[attr]");
            if let Some(name) = macro_name.filter(|name| macros_allowed && valid_name(name)) {
                source.record_name(name);
                source.macros.insert(name.to_vec(), assignments.clone());
            }
            for (name, _) in &assignments {
                source.record_name(name);
            }
            if macro_name.is_none() {
                source.index.insert(&pattern, source.rules.len(), fold);
                source.rules.push((pattern, assignments));
            }
        }
        source
    }

    pub(crate) fn mentions(&self, name: &[u8]) -> bool {
        self.name_order.contains_key(name)
    }

    /// Include macro bodies as well as direct assignments. The built-in
    /// binary macro unsets text even if no rule spells out that attribute.
    pub(crate) fn affects_checkout(&self) -> bool {
        [
            b"text".as_slice(),
            b"crlf",
            b"eol",
            b"ident",
            b"working-tree-encoding",
            b"filter",
            b"binary",
        ]
        .iter()
        .any(|name| self.mentions(name))
    }

    fn record_name(&mut self, name: &[u8]) {
        let next = self.name_order.len();
        self.name_order.entry(name.to_vec()).or_insert(next);
    }
}

#[derive(Default)]
pub(crate) struct AttributeCache {
    files: RuleCache<AttributeRules>,
    configured: Option<(usize, std::sync::Arc<AttributeRules>)>,
    configured_checked: bool,
    pub(crate) ignore_case: Option<bool>,
    /// Read `.gitattributes` only from the index (`check-attr --cached`).
    pub(crate) index_only: bool,
    /// Treat a source that cannot be read as absent, as C Git does. Only
    /// for output that no content conversion depends on, such as the text
    /// after a hunk range.
    lenient: bool,
}

impl Repository {
    /// Read attributes from the worktree and common info/attributes.
    /// Unspecified assignments are returned explicitly, while keys with no
    /// assignment are absent. Paths ending in / name directories.
    pub fn attributes(&self, path: &[u8]) -> Result<BTreeMap<Vec<u8>, Attribute>, Error> {
        AttributeCache::default()
            .query(self, path, false, |_| Ok(None))
            .map(|(values, _)| values)
    }
}

impl AttributeCache {
    /// A cache that treats a source it cannot read as absent.
    pub(crate) fn lenient() -> Self {
        Self {
            lenient: true,
            ..Self::default()
        }
    }

    /// Snapshot the lowest-precedence explicit source once per diagnostic.
    /// Only protected configuration may select a file outside the worktree.
    pub(crate) fn configure(
        &mut self,
        repo: &Repository,
        setting: Option<&config_stack::Setting>,
    ) -> Result<(), Error> {
        let Some(setting) = setting else {
            return Ok(());
        };
        self.configure_entry(repo, &setting.entry, setting.protected())
    }

    pub(crate) fn configure_entry(
        &mut self,
        repo: &Repository,
        entry: &super::config::Entry,
        protected: bool,
    ) -> Result<(), Error> {
        let value = entry
            .value
            .as_deref()
            .ok_or(Error::Malformed("missing core.attributesFile value"))?;
        let bytes = if value.is_empty() {
            None
        } else {
            let path = config_stack::interpolate_path(value, config_stack::home().as_deref())?;
            let root = repo.work_dir().unwrap_or_else(|| repo.git_dir());
            if protected && path.is_absolute() {
                config_stack::read_file(&path, METADATA_LIMIT)?
            } else {
                let relative = if path.is_absolute() {
                    path.strip_prefix(root)
                        .map_err(|_| Error::Unsupported("core.attributesFile outside worktree"))?
                } else {
                    &path
                };
                let name = relative.as_os_str().as_encoded_bytes();
                #[cfg(windows)]
                let normalized: Vec<u8> = name
                    .iter()
                    .map(|&b| if b == b'\\' { b'/' } else { b })
                    .collect();
                #[cfg(windows)]
                let name = normalized.as_slice();
                crate::inspection::validate_path(name)?;
                super::read_directory_file(
                    repo.worktree_anchor().unwrap_or_else(|| repo.git_anchor()),
                    name,
                    METADATA_LIMIT,
                )?
            }
        };
        self.configured = bytes.map(|data| {
            (
                data.len(),
                std::sync::Arc::new(AttributeRules::new(
                    &data,
                    self.ignore_case.unwrap_or(repo.settings().ignore_case),
                    true,
                )),
            )
        });
        self.configured_checked = true;
        Ok(())
    }

    pub(crate) fn query(
        &mut self,
        repo: &Repository,
        path: &[u8],
        ordered: bool,
        fallback: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>, Error>,
    ) -> Result<(Attributes, Vec<Vec<u8>>), Error> {
        self.query_with_parent(repo, path, ordered, None, fallback)
    }

    /// A worktree scanner may already hold the no-follow parent it used
    /// to open this file. Only its own rules can use that handle. Ancestor
    /// rules, missing-file index fallback and info precedence are unchanged.
    pub(crate) fn query_with_parent(
        &mut self,
        repo: &Repository,
        path: &[u8],
        ordered: bool,
        held: Option<&crate::fsx::Anchor>,
        mut fallback: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>, Error>,
    ) -> Result<(Attributes, Vec<Vec<u8>>), Error> {
        let directory = path.ends_with(b"/");
        let path = path.strip_suffix(b"/").unwrap_or(path);
        let path = if path == b"." {
            &b""[..]
        } else {
            match glob::validate_path(path) {
                Err(_) if self.lenient => return Ok(Default::default()),
                valid => valid?,
            }
            path
        };
        let lenient = self.lenient;
        let readable = |read: Result<Option<Vec<u8>>, Error>| match read {
            Err(_) if lenient => Ok(None),
            read => read,
        };
        if !lenient
            && !self.configured_checked
            && (repo
                .config()
                .get(b"core", None, b"attributesfile")
                .is_some()
                || repo
                    .worktree_config()
                    .is_some_and(|cfg| cfg.get(b"core", None, b"attributesfile").is_some()))
        {
            return Err(Error::Unsupported("core.attributesFile"));
        }
        let fold = self.ignore_case.unwrap_or(repo.settings().ignore_case);
        let mut sources = Vec::new();
        let mut byte_budget = METADATA_LIMIT;
        if let Some((size, rules)) = &self.configured {
            byte_budget = byte_budget
                .checked_sub(*size)
                .ok_or(Error::Limit("attribute metadata"))?;
            sources.push((0, rules.clone()));
        }
        let index_only = self.index_only;
        if repo.worktree.is_some() || index_only {
            for (parent, start) in parents(path) {
                let name = glob::metadata_path(&path[..parent], b".gitattributes");
                if let Some(rules) = self.files.read(
                    &name,
                    &mut byte_budget,
                    |budget| match repo.worktree.as_ref().filter(|_| !index_only) {
                        Some(worktree) => {
                            let bytes = match held {
                                Some(dir) if !path[start..].contains(&b'/') => {
                                    read_optional(dir, b".gitattributes", budget)
                                }
                                _ => super::read_directory_file(worktree, &name, budget),
                            };
                            match readable(bytes)? {
                                Some(bytes) => Ok(Some(bytes)),
                                None => fallback(&name),
                            }
                        }
                        None => fallback(&name),
                    },
                    |bytes| AttributeRules::new(bytes, fold, parent == 0),
                )? {
                    sources.push((start, rules));
                }
            }
        }
        let info = b"info/attributes";
        if let Some(rules) = self.files.read(
            info,
            &mut byte_budget,
            |budget| readable(read_optional(repo.shared(), info, budget)),
            |bytes| AttributeRules::new(bytes, fold, true),
        )? {
            sources.push((0, rules));
        }

        let values = evaluate(path, directory && !path.is_empty(), fold, &sources)?;
        let mut names = Vec::new();
        if ordered {
            names.extend(values.keys().cloned());
            names.sort_by_cached_key(|name| {
                if let Some(index) = BUILTIN_NAMES.iter().position(|&builtin| name == builtin) {
                    return (0, index);
                }
                sources
                    .iter()
                    .enumerate()
                    .find_map(|(index, (_, rules))| {
                        rules.name_order.get(name).map(|&rank| (index + 1, rank))
                    })
                    .unwrap_or((usize::MAX, 0))
            });
        }
        Ok((values, names))
    }
}

fn parents(path: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    std::iter::once((0, 0)).chain(glob::parents(path).map(|end| (end, end + 1)))
}

/// Evaluate a path from the attribute bytes in a tree snapshot.
pub(crate) fn from_snapshot<'a>(
    path: &[u8],
    fold: bool,
    info: Option<&'a [u8]>,
    mut get: impl FnMut(&[u8]) -> Option<&'a [u8]>,
) -> Result<Attributes, Error> {
    let info = info.map(|bytes| AttributeRules::new(bytes, fold, true));
    from_compiled_snapshot(path, fold, info, |name, macros_allowed| {
        get(name).map(|bytes| AttributeRules::new(bytes, fold, macros_allowed))
    })
}

/// Evaluate a compiled metadata snapshot without reopening files by name.
pub(crate) fn from_compiled_snapshot<T: Borrow<AttributeRules>>(
    path: &[u8],
    fold: bool,
    info: Option<T>,
    get: impl FnMut(&[u8], bool) -> Option<T>,
) -> Result<Attributes, Error> {
    from_compiled_entry(path, false, fold, info, get)
}

/// Evaluate a file or, with `directory`, a directory path in a compiled
/// snapshot so directory-only patterns such as `dir/` can match.
pub(crate) fn from_compiled_entry<T: Borrow<AttributeRules>>(
    path: &[u8],
    directory: bool,
    fold: bool,
    info: Option<T>,
    mut get: impl FnMut(&[u8], bool) -> Option<T>,
) -> Result<Attributes, Error> {
    let mut sources = Vec::new();
    for (parent, start) in parents(path) {
        let name = glob::metadata_path(&path[..parent], b".gitattributes");
        if let Some(rules) = get(&name, parent == 0) {
            sources.push((start, rules));
        }
    }
    if let Some(rules) = info {
        sources.push((0, rules));
    }
    evaluate(path, directory && !path.is_empty(), fold, &sources)
}

fn evaluate<T: Borrow<AttributeRules>>(
    path: &[u8],
    directory: bool,
    fold: bool,
    sources: &[(usize, T)],
) -> Result<Attributes, Error> {
    let macro_assignments = |name: &[u8]| {
        sources
            .iter()
            .rev()
            .find_map(|(_, rules)| rules.borrow().macros.get(name).map(Vec::as_slice))
            .or_else(|| (name == b"binary").then(|| BINARY.as_slice()))
    };
    let mut attributes = Attributes::new();
    let mut budget = glob::budget();
    for (start, source) in sources.iter().rev() {
        let source = source.borrow();
        let path = &path[*start..];
        let mut matches: Vec<_> = source
            .index
            .literals(path, directory, fold)
            .flatten()
            .copied()
            .collect();
        for number in source.index.wildcards(path, fold) {
            if Pattern::new(&source.rules[number].0).matches(path, directory, fold, &mut budget)? {
                matches.push(number);
            }
        }
        matches.sort_unstable();
        for number in matches.into_iter().rev() {
            assign(
                &source.rules[number].1,
                macro_assignments,
                &mut attributes,
                &mut budget,
            )?;
        }
    }
    Ok(attributes)
}

fn assign<'a>(
    assignments: &'a [Assignment],
    macro_assignments: impl Fn(&[u8]) -> Option<&'a [Assignment]>,
    attributes: &mut Attributes,
    budget: &mut usize,
) -> Result<(), Error> {
    let mut work = vec![assignments.iter().rev()];
    while let Some(row) = work.last_mut() {
        let Some((name, attr)) = row.next() else {
            work.pop();
            continue;
        };
        #[cfg(test)]
        glob::METADATA_WORK.with(|work| work.set(work.get() + 1));
        *budget = budget
            .checked_sub(1)
            .ok_or(Error::Limit("attribute macro expansion"))?;
        if let std::collections::btree_map::Entry::Vacant(entry) = attributes.entry(name.clone()) {
            entry.insert(attr.clone());
            if *attr == Attribute::Set
                && let Some(expansion) = macro_assignments(name)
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
        if !valid_name(name) || name.starts_with(b"builtin_") {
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
