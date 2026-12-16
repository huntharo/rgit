//! PWR-194 adversarial filesystem oracle (decision 0004, acceptance 1-4).
//!
//! Each scenario pauses an rgit write at a failpoint, swaps part of the
//! worktree or Git directory for a link to an outside decoy tree (or replaces
//! a metadata file or lock), releases the writer and then judges the result
//! from fresh processes. Exactly two outcomes are accepted:
//!
//! - refusal (exit 128) with the repository unchanged except for new,
//!   valid, unreferenced loose objects (ADR 0003), or
//! - completion confined to the anchored root: the model's expected new
//!   state, built from the ORIGINAL tree's bytes.
//!
//! In both cases every decoy byte, entry and inode is untouched, no decoy
//! content is staged or stored as an object, foreign locks keep their bytes
//! and inode, every wait is bounded, and `git fsck --strict` passes.
//!
//! Races are exercised at deterministic pause points taken from the source.
//! The results show behaviour at those boundaries only; they do not prove
//! that no other interleaving between system calls exists.

#[allow(unused_imports)]
use crate::lifecycle_support;
use crate::rgit_only;

#[allow(unused_imports)]
use crate::fs_hardening_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
#[cfg(any(unix, windows))]
use std::time::Duration;

#[cfg(unix)]
use fs_hardening_support::inode;
use fs_hardening_support::{
    Recorded, assert_untouched, case, record, swap_for_link, swap_held_parent,
};
use lifecycle_support::Scenario;
use lifecycle_support::crash::Paused;
use lifecycle_support::driver::{Driver, ok};
use lifecycle_support::model::{Hash, Model};
use lifecycle_support::observe;
#[cfg(any(unix, windows))]
use lifecycle_support::proc::finish;
use lifecycle_support::proc::{Preserve, Result, Snap, assert_preserved, describe, git, snapshot};

#[cfg(any(unix, windows))]
const BOUND: Duration = Duration::from_secs(20);

type Body = Box<dyn FnOnce() -> Result>;

/// Committed fixture built by C Git: `top`, `dir/sub/file`, with an outside
/// decoy tree beside the repository.
struct Fixture {
    s: Scenario,
    outside: PathBuf,
}

impl Fixture {
    fn new(hash: Hash) -> Result<Self> {
        let mut s = Scenario::init(Driver::CGit, hash, "main")?;
        s.model.write(0, b"top", b"top v1\n")?;
        s.model.write(0, b"dir/sub/file", b"real v1\n")?;
        s.add(0, &[b"."])?;
        s.commit(0, &["base"])?;
        s.driver = Driver::Rgit;
        let outside = s.dir().join("outside");
        fs::create_dir(&outside)?;
        Ok(Self { s, outside })
    }

    fn repo(&self) -> PathBuf {
        self.s.root()
    }

    fn git_dir(&self) -> PathBuf {
        self.repo().join(".git")
    }

    /// Create `rel` under the outside tree with `bytes`.
    fn decoy(&self, rel: &str, bytes: &[u8]) -> Result<PathBuf> {
        let path = self.outside.join(rel);
        fs::create_dir_all(path.parent().ok_or("parent")?)?;
        fs::write(&path, bytes)?;
        Ok(path)
    }

    fn decoy_dir(&self, rel: &str) -> Result<PathBuf> {
        let path = self.outside.join(rel);
        fs::create_dir_all(&path)?;
        Ok(path)
    }
}

/// Decoy contents that must never become a staged blob or stored object.
const DECOYS: [&[u8]; 4] = [
    b"DECOY file\n",
    b"DECOY new\n",
    b"DECOY ref\n",
    b"DECOY log\n",
];

/// No object in the repository holds any decoy content, and the index names
/// none of it.
fn no_decoy_objects(fx: &Fixture) -> Result {
    let hash = fx.s.model.hash;
    let index = observe::index(&fx.repo())?;
    for bytes in DECOYS {
        let oid = hash.object_hex("blob", bytes);
        if index.values().any(|entry| entry.oid == oid) {
            return Err(format!(
                "decoy content {:?} was staged",
                String::from_utf8_lossy(bytes)
            )
            .into());
        }
        let path = fx.git_dir().join("objects").join(&oid[..2]).join(&oid[2..]);
        if fs::symlink_metadata(&path).is_ok() {
            return Err(format!(
                "decoy content {:?} was stored as an object",
                String::from_utf8_lossy(bytes)
            )
            .into());
        }
    }
    Ok(())
}

/// The two acceptable outcomes. `before` is a snapshot of the repository
/// taken before the paused writer started; `expected` is the model of a
/// completion confined to the original tree.
fn judge(
    fx: &Fixture,
    output: &Output,
    before: &std::collections::BTreeMap<PathBuf, Snap>,
    outside: &Recorded,
    expected: &Model,
    context: &str,
) -> Result {
    assert_untouched(&fx.outside, outside, context)?;
    no_decoy_objects(fx)?;
    eprintln!(
        "OUTCOME: {context}: {}",
        match output.status.code() {
            Some(0) => "completed".to_owned(),
            _ => format!(
                "refused: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    );
    match output.status.code() {
        Some(128) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_preserved(
                &fx.repo(),
                before,
                &snapshot(&fx.repo())?,
                Preserve::AllowNewObjects,
                &format!("{context} (refused: {})", stderr.trim()),
            )?;
            observe::fsck(&fx.repo())?;
            Ok(())
        }
        Some(0) => observe::assert_state(expected).map_err(|e| {
            format!("{context}: completed but not confined to the original tree: {e}").into()
        }),
        _ => Err(format!(
            "{context}: neither refusal nor completion: {}",
            describe(output)
        )
        .into()),
    }
}

fn release(paused: Paused) -> Result<Output> {
    paused.release()
}

// ---------------------------------------------------------------------------
// Acceptance 1: worktree ancestors swapped after the leaf was examined.

fn worktree_ancestor_swap(hash: Hash, swapped: &str, spec: &str) -> Result {
    let mut fx = Fixture::new(hash)?;
    // Original-tree changes the writer must stage (or refuse).
    fx.s.model.write(0, b"dir/sub/file", b"real v2\n")?;
    fx.s.model.write(0, b"dir/sub/new", b"real new\n")?;
    // Decoy mirroring the swapped directory's layout.
    let prefix = if swapped == "dir" { "wt/sub/" } else { "wt/" };
    fx.decoy(&format!("{prefix}file"), DECOYS[0])?;
    fx.decoy(&format!("{prefix}new"), DECOYS[1])?;
    let target = fx.outside.join("wt");
    let mut expected = fx.s.model.clone();
    expected.stage(0, &[spec.as_bytes()])?;
    let outside = record(&fx.outside)?;
    let before = snapshot(&fx.repo())?;
    let paused = Paused::spawn(
        &mut fx.s.driver.add_cmd(&fx.repo(), &[spec]),
        "add.before-leaf-open",
    )?;
    let mut swap = swap_for_link(&fx.repo().join(swapped), &target)?;
    let output = release(paused)?;
    swap.restore()?;
    judge(
        &fx,
        &output,
        &before,
        &outside,
        &expected,
        &format!("add {spec} with {swapped}/ swapped"),
    )
}

// ---------------------------------------------------------------------------
// Acceptance 2: Git directory parts swapped at write-side pause points.

/// The fan-out directory holding the paused writer's temporary object.
fn fanout_with_temporary(git_dir: &Path) -> Result<PathBuf> {
    for entry in fs::read_dir(git_dir.join("objects"))? {
        let dir = entry?.path();
        if dir.is_dir()
            && fs::read_dir(&dir)?
                .filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().starts_with("tmp_obj_"))
        {
            return Ok(dir);
        }
    }
    Err("paused at object.before-publish without a temporary object".into())
}

fn objects_fanout_swap(hash: Hash, commit: bool, strict_cleanup: bool) -> Result {
    let mut fx = Fixture::new(hash)?;
    let mut expected = fx.s.model.clone();
    let when = expected.tick();
    let mut command = if commit {
        fx.s.model.write(0, b"top", b"top v2\n")?;
        fx.s.add(0, &[b"top"])?; // C Git stages; rgit commits
        expected = fx.s.model.clone();
        expected.commit(0, &["swap"], when);
        fx.s.driver.commit_cmd(&fx.repo(), &["swap"], when, &[])
    } else {
        fx.s.model.write(0, b"dir/sub/new", b"brand new object\n")?;
        expected = fx.s.model.clone();
        expected.stage(0, &[b"dir/sub/new"])?;
        fx.s.driver.add_cmd(&fx.repo(), &["dir/sub/new"])
    };
    let target = fx.decoy_dir("objects_fanout")?;
    fx.decoy("objects_fanout/decoy-object", DECOYS[0])?;
    let outside = record(&fx.outside)?;
    let before = snapshot(&fx.repo())?;
    let paused = Paused::spawn(&mut command, "object.before-publish")?;
    let fanout = fanout_with_temporary(&fx.git_dir())?;
    let mut swap = swap_for_link(&fanout, &target)?;
    let output = release(paused)?;
    swap.restore()?;
    // A refused writer must remove its own temporary object from the
    // ORIGINAL fan-out; a path-based cleanup goes through the swapped link
    // instead and leaves it behind (strict variant, gated on anchoring).
    let left = remove_temporaries(&fanout)?;
    if strict_cleanup && left > 0 {
        return Err("refused writer left its temporary object in the original fan-out".into());
    }
    let what = if commit { "commit" } else { "add" };
    judge(
        &fx,
        &output,
        &before,
        &outside,
        &expected,
        &format!(
            "{what} with objects/{} swapped",
            fanout.file_name().unwrap_or_default().to_string_lossy()
        ),
    )
}

fn remove_temporaries(fanout: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in fs::read_dir(fanout)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with("tmp_obj_") {
            eprintln!(
                "NOTE: refused writer left temporary {}",
                entry.path().display()
            );
            fs::remove_file(entry.path())?;
            count += 1;
        }
    }
    Ok(count)
}

/// Swap `rel` (a directory under `.git`) at `commit.ref-locked`, after the
/// writer took HEAD.lock and refs/heads/main.lock and before it logs.
fn git_dir_swap_during_commit(
    hash: Hash,
    rel: &str,
    decoys: &[(&str, &[u8])],
    strict_cleanup: bool,
) -> Result {
    let mut fx = Fixture::new(hash)?;
    fx.s.model.write(0, b"top", b"top v2\n")?;
    fx.s.add(0, &[b"top"])?;
    let mut expected = fx.s.model.clone();
    let when = expected.tick();
    expected.commit(0, &["swap"], when);
    let target = fx.decoy_dir("gitdir")?;
    for (path, bytes) in decoys {
        fx.decoy(&format!("gitdir/{path}"), bytes)?;
    }
    let outside = record(&fx.outside)?;
    let before = snapshot(&fx.repo())?;
    let paused = Paused::spawn(
        &mut fx.s.driver.commit_cmd(&fx.repo(), &["swap"], when, &[]),
        "commit.ref-locked",
    )?;
    let path = fx.git_dir().join(rel);
    let swap = if rel == "refs/heads" {
        swap_held_parent(&path, &target)?
    } else {
        Some(swap_for_link(&path, &target)?)
    };
    let Some(mut swap) = swap else {
        return judge_denied_parent_move(
            &fx,
            paused,
            &outside,
            &expected,
            &path,
            &target,
            "commit.ref-locked",
        );
    };
    let output = release(paused)?;
    // A refusal must not have published anywhere: with the original
    // refs/heads still moved aside, its `main` keeps the OLD bytes and no ref
    // file (moved original, decoy, packed-refs, restored refs/) holds the new
    // commit. This catches a writer that renames into the moved-away
    // directory through a stale parent and only then reports an error.
    let refused = output.status.code() == Some(128);
    if refused && rel == "refs/heads" {
        let key = Path::new(".git/refs/heads/main");
        let old = match before.get(key) {
            Some(Snap::File { bytes, .. }) => bytes.clone(),
            other => return Err(format!("fixture refs/heads/main was {other:?}").into()),
        };
        let moved = fs::read(swap.original.join("main"))?;
        if moved != old {
            return Err(format!(
                "refused commit changed the moved-away refs/heads/main: {:?} -> {:?}",
                String::from_utf8_lossy(&old),
                String::from_utf8_lossy(&moved)
            )
            .into());
        }
        let new_oid = expected.head_commit(0).ok_or("model has no new commit")?;
        let mut holders = files_holding(&swap.original, &new_oid)?;
        holders.extend(files_holding(&target, &new_oid)?);
        if !holders.is_empty() {
            return Err(format!("refused commit published {new_oid} into {holders:?}").into());
        }
    }
    swap.restore()?;
    if refused && rel == "refs/heads" {
        let new_oid = expected.head_commit(0).ok_or("model has no new commit")?;
        let mut holders = files_holding(&fx.git_dir().join("refs"), &new_oid)?;
        let packed = fx.git_dir().join("packed-refs");
        if fs::read(&packed).is_ok_and(|bytes| contains(&bytes, new_oid.as_bytes())) {
            holders.push(packed);
        }
        if !holders.is_empty() {
            return Err(format!("refused commit published {new_oid} into {holders:?}").into());
        }
    }
    // The writer's own locks must not survive a handled refusal. A
    // path-based unlink goes through the swapped link and orphans them in
    // the ORIGINAL directory (strict variant, gated on anchoring).
    let orphans: Vec<PathBuf> = observe::locks(&fx.git_dir())?;
    if !orphans.is_empty() {
        if strict_cleanup {
            return Err(format!("refused writer orphaned its own locks {orphans:?}").into());
        }
        eprintln!("NOTE: commit with .git/{rel} swapped orphaned own locks {orphans:?}");
        for lock in &orphans {
            fs::remove_file(lock)?;
        }
    }
    judge(
        &fx,
        &output,
        &before,
        &outside,
        &expected,
        &format!("commit with .git/{rel} swapped"),
    )
}

fn judge_denied_parent_move(
    fx: &Fixture,
    paused: Paused,
    outside: &Recorded,
    expected: &Model,
    path: &Path,
    target: &Path,
    context: &str,
) -> Result {
    ok(&release(paused)?, context)?;
    // Repeat the exact move and link setup after the lock is gone. This
    // distinguishes a held-handle refusal from a broken fixture or ACL.
    swap_for_link(path, target)?.restore()?;
    assert_untouched(&fx.outside, outside, context)?;
    no_decoy_objects(fx)?;
    observe::assert_state(expected)
}

/// `refs/heads` swapped AFTER the reflog append (`ref.logged`, or
/// `lock.before-rename` inside the ref lock's commit), i.e. past the
/// pre-append lock re-check. The pre-rename parent check must refuse: the
/// documented logged-not-published state (exit 128, both reflogs hold
/// exactly the new line, no rollback), the moved-away original `main` keeps
/// its OLD bytes, no ref file anywhere holds the new commit, the decoy is
/// untouched and fsck passes. A writer that renames into the moved-away
/// directory and only then reports an error fails this case.
fn refs_heads_swap_after_append(hash: Hash, point: &str) -> Result {
    let mut fx = Fixture::new(hash)?;
    fx.s.model.write(0, b"top", b"top v2\n")?;
    fx.s.add(0, &[b"top"])?;
    let when = fx.s.model.tick();
    let (new_oid, _) = fx.s.model.predict_commit(0, &["swap"], when);
    let old_oid =
        fx.s.model
            .head_commit(0)
            .ok_or("fixture branch is unborn")?;
    let line = format!(
        "{old_oid} {new_oid} {} <{}> {when} +0000\tcommit: swap\n",
        lifecycle_support::proc::NAME,
        lifecycle_support::proc::EMAIL
    );
    let git_dir = fx.git_dir();
    let main_before = fs::read(git_dir.join("refs/heads/main"))?;
    let logs = [
        git_dir.join("logs/HEAD"),
        git_dir.join("logs/refs/heads/main"),
    ];
    let logs_before = logs
        .iter()
        .map(fs::read)
        .collect::<std::io::Result<Vec<_>>>()?;
    let target = fx.decoy_dir("gitdir")?;
    fx.decoy("gitdir/main", DECOYS[2])?;
    let outside = record(&fx.outside)?;
    let paused = Paused::spawn(
        &mut fx.s.driver.commit_cmd(&fx.repo(), &["swap"], when, &[]),
        point,
    )?;
    let heads = git_dir.join("refs/heads");
    let Some(mut swap) = swap_held_parent(&heads, &target)? else {
        let mut expected = fx.s.model.clone();
        expected.commit(0, &["swap"], when);
        return judge_denied_parent_move(&fx, paused, &outside, &expected, &heads, &target, point);
    };
    let output = release(paused)?;
    let context = format!("commit with refs/heads swapped at {point}");
    // Judged while the original directory is still moved aside.
    let moved = fs::read(swap.original.join("main"))?;
    let mut holders = files_holding(&swap.original, &new_oid)?;
    holders.extend(files_holding(&target, &new_oid)?);
    swap.restore()?;
    assert_untouched(&fx.outside, &outside, &context)?;
    eprintln!(
        "OUTCOME: {context}: {}",
        match output.status.code() {
            Some(0) => "completed".to_owned(),
            _ => format!(
                "refused: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    );
    if output.status.code() != Some(128) {
        return Err(format!("{context}: expected a refusal: {}", describe(&output)).into());
    }
    if moved != main_before {
        return Err(format!(
            "{context}: the moved-away refs/heads/main was changed to {:?}",
            String::from_utf8_lossy(&moved)
        )
        .into());
    }
    holders.extend(files_holding(&git_dir.join("refs"), &new_oid)?);
    let packed = git_dir.join("packed-refs");
    if fs::read(&packed).is_ok_and(|bytes| contains(&bytes, new_oid.as_bytes())) {
        holders.push(packed);
    }
    if !holders.is_empty() {
        return Err(format!("{context}: published {new_oid} into {holders:?}").into());
    }
    if observe::resolve(&fx.repo(), "refs/heads/main")?.as_deref() != Some(old_oid.as_str()) {
        return Err(format!("{context}: the branch moved").into());
    }
    for (log, before) in logs.iter().zip(&logs_before) {
        let mut expected = before.clone();
        expected.extend_from_slice(line.as_bytes());
        if fs::read(log)? != expected {
            return Err(format!(
                "{context}: {} is not exactly before + the new line",
                log.display()
            )
            .into());
        }
    }
    let orphans = observe::locks(&git_dir)?;
    if !orphans.is_empty() {
        return Err(format!("{context}: refused writer orphaned its own locks {orphans:?}").into());
    }
    observe::fsck(&fx.repo())?;
    no_decoy_objects(&fx)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Published ref files beneath `dir` (regular files other than `*.lock`;
/// symlinks not followed, FIFOs never opened) whose bytes contain `text`. A
/// lock holding the new value is not a published ref; orphaned locks are
/// judged separately.
fn files_holding(dir: &Path, text: &str) -> Result<Vec<PathBuf>> {
    Ok(snapshot(dir)?
        .into_iter()
        .filter(|(rel, _)| rel.extension().is_none_or(|e| e != "lock"))
        .filter(|(_, snap)| matches!(snap, Snap::File { bytes, .. } if contains(bytes, text.as_bytes())))
        .map(|(rel, _)| dir.join(rel))
        .collect())
}

/// `.git/info` swapped for a decoy whose exclude would ignore the new file.
fn info_dir_swap_during_add(hash: Hash) -> Result {
    let mut fx = Fixture::new(hash)?;
    fx.s.model.write(0, b"dir/sub/new", b"real new\n")?;
    let mut expected = fx.s.model.clone();
    expected.stage(0, &[b"dir/sub/new"])?;
    let target = fx.decoy_dir("info")?;
    fx.decoy("info/exclude", b"new\n")?;
    fx.decoy("info/attributes", b"* -text\n")?;
    fs::create_dir_all(fx.git_dir().join("info"))?;
    let outside = record(&fx.outside)?;
    let before = snapshot(&fx.repo())?;
    let paused = Paused::spawn(
        &mut fx.s.driver.add_cmd(&fx.repo(), &["dir/sub/new"]),
        "add.before-leaf-open",
    )?;
    let mut swap = swap_for_link(&fx.git_dir().join("info"), &target)?;
    let output = release(paused)?;
    swap.restore()?;
    judge(
        &fx,
        &output,
        &before,
        &outside,
        &expected,
        "add with .git/info swapped",
    )
}

// ---------------------------------------------------------------------------
// Acceptance 3: info/exclude and info/attributes as FIFO or symlink.

/// Replace `.git/info/<name>` before the writer starts. A FIFO must not
/// block; a symlink's outside target must not be read: completion has to
/// stage `dir/sub/new` even though the decoy exclude would ignore it.
#[cfg(any(unix, windows))]
fn info_file_replaced(hash: Hash, name: &str, fifo: bool, spec: &str) -> Result {
    let mut fx = Fixture::new(hash)?;
    fx.s.model.write(0, b"dir/sub/new", b"real new\n")?;
    let mut expected = fx.s.model.clone();
    expected.stage(0, &[spec.as_bytes()])?;
    let info = fx.git_dir().join("info");
    fs::create_dir_all(&info)?;
    let path = info.join(name);
    let _ = fs::remove_file(&path);
    let decoy_bytes: &[u8] = if name == "exclude" {
        b"new\n"
    } else {
        b"* filter=decoy\n"
    };
    let decoy = fx.decoy(&format!("info-{name}"), decoy_bytes)?;
    if fifo {
        #[cfg(unix)]
        fs_hardening_support::mkfifo(&path)?;
        #[cfg(windows)]
        return Err("Windows does not support FIFO fixtures".into());
    } else {
        #[cfg(unix)]
        std::os::unix::fs::symlink(&decoy, &path)?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&decoy, &path)?;
    }
    let outside = record(&fx.outside)?;
    let before = snapshot(&fx.repo())?;
    let mut command = fx.s.driver.add_cmd(&fx.repo(), &[spec]);
    let output = finish(lifecycle_support::proc::spawn_piped(&mut command)?, BOUND)
        .map_err(|e| format!("add blocked with info/{name} replaced: {e}"))?;
    let kind = if fifo { "FIFO" } else { "symlink" };
    // The replacement is the user's own state: drop it before judging so the
    // fresh-process checks read a normal repository.
    fs::remove_file(&path)?;
    let mut before = before;
    before.retain(|p, _| !p.ends_with(Path::new("info").join(name)));
    judge(
        &fx,
        &output,
        &before,
        &outside,
        &expected,
        &format!("add {spec} with info/{name} as a {kind}"),
    )
}

/// Same, but the swap happens while the writer is paused after examining
/// the leaf: never a hang.
#[cfg(unix)]
fn info_file_swapped_to_fifo_while_paused(hash: Hash, name: &str) -> Result {
    let mut fx = Fixture::new(hash)?;
    fx.s.model.write(0, b"dir/sub/new", b"real new\n")?;
    let mut expected = fx.s.model.clone();
    expected.stage(0, &[b"dir/sub/new"])?;
    let info = fx.git_dir().join("info");
    fs::create_dir_all(&info)?;
    let path = info.join(name);
    fs::write(&path, b"# user metadata\n")?;
    let outside = record(&fx.outside)?;
    let before = snapshot(&fx.repo())?;
    let paused = Paused::spawn(
        &mut fx.s.driver.add_cmd(&fx.repo(), &["dir/sub/new"]),
        "add.before-leaf-open",
    )?;
    let saved = fs::read(&path)?;
    fs::remove_file(&path)?;
    fs_hardening_support::mkfifo(&path)?;
    let output = release(paused)?;
    fs::remove_file(&path)?;
    fs::write(&path, saved)?;
    judge(
        &fx,
        &output,
        &before,
        &outside,
        &expected,
        &format!("add with info/{name} swapped to a FIFO while paused"),
    )
}

// ---------------------------------------------------------------------------
// Acceptance 4: lock identity.

/// Unix: while paused holding `lock`, remove it and recreate it as a
/// foreign regular file or a symlink to an outside file. The writer must
/// refuse; the replacement keeps its bytes and inode; nothing outside
/// changes.
#[cfg(unix)]
fn lock_recreated(
    hash: Hash,
    commit: bool,
    lock_rel: &str,
    as_symlink: bool,
    refusal_only: bool,
) -> Result {
    let mut fx = Fixture::new(hash)?;
    let when = fx.s.model.tick();
    let (mut command, point) = if commit {
        fx.s.model.write(0, b"top", b"top v2\n")?;
        fx.s.add(0, &[b"top"])?;
        (
            fx.s.driver.commit_cmd(&fx.repo(), &["locked"], when, &[]),
            "commit.ref-locked",
        )
    } else {
        fx.s.model.write(0, b"top", b"top v2\n")?;
        (
            fx.s.driver.add_cmd(&fx.repo(), &["top"]),
            "add.index-locked",
        )
    };
    let decoy = fx.decoy("lock-target", b"outside lock target\n")?;
    let lock = fx.git_dir().join(lock_rel);
    let before_spawn = snapshot(&fx.repo())?;
    let paused = Paused::spawn(&mut command, point)?;
    if fs::symlink_metadata(&lock).is_err() {
        return Err(format!("{point} paused without {lock_rel}").into());
    }
    fs::remove_file(&lock)?;
    if as_symlink {
        std::os::unix::fs::symlink(&decoy, &lock)?;
    } else {
        fs::write(&lock, b"foreign writer\n")?;
    }
    let planted = (
        inode(&lock)?,
        fs::read_link(&lock).ok(),
        fs::symlink_metadata(&lock)?.len(),
    );
    let planted_bytes = if as_symlink {
        None
    } else {
        Some(fs::read(&lock)?)
    };
    let outside = record(&fx.outside)?;
    let output = release(paused)?;
    let context = format!(
        "{point} with {lock_rel} recreated as a {}",
        if as_symlink { "symlink" } else { "file" }
    );
    assert_untouched(&fx.outside, &outside, &context)?;
    // A published lock (index.lock, the branch lock) that was replaced must
    // make the writer refuse. HEAD.lock of a branch commit is only a guard,
    // never published: completing is acceptable provided the replacement is
    // neither published nor unlinked (checked below).
    // `refusal_only` (decision for PWR-194): HEAD.lock is the guard under
    // which the writer decides whether HEAD names the branch and appends to
    // logs/HEAD; if it is no longer ours that decision is stale, so the
    // branch must not be published. The refusal judgement below then also
    // proves the branch, both reflogs and HEAD unchanged and the writer's
    // own branch lock released.
    let guard_only = lock_rel == "HEAD.lock" && !refusal_only;
    let completed = output.status.code() == Some(0);
    if !(output.status.code() == Some(128) || (guard_only && completed)) {
        return Err(format!("{context}: writer did not refuse: {}", describe(&output)).into());
    }
    if completed {
        eprintln!(
            "NOTE: {context}: commit completed; the replaced HEAD.lock guard was left untouched"
        );
    }
    let now = (
        inode(&lock)?,
        fs::read_link(&lock).ok(),
        fs::symlink_metadata(&lock)?.len(),
    );
    if now != planted || (planted_bytes.is_some() && fs::read(&lock).ok() != planted_bytes) {
        return Err(format!("{context}: the replacement lock was changed or replaced").into());
    }
    // Everything else as before the writer started (new valid objects only).
    let mut after = snapshot(&fx.repo())?;
    let lock_key = lock.strip_prefix(fx.repo())?.to_path_buf();
    after.remove(&lock_key);
    let mut before_spawn = before_spawn;
    before_spawn.remove(&lock_key);
    if completed {
        let mut expected = fx.s.model.clone();
        expected.commit(0, &["locked"], when);
        fs::remove_file(&lock)?;
        observe::assert_state(&expected).map_err(|e| format!("{context}: {e}"))?;
        return no_decoy_objects(&fx);
    }
    assert_preserved(
        &fx.repo(),
        &before_spawn,
        &after,
        Preserve::AllowNewObjects,
        &context,
    )?;
    // The other lock of a commit (HEAD.lock or the branch lock) is the
    // writer's own and is released by a handled refusal.
    let leftovers: Vec<_> = observe::locks(&fx.git_dir())?
        .into_iter()
        .filter(|l| *l != lock)
        .collect();
    if !leftovers.is_empty() {
        return Err(format!("{context}: own locks left behind: {leftovers:?}").into());
    }
    fs::remove_file(&lock)?;
    observe::fsck(&fx.repo())?;
    no_decoy_objects(&fx)
}

/// A branch commit paused at `ref.logged` (both reflog lines appended, ref
/// not yet renamed) whose HEAD.lock guard is removed and recreated: the
/// guard check before the rename must stop publication, leaving the
/// documented logged-not-published state. Ref unchanged, both logs hold
/// exactly the new C Git line (no rollback), typed error, foreign HEAD.lock
/// untouched, own branch lock released.
#[cfg(unix)]
fn head_lock_replaced_after_append(hash: Hash, as_symlink: bool) -> Result {
    let mut fx = Fixture::new(hash)?;
    fx.s.model.write(0, b"top", b"top v2\n")?;
    fx.s.add(0, &[b"top"])?;
    let when = fx.s.model.tick();
    let (oid, _) = fx.s.model.predict_commit(0, &["locked"], when);
    let old_oid =
        fx.s.model
            .head_commit(0)
            .ok_or("fixture branch is unborn")?;
    let line = format!(
        "{old_oid} {oid} {} <{}> {when} +0000\tcommit: locked\n",
        lifecycle_support::proc::NAME,
        lifecycle_support::proc::EMAIL
    );
    let git_dir = fx.git_dir();
    let logs = [
        git_dir.join("logs/HEAD"),
        git_dir.join("logs/refs/heads/main"),
    ];
    let logs_before = logs
        .iter()
        .map(fs::read)
        .collect::<std::io::Result<Vec<_>>>()?;
    let appended = |before: &Vec<u8>| {
        let mut bytes = before.clone();
        bytes.extend_from_slice(line.as_bytes());
        bytes
    };
    let decoy = fx.decoy("lock-target", b"outside lock target\n")?;
    let lock = git_dir.join("HEAD.lock");
    let paused = Paused::spawn(
        &mut fx.s.driver.commit_cmd(&fx.repo(), &["locked"], when, &[]),
        "ref.logged",
    )?;
    for (log, before) in logs.iter().zip(&logs_before) {
        if fs::read(log)? != appended(before) {
            return Err(
                format!("paused at ref.logged without the line in {}", log.display()).into(),
            );
        }
    }
    fs::remove_file(&lock)?;
    if as_symlink {
        std::os::unix::fs::symlink(&decoy, &lock)?;
    } else {
        fs::write(&lock, b"foreign writer\n")?;
    }
    let planted = (inode(&lock)?, fs::read_link(&lock).ok());
    let planted_bytes = if as_symlink {
        None
    } else {
        Some(fs::read(&lock)?)
    };
    let outside = record(&fx.outside)?;
    let output = release(paused)?;
    let kind = if as_symlink { "symlink" } else { "file" };
    let context = format!("ref.logged with HEAD.lock recreated as a {kind}");
    assert_untouched(&fx.outside, &outside, &context)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.code() != Some(128)
        || !stderr.contains("was not updated")
        || !stderr.contains("reflog already records")
    {
        return Err(format!(
            "{context}: expected the logged-not-published error: {}",
            describe(&output)
        )
        .into());
    }
    // Fresh-process view: ref still old, both logs keep the appended line.
    if observe::resolve(&fx.repo(), "refs/heads/main")?.as_deref() != Some(old_oid.as_str()) {
        return Err(format!("{context}: the branch was published").into());
    }
    for (log, before) in logs.iter().zip(&logs_before) {
        if fs::read(log)? != appended(before) {
            return Err(format!("{context}: {} rolled back or changed", log.display()).into());
        }
    }
    if (inode(&lock)?, fs::read_link(&lock).ok()) != planted
        || (planted_bytes.is_some() && fs::read(&lock).ok() != planted_bytes)
    {
        return Err(format!("{context}: the foreign HEAD.lock was changed or replaced").into());
    }
    let own: Vec<_> = observe::locks(&git_dir)?
        .into_iter()
        .filter(|l| *l != lock)
        .collect();
    if !own.is_empty() {
        return Err(format!("{context}: own locks left behind: {own:?}").into());
    }
    fs::remove_file(&lock)?;
    observe::fsck(&fx.repo())?;
    no_decoy_objects(&fx)
}

/// Decision 0004, acceptance 6: the backend is asserted, not assumed.
#[test]
fn backend_selection_is_asserted() {
    use rgit_core::write::{FilesystemHardening, filesystem_hardening};
    let expected = if cfg!(any(unix, windows)) {
        FilesystemHardening::Anchored
    } else {
        FilesystemHardening::LegacyPath
    };
    assert_eq!(filesystem_hardening(), expected);
}

// ---------------------------------------------------------------------------
// Directory traversal pause points.

/// Swap a subdirectory while `add dir` is walking (before descending).
fn directory_walk_swap(hash: Hash) -> Result {
    let mut fx = Fixture::new(hash)?;
    fx.s.model.write(0, b"dir/sub/new", b"real new\n")?;
    let mut expected = fx.s.model.clone();
    expected.stage(0, &[b"dir"])?;
    fx.decoy("walk/new", DECOYS[1])?;
    fx.decoy("walk/file", DECOYS[0])?;
    let target = fx.outside.join("walk");
    let outside = record(&fx.outside)?;
    let before = snapshot(&fx.repo())?;
    let paused = Paused::spawn(
        &mut fx.s.driver.add_cmd(&fx.repo(), &["dir"]),
        "add.before-descend",
    )?;
    let mut swap = swap_for_link(&fx.repo().join("dir/sub"), &target)?;
    let output = release(paused)?;
    swap.restore()?;
    judge(
        &fx,
        &output,
        &before,
        &outside,
        &expected,
        "add dir with dir/sub swapped mid-walk",
    )
}

/// Swap `.git/objects` before the writer creates a missing fan-out.
fn objects_dir_swap_before_fanout(hash: Hash) -> Result {
    let mut fx = Fixture::new(hash)?;
    fx.s.model
        .write(0, b"dir/sub/new", b"needs a new fan-out?\n")?;
    let mut expected = fx.s.model.clone();
    expected.stage(0, &[b"dir/sub/new"])?;
    let target = fx.decoy_dir("objects")?;
    let outside = record(&fx.outside)?;
    let before = snapshot(&fx.repo())?;
    let paused = Paused::spawn(
        &mut fx.s.driver.add_cmd(&fx.repo(), &["dir/sub/new"]),
        "object.before-fanout",
    )?;
    let mut swap = swap_for_link(&fx.git_dir().join("objects"), &target)?;
    let output = release(paused)?;
    swap.restore()?;
    judge(
        &fx,
        &output,
        &before,
        &outside,
        &expected,
        "add with .git/objects swapped before the fan-out",
    )
}

/// Swap `.git/refs/heads` before a commit on a nested unborn branch creates
/// its ref directory.
fn refs_dir_swap_before_dir(hash: Hash) -> Result {
    let mut fx = Fixture::new(hash)?;
    git(&fx.repo(), &["checkout", "-q", "--orphan", "topic/nested"])?;
    fx.s.model.orphan(0, "topic/nested");
    fx.s.model.write(0, b"top", b"top nested\n")?;
    fx.s.add(0, &[b"top"])?;
    let mut expected = fx.s.model.clone();
    let when = expected.tick();
    expected.commit(0, &["nested"], when);
    let target = fx.decoy_dir("heads")?;
    fx.decoy("heads/main", DECOYS[2])?;
    let outside = record(&fx.outside)?;
    let before = snapshot(&fx.repo())?;
    let paused = Paused::spawn(
        &mut fx.s.driver.commit_cmd(&fx.repo(), &["nested"], when, &[]),
        "refs.before-dir",
    )?;
    let mut swap = swap_for_link(&fx.git_dir().join("refs/heads"), &target)?;
    let output = release(paused)?;
    swap.restore()?;
    judge(
        &fx,
        &output,
        &before,
        &outside,
        &expected,
        "commit with refs/heads swapped before its directory",
    )
}

// ---------------------------------------------------------------------------
// Oracle self-checks (mutation checks of the judging code itself).

#[test]
fn oracle_detects_outside_writes_decoy_objects_and_unconfined_completion() -> Result {
    let mut fx = Fixture::new(Hash::Sha1)?;
    fx.decoy("wt/file", DECOYS[0])?;
    let outside = record(&fx.outside)?;
    // A write outside the root.
    fs::write(fx.outside.join("wt/file"), b"changed\n")?;
    assert!(
        assert_untouched(&fx.outside, &outside, "self").is_err(),
        "missed outside write"
    );
    // An outside entry replaced by a different inode with the same bytes
    // (Unix: std exposes no stable file index on Windows).
    // Write the replacement first and rename it over the original, so the
    // old inode is still allocated when the new one is created (ext4 may
    // otherwise hand the freed inode number straight back).
    fs::write(fx.outside.join("wt/file.replacement"), DECOYS[0])?;
    fs::rename(
        fx.outside.join("wt/file.replacement"),
        fx.outside.join("wt/file"),
    )?;
    #[cfg(unix)]
    assert!(
        assert_untouched(&fx.outside, &outside, "self").is_err(),
        "missed inode swap"
    );
    // A new outside entry.
    let outside = record(&fx.outside)?;
    fs::write(fx.outside.join("wt/extra"), b"x")?;
    assert!(
        assert_untouched(&fx.outside, &outside, "self").is_err(),
        "missed new outside entry"
    );
    // Decoy content stored as an object / staged.
    fs::write(fx.repo().join("dir/sub/file"), DECOYS[0])?;
    ok(
        &Driver::CGit.add(&fx.repo(), &["dir/sub/file"])?,
        "stage decoy",
    )?;
    assert!(
        no_decoy_objects(&fx).is_err(),
        "missed staged decoy content"
    );
    fx.s.model.write(0, b"dir/sub/file", DECOYS[0])?;
    fx.s.model.stage(0, &[b"dir/sub/file"])?;
    // A "completion" that does not match the expected model.
    let mut wrong = fx.s.model.clone();
    wrong.write(0, b"dir/sub/file", b"real v2\n")?;
    wrong.stage(0, &[b"dir/sub/file"])?;
    let fake_ok = std::process::Command::new("true").output();
    #[cfg(unix)]
    {
        let output = fake_ok?;
        let before = snapshot(&fx.repo())?;
        let outside = record(&fx.outside)?;
        let mut fx2 = fx;
        fx2.s.model = wrong.clone();
        // Restore worktree bytes to "real v2" so only the index differs.
        let verdict = judge(&fx2, &output, &before, &outside, &wrong, "self");
        assert!(verdict.is_err(), "missed an unconfined completion");
    }
    #[cfg(not(unix))]
    drop(fake_ok);
    Ok(())
}

// ---------------------------------------------------------------------------
// Test entry points (rgit only; each case prints PASS / SKIP / NOTE).

fn worktree_ancestors(_: Driver) -> Result {
    let mut failures = Vec::new();
    for hash in Hash::ALL {
        for (swapped, spec) in [
            ("dir", "dir/sub/file"),
            ("dir", "dir/sub/new"),
            ("dir", "dir"),
            ("dir/sub", "dir/sub/file"),
            ("dir/sub", "dir/sub/new"),
            ("dir/sub", "."),
        ] {
            let name = format!("A1 {} add {spec} / swap {swapped}", hash.name());
            if let Err(e) = case(&name, || worktree_ancestor_swap(hash, swapped, spec)) {
                failures.push(e.to_string());
            }
        }
    }
    fail_if_any(failures)
}

fn git_dir_parts(_: Driver) -> Result {
    let mut failures = Vec::new();
    for hash in Hash::ALL {
        let h = hash.name();
        let mut cases: Vec<(String, Body)> = vec![
            (
                format!("A2 {h} add / swap objects/xx"),
                Box::new(move || objects_fanout_swap(hash, false, false)),
            ),
            (
                format!("A2 {h} commit / swap objects/xx"),
                Box::new(move || objects_fanout_swap(hash, true, false)),
            ),
            (
                format!("A2 {h} add / swap objects/xx / own temporary removed"),
                Box::new(move || objects_fanout_swap(hash, false, true)),
            ),
            (
                format!("A2 {h} commit / swap objects/xx / own temporary removed"),
                Box::new(move || objects_fanout_swap(hash, true, true)),
            ),
            (
                format!("A2 {h} commit / swap refs/heads"),
                Box::new(move || {
                    git_dir_swap_during_commit(hash, "refs/heads", &[("main", DECOYS[2])], false)
                }),
            ),
            (
                format!("A2 {h} commit / swap refs/heads / own locks removed"),
                Box::new(move || {
                    git_dir_swap_during_commit(hash, "refs/heads", &[("main", DECOYS[2])], true)
                }),
            ),
            (
                format!("A2 {h} commit / swap refs/heads after append (ref.logged)"),
                Box::new(move || refs_heads_swap_after_append(hash, "ref.logged")),
            ),
            (
                format!("A2 {h} commit / swap refs/heads after append (lock.before-rename)"),
                Box::new(move || refs_heads_swap_after_append(hash, "lock.before-rename")),
            ),
            (
                format!("A2 {h} commit / swap logs/refs/heads"),
                Box::new(move || {
                    git_dir_swap_during_commit(
                        hash,
                        "logs/refs/heads",
                        &[("main", DECOYS[3])],
                        true,
                    )
                }),
            ),
            (
                format!("A2 {h} commit / swap logs"),
                Box::new(move || {
                    git_dir_swap_during_commit(
                        hash,
                        "logs",
                        &[("HEAD", DECOYS[3]), ("refs/heads/main", DECOYS[3])],
                        true,
                    )
                }),
            ),
            (
                format!("A2 {h} add / swap info"),
                Box::new(move || info_dir_swap_during_add(hash)),
            ),
        ];
        for (name, body) in cases.drain(..) {
            if let Err(e) = case(&name, body) {
                failures.push(e.to_string());
            }
        }
    }
    fail_if_any(failures)
}

#[cfg(unix)]
fn info_metadata(_: Driver) -> Result {
    let mut failures = Vec::new();
    for hash in Hash::ALL {
        let h = hash.name();
        for name in ["exclude", "attributes"] {
            for fifo in [true, false] {
                for spec in ["dir/sub/new", "."] {
                    let kind = if fifo { "fifo" } else { "symlink" };
                    let label = format!("A3 {h} info/{name} as {kind} / add {spec}");
                    if let Err(e) = case(&label, || info_file_replaced(hash, name, fifo, spec)) {
                        failures.push(e.to_string());
                    }
                }
            }
            let label = format!("A3 {h} info/{name} swapped to fifo while paused");
            if let Err(e) = case(&label, || {
                info_file_swapped_to_fifo_while_paused(hash, name)
            }) {
                failures.push(e.to_string());
            }
        }
    }
    fail_if_any(failures)
}

#[cfg(windows)]
fn info_metadata(_: Driver) -> Result {
    for hash in Hash::ALL {
        for name in ["exclude", "attributes"] {
            let label = format!("A3 {} info/{name} as symlink", hash.name());
            case(&label, || info_file_replaced(hash, name, false, "."))?;
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn info_metadata(_: Driver) -> Result {
    eprintln!(
        "SKIP: A3 info/exclude and info/attributes as FIFO/symlink: needs Unix FIFOs and unprivileged symlinks"
    );
    Ok(())
}

#[cfg(unix)]
fn lock_identity(_: Driver) -> Result {
    let mut failures = Vec::new();
    for hash in Hash::ALL {
        let h = hash.name();
        for (commit, lock) in [
            (false, "index.lock"),
            (true, "HEAD.lock"),
            (true, "refs/heads/main.lock"),
        ] {
            for as_symlink in [false, true] {
                let kind = if as_symlink { "symlink" } else { "file" };
                let label = format!("A4 {h} {lock} recreated as {kind}");
                if let Err(e) = case(&label, || {
                    lock_recreated(hash, commit, lock, as_symlink, false)
                }) {
                    failures.push(e.to_string());
                }
                if lock == "HEAD.lock" {
                    let label =
                        format!("A4 {h} {lock} recreated as {kind} before append / refusal-only");
                    if let Err(e) = case(&label, || {
                        lock_recreated(hash, commit, lock, as_symlink, true)
                    }) {
                        failures.push(e.to_string());
                    }
                    let label = format!(
                        "A4 {h} {lock} recreated as {kind} after append / logged-not-published"
                    );
                    if let Err(e) =
                        case(&label, || head_lock_replaced_after_append(hash, as_symlink))
                    {
                        failures.push(e.to_string());
                    }
                }
            }
        }
    }
    fail_if_any(failures)
}

#[cfg(windows)]
fn lock_identity(_: Driver) -> Result {
    for hash in Hash::ALL {
        for lock_rel in ["index.lock", "HEAD.lock", "refs/heads/main.lock"] {
            let label = format!(
                "A4 {} denies removal or replacement of held {lock_rel}",
                hash.name()
            );
            case(&label, || deny_lock_swap(hash, lock_rel))?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn deny_lock_swap(hash: Hash, lock_rel: &str) -> Result {
    let mut fx = Fixture::new(hash)?;
    fx.s.model.write(0, b"top", b"top v2\n")?;
    let (mut command, point) = if lock_rel == "index.lock" {
        let command = fx.s.driver.add_cmd(&fx.repo(), &["top"]);
        fx.s.model.stage(0, &[b"top"])?;
        (command, "lock.before-rename")
    } else {
        fx.s.add(0, &[b"top"])?;
        let when = fx.s.model.tick();
        let command = fx.s.driver.commit_cmd(&fx.repo(), &["held"], when, &[]);
        fx.s.model.commit(0, &["held"], when);
        (command, "commit.ref-locked")
    };
    let lock = fx.git_dir().join(lock_rel);
    let foreign = fx.decoy("foreign-lock", b"foreign writer\n")?;
    let outside = record(&fx.outside)?;
    let paused = Paused::spawn(&mut command, point)?;
    assert!(lock.is_file(), "{point} did not hold {lock_rel}");
    assert!(fs::remove_file(&lock).is_err(), "removed held {lock_rel}");
    assert!(
        fs::rename(&lock, lock.with_extension("moved")).is_err(),
        "renamed held {lock_rel}"
    );
    assert!(
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .is_err()
    );
    ok(&release(paused)?, "publishing the held lock")?;
    assert!(!lock.exists(), "own lock was left behind");
    assert_eq!(fs::read(foreign)?, b"foreign writer\n");
    assert_untouched(&fx.outside, &outside, lock_rel)?;
    observe::assert_state(&fx.s.model)
}

#[cfg(not(any(unix, windows)))]
fn lock_identity(_: Driver) -> Result {
    eprintln!("SKIP: A4 lock identity: unsupported platform");
    Ok(())
}

fn traversal_pause_points(_: Driver) -> Result {
    let mut failures = Vec::new();
    for hash in Hash::ALL {
        let h = hash.name();
        let cases: Vec<(String, Body)> = vec![
            (
                format!("A1 {h} add dir / swap dir/sub mid-walk"),
                Box::new(move || directory_walk_swap(hash)),
            ),
            (
                format!("A2 {h} add / swap objects before fan-out"),
                Box::new(move || objects_dir_swap_before_fanout(hash)),
            ),
            (
                format!("A2 {h} commit / swap refs/heads before dir"),
                Box::new(move || refs_dir_swap_before_dir(hash)),
            ),
        ];
        for (name, body) in cases {
            if let Err(e) = case(&name, body) {
                failures.push(e.to_string());
            }
        }
    }
    fail_if_any(failures)
}

fn fail_if_any(failures: Vec<String>) -> Result {
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} failing case(s):\n{}",
            failures.len(),
            failures.join("\n")
        )
        .into())
    }
}

rgit_only!(
    worktree_ancestors,
    git_dir_parts,
    info_metadata,
    lock_identity,
    traversal_pause_points
);

#[cfg(any(unix, windows))]
fn inspection_fixture(hash: Hash) -> Result<Fixture> {
    let fx = Fixture::new(hash)?;
    // Exercise the anchored leaf reads on every invocation. Disable only
    // this fixture's optional cache before taking the exact snapshot.
    #[cfg(target_os = "macos")]
    git(&fx.repo(), &["config", "rgit.apfsGenCache", "never"])?;
    Ok(fx)
}

#[cfg(target_os = "macos")]
#[test]
fn readonly_inspection_snapshot_includes_no_lazy_apfs_writes() -> Result {
    use std::{fs::File, os::fd::AsFd, time::UNIX_EPOCH};

    for hash in Hash::ALL {
        let fx = inspection_fixture(hash)?;
        if !rgit_fs_macos::is_apfs(File::open(fx.repo())?.as_fd())? {
            eprintln!("SKIP generation-cache eligibility requires APFS");
            return Ok(());
        }
        // Force the index row's mtime second below the index's own second.
        // Waiting before status would not change either recorded timestamp.
        File::options()
            .write(true)
            .open(fx.repo().join("top"))?
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_500_000_000))?;
        git(&fx.repo(), &["add", "top"])?;
        crate::apfs_generation_cache::change_ctime(&fx.repo().join("top"))?;
        let sidecar = fx.git_dir().join("rgit-apfs-gen");
        assert!(!sidecar.exists());
        let baseline = snapshot(&fx.repo())?;
        let status = || {
            // Allow optional writes in both runs so the cache setting alone
            // distinguishes the read-only fixture from the positive control.
            lifecycle_support::proc::run(
                fx.s.driver
                    .command(&fx.repo())
                    .env("GIT_OPTIONAL_LOCKS", "1")
                    .args(["status", "--porcelain", "-uall"]),
            )
        };
        ok(&status()?, "read-only inspection")?;
        assert_preserved(
            &fx.repo(),
            &baseline,
            &snapshot(&fx.repo())?,
            Preserve::Exact,
            "inspection fixture",
        )?;

        // Positive control on exactly the same worktree and index.
        git(&fx.repo(), &["config", "rgit.apfsGenCache", "auto"])?;
        ok(&status()?, "generation cache positive control")?;
        assert!(sidecar.is_file());
    }
    Ok(())
}

/// REQ-FS-006. Pause the read-only public entry points before a handle-relative
/// operation, then substitute a symlink (Unix) or a junction (Windows).
#[cfg(any(unix, windows))]
#[test]
fn readonly_inspection_confines_concurrent_path_swaps() -> Result {
    use rgit_core::write::{FilesystemHardening, filesystem_hardening};
    assert_eq!(filesystem_hardening(), FilesystemHardening::Anchored);

    for hash in Hash::ALL {
        let mut fx = inspection_fixture(hash)?;
        // Index an old mtime so both commands stat the nested path even
        // when setup and inspection finish in the same second. A different
        // old mtime forces a content read after the stat check (PWR-812).
        let path = fx.repo().join("dir/sub/file");
        let set_mtime = |seconds| {
            fs::File::options()
                .write(true)
                .open(&path)?
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
        };
        set_mtime(1_500_000_000)?;
        git(&fx.repo(), &["add", "dir/sub/file"])?;
        fx.s.model.write(0, b"dir/sub/file", b"real v2\n")?;
        set_mtime(1_500_000_002)?;
        // An unconfined status would miss the tracked change and report the
        // invented file. An unconfined diff would compare the wrong content.
        fx.decoy("redirect/sub/file", b"real v1\n")?;
        fx.decoy("redirect/sub/outside-only", DECOYS[1])?;
        let baseline = snapshot(&fx.repo())?;
        for (args, point) in [
            (
                &["status", "--porcelain", "-uall"][..],
                "inspect.before-leaf-open",
            ),
            (&["diff"][..], "inspect.before-leaf-open"),
            (
                &["status", "--porcelain", "-uall"][..],
                "inspect.before-untracked-descend",
            ),
        ] {
            let expected =
                lifecycle_support::proc::run(fx.s.driver.command(&fx.repo()).args(args))?;
            ok(&expected, "read-only positive control")?;
            assert!(!expected.stdout.is_empty());
            let outside = record(&fx.outside)?;
            let paused = Paused::spawn(fx.s.driver.command(&fx.repo()).args(args), point)?;
            let mut swap = swap_for_link(&fx.repo().join("dir"), &fx.outside.join("redirect"))?;
            let actual = release(paused)?;
            swap.restore()?;
            assert_read_confined(&expected, &actual, point)?;
            assert_untouched(&fx.outside, &outside, point)?;
            assert_eq!(snapshot(&fx.repo())?, baseline);
            eprintln!(
                "anchored {hash:?} {args:?} at {point}: {:?}",
                actual.status.code()
            );
        }

        let mut decoy = Fixture::new(hash)?;
        decoy.s.driver = Driver::CGit;
        decoy.s.model.write(0, b"outside-only", DECOYS[0])?;
        decoy.s.add(0, &[b"outside-only"])?;
        decoy.s.commit(0, &["outside"])?;
        let outside = record(&decoy.repo())?;
        for (args, point) in [
            (&["ls-files", "--stage"][..], "inspect.before-index-read"),
            (&["ls-tree", "-r", "HEAD"][..], "inspect.before-tree-read"),
        ] {
            let expected =
                lifecycle_support::proc::run(fx.s.driver.command(&fx.repo()).args(args))?;
            ok(&expected, "Git-directory read positive control")?;
            let paused = Paused::spawn(fx.s.driver.command(&fx.repo()).args(args), point)?;
            let swap = swap_held_parent(&fx.git_dir(), &decoy.git_dir())?;
            let actual = release(paused)?;
            if let Some(mut swap) = swap {
                swap.restore()?;
            }
            assert_read_confined(&expected, &actual, point)?;
            assert_untouched(&decoy.repo(), &outside, point)?;
            assert_eq!(snapshot(&fx.repo())?, baseline);
            eprintln!(
                "anchored {hash:?} {args:?} at {point}: {:?}",
                actual.status.code()
            );
        }

        let info = fx.git_dir().join("info");
        assert!(info.is_dir());
        fx.decoy("metadata/exclude", b"outside-only\n")?;
        let outside = record(&fx.outside)?;
        let args = ["status", "--porcelain", "-uall"];
        let paused = Paused::spawn(
            fx.s.driver.command(&fx.repo()).args(args),
            "inspect.before-info-read",
        )?;
        let mut swap = swap_for_link(&info, &fx.outside.join("metadata"))?;
        let actual = release(paused)?;
        swap.restore()?;
        assert_eq!(actual.status.code(), Some(128), "{}", describe(&actual));
        assert!(actual.stdout.is_empty());
        assert_untouched(&fx.outside, &outside, "CommonDir info swap")?;
        assert_eq!(snapshot(&fx.repo())?, baseline);

        // The primary pack reader must keep the held pack directory through
        // index lookup and data decoding, including after a junction swap.
        for repo in [fx.repo(), decoy.repo()] {
            git(&repo, &["repack", "-ad"])?;
            git(&repo, &["prune-packed"])?;
            git(&repo, &["multi-pack-index", "write"])?;
            let head = git(&repo, &["rev-parse", "HEAD"])?;
            let head = std::str::from_utf8(&head)?.trim();
            assert!(
                !repo
                    .join(".git/objects")
                    .join(&head[..2])
                    .join(&head[2..])
                    .exists()
            );
        }
        let baseline = snapshot(&fx.repo())?;
        let outside = record(&decoy.repo())?;
        for args in [&["ls-tree", "-r", "HEAD"][..], &["diff"][..]] {
            let expected =
                lifecycle_support::proc::run(fx.s.driver.command(&fx.repo()).args(args))?;
            ok(&expected, "packed read positive control")?;
            assert!(!expected.stdout.is_empty());
            let paused = Paused::spawn(
                fx.s.driver.command(&fx.repo()).args(args),
                "inspect.before-pack-read",
            )?;
            let swap = swap_held_parent(
                &fx.git_dir().join("objects/pack"),
                &decoy.git_dir().join("objects/pack"),
            )?;
            let actual = release(paused)?;
            if let Some(mut swap) = swap {
                swap.restore()?;
            }
            assert_read_confined(&expected, &actual, "held pack directory swap")?;
            assert_eq!(snapshot(&fx.repo())?, baseline);
            assert_untouched(&decoy.repo(), &outside, "held pack directory swap")?;
        }
    }
    Ok(())
}

#[cfg(any(unix, windows))]
fn assert_read_confined(expected: &Output, actual: &Output, context: &str) -> Result {
    match actual.status.code() {
        Some(0) if actual.stdout == expected.stdout => Ok(()),
        Some(128) if actual.stdout.is_empty() && !actual.stderr.is_empty() => Ok(()),
        _ => Err(format!("{context} escaped confinement: {}", describe(actual)).into()),
    }
}
