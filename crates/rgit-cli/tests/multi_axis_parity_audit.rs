//! Independent Git observations across object formats, ref stores and pack layouts.
use crate::odb_pack_gc_p0_matrix::{digest, packs, replace, verify};
use crate::support::{Result, git, git_command, rgit, same};
use rgit_core::write::{ObjectFormat, RefFormat};
use std::{fs, path::Path, process::Command};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Loose,
    Packed,
    Midx,
}

fn formats(mut scenario: impl FnMut(&Path, ObjectFormat, RefFormat) -> Result) -> Result {
    for hash in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        for refs in [RefFormat::Files, RefFormat::Reftable] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            eprintln!("{hash:?} {refs:?}");
            let hash_arg = match hash {
                ObjectFormat::Sha1 => "--object-format=sha1",
                ObjectFormat::Sha256 => "--object-format=sha256",
            };
            let ref_arg = match refs {
                RefFormat::Files => "--ref-format=files",
                RefFormat::Reftable => "--ref-format=reftable",
            };
            if refs == RefFormat::Reftable
                && !git_command(root)
                    .args(["init", "-q", ref_arg, "probe"])
                    .output()?
                    .status
                    .success()
            {
                eprintln!("SKIP {hash:?} reftable unavailable in C Git");
                continue;
            }
            let repo = root.join("repo");
            git(
                root,
                &["init", "-q", "-b", "main", hash_arg, ref_arg, "repo"],
            )?;
            git(&repo, &["config", "core.autocrlf", "false"])?;
            fs::write(repo.join("file"), "base\n")?;
            git(&repo, &["add", "file"])?;
            git(&repo, &["commit", "-qm", "base"])?;
            fs::write(repo.join("file"), "tip\n")?;
            git(&repo, &["commit", "-qam", "tip"])?;
            scenario(&repo, hash, refs)?;
            git(&repo, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

fn run(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-02T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-02T00:00:00Z")
        .output()?;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

#[test]
fn standalone_diff_uses_repository_blob_ids() -> Result {
    formats(|root, _, _| {
        fs::write(root.join("other"), "other\n")?;
        same(
            root,
            &["diff", "--no-index", "--full-index", "file", "other"],
        )
    })
}

fn storage(root: &Path, layout: Layout) -> Result {
    eprintln!("{layout:?}");
    let pack = root.join(".git/objects/pack");
    let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    let head = head.trim();
    let loose = root.join(".git/objects").join(&head[..2]).join(&head[2..]);
    if layout != Layout::Loose {
        git(
            root,
            &["-c", "pack.writeReverseIndex=true", "repack", "-ad"],
        )?;
    }
    assert_eq!(loose.is_file(), layout == Layout::Loose);
    if layout == Layout::Midx {
        git(root, &["multi-pack-index", "write"])?;
        assert!(pack.join("multi-pack-index").is_file());
    }
    fs::write(root.join("file"), "dirty\n")?;
    // C Git needs the per-pack index. Snapshot its answers before removing
    // it, then require a C Git readable repository after native repack.
    let mut expected = Vec::new();
    let lookup = ["cat-file", "-p", head];
    for args in [
        &lookup[..],
        &["cat-file", "-p", "HEAD:file"],
        &["status", "--porcelain"],
        &["diff", "--full-index"],
        &["log", "--format=%H"],
        &["merge-base", "HEAD", "HEAD^"],
        &["fsck", "--strict"],
    ] {
        expected.push((args, git(root, args)?.stdout));
    }
    if layout == Layout::Midx {
        let indexes = packs(root, "idx")?;
        assert!(!indexes.is_empty());
        for index in indexes {
            fs::remove_file(root.join(index))?;
        }
    }
    assert_eq!(packs(root, "idx")?.is_empty(), layout != Layout::Packed);
    for (args, bytes) in expected {
        assert_eq!(run(root, args)?, bytes, "{layout:?} {args:?}");
    }
    if layout == Layout::Midx {
        // A valid checksum must not mask a permutation that disagrees with
        // the independently reconstructed order of the pack's records.
        assert!(packs(root, "idx")?.is_empty());
        let reverse = root.join(packs(root, "rev")?.first().ok_or("missing reverse index")?);
        let original = fs::read(&reverse)?;
        let width = head.len() / 2;
        let mut wrong = original[..original.len() - width].to_vec();
        wrong[12..20].rotate_left(4);
        wrong.extend(digest(&wrong, width));
        replace(&reverse, &wrong)?;
        let out = rgit(root, &["fsck", "--strict"])?;
        assert!(!out.status.success(), "{out:?}");
        replace(&reverse, &original)?;
    }
    run(root, &["repack", "-a", "-d"])?;
    assert!(!packs(root, "idx")?.is_empty());
    verify(root)?;
    assert_eq!(
        git(root, &["cat-file", "-p", "HEAD:file"])?.stdout,
        b"tip\n"
    );
    Ok(())
}

#[test]
fn object_access_and_maintenance() -> Result {
    for layout in [Layout::Loose, Layout::Packed, Layout::Midx] {
        formats(|root, _, _| storage(root, layout))?;
    }
    Ok(())
}

#[test]
fn branch_history_and_reflogs() -> Result {
    formats(|root, _, _| {
        let tip = git(root, &["rev-parse", "main"])?.stdout;
        run(root, &["branch", "topic", "HEAD^"])?;
        run(root, &["switch", "topic"])?;
        assert_eq!(
            git(root, &["symbolic-ref", "HEAD"])?.stdout,
            b"refs/heads/topic\n"
        );
        run(root, &["tag", "base"])?;
        run(root, &["merge", "--ff-only", "main"])?;
        assert_eq!(git(root, &["rev-parse", "topic"])?.stdout, tip);
        run(root, &["reset", "--hard", "base"])?;
        assert_eq!(fs::read(root.join("file"))?, b"base\n");
        run(root, &["rebase", "main"])?;
        assert_eq!(git(root, &["rev-parse", "topic"])?.stdout, tip);
        same(root, &["reflog", "show", "topic"])?;
        same(root, &["status", "--porcelain"])
    })
}

#[test]
fn stash_notes_and_gc() -> Result {
    formats(|root, _, _| {
        fs::write(root.join("file"), "edited\n")?;
        run(root, &["stash", "push", "-m", "edit"])?;
        assert_eq!(fs::read(root.join("file"))?, b"tip\n");
        same(root, &["stash", "list"])?;
        run(root, &["notes", "add", "-m", "note", "HEAD"])?;
        run(root, &["gc"])?;
        same(root, &["notes", "show", "HEAD"])?;
        run(root, &["stash", "pop"])?;
        assert_eq!(fs::read(root.join("file"))?, b"edited\n");
        assert!(git(root, &["stash", "list"])?.stdout.is_empty());
        Ok(())
    })
}

#[test]
fn worktree_and_gitlink() -> Result {
    formats(|root, _, _| {
        run(root, &["worktree", "add", "--detach", "../linked", "HEAD"])?;
        let linked = root.parent().ok_or("missing parent")?.join("linked");
        same(&linked, &["rev-parse", "HEAD"])?;
        assert_eq!(fs::read(linked.join("file"))?, b"tip\n");
        run(root, &["worktree", "remove", "../linked"])?;
        assert!(!linked.exists());
        fs::write(
            root.join(".gitmodules"),
            "[submodule \"lib\"]\n\tpath = lib\n\turl = ../lib\n",
        )?;
        git(root, &["add", ".gitmodules"])?;
        let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000",
                head.trim(),
                "lib",
            ],
        )?;
        same(root, &["submodule", "status"])
    })
}

#[test]
fn fetch_and_push() -> Result {
    formats(|root, hash, refs| {
        let hash = match hash {
            ObjectFormat::Sha1 => "sha1",
            ObjectFormat::Sha256 => "sha256",
        };
        let backend = match refs {
            RefFormat::Files => "files",
            RefFormat::Reftable => "reftable",
        };
        git(
            root,
            &[
                "init",
                "--bare",
                "-b",
                "main",
                "--object-format",
                hash,
                "--ref-format",
                backend,
                "../peer",
            ],
        )?;
        run(root, &["push", "../peer", "main:refs/heads/main"])?;
        let peer = root.parent().ok_or("missing parent")?.join("peer");
        git(&peer, &["fsck", "--strict"])?;
        let tip = git(root, &["rev-parse", "HEAD"])?.stdout;
        assert_eq!(git(&peer, &["rev-parse", "HEAD"])?.stdout, tip);
        git(
            root,
            &[
                "init",
                "-b",
                "main",
                "--object-format",
                hash,
                "--ref-format",
                backend,
                "../client",
            ],
        )?;
        let client = peer.with_file_name("client");
        run(
            &client,
            &["fetch", "../peer", "refs/heads/main:refs/remotes/peer/main"],
        )?;
        git(&client, &["fsck", "--strict"])?;
        assert_eq!(
            git(&client, &["rev-parse", "refs/remotes/peer/main"])?.stdout,
            tip
        );
        Ok(())
    })
}

#[test]
fn network_schemes_obey_protocol_policy() -> Result {
    let root = tempfile::tempdir()?;
    for url in [
        "http://127.0.0.1/repo",
        "https://127.0.0.1/repo",
        "ssh://127.0.0.1/repo",
    ] {
        let args = ["-c", "protocol.allow=never", "ls-remote", url];
        let expected = git_command(root.path()).args(args).output()?;
        let actual = rgit(root.path(), &args)?;
        assert!(!expected.status.success());
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{url}: {actual:?}"
        );
        assert!(actual.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&actual.stderr).contains("ProtocolPolicy"),
            "{actual:?}"
        );
    }
    Ok(())
}

#[test]
fn foreign_ref_locks_survive_failed_publication() -> Result {
    formats(|root, _, refs| {
        let lock = root.join(".git").join(match refs {
            RefFormat::Files => "refs/heads/topic.lock",
            RefFormat::Reftable => "reftable/tables.list.lock",
        });
        fs::write(&lock, b"foreign")?;
        let out = rgit(root, &["branch", "topic"])?;
        assert!(!out.status.success());
        assert_eq!(fs::read(&lock)?, b"foreign");
        fs::remove_file(lock)?;
        assert!(git(root, &["branch", "--list", "topic"])?.stdout.is_empty());
        run(root, &["branch", "topic"])?;
        assert_eq!(
            git(root, &["rev-parse", "topic"])?.stdout,
            git(root, &["rev-parse", "main"])?.stdout
        );
        Ok(())
    })
}
