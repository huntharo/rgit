//! Native Scalar enlistment management following ADR-0003 and ADR-0007.
//!
//! All repository and global config updates publish through lock-then-rename
//! with compare-and-swap under the lock. Enlistment deletion fails closed on
//! current-working-directory containment or symlink traversal, and no external
//! schedulers or hooks are ever invoked.

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
};

use crate::{
    Error, Repository,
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
const CONFIG_LIMIT: usize = 8 * 1024 * 1024;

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

/// Summary returned by [`reconfigure_all`].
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

fn canonicalize_path(path: &Path) -> Result<PathBuf, std::io::Error> {
    let canon = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        if let Some(s) = canon.to_str()
            && let Some(stripped) = s.strip_prefix(r"\\?\")
        {
            return Ok(PathBuf::from(stripped));
        }
    }
    Ok(canon)
}

/// Resolve an enlistment target directory to its outer enlistment root and Git
/// worktree root (`<enlistment>/src` if present, otherwise discovered worktree).
pub fn resolve_enlistment(target: &Path) -> Result<EnlistmentPaths, Error> {
    if target.as_os_str().is_empty() {
        return Err(Error::InvalidPath(Vec::new()));
    }
    let meta = fs::symlink_metadata(target)?;
    if !meta.is_dir() {
        return Err(Error::UnsupportedCapability(
            "scalar enlistment must be an existing directory",
        ));
    }
    let canonical = canonicalize_path(target)?;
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
            let resolved = canonicalize_path(target).unwrap_or_else(|_| target.to_path_buf());
            candidates.insert(path_to_config_bytes(&resolved)?);
            let src = resolved.join("src");
            candidates.insert(path_to_config_bytes(&src)?);
            resolved
        }
    };
    failpoint("scalar.unregister-before-publish")?;
    edit_global_repo_list(&global, SCALAR_REPO_KEY, None, &candidates)?;
    let _ = edit_global_repo_list(&global, MAINTENANCE_REPO_KEY, None, &candidates);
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
        let _ = edit_global_repo_list(&global, MAINTENANCE_REPO_KEY, None, &stale_bytes);
    }
    if !add_maintenance.is_empty() || !remove_maintenance.is_empty() {
        edit_global_repo_list_batch(
            &global,
            MAINTENANCE_REPO_KEY,
            &add_maintenance,
            &remove_maintenance,
        )?;
        counters.config_writes += 1;
    }

    Ok((report, counters))
}

/// Fail-closed enlistment deletion: refuses if the path is invalid, is a
/// symlink, does not identify an enlistment, or contains `cwd`/`invocation_dir`.
/// Unregisters from `scalar.repo` before removing the directory tree without
/// following symlinks outside the enlistment.
pub fn delete_enlistment(directory: &Path, cwd: &Path, target: &Path) -> Result<PathBuf, Error> {
    if target.as_os_str().is_empty() {
        return Err(Error::InvalidPath(Vec::new()));
    }
    let meta = fs::symlink_metadata(target)?;
    if meta.file_type().is_symlink() {
        return Err(Error::UnsupportedCapability(
            "refusing to delete symlink enlistment path",
        ));
    }
    if !meta.is_dir() {
        return Err(Error::UnsupportedCapability(
            "scalar delete target must be a directory",
        ));
    }
    let canonical = canonicalize_path(target)?;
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

    // Verify the directory is a Git enlistment (has `.git`, `src/.git`, or is registered).
    let has_git = canonical.join(".git").exists() || canonical.join("src").join(".git").exists();
    let (registered, _) = list_enlistments(directory, &[])?;
    let canon_bytes = path_to_config_bytes(&canonical)?;
    let src_bytes = path_to_config_bytes(&canonical.join("src"))?;
    let is_registered = registered
        .iter()
        .any(|entry| entry == &canon_bytes || entry == &src_bytes);
    if !has_git && !is_registered {
        return Err(Error::UnsupportedCapability(
            "target directory is not a scalar enlistment",
        ));
    }

    // Determine outer enlistment root if caller passed `<enlistment>/src`.
    let (enlistment_root, reported_repo) = if canonical.join("src").join(".git").exists() {
        (canonical.clone(), canonical.join("src"))
    } else if canonical.file_name().is_some_and(|n| n == "src")
        && canonical.join(".git").exists()
        && let Some(parent) = canonical.parent()
    {
        let parent = parent.to_path_buf();
        if canon_cwd.starts_with(&parent) || canon_dir.starts_with(&parent) {
            return Err(Error::UnsupportedCapability(
                "refusing to delete current working directory",
            ));
        }
        (parent, canonical.clone())
    } else {
        (canonical.clone(), canonical.clone())
    };

    let mut to_remove = BTreeSet::new();
    to_remove.insert(path_to_config_bytes(&enlistment_root)?);
    to_remove.insert(path_to_config_bytes(&reported_repo)?);
    to_remove.insert(canon_bytes);
    to_remove.insert(src_bytes);

    failpoint("scalar.delete-before-unregister")?;
    let global = global_config_path(directory)?;
    edit_global_repo_list(&global, SCALAR_REPO_KEY, None, &to_remove)?;
    let _ = edit_global_repo_list(&global, MAINTENANCE_REPO_KEY, None, &to_remove);

    failpoint("scalar.delete-before-remove")?;
    remove_tree_no_follow(&enlistment_root)?;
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

/// Recursively remove `root` without ever following symlinks (neither at `root`
/// nor inside any subdirectory). Read-only files/directories inside the tree
/// (such as Git packfiles) are made writable before removal on Unix/Windows.
fn remove_tree_no_follow(root: &Path) -> Result<(), Error> {
    let mut stack: Vec<(PathBuf, bool)> = vec![(root.to_path_buf(), false)];
    let mut visited = 0usize;
    while let Some((path, children_removed)) = stack.pop() {
        visited += 1;
        if visited > CONFIG_LIMIT {
            return Err(WorkflowError::Limit("scalar delete entry budget").into());
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if meta.file_type().is_symlink() {
            // Unlink the symlink itself; NEVER descend into its target!
            if let Err(err) = fs::remove_file(&path) {
                #[cfg(windows)]
                {
                    if fs::remove_dir(&path).is_ok() {
                        continue;
                    }
                }
                return Err(err.into());
            }
            continue;
        }
        if meta.is_dir() {
            if children_removed {
                make_writable_dir(&path);
                fs::remove_dir(&path)?;
            } else {
                make_writable_dir(&path);
                stack.push((path.clone(), true));
                for entry in fs::read_dir(&path)? {
                    let entry = entry?;
                    stack.push((entry.path(), false));
                }
            }
        } else {
            make_writable_file(&path, &meta);
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn make_writable_dir(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::symlink_metadata(path) {
            let mode = meta.permissions().mode();
            if mode & 0o700 != 0o700 {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn make_writable_file(path: &Path, meta: &fs::Metadata) {
    let mut perms = meta.permissions();
    if perms.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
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
    fn delete_refuses_symlink_outside_enlistment() -> Result<(), Box<dyn std::error::Error>> {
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
        remove_tree_no_follow(&enlist)?;
        assert!(!enlist.exists());
        assert!(
            secret.exists(),
            "symlink target outside enlistment was deleted!"
        );
        Ok(())
    }
}
