//! Anchored worktree ignore checks, with parent exclusion (gitignore).
use super::{
    Error, METADATA_LIMIT, Repository,
    glob::{self, Pattern},
    read_optional,
};

impl Repository {
    /// Test a worktree-relative path using its ancestor ignore files and
    /// the common directory's info/exclude. This operation is index-independent
    /// and corresponds to git check-ignore --no-index.
    pub fn is_ignored(&self, path: &[u8], is_directory: bool) -> Result<bool, Error> {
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
        let mut sources = Vec::new();
        let mut byte_budget = METADATA_LIMIT;
        if let Some(exclude) = read_optional(self.shared(), b"info/exclude", byte_budget)? {
            byte_budget -= exclude.len();
            sources.push((0, exclude));
        }
        let mut start = 0usize;
        let mut budget = glob::budget();
        let fold = self.settings().ignore_case;
        for end in glob::parents(path).chain(std::iter::once(path.len())) {
            let parent = &path[..start.saturating_sub(1)];
            let name = glob::metadata_path(parent, b".gitignore");
            if let Some(bytes) = read_optional(worktree, &name, byte_budget)? {
                byte_budget -= bytes.len();
                sources.push((start, bytes));
            }
            let is_dir = end != path.len() || is_directory;
            let mut ignored = false;
            for (base, rules) in sources.iter().rev() {
                if let Some(decision) =
                    matching(rules, &path[*base..end], is_dir, fold, &mut budget)?
                {
                    ignored = decision;
                    break;
                }
            }
            if ignored {
                return Ok(true);
            }
            start = end + 1;
        }
        Ok(false)
    }
}

fn matching(
    data: &[u8],
    path: &[u8],
    dir: bool,
    fold: bool,
    budget: &mut usize,
) -> Result<Option<bool>, Error> {
    for line in glob::strip_bom(data).rsplit(|&b| b == b'\n') {
        let pattern = trim_line(line);
        if pattern.is_empty() || pattern[0] == b'#' {
            continue;
        }
        let (pattern, ignored) = match pattern.strip_prefix(b"!") {
            Some(pattern) => (pattern, false),
            None => (pattern, true),
        };
        if Pattern::new(pattern).matches(path, dir, fold, budget)? {
            return Ok(Some(ignored));
        }
    }
    Ok(None)
}

fn trim_line(line: &[u8]) -> &[u8] {
    let mut line = line.strip_suffix(b"\r").unwrap_or(line);
    while let Some(prefix) = line.strip_suffix(b" ") {
        if prefix.iter().rev().take_while(|&&b| b == b'\\').count() % 2 != 0 {
            break;
        }
        line = prefix;
    }
    line
}
