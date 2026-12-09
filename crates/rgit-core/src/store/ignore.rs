//! Anchored worktree ignore checks, with parent exclusion (gitignore).
use std::{borrow::Borrow, sync::Arc};

use super::{
    Error, METADATA_LIMIT, Repository,
    glob::{self, Pattern, RuleCache, RuleIndex},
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

struct Rule {
    line: usize,
    pattern: Vec<u8>,
    ignored: bool,
}

#[derive(Default)]
pub(crate) struct IgnoreRules {
    index: RuleIndex,
    rules: Vec<Rule>,
}

impl IgnoreRules {
    pub(crate) fn new(bytes: &[u8], fold: bool) -> Self {
        #[cfg(test)]
        glob::METADATA_WORK.with(|work| work.set(work.get() + bytes.len()));
        let mut source = Self::default();
        for (offset, line) in glob::strip_bom(bytes).split(|&b| b == b'\n').enumerate() {
            let pattern = trim_line(line);
            if pattern.is_empty() || pattern.starts_with(b"#") {
                continue;
            }
            let body = pattern.strip_prefix(b"!");
            source
                .index
                .insert(body.unwrap_or(pattern), source.rules.len(), fold);
            source.rules.push(Rule {
                line: offset + 1,
                pattern: pattern.to_vec(),
                ignored: body.is_none(),
            });
        }
        source
    }

    fn matching(
        &self,
        path: &[u8],
        directory: bool,
        fold: bool,
        budget: &mut usize,
    ) -> Result<Option<&Rule>, Error> {
        let literal = self
            .index
            .literals(path, directory, fold)
            .filter_map(|bucket| bucket.last().copied())
            .max();
        for &id in self
            .index
            .wildcards
            .iter()
            .rev()
            .take_while(|&&id| literal.is_none_or(|last| id > last))
        {
            let rule = &self.rules[id];
            let body = if rule.ignored {
                &rule.pattern
            } else {
                &rule.pattern[1..]
            };
            if Pattern::new(body).matches(path, directory, fold, budget)? {
                return Ok(Some(rule));
            }
        }
        Ok(literal.map(|id| &self.rules[id]))
    }
}

#[derive(Default)]
pub(crate) struct IgnoreCache {
    files: RuleCache<IgnoreRules>,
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
        IgnoreCache::default().matching(self, path, is_directory)
    }
}

impl IgnoreCache {
    pub(crate) fn matching(
        &mut self,
        repo: &Repository,
        path: &[u8],
        is_directory: bool,
    ) -> Result<Option<IgnoreMatch>, Error> {
        let path = if is_directory {
            path.strip_suffix(b"/").unwrap_or(path)
        } else {
            path
        };
        glob::validate_path(path)?;
        let worktree = repo
            .worktree
            .as_ref()
            .ok_or(Error::Unsupported("ignore rules without a worktree"))?;
        if repo.config().get(b"core", None, b"excludesfile").is_some()
            || repo
                .worktree_config()
                .is_some_and(|cfg| cfg.get(b"core", None, b"excludesfile").is_some())
        {
            return Err(Error::Unsupported("core.excludesFile"));
        }
        let fold = repo.settings().ignore_case;
        let mut byte_budget = METADATA_LIMIT;
        let compile = |bytes: &[u8]| IgnoreRules::new(bytes, fold);
        let exclude = self.files.read(
            b"info/exclude",
            &mut byte_budget,
            |budget| read_optional(repo.shared(), b"info/exclude", budget),
            compile,
        )?;
        evaluate::<Arc<IgnoreRules>>(path, is_directory, fold, exclude, |name| {
            self.files.read(
                name,
                &mut byte_budget,
                |budget| read_optional(worktree, name, budget),
                compile,
            )
        })
    }
}

pub(crate) fn from_snapshot<'a>(
    path: &[u8],
    is_directory: bool,
    fold: bool,
    exclude: Option<&'a IgnoreRules>,
    mut get: impl FnMut(&[u8]) -> Option<&'a IgnoreRules>,
) -> Result<bool, Error> {
    Ok(
        evaluate(path, is_directory, fold, exclude, |name| Ok(get(name)))?
            .is_some_and(|rule| rule.ignored),
    )
}

fn evaluate<T: Borrow<IgnoreRules>>(
    path: &[u8],
    is_directory: bool,
    fold: bool,
    exclude: Option<T>,
    mut read: impl FnMut(&[u8]) -> Result<Option<T>, Error>,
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
        if let Some(rules) = read(&name)? {
            sources.push((start, name, rules));
        }
        let is_dir = end != path.len() || is_directory;
        for (base, source, rules) in sources.iter().rev() {
            if let Some(rule) =
                rules
                    .borrow()
                    .matching(&path[*base..end], is_dir, fold, &mut budget)?
            {
                if rule.ignored || end == path.len() {
                    result = Some(IgnoreMatch {
                        source: source.clone(),
                        line: rule.line,
                        pattern: rule.pattern.clone(),
                        ignored: rule.ignored,
                    });
                }
                if rule.ignored {
                    return Ok(result);
                }
                break;
            }
        }
        start = end + 1;
    }
    Ok(result)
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

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::fs;

    use crate::{
        BStr, Repository, UntrackedMode,
        maintenance::{CleanMode, CleanOptions},
        write::{InitOptions, init},
    };

    use super::glob::METADATA_WORK;

    #[test]
    fn literal_metadata_work_scales_through_repository_operations()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut previous = [0; 5];
        for count in [10, 100, 1000] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            init(root, &InitOptions::default())?;
            let mut ignore = String::new();
            let mut attrs = String::new();
            let mut paths = Vec::new();
            for i in 0..count {
                let visible = format!("keep-{i:04}");
                let hidden = format!("skip-{i:04}");
                writeln!(ignore, "/{hidden}")?;
                writeln!(attrs, "{visible} text eol=lf")?;
                fs::write(root.join(&visible), b"a\n")?;
                fs::write(root.join(&hidden), b"ignored\n")?;
                paths.push(visible.into_bytes());
            }
            fs::write(root.join(".gitignore"), ignore)?;
            fs::write(root.join(".gitattributes"), attrs)?;
            let repo = Repository::discover_queries(root)?;

            let take_work = || METADATA_WORK.with(|work| work.replace(0));
            take_work();
            let mut query = repo.metadata_query(false)?;
            for path in &paths {
                assert!(query.check_ignore(path)?.is_none());
            }
            let check_ignore = take_work();
            for path in &paths {
                let values = query.check_attributes(path, &[b"text"], false)?;
                assert_eq!(values[0].1, crate::store::attributes::Attribute::Set);
            }
            let check_attr = take_work();
            assert_eq!(repo.status(UntrackedMode::All)?.len(), count + 2);
            let status = take_work();
            assert_eq!(
                repo.clean(
                    b"",
                    CleanOptions {
                        mode: CleanMode::DryRun,
                        directories: false,
                        include_ignored: false,
                        only_ignored: false,
                    }
                )?
                .len(),
                count + 2,
            );
            let clean = take_work();
            repo.add(&[BStr::new(b".")])?;
            let add = take_work();
            assert_eq!(repo.index_entries()?.len(), count + 2);

            let measured = [check_ignore, check_attr, status, clean, add];
            eprintln!("{count} [check-ignore, check-attr, status, clean, add] = {measured:?}");
            for (index, &value) in measured.iter().enumerate() {
                assert!(
                    value > 0 && value < 256 * count,
                    "operation {index}, {count}: {value}"
                );
                if previous[index] != 0 {
                    assert!(
                        value < 12 * previous[index],
                        "operation {index}, {previous:?} -> {measured:?}"
                    );
                }
            }
            previous = measured;
        }
        Ok(())
    }
}
