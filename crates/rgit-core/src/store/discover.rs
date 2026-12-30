//! Repository roots from the gitrepository-layout and git-worktree formats.

use std::{
    cell::RefCell,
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

/// CLI discovery inputs. These apply only to the command's starting
/// directory, never to independent transports or nested repositories.
#[derive(Default)]
pub struct Selection {
    pub start: PathBuf,
    pub git_dir: Option<PathBuf>,
    pub work_tree: Option<PathBuf>,
    pub attr_source: Option<Vec<u8>>,
    pub ceilings: Vec<PathBuf>,
    pub across_filesystems: bool,
    pub query_layout: bool,
}

thread_local! {
    static SELECTION: RefCell<Option<Selection>> = const { RefCell::new(None) };
}

impl Selection {
    /// Scope discovery to one invocation without changing environment or cwd.
    pub fn run<T>(self, operation: impl FnOnce() -> T) -> T {
        struct Restore(Option<Selection>);
        impl Drop for Restore {
            fn drop(&mut self) {
                SELECTION.replace(self.0.take());
            }
        }
        let _restore = Restore(SELECTION.replace(Some(self)));
        operation()
    }

    pub fn explicit_work_tree() -> bool {
        SELECTION.with_borrow(|s| s.as_ref().is_some_and(|s| s.work_tree.is_some()))
    }

    pub fn explicit_git_dir() -> Option<PathBuf> {
        SELECTION.with_borrow(|s| s.as_ref()?.git_dir.clone())
    }

    pub fn explicit_attr_source() -> Option<Vec<u8>> {
        SELECTION.with_borrow(|s| s.as_ref()?.attr_source.clone())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    Standard,
    LocalTransport,
    Submodule,
}

#[derive(Clone)]
pub struct Repository {
    pub(super) git: Anchor,
    pub(super) read_alternates: Vec<PathBuf>,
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

pub(crate) fn protected_directory(root: &crate::fsx::Anchor, entries: &[PathBuf]) -> bool {
    if entries.iter().any(|entry| entry == Path::new("*")) {
        return true;
    }
    let mut entries = entries
        .iter()
        .filter(|entry| entry.is_absolute())
        .peekable();
    if entries.peek().is_none() {
        return false;
    }
    let Some(canonical) = canonical_root(root) else {
        return false;
    };
    let path = canonical.as_path();
    entries.any(|entry| safe_directory(entry, path))
}

fn canonical_root(root: &crate::fsx::Anchor) -> Option<PathBuf> {
    // Discovery preserves the caller's spelling, which can use a symlink on
    // Unix or a DOS path on Windows. Canonicalize it like the allowance, then
    // verify the name still identifies the held directory.
    let path = root.display_path().canonicalize().ok()?;
    let reopened = crate::fsx::Anchor::open(&path, crate::fsx::Root::Worktree).ok()?;
    (reopened.id().ok()? == root.id().ok()?).then_some(path)
}

fn safe_directory(entry: &std::path::Path, root: &std::path::Path) -> bool {
    if entry.file_name().is_some_and(|name| name == "*") {
        return entry
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .is_some_and(|parent| root != parent && root.starts_with(parent));
    }
    entry.canonicalize().is_ok_and(|path| path == root)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn owned_by_current_user(anchor: &crate::fsx::Anchor) -> Result<bool, crate::Error> {
    anchor.owned_by(crate::fsx::current_owner()?)
}

#[cfg(windows)]
pub(crate) fn owned_by_current_user(anchor: &crate::fsx::Anchor) -> Result<bool, crate::Error> {
    anchor.owned_by_current_user()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn owned_by_current_user(_: &crate::fsx::Anchor) -> Result<bool, crate::Error> {
    Ok(false)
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
        Self::find(&start, |_, git, worktree, selection| {
            Self::open(git, worktree, transport, Entry::Standard, selection)
        })?
        .ok_or(Error::NotRepository(start))
    }

    // Admission and discovery must stop at exactly the same boundary.
    fn find<T>(
        start: &Path,
        found: impl FnOnce(&Path, Anchor, Option<Anchor>, Option<&Selection>) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        SELECTION.with_borrow(|current| {
            let selection = current.as_ref().filter(|s| s.start == start);
            if let Some(argument) = selection.and_then(|s| s.git_dir.as_deref()) {
                let path = resolve_git_dir(start, argument)?;
                let git = Anchor::open(&start.join(path).canonicalize()?, Root::GitDir)?;
                return found(start, git, None, selection).map(Some);
            }
            let mut volume = None;
            for path in start.ancestors() {
                if path != start
                    && selection.is_some_and(|s| s.ceilings.iter().any(|ceiling| ceiling == path))
                {
                    break;
                }
                let candidate = Anchor::open(path, Root::Worktree)?;
                if selection.is_some_and(|s| !s.across_filesystems) {
                    let current = candidate.id()?.volume;
                    if volume.replace(current).is_some_and(|v| v != current) {
                        break;
                    }
                }
                if let Some((git, worktree)) = Self::roots(candidate, Entry::Standard)? {
                    return found(path, git, worktree, selection).map(Some);
                }
            }
            Ok(None)
        })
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
        Self::roots(Anchor::open(path, Root::Worktree)?, entry)?
            .map(|(git, worktree)| Self::open(git, worktree, transport, entry, None))
            .transpose()
    }

    /// Check CLI discovery before parsing repository configuration. The
    /// caller supplies only system, global and command-scope allowances.
    pub fn check_ownership(start: &Path, safe: &[PathBuf]) -> Result<(), Error> {
        Self::find(start, |path, git, worktree, _| {
            let root = worktree.as_ref().unwrap_or(&git);
            if protected_directory(root, safe) {
                return Ok(());
            }
            let simulated = crate::environment::var_os("GIT_TEST_ASSUME_DIFFERENT_OWNER")
                .is_some_and(|v| {
                    !matches!(
                        v.to_ascii_lowercase().as_encoded_bytes(),
                        b"" | b"0" | b"false" | b"off" | b"no"
                    )
                });
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let uid = fsx::current_owner()?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let owned = |dir: &Anchor| dir.owned_by(uid);
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let owned = owned_by_current_user;
            if simulated || !owned(&git)? || (worktree.is_some() && !owned(root)?) {
                return Err(Error::DubiousOwnership(path.to_owned()));
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if worktree.is_some() && !root.git_entry_owned_by(uid)? {
                return Err(Error::DubiousOwnership(path.to_owned()));
            }
            if let Some(shared) = Self::common_root(&git, Entry::Standard)?
                && !owned(&shared)?
            {
                return Err(Error::DubiousOwnership(path.to_owned()));
            }
            Ok(())
        })?;
        Ok(())
    }

    fn roots(candidate: Anchor, entry: Entry) -> Result<Option<(Anchor, Option<Anchor>)>, Error> {
        let path = candidate.display_path();
        match candidate.lstat(b".git")?.map(|meta| meta.kind) {
            Some(Kind::Dir) => {
                let git = candidate.sub(b".git")?;
                return Ok(Some((git, Some(candidate))));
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
                return Ok(Some((git, Some(candidate))));
            }
            Some(Kind::Symlink | Kind::Other) => {
                return Err(Error::Unsupported("non-regular .git entry"));
            }
            None => {}
        }
        if candidate.lstat(b"HEAD")?.is_some()
            && (candidate.lstat(b"commondir")?.is_some()
                || (candidate.lstat(b"objects")?.is_some()
                    && (candidate.lstat(b"refs")?.is_some()
                        || candidate.lstat(b"reftable")?.is_some())))
        {
            return Ok(Some((candidate, None)));
        }
        Ok(None)
    }

    pub(crate) fn open_submodule(git: Anchor, worktree: Anchor) -> Result<Self, Error> {
        Self::open(git, Some(worktree), true, Entry::Submodule, None)
    }

    /// Open an absorbed module Git directory whose checkout is absent, for
    /// object and reference reads only.
    pub(crate) fn open_module_gitdir(git: Anchor) -> Result<Self, Error> {
        Self::open(git, None, true, Entry::Submodule, None)
    }

    fn common_root(git: &Anchor, entry: Entry) -> Result<Option<Anchor>, Error> {
        let pointer = read_optional(git, b"commondir", POINTER_LIMIT)?;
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
        pointer
            .map(|pointer| {
                let path = resolve_path(git.display_path(), &pointer)?.canonicalize()?;
                Anchor::open(&path, Root::CommonDir).map_err(Error::from)
            })
            .transpose()
    }

    fn open(
        git: Anchor,
        worktree: Option<Anchor>,
        transport: bool,
        entry: Entry,
        selection: Option<&Selection>,
    ) -> Result<Self, Error> {
        let common = Self::common_root(&git, entry)?;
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
        // Without a declared non-negative format, Git infers the layout
        // from the discovered roots instead of applying local redirects.
        let declared = format.version >= 0
            && config
                .get(b"core", None, b"repositoryformatversion")
                .is_some();
        let worktree_setting = worktree_config
            .as_ref()
            .and_then(|c| c.get(b"core", None, b"worktree"))
            .or_else(|| config.get(b"core", None, b"worktree").filter(|_| declared));
        let explicit_tree = selection.and_then(|s| s.work_tree.as_deref());
        let explicit_git = selection.is_some_and(|s| s.git_dir.is_some());
        let worktree = if let Some(path) = explicit_tree {
            Some(Anchor::open(path, Root::Worktree)?)
        } else if let Some(setting) = worktree_setting
            && entry != Entry::Submodule
            && !names_discovered_worktree(
                &git,
                worktree.as_ref(),
                common.is_some(),
                setting.value.as_deref(),
            )?
        {
            // A local setting can describe a different checkout for layout
            // queries. Never let it redirect a mutation or execution.
            if !selection.is_some_and(|s| s.query_layout) {
                return Err(Error::Unsupported("core.worktree"));
            }
            let value = setting
                .value
                .as_deref()
                .ok_or(Error::Malformed("core.worktree"))?;
            let path = resolve_path(git.display_path(), value)?.canonicalize()?;
            Some(Anchor::open(&path, Root::Worktree)?)
        } else if let Some(s) = selection.filter(|_| explicit_git) {
            Some(Anchor::open(&s.start, Root::Worktree)?)
        } else {
            worktree
        };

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
        let bare = if explicit_tree.is_some() {
            false
        } else if common.is_some() {
            // A linked worktree of a bare repository inherits core.bare
            // from the common config but is itself a working checkout.
            worktree_config
                .as_ref()
                .map(|c| c.boolean(b"core", b"bare"))
                .transpose()?
                .flatten()
                .unwrap_or(false)
        } else {
            boolean(b"bare")?
                .filter(|_| declared)
                .unwrap_or(worktree.is_none())
        };
        let settings = Settings {
            bare,
            symlinks: boolean(b"symlinks")?.unwrap_or(true),
            precompose_unicode: boolean(b"precomposeunicode")?.unwrap_or(false),
            ignore_case: boolean(b"ignorecase")?.unwrap_or(false),
        };

        shared.sub(b"objects")?;
        shared.sub(b"refs")?;
        if !valid_head(&git)? {
            return Err(Error::Malformed("HEAD"));
        }
        let repo = Self {
            read_alternates: Vec::new(),
            git,
            common,
            worktree: worktree.filter(|_| !settings.bare),
            config: Arc::new(config),
            worktree_config: worktree_config.map(Arc::new),
            format,
            settings,
        };
        if !crate::fsx::allow_invalid_fsync_config() {
            let _ = repo.fsync_policy()?;
        }
        Ok(repo)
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
        let mut stack = crate::reftable::Stack::for_worktree(self.shared(), &self.git, hash)
            .map_err(|error| Error::Filesystem(crate::Error::Other(Box::new(error))))?;
        stack.set_lock_timeout(self.reftable_timeout().map_err(Error::Filesystem)?);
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

    // Reuse one anchored fixture across the in-memory transport policy table.
    #[cfg(test)]
    pub(crate) fn set_test_config(&mut self, entries: Vec<super::config::Entry>) {
        self.config = Arc::new(Config::from_entries(entries));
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

    /// Resolve the effective [`crate::fsx::FsyncPolicy`] from system, global,
    /// repository-local, worktree, environment, and CLI `-c` configuration,
    /// expanding `[include]` and `[includeIf]` sections when present.
    pub fn fsync_policy(&self) -> Result<crate::fsx::FsyncPolicy, Error> {
        let external = crate::fsx::external_fsync_config();
        let overrides = crate::config_overrides();
        let cli = overrides.as_deref().map_or(&[][..], Config::entries);
        let has_include = |entries: &[crate::store::config::Entry]| {
            entries.iter().any(|entry| {
                entry.section.eq_ignore_ascii_case(b"include")
                    || entry.section.eq_ignore_ascii_case(b"includeif")
            })
        };

        if external
            .as_deref()
            .is_some_and(|cfg| cfg.has_conditional_include)
        {
            let dir = self.work_dir().unwrap_or_else(|| self.git_dir());
            let loaded = crate::store::config_stack::load(dir, Some(self), None, true, &[])?;
            return crate::fsx::FsyncPolicy::resolve_entries(
                loaded.iter().map(|s| &s.entry).chain(cli.iter()),
            );
        }

        let pre = external.as_deref().map_or(&[][..], |cfg| &cfg.pre_repo);
        let env_cmd = external.as_deref().map_or(&[][..], |cfg| &cfg.env_command);
        let repo_has_includes = has_include(self.config.entries())
            || self
                .worktree_config
                .as_deref()
                .is_some_and(|cfg| has_include(cfg.entries()));
        if repo_has_includes {
            let loaded = crate::store::config_stack::load_repo_only(self)?;
            return crate::fsx::FsyncPolicy::resolve_entries(
                pre.iter()
                    .chain(loaded.iter().map(|s| &s.entry))
                    .chain(env_cmd.iter())
                    .chain(cli.iter()),
            );
        }

        let local = self.config.entries();
        let worktree = self
            .worktree_config
            .as_deref()
            .map_or(&[][..], Config::entries);
        crate::fsx::FsyncPolicy::resolve_entries(
            pre.iter()
                .chain(local.iter())
                .chain(worktree.iter())
                .chain(env_cmd.iter())
                .chain(cli.iter()),
        )
    }

    pub(crate) fn enter_fsync_policy(&self) -> Result<crate::fsx::FsyncPolicyGuard, Error> {
        let policy = match self.fsync_policy() {
            Ok(policy) => policy,
            Err(_) if crate::fsx::allow_invalid_fsync_config() => {
                crate::fsx::FsyncPolicy::default()
            }
            Err(error) => return Err(error),
        };
        Ok(crate::fsx::enter_fsync_policy(policy))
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
            Some(Kind::Symlink | Kind::Other) | None => return Err(invalid()),
        }
    } else {
        (path.clone(), argument.to_owned())
    };
    let git = Anchor::open(&target, Root::GitDir)?;
    if !valid_head(&git)?
        || (git.lstat(b"commondir")?.is_none()
            && (git.lstat(b"objects")?.is_none() || git.lstat(b"refs")?.is_none()))
    {
        return Err(invalid());
    }
    Ok(spelling)
}

// Discovery accepts a symbolic refs/ target or a hexadecimal object name.
// Resolving the target and checking its hash width belong to the ref reader.
fn valid_head(git: &Anchor) -> Result<bool, Error> {
    let Some(head) = read_optional(git, b"HEAD", POINTER_LIMIT)? else {
        return Ok(false);
    };
    if let Some(target) = head.strip_prefix(b"ref:") {
        return Ok(target.trim_ascii_start().starts_with(b"refs/"));
    }
    Ok(head
        .get(..40)
        .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)))
}

#[cfg(test)]
mod boundary_policy_matrix_audit {
    use super::*;

    #[test]
    fn protected_directories_require_exact_roots_or_strict_descendants() -> Result<(), crate::Error>
    {
        let tmp = tempfile::tempdir()?;
        let parent = tmp.path().join("repo");
        let child = parent.join("child");
        let sibling = tmp.path().join("repo-other");
        std::fs::create_dir_all(&child)?;
        std::fs::create_dir(&sibling)?;
        for (path, exact, descendant) in [
            (&parent, true, false),
            (&child, false, true),
            (&sibling, false, false),
        ] {
            let root = Anchor::open(path, Root::Worktree)?;
            for (entry, allowed) in [
                (parent.clone(), exact),
                (parent.join("*"), descendant),
                (PathBuf::from("*"), true),
                (PathBuf::from("repo"), false),
            ] {
                assert_eq!(protected_directory(&root, &[entry]), allowed, "{path:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn local_transport_refuses_gitdir_pointers_before_resolution() -> Result<(), crate::Error> {
        let tmp = tempfile::tempdir()?;
        std::fs::write(tmp.path().join(".git"), b"gitdir: missing\n")?;
        assert!(matches!(
            Repository::open_transport(tmp.path()),
            Err(Error::Unsupported("local transport repository pointer"))
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_fifo_leaves_are_never_regular_metadata() -> Result<(), crate::Error> {
        let tmp = tempfile::tempdir()?;
        let root = Anchor::open(tmp.path(), Root::Worktree)?;
        let leaf = tmp.path().join(".git");
        std::fs::write(tmp.path().join("outside"), b"sentinel")?;
        for kind in [Kind::Symlink, Kind::Other] {
            if kind == Kind::Symlink {
                std::os::unix::fs::symlink("outside", &leaf)?;
            } else {
                assert!(
                    std::process::Command::new("mkfifo")
                        .arg(&leaf)
                        .status()?
                        .success()
                );
            }
            assert_eq!(root.lstat(b".git")?.map(|meta| meta.kind), Some(kind));
            assert!(root.open_read(b".git").is_err());
            assert!(matches!(
                Repository::open_transport(tmp.path()),
                Err(Error::Unsupported("non-regular .git entry"))
            ));
            assert_eq!(std::fs::read(tmp.path().join("outside"))?, b"sentinel");
            std::fs::remove_file(&leaf)?;
        }
        Ok(())
    }
}
