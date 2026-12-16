//! PWR-725. Stop a real child without Drop, then inspect and recover in fresh processes.
use crate::{
    checkout_index_refs_geometric::native,
    lifecycle_support::crash::{crash, crash_with_input},
    support::{Result, git},
};
use std::{fs, path::Path};

fn run(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = native(root)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .args(args)
        .output()?;
    assert!(out.status.success(), "{args:?}: {out:?}");
    Ok(out.stdout)
}

fn commit(root: &Path, value: &str) -> Result {
    fs::write(root.join("a"), format!("{value}\n"))?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", value])?;
    Ok(())
}

fn init(root: &Path, format: &str) -> Result {
    fs::create_dir_all(root)?;
    git(root, &["init", "-q", "-b", "main", "--ref-format", format])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    commit(root, "base")
}

fn verify(root: &Path) -> Result {
    assert_eq!(fs::read(root.join(".git/audit.lock"))?, b"another writer");
    git(root, &["fsck", "--strict"])?;
    git(root, &["show-ref", "--head"])?;
    Ok(())
}

#[test]
fn fsck_ignores_unpublished_worktree_admin_directory() -> Result {
    for format in ["files", "reftable"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, format)?;
        fs::create_dir_all(root.join(".git/worktrees/incomplete"))?;
        git(root, &["fsck", "--full", "--strict"])?;
        run(root, &["fsck", "--full", "--strict"])?;
    }
    Ok(())
}

#[test]
fn fsck_rejects_invalid_core_filemode_boolean() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "files")?;
    git(root, &["config", "core.filemode", "tpue"])?;
    let upstream = std::process::Command::new("git")
        .current_dir(root)
        .args(["fsck", "--full", "--strict"])
        .output()?;
    assert!(!upstream.status.success(), "{upstream:?}");
    let output = native(root).args(["fsck", "--full", "--strict"]).output()?;
    assert!(!output.status.success(), "{output:?}");
    Ok(())
}

#[test]
fn fsck_accepts_git_midx_naming_a_temporary_pack() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        git(root, &["config", "commit.gpgsign", "false"])?;
        commit(root, "base")?;
        git(root, &["repack", "-a"])?;
        let pack_dir = root.join(".git/objects/pack");
        let index = fs::read_dir(&pack_dir)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .find(|path| path.extension().is_some_and(|extension| extension == "idx"))
            .ok_or_else(|| std::io::Error::other("repack did not write an index"))?;
        let stem = index
            .file_stem()
            .ok_or_else(|| std::io::Error::other("pack index has no stem"))?
            .to_string_lossy();
        for extension in ["pack", "idx", "rev"] {
            let source = pack_dir.join(format!("{stem}.{extension}"));
            if source.exists() {
                fs::rename(
                    &source,
                    pack_dir.join(format!(".tmp-42-{stem}.{extension}")),
                )?;
            }
        }
        git(root, &["multi-pack-index", "write"])?;
        git(root, &["multi-pack-index", "verify"])?;
        git(root, &["fsck", "--full", "--strict"])?;
        run(root, &["fsck", "--full", "--strict"])?;
    }
    Ok(())
}

#[test]
fn fsck_rejects_corrupt_midx_referenced_temporary_index() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        commit(root, "base")?;
        git(root, &["repack", "-a"])?;
        let pack_dir = root.join(".git/objects/pack");
        let index = fs::read_dir(&pack_dir)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .find(|path| path.extension().is_some_and(|extension| extension == "idx"))
            .ok_or_else(|| std::io::Error::other("repack did not write an index"))?;
        let stem = index
            .file_stem()
            .ok_or_else(|| std::io::Error::other("pack index has no stem"))?
            .to_string_lossy();
        for extension in ["pack", "idx", "rev"] {
            let source = pack_dir.join(format!("{stem}.{extension}"));
            if source.exists() {
                fs::rename(
                    &source,
                    pack_dir.join(format!(".tmp-42-{stem}.{extension}")),
                )?;
            }
        }
        git(root, &["multi-pack-index", "write"])?;
        let index = pack_dir.join(format!(".tmp-42-{stem}.idx"));
        let mut bytes = fs::read(&index)?;
        let last = bytes
            .last_mut()
            .ok_or_else(|| std::io::Error::other("empty temporary pack index"))?;
        *last ^= 1;
        fs::remove_file(&index)?;
        fs::write(&index, bytes)?;
        let upstream = std::process::Command::new("git")
            .current_dir(root)
            .args(["fsck", "--full", "--strict"])
            .output()?;
        assert!(!upstream.status.success(), "{upstream:?}");
        let ours = native(root).args(["fsck", "--full", "--strict"]).output()?;
        assert!(!ours.status.success(), "{ours:?}");
    }
    Ok(())
}

#[test]
fn fsck_ignores_orphan_git_temporary_pack_index() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        commit(root, "base")?;
        git(root, &["repack", "-a"])?;
        let pack_dir = root.join(".git/objects/pack");
        let index = fs::read_dir(&pack_dir)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .find(|path| path.extension().is_some_and(|extension| extension == "idx"))
            .ok_or_else(|| std::io::Error::other("repack did not write an index"))?;
        let name = index
            .file_name()
            .ok_or_else(|| std::io::Error::other("pack index has no name"))?
            .to_string_lossy();
        fs::copy(&index, pack_dir.join(format!(".tmp-42-{name}")))?;
        git(root, &["fsck", "--full", "--strict"])?;
        run(root, &["fsck", "--full", "--strict"])?;
    }
    Ok(())
}

#[test]
fn interrupted_integration_markers_abort_or_continue() -> Result {
    for (op, marker) in [
        ("merge", "MERGE_HEAD"),
        ("cherry-pick", "CHERRY_PICK_HEAD"),
        ("revert", "REVERT_HEAD"),
        ("rebase", "REBASE_HEAD"),
    ] {
        for cut in ["integration.marker-written", "integration.stopped"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            // Replay pseudorefs have a separate reftable publication after
            // the loose recovery copy. Crash on both sides of that boundary.
            let format = if matches!(op, "cherry-pick" | "revert") {
                "reftable"
            } else {
                "files"
            };
            init(root, format)?;
            git(root, &["checkout", "-qb", "side"])?;
            commit(root, "theirs")?;
            if op == "revert" {
                git(root, &["checkout", "-qb", "later"])?;
            } else {
                git(root, &["checkout", "-q", "main"])?;
            }
            commit(root, "ours")?;
            let head = git(root, &["rev-parse", "HEAD"])?.stdout;
            let expected = if op == "rebase" {
                head.clone()
            } else {
                git(root, &["rev-parse", "side"])?.stdout
            };
            crash(root, &[op, "side"], cut)?;
            let dir = root.join(".git");
            assert_eq!(fs::read(dir.join(marker))?, expected);
            assert!(dir.join("rgit-integration").is_file());
            if op == "rebase" {
                assert_eq!(fs::read(dir.join("rebase-merge/orig-head"))?, head);
            }
            if cut == "integration.stopped" {
                assert!(!git(root, &["ls-files", "-u"])?.stdout.is_empty());
                fs::write(root.join("a"), b"resolved\n")?;
                run(root, &["add", "a"])?;
                run(root, &[op, "--continue"])?;
                assert_eq!(git(root, &["show", "HEAD:a"])?.stdout, b"resolved\n");
            } else {
                run(root, &[op, "--abort"])?;
                assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, head);
                assert_eq!(fs::read(root.join("a"))?, b"ours\n");
            }
            for name in [marker, "rgit-integration", "rebase-merge", "MERGE_MSG"] {
                assert!(!dir.join(name).exists(), "{op} {cut} {name}");
            }
            git(root, &["diff", "--exit-code", "HEAD"])?;
            verify(root)?;
        }
    }
    Ok(())
}

#[test]
fn partial_rebase_directory_aborts() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "files")?;
    git(root, &["checkout", "-qb", "topic"])?;
    commit(root, "topic")?;
    git(root, &["checkout", "-q", "main"])?;
    commit(root, "main")?;
    let before = git(root, &["rev-parse", "HEAD"])?.stdout;
    crash(root, &["rebase", "topic"], "integration.rebase-orig-head")?;
    let dir = root.join(".git/rebase-merge");
    assert_eq!(fs::read(dir.join("orig-head"))?, before);
    assert!(!dir.join("onto").exists());
    run(root, &["rebase", "--abort"])?;
    assert!(!dir.exists());
    assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before);
    git(root, &["diff", "--exit-code", "HEAD"])?;
    verify(root)
}

#[test]
fn patch_and_mail_replay_resume_once() -> Result {
    for (op, cut) in [
        ("apply", "checkout.after-leaf"),
        ("am", "apply.worktree-published"),
        ("am", "am.position-saved"),
    ] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, "files")?;
        fs::write(root.join("b"), b"added\n")?;
        commit(root, "first")?;
        commit(root, "second")?;
        let tree = git(root, &["rev-parse", "HEAD^{tree}"])?.stdout;
        let patch = if op == "am" {
            git(root, &["format-patch", "-2", "--stdout"])?
        } else {
            git(root, &["diff", "HEAD~2", "HEAD"])?
        };
        fs::write(root.join("input"), patch.stdout)?;
        git(root, &["reset", "--hard", "HEAD~2"])?;
        let args = if op == "am" {
            &["am", "input"][..]
        } else {
            &["apply", "--index", "input"][..]
        };
        crash(root, args, cut)?;
        let dir = root.join(".git");
        if cut != "am.position-saved" {
            assert!(dir.join("rgit-apply").is_file());
            assert_eq!(git(root, &["show", ":a"])?.stdout, b"base\n");
        }
        if op == "am" {
            assert!(dir.join("rebase-apply/rgit-state").is_file());
            run(root, &["am", "--continue"])?;
            assert_eq!(
                git(root, &["log", "--format=%s"])?.stdout,
                b"second\nfirst\nbase\n"
            );
            assert!(!dir.join("rebase-apply").exists());
        } else {
            assert_eq!(fs::read(root.join("a"))?, b"second\n");
            assert!(!root.join("b").exists());
            run(root, args)?;
        }
        assert!(!dir.join("rgit-apply").exists());
        assert_eq!(git(root, &["write-tree"])?.stdout, tree);
        git(root, &["diff", "--exit-code"])?;
        verify(root)?;
    }
    Ok(())
}

#[test]
fn pop_keeps_the_saved_entry_until_drop() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "files")?;
    fs::write(root.join("a"), b"staged\n")?;
    git(root, &["add", "a"])?;
    git(root, &["stash", "push"])?;
    let saved = git(root, &["rev-parse", "refs/stash"])?.stdout;
    crash(root, &["stash", "pop", "--index"], "stash.pop-before-drop")?;
    assert_eq!(git(root, &["rev-parse", "refs/stash"])?.stdout, saved);
    assert_eq!(git(root, &["show", ":a"])?.stdout, b"staged\n");
    assert_eq!(fs::read(root.join("a"))?, b"staged\n");
    run(root, &["stash", "drop"])?;
    assert!(git(root, &["stash", "list"])?.stdout.is_empty());
    verify(root)
}

#[test]
fn pack_and_compaction_retries_preserve_the_logical_snapshot() -> Result {
    for cut in [
        "maintenance.temp-pack-synced",
        "maintenance.pack-before-index",
        "reftable.table-written",
    ] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let compact = cut.starts_with("reftable");
        init(root, if compact { "reftable" } else { "files" })?;
        if compact {
            // A concurrent compactor holds the newest layer. The branch
            // transaction must append without folding that layer.
            let stack = root.join(".git/reftable");
            let names = fs::read_to_string(stack.join("tables.list"))?;
            let lock = stack.join(format!(
                "{}.lock",
                names.lines().last().ok_or("empty stack")?
            ));
            fs::write(&lock, b"compactor")?;
            run(root, &["branch", "other"])?;
            assert_eq!(fs::read(&lock)?, b"compactor");
            fs::remove_file(lock)?;
        }
        let refs = git(root, &["show-ref", "--head"])?.stdout;
        let list = root.join(".git/reftable/tables.list");
        let args = if compact {
            ["pack-refs", "--all"]
        } else {
            ["repack", "-ad"]
        };
        let old = if compact {
            fs::read(&list)?
        } else {
            Vec::new()
        };
        crash(root, &args, cut)?;
        assert_eq!(git(root, &["show-ref", "--head"])?.stdout, refs);
        if compact {
            assert_eq!(fs::read(&list)?, old);
            assert!(old.split_inclusive(|&b| b == b'\n').count() > 1);
        } else {
            let names = fs::read_dir(root.join(".git/objects/pack"))?
                .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect::<std::io::Result<Vec<_>>>()?;
            assert!(names.iter().any(|name| name.starts_with(".rgit-pack-")));
            assert!(!names.iter().any(|name| name.ends_with(".idx")));
            assert_eq!(
                names.iter().any(|name| name.ends_with(".pack")),
                cut == "maintenance.pack-before-index"
            );
        }
        run(root, &args)?;
        if compact {
            assert_eq!(fs::read_to_string(list)?.lines().count(), 1);
        } else {
            assert!(
                git(root, &["count-objects", "-v"])?
                    .stdout
                    .split(|&b| b == b'\n')
                    .any(|s| s == b"packs: 1")
            );
        }
        assert_eq!(git(root, &["show-ref", "--head"])?.stdout, refs);
        verify(root)?;
    }
    Ok(())
}

#[test]
fn gitdirs_precede_worktrees() -> Result {
    let tmp = tempfile::tempdir()?;
    let base = dunce::canonicalize(tmp.path())?;
    let project = base.join("project");
    let root = project.as_path();
    init(root, "files")?;
    let remote = base.join("remote");
    init(&remote, "files")?;
    commit(&remote, "module")?;
    let child_head = git(&remote, &["rev-parse", "HEAD"])?.stdout;
    let head = git(root, &["rev-parse", "HEAD"])?.stdout;
    crash(
        root,
        &["worktree", "add", "--detach", "../linked", "HEAD"],
        "worktree.after-admin",
    )?;
    assert_eq!(fs::read(root.join(".git/worktrees/linked/HEAD"))?, head);
    assert!(!base.join("linked").exists());
    run(root, &["worktree", "prune", "--expire", "now"])?;
    run(root, &["worktree", "add", "--detach", "../linked", "HEAD"])?;
    git(&base.join("linked"), &["fsck", "--strict"])?;
    crash(
        root,
        &["worktree", "remove", "../linked"],
        "worktree.after-unlink",
    )?;
    assert!(!base.join("linked").exists());
    assert!(root.join(".git/worktrees/linked/HEAD").exists());
    run(root, &["worktree", "prune", "--expire=now"])?;
    assert!(!root.join(".git/worktrees/linked").exists());
    let args = [
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "../remote",
        "child",
    ];
    let index = fs::read(root.join(".git/index"))?;
    let lock = root.join(".gitmodules.lock");
    assert!(!lock.exists());
    crash(root, &args, "submodule.before-worktree")?;
    // The dead child also held a worktree lock outside the Git directory.
    crate::checkout_index_refs_geometric::remove_fixture_file(&lock)?;
    assert!(root.join(".git/modules/child/HEAD").is_file());
    assert!(!root.join("child").exists());
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    run(root, &args)?;
    git(&root.join("child"), &["fsck", "--strict"])?;
    assert_eq!(
        git(&root.join("child"), &["rev-parse", "HEAD"])?.stdout,
        child_head
    );
    let deinit = ["submodule", "deinit", "child"];
    crash(root, &deinit, "submodule.deinit-before-config")?;
    assert!(!root.join("child/.git").exists());
    git(root, &["config", "--get", "submodule.child.url"])?;
    run(root, &deinit)?;
    assert!(root.join(".git/modules/child/HEAD").is_file());
    run(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "child",
        ],
    )?;
    assert_eq!(
        git(&root.join("child"), &["rev-parse", "HEAD"])?.stdout,
        child_head
    );
    verify(root)
}

#[test]
fn maintenance_preserves_loose_names_until_packed_and_locked() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "files")?;
    git(root, &["branch", "other"])?;
    let refs = git(root, &["show-ref"])?.stdout;
    let maintenance = ["maintenance", "run", "--task=pack-refs"];
    crash(root, &maintenance, "maintenance.run-locked")?;
    let packed = root.join(".git/packed-refs");
    assert!(!packed.exists());
    crash(root, &maintenance, "maintenance.refs-after-publish")?;
    assert!(packed.is_file());
    assert!(root.join(".git/refs/heads/other").is_file());
    assert_eq!(git(root, &["show-ref"])?.stdout, refs);
    run(root, &maintenance)?;
    assert!(!root.join(".git/refs/heads/other").exists());
    let delete = ["branch", "-D", "other"];
    crash(root, &delete, "branch.before-delete")?;
    assert_eq!(git(root, &["show-ref"])?.stdout, refs);
    run(root, &delete)?;
    assert_eq!(git(root, &["branch", "--list", "other"])?.stdout, b"");
    let junk = root.join("junk");
    fs::write(&junk, b"untracked")?;
    let clean = ["clean", "-f"];
    crash(root, &clean, "maintenance.clean-before-remove")?;
    assert_eq!(fs::read(&junk)?, b"untracked");
    run(root, &clean)?;
    assert!(!junk.exists());
    assert_eq!(fs::read(root.join("a"))?, b"base\n");
    verify(root)
}

#[test]
fn interrupted_unpack_installs_no_loose_objects() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "files")?;
    let source = root.join("source");
    init(&source, "files")?;
    commit(&source, "incoming")?;
    let tip = git(&source, &["rev-parse", "HEAD"])?.stdout;
    let id = std::str::from_utf8(&tip)?.trim();
    let object = root.join(".git/objects").join(&id[..2]).join(&id[2..]);
    let pack = root.join("input.pack");
    fs::write(
        &pack,
        git(&source, &["pack-objects", "--stdout", "--all"])?.stdout,
    )?;
    let args = ["unpack-objects", "--strict"];
    let before = git(root, &["count-objects", "-v"])?.stdout;
    crash_with_input(root, &args, "pack-plumbing.before-loose", Some(&pack))?;
    assert!(!object.exists());
    assert_eq!(git(root, &["count-objects", "-v"])?.stdout, before);
    let output = native(root)
        .args(args)
        .stdin(fs::File::open(pack)?)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert!(object.is_file());
    git(root, &["cat-file", "-e", id])?;
    verify(root)
}
