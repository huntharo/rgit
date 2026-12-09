//! Anchored worktree ignore checks, with parent exclusion (gitignore).
use std::borrow::Cow;

use super::{
    Error, METADATA_LIMIT, Repository,
    glob::{self, Pattern},
    read_optional,
};

/// The last applicable ignore rule, including a negation.
#[derive(Debug, Eq, PartialEq)]
pub struct IgnoreMatch {
    pub source: Vec<u8>,
    pub line: usize,
    pub pattern: Vec<u8>,
    pub ignored: bool,
}

impl Repository {
    /// Test a worktree-relative path using its ancestor ignore files and
    /// the common directory's info/exclude. This operation is index-independent
    /// and corresponds to git check-ignore --no-index.
    pub fn is_ignored(&self, path: &[u8], is_directory: bool) -> Result<bool, Error> {
        Ok(self
            .ignore_match(path, is_directory)?
            .is_some_and(|rule| rule.ignored))
    }

    pub fn ignore_match(
        &self,
        path: &[u8],
        is_directory: bool,
    ) -> Result<Option<IgnoreMatch>, Error> {
        let path = if is_directory {
            path.strip_suffix(b"/").unwrap_or(path)
        } else {
            path
        };
        glob::validate_path(path)?;
        let worktree = self
            .worktree
            .as_ref()
            .ok_or(Error::Unsupported("ignore rules without a worktree"))?;
        if self.config().get(b"core", None, b"excludesfile").is_some()
            || self
                .worktree_config()
                .is_some_and(|cfg| cfg.get(b"core", None, b"excludesfile").is_some())
        {
            return Err(Error::Unsupported("core.excludesFile"));
        }
        let exclude = read_optional(self.shared(), b"info/exclude", METADATA_LIMIT)?;
        let mut byte_budget = METADATA_LIMIT - exclude.as_ref().map_or(0, Vec::len);
        evaluate(
            path,
            is_directory,
            self.settings().ignore_case,
            exclude.map(Cow::Owned),
            |name| {
                let bytes = read_optional(worktree, name, byte_budget)?;
                byte_budget -= bytes.as_ref().map_or(0, Vec::len);
                Ok(bytes.map(Cow::Owned))
            },
        )
    }
}

pub(crate) fn from_snapshot<'a>(
    path: &[u8],
    is_directory: bool,
    fold: bool,
    exclude: Option<&'a [u8]>,
    mut get: impl FnMut(&[u8]) -> Option<&'a [u8]>,
) -> Result<bool, Error> {
    Ok(evaluate(
        path,
        is_directory,
        fold,
        exclude.map(Cow::Borrowed),
        |name| Ok(get(name).map(Cow::Borrowed)),
    )?
    .is_some_and(|rule| rule.ignored))
}

fn evaluate<'a>(
    path: &[u8],
    is_directory: bool,
    fold: bool,
    exclude: Option<Cow<'a, [u8]>>,
    mut read: impl FnMut(&[u8]) -> Result<Option<Cow<'a, [u8]>>, Error>,
) -> Result<Option<IgnoreMatch>, Error> {
    let mut sources = Vec::new();
    if let Some(exclude) = exclude {
        sources.push((0, b"info/exclude".to_vec(), exclude));
    }
    let mut start = 0usize;
    let mut budget = glob::budget();
    let mut result = None;
    for end in glob::parents(path).chain(std::iter::once(path.len())) {
        let parent = &path[..start.saturating_sub(1)];
        let name = glob::metadata_path(parent, b".gitignore");
        if let Some(bytes) = read(&name)? {
            sources.push((start, name, bytes));
        }
        let is_dir = end != path.len() || is_directory;
        for (base, source, rules) in sources.iter().rev() {
            if let Some((line, pattern, ignored)) =
                matching(rules, &path[*base..end], is_dir, fold, &mut budget)?
            {
                if ignored || end == path.len() {
                    result = Some(IgnoreMatch {
                        source: source.clone(),
                        line,
                        pattern: pattern.to_vec(),
                        ignored,
                    });
                }
                if ignored {
                    return Ok(result);
                }
                break;
            }
        }
        start = end + 1;
    }
    Ok(result)
}

type RuleMatch<'a> = (usize, &'a [u8], bool);

fn matching<'a>(
    data: &'a [u8],
    path: &[u8],
    dir: bool,
    fold: bool,
    budget: &mut usize,
) -> Result<Option<RuleMatch<'a>>, Error> {
    let data = glob::strip_bom(data);
    let count = data.iter().filter(|&&byte| byte == b'\n').count() + 1;
    for (offset, line) in data.rsplit(|&b| b == b'\n').enumerate() {
        let pattern = trim_line(line);
        if pattern.is_empty() || pattern[0] == b'#' {
            continue;
        }
        let (body, ignored) = match pattern.strip_prefix(b"!") {
            Some(pattern) => (pattern, false),
            None => (pattern, true),
        };
        if Pattern::new(body).matches(path, dir, fold, budget)? {
            return Ok(Some((count - offset, pattern, ignored)));
        }
    }
    Ok(None)
}

pub(crate) fn trim_line(line: &[u8]) -> &[u8] {
    let mut line = line.strip_suffix(b"\r").unwrap_or(line);
    while let Some(prefix) = line.strip_suffix(b" ") {
        if prefix.iter().rev().take_while(|&&b| b == b'\\').count() % 2 != 0 {
            break;
        }
        line = prefix;
    }
    line
}
