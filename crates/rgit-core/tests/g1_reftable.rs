//! A files-backed object database and a C Git reftable stack exercise the
//! public explicit-stack G1 branch API against an independent implementation.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use rgit_core::{
    reftable::{Hash, LogUpdate, Stack},
    store::{self, HashKind},
    write::ReftableBranches,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn git(root: &Path, args: &[&str]) -> Result<Output> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_AUTHOR_NAME", "Independent Git")
        .env("GIT_AUTHOR_EMAIL", "git@example.invalid")
        .env("GIT_COMMITTER_NAME", "Independent Git")
        .env("GIT_COMMITTER_EMAIL", "git@example.invalid")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()?;
    assert!(output.status.success(), "git {args:?}: {output:?}");
    Ok(output)
}

fn log(message: &[u8]) -> LogUpdate {
    LogUpdate {
        old: Vec::new(),
        new: Vec::new(),
        name: b"rgit test".to_vec(),
        email: b"rgit@example.invalid".to_vec(),
        seconds: 1_800_000_000,
        offset_hhmm: 0,
        message: message.to_vec(),
    }
}

#[test]
fn branch_transactions_round_trip_through_git_reftable() -> Result {
    for (format, hash, objects_hash) in [
        ("sha1", Hash::Sha1, HashKind::Sha1),
        ("sha256", Hash::Sha256, HashKind::Sha256),
    ] {
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("source");
        fs::create_dir(&source)?;
        git(&source, &["init", "-b", "main", "--object-format", format])?;
        git(&source, &["commit", "--allow-empty", "-m", "base"])?;
        git(&source, &["branch", "base"])?;
        git(&source, &["commit", "--allow-empty", "-m", "tip"])?;
        git(
            tmp.path(),
            &[
                "clone",
                "--quiet",
                "--no-hardlinks",
                "--ref-format=reftable",
                "source",
                "table",
            ],
        )?;
        let table = tmp.path().join("table");
        let repo = store::Repository::discover(&source)?;
        let objects = repo.object_database()?;
        let tip = repo.resolve(b"HEAD")?;
        let base = repo.resolve(b"base")?;
        let stack = Stack::open(&table.join(".git"), hash)?;
        let branches = ReftableBranches::new(&stack, &objects);
        branches.create(b"topic", base, log(b"branch created"))?;
        let actual = git(&table, &["rev-parse", "topic"])?.stdout;
        assert_eq!(
            actual.trim_ascii_end(),
            base.to_hex().map_err(rgit_core::Error::from)?
        );
        assert!(branches.create(b"topic", tip, log(b"duplicate")).is_err());
        branches.delete(b"topic", false, objects_hash, log(b"merged deletion"))?;
        branches.create(b"topic", tip, log(b"branch recreated"))?;
        assert!(
            branches
                .delete(b"main", true, objects_hash, log(b"cannot delete current"))
                .is_err()
        );
        git(&table, &["switch", "--quiet", "topic"])?;
        branches.rename(b"topic", b"renamed", objects_hash, log(b"branch renamed"))?;
        assert_eq!(
            git(&table, &["symbolic-ref", "HEAD"])?.stdout,
            b"refs/heads/renamed\n"
        );
        assert_eq!(
            branches
                .list()?
                .iter()
                .map(|branch| (branch.name.as_slice(), branch.current))
                .collect::<Vec<_>>(),
            [(b"main".as_slice(), false), (b"renamed".as_slice(), true)]
        );
        assert!(
            git(&table, &["reflog", "show", "--format=%gs", "renamed"])?
                .stdout
                .starts_with(b"branch renamed")
        );
        git(&table, &["fsck", "--strict"])?;
        eprintln!(
            "PASS {format} reftable branch CAS, reflog, atomic current rename, C Git strict fsck"
        );
    }
    Ok(())
}
