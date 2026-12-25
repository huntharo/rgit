//! Git pathspecs: magic signatures, wildmatch globs and attribute filters.
//!
//! The command line resolves each argument against the current directory with
//! [`Pathspec::parse`] and hands repository operations a top-relative
//! *canonical* form. A canonical item without magic is the joined path itself
//! (exactly what literal pathspecs have always been); any other item is
//! `:(magic,...,prefix:N)pattern`, where `prefix:N` records how many leading
//! pattern bytes came from the current directory and therefore match
//! literally and case-sensitively. Operations compile canonical items with
//! [`Pathspecs::new`] and never consult the environment.
//!
//! Matching is byte-preserving and bounded: glob items use the shared
//! dynamic-programming wildmatch in `store::glob`, whose work is
//! `O(pattern × path)` with no backtracking, so hostile patterns such as
//! `a*a*a*…b` cannot trigger exponential time.

use std::{cell::RefCell, collections::BTreeMap, fmt};

use crate::{
    Error,
    store::{
        self,
        attributes::{Attribute, AttributeCache, valid_name},
    },
};

/// Longest accepted pathspec argument, in bytes.
pub const PATTERN_LIMIT: usize = 4096;

/// Global pathspec settings from `GIT_{LITERAL,GLOB,NOGLOB,ICASE}_PATHSPECS`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Defaults {
    pub literal: bool,
    pub glob: bool,
    pub noglob: bool,
    pub icase: bool,
}

impl Defaults {
    /// Refuse the combinations C Git refuses.
    pub fn validate(&self) -> Result<(), PathspecError> {
        if self.glob && self.noglob {
            return Err(PathspecError::new(
                "global 'glob' and 'noglob' pathspec settings are incompatible",
            ));
        }
        if self.literal && (self.glob || self.noglob || self.icase) {
            return Err(PathspecError::new(
                "global 'literal' pathspec setting is incompatible with all other global \
                 pathspec settings",
            ));
        }
        Ok(())
    }
}

/// A refused pathspec; the message matches C Git's wording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathspecError {
    message: String,
    /// The argument lexically leaves the worktree (`..` past the root).
    pub outside: bool,
}

impl PathspecError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            outside: false,
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for PathspecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PathspecError {}

impl From<PathspecError> for Error {
    fn from(error: PathspecError) -> Self {
        Error::Other(Box::new(error))
    }
}

/// Magic words, in C Git's canonical order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Magic {
    pub top: bool,
    pub literal: bool,
    pub glob: bool,
    pub icase: bool,
    pub exclude: bool,
}

/// One `attr:` requirement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttrRequirement {
    Set(Vec<u8>),
    Unset(Vec<u8>),
    Unspecified(Vec<u8>),
    Value(Vec<u8>, Vec<u8>),
}

impl AttrRequirement {
    fn holds(&self, values: &BTreeMap<Vec<u8>, Attribute>) -> bool {
        match self {
            Self::Set(name) => values.get(name) == Some(&Attribute::Set),
            Self::Unset(name) => values.get(name) == Some(&Attribute::Unset),
            Self::Unspecified(name) => {
                matches!(values.get(name), None | Some(Attribute::Unspecified))
            }
            Self::Value(name, value) => {
                matches!(values.get(name), Some(Attribute::Value(actual)) if actual == value)
            }
        }
    }
}

/// A parsed pathspec item, resolved to a top-relative pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pathspec {
    /// The argument as given, for messages.
    pub original: Vec<u8>,
    pub magic: Magic,
    /// The raw (still escaped) `attr:` text, for the canonical form.
    attr_source: Option<Vec<u8>>,
    pub attrs: Vec<AttrRequirement>,
    /// Top-relative pattern; empty names the whole tree. A trailing `/`
    /// requires a directory.
    pub pattern: Vec<u8>,
    /// Leading pattern bytes contributed by the current directory.
    pub prefix_len: usize,
    /// A literal name this platform cannot store (for example `a:b` on
    /// Windows): harmless, but it can never match a worktree path.
    unmatchable: bool,
}

/// Bytes that end short-form magic without being magic.
fn short_magic(byte: u8) -> Option<Option<u8>> {
    match byte {
        b'/' | b'!' | b'^' => Some(Some(byte)),
        b'"' | b'#' | b'%' | b'&' | b'\'' | b',' | b'-' | b';' | b'<' | b'=' | b'>' | b'@'
        | b'_' | b'`' | b'~' => Some(None),
        _ => None,
    }
}

fn has_wildcard(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
}

fn show(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

impl Pathspec {
    /// Parse one command-line argument relative to the worktree `prefix`
    /// (`/`-separated, no trailing slash; empty at the root).
    pub fn parse(raw: &[u8], prefix: &[u8], defaults: &Defaults) -> Result<Self, PathspecError> {
        defaults.validate()?;
        if raw.len() > PATTERN_LIMIT {
            return Err(PathspecError::new(format!(
                "pathspec '{}…' is longer than {PATTERN_LIMIT} bytes",
                show(&raw[..64])
            )));
        }
        if raw.contains(&0) {
            return Err(PathspecError::new("pathspec contains a NUL byte"));
        }
        let mut magic = Magic::default();
        let mut attr_source = None;
        let mut attrs = Vec::new();
        let mut explicit_prefix = None;
        let body: &[u8] = if defaults.literal {
            magic.literal = true;
            raw
        } else if let Some(rest) = raw.strip_prefix(b":(") {
            let end = rest.iter().position(|&b| b == b')').ok_or_else(|| {
                PathspecError::new(format!(
                    "Missing ')' at the end of pathspec magic in '{}'",
                    show(raw)
                ))
            })?;
            for word in split_unescaped(&rest[..end]) {
                match word {
                    b"" => {}
                    b"top" => magic.top = true,
                    b"literal" => magic.literal = true,
                    b"glob" => magic.glob = true,
                    b"icase" => magic.icase = true,
                    b"exclude" => magic.exclude = true,
                    _ if word.starts_with(b"attr:") => {
                        if attr_source.is_some() {
                            return Err(PathspecError::new(
                                "Only one 'attr:' specification is allowed.",
                            ));
                        }
                        let spec = &word[5..];
                        attrs = parse_attrs(spec, end_is_escaped(spec))?;
                        attr_source = Some(spec.to_vec());
                    }
                    _ if word.starts_with(b"prefix:") => {
                        let digits = &word[7..];
                        let value = std::str::from_utf8(digits)
                            .ok()
                            .filter(|text| !text.is_empty())
                            .and_then(|text| text.parse::<usize>().ok())
                            .ok_or_else(|| {
                                PathspecError::new("invalid parameter for pathspec magic 'prefix'")
                            })?;
                        explicit_prefix = Some(value);
                    }
                    _ => {
                        return Err(PathspecError::new(format!(
                            "Invalid pathspec magic '{}' in '{}'",
                            show(word),
                            show(raw)
                        )));
                    }
                }
            }
            &rest[end + 1..]
        } else if let Some(rest) = raw.strip_prefix(b":") {
            let mut offset = 0;
            while let Some(&byte) = rest.get(offset) {
                if byte == b':' {
                    offset += 1;
                    break;
                }
                match short_magic(byte) {
                    Some(Some(b'/')) => magic.top = true,
                    Some(Some(_)) => magic.exclude = true,
                    Some(None) => {
                        return Err(PathspecError::new(format!(
                            "Unimplemented pathspec magic '{}' in '{}'",
                            char::from(byte),
                            show(raw)
                        )));
                    }
                    None => break,
                }
                offset += 1;
            }
            &rest[offset..]
        } else {
            raw
        };
        if magic.glob && magic.literal {
            return Err(PathspecError::new(format!(
                "{}: 'literal' and 'glob' are incompatible",
                show(raw)
            )));
        }
        if !magic.glob && !magic.literal {
            magic.glob = defaults.glob;
            magic.literal = defaults.noglob;
        }
        magic.icase |= defaults.icase;

        let (pattern, prefix_len) = if let Some(prefix_len) = explicit_prefix {
            // Canonical input: already top-relative.
            if prefix_len > body.len() {
                return Err(PathspecError::new(
                    "invalid parameter for pathspec magic 'prefix'",
                ));
            }
            (body.to_vec(), prefix_len)
        } else {
            let base = if magic.top { &b""[..] } else { prefix };
            join(base, body).map_err(|()| PathspecError {
                message: format!("{}: '{}' is outside repository", show(raw), show(raw)),
                outside: true,
            })?
        };
        Ok(Self {
            original: raw.to_vec(),
            magic,
            attr_source,
            attrs,
            pattern,
            prefix_len,
            unmatchable: false,
        })
    }

    /// Whether this item behaves exactly like a literal path for operations
    /// that predate pathspec magic.
    pub fn is_plain(&self) -> bool {
        let Magic {
            top: _,
            literal,
            glob,
            icase,
            exclude,
        } = self.magic;
        !(literal || glob || icase || exclude || self.attr_source.is_some())
            && !self.pattern.starts_with(b":")
            && (self.prefix_len == 0 || !has_wildcard(&self.pattern[self.prefix_len..]))
            && !has_wildcard(&self.pattern[..self.prefix_len])
    }

    /// The top-relative form operations accept: the plain joined path, or
    /// `:(magic,prefix:N)pattern`.
    pub fn canonical(&self) -> Vec<u8> {
        if self.is_plain() {
            return if self.pattern.is_empty() {
                b".".to_vec()
            } else {
                self.pattern.clone()
            };
        }
        let mut words: Vec<Vec<u8>> = Vec::new();
        for (on, word) in [
            (self.magic.literal, &b"literal"[..]),
            (self.magic.glob, b"glob"),
            (self.magic.icase, b"icase"),
            (self.magic.exclude, b"exclude"),
        ] {
            if on {
                words.push(word.to_vec());
            }
        }
        if let Some(attr) = &self.attr_source {
            words.push([b"attr:", attr.as_slice()].concat());
        }
        words.push(format!("prefix:{}", self.prefix_len).into_bytes());
        [b":(", words.join(&b',').as_slice(), b")", &self.pattern].concat()
    }

    /// Magic names this item uses that an operation may refuse, with their
    /// short-form mnemonic.
    pub fn magic_names(&self) -> Vec<(&'static str, Option<char>)> {
        let mut names = Vec::new();
        if self.magic.icase {
            names.push(("icase", None));
        }
        if self.magic.glob {
            names.push(("glob", None));
        }
        if self.attr_source.is_some() {
            names.push(("attr", None));
        }
        if self.magic.exclude {
            names.push(("exclude", Some('!')));
        }
        names
    }

    /// Whether the pattern uses wildcards that this item interprets.
    pub fn has_wildcards(&self) -> bool {
        !self.magic.literal && has_wildcard(&self.pattern[self.prefix_len..])
    }

    fn literal_matches(&self, path: &[u8]) -> Option<MatchKind> {
        let pattern = &self.pattern;
        if pattern.is_empty() {
            return Some(MatchKind::Leading);
        }
        let fold = self.magic.icase;
        let prefix = self.prefix_len.min(pattern.len());
        if path.len() < prefix || path[..prefix] != pattern[..prefix] {
            return None;
        }
        let eq = |a: &[u8], b: &[u8]| {
            if fold {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        };
        let (pattern, path) = (&pattern[prefix..], &path[prefix..]);
        if let Some(directory) = pattern.strip_suffix(b"/") {
            if path.len() > directory.len()
                && eq(&path[..directory.len()], directory)
                && path[directory.len()] == b'/'
            {
                return Some(MatchKind::Leading);
            }
            return None;
        }
        if eq(path, pattern) {
            return Some(MatchKind::Exact);
        }
        if path.len() > pattern.len()
            && eq(&path[..pattern.len()], pattern)
            && path[pattern.len()] == b'/'
        {
            return Some(MatchKind::Leading);
        }
        None
    }

    /// Whether this item names nothing this platform can store; it then
    /// selects no path and gives `add` nothing to look up on disk.
    pub fn is_unmatchable(&self) -> bool {
        self.unmatchable
    }

    /// Match one file path, ignoring attribute requirements.
    fn match_path(&self, path: &[u8]) -> Option<MatchKind> {
        #[cfg(test)]
        record_match_work(1 + self.pattern.len().min(path.len()));
        if self.unmatchable {
            return None;
        }
        if let Some(kind) = self.literal_matches(path) {
            return Some(kind);
        }
        if !self.has_wildcards() {
            return None;
        }
        let prefix = self.prefix_len;
        if path.len() < prefix || path[..prefix] != self.pattern[..prefix] {
            return None;
        }
        #[cfg(test)]
        record_match_work(
            (self.pattern.len() - prefix + 1).saturating_mul(path.len() - prefix + 1),
        );
        store::glob::wild(
            &self.pattern[prefix..],
            &path[prefix..],
            self.magic.icase,
            self.magic.glob,
        )
        .then_some(MatchKind::Wildcard)
    }

    /// Tree-walk matching (history and tree diffs): as [`Self::match_path`],
    /// and also where leading directories of the path equal the pattern's
    /// leading bytes literally and the glob matches the remainder, as C Git's
    /// tree walk compares entry names it has descended through.
    fn match_tree_path(&self, path: &[u8]) -> Option<MatchKind> {
        if let Some(kind) = self.match_path(path) {
            return Some(kind);
        }
        if !self.has_wildcards() {
            return None;
        }
        let pattern = &self.pattern;
        if path.len() < self.prefix_len || path[..self.prefix_len] != pattern[..self.prefix_len] {
            return None;
        }
        for (at, _) in path.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
            let end = at + 1;
            if end <= self.prefix_len || end >= pattern.len() {
                continue;
            }
            let dir_matches = if self.magic.icase {
                path[self.prefix_len..end].eq_ignore_ascii_case(&pattern[self.prefix_len..end])
            } else {
                path[self.prefix_len..end] == pattern[self.prefix_len..end]
            };
            if !dir_matches {
                continue;
            }
            if store::glob::wild(
                &pattern[end..],
                &path[end..],
                self.magic.icase,
                self.magic.glob,
            ) {
                return Some(MatchKind::Wildcard);
            }
        }
        None
    }

    /// Whether this item selects the whole directory `dir` (no trailing
    /// slash), as untracked-directory collapsing needs.
    fn match_directory(&self, dir: &[u8]) -> bool {
        if self.unmatchable {
            return false;
        }
        let pattern = &self.pattern;
        if pattern.is_empty() {
            return true;
        }
        let trimmed = pattern.strip_suffix(b"/").unwrap_or(pattern);
        let fold = self.magic.icase;
        let prefix = self.prefix_len.min(trimmed.len());
        if dir.len() >= prefix && dir[..prefix] == trimmed[..prefix] {
            let (left, right) = (&dir[prefix..], &trimmed[prefix..]);
            let covered = if fold {
                left.eq_ignore_ascii_case(right)
                    || (left.len() > right.len()
                        && left[..right.len()].eq_ignore_ascii_case(right)
                        && left[right.len()] == b'/')
            } else {
                left == right
                    || (left.len() > right.len()
                        && &left[..right.len()] == right
                        && left[right.len()] == b'/')
            };
            if covered {
                return true;
            }
        }
        if self.has_wildcards() && !pattern.ends_with(b"/") {
            let with_slash = [dir, b"/"].concat();
            let prefix = self.prefix_len;
            return with_slash.len() >= prefix
                && with_slash[..prefix] == pattern[..prefix]
                && store::glob::wild(
                    &pattern[prefix..],
                    &with_slash[prefix..],
                    self.magic.icase,
                    self.magic.glob,
                );
        }
        false
    }

    /// Whether some path strictly below directory `dir` could match (used
    /// to prune tree walks). Conservative for wildcard items.
    fn may_match_below(&self, dir: &[u8]) -> bool {
        let pattern = &self.pattern;
        let wildcards = self.has_wildcards();
        let literal_end = if wildcards {
            pattern[self.prefix_len..]
                .iter()
                .position(|b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
                .map_or(pattern.len(), |at| at + self.prefix_len)
        } else {
            pattern.len()
        };
        let literal = &pattern[..literal_end];
        let dir_slash = [dir, b"/"].concat();
        let eq = |a: &[u8], b: &[u8], from: usize| {
            let from = from.min(a.len()).min(b.len());
            a[..from] == b[..from]
                && if self.magic.icase {
                    a[from..].eq_ignore_ascii_case(&b[from..])
                } else {
                    a[from..] == b[from..]
                }
        };
        if wildcards {
            let common = literal.len().min(dir_slash.len());
            eq(&literal[..common], &dir_slash[..common], self.prefix_len)
        } else {
            let ancestor = literal.strip_suffix(b"/").unwrap_or(literal);
            // The item names an ancestor (or the root), so it covers `dir`.
            let covers = ancestor.is_empty()
                || (dir_slash.len() > ancestor.len() + 1
                    && dir_slash[ancestor.len()] == b'/'
                    && eq(&dir_slash[..ancestor.len()], ancestor, self.prefix_len));
            covers
                || (literal.len() >= dir_slash.len()
                    && eq(&literal[..dir_slash.len()], &dir_slash, self.prefix_len))
        }
    }
}

/// How a path matched an include item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchKind {
    /// The item names exactly this path.
    Exact,
    /// The item names a leading directory of this path.
    Leading,
    /// A wildcard pattern matched the whole path.
    Wildcard,
}

/// A successful match against a set of pathspecs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Matched {
    /// Position of the include item in the compiled list.
    pub item: usize,
    pub kind: MatchKind,
}

fn split_unescaped(bytes: &[u8]) -> Vec<&[u8]> {
    let mut words = Vec::new();
    let mut start = 0;
    let mut escaped = false;
    for (at, &byte) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b',' {
            words.push(&bytes[start..at]);
            start = at + 1;
        }
    }
    words.push(&bytes[start..]);
    words
}

/// Whether the attr text ends in an unpaired backslash, which escapes the
/// closing `)` of the magic in C Git's reading.
fn end_is_escaped(spec: &[u8]) -> bool {
    spec.iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 1
}

/// Builds one requirement from an attribute name.
type AttrConstructor = fn(Vec<u8>) -> AttrRequirement;

fn parse_attrs(spec: &[u8], escaped_close: bool) -> Result<Vec<AttrRequirement>, PathspecError> {
    let fields: Vec<&[u8]> = spec
        .split(|&b| b == b' ')
        .filter(|field| !field.is_empty())
        .collect();
    if fields.is_empty() {
        return Err(PathspecError::new("attr spec must not be empty"));
    }
    let mut result = Vec::new();
    let last = fields.len() - 1;
    for (number, field) in fields.into_iter().enumerate() {
        let (name, requirement, valued): (&[u8], AttrConstructor, bool) =
            if let Some(name) = field.strip_prefix(b"-") {
                (name, AttrRequirement::Unset, false)
            } else if let Some(name) = field.strip_prefix(b"!") {
                (name, AttrRequirement::Unspecified, false)
            } else {
                (field, AttrRequirement::Set, true)
            };
        let (name, value) = match name.iter().position(|&b| b == b'=') {
            Some(at) if valued => (&name[..at], Some(&name[at + 1..])),
            _ => (name, None),
        };
        if !valid_name(name) {
            return Err(PathspecError::new(format!(
                "invalid attribute name {}",
                show(name)
            )));
        }
        let Some(raw) = value else {
            result.push(requirement(name.to_vec()));
            continue;
        };
        let mut value = Vec::with_capacity(raw.len());
        let mut bytes = raw.iter();
        while let Some(&byte) = bytes.next() {
            let byte = if byte == b'\\' {
                match bytes.next() {
                    Some(&escaped) => escaped,
                    None if number == last && escaped_close => b')',
                    None => b'\\',
                }
            } else {
                byte
            };
            if !(byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b',')) {
                return Err(PathspecError::new(format!(
                    "cannot use '{}' for value matching",
                    char::from(byte)
                )));
            }
            value.push(byte);
        }
        result.push(AttrRequirement::Value(name.to_vec(), value));
    }
    Ok(result)
}

/// Lexically join `path` onto `prefix`; `..` may not leave the worktree.
/// Returns the joined pattern and how many leading bytes came from `prefix`.
fn join(prefix: &[u8], path: &[u8]) -> Result<(Vec<u8>, usize), ()> {
    let mut parts: Vec<&[u8]> = prefix
        .split(|&byte| byte == b'/')
        .filter(|part| !part.is_empty())
        .collect();
    let mut from_prefix = parts.len();
    let directory = path.ends_with(b"/");
    let separators: &[u8] = if cfg!(windows) { b"/\\" } else { b"/" };
    for part in path.split(|byte| separators.contains(byte)) {
        match part {
            b"" | b"." => {}
            b".." => {
                parts.pop().ok_or(())?;
                from_prefix = from_prefix.min(parts.len());
            }
            part => parts.push(part),
        }
    }
    let mut joined = parts.join(&b'/');
    let prefix_len = if from_prefix == 0 {
        0
    } else {
        let bytes: usize = parts[..from_prefix].iter().map(|part| part.len()).sum();
        (bytes + from_prefix).min(joined.len())
    };
    if directory && !joined.is_empty() {
        joined.push(b'/');
    }
    Ok((joined, prefix_len))
}

/// A compiled list of canonical pathspecs (see the module documentation).
pub struct Pathspecs<'r> {
    items: Vec<Pathspec>,
    repo: Option<&'r store::Repository>,
    attributes: RefCell<AttributeCache>,
}

impl fmt::Debug for Pathspecs<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pathspecs")
            .field("items", &self.items)
            .finish_non_exhaustive()
    }
}

impl<'r> Pathspecs<'r> {
    /// Compile canonical items. `attr:` magic is refused; use
    /// [`Pathspecs::with_attributes`] where a worktree is available.
    pub fn new(specs: &[Vec<u8>]) -> Result<Self, Error> {
        let items = compile_items(specs)?;
        if items.iter().any(|item| !item.attrs.is_empty()) {
            return Err(Error::UnsupportedCapability(
                "attr pathspec magic for this command",
            ));
        }
        Ok(Self {
            items,
            repo: None,
            attributes: RefCell::default(),
        })
    }

    /// Compile canonical items, evaluating `attr:` magic against the
    /// repository's worktree and `info/attributes`.
    pub(crate) fn with_attributes(
        repo: &'r store::Repository,
        specs: &[Vec<u8>],
    ) -> Result<Self, Error> {
        let items = compile_items(specs)?;
        Ok(Self {
            items,
            repo: Some(repo),
            attributes: RefCell::default(),
        })
    }

    /// No item was given: everything matches.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn items(&self) -> &[Pathspec] {
        &self.items
    }

    /// Whether any item carries `attr:` requirements.
    pub fn has_attributes(&self) -> bool {
        self.items.iter().any(|item| !item.attrs.is_empty())
    }

    /// Whether any item uses magic or wildcards beyond literal paths.
    pub fn has_magic(&self) -> bool {
        self.items.iter().any(|item| !item.is_plain())
    }

    fn attrs_hold(&self, item: &Pathspec, path: &[u8]) -> Result<bool, Error> {
        if item.attrs.is_empty() {
            return Ok(true);
        }
        let Some(repo) = self.repo else {
            return Err(Error::UnsupportedCapability(
                "attr pathspec magic for this command",
            ));
        };
        let (values, _) = self
            .attributes
            .borrow_mut()
            .query(repo, path, false, |_| Ok(None))?;
        Ok(item
            .attrs
            .iter()
            .all(|requirement| requirement.holds(&values)))
    }

    /// Match a file path: some include item must match and no exclude item.
    /// With only exclude items, every path is included.
    pub fn matches(&self, path: &[u8]) -> Result<Option<Matched>, Error> {
        self.matches_marking(path, &mut [])
    }

    /// Like [`Pathspecs::matches`], also setting `hits[i]` for every include
    /// item `i` that selected the path (for "did not match" reports).
    pub fn matches_marking(
        &self,
        path: &[u8],
        hits: &mut [bool],
    ) -> Result<Option<Matched>, Error> {
        self.matches_by(path, hits, Pathspec::match_path)
    }

    /// Match a path found by walking trees (`log`, `diff-tree`).
    pub fn matches_in_tree(&self, path: &[u8]) -> Result<bool, Error> {
        Ok(self
            .matches_by(path, &mut [], Pathspec::match_tree_path)?
            .is_some())
    }

    fn matches_by(
        &self,
        path: &[u8],
        hits: &mut [bool],
        matcher: fn(&Pathspec, &[u8]) -> Option<MatchKind>,
    ) -> Result<Option<Matched>, Error> {
        if self.items.is_empty() {
            return Ok(Some(Matched {
                item: 0,
                kind: MatchKind::Leading,
            }));
        }
        let mut found: Option<Matched> = None;
        let mut includes = false;
        let mut matched = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            if item.magic.exclude {
                continue;
            }
            includes = true;
            if let Some(kind) = matcher(item, path)
                && self.attrs_hold(item, path)?
            {
                matched.push(index);
                // Prefer a non-directory match for recursion checks.
                if found.is_none_or(|best| {
                    best.kind == MatchKind::Leading && kind != MatchKind::Leading
                }) {
                    found = Some(Matched { item: index, kind });
                }
            }
        }
        if !includes {
            found = Some(Matched {
                item: usize::MAX,
                kind: MatchKind::Leading,
            });
        }
        let Some(found) = found else {
            return Ok(None);
        };
        for item in self.items.iter().filter(|item| item.magic.exclude) {
            if matcher(item, path).is_some() && self.attrs_hold(item, path)? {
                return Ok(None);
            }
        }
        for index in matched {
            if let Some(hit) = hits.get_mut(index) {
                *hit = true;
            }
        }
        Ok(Some(found))
    }

    pub(crate) fn unmatched_indices(&self, hits: &[bool]) -> Vec<usize> {
        self.items
            .iter()
            .zip(hits)
            .enumerate()
            .filter_map(|(i, (item, hit))| (!item.magic.exclude && !hit).then_some(i))
            .collect()
    }

    /// The first include item no path selected, given the hits recorded by
    /// [`Pathspecs::matches_marking`].
    pub fn first_unmatched(&self, hits: &[bool]) -> Option<&Pathspec> {
        self.items
            .iter()
            .zip(hits)
            .find(|(item, hit)| !item.magic.exclude && !**hit)
            .map(|(item, _)| item)
    }

    /// Whether a path is selected by a set compiled with [`Pathspecs::new`],
    /// which cannot fail because it holds no `attr:` items.
    pub fn select(&self, path: &[u8]) -> bool {
        self.matches(path).ok().flatten().is_some()
    }

    /// A filter-friendly matcher that defers attribute lookup errors to
    /// [`Selector::check`].
    pub(crate) fn selector(&self) -> Selector<'_, 'r> {
        Selector {
            specs: self,
            error: RefCell::new(None),
        }
    }

    /// Convenience: whether a file path is selected.
    pub fn is_match(&self, path: &[u8]) -> Result<bool, Error> {
        Ok(self.matches(path)?.is_some())
    }

    /// Whether the whole directory `dir` is selected (for collapsed
    /// untracked directories).
    pub fn matches_directory(&self, dir: &[u8]) -> Result<bool, Error> {
        if self.items.is_empty() {
            return Ok(true);
        }
        let mut includes = false;
        let mut selected = false;
        for item in &self.items {
            if item.magic.exclude {
                continue;
            }
            includes = true;
            // `attr:` items select files one by one; C Git never collapses
            // an untracked directory for them.
            if item.attrs.is_empty() && item.match_directory(dir) {
                selected = true;
                break;
            }
        }
        if includes && !selected {
            return Ok(false);
        }
        for item in self.items.iter().filter(|item| item.magic.exclude) {
            if item.match_directory(dir) && self.attrs_hold(item, dir)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether a walk must enter directory `dir`: some include item selects
    /// it whole or may select something below it. Conservative.
    pub fn may_select_within(&self, dir: &[u8]) -> bool {
        let mut includes = self
            .items
            .iter()
            .filter(|item| !item.magic.exclude)
            .peekable();
        includes.peek().is_none()
            || includes.any(|item| item.may_match_below(dir) || item.match_directory(dir))
    }

    /// C Git evaluates `attr:` items against each wholly untracked directory
    /// it enters: such a directory is entered only if some include item
    /// without attributes may select below it, or an item's attributes hold
    /// for the directory itself.
    pub fn admits_untracked_directory(&self, dir: &[u8]) -> Result<bool, Error> {
        let mut includes = false;
        for item in self.items.iter().filter(|item| !item.magic.exclude) {
            includes = true;
            if !(item.may_match_below(dir) || item.match_directory(dir)) {
                continue;
            }
            if item.attrs.is_empty() || self.attrs_hold(item, dir)? {
                return Ok(true);
            }
        }
        Ok(!includes)
    }

    /// Whether any path below `dir` could be selected; conservative.
    pub fn may_match_below(&self, dir: &[u8]) -> bool {
        let mut includes = self
            .items
            .iter()
            .filter(|item| !item.magic.exclude)
            .peekable();
        includes.peek().is_none() || includes.any(|item| item.may_match_below(dir))
    }
}

/// See [`Pathspecs::selector`].
pub(crate) struct Selector<'s, 'r> {
    specs: &'s Pathspecs<'r>,
    error: RefCell<Option<Error>>,
}

impl Selector<'_, '_> {
    pub(crate) fn select(&self, path: &[u8]) -> bool {
        match self.specs.matches(path) {
            Ok(found) => found.is_some(),
            Err(error) => {
                self.error.borrow_mut().get_or_insert(error);
                false
            }
        }
    }

    /// Surface the first error any selection hit.
    pub(crate) fn check(&self) -> Result<(), Error> {
        match self.error.borrow_mut().take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

fn compile_items(specs: &[Vec<u8>]) -> Result<Vec<Pathspec>, Error> {
    let mut items = Vec::with_capacity(specs.len());
    for spec in specs {
        let item = if spec.starts_with(b":") {
            Pathspec::parse(spec, b"", &Defaults::default())?
        } else {
            let pattern = if spec.as_slice() == b"." {
                Vec::new()
            } else {
                spec.clone()
            };
            Pathspec {
                original: spec.clone(),
                magic: Magic::default(),
                attr_source: None,
                attrs: Vec::new(),
                pattern,
                prefix_len: 0,
                unmatchable: false,
            }
        };
        let mut item = item;
        item.unmatchable = !validate_item(&item)?;
        items.push(item);
    }
    Ok(items)
}

/// Reject paths that could never name a tracked entry safely: `.git`
/// aliases, `.`/`..` components and empty components in the literal part.
/// Returns whether the item can match at all on this platform.
fn validate_item(item: &Pathspec) -> Result<bool, Error> {
    let pattern = item.pattern.strip_suffix(b"/").unwrap_or(&item.pattern);
    if pattern.is_empty() {
        return Ok(true);
    }
    let literal = if item.has_wildcards() {
        let first = pattern[item.prefix_len.min(pattern.len())..]
            .iter()
            .position(|b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
            .map_or(pattern.len(), |at| at + item.prefix_len);
        match pattern[..first].iter().rposition(|&b| b == b'/') {
            Some(slash) => &pattern[..slash],
            None => return Ok(true),
        }
    } else {
        pattern
    };
    if literal.is_empty() {
        return Ok(true);
    }
    if item.is_plain() {
        // Literal paths keep the platform filename policy they always had.
        crate::inspection::validate_path(literal)?;
        return Ok(true);
    }
    // A magic item only has to be safe: `.git` aliases, `.`/`..` and empty
    // components refuse. A name this platform cannot store (`:` and `\` on
    // Windows, as in `GIT_LITERAL_PATHSPECS=1 ':(glob)*.c'`) is harmless and
    // simply matches nothing, as in C Git.
    if crate::inspection::validate_git_path(literal).is_ok() {
        return Ok(true);
    }
    let portable: Vec<u8> = literal
        .iter()
        .map(|&byte| {
            if matches!(byte, b':' | b'\\') {
                b'_'
            } else {
                byte
            }
        })
        .collect();
    crate::inspection::validate_git_path(&portable)?;
    Ok(false)
}

#[cfg(test)]
thread_local! {
    static MATCH_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn record_match_work(units: usize) {
    MATCH_WORK.with(|work| work.set(work.get().saturating_add(units)));
}

#[cfg(test)]
fn reset_match_work() {
    MATCH_WORK.with(|work| work.set(0));
}

#[cfg(test)]
fn take_match_work() -> usize {
    MATCH_WORK.with(|work| work.replace(0))
}

#[cfg(test)]
mod tests;
