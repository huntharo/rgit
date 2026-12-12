//! Independent checkout and linked-worktree oracles (PWR-651).
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use crate::{
    checkout_index_refs_geometric::{native, stream},
    support::{Result, git, git_command},
};

fn init(root: &Path, hash: &str, refs: &str) -> Result {
    fs::create_dir(root)?;
    git(
        root,
        &[
            "init",
            "-qb",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ],
    )?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(())
}

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

// Run the entire scenario twice. Equal timestamps and identities make even
// the staged blob IDs, branch tips and detached HEAD directly comparable.
fn compare<T: Eq + std::fmt::Debug>(
    scenario: impl Fn(&Path, fn(&Path) -> Command) -> Result<T>,
) -> Result {
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let dir = tempfile::tempdir()?;
        let left = dir.path().join("oracle");
        let right = dir.path().join("native");
        init(&left, hash, refs)?;
        init(&right, hash, refs)?;
        let expected = scenario(&left, git_command)?;
        let actual = scenario(&right, native)?;
        assert_eq!(actual, expected, "{hash} {refs}");
    }
    Ok(())
}

fn run(mut cmd: Command, args: &[&str], success: bool) -> Result<Output> {
    let out = cmd.args(args).output()?;
    assert_eq!(out.status.success(), success, "{args:?}: {out:?}");
    Ok(out)
}

fn index(root: &Path) -> Result<Vec<u8>> {
    Ok(git(root, &["ls-files", "--stage", "-z"])?.stdout)
}

// upstream=t2003
#[test]
fn checkout_index_creates_parents_and_concatenates_prefix() -> Result {
    compare(|root, command| {
        fs::create_dir_all(root.join("one/two"))?;
        fs::write(root.join("one/two/file name"), b"stored\n")?;
        git(root, &["add", "."])?;
        fs::remove_dir_all(root.join("one"))?;
        run(command(root), &["checkout-index", "-a", "-n"], true)?;
        assert!(!root.join("one").exists());
        run(
            command(root),
            &["checkout-index", "-a", "--prefix=out/new-"],
            true,
        )?;
        assert!(!root.join("one").exists());
        run(command(root), &["checkout-index", "-a"], true)?;
        fs::write(root.join("one/two/file name"), b"local")?;
        run(
            command(root),
            &["checkout-index", "-af", "--prefix=out/tree/"],
            true,
        )?;
        Ok((
            fs::read(root.join("out/new-one/two/file name"))?,
            fs::read(root.join("out/tree/one/two/file name"))?,
            fs::read(root.join("one/two/file name"))?,
            index(root)?,
        ))
    })
}

// upstream=t2003
#[cfg(unix)]
#[test]
fn checkout_index_never_writes_through_a_leading_symlink() -> Result {
    compare(|root, command| {
        fs::create_dir(root.join("dir"))?;
        fs::write(root.join("dir/file"), b"tracked")?;
        git(root, &["add", "."])?;
        fs::rename(root.join("dir"), root.join("elsewhere"))?;
        fs::write(root.join("elsewhere/file"), b"preserve")?;
        std::os::unix::fs::symlink("elsewhere", root.join("dir"))?;
        run(command(root), &["checkout-index", "-a"], false)?;
        Ok((
            fs::read_link(root.join("dir"))?,
            fs::read(root.join("elsewhere/file"))?,
        ))
    })
}

fn conflict(root: &Path) -> Result {
    fs::write(root.join("doc"), b"base\n")?;
    commit(root, "base")?;
    git(root, &["checkout", "-qb", "side"])?;
    fs::write(root.join("doc"), b"theirs\n")?;
    commit(root, "theirs")?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("doc"), b"ours\n")?;
    commit(root, "ours")?;
    run(git_command(root), &["merge", "side"], false)?;
    assert!(!git(root, &["ls-files", "-u"])?.stdout.is_empty());
    Ok(())
}

// upstream=t2004
#[test]
fn checkout_index_temporary_stages_leave_conflict_intact() -> Result {
    compare(|root, command| {
        conflict(root)?;
        let before = index(root)?;
        let mut contents = Vec::new();
        for flags in [&["--stage=all", "-z"][..], &["--stage=2", "--temp", "-z"]] {
            let mut args = vec!["checkout-index"];
            args.extend(flags);
            args.extend(["--", "doc"]);
            let out = run(command(root), &args, true)?;
            let names = out
                .stdout
                .strip_suffix(b"\tdoc\0")
                .ok_or("bad temporary record")?;
            for name in std::str::from_utf8(names)?.split(' ') {
                assert!(name.starts_with(".merge_file_"));
                let file = root.join(name);
                contents.push(fs::read(&file)?);
                fs::remove_file(file)?;
            }
        }
        assert_eq!(contents.len(), 4);
        run(
            command(root),
            &["checkout-index", "--stage=all", "--no-temp", "doc"],
            false,
        )?;
        assert_eq!(index(root)?, before);
        let markers = fs::read(root.join("doc"))?;
        let out = run(
            command(root),
            &[
                "checkout-index",
                "--temp",
                "--no-temp",
                "-f",
                "--stage=3",
                "doc",
            ],
            true,
        )?;
        assert!(out.stdout.is_empty());
        assert_eq!(index(root)?, before);
        Ok((contents, markers, fs::read(root.join("doc"))?))
    })
}

fn hunks(root: &Path, staged: bool) -> Result {
    let mut lines = (0..24).map(|i| format!("line {i}\n")).collect::<Vec<_>>();
    fs::write(root.join("doc"), lines.concat())?;
    fs::write(root.join("other"), "unchanged\n")?;
    commit(root, "base")?;
    lines[1] = "first\n".into();
    lines[21] = "last\n".into();
    fs::write(root.join("doc"), lines.concat())?;
    fs::write(root.join("other"), "outside pathspec\n")?;
    if staged {
        git(root, &["add", "doc"])?;
    }
    Ok(())
}

fn patch(args: &[&str], answers: &[u8], staged: bool) -> Result {
    compare(|root, command| {
        hunks(root, staged)?;
        let out = stream(command(root), args, answers)?;
        assert!(out.status.success(), "{args:?}: {out:?}");
        let file = fs::read_to_string(root.join("doc"))?;
        let cached = git(root, &["show", ":doc"])?.stdout;
        let edited = if args.contains(&"--staged") {
            std::str::from_utf8(&cached)?
        } else {
            &file
        };
        assert_ne!(edited.contains("first"), edited.contains("last"), "{out:?}");
        Ok((file, cached, fs::read(root.join("other"))?, index(root)?))
    })
}

// upstream=t2016
#[test]
fn checkout_patch_selects_worktree_and_tree_hunks() -> Result {
    patch(&["checkout", "-p", "--", "doc"], b"y\nn\n", false)?;
    patch(&["checkout", "-p", "HEAD", "--", "doc"], b"n\ny\n", true)
}

// upstream=t2071
#[test]
fn restore_patch_limits_changes_to_selected_destination() -> Result {
    patch(
        &["restore", "-p", "--source=HEAD", "--", "doc"],
        b"n\ny\n",
        true,
    )?;
    patch(&["restore", "-p", "--staged", "--", "doc"], b"y\nn\n", true)
}

// upstream=t2021
#[test]
fn checkout_refuses_obstructions_and_honors_overwrite_ignore() -> Result {
    compare(|root, command| {
        fs::write(root.join("shape"), "flat\n")?;
        commit(root, "flat")?;
        git(root, &["checkout", "-qb", "nested"])?;
        fs::remove_file(root.join("shape"))?;
        fs::create_dir(root.join("shape"))?;
        fs::write(root.join("shape/file"), "nested\n")?;
        fs::write(root.join("generated"), "versioned\n")?;
        commit(root, "nested")?;
        git(root, &["checkout", "-q", "main"])?;
        fs::write(root.join("generated"), "local\n")?;
        let before = index(root)?;
        run(command(root), &["checkout", "nested"], false)?;
        fs::write(root.join(".git/info/exclude"), "/generated\n")?;
        run(
            command(root),
            &["checkout", "--no-overwrite-ignore", "nested"],
            false,
        )?;
        assert_eq!(index(root)?, before);
        assert_eq!(fs::read(root.join("generated"))?, b"local\n");
        assert_eq!(fs::read(root.join("shape"))?, b"flat\n");
        run(
            command(root),
            &["checkout", "--overwrite-ignore", "nested"],
            true,
        )?;
        let installed = (
            fs::read(root.join("shape/file"))?,
            fs::read(root.join("generated"))?,
        );
        fs::write(root.join("shape/local"), b"preserve")?;
        run(command(root), &["checkout", "main"], false)?;
        assert_eq!(fs::read(root.join("shape/local"))?, b"preserve");
        fs::remove_file(root.join("shape/local"))?;
        run(command(root), &["checkout", "main"], true)?;
        Ok((installed, fs::read(root.join("shape"))?, index(root)?))
    })
}

// upstream=t7201
#[test]
fn checkout_branch_reset_detach_and_dirty_refusal() -> Result {
    compare(|root, command| {
        fs::write(root.join("doc"), "old")?;
        commit(root, "old")?;
        fs::write(root.join("doc"), "new")?;
        commit(root, "new")?;
        run(command(root), &["checkout", "-b", "topic", "HEAD~1"], true)?;
        fs::write(root.join("doc"), "dirty")?;
        run(command(root), &["checkout", "-B", "topic", "main"], false)?;
        assert_eq!(fs::read(root.join("doc"))?, b"dirty");
        let prior = git(root, &["rev-parse", "HEAD", "topic"])?.stdout;
        run(
            command(root),
            &["checkout", "-f", "-B", "topic", "main"],
            true,
        )?;
        let branch = git(root, &["symbolic-ref", "HEAD"])?.stdout;
        run(command(root), &["checkout", "--detach", "main~1"], true)?;
        run(git_command(root), &["symbolic-ref", "-q", "HEAD"], false)?;
        Ok((
            prior,
            branch,
            git(root, &["rev-parse", "HEAD", "topic"])?.stdout,
            fs::read(root.join("doc"))?,
            index(root)?,
        ))
    })
}

// upstream=t7201
#[test]
fn checkout_conflict_sides_and_recreated_markers() -> Result {
    compare(|root, command| {
        conflict(root)?;
        let before = index(root)?;
        let mut states = Vec::new();
        for flag in ["--ours", "--theirs", "-m", "--conflict=diff3"] {
            run(command(root), &["checkout", flag, "--", "doc"], true)?;
            states.push(fs::read(root.join("doc"))?);
            assert_eq!(index(root)?, before);
        }
        Ok(states)
    })
}

fn parallel(root: &Path) -> Result {
    git(root, &["config", "checkout.workers", "3"])?;
    git(root, &["config", "checkout.thresholdForParallelism", "1"])?;
    fs::write(root.join("base"), b"stable")?;
    commit(root, "base")?;
    git(root, &["branch", "empty"])?;
    Ok(())
}

// upstream=t2080
#[test]
fn worker_checkout_preserves_each_packed_blob_and_index() -> Result {
    compare(|root, command| {
        parallel(root)?;
        let mut paths = Vec::new();
        for i in 0..36 {
            let dir = root.join(format!("d{}", i % 3));
            fs::create_dir_all(&dir)?;
            let path = dir.join(format!("item {i}"));
            fs::write(&path, vec![i; 257 * usize::from(i)])?;
            paths.push(path);
        }
        commit(root, "batch")?;
        git(root, &["repack", "-ad"])?;
        git(root, &["checkout", "-q", "empty"])?;
        run(command(root), &["checkout", "main"], true)?;
        let bytes = paths
            .iter()
            .map(fs::read)
            .collect::<std::io::Result<Vec<_>>>()?;
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
        Ok((bytes, index(root)?))
    })
}

fn attributes(root: &Path) -> Result {
    parallel(root)?;
    fs::create_dir(root.join("sub"))?;
    fs::write(
        root.join(".gitattributes"),
        b"*.txt text eol=crlf ident\n*.bin -text\n",
    )?;
    fs::write(root.join("sub/.gitattributes"), b"*.txt eol=lf -ident\n")?;
    for path in ["doc.txt", "sub/doc.txt", "data.bin"] {
        fs::write(root.join(path), b"$Id$\nnext\n")?;
    }
    commit(root, "attributes")
}

fn converted(root: &Path) -> Result<Vec<Vec<u8>>> {
    assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
    ["doc.txt", "sub/doc.txt", "data.bin"]
        .iter()
        .map(|path| Ok(fs::read(root.join(path))?))
        .collect()
}

// upstream=t2082
#[test]
fn worker_checkout_obeys_target_and_nested_attributes() -> Result {
    compare(|root, command| {
        attributes(root)?;
        git(root, &["checkout", "-q", "empty"])?;
        run(command(root), &["checkout", "main"], true)?;
        Ok((converted(root)?, index(root)?))
    })
}

// upstream=t2082
// upstream=t2003
#[cfg(unix)]
#[test]
fn required_filter_runs_for_checkout_and_prefixed_index_output() -> Result {
    compare(|root, command| {
        parallel(root)?;
        git(root, &["config", "filter.case.clean", "tr A-Z a-z"])?;
        git(root, &["config", "filter.case.smudge", "tr a-z A-Z"])?;
        git(root, &["config", "filter.case.required", "true"])?;
        fs::write(root.join(".gitattributes"), b"*.case filter=case\n")?;
        fs::write(root.join("data.case"), b"original\n")?;
        commit(root, "filtered")?;
        git(root, &["checkout", "-q", "empty"])?;
        run(command(root), &["checkout", "main"], true)?;
        run(
            command(root),
            &["checkout-index", "--prefix=export/", "-af"],
            true,
        )?;
        run(
            command(root),
            &["worktree", "add", "--detach", "linked"],
            true,
        )?;
        Ok((
            fs::read(root.join("linked/data.case"))?,
            fs::read(root.join("data.case"))?,
            fs::read(root.join("export/data.case"))?,
            git(root, &["show", ":data.case"])?.stdout,
        ))
    })
}

// upstream=t2400
#[test]
fn linked_add_projects_attributes_and_creates_private_head() -> Result {
    compare(|root, command| {
        attributes(root)?;
        git(root, &["checkout", "-q", "empty"])?;
        run(
            command(root),
            &["worktree", "add", "-b", "topic", "linked", "main"],
            true,
        )?;
        let linked = root.join("linked");
        assert!(!root.join("doc.txt").exists());
        git(root, &["fsck", "--strict"])?;
        Ok((
            converted(&linked)?,
            index(&linked)?,
            git(&linked, &["symbolic-ref", "HEAD"])?.stdout,
            git(root, &["symbolic-ref", "HEAD"])?.stdout,
        ))
    })
}

fn listings(root: &Path) -> Result {
    for flags in [
        &["--porcelain", "-z"][..],
        &["--porcelain"],
        &[],
        &["--verbose"],
    ] {
        let mut args = vec!["worktree", "list"];
        args.extend(flags);
        let expected = git(root, &args)?;
        let actual = run(native(root), &args, true)?;
        assert_eq!(
            String::from_utf8(actual.stdout)?,
            String::from_utf8(expected.stdout)?,
            "{args:?}"
        );
    }
    Ok(())
}

// upstream=t2402
#[test]
fn list_orders_by_location_and_encodes_lock_and_prune_reasons() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("main");
    init(&root, "sha1", "files")?;
    fs::write(root.join("file"), "base")?;
    commit(&root, "base")?;
    // Move so the registration name sorts differently from the checkout path.
    git(&root, &["worktree", "add", "-b", "topic", "../z-last"])?;
    git(&root, &["worktree", "add", "--detach", "../middle"])?;
    git(&root, &["worktree", "move", "../z-last", "../a first"])?;
    git(
        &root,
        &["worktree", "lock", "--reason", "two\nlines", "../a first"],
    )?;
    listings(&root)?;
    fs::remove_dir_all(dir.path().join("middle"))?;
    listings(&root)
}

// upstream=t2403
#[test]
fn locked_move_unlock_and_prune_keep_dirty_contents() -> Result {
    compare(|root, command| {
        fs::write(root.join("file"), "base")?;
        commit(root, "base")?;
        run(
            command(root),
            &["worktree", "add", "--detach", "linked"],
            true,
        )?;
        fs::write(root.join("linked/file"), "local")?;
        run(
            command(root),
            &["worktree", "lock", "--reason", "keep", "linked"],
            true,
        )?;
        run(
            command(root),
            &["worktree", "move", "-f", "linked", "moved"],
            false,
        )?;
        assert!(!root.join("moved").exists());
        run(command(root), &["worktree", "unlock", "linked"], true)?;
        run(
            command(root),
            &["worktree", "move", "linked", "moved"],
            true,
        )?;
        assert!(!root.join("linked").exists());
        let moved = root.join("moved");
        let dirty = git(&moved, &["status", "--porcelain"])?.stdout;
        let bytes = fs::read(moved.join("file"))?;
        fs::remove_dir_all(moved)?;
        let preview = run(
            command(root),
            &["worktree", "prune", "-n", "--expire=now"],
            true,
        )?;
        assert!(root.join(".git/worktrees/linked").exists());
        run(command(root), &["worktree", "prune", "--expire=now"], true)?;
        assert!(!root.join(".git/worktrees/linked").exists());
        Ok((dirty, bytes, preview.stderr))
    })
}

// upstream=t2407
#[test]
fn linked_branch_is_reserved_during_bisect_and_rebase() -> Result {
    compare(|root, command| {
        for i in 0..4 {
            fs::write(root.join("file"), format!("{i}\n"))?;
            commit(root, &format!("step {i}"))?;
        }
        git(root, &["worktree", "add", "-b", "topic", "linked"])?;
        let linked = root.join("linked");
        for operation in ["attached", "bisect", "rebase"] {
            if operation == "bisect" {
                git(&linked, &["bisect", "start", "HEAD", "HEAD~3"])?;
            } else if operation == "rebase" {
                git(&linked, &["bisect", "reset"])?;
                fs::write(root.join("file"), "main change")?;
                git(root, &["commit", "-qam", "main change"])?;
                fs::write(linked.join("file"), "topic change")?;
                commit(&linked, "topic change")?;
                run(git_command(&linked), &["rebase", "main"], false)?;
                assert!(!git(&linked, &["ls-files", "-u"])?.stdout.is_empty());
            }
            if operation != "attached" {
                run(git_command(&linked), &["symbolic-ref", "-q", "HEAD"], false)?;
            }
            for args in [
                &["checkout", "topic"][..],
                &["checkout", "-B", "topic", "main~1"],
                &["worktree", "add", "another", "topic"],
                &["branch", "-D", "topic"],
            ] {
                run(command(root), args, false)?;
                assert!(!root.join("another").exists());
            }
        }
        Ok((
            git(root, &["rev-parse", "HEAD", "topic"])?.stdout,
            git(&linked, &["rev-parse", "HEAD"])?.stdout,
        ))
    })
}

// upstream=t2400
#[cfg(debug_assertions)]
#[test]
fn converted_add_cleans_private_stages_before_retry() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("main");
    init(&root, "sha1", "files")?;
    attributes(&root)?;
    let args = ["worktree", "add", "-b", "topic", "../linked"];
    let mut interrupted = native(&root);
    interrupted.env("RGIT_FAILPOINT", "worktree.before-publish:error");
    let failure = run(interrupted, &args, false)?;
    assert!(String::from_utf8_lossy(&failure.stderr).contains("worktree.before-publish"));
    assert!(!dir.path().join("linked").exists());
    assert!(
        git(&root, &["branch", "--list", "topic"])?
            .stdout
            .is_empty()
    );
    assert!(fs::read_dir(root.join(".git/worktrees"))?.next().is_none());
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    run(native(&root), &args, true)?;
    git(&root, &["worktree", "add", "--detach", "../oracle"])?;
    assert_eq!(
        converted(&dir.path().join("linked"))?,
        converted(&dir.path().join("oracle"))?
    );
    Ok(())
}

// upstream=t2021
#[cfg(unix)]
#[test]
fn checkout_does_not_follow_untracked_symlink_into_directory() -> Result {
    compare(|root, command| {
        fs::create_dir(root.join("shape"))?;
        fs::write(root.join("shape/doc"), "tracked")?;
        commit(root, "nested")?;
        git(root, &["checkout", "-qb", "flat"])?;
        fs::remove_dir_all(root.join("shape"))?;
        commit(root, "flat")?;
        fs::create_dir(root.join("outside"))?;
        fs::write(root.join("outside/doc"), "preserve")?;
        std::os::unix::fs::symlink("outside", root.join("shape"))?;
        run(command(root), &["checkout", "main"], false)?;
        Ok((
            fs::read_link(root.join("shape"))?,
            fs::read(root.join("outside/doc"))?,
            git(root, &["symbolic-ref", "HEAD"])?.stdout,
            index(root)?,
        ))
    })
}
