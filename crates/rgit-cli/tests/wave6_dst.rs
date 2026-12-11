//! Publication cuts for notes and reference batches. The existing lifecycle
//! suites cover the bisect, apply, am and migration journals.
#![cfg(debug_assertions)]
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;
#[allow(unused_imports)]
use crate::wave6_support;

use std::fs;

use support::{Result, git, same};
use wave6_support::{Driver, command, init, pipe, run, success};

#[test]
fn notes_abort_after_objects_preserves_the_previous_ref_and_allows_retry() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let repo = tempfile::tempdir()?;
            let root = repo.path();
            if !init(root, hash, backend)? {
                continue;
            }
            let note = ["notes", "add", "-m", "before"];
            success(Driver::Rgit, root, &note, b"")?;
            let old = git(root, &["show-ref", "refs/notes/commits"])?.stdout;
            let lock = root.join(".git/index.lock");
            fs::write(&lock, b"foreign writer")?;
            let append = ["notes", "append", "-m", "after"];
            let interrupted = command(Driver::Rgit, root)
                .env("RGIT_FAILPOINT", "notes.objects-written")
                .args(append)
                .output()?;
            assert!(!interrupted.status.success(), "{hash}/{backend}");
            same(root, &["notes", "show"])?;
            assert_eq!(git(root, &["notes", "show"])?.stdout, b"before\n");
            assert_eq!(git(root, &["show-ref", "refs/notes/commits"])?.stdout, old);
            git(root, &["fsck", "--strict"])?;
            success(Driver::Rgit, root, &append, b"")?;
            assert_eq!(git(root, &["notes", "show"])?.stdout, b"before\n\nafter\n");
            assert_eq!(fs::read(&lock)?, b"foreign writer");
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn interrupted_ref_batch_prepares_no_visible_refs_and_preserves_locks() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let repo = tempfile::tempdir()?;
            let root = repo.path();
            if !init(root, hash, backend)? {
                continue;
            }
            let initial = git(root, &["show-ref"])?.stdout;
            let lock = root.join(if backend == "files" {
                ".git/refs/heads/other.lock"
            } else {
                ".git/reftable/tables.list.lock"
            });
            fs::write(&lock, b"foreign writer")?;
            let args = ["update-ref", "--stdin"];
            let batch = b"create refs/heads/added HEAD\ncreate refs/heads/other HEAD\n";
            let refused = run(Driver::Rgit, root, &args, batch)?;
            assert!(!refused.status.success(), "{hash}/{backend}");
            assert_eq!(fs::read(&lock)?, b"foreign writer");
            assert_eq!(git(root, &["show-ref"])?.stdout, initial);
            fs::remove_file(&lock)?; // Release the lock created above by this fixture.

            let cuts: &[_] = if backend == "reftable" {
                &["update-ref.prepared", "reftable.table-written"]
            } else {
                &["update-ref.prepared"]
            };
            for cut in cuts {
                let injected = pipe(
                    command(Driver::Rgit, root)
                        .env("RGIT_FAILPOINT", format!("{cut}:error"))
                        .args(args),
                    batch,
                )?;
                assert_eq!(
                    injected.status.code(),
                    Some(128),
                    "{hash}/{backend} {injected:?}"
                );
                assert!(
                    String::from_utf8_lossy(&injected.stderr).contains(cut),
                    "{injected:?}"
                );
                same(root, &["show-ref"])?;
                assert_eq!(git(root, &["show-ref"])?.stdout, initial);
                git(root, &["fsck", "--strict"])?;
            }
            success(Driver::Rgit, root, &args, batch)?;
            let output = git(root, &["for-each-ref", "--format=%(refname)", "refs/heads"])?.stdout;
            assert_eq!(
                output,
                b"refs/heads/added\nrefs/heads/main\nrefs/heads/other\n"
            );
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn am_process_abort_after_ref_publication_does_not_replay_the_commit_twice() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files")?;
        let base = git(root, &["rev-parse", "HEAD"])?.stdout;
        fs::write(root.join("tracked"), b"first patch\n")?;
        git(root, &["commit", "-qam", "first change"])?;
        let first = git(root, &["rev-parse", "HEAD^{tree}"])?.stdout;
        fs::write(root.join("tracked"), b"another patch\n")?;
        git(root, &["commit", "-qam", "second change"])?;
        let final_tree = git(root, &["rev-parse", "HEAD^{tree}"])?.stdout;
        let mail = git(root, &["format-patch", "-2", "--stdout"])?.stdout;
        git(
            root,
            &["reset", "--hard", std::str::from_utf8(&base)?.trim_end()],
        )?;
        let interrupted = pipe(
            command(Driver::Rgit, root)
                .args(["am"])
                .env("RGIT_FAILPOINT", "am.commit-published"),
            &mail,
        )?;
        assert!(!interrupted.status.success(), "{hash}");
        assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, first);
        git(root, &["fsck", "--strict"])?;

        // The failed child has exited. Release only its known operation lock.
        fs::remove_file(root.join(".git/rgit-apply-operation.lock"))?;
        let foreign = root.join(".git/refs/heads/foreign.lock");
        fs::write(&foreign, b"foreign writer")?;
        success(Driver::Rgit, root, &["am", "--continue"], b"")?;
        assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, final_tree);
        assert_eq!(git(root, &["rev-parse", "HEAD^1^{tree}"])?.stdout, first);
        assert_eq!(git(root, &["rev-parse", "HEAD~2"])?.stdout, base);
        assert_eq!(fs::read(foreign)?, b"foreign writer");
        assert!(!root.join(".git/rebase-apply").exists());
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
