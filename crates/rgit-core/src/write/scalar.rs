//! Native Scalar enlistment management following ADR-0003, ADR-0004, and ADR-0007.
//!
//! All repository and global config updates publish through lock-then-rename
//! with compare-and-swap under the lock. Enlistment deletion uses handle-anchored
//! [`crate::fsx::Anchor`] traversal, fails closed on current-working-directory
//! containment, symlinks (including trailing-slash symlinks), or non-enlistment
//! targets, and never invokes external schedulers or hooks.

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
};

use crate::{
    Error, Repository,
    fsx::{Anchor, Kind, Root},
    store::{
        config::Config,
        config_stack::{self, Scope},
    },
};

use super::{
    LocalRepository,
    branch::{WorkflowError, native_bytes},
    config::{Edit, append, assignment, edit_named, header},
    failpoint, init,
};

const SCALAR_REPO_KEY: &[u8] = b"scalar.repo";
const MAINTENANCE_REPO_KEY: &[u8] = b"maintenance.repo";
const MAX_DELETE_ENTRIES: usize = 8 * 1024 * 1024;
const MAX_DELETE_DEPTH: usize = 256;

/// Recommended monorepo settings applied by `scalar clone`, `register`,
/// `reconfigure`, and `run config`.
pub const RECOMMENDED_SETTINGS: &[(&[u8], &[u8])] = &[
    (b"am.keepCR", b"true"),
    (b"commitGraph.changedPaths", b"true"),
    (b"core.autocrlf", b"false"),
    // Keep fsmonitor disabled per ADR-0006/ADR-0007 so native fetch/push/prefetch
    // remain admitted without launching an external fsmonitor daemon.
    (b"core.fsmonitor", b"false"),
    (b"core.safecrlf", b"false"),
    (b"core.untrackedCache", b"true"),
    (b"feature.manyFiles", b"true"),
    (b"fetch.showForcedUpdates", b"false"),
    (b"fetch.unpackLimit", b"1"),
    (b"fetch.writeCommitGraph", b"false"),
    (b"gc.auto", b"0"),
    (b"gui.GCWarning", b"false"),
    (b"index.skipHash", b"true"),
    (b"index.threads", b"true"),
    (b"index.version", b"4"),
    (b"log.excludeDecoration", b"refs/prefetch/*"),
    (b"merge.renames", b"true"),
    (b"merge.stat", b"false"),
    (b"pack.useBitmaps", b"false"),
    (b"receive.autoGC", b"false"),
    (b"status.aheadBehind", b"false"),
];

/// Background maintenance config adjustment mode (no OS schedulers are ever
/// installed per ADR-0007; only global `maintenance.repo` is maintained).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceMode {
    Enable,
    Disable,
    Keep,
}

/// Resolved enlistment paths: the outer enlistment root and the Git worktree
/// root (`<enlistment>/src` or `<enlistment>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnlistmentPaths {
    pub enlistment_root: PathBuf,
    pub worktree_root: PathBuf,
}

/// Summary returned by [`reconfigure_all`] / [`reconfigure_all_with_admission`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconfigureAllReport {
    pub reconfigured: Vec<PathBuf>,
    pub pruned_stale: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
}

/// Deterministic counters for scaling probes (no wall-clock dependency).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScalarWorkCounters {
    pub config_reads: usize,
    pub config_writes: usize,
    pub entries_scanned: usize,
}

/// Resolve the global configuration file path used for `scalar.repo` and
/// `maintenance.repo`.
pub fn global_config_path(directory: &Path) -> Result<PathBuf, Error> {
    Ok(config_stack::write_path(directory, Scope::Global)?)
}

/// Strip Windows verbatim prefixes (`\\?\UNC\server\share` -> `\\server\share`,
/// `\\?\C:\...` -> `C:\...`) without corrupting UNC network paths.
#[cfg_attr(not(windows), allow(dead_code))]
fn strip_windows_verbatim(path: &str) -> PathBuf {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(local) = path.strip_prefix(r"\\?\") {
        PathBuf::from(local)
    } else {
        PathBuf::from(path)
    }
}

/// Canonicalize `path` and normalize Windows verbatim prefixes cleanly.
pub fn canonicalize_path(path: &Path) -> Result<PathBuf, std::io::Error> {
    let canon = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        if let Some(s) = canon.to_str() {
            return Ok(strip_windows_verbatim(s));
        }
    }
    Ok(canon)
}

/// Strip trailing path separators (preserving filesystem roots) so leaf
/// `lstat` checks never follow a trailing-slash symlink on POSIX.
fn strip_trailing_separators(path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        let trimmed = trim_trailing_bytes(bytes, |b| b == b'/');
        if trimmed.is_empty() && bytes.starts_with(b"/") {
            PathBuf::from("/")
        } else {
            PathBuf::from(std::ffi::OsStr::from_bytes(trimmed))
        }
    }
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        let trimmed = raw.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            path.to_path_buf()
        } else if trimmed.len() == 2 && trimmed.ends_with(':') {
            // Preserve drive root `C:\`.
            PathBuf::from(format!("{trimmed}\\"))
        } else {
            PathBuf::from(trimmed)
        }
    }
}

#[cfg(unix)]
fn trim_trailing_bytes(mut bytes: &[u8], pred: impl Fn(u8) -> bool) -> &[u8] {
    while let Some(&last) = bytes.last() {
        if pred(last) {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

/// Return true only when `parent` is a genuine Scalar enlistment wrapper around
/// `src`: it has no `.git` of its own and contains no entries other than `src`
/// and optional `.scalarDiagnostics`.
fn is_verified_enlistment_wrapper(parent: &Path) -> bool {
    if parent.join(".git").exists() {
        return false;
    }
    let Ok(entries) = fs::read_dir(parent) else {
        return false;
    };
    let mut saw_src = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let name = entry.file_name();
        if name == "src" {
            saw_src = true;
        } else if name != ".scalarDiagnostics" {
            return false;
        }
    }
    saw_src
}

/// Resolve an enlistment target directory to its outer enlistment root and Git
/// worktree root (`<enlistment>/src` if present, otherwise discovered worktree).
pub fn resolve_enlistment(target: &Path) -> Result<EnlistmentPaths, Error> {
    if target.as_os_str().is_empty() {
        return Err(Error::InvalidPath(Vec::new()));
    }
    let trimmed = strip_trailing_separators(target);
    let meta = fs::symlink_metadata(&trimmed)?;
    if !meta.is_dir() {
        return Err(Error::UnsupportedCapability(
            "scalar enlistment must be an existing directory",
        ));
    }
    let canonical = canonicalize_path(&trimmed)?;
    let src = canonical.join("src");
    if !canonical.join(".git").exists() && src.join(".git").exists() {
        let src_canon = canonicalize_path(&src)?;
        return Ok(EnlistmentPaths {
            enlistment_root: canonical,
            worktree_root: src_canon,
        });
    }
    let repo = Repository::discover_queries(&canonical)?;
    let worktree_root = canonicalize_path(repo.work_dir().ok_or(Error::UnsupportedCapability(
        "bare repository is not a scalar enlistment",
    ))?)?;
    let enlistment_root = if worktree_root.file_name().is_some_and(|n| n == "src")
        && let Some(parent) = worktree_root.parent()
        && is_verified_enlistment_wrapper(parent)
    {
        parent.to_path_buf()
    } else {
        worktree_root.clone()
    };
    Ok(EnlistmentPaths {
        enlistment_root,
        worktree_root,
    })
}

/// Apply all recommended Scalar monorepo configuration keys to `worktree_root`
/// in a single atomic locked config publication.
pub fn apply_recommended_config(
    worktree_root: &Path,
    extra_settings: &[(&[u8], &[u8])],
) -> Result<bool, Error> {
    let local = LocalRepository::discover_tags(worktree_root)?;
    local.edit_config(|config| {
        let mut edits = Vec::new();
        let mut to_append = Vec::new();
        for &(key, value) in RECOMMENDED_SETTINGS.iter().chain(extra_settings.iter()) {
            plan_key_set(config, key, value, &mut edits, &mut to_append)?;
        }
        if !to_append.is_empty() {
            let mut appended = Vec::new();
            for (section, subsection, name, value) in to_append {
                appended.extend(header(section, subsection)?);
                appended.extend_from_slice(b"\n\t");
                appended.extend(assignment(name, value)?);
                appended.push(b'\n');
            }
            edits.push(append(config, appended));
        }
        Ok(edits)
    })
}

/// Register an enlistment's worktree in global `scalar.repo` (canonicalized,
/// deduplicated, locked CAS write) and apply recommended repository config.
pub fn register_enlistment(
    directory: &Path,
    target: &Path,
    maintenance: MaintenanceMode,
) -> Result<EnlistmentPaths, Error> {
    let paths = resolve_enlistment(target)?;
    apply_recommended_config(&paths.worktree_root, &[])?;
    let global = global_config_path(directory)?;
    let repo_bytes = path_to_config_bytes(&paths.worktree_root)?;
    failpoint("scalar.register-before-publish")?;
    edit_global_repo_list(
        &global,
        SCALAR_REPO_KEY,
        Some(&repo_bytes),
        &BTreeSet::new(),
    )?;
    apply_maintenance_registration(&global, &repo_bytes, maintenance)?;
    Ok(paths)
}

/// Register a freshly cloned enlistment after cloning and sparse-checkout setup.
pub fn finalize_clone(
    directory: &Path,
    worktree_root: &Path,
    no_tags: bool,
    maintenance: MaintenanceMode,
) -> Result<PathBuf, Error> {
    let canonical = canonicalize_path(worktree_root)?;
    failpoint("scalar.clone-before-config")?;
    let extra: &[(&[u8], &[u8])] = if no_tags {
        &[(b"remote.origin.tagOpt", b"--no-tags")]
    } else {
        &[]
    };
    apply_recommended_config(&canonical, extra)?;
    failpoint("scalar.clone-before-register")?;
    let global = global_config_path(directory)?;
    let repo_bytes = path_to_config_bytes(&canonical)?;
    edit_global_repo_list(
        &global,
        SCALAR_REPO_KEY,
        Some(&repo_bytes),
        &BTreeSet::new(),
    )?;
    apply_maintenance_registration(&global, &repo_bytes, maintenance)?;
    Ok(canonical)
}

/// Remove an enlistment from global `scalar.repo` (and `maintenance.repo`).
pub fn unregister_enlistment(directory: &Path, target: &Path) -> Result<PathBuf, Error> {
    let global = global_config_path(directory)?;
    let mut candidates = BTreeSet::new();
    let display_path = match resolve_enlistment(target) {
        Ok(paths) => {
            candidates.insert(path_to_config_bytes(&paths.worktree_root)?);
            candidates.insert(path_to_config_bytes(&paths.enlistment_root)?);
            paths.worktree_root
        }
        Err(_) => {
            let trimmed = strip_trailing_separators(target);
            let resolved = canonicalize_path(&trimmed).unwrap_or(trimmed);
            candidates.insert(path_to_config_bytes(&resolved)?);
            let src = resolved.join("src");
            candidates.insert(path_to_config_bytes(&src)?);
            resolved
        }
    };
    failpoint("scalar.unregister-before-publish")?;
    edit_global_repo_list(&global, SCALAR_REPO_KEY, None, &candidates)?;
    edit_global_repo_list(&global, MAINTENANCE_REPO_KEY, None, &candidates)?;
    Ok(display_path)
}

/// List all registered `scalar.repo` entries from the effective configuration
/// stack (including `-c` overrides), deduplicated while preserving order.
pub fn list_enlistments(
    directory: &Path,
    overrides: &[std::ffi::OsString],
) -> Result<(Vec<Vec<u8>>, ScalarWorkCounters), Error> {
    let mut counters = ScalarWorkCounters::default();
    let settings = config_stack::load(directory, None, None, true, overrides)?;
    counters.config_reads += 1;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for setting in &settings {
        counters.entries_scanned += 1;
        if setting.entry.section.eq_ignore_ascii_case(b"scalar")
            && setting.entry.subsection.is_none()
            && setting.entry.name.eq_ignore_ascii_case(b"repo")
            && let Some(value) = setting.entry.value.as_deref()
            && !value.is_empty()
            && seen.insert(value.to_vec())
        {
            out.push(value.to_vec());
        }
    }
    Ok((out, counters))
}

/// Re-apply recommended Scalar configuration to a single enlistment.
pub fn reconfigure_one(
    directory: &Path,
    target: &Path,
    maintenance: MaintenanceMode,
) -> Result<EnlistmentPaths, Error> {
    let paths = resolve_enlistment(target)?;
    failpoint("scalar.reconfigure-before-write")?;
    apply_recommended_config(&paths.worktree_root, &[])?;
    let global = global_config_path(directory)?;
    let repo_bytes = path_to_config_bytes(&paths.worktree_root)?;
    apply_maintenance_registration(&global, &repo_bytes, maintenance)?;
    Ok(paths)
}

/// Re-apply recommended Scalar configuration to all registered enlistments in
/// a single linear pass, pruning missing directories in one atomic config write.
pub fn reconfigure_all(
    directory: &Path,
    overrides: &[std::ffi::OsString],
    maintenance: MaintenanceMode,
) -> Result<(ReconfigureAllReport, ScalarWorkCounters), Error> {
    reconfigure_all_with_admission(directory, overrides, maintenance, |_| Ok(()))
}

/// Like [`reconfigure_all`], invoking `admit` on each discovered worktree
/// before touching its repository configuration (used by the CLI to enforce
/// `safe.directory` ownership and `safe.bareRepository` admission).
pub fn reconfigure_all_with_admission(
    directory: &Path,
    overrides: &[std::ffi::OsString],
    maintenance: MaintenanceMode,
    mut admit: impl FnMut(&Path) -> Result<(), Error>,
) -> Result<(ReconfigureAllReport, ScalarWorkCounters), Error> {
    let (entries, mut counters) = list_enlistments(directory, overrides)?;
    let global = global_config_path(directory)?;
    let mut report = ReconfigureAllReport::default();
    let mut stale_bytes = BTreeSet::new();
    let mut add_maintenance = Vec::new();
    let mut remove_maintenance = BTreeSet::new();

    for raw in entries {
        let path = bytes_to_path(&raw)?;
        if !path.exists() {
            stale_bytes.insert(raw);
            report.pruned_stale.push(path);
            continue;
        }
        failpoint("scalar.reconfigure-before-write")?;
        match resolve_enlistment(&path).and_then(|resolved| {
            admit(&resolved.worktree_root)?;
            apply_recommended_config(&resolved.worktree_root, &[])?;
            Ok(resolved)
        }) {
            Ok(resolved) => {
                counters.config_writes += 1;
                let bytes = path_to_config_bytes(&resolved.worktree_root)?;
                match maintenance {
                    MaintenanceMode::Enable => add_maintenance.push(bytes),
                    MaintenanceMode::Disable => {
                        remove_maintenance.insert(bytes);
                    }
                    MaintenanceMode::Keep => {}
                }
                report.reconfigured.push(resolved.worktree_root);
            }
            Err(error) => {
                report.failed.push((path, error.to_string()));
            }
        }
    }

    if !stale_bytes.is_empty() {
        edit_global_repo_list(&global, SCALAR_REPO_KEY, None, &stale_bytes)?;
        counters.config_writes += 1;
        remove_maintenance.extend(stale_bytes);
    }
    if !add_maintenance.is_empty() || !remove_maintenance.is_empty() {
        let changed = edit_global_repo_list_batch(
            &global,
            MAINTENANCE_REPO_KEY,
            &add_maintenance,
            &remove_maintenance,
        )?;
        if changed {
            counters.config_writes += 1;
        }
    }

    Ok((report, counters))
}

/// Fail-closed enlistment deletion: refuses if the path is invalid, is a
/// symlink (even with a trailing slash), does not identify an enlistment, or
/// contains `cwd`/`directory`. Never ascends to a parent directory when
/// deleting a standalone repo named `src`. Unregisters from `scalar.repo` and
/// `maintenance.repo` before removing the directory tree exclusively through
/// handle-anchored [`Anchor`] operations.
pub fn delete_enlistment(directory: &Path, cwd: &Path, target: &Path) -> Result<PathBuf, Error> {
    if target.as_os_str().is_empty() {
        return Err(Error::InvalidPath(Vec::new()));
    }
    let trimmed = strip_trailing_separators(target);
    let absolute = std::path::absolute(&trimmed)?;
    let parent_dir = absolute.parent().ok_or(Error::UnsupportedCapability(
        "refusing to delete filesystem root",
    ))?;
    let leaf_os = absolute.file_name().ok_or(Error::UnsupportedCapability(
        "refusing to delete filesystem root",
    ))?;
    let leaf_bytes = native_bytes(leaf_os)?;

    // Anchor the parent directory and inspect the final component via `lstat`
    // without following symlinks (even if the user supplied a trailing slash).
    let parent_anchor = Anchor::open(parent_dir, Root::Worktree)?;
    let meta = parent_anchor
        .lstat(&leaf_bytes)?
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "enlistment not found"))?;
    if matches!(meta.kind, Kind::Symlink) {
        return Err(Error::UnsupportedCapability(
            "refusing to delete symlink enlistment path",
        ));
    }
    if !matches!(meta.kind, Kind::Dir) {
        return Err(Error::UnsupportedCapability(
            "scalar delete target must be a directory",
        ));
    }

    let canonical = canonicalize_path(&absolute)?;
    if canonical.parent().is_none() {
        return Err(Error::UnsupportedCapability(
            "refusing to delete filesystem root",
        ));
    }
    let canon_cwd = canonicalize_path(cwd)?;
    let canon_dir = canonicalize_path(directory)?;
    if canon_cwd.starts_with(&canonical) || canon_dir.starts_with(&canonical) {
        return Err(Error::UnsupportedCapability(
            "refusing to delete current working directory",
        ));
    }

    // Verify the target is a Git enlistment (has `.git`, `src/.git`, or is registered).
    let has_git = canonical.join(".git").exists() || canonical.join("src").join(".git").exists();
    let (registered, _) = list_enlistments(directory, &[])?;
    let canon_bytes = path_to_config_bytes(&canonical)?;
    let src_path = canonical.join("src");
    let src_bytes = path_to_config_bytes(&src_path)?;
    let is_registered = registered
        .iter()
        .any(|entry| entry == &canon_bytes || entry == &src_bytes);
    if !has_git && !is_registered {
        return Err(Error::UnsupportedCapability(
            "target directory is not a scalar enlistment",
        ));
    }

    // Never auto-ascend to `canonical.parent()`: delete only the directory the
    // caller named. If `canonical` itself wraps `src/.git`, report `canonical/src`
    // and unregister both `canonical` and `canonical/src`.
    let reported_repo = if !canonical.join(".git").exists() && src_path.join(".git").exists() {
        src_path
    } else {
        canonical.clone()
    };

    let mut to_remove = BTreeSet::new();
    to_remove.insert(canon_bytes);
    to_remove.insert(src_bytes);
    to_remove.insert(path_to_config_bytes(&reported_repo)?);

    failpoint("scalar.delete-before-unregister")?;
    let global = global_config_path(directory)?;
    edit_global_repo_list(&global, SCALAR_REPO_KEY, None, &to_remove)?;
    edit_global_repo_list(&global, MAINTENANCE_REPO_KEY, None, &to_remove)?;

    failpoint("scalar.delete-before-remove")?;
    remove_tree_anchored(&parent_anchor, &leaf_bytes)?;
    Ok(reported_repo)
}

fn apply_maintenance_registration(
    global: &Path,
    repo_bytes: &[u8],
    maintenance: MaintenanceMode,
) -> Result<(), Error> {
    match maintenance {
        MaintenanceMode::Enable => {
            edit_global_repo_list(
                global,
                MAINTENANCE_REPO_KEY,
                Some(repo_bytes),
                &BTreeSet::new(),
            )?;
        }
        MaintenanceMode::Disable => {
            let mut remove = BTreeSet::new();
            remove.insert(repo_bytes.to_vec());
            edit_global_repo_list(global, MAINTENANCE_REPO_KEY, None, &remove)?;
        }
        MaintenanceMode::Keep => {}
    }
    Ok(())
}

fn edit_global_repo_list(
    path: &Path,
    key: &[u8],
    add: Option<&[u8]>,
    remove: &BTreeSet<Vec<u8>>,
) -> Result<bool, Error> {
    let adds: Vec<Vec<u8>> = add.map(|b| vec![b.to_vec()]).unwrap_or_default();
    edit_global_repo_list_batch(path, key, &adds, remove)
}

fn edit_global_repo_list_batch(
    path: &Path,
    key: &[u8],
    adds: &[Vec<u8>],
    remove: &BTreeSet<Vec<u8>>,
) -> Result<bool, Error> {
    if adds.is_empty() && remove.is_empty() {
        return Ok(false);
    }
    let parent = path
        .parent()
        .ok_or(WorkflowError::Malformed("global config parent"))?;
    let file_name = path
        .file_name()
        .ok_or(WorkflowError::Malformed("global config filename"))?;
    let root = init::open_or_create(parent)?;
    let (section, name) = split_two_part_key(key)?;
    let file_bytes = native_bytes(file_name)?;
    edit_named(
        &root,
        &file_bytes,
        |config| {
            let mut edits = Vec::new();
            let mut seen: HashSet<Vec<u8>> = HashSet::new();
            for (entry, range) in config.entries().iter().zip(&config.variables) {
                if entry.section.eq_ignore_ascii_case(section)
                    && entry.subsection.is_none()
                    && entry.name.eq_ignore_ascii_case(name)
                {
                    let val = entry.value.as_deref().unwrap_or_default();
                    if remove.contains(val) || !seen.insert(val.to_vec()) {
                        edits.push((range.clone(), Vec::new()));
                    }
                }
            }
            let mut new_entries = Vec::new();
            for candidate in adds {
                if !remove.contains(candidate) && seen.insert(candidate.clone()) {
                    new_entries.push(candidate.as_slice());
                }
            }
            if !new_entries.is_empty() {
                let mut bytes = header(section, None)?;
                for value in new_entries {
                    bytes.extend_from_slice(b"\n\t");
                    bytes.extend(assignment(name, value)?);
                }
                bytes.push(b'\n');
                edits.push(append(config, bytes));
            }
            Ok((edits, ()))
        },
        |()| Ok(()),
    )
}

fn split_two_part_key(key: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let dot = key
        .iter()
        .position(|&b| b == b'.')
        .ok_or(WorkflowError::Malformed("config key"))?;
    Ok((&key[..dot], &key[dot + 1..]))
}

type AppendSetting<'a> = (&'a [u8], Option<&'a [u8]>, &'a [u8], &'a [u8]);

fn plan_key_set<'a>(
    config: &Config,
    key: &'a [u8],
    value: &'a [u8],
    edits: &mut Vec<Edit>,
    to_append: &mut Vec<AppendSetting<'a>>,
) -> Result<(), Error> {
    let dot = key
        .iter()
        .position(|&b| b == b'.')
        .ok_or(WorkflowError::Malformed("config key"))?;
    let section = &key[..dot];
    let rest = &key[dot + 1..];
    let (subsection, name) = match rest.iter().rposition(|&b| b == b'.') {
        Some(i) => (Some(&rest[..i]), &rest[i + 1..]),
        None => (None, rest),
    };
    let mut matched = false;
    let replacement = assignment(name, value)?;
    for (entry, range) in config.entries().iter().zip(&config.variables) {
        if entry.section.eq_ignore_ascii_case(section)
            && entry.subsection.as_deref() == subsection
            && entry.name.eq_ignore_ascii_case(name)
        {
            if !matched {
                matched = true;
                if entry.value.as_deref() != Some(value) {
                    edits.push((range.clone(), replacement.clone()));
                }
            } else {
                edits.push((range.clone(), Vec::new()));
            }
        }
    }
    if !matched {
        to_append.push((section, subsection, name, value));
    }
    Ok(())
}

fn path_to_config_bytes(path: &Path) -> Result<Vec<u8>, Error> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(path.as_os_str().as_bytes().to_vec())
    }
    #[cfg(windows)]
    {
        let s = path
            .to_str()
            .ok_or_else(|| Error::InvalidPath(Vec::new()))?;
        Ok(s.replace('\\', "/").into_bytes())
    }
}

fn bytes_to_path(bytes: &[u8]) -> Result<PathBuf, Error> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(windows)]
    {
        let s = std::str::from_utf8(bytes).map_err(|_| Error::InvalidPath(bytes.to_vec()))?;
        Ok(PathBuf::from(s))
    }
}

/// Remove the directory `name` under `parent` exclusively through
/// handle-anchored [`Anchor`] operations (`sub`, `read_dir_types`,
/// `adjust_directory_mode`, `unlink`, `rmdir`), eliminating path-based TOCTOU
/// symlink-swap races.
fn remove_tree_anchored(parent: &Anchor, name: &[u8]) -> Result<(), Error> {
    let Some(meta) = parent.lstat(name)? else {
        return Ok(());
    };
    if matches!(meta.kind, Kind::Symlink) {
        return Err(Error::UnsupportedCapability(
            "refusing to delete symlink enlistment path",
        ));
    }
    if !matches!(meta.kind, Kind::Dir) {
        return Err(Error::UnsupportedCapability(
            "scalar delete target must be a directory",
        ));
    }
    let root = parent.sub(name)?;
    let mut visited = 0usize;
    remove_dir_contents_anchored(&root, 0, &mut visited)?;
    drop(root);
    #[cfg(unix)]
    let _ = parent.adjust_directory_mode(|mode| mode | 0o700);
    parent.rmdir(name)?;
    Ok(())
}

fn remove_dir_contents_anchored(
    dir: &Anchor,
    depth: usize,
    visited: &mut usize,
) -> Result<(), Error> {
    if depth > MAX_DELETE_DEPTH {
        return Err(WorkflowError::Limit("scalar delete directory depth").into());
    }
    #[cfg(unix)]
    let _ = dir.adjust_directory_mode(|mode| mode | 0o700);
    let entries = dir.read_dir_types(b"")?;
    for (entry_name, kind) in entries {
        *visited += 1;
        if *visited > MAX_DELETE_ENTRIES {
            return Err(WorkflowError::Limit("scalar delete entry budget").into());
        }
        if matches!(kind, Kind::Dir) {
            let child = dir.sub(&entry_name)?;
            remove_dir_contents_anchored(&child, depth + 1, visited)?;
            drop(child);
            dir.rmdir(&entry_name)?;
        } else {
            dir.unlink(&entry_name)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::{InitOptions, init};

    #[test]
    fn recommended_settings_keys_are_valid_and_sorted() {
        for window in RECOMMENDED_SETTINGS.windows(2) {
            assert!(
                window[0].0 < window[1].0,
                "RECOMMENDED_SETTINGS must be strictly sorted"
            );
        }
    }

    #[test]
    fn strip_windows_verbatim_preserves_unc_and_disk_paths() {
        assert_eq!(
            strip_windows_verbatim(r"\\?\UNC\server\share\repo"),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            strip_windows_verbatim(r"\\?\C:\Users\dev\repo"),
            PathBuf::from(r"C:\Users\dev\repo")
        );
        assert_eq!(
            strip_windows_verbatim(r"C:\Users\dev\repo"),
            PathBuf::from(r"C:\Users\dev\repo")
        );
    }

    #[test]
    fn anchored_delete_does_not_follow_symlink_outside_enlistment()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside)?;
        let secret = outside.join("keep.txt");
        fs::write(&secret, b"do not delete")?;

        let enlist = tmp.path().join("enlist");
        let src = enlist.join("src");
        init(&src, &InitOptions::default())?;

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, src.join("escape_link"))?;
        }
        let parent = Anchor::open(tmp.path(), Root::Worktree)?;
        remove_tree_anchored(&parent, b"enlist")?;
        assert!(!enlist.exists());
        assert!(
            secret.exists(),
            "symlink target outside enlistment was deleted!"
        );
        Ok(())
    }

    #[test]
    fn delete_standalone_repo_named_src_preserves_parent_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let workspace = tmp.path().join("workspace");
        let standalone_src = workspace.join("src");
        let sibling = workspace.join("keep_me.txt");
        init(&standalone_src, &InitOptions::default())?;
        fs::write(&sibling, b"sibling data")?;
        let global_cfg = tmp.path().join("global.gitconfig");

        crate::environment::with_overrides(
            vec![
                (
                    std::ffi::OsString::from("GIT_CONFIG_NOSYSTEM"),
                    Some(std::ffi::OsString::from("1")),
                ),
                (
                    std::ffi::OsString::from("GIT_CONFIG_GLOBAL"),
                    Some(global_cfg.into_os_string()),
                ),
                (std::ffi::OsString::from("GIT_CONFIG_COUNT"), None),
            ],
            || delete_enlistment(tmp.path(), tmp.path(), &standalone_src),
        )?;

        assert!(
            !standalone_src.exists(),
            "standalone src repo should be removed"
        );
        assert!(
            workspace.exists(),
            "parent workspace directory must survive"
        );
        assert!(
            sibling.exists(),
            "sibling file in parent directory must survive"
        );
        Ok(())
    }
}
