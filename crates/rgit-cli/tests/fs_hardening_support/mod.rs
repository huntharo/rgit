//! Adversarial filesystem oracle for PWR-194 (ADR 0004). Tests only.
//!
//! Builds on the lifecycle oracle (`lifecycle_support`, shared by `#[path]`)
//! and adds: an outside-the-policy-root decoy tree recorded with inodes, the
//! directory swap used by every scenario (move the original aside, put a
//! symlink or junction to the decoy in its place, restore afterwards), and
//! strict reporting for each required case.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::lifecycle_support::proc::{Result, Snap, snapshot};

/// Run a required scenario and preserve its name in any failure.
pub fn case(name: &str, body: impl FnOnce() -> Result) -> Result {
    body().map_err(|error| format!("{name}: {error}"))?;
    eprintln!("PASS: {name}");
    Ok(())
}

/// Inode (Unix) of an entry, not following a final symlink; 0 elsewhere
/// (std exposes no stable file index on Windows).
pub fn inode(path: &Path) -> Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(fs::symlink_metadata(path)?.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = fs::symlink_metadata(path)?;
        Ok(0)
    }
}

/// Bytes, kind and inode of every entry beneath a root (symlinks not
/// followed; FIFOs never opened).
pub type Recorded = BTreeMap<PathBuf, (Snap, u64)>;

pub fn record(root: &Path) -> Result<Recorded> {
    snapshot(root)?
        .into_iter()
        .map(|(rel, snap)| {
            let id = inode(&root.join(&rel))?;
            Ok((rel, (snap, id)))
        })
        .collect()
}

/// Every byte, entry and inode beneath `root` must equal `before`.
pub fn assert_untouched(root: &Path, before: &Recorded, context: &str) -> Result {
    let after = record(root)?;
    for (path, old) in before {
        match after.get(path) {
            Some(new) if new == old => {}
            Some(new) => {
                return Err(format!(
                    "{context}: outside entry {} changed ({:?} -> {:?})",
                    path.display(),
                    old.0,
                    new.0
                )
                .into());
            }
            None => {
                return Err(
                    format!("{context}: outside entry {} was removed", path.display()).into(),
                );
            }
        }
    }
    if let Some(path) = after.keys().find(|p| !before.contains_key(*p)) {
        return Err(format!("{context}: new outside entry {}", path.display()).into());
    }
    Ok(())
}

/// A directory (or file) moved aside and replaced by a link to `target`.
pub struct Swapped {
    pub path: PathBuf,
    pub original: PathBuf,
    restored: bool,
}

impl Swapped {
    /// Put the original back (removing the link). Idempotent.
    pub fn restore(&mut self) -> Result {
        if self.restored {
            return Ok(());
        }
        remove_link(&self.path)?;
        fs::rename(&self.original, &self.path)?;
        self.restored = true;
        Ok(())
    }
}

impl Drop for Swapped {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Move the original aside and install a directory symlink or junction.
pub fn swap_for_link(path: &Path, target: &Path) -> Result<Swapped> {
    swap(path, target, false)?.ok_or_else(|| "expected directory link to be installed".into())
}

/// NTFS can refuse to rename an ancestor of a held file. Only the source
/// rename may take this path. Link setup errors still fail the scenario.
pub fn swap_held_parent(path: &Path, target: &Path) -> Result<Option<Swapped>> {
    swap(path, target, cfg!(windows))
}

fn swap(path: &Path, target: &Path, allow_sharing_denial: bool) -> Result<Option<Swapped>> {
    let mut name = path.file_name().ok_or("no file name")?.to_os_string();
    name.push(".fsx-original");
    let original = path.with_file_name(name);
    match fs::rename(path, &original) {
        Ok(()) => {}
        Err(error) if allow_sharing_denial && matches!(error.raw_os_error(), Some(5 | 32)) => {
            if !path.is_dir() || original.exists() {
                return Err(
                    format!("failed directory move changed {}: {error}", path.display()).into(),
                );
            }
            eprintln!(
                "NTFS protected {} from a move while a descendant lock was held: {error}",
                path.display()
            );
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    }
    if let Err(error) = link_dir(target, path) {
        fs::rename(&original, path)?;
        return Err(format!(
            "cannot replace {} with a directory link: {error}",
            path.display()
        )
        .into());
    }
    Ok(Some(Swapped {
        path: path.to_path_buf(),
        original,
        restored: false,
    }))
}

#[cfg(unix)]
fn link_dir(target: &Path, link: &Path) -> Result {
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}

/// Windows: a directory junction needs no privilege; created with the
/// built-in `mklink /J` (test-only use of the system shell).
#[cfg(windows)]
fn link_dir(target: &Path, link: &Path) -> Result {
    // cmd treats a forward slash as an option marker, even inside a path.
    let link = link.components().collect::<PathBuf>();
    let target = target.components().collect::<PathBuf>();
    let output = std::process::Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("mklink /J: {}", String::from_utf8_lossy(&output.stderr)).into())
    }
}

#[cfg(not(any(unix, windows)))]
fn link_dir(_target: &Path, _link: &Path) -> Result {
    Err("directory links unsupported on this platform".into())
}

fn remove_link(path: &Path) -> Result {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        // A Windows junction reports as a directory; removing it removes the
        // link, not the target's contents.
        fs::remove_dir(path)?;
    } else {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(_) => fs::remove_dir(path)?,
        }
    }
    Ok(())
}

/// Create a FIFO (Unix) with the system `mkfifo`.
#[cfg(unix)]
pub fn mkfifo(path: &Path) -> Result {
    let status = std::process::Command::new("mkfifo").arg(path).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("mkfifo {} failed", path.display()).into())
    }
}
