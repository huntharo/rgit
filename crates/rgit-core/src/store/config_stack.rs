//! Ordered Git config sources. Every entry retains its scope and origin.
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use super::{
    Error, Repository,
    config::{Config, Entry},
    glob,
};
use crate::fsx::{Anchor, Root};

const DEPTH: usize = 10;
const FILE_LIMIT: usize = 8 * 1024 * 1024;
const EXPANSION_LIMIT: usize = 32 * 1024 * 1024;
const TOTAL_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    System,
    Global,
    Local,
    Worktree,
    Command,
}

impl Scope {
    pub fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Global => "global",
            Self::Local => "local",
            Self::Worktree => "worktree",
            Self::Command => "command",
        }
    }
}

#[derive(Debug)]
pub struct Setting {
    pub origin: Option<PathBuf>,
    pub scope: Scope,
    pub entry: Entry,
    // A protected file selected via mutable repository state cannot itself
    // authorize execution in that repository.
    repository_condition: bool,
}

impl Setting {
    pub fn protected(&self) -> bool {
        !self.repository_condition && !matches!(self.scope, Scope::Local | Scope::Worktree)
    }
}

pub fn home() -> Option<PathBuf> {
    crate::environment::var_os("HOME")
        .or_else(|| {
            cfg!(windows)
                .then(|| crate::environment::var_os("USERPROFILE"))
                .flatten()
        })
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

pub fn system_path() -> PathBuf {
    crate::environment::var_os("GIT_CONFIG_SYSTEM")
        .map_or_else(|| PathBuf::from("/etc/gitconfig"), PathBuf::from)
}

pub fn global_paths() -> Vec<PathBuf> {
    if let Some(path) = crate::environment::var_os("GIT_CONFIG_GLOBAL") {
        return vec![PathBuf::from(path)];
    }
    let home = home();
    let xdg = crate::environment::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| home.as_ref().map(|home| home.join(".config")));
    xdg.map(|dir| dir.join("git/config"))
        .into_iter()
        .chain(home.map(|dir| dir.join(".gitconfig")))
        .collect()
}

pub fn write_path(dir: &Path, scope: Scope) -> Result<PathBuf, Error> {
    match scope {
        Scope::System => Ok(dir.join(system_path())),
        Scope::Global => {
            let paths = global_paths();
            paths
                .iter()
                .rev()
                .find(|path| dir.join(path).exists())
                .or_else(|| paths.last())
                .map(|path| dir.join(path))
                .ok_or(Error::Malformed("global config path"))
        }
        Scope::Local | Scope::Worktree | Scope::Command => {
            Err(Error::Malformed("config write scope"))
        }
    }
}

pub fn load(
    dir: &Path,
    repo: Option<&Repository>,
    selected: Option<Scope>,
    includes: bool,
    overrides: &[OsString],
) -> Result<Vec<Setting>, Error> {
    let allows = |scope| selected.is_none_or(|selected| scope == selected);
    let mut sources: Vec<Source> = Vec::new();
    let no_system = crate::environment::var_os("GIT_CONFIG_NOSYSTEM").is_some_and(|value| {
        !matches!(
            value.to_ascii_lowercase().as_encoded_bytes(),
            b"" | b"false" | b"no" | b"off" | b"0"
        )
    });
    if allows(Scope::System) && (selected.is_some() || !no_system) {
        sources.push((Scope::System, Some(dir.join(system_path())), None));
    }
    if allows(Scope::Global) {
        let paths = if selected.is_some() {
            vec![write_path(dir, Scope::Global)?]
        } else {
            global_paths()
        };
        sources.extend(
            paths
                .into_iter()
                .map(|path| (Scope::Global, Some(dir.join(path)), None)),
        );
    }
    if let Some(repo) = repo {
        if allows(Scope::Local)
            || (selected == Some(Scope::Worktree) && !repo.format().worktree_config)
        {
            sources.push((
                Scope::Local,
                Some(repo.common_dir().join("config")),
                Some(repo.config().entries().to_vec()),
            ));
        }
        if allows(Scope::Worktree) && repo.format().worktree_config {
            sources.push((
                Scope::Worktree,
                Some(repo.git_dir().join("config.worktree")),
                Some(
                    repo.worktree_config()
                        .map_or_else(Vec::new, |config| config.entries().to_vec()),
                ),
            ));
        }
    } else if matches!(selected, Some(Scope::Local | Scope::Worktree)) {
        return Err(Error::NotRepository(dir.to_owned()));
    }
    if allows(Scope::Command) {
        sources.push((Scope::Command, None, Some(command_entries(overrides)?)));
    }
    expand_sources(repo, includes, &sources)
}

/// Expand only repository-local and worktree config files (with `[include]` and
/// `[includeIf]`) without reading host system or global configuration.
pub(crate) fn load_repo_only(repo: &Repository) -> Result<Vec<Setting>, Error> {
    let mut sources: Vec<Source> = vec![(
        Scope::Local,
        Some(repo.common_dir().join("config")),
        Some(repo.config().entries().to_vec()),
    )];
    if repo.format().worktree_config {
        sources.push((
            Scope::Worktree,
            Some(repo.git_dir().join("config.worktree")),
            Some(
                repo.worktree_config()
                    .map_or_else(Vec::new, |config| config.entries().to_vec()),
            ),
        ));
    }
    expand_sources(Some(repo), true, &sources)
}

/// Read one explicitly named config file (`config --file`). Its entries use
/// the command scope, as in C Git.
pub fn load_file(
    path: &Path,
    repo: Option<&Repository>,
    includes: bool,
) -> Result<Vec<Setting>, Error> {
    expand_sources(
        repo,
        includes,
        &[(Scope::Command, Some(path.to_owned()), None)],
    )
}

/// Expand already parsed entries (`config --blob`) in the command scope.
pub fn load_entries(
    entries: Vec<Entry>,
    repo: Option<&Repository>,
    includes: bool,
) -> Result<Vec<Setting>, Error> {
    expand_sources(repo, includes, &[(Scope::Command, None, Some(entries))])
}

type Source = (Scope, Option<PathBuf>, Option<Vec<Entry>>);

fn expand_sources(
    repo: Option<&Repository>,
    includes: bool,
    sources: &[Source],
) -> Result<Vec<Setting>, Error> {
    let mut budget = TOTAL_LIMIT;
    let mut loader = Loader {
        home: home(),
        gitdir: includes
            .then(|| repo.map(|repo| repo.git_dir().to_owned()))
            .flatten(),
        repo,
        branch: None,
        includes,
        budget: &mut budget,
        match_budget: glob::budget(),
        expansion_budget: EXPANSION_LIMIT,
        files: Default::default(),
    };
    let mut settings = Vec::new();
    // First resolve includes independent of remote URLs. Reuse the same
    // opened file contents in the second pass, even if paths are replaced.
    for (scope, path, entries) in sources {
        loader.expand(
            *scope,
            path.as_deref(),
            entries.as_deref(),
            &[],
            &[],
            &mut settings,
        )?;
    }
    if !includes {
        return Ok(settings);
    }
    let urls: Vec<Vec<u8>> = settings
        .iter()
        .filter(|setting| is_remote_url(&setting.entry))
        .filter_map(|setting| setting.entry.value.clone())
        .collect();
    if urls.is_empty() {
        return Ok(settings);
    }
    settings.clear();
    loader.expansion_budget = EXPANSION_LIMIT;
    for (scope, path, entries) in sources {
        loader.expand(
            *scope,
            path.as_deref(),
            entries.as_deref(),
            &urls,
            &[],
            &mut settings,
        )?;
    }
    Ok(settings)
}

struct Loader<'a> {
    home: Option<PathBuf>,
    gitdir: Option<PathBuf>,
    repo: Option<&'a Repository>,
    // Resolve HEAD once across both passes, only for includeIf.onbranch.
    branch: Option<Vec<u8>>,
    includes: bool,
    budget: &'a mut usize,
    match_budget: usize,
    expansion_budget: usize,
    files: std::collections::BTreeMap<PathBuf, std::sync::Arc<[Entry]>>,
}

#[derive(Clone, Copy, Default)]
struct Condition {
    repository: bool,
    remote: bool,
}

impl Loader<'_> {
    fn file(&mut self, path: &Path) -> Result<std::sync::Arc<[Entry]>, Error> {
        if let Some(entries) = self.files.get(path) {
            return Ok(entries.clone());
        }
        let entries = read_file(path, (*self.budget).min(FILE_LIMIT))?.map_or_else(
            || Ok(Vec::new()),
            |bytes| {
                *self.budget -= bytes.len();
                Ok::<_, Error>(Config::parse(bytes)?.entries().to_vec())
            },
        )?;
        let entries: std::sync::Arc<[Entry]> = entries.into();
        self.files.insert(path.to_owned(), entries.clone());
        Ok(entries)
    }

    fn expand(
        &mut self,
        scope: Scope,
        path: Option<&Path>,
        source: Option<&[Entry]>,
        urls: &[Vec<u8>],
        conditions: &[Condition],
        output: &mut Vec<Setting>,
    ) -> Result<(), Error> {
        let file;
        let entries = if let Some(source) = source {
            source
        } else {
            file = self.file(path.ok_or(Error::Malformed("config origin"))?)?;
            &file
        };
        for entry in entries {
            if output.len() >= 100_000 {
                return Err(Error::Limit("expanded Git config entries"));
            }
            if conditions.iter().any(|c| c.remote) && is_remote_url(entry) {
                return Err(Error::Malformed("remote URL in hasconfig include"));
            }
            let cost = entry.name.len()
                + entry.value.as_ref().map_or(0, Vec::len)
                + path.map_or(0, |path| path.as_os_str().len());
            self.expansion_budget = self
                .expansion_budget
                .checked_sub(cost)
                .ok_or(Error::Limit("expanded Git config size"))?;
            output.push(Setting {
                origin: path.map(Path::to_owned),
                scope,
                entry: entry.clone(),
                repository_condition: conditions.iter().any(|c| c.repository),
            });
            if !self.includes || entry.name != b"path" {
                continue;
            }
            let condition = match (entry.section.as_ref(), entry.subsection.as_deref()) {
                (b"include", None) => Condition::default(),
                (b"includeif", Some(test)) => match self.matches(test, path, urls)? {
                    Some(condition) => condition,
                    None => continue,
                },
                _ => continue,
            };
            if conditions.len() == DEPTH {
                return Err(Error::Limit("Git config include depth"));
            }
            let value = entry
                .value
                .as_deref()
                .ok_or(Error::Malformed("config include path"))?;
            let include = interpolate_path(value, self.home.as_deref())?;
            let include = if include.is_absolute() {
                include
            } else {
                path.and_then(Path::parent)
                    .ok_or(Error::Malformed("relative command config include"))?
                    .join(include)
            };
            let mut next = conditions.to_vec();
            next.push(condition);
            self.expand(scope, Some(&include), None, urls, &next, output)?;
        }
        Ok(())
    }

    fn matches(
        &mut self,
        test: &[u8],
        origin: Option<&Path>,
        urls: &[Vec<u8>],
    ) -> Result<Option<Condition>, Error> {
        if let Some(pattern) = test.strip_prefix(b"hasconfig:remote.*.url:") {
            for url in urls {
                if self.wild(pattern, url, false)? {
                    return Ok(Some(Condition {
                        repository: true,
                        remote: true,
                    }));
                }
            }
            return Ok(None);
        }
        if let Some(pattern) = test.strip_prefix(b"hostname:") {
            // Use the OS name verbatim, without DNS expansion or HOSTNAME.
            #[cfg(unix)]
            let host = Some(rustix::system::uname().nodename().to_bytes().to_vec());
            #[cfg(windows)]
            let host = rgit_fs_win::hostname();
            #[cfg(not(any(unix, windows)))]
            let host: Option<Vec<u8>> = None;
            if let Some(host) = host
                && self.wild(pattern, &host, false)?
            {
                return Ok(Some(Condition::default()));
            }
            return Ok(None);
        }
        if let Some(pattern) = test.strip_prefix(b"onbranch:") {
            if let Some(repo) = self.repo.take() {
                self.branch = repo.head_reference()?.0;
            }
            let branch = self
                .branch
                .as_deref()
                .and_then(|name| name.strip_prefix(b"refs/heads/"))
                .map(<[u8]>::to_vec);
            if let Some(branch) = branch
                && self.wild(&directory_pattern(pattern.to_vec()), &branch, false)?
            {
                return Ok(Some(Condition {
                    repository: true,
                    remote: false,
                }));
            }
            return Ok(None);
        }
        let (pattern, fold) = if let Some(p) = test.strip_prefix(b"gitdir:") {
            (p, false)
        } else if let Some(p) = test.strip_prefix(b"gitdir/i:") {
            (p, true)
        } else {
            return Ok(None);
        };
        let Some(gitdir) = self.gitdir.clone() else {
            return Ok(None);
        };
        let mut expanded = Vec::new();
        if let Some(tail) = pattern.strip_prefix(b"./") {
            let parent = origin
                .and_then(Path::parent)
                .ok_or(Error::Malformed("relative gitdir condition"))?;
            let canonical = parent.canonicalize()?;
            append_literal_directory(&mut expanded, canonical.as_os_str().as_encoded_bytes());
            expanded.extend_from_slice(tail);
        } else if let Some(tail) = pattern.strip_prefix(b"~/") {
            let home = self
                .home
                .as_ref()
                .ok_or(Error::Malformed("config home path"))?;
            append_literal_directory(&mut expanded, home.as_os_str().as_encoded_bytes());
            expanded.extend_from_slice(tail);
        } else {
            if !native_path(pattern)?.is_absolute() {
                expanded.extend_from_slice(b"**/");
            }
            expanded.extend_from_slice(pattern);
        }
        let expanded = directory_pattern(expanded);
        let real = gitdir.canonicalize()?;
        for path in [gitdir, real] {
            let text = path.as_os_str().as_encoded_bytes();
            let normalized;
            let text = if cfg!(windows) {
                normalized = text
                    .iter()
                    .map(|&b| if b == b'\\' { b'/' } else { b })
                    .collect::<Vec<_>>();
                &normalized
            } else {
                text
            };
            if self.wild(&expanded, text, fold)? {
                return Ok(Some(Condition {
                    repository: true,
                    remote: false,
                }));
            }
        }
        Ok(None)
    }

    fn wild(&mut self, pattern: &[u8], text: &[u8], fold: bool) -> Result<bool, Error> {
        let cost = (1 + pattern.len()).saturating_mul(1 + text.len());
        self.match_budget = self
            .match_budget
            .checked_sub(cost)
            .ok_or(Error::Limit("config include matching"))?;
        Ok(glob::wild(pattern, text, fold, true))
    }
}

fn append_literal_directory(out: &mut Vec<u8>, bytes: &[u8]) {
    for &b in bytes {
        let b = if cfg!(windows) && b == b'\\' { b'/' } else { b };
        if b"*?[\\\\".contains(&b) {
            out.push(b'\\');
        }
        out.push(b);
    }
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
}

fn directory_pattern(mut pattern: Vec<u8>) -> Vec<u8> {
    if pattern.ends_with(b"/") {
        pattern.extend_from_slice(b"**");
    }
    pattern
}

fn is_remote_url(entry: &Entry) -> bool {
    entry.section.as_ref() == b"remote" && entry.subsection.is_some() && entry.name == b"url"
}

pub(crate) fn read_file(path: &Path, limit: usize) -> Result<Option<Vec<u8>>, Error> {
    let path = match path.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    #[cfg(unix)]
    if path == Path::new("/dev/null") {
        return Ok(None);
    }
    let parent = path.parent().ok_or(Error::Malformed("config path"))?;
    let name = path.file_name().ok_or(Error::Malformed("config path"))?;
    let anchor = Anchor::open(parent, Root::ExplicitDiff)?;
    super::read_optional(&anchor, name.as_encoded_bytes(), limit)
}

pub fn interpolate_path(value: &[u8], home: Option<&Path>) -> Result<PathBuf, Error> {
    if let Some(tail) = value.strip_prefix(b"~/") {
        return Ok(home
            .ok_or(Error::Malformed("config home path"))?
            .join(native_path(tail)?));
    }
    native_path(value)
}

pub fn native_path(value: &[u8]) -> Result<PathBuf, Error> {
    if value.contains(&0) {
        return Err(Error::Malformed("config path"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(std::ffi::OsStr::from_bytes(value).into())
    }
    #[cfg(not(unix))]
    {
        Ok(std::str::from_utf8(value)
            .map_err(|_| Error::Malformed("config path encoding"))?
            .into())
    }
}

fn command_entries(overrides: &[OsString]) -> Result<Vec<Entry>, Error> {
    let mut entries = Vec::new();
    if let Some(count) = crate::environment::var_os("GIT_CONFIG_COUNT") {
        let count = count
            .to_str()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|&count| count <= 1024)
            .ok_or(Error::Malformed("GIT_CONFIG_COUNT"))?;
        for index in 0..count {
            let key = crate::environment::var_os(format!("GIT_CONFIG_KEY_{index}"))
                .ok_or(Error::Malformed("GIT_CONFIG_KEY"))?;
            let value = crate::environment::var_os(format!("GIT_CONFIG_VALUE_{index}"))
                .ok_or(Error::Malformed("GIT_CONFIG_VALUE"))?;
            entries.push(command_entry(
                key.as_encoded_bytes(),
                Some(value.as_encoded_bytes()),
            )?);
        }
    }
    if let Some(parameters) = crate::environment::var_os("GIT_CONFIG_PARAMETERS") {
        for word in parameter_words(parameters.as_encoded_bytes())? {
            entries.push(pair(&word)?);
        }
    }
    for pair_bytes in overrides {
        entries.push(pair(pair_bytes.as_encoded_bytes())?);
    }
    Ok(entries)
}

pub(crate) fn pair(bytes: &[u8]) -> Result<Entry, Error> {
    let (key, value) = bytes
        .iter()
        .position(|&b| b == b'=')
        .map_or((bytes, None), |i| (&bytes[..i], Some(&bytes[i + 1..])));
    command_entry(key, value)
}

pub(crate) type Key<'a> = (&'a [u8], Option<&'a [u8]>, &'a [u8]);

pub(crate) fn split_key(bytes: &[u8]) -> Result<Key<'_>, Error> {
    let invalid = Error::Malformed("Git config key");
    let index = bytes.iter().position(|&b| b == b'.').ok_or(invalid)?;
    let (section, tail) = (&bytes[..index], &bytes[index + 1..]);
    let (subsection, name) = tail
        .iter()
        .rposition(|&b| b == b'.')
        .map_or((None, tail), |index| {
            (Some(&tail[..index]), &tail[index + 1..])
        });
    let name_byte = |b: &u8| b.is_ascii_alphanumeric() || *b == b'-';
    if section.is_empty()
        || !section.iter().all(name_byte)
        || !name.first().is_some_and(u8::is_ascii_alphabetic)
        || !name.iter().all(name_byte)
        || subsection.is_some_and(|s| s.iter().any(|b| b"\r\n\0".contains(b)))
    {
        return Err(Error::Malformed("Git config key"));
    }
    Ok((section, subsection, name))
}

pub fn validate_key(key: &[u8]) -> Result<(), Error> {
    split_key(key).map(|_| ())
}

pub fn matches_key(entry: &Entry, key: &[u8]) -> Result<bool, Error> {
    let (section, subsection, name) = split_key(key)?;
    Ok(entry.section.eq_ignore_ascii_case(section)
        && entry.subsection.as_deref() == subsection
        && entry.name.eq_ignore_ascii_case(name))
}

fn command_entry(key: &[u8], value: Option<&[u8]>) -> Result<Entry, Error> {
    let (section, subsection, name) = split_key(key)?;
    Ok(Entry {
        section: section.to_ascii_lowercase().into(),
        subsection: subsection.map(Into::into),
        name: name.to_ascii_lowercase(),
        value: value.map(<[u8]>::to_vec),
    })
}

fn parameter_words(bytes: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    let mut input = bytes.trim_ascii_start();
    let mut words = Vec::new();
    while !input.is_empty() {
        let mut word = Vec::new();
        if !input.starts_with(b"'") {
            return Err(Error::Malformed("GIT_CONFIG_PARAMETERS"));
        }
        while !input.is_empty() && !input[0].is_ascii_whitespace() {
            match input {
                [b'\'', tail @ ..] => {
                    let end = tail
                        .iter()
                        .position(|&b| b == b'\'')
                        .ok_or(Error::Malformed("GIT_CONFIG_PARAMETERS"))?;
                    word.extend_from_slice(&tail[..end]);
                    input = &tail[end + 1..];
                }
                [b'\\', b @ (b'\'' | b'!'), rest @ ..] => {
                    word.push(*b);
                    input = rest;
                }
                [b'=', rest @ ..] => {
                    word.push(b'=');
                    input = rest;
                }
                _ => return Err(Error::Malformed("GIT_CONFIG_PARAMETERS")),
            }
        }
        words.push(word);
        input = input.trim_ascii_start();
    }
    Ok(words)
}

pub fn safe_directories(settings: &[Setting]) -> Result<Vec<PathBuf>, Error> {
    let home = home();
    let mut directories = Vec::new();
    for setting in settings {
        if setting.protected() && matches_key(&setting.entry, b"safe.directory")? {
            let value = setting.entry.value.as_deref().unwrap_or_default();
            if value.is_empty() {
                directories.clear();
            } else if !value.starts_with(b"~/") || home.is_some() {
                directories.push(interpolate_path(value, home.as_deref())?);
            }
        }
    }
    Ok(directories)
}

/// Optional path values are absent if their interpolated target does not
/// exist. Filter them before last-value selection and provenance formatting.
pub fn optional_path<'a>(
    dir: &Path,
    value: &'a [u8],
    home: Option<&Path>,
) -> Result<Option<&'a [u8]>, Error> {
    let Some(target) = value.strip_prefix(b":(optional)") else {
        return Ok(Some(value));
    };
    let path = dir.join(interpolate_path(target, home)?);
    Ok(path.try_exists()?.then_some(target))
}
