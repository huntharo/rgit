//! Anchored worktree ignore checks, with parent exclusion (gitignore).
use std::{borrow::Borrow, cell::RefCell, ffi::OsString, path::PathBuf, sync::Arc};

use super::{
    Error, METADATA_LIMIT, Repository, config_stack,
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

    pub(crate) fn excluded(
        &self,
        path: &[u8],
        fold: bool,
        budget: &mut usize,
    ) -> Result<bool, Error> {
        let dir = path.strip_suffix(b"/");
        Ok(self
            .matching(dir.unwrap_or(path), dir.is_some(), fold, budget)?
            .is_some_and(|rule| rule.ignored))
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
        for id in self
            .index
            .wildcards(path, fold)
            .take_while(|&id| literal.is_none_or(|last| id > last))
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

struct Excludes {
    name: Vec<u8>,
    rules: Arc<IgnoreRules>,
}

struct Command {
    directory: PathBuf,
    overrides: Vec<OsString>,
    snapshot: Option<Excludes>,
}

thread_local! {
    static COMMAND: RefCell<Option<Command>> = const { RefCell::new(None) };
}

/// Opt in to protected Git excludes for this synchronous CLI operation.
/// Library reads otherwise consult no ambient configuration.
pub fn with_config<T>(
    directory: PathBuf,
    overrides: Vec<OsString>,
    operation: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Command>);
    impl Drop for Restore {
        fn drop(&mut self) {
            COMMAND.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(COMMAND.with(|slot| {
        slot.replace(Some(Command {
            directory,
            overrides,
            snapshot: None,
        }))
    }));
    operation()
}

impl crate::Repository {
    /// Freeze the external source before status or add starts its pre-read
    /// worktree walk. Snapshot lookups perform no filesystem access.
    pub fn prepare_excludes(&self) -> Result<(), Error> {
        // The inspection policy refuses these paths. Do not open one
        // while preparing the snapshot, before that check can run.
        if self.config_value("core.excludesfile").is_some() {
            return Ok(());
        }
        COMMAND.with_borrow_mut(|slot| {
            if let Some(command) = slot {
                command.snapshot = load_excludes(&self.inner, Some(command))?;
            }
            Ok(())
        })
    }
}

fn load_excludes(repo: &Repository, command: Option<&Command>) -> Result<Option<Excludes>, Error> {
    let Some(root) = repo.work_dir() else {
        return Ok(None);
    };
    let Some(command) = command else {
        if repo
            .worktree_config()
            .into_iter()
            .chain([repo.config()])
            .any(|config| config.get(b"core", None, b"excludesfile").is_some())
        {
            return Err(Error::Unsupported("core.excludesFile"));
        }
        return Ok(None);
    };
    let settings = config_stack::load(
        &command.directory,
        Some(repo),
        None,
        true,
        &command.overrides,
    )?;
    let setting = settings.iter().rev().find(|setting| {
        let entry = &setting.entry;
        entry.section.as_ref() == b"core"
            && entry.subsection.is_none()
            && entry.name == b"excludesfile"
    });
    let path = match setting {
        // A repository-controlled include must not select an external
        // file either, even when it originated in a global config.
        Some(setting) if !setting.protected() => {
            return Err(Error::Unsupported("core.excludesFile"));
        }
        Some(setting) => match setting.entry.value.as_deref() {
            Some(b"") => return Ok(None),
            Some(value) => config_stack::interpolate_path(value, config_stack::home().as_deref())?,
            None => return Err(Error::Malformed("missing core.excludesFile value")),
        },
        None => {
            // Git appends a literal suffix to the environment spelling.
            // PathBuf::join would insert a native separator on Windows.
            let mut path = if let Some(xdg) =
                crate::environment::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty())
            {
                xdg
            } else if let Some(home) = config_stack::home() {
                let mut path = home.into_os_string();
                path.push("/.config");
                path
            } else {
                return Ok(None);
            };
            path.push("/git/ignore");
            PathBuf::from(path)
        }
    };
    let Some(bytes) = config_stack::read_file(&root.join(&path), METADATA_LIMIT)? else {
        return Ok(None);
    };
    let mut name = path.into_os_string().into_encoded_bytes();
    // Git for Windows expands ~/ with forward slashes. Preserve literal
    // configured paths and XDG prefixes, including their original separators.
    if cfg!(windows)
        && setting
            .and_then(|s| s.entry.value.as_deref())
            .is_some_and(|value| value.starts_with(b"~/"))
    {
        for byte in &mut name {
            if *byte == b'\\' {
                *byte = b'/';
            }
        }
    }
    Ok(Some(Excludes {
        name,
        rules: Arc::new(IgnoreRules::new(&bytes, repo.settings().ignore_case)),
    }))
}

#[derive(Default)]
pub(crate) struct IgnoreCache {
    files: RuleCache<IgnoreRules>,
    excludes: Option<Option<Excludes>>,
}

impl Repository {
    /// Test a worktree-relative path using its ancestor ignore files and
    /// info/exclude and core.excludesFile. This operation is index-independent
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
        self.matching_with(repo, path, is_directory, (true, None), None, &[])
    }

    /// Evaluate `ls-files` exclusions. Command-line patterns take
    /// precedence over per-directory `.gitignore` files, which take
    /// precedence over `--exclude-from` files and `info/exclude`. The
    /// standard sources are consulted only when `standard` is set.
    pub(crate) fn matching_with(
        &mut self,
        repo: &Repository,
        path: &[u8],
        is_directory: bool,
        sources: (bool, Option<&[u8]>),
        command_line: Option<&IgnoreRules>,
        files: &[IgnoreRules],
    ) -> Result<Option<IgnoreMatch>, Error> {
        let path = if is_directory {
            path.strip_suffix(b"/").unwrap_or(path)
        } else {
            path
        };
        glob::validate_path(path)?;
        let fold = repo.settings().ignore_case;
        let mut low = Vec::new();
        let (standard, filename) = sources;
        if !standard && filename.is_none() {
            low.extend(
                files
                    .iter()
                    .map(|rules| (b"--exclude-from".to_vec(), Source::Borrowed(rules))),
            );
            return evaluate(
                path,
                is_directory,
                fold,
                low,
                command_line,
                b".gitignore",
                |_| Ok(None),
            );
        }
        let worktree = repo
            .worktree
            .as_ref()
            .ok_or(Error::Unsupported("ignore rules without a worktree"))?;
        let mut byte_budget = METADATA_LIMIT;
        let compile = |bytes: &[u8]| IgnoreRules::new(bytes, fold);
        if standard {
            if self.excludes.is_none() {
                self.excludes =
                    Some(COMMAND.with_borrow(|slot| load_excludes(repo, slot.as_ref()))?);
            }
            if let Some(Some(excludes)) = &self.excludes {
                low.push((excludes.name.clone(), Source::Borrowed(&excludes.rules)));
            }
            if let Some(rules) = self.files.read(
                b"info/exclude",
                &mut byte_budget,
                |budget| read_optional(repo.shared(), b"info/exclude", budget),
                compile,
            )? {
                low.push((b"info/exclude".to_vec(), Source::Shared(rules)));
            }
        }
        low.extend(
            files
                .iter()
                .map(|rules| (b"--exclude-from".to_vec(), Source::Borrowed(rules))),
        );
        evaluate(
            path,
            is_directory,
            fold,
            low,
            command_line,
            filename.unwrap_or(b".gitignore"),
            |name| {
                Ok(self
                    .files
                    .read(
                        name,
                        &mut byte_budget,
                        |budget| super::read_directory_file(worktree, name, budget),
                        compile,
                    )?
                    .map(Source::Shared))
            },
        )
    }
}

enum Source<'a> {
    Shared(Arc<IgnoreRules>),
    Borrowed(&'a IgnoreRules),
}

impl Borrow<IgnoreRules> for Source<'_> {
    fn borrow(&self) -> &IgnoreRules {
        match self {
            Self::Shared(rules) => rules,
            Self::Borrowed(rules) => rules,
        }
    }
}

/// Immutable ancestor rules for a walk that has already admitted each
/// parent. Only directories with ignore files allocate another frame.
/// Capture command-local protected excludes before entering worker threads.
pub(crate) struct IgnoreStack {
    parent: Option<Arc<Self>>,
    offset: usize,
    rules: Arc<IgnoreRules>,
    fold: bool,
    // A listing charges info/exclude and all ancestor ignore files per
    // path. Sibling directories inherit independent copies of the balance.
    listing_budget: Option<usize>,
}

impl IgnoreStack {
    pub(crate) fn root(
        fold: bool,
        exclude: Option<&[u8]>,
        ignore: Option<&[u8]>,
        listing: Option<&Repository>,
    ) -> Result<Arc<Self>, Error> {
        let global = COMMAND.with_borrow(|slot| -> Result<_, Error> {
            if let Some(repo) = listing {
                return Ok(load_excludes(repo, slot.as_ref())?.map(|file| file.rules));
            }
            Ok(slot
                .as_ref()
                .and_then(|cmd| cmd.snapshot.as_ref())
                .map(|file| file.rules.clone()))
        })?;
        let mut root = Arc::new(Self {
            parent: None,
            offset: 0,
            rules: global.unwrap_or_default(),
            listing_budget: listing.map(|_| METADATA_LIMIT),
            fold,
        });
        for bytes in [exclude, ignore].into_iter().flatten() {
            root = root.push(0, bytes)?;
        }
        Ok(root)
    }

    pub(crate) fn push(self: &Arc<Self>, offset: usize, bytes: &[u8]) -> Result<Arc<Self>, Error> {
        let mut listing_budget = self.listing_budget;
        if let Some(remaining) = &mut listing_budget {
            glob::charge_metadata(remaining, bytes.len())?;
        }
        Ok(Arc::new(Self {
            listing_budget,
            parent: Some(self.clone()),
            offset,
            rules: Arc::new(IgnoreRules::new(bytes, self.fold)),
            fold: self.fold,
        }))
    }

    pub(crate) fn ignored(&self, path: &[u8], directory: bool) -> Result<bool, Error> {
        if self.listing_budget.is_some() {
            glob::validate_path(path)?;
        }
        let mut budget = glob::budget();
        let mut source = Some(self);
        while let Some(frame) = source {
            if let Some(rule) =
                frame
                    .rules
                    .matching(&path[frame.offset..], directory, frame.fold, &mut budget)?
            {
                return Ok(rule.ignored);
            }
            source = frame.parent.as_deref();
        }
        Ok(false)
    }
}

/// A top-down walk already checked the parent. Only match the new entry,
/// starting at the nearest .gitignore. A negation also ends the search.
pub(crate) fn from_visible_parent<'a>(
    path: &[u8],
    directory: bool,
    fold: bool,
    exclude: Option<&'a IgnoreRules>,
    mut get: impl FnMut(&[u8]) -> Option<&'a IgnoreRules>,
) -> Result<bool, Error> {
    let mut budget = glob::budget();
    for (slash, _) in path.iter().enumerate().rev().filter(|&(_, &b)| b == b'/') {
        let name = glob::metadata_path(&path[..slash], b".gitignore");
        if let Some(rules) = get(&name)
            && let Some(rule) = rules.matching(&path[slash + 1..], directory, fold, &mut budget)?
        {
            return Ok(rule.ignored);
        }
    }
    COMMAND.with_borrow(|slot| {
        let global = slot.as_ref().and_then(|cmd| cmd.snapshot.as_ref());
        for rules in [
            get(b".gitignore"),
            exclude,
            global.map(|file| file.rules.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(rule) = rules.matching(path, directory, fold, &mut budget)? {
                return Ok(rule.ignored);
            }
        }
        Ok(false)
    })
}

pub(crate) fn from_snapshot<'a>(
    path: &[u8],
    is_directory: bool,
    fold: bool,
    exclude: Option<&'a IgnoreRules>,
    mut get: impl FnMut(&[u8]) -> Option<&'a IgnoreRules>,
) -> Result<bool, Error> {
    COMMAND.with_borrow(|slot| {
        let mut low = Vec::new();
        if let Some(excludes) = slot.as_ref().and_then(|command| command.snapshot.as_ref()) {
            low.push((excludes.name.clone(), excludes.rules.as_ref()));
        }
        if let Some(rules) = exclude {
            low.push((b"info/exclude".to_vec(), rules));
        }
        Ok(
            evaluate(path, is_directory, fold, low, None, b".gitignore", |name| {
                Ok(get(name))
            })?
            .is_some_and(|rule| rule.ignored),
        )
    })
}

/// `low` lists top-level sources in increasing precedence below every
/// per-directory file; `high` is a top-level source above all of them.
fn evaluate<T: Borrow<IgnoreRules>>(
    path: &[u8],
    is_directory: bool,
    fold: bool,
    low: Vec<(Vec<u8>, T)>,
    high: Option<&IgnoreRules>,
    filename: &[u8],
    mut read: impl FnMut(&[u8]) -> Result<Option<T>, Error>,
) -> Result<Option<IgnoreMatch>, Error> {
    let mut sources: Vec<_> = low
        .into_iter()
        .map(|(name, rules)| (0, name, rules))
        .collect();
    let mut start = 0usize;
    let mut budget = glob::budget();
    let mut result = None;
    for end in glob::parents(path).chain(std::iter::once(path.len())) {
        let parent = &path[..start.saturating_sub(1)];
        let name = glob::metadata_path(parent, filename);
        if let Some(rules) = read(&name)? {
            sources.push((start, name, rules));
        }
        let is_dir = end != path.len() || is_directory;
        let command_line = match high {
            Some(rules) => rules
                .matching(&path[..end], is_dir, fold, &mut budget)?
                .map(|rule| (b"--exclude".as_slice(), rule)),
            None => None,
        };
        let mut found = command_line;
        if found.is_none() {
            for (base, source, rules) in sources.iter().rev() {
                if let Some(rule) =
                    rules
                        .borrow()
                        .matching(&path[*base..end], is_dir, fold, &mut budget)?
                {
                    found = Some((source.as_slice(), rule));
                    break;
                }
            }
        }
        if let Some((source, rule)) = found {
            if rule.ignored || end == path.len() {
                result = Some(IgnoreMatch {
                    source: source.to_vec(),
                    line: rule.line,
                    pattern: rule.pattern.clone(),
                    ignored: rule.ignored,
                });
            }
            if rule.ignored {
                return Ok(result);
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
