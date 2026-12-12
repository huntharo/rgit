//! Repository roots from the gitrepository-layout and git-worktree formats.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::fsx::{self, Anchor, Hardening, Kind, Root};

use super::{
    Error, METADATA_LIMIT,
    config::{Config, Format},
    read_optional,
};

const POINTER_LIMIT: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    Standard,
    LocalTransport,
    Submodule,
}

#[derive(Clone)]
pub struct Repository {
    pub(super) git: Anchor,
    pub(super) common: Option<Anchor>,
    pub(super) worktree: Option<Anchor>,
    config: Arc<Config>,
    worktree_config: Option<Arc<Config>>,
    format: Format,
    settings: Settings,
}

/// Repository and worktree settings from the local configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub bare: bool,
    pub symlinks: bool,
    pub precompose_unicode: bool,
    pub ignore_case: bool,
}

impl Repository {
    /// Discover from a directory and its ancestors without reading process
    /// configuration, repository-selection variables, or config includes.
    pub fn discover(start: impl AsRef<Path>) -> Result<Self, Error> {
        Self::discover_inner(start.as_ref(), false)
    }

    pub(crate) fn discover_transport(start: &Path) -> Result<Self, Error> {
        Self::discover_inner(start, true)
    }

    fn discover_inner(original: &Path, transport: bool) -> Result<Self, Error> {
        if fsx::HARDENING != Hardening::Anchored {
            return Err(Error::Unsupported("anchored repository reads"));
        }
        // Preserve the caller's spelling in paths and diagnostics. Resolve
        // parent components before walking ancestors, since a parent above a
        // symlink must be determined by the filesystem.
        let start = if original
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            original.canonicalize()?
        } else {
            std::path::absolute(original)?
        };
        for path in start.ancestors() {
            if let Some(repo) = Self::candidate(path, transport, Entry::Standard)? {
                return Ok(repo);
            }
        }
        Err(Error::NotRepository(start))
    }

    /// Open exactly the approved endpoint, without walking to an ancestor repository.
    pub(crate) fn open_transport(path: &Path) -> Result<Self, Error> {
        if fsx::HARDENING != Hardening::Anchored {
            return Err(Error::Unsupported("anchored repository reads"));
        }
        let path = path.canonicalize()?;
        Self::candidate(&path, true, Entry::LocalTransport)?.ok_or(Error::NotRepository(path))
    }

    fn candidate(path: &Path, transport: bool, entry: Entry) -> Result<Option<Self>, Error> {
        let candidate = Anchor::open(path, Root::Worktree)?;
        match candidate.lstat(b".git")?.map(|meta| meta.kind) {
            Some(Kind::Dir) => {
                let git = candidate.sub(b".git")?;
                return Self::open(git, Some(candidate), transport, entry).map(Some);
            }
            Some(Kind::File { .. }) => {
                if entry == Entry::LocalTransport {
                    return Err(Error::Unsupported("local transport repository pointer"));
                }
                let pointer = read_optional(&candidate, b".git", POINTER_LIMIT)?
                    .ok_or(Error::Malformed("gitdir file"))?;
                let pointer = pointer
                    .strip_prefix(b"gitdir: ")
                    .ok_or(Error::Malformed("gitdir file"))?;
                let target = resolve_path(path, pointer)?.canonicalize()?;
                let git = Anchor::open(&target, Root::GitDir)?;
                return Self::open(git, Some(candidate), transport, entry).map(Some);
            }
            Some(_) => return Err(Error::Unsupported("non-regular .git entry")),
            None => {}
        }
        if candidate.lstat(b"HEAD")?.is_some()
            && (candidate.lstat(b"commondir")?.is_some()
                || (candidate.lstat(b"objects")?.is_some()
                    && (candidate.lstat(b"refs")?.is_some()
                        || candidate.lstat(b"reftable")?.is_some())))
        {
            return Self::open(candidate, None, transport, entry).map(Some);
        }
        Ok(None)
    }

    pub(crate) fn open_submodule(git: Anchor, worktree: Anchor) -> Result<Self, Error> {
        Self::open(git, Some(worktree), true, Entry::Submodule)
    }

    /// Open an absorbed module Git directory whose checkout is absent, for
    /// object and reference reads only.
    pub(crate) fn open_module_gitdir(git: Anchor) -> Result<Self, Error> {
        Self::open(git, None, true, Entry::Submodule)
    }

    fn open(
        git: Anchor,
        worktree: Option<Anchor>,
        transport: bool,
        entry: Entry,
    ) -> Result<Self, Error> {
        let pointer = read_optional(&git, b"commondir", POINTER_LIMIT)?;
        if pointer.is_some() {
            match entry {
                Entry::Standard => {}
                Entry::LocalTransport => {
                    return Err(Error::Unsupported("local transport repository pointer"));
                }
                Entry::Submodule => {
                    return Err(Error::Unsupported("submodule common directory redirect"));
                }
            }
        }
        let common = pointer
            .map(|pointer| {
                let path = resolve_path(git.display_path(), &pointer)?.canonicalize()?;
                Anchor::open(&path, Root::CommonDir).map_err(Error::from)
            })
            .transpose()?;
        let shared = common.as_ref().unwrap_or(&git);
        let config =
            Config::parse(read_optional(shared, b"config", METADATA_LIMIT)?.unwrap_or_default())?;
        let format = config.format(transport)?;
        let worktree_config = if format.worktree_config {
            read_optional(&git, b"config.worktree", METADATA_LIMIT)?
                .map(Config::parse)
                .transpose()?
        } else {
            None
        };
        let boolean = |key| {
            if let Some(value) = worktree_config
                .as_ref()
                .map(|c| c.boolean(b"core", key))
                .transpose()?
                .flatten()
            {
                return Ok::<_, Error>(Some(value));
            }
            config.boolean(b"core", key)
        };
        let worktree_setting = worktree_config
            .as_ref()
            .and_then(|c| c.get(b"core", None, b"worktree"))
            .or_else(|| config.get(b"core", None, b"worktree"));
        if let Some(setting) = worktree_setting
            && entry != Entry::Submodule
            && !names_discovered_worktree(
                &git,
                worktree.as_ref(),
                common.is_some(),
                setting.value.as_deref(),
            )?
        {
            return Err(Error::Unsupported("core.worktree"));
        }

        // The backward link is the .git file of a linked checkout. Discovery
        // from that checkout already holds its root, even if it was moved.
        let worktree = if common.is_some() && worktree.is_none() {
            let backlink = read_optional(&git, b"gitdir", POINTER_LIMIT)?
                .ok_or(Error::Malformed("linked worktree gitdir backlink"))?;
            let file = resolve_path(git.display_path(), &backlink)?;
            if file.file_name().is_none_or(|name| name != ".git") {
                return Err(Error::Malformed("linked worktree gitdir backlink"));
            }
            let parent = file
                .parent()
                .ok_or(Error::Malformed("linked worktree gitdir backlink"))?
                .canonicalize()?;
            let root = Anchor::open(&parent, Root::Worktree)?;
            let pointer = read_optional(&root, b".git", POINTER_LIMIT)?
                .ok_or(Error::Malformed("linked worktree gitdir backlink"))?;
            let target = resolve_path(
                &parent,
                pointer
                    .strip_prefix(b"gitdir: ")
                    .ok_or(Error::Malformed("gitdir file"))?,
            )?;
            if Anchor::open(&target, Root::GitDir)?.id()? != git.id()? {
                return Err(Error::Malformed("linked worktree gitdir backlink"));
            }
            Some(root)
        } else {
            worktree
        };
        let bare = if common.is_some() {
            // A linked worktree of a bare repository inherits core.bare
            // from the common config but is itself a working checkout.
            worktree_config
                .as_ref()
                .map(|c| c.boolean(b"core", b"bare"))
                .transpose()?
                .flatten()
                .unwrap_or(false)
        } else {
            boolean(b"bare")?.unwrap_or(worktree.is_none())
        };
        let settings = Settings {
            bare,
            symlinks: boolean(b"symlinks")?.unwrap_or(true),
            precompose_unicode: boolean(b"precomposeunicode")?.unwrap_or(false),
            ignore_case: boolean(b"ignorecase")?.unwrap_or(false),
        };

        shared.sub(b"objects")?;
        shared.sub(b"refs")?;
        read_optional(&git, b"HEAD", POINTER_LIMIT)?.ok_or(Error::Malformed("HEAD"))?;
        Ok(Self {
            git,
            common,
            worktree: worktree.filter(|_| !settings.bare),
            config: Arc::new(config),
            worktree_config: worktree_config.map(Arc::new),
            format,
            settings,
        })
    }

    pub(crate) fn transport_reftable(&self) -> Result<Option<crate::reftable::Stack>, Error> {
        if !self.format.reftable {
            return Ok(None);
        }
        let hash = match self.format.hash {
            super::HashKind::Sha1 => crate::reftable::Hash::Sha1,
            super::HashKind::Sha256 => crate::reftable::Hash::Sha256,
        };
        // The common stack owns shared refs. Its optional worktree stack
        // owns the linked HEAD, private namespace and corresponding logs.
        let stack = crate::reftable::Stack::for_worktree(self.shared(), &self.git, hash)
            .map_err(|error| Error::Filesystem(crate::Error::Other(Box::new(error))))?;
        Ok(Some(stack))
    }

    pub(crate) fn shared(&self) -> &Anchor {
        self.common.as_ref().unwrap_or(&self.git)
    }

    pub(crate) fn git_anchor(&self) -> &Anchor {
        &self.git
    }

    pub(crate) fn worktree_anchor(&self) -> Option<&Anchor> {
        self.worktree.as_ref()
    }

    pub fn git_dir(&self) -> &Path {
        self.git.display_path()
    }

    pub fn common_dir(&self) -> &Path {
        self.shared().display_path()
    }

    pub fn work_dir(&self) -> Option<&Path> {
        self.worktree.as_ref().map(Anchor::display_path)
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn worktree_config(&self) -> Option<&Config> {
        self.worktree_config.as_deref()
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }
}

/// Whether `core.worktree`, resolved against the Git directory as Git does,
/// names the very checkout discovery entered through. A submodule's Git
/// directory records its checkout this way; admitting only that agreement
/// never redirects the worktree elsewhere.
fn names_discovered_worktree(
    git: &Anchor,
    worktree: Option<&Anchor>,
    linked: bool,
    setting: Option<&[u8]>,
) -> Result<bool, Error> {
    let (Some(worktree), Some(setting)) = (worktree.filter(|_| !linked), setting) else {
        return Ok(false);
    };
    let Ok(path) = resolve_path(git.display_path(), setting)?.canonicalize() else {
        return Ok(false);
    };
    Ok(Anchor::open(&path, Root::Worktree)?.id()? == worktree.id()?)
}

fn resolve_path(base: &Path, bytes: &[u8]) -> Result<PathBuf, Error> {
    let bytes = bytes.trim_ascii_end();
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(Error::Malformed("repository path pointer"));
    }
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        Path::new(std::ffi::OsStr::from_bytes(bytes))
    };
    #[cfg(not(unix))]
    let path = Path::new(
        std::str::from_utf8(bytes).map_err(|_| Error::Malformed("repository path encoding"))?,
    );

    if !path.is_absolute()
        && (path.has_root()
            || matches!(
                path.components().next(),
                Some(std::path::Component::Prefix(_))
            ))
    {
        return Err(Error::Malformed("relative repository path pointer"));
    }
    Ok(base.join(path))
}

/// Resolve an explicit directory or gitfile without searching its ancestors.
/// Direct directory arguments retain the caller's relative spelling.
pub fn resolve_git_dir(directory: &Path, argument: &Path) -> Result<PathBuf, Error> {
    let path = directory.join(argument);
    let invalid = || Error::NotRepository(path.clone());
    let (target, spelling) = if let (Some(parent), Some(file)) = (path.parent(), path.file_name()) {
        let root = Anchor::open(parent, Root::Worktree)?;
        let name = file.as_encoded_bytes();
        match root.lstat(name)?.map(|meta| meta.kind) {
            Some(Kind::File { .. }) => {
                let bytes = read_optional(&root, name, POINTER_LIMIT)?.ok_or_else(invalid)?;
                let target =
                    resolve_path(parent, bytes.strip_prefix(b"gitdir: ").ok_or_else(invalid)?)?
                        .canonicalize()?;
                (target.clone(), target)
            }
            Some(Kind::Dir) => (path.clone(), argument.to_owned()),
            _ => return Err(invalid()),
        }
    } else {
        (path.clone(), argument.to_owned())
    };
    let git = Anchor::open(&target, Root::GitDir)?;
    if git.lstat(b"HEAD")?.is_none()
        || (git.lstat(b"commondir")?.is_none()
            && (git.lstat(b"objects")?.is_none() || git.lstat(b"refs")?.is_none()))
    {
        return Err(invalid());
    }
    Ok(spelling)
}
