//! Shared byte-oriented gitignore and gitattributes pattern matcher.
use super::Error;

const PATH_LIMIT: usize = 4096;
const MATCH_BUDGET: usize = 32 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Pattern<'a> {
    bytes: &'a [u8],
    anchored: bool,
    directory: bool,
}

impl<'a> Pattern<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        let directory = bytes.ends_with(b"/");
        let bytes = bytes.strip_suffix(b"/").unwrap_or(bytes);
        let anchored = bytes.contains(&b'/');
        let bytes = bytes.strip_prefix(b"/").unwrap_or(bytes);
        Self {
            bytes,
            anchored,
            directory,
        }
    }

    pub(crate) fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    pub(crate) fn anchored(&self) -> bool {
        self.anchored
    }

    pub(crate) fn directory(&self) -> bool {
        self.directory
    }

    /// Match without charging a shared cross-repository byte-product budget.
    /// `wild()` uses a polynomial-time two-vector NFA (O(|pattern| * |text|)),
    /// so callers using pre-indexed prefix/literal pruning can run safely on
    /// large repositories (e.g. 30k paths x 300 non-cone sparse patterns).
    pub(crate) fn matches_unbounded(&self, path: &[u8], directory: bool, fold: bool) -> bool {
        if self.bytes.is_empty() || (self.directory && !directory) {
            return false;
        }
        let path = if self.anchored {
            path
        } else {
            path.rsplit(|&b| b == b'/').next().unwrap_or(path)
        };
        if !self.bytes.contains(&b'*')
            && !self.bytes.contains(&b'?')
            && !self.bytes.contains(&b'[')
            && !self.bytes.contains(&b'\\')
        {
            return if fold {
                self.bytes.eq_ignore_ascii_case(path)
            } else {
                self.bytes == path
            };
        }
        if !self.anchored
            && let Some(suffix) = self.bytes.strip_prefix(b"*")
            && !suffix
                .iter()
                .any(|b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
        {
            return path.len() >= suffix.len()
                && if fold {
                    path[path.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
                } else {
                    path.ends_with(suffix)
                };
        }
        for (i, &byte) in self.bytes.iter().enumerate() {
            if matches!(byte, b'*' | b'?' | b'[' | b'\\') {
                break;
            }
            if path.get(i).is_none_or(|&b| !equal(byte, b, fold)) {
                return false;
            }
        }
        wild(self.bytes, path, fold, true)
    }

    pub(crate) fn matches(
        &self,
        path: &[u8],
        directory: bool,
        fold: bool,
        budget: &mut usize,
    ) -> Result<bool, Error> {
        if self.bytes.is_empty() || (self.directory && !directory) {
            return Ok(false);
        }
        let path = if self.anchored {
            path
        } else {
            path.rsplit(|&b| b == b'/').next().unwrap_or(path)
        };
        let cost = (path.len() + 1).saturating_mul(self.bytes.len());
        #[cfg(test)]
        METADATA_WORK.with(|work| work.set(work.get() + cost));
        *budget = budget
            .checked_sub(cost)
            .ok_or(Error::Limit("pattern matching work"))?;
        if !self.bytes.contains(&b'*')
            && !self.bytes.contains(&b'?')
            && !self.bytes.contains(&b'[')
            && !self.bytes.contains(&b'\\')
        {
            return Ok(if fold {
                self.bytes.eq_ignore_ascii_case(path)
            } else {
                self.bytes == path
            });
        }
        // Most worktree attribute rules are basename suffixes. Match
        // these directly without allocating two wildcard state vectors.
        if !self.anchored
            && let Some(suffix) = self.bytes.strip_prefix(b"*")
            && !suffix
                .iter()
                .any(|b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
        {
            return Ok(path.len() >= suffix.len()
                && if fold {
                    path[path.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
                } else {
                    path.ends_with(suffix)
                });
        }
        // Reject a mismatched literal prefix before running the full
        // matcher. Keep the original pattern for ** boundary semantics.
        for (i, &byte) in self.bytes.iter().enumerate() {
            if matches!(byte, b'*' | b'?' | b'[' | b'\\') {
                break;
            }
            if path.get(i).is_none_or(|&b| !equal(byte, b, fold)) {
                return Ok(false);
            }
        }
        Ok(wild(self.bytes, path, fold, true))
    }
}

pub(crate) fn budget() -> usize {
    MATCH_BUDGET
}

pub(super) fn validate_path(path: &[u8]) -> Result<(), Error> {
    if path.len() > PATH_LIMIT || path.split(|&b| b == b'/').count() > 128 {
        return Err(Error::Limit("worktree metadata path"));
    }
    for part in path.split(|&b| b == b'/') {
        if part.is_empty() || matches!(part, b"." | b"..") || part.contains(&0) {
            return Err(Error::Malformed("worktree metadata path"));
        }
        #[cfg(unix)]
        let mapped = if part.ends_with(b" ")
            || part.ends_with(b".")
            || part.contains(&b':')
            || part.contains(&b'\\')
        {
            // The kernel's portable tree-path policy also rejects characters
            // that are valid in Unix filenames. Substitute them solely for
            // the metadata-alias check, retaining the original bytes for I/O.
            Some(
                part.iter()
                    .enumerate()
                    .map(|(i, &b)| {
                        if matches!(b, b':' | b'\\')
                            || (i + 1 == part.len() && matches!(b, b' ' | b'.'))
                        {
                            b'_'
                        } else {
                            b
                        }
                    })
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        #[cfg(unix)]
        let part = mapped.as_deref().unwrap_or(part);
        rgit_kernel::path::validate_component(part)?;
    }
    Ok(())
}

fn equal(a: u8, b: u8, fold: bool) -> bool {
    a == b || (fold && a.eq_ignore_ascii_case(&b))
}

pub(crate) fn wild(pattern: &[u8], text: &[u8], fold: bool, pathname: bool) -> bool {
    let mut current = vec![false; text.len() + 1];
    let mut next = current.clone();
    current[0] = true;
    let mut offset = 0;
    while offset < pattern.len() {
        next.fill(false);
        let token = pattern[offset];
        offset += 1;
        match token {
            b'*' => {
                let start = offset - 1;
                while pattern.get(offset) == Some(&b'*') {
                    offset += 1;
                }
                let recursive = pathname
                    && offset - start >= 2
                    && (start == 0 || pattern[start - 1] == b'/')
                    // An escaped separator permits traversal but remains a
                    // required literal. Only an unescaped slash can disappear.
                    && (offset == pattern.len() || pattern[offset] == b'/' || pattern[offset..].starts_with(br"\/"));
                next.copy_from_slice(&current);
                if recursive && pattern.get(offset) == Some(&b'/') {
                    offset += 1;
                    let mut reachable = false;
                    for (i, &b) in text.iter().enumerate() {
                        reachable |= current[i];
                        if b == b'/' && reachable {
                            next[i + 1] = true;
                        }
                    }
                } else {
                    for (i, &b) in text.iter().enumerate() {
                        if next[i] && (!pathname || recursive || b != b'/') {
                            next[i + 1] = true;
                        }
                    }
                }
            }
            b'?' => {
                for (i, &b) in text.iter().enumerate() {
                    next[i + 1] = current[i] && (!pathname || b != b'/');
                }
            }
            b'[' => {
                let Some((class, length)) = Class::parse(&pattern[offset..]) else {
                    return false;
                };
                offset += length;
                for (i, &b) in text.iter().enumerate() {
                    next[i + 1] = current[i] && (!pathname || b != b'/') && class.matches(b, fold);
                }
            }
            mut literal => {
                if literal == b'\\' {
                    let Some(&escaped) = pattern.get(offset) else {
                        return false;
                    };
                    literal = escaped;
                    offset += 1;
                }
                for (i, &b) in text.iter().enumerate() {
                    next[i + 1] = current[i] && equal(b, literal, fold);
                }
            }
        }
        if !next.contains(&true) {
            return false;
        }
        std::mem::swap(&mut current, &mut next);
    }
    current[text.len()]
}

struct Class<'a> {
    negated: bool,
    items: Vec<Item<'a>>,
}

enum Item<'a> {
    Byte(u8),
    Range(u8, u8),
    Named(&'a [u8]),
}

impl<'a> Class<'a> {
    fn parse(bytes: &'a [u8]) -> Option<(Self, usize)> {
        let negated = matches!(bytes.first(), Some(b'!' | b'^'));
        let mut rest = &bytes[usize::from(negated)..];
        let mut items = Vec::new();
        loop {
            match rest {
                [b']', tail @ ..] if !items.is_empty() => {
                    return Some((Self { negated, items }, bytes.len() - tail.len()));
                }
                [b'[', b':', tail @ ..] => {
                    let end = tail.windows(2).position(|w| w == b":]")?;
                    let name = &tail[..end];
                    named(name, 0, false)?;
                    items.push(Item::Named(name));
                    rest = &tail[end + 2..];
                }
                _ => {
                    let (start, tail) = class_byte(rest)?;
                    if let [b'-', next, ..] = tail
                        && *next != b']'
                    {
                        let (end, remaining) = class_byte(&tail[1..])?;
                        items.push(Item::Range(start, end));
                        rest = remaining;
                    } else {
                        items.push(Item::Byte(start));
                        rest = tail;
                    }
                }
            }
        }
    }

    fn matches(&self, b: u8, fold: bool) -> bool {
        // Bracket literals compare against the folded input. Ranges also
        // test its uppercase form and retain the first byte even when reversed.
        let b = if fold { b.to_ascii_lowercase() } else { b };
        self.items.iter().any(|item| match *item {
            Item::Byte(c) => c == b,
            Item::Range(start, end) => {
                start == b
                    || (start..=end).contains(&b)
                    || (fold && (start..=end).contains(&b.to_ascii_uppercase()))
            }
            Item::Named(name) => named(name, b, fold) == Some(true),
        }) != self.negated
    }
}

fn class_byte(bytes: &[u8]) -> Option<(u8, &[u8])> {
    match bytes {
        [b'\\', b, tail @ ..] => Some((*b, tail)),
        [b'\\'] | [] => None,
        [b, tail @ ..] => Some((*b, tail)),
    }
}

fn named(name: &[u8], b: u8, fold: bool) -> Option<bool> {
    Some(match name {
        b"alnum" => b.is_ascii_alphanumeric(),
        b"alpha" => b.is_ascii_alphabetic(),
        b"blank" => matches!(b, b' ' | b'\t'),
        b"cntrl" => b.is_ascii_control(),
        b"digit" => b.is_ascii_digit(),
        b"graph" => b.is_ascii_graphic(),
        b"lower" => b.is_ascii_lowercase() || (fold && b.is_ascii_uppercase()),
        b"print" => b.is_ascii_graphic() || b == b' ',
        b"punct" => b.is_ascii_punctuation(),
        b"space" => b.is_ascii_whitespace() || b == 11,
        b"upper" => b.is_ascii_uppercase() || (fold && b.is_ascii_lowercase()),
        b"xdigit" => b.is_ascii_hexdigit(),
        _ => return None,
    })
}

pub(super) fn strip_bom(data: &[u8]) -> &[u8] {
    data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data)
}

/// Prefix lengths of the relative path's strict parent directories.
pub(super) fn parents(path: &[u8]) -> impl Iterator<Item = usize> + '_ {
    path.iter()
        .enumerate()
        .filter_map(|(i, &b)| (b == b'/').then_some(i))
}

pub(super) fn metadata_path(parent: &[u8], name: &[u8]) -> Vec<u8> {
    if parent.is_empty() {
        name.to_vec()
    } else {
        [parent, b"/", name].concat()
    }
}

/// Partition a source by path shape. Rule numbers are in source order.
/// Directory-only literals participate only when the caller names a directory.
#[derive(Default)]
pub(crate) struct RuleIndex {
    exact: std::collections::BTreeMap<Vec<u8>, [Vec<usize>; 2]>,
    basename: std::collections::BTreeMap<Vec<u8>, [Vec<usize>; 2]>,
    wildcards: Vec<usize>,
    extensions: std::collections::BTreeMap<Vec<u8>, Vec<usize>>,
}

fn extension(path: &[u8]) -> Option<&[u8]> {
    let dot = path.iter().rposition(|&b| matches!(b, b'.' | b'/'))?;
    (path[dot] == b'.').then_some(&path[dot + 1..])
}

impl RuleIndex {
    /// Merge the two sorted candidate lists in reverse source order so a
    /// later negation still wins and ignore queries can stop at the first hit.
    pub(super) fn wildcards(&self, path: &[u8], fold: bool) -> impl Iterator<Item = usize> {
        let mut all = self.wildcards.iter().rev().copied().peekable();
        let bucket = (!self.extensions.is_empty())
            .then(|| extension(path))
            .flatten()
            .and_then(|ext| {
                if fold {
                    self.extensions.get(&ext.to_ascii_lowercase())
                } else {
                    self.extensions.get(ext)
                }
            });
        let mut specific = bucket.into_iter().flatten().rev().copied().peekable();
        std::iter::from_fn(move || {
            if specific.peek() > all.peek() {
                specific.next()
            } else {
                all.next()
            }
        })
    }

    pub(super) fn insert(&mut self, body: &[u8], number: usize, fold: bool) {
        let pattern = Pattern::new(body);
        if pattern.bytes.is_empty() {
            return;
        }
        if pattern
            .bytes
            .iter()
            .any(|b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
        {
            // A plain final extension is necessary even when the stem is
            // a glob. Brackets and escapes may change the meaning of a dot.
            if !pattern.bytes.iter().any(|b| matches!(b, b'[' | b'\\'))
                && let Some(ext) = extension(pattern.bytes)
                && !ext.iter().any(|b| matches!(b, b'*' | b'?'))
            {
                let key = if fold {
                    ext.to_ascii_lowercase()
                } else {
                    ext.to_vec()
                };
                self.extensions.entry(key).or_default().push(number);
            } else {
                self.wildcards.push(number);
            }
            return;
        }
        let map = if pattern.anchored {
            &mut self.exact
        } else {
            &mut self.basename
        };
        let key = if fold {
            pattern.bytes.to_ascii_lowercase()
        } else {
            pattern.bytes.to_vec()
        };
        map.entry(key).or_default()[usize::from(pattern.directory)].push(number);
    }

    pub(super) fn literals(
        &self,
        path: &[u8],
        directory: bool,
        fold: bool,
    ) -> impl Iterator<Item = &[usize]> {
        use std::borrow::Cow;
        let path = if fold {
            Cow::Owned(path.to_ascii_lowercase())
        } else {
            Cow::Borrowed(path)
        };
        let basename = path.rsplit(|&b| b == b'/').next().unwrap_or_default();
        #[cfg(test)]
        METADATA_WORK.with(|work| work.set(work.get() + path.len() + basename.len()));
        [self.exact.get(path.as_ref()), self.basename.get(basename)]
            .into_iter()
            .flatten()
            .flat_map(move |buckets| buckets[..=usize::from(directory)].iter().map(Vec::as_slice))
    }
}

type Cached<T> = Option<(usize, std::sync::Arc<T>)>;

/// An operation observes each source once while it is cached. Bound the number
/// of cached misses as well as the total input bytes retained by batch queries.
pub(crate) struct RuleCache<T> {
    files: std::collections::BTreeMap<Vec<u8>, Cached<T>>,
    bytes: usize,
}

impl<T> Default for RuleCache<T> {
    fn default() -> Self {
        Self {
            files: Default::default(),
            bytes: 0,
        }
    }
}

impl<T> RuleCache<T> {
    pub(super) fn read(
        &mut self,
        name: &[u8],
        byte_budget: &mut usize,
        load: impl FnOnce(usize) -> Result<Option<Vec<u8>>, Error>,
        compile: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<std::sync::Arc<T>>, Error> {
        if let Some(cached) = self.files.get(name) {
            return cached
                .as_ref()
                .map(|(len, value)| {
                    charge_metadata(byte_budget, *len)?;
                    Ok(value.clone())
                })
                .transpose();
        }
        let value = load(*byte_budget)?
            .map(|bytes| {
                charge_metadata(byte_budget, bytes.len())?;
                Ok::<_, Error>((bytes.len(), std::sync::Arc::new(compile(&bytes))))
            })
            .transpose()?;
        let len = value.as_ref().map_or(0, |(len, _)| *len);
        if self.bytes + len > 2 * super::METADATA_LIMIT || self.files.len() >= 4096 {
            // Retain repository-wide sources when walking many directories.
            // Otherwise a large root source could be compiled once per group.
            self.files
                .retain(|name, _| !name.contains(&b'/') || name.starts_with(b"info/"));
            self.bytes = self.files.values().flatten().map(|(len, _)| len).sum();
        }
        self.bytes += len;
        let result = value.as_ref().map(|(_, value)| value.clone());
        self.files.insert(name.to_vec(), value);
        Ok(result)
    }
}

fn charge_metadata(budget: &mut usize, len: usize) -> Result<(), Error> {
    *budget = budget
        .checked_sub(len)
        .ok_or(Error::Limit("worktree metadata bytes"))?;
    Ok(())
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static METADATA_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn scaling_wildcard_sources() -> Result<(), Error> {
    use super::{
        attributes::{Attribute, AttributeRules, from_compiled_snapshot},
        ignore::IgnoreRules,
    };
    let work = |paths: usize, patterns: usize| -> Result<[usize; 2], Error> {
        let mut ignore = String::from("*\n");
        let mut attrs = String::from("* text\n");
        for i in 0..patterns {
            ignore.push_str(&format!("!*.ext{i:04}\n"));
            attrs.push_str(&format!("*.ext{i:04} -text\n"));
        }
        let rules = IgnoreRules::new(ignore.as_bytes(), true);
        let attributes = AttributeRules::new(attrs.as_bytes(), true, true);
        let mut totals = [0; 2];
        // Walk the buckets out of insertion order, repeating hits when
        // only the number of queries grows.
        for step in 0..paths {
            let i = (step * 17 + 3) % patterns;
            let path = format!("dir/name.EXT{i:04}");
            METADATA_WORK.set(0);
            assert!(!rules.excluded(path.as_bytes(), true, &mut budget())?);
            totals[0] += METADATA_WORK.replace(0);
            let values =
                from_compiled_snapshot(path.as_bytes(), true, Some(&attributes), |_, _| None)?;
            assert_eq!(values.get(b"text".as_slice()), Some(&Attribute::Unset));
            totals[1] += METADATA_WORK.get();
        }
        Ok(totals)
    };
    let small = work(10, 10)?;
    let large = work(100, 100)?;
    assert_eq!(work(10, 100)?, small);
    assert_eq!(work(100, 10)?, large);
    for n in [20, 40] {
        assert_eq!(work(n, n)?, small.map(|cost| cost * n / 10));
    }
    eprintln!("ignore/attribute matcher work {small:?} -> {large:?}");
    for i in 0..2 {
        crate::tenfold_budget(["ignore", "attributes"][i], small[i], large[i], 12);
    }
    Ok(())
}
