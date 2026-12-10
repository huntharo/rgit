//! Repository-relative status pathspecs.
//!
//! Callers resolve each argument against the current directory first. A
//! literal item matches the named path and everything below it. An item with
//! a wildcard (`*`, `?`, `[` or `\`) uses Git's default pathspec matching, in
//! which `*` also matches `/`. Exclusion items remove matches. An empty list
//! matches everything.

use crate::store::glob::wild;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathspecItem {
    /// Repository-relative bytes. An empty item names the whole worktree.
    pub path: Vec<u8>,
    pub exclude: bool,
    /// Match the bytes literally even if they contain wildcard characters.
    pub literal: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Pathspec {
    items: Vec<PathspecItem>,
}

impl Pathspec {
    pub fn new(items: Vec<PathspecItem>) -> Self {
        Self { items }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn positives(&self) -> impl Iterator<Item = &PathspecItem> {
        self.items.iter().filter(|item| !item.exclude)
    }

    fn has_positive(&self) -> bool {
        self.positives().next().is_some()
    }

    /// Whether a file (or other leaf) path is selected.
    pub fn matches(&self, path: &[u8]) -> bool {
        if self.items.is_empty() {
            return true;
        }
        let included =
            !self.has_positive() || self.positives().any(|item| item_matches(item, path, false));
        included
            && !self
                .items
                .iter()
                .filter(|item| item.exclude)
                .any(|item| item_matches(item, path, false))
    }

    /// Whether an untracked directory may be reported as one collapsed
    /// `dir/` entry: a positive item must cover the whole directory and no
    /// exclusion may reach into it.
    pub fn covers_directory(&self, directory: &[u8]) -> bool {
        if self.items.is_empty() {
            return true;
        }
        let covered = !self.has_positive()
            || self
                .positives()
                .any(|item| item_matches(item, directory, true));
        covered
            && !self
                .items
                .iter()
                .filter(|item| item.exclude)
                .any(|item| item_matches(item, directory, true) || reaches_into(item, directory))
    }
}

fn wildcard(item: &PathspecItem) -> bool {
    !item.literal
        && item
            .path
            .iter()
            .any(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\'))
}

fn item_matches(item: &PathspecItem, path: &[u8], directory: bool) -> bool {
    let spec = item.path.as_slice();
    if spec.is_empty() {
        return true;
    }
    if wildcard(item) {
        if wild(spec, path, false, false) {
            return true;
        }
        if directory {
            let mut slash = path.to_vec();
            slash.push(b'/');
            return wild(spec, &slash, false, false);
        }
        return false;
    }
    let (spec, directory_only) = match spec.strip_suffix(b"/") {
        Some(stripped) => (stripped, true),
        None => (spec, false),
    };
    if path == spec {
        return directory || !directory_only;
    }
    path.len() > spec.len() && path.starts_with(spec) && path[spec.len()] == b'/'
}

/// Whether an item could select something strictly inside `directory`.
fn reaches_into(item: &PathspecItem, directory: &[u8]) -> bool {
    let spec = item.path.as_slice();
    let literal_end = if wildcard(item) {
        spec.iter()
            .position(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\'))
            .unwrap_or(spec.len())
    } else {
        spec.len()
    };
    let literal = &spec[..literal_end];
    let mut prefix = directory.to_vec();
    prefix.push(b'/');
    literal.starts_with(&prefix) || (literal_end < spec.len() && prefix.starts_with(literal))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(items: &[(&str, bool)]) -> Pathspec {
        Pathspec::new(
            items
                .iter()
                .map(|(path, exclude)| PathspecItem {
                    path: path.as_bytes().to_vec(),
                    exclude: *exclude,
                    literal: false,
                })
                .collect(),
        )
    }

    #[test]
    fn literal_items_select_paths_and_descendants() {
        let s = spec(&[("d", false)]);
        assert!(s.matches(b"d"));
        assert!(s.matches(b"d/a"));
        assert!(!s.matches(b"dx"));
        assert!(s.covers_directory(b"d"));
        assert!(s.covers_directory(b"d/e"));
        let s = spec(&[("d/a", false)]);
        assert!(!s.covers_directory(b"d"));
        assert!(s.matches(b"d/a"));
    }

    #[test]
    fn wildcards_cross_slashes_and_cover_directories() {
        let s = spec(&[("*.c", false)]);
        assert!(s.matches(b"x/y.c"));
        assert!(!s.matches(b"x/y.h"));
        let s = spec(&[("d/*", false)]);
        assert!(s.covers_directory(b"d"));
    }

    #[test]
    fn exclusions_remove_matches_and_block_collapse() {
        let s = spec(&[(":", false), ("d", true)]);
        let s = Pathspec::new(
            s.items
                .into_iter()
                .filter(|item| item.path != b":")
                .collect(),
        );
        assert!(!s.matches(b"d/a"));
        assert!(s.matches(b"top"));
        let s = spec(&[("d/e", true)]);
        assert!(!s.covers_directory(b"d"));
        assert!(s.matches(b"d/a"));
    }
}
