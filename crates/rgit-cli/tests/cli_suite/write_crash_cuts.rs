//! Exhaustive crash simulation for add, apply, commit, checkout and merge
//! (ADR-0003).
//!
//! `RGIT_TEST_CRASH_AT=n` kills the process before its nth directory change,
//! so a sweep reaches every on-disk state, not only the named failpoints.
//! Each state is judged by C Git, then recovered from a fresh process.
//! `RGIT_DST_FULL=1` visits every cut. CI visits an evenly spaced sample.
#![cfg(all(unix, feature = "failpoints"))]
use crate::support::{Result, git, git_command};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn rgit(root: &Path, args: &[&str], crash_at: Option<usize>) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.current_dir(root).args(args);
    for (key, value) in git_command(root).get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    if let Some(at) = crash_at {
        command.env("RGIT_TEST_CRASH_AT", at.to_string());
    }
    Ok(command.output()?)
}

fn text(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?)
}

fn write(root: &Path, name: &str, data: &[u8]) -> Result {
    let path = root.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(fs::write(path, data)?)
}

fn relink(root: &Path, target: &str, name: &str) -> Result {
    let _ = fs::remove_file(root.join(name));
    Ok(symlink(target, root.join(name))?)
}

fn fixture(root: &Path) -> Result {
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    write(root, ".gitattributes", b"*.crlf text eol=crlf\n")?;
    write(root, "edit", b"base\n")?;
    write(root, "dir/kept", b"kept\n")?;
    write(root, "dir/sub/edit", b"base\n")?;
    write(root, "gone/only", b"gone\n")?;
    write(root, "t.crlf", b"a\r\n")?;
    write(root, "mode", b"mode\n")?;
    write(root, "ours", b"ours\n")?;
    relink(root, "edit", "link")?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["branch", "fork"])?;
    git(root, &["checkout", "-qb", "side"])?;
    write(root, "edit", b"side edit\n")?;
    write(root, "dir/sub/edit", b"side\n")?;
    write(root, "new/deep/file", b"new\n")?;
    write(root, "t.crlf", b"a\r\nb\r\n")?;
    fs::remove_dir_all(root.join("gone"))?;
    fs::set_permissions(root.join("mode"), fs::Permissions::from_mode(0o755))?;
    relink(root, "dir/kept", "link")?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "side"])?;
    git(root, &["checkout", "-q", "fork"])?;
    write(root, "ours", b"fork\n")?;
    git(root, &["commit", "-qam", "fork"])?;
    git(root, &["checkout", "-q", "main"])?;
    Ok(())
}

fn files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            } else {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    Ok(out)
}

fn clone_tree(from: &Path, to: &Path) -> Result {
    let status = Command::new("cp").arg("-Rp").arg(from).arg(to).status()?;
    assert!(status.success());
    // New inodes. Let C Git record them, as it would after a restore.
    git(to, &["update-index", "-q", "--refresh"])?;
    Ok(())
}

/// Everything the finished command decides: HEAD, its commit's tree and
/// parents, the index and all files that rgit did not name privately.
fn outcome(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let mut put = |key: &str, value: String| out.insert(key.to_owned(), value);
    put("head", text(root, &["symbolic-ref", "-q", "HEAD"])?);
    put("commit", text(root, &["log", "-1", "--format=%T %P %s"])?);
    put("index", text(root, &["ls-files", "--stage"])?);
    // A killed writer can leave private temporary files, never named ones.
    let status = text(root, &["status", "--porcelain", "-uall"])?;
    let status = status
        .lines()
        .filter(|row| !row.contains(".rgit-checkout-"));
    put("status", status.collect::<Vec<_>>().join("\n"));
    for path in files(root)? {
        let name = path.strip_prefix(root)?.display().to_string();
        if name.starts_with(".git/") || name.contains(".rgit-checkout-") {
            continue;
        }
        let meta = path.symlink_metadata()?;
        let value = if meta.is_symlink() {
            format!("-> {}", fs::read_link(&path)?.display())
        } else {
            format!("{:o} {:?}", meta.mode() & 0o111, fs::read(&path)?)
        };
        out.insert(format!("file {name}"), value);
    }
    Ok(out)
}

fn locks(root: &Path) -> Result<Vec<(PathBuf, u64, Vec<u8>)>> {
    files(&root.join(".git"))?
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "lock"))
        .map(|path| Ok((path.clone(), path.metadata()?.ino(), fs::read(&path)?)))
        .collect()
}

struct Case {
    name: &'static str,
    prepare: fn(&Path) -> Result,
    args: &'static [&'static str],
    /// Ways to finish after the stale locks are gone, tried in order.
    recover: &'static [&'static [&'static str]],
}

fn nothing(_: &Path) -> Result {
    Ok(())
}

fn on_fork(root: &Path) -> Result {
    git(root, &["checkout", "-q", "fork"])?;
    Ok(())
}

fn edited(root: &Path) -> Result {
    write(root, "edit", b"edited\n")?;
    write(root, "fresh/one", b"one\n")?;
    write(root, "fresh/two", b"two\n")?;
    write(root, "large", &vec![b'x'; 300 * 1024])?;
    fs::remove_file(root.join("ours"))?;
    Ok(())
}

fn staged(root: &Path) -> Result {
    edited(root)?;
    git(root, &["add", "-A"])?;
    Ok(())
}

/// Leave the staged changes behind as a patch, and the worktree as it was.
fn as_patch(root: &Path) -> Result {
    git(root, &["add", "-A"])?;
    let patch = git(root, &["diff", "--cached", "--binary", "HEAD"])?.stdout;
    git(root, &["reset", "-q", "--hard"])?;
    git(root, &["clean", "-fdxq"])?;
    Ok(fs::write(root.join(".git/patch"), patch)?)
}

/// Large new directories are built aside, next to files changed in place.
fn bulk_patch(root: &Path) -> Result {
    for i in 0..18 {
        write(root, &format!("bulk/{}/{i}", i % 3), b"bulk\n")?;
        write(root, &format!("dir/fresh/{i}"), b"fresh\n")?;
    }
    write(root, "bulk/tool", b"#!/bin/sh\n")?;
    fs::set_permissions(root.join("bulk/tool"), fs::Permissions::from_mode(0o755))?;
    relink(root, "0/0", "bulk/link")?;
    write(root, "few/one", b"one\n")?;
    write(root, "edit", b"patched\n")?;
    write(root, "ours", b"patched\n")?;
    fs::remove_file(root.join("mode"))?;
    as_patch(root)
}

fn small_patch(root: &Path) -> Result {
    write(root, "dir/sub/edit", b"patched\n")?;
    as_patch(root)
}

const CASES: &[Case] = &[
    Case {
        name: "bulk patch",
        prepare: bulk_patch,
        args: &["apply", ".git/patch"],
        recover: &[&["apply", ".git/patch"]],
    },
    Case {
        name: "small patch",
        prepare: small_patch,
        args: &["apply", ".git/patch"],
        recover: &[&["apply", ".git/patch"]],
    },
    Case {
        name: "checkout",
        prepare: nothing,
        args: &["checkout", "side"],
        recover: &[&["checkout", "side"]],
    },
    Case {
        name: "switch",
        prepare: nothing,
        args: &["switch", "side"],
        recover: &[&["switch", "side"]],
    },
    Case {
        name: "path checkout",
        prepare: nothing,
        args: &["checkout", "side", "--", "edit", "dir", "t.crlf", "link"],
        recover: &[&["checkout", "side", "--", "edit", "dir", "t.crlf", "link"]],
    },
    Case {
        name: "fast-forward",
        prepare: nothing,
        args: &["merge", "--ff-only", "side"],
        recover: &[
            &["merge", "--continue"],
            &["merge", "--abort"],
            &["merge", "--ff-only", "side"],
        ],
    },
    Case {
        name: "true merge",
        prepare: on_fork,
        args: &["merge", "--no-ff", "-m", "joined", "side"],
        recover: &[
            &["merge", "--continue"],
            &["merge", "--abort"],
            &["merge", "--no-ff", "-m", "joined", "side"],
        ],
    },
    Case {
        name: "merge abort",
        prepare: on_fork,
        args: &["merge", "--no-ff", "-m", "joined", "side"],
        recover: &[
            &["merge", "--abort"],
            &["merge", "--no-ff", "-m", "joined", "side"],
        ],
    },
    Case {
        name: "add",
        prepare: edited,
        args: &["add", "-A"],
        recover: &[&["add", "-A"]],
    },
    Case {
        name: "commit",
        prepare: staged,
        args: &["commit", "-m", "next"],
        recover: &[&["commit", "-m", "next"]],
    },
];

fn sweep(case: &Case) -> Result {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().join("base");
    fs::create_dir(&base)?;
    fixture(&base)?;
    (case.prepare)(&base)?;
    let complete = tmp.path().join("complete");
    clone_tree(&base, &complete)?;
    let done = rgit(&complete, case.args, None)?;
    assert!(done.status.success(), "{}: {done:?}", case.name);
    let expected = outcome(&complete)?;
    let old = text(&base, &["rev-parse", "HEAD"])?;

    // Count the cuts first, so a sample is spread over the whole command.
    let mut total = 1;
    let probe = tmp.path().join("probe");
    let survives = |at: usize| -> Result<bool> {
        let _ = fs::remove_dir_all(&probe);
        clone_tree(&base, &probe)?;
        Ok(rgit(&probe, case.args, Some(at))?.status.success())
    };
    while !survives(total)? {
        total *= 2;
    }
    let mut low = total / 2;
    while low + 1 < total {
        let middle = low + (total - low) / 2;
        if survives(middle)? {
            total = middle;
        } else {
            low = middle;
        }
    }
    let cuts = total - 1;
    assert!(cuts >= 4, "{}: only {cuts} cuts", case.name);
    let sample = if std::env::var_os("RGIT_DST_FULL").is_some() {
        cuts
    } else {
        cuts.min(12)
    };
    for step in 0..sample {
        let at = 1 + step * (cuts - 1) / (sample - 1).max(1);
        let context = format!("{} killed before change {at} of {cuts}", case.name);
        let root = tmp.path().join(format!("cut-{at}"));
        clone_tree(&base, &root)?;
        let crashed = rgit(&root, case.args, Some(at))?;
        if crashed.status.success() {
            continue; // A parallel lane needed fewer changes this time.
        }
        assert!(crashed.status.code().is_none(), "{context}: {crashed:?}");

        // C Git must accept the state as it is: every name, the index and
        // its cached trees refer to complete objects.
        git(&root, &["fsck", "--strict", "--no-dangling"])
            .map_err(|error| format!("{context}: {error}"))?;
        let head = text(&root, &["rev-parse", "HEAD"])?;
        if head != old {
            let commit = text(&root, &["log", "-1", "--format=%T %P %s"])?;
            assert_eq!(Some(&commit), expected.get("commit"), "{context}");
        }

        // A dead writer's locks are never broken, only reported.
        let held = locks(&root)?;
        if !held.is_empty() {
            let retry = rgit(&root, case.recover[0], None)?;
            let after = locks(&root)?;
            assert_eq!(held, after, "{context}: a foreign lock changed: {retry:?}");
            for (path, _, _) in held {
                fs::remove_file(path)?;
            }
        }
        let mut attempts = Vec::new();
        for args in case.recover {
            // Finishing twice is harmless only if it is not a new commit.
            if case.name == "commit" && text(&root, &["rev-parse", "HEAD"])? != old {
                break;
            }
            attempts.push(rgit(&root, args, None)?);
        }
        // `switch` keeps no journal, so a partial one looks like local edits
        // and is refused. Discarding them is the user's decision.
        if case.name == "switch" && text(&root, &["rev-parse", "HEAD"])? == old {
            git(&root, &["checkout", "-qf", "side"])?;
        }
        let recovered = outcome(&root)?;
        let wrong: Vec<_> = expected
            .keys()
            .chain(recovered.keys())
            .filter(|&key| expected.get(key) != recovered.get(key))
            .map(|key| (key, expected.get(key), recovered.get(key)))
            .collect();
        assert!(wrong.is_empty(), "{context}: {wrong:#?}\n{attempts:?}");
        git(&root, &["fsck", "--strict", "--no-dangling"])
            .map_err(|error| format!("{context}, recovered: {error}"))?;
        fs::remove_dir_all(&root)?;
    }
    Ok(())
}

macro_rules! sweeps {
    ($($test:ident: $name:literal,)*) => {$(
        #[test]
        fn $test() -> Result {
            let case = CASES.iter().find(|case| case.name == $name).ok_or("case")?;
            sweep(case)
        }
    )*};
}

sweeps! {
    bulk_patch_recovers_from_every_cut: "bulk patch",
    small_patch_recovers_from_every_cut: "small patch",
    checkout_recovers_from_every_cut: "checkout",
    switch_recovers_from_every_cut: "switch",
    path_checkout_recovers_from_every_cut: "path checkout",
    fast_forward_recovers_from_every_cut: "fast-forward",
    true_merge_continues_from_every_cut: "true merge",
    true_merge_aborts_from_every_cut: "merge abort",
    add_recovers_from_every_cut: "add",
    commit_recovers_from_every_cut: "commit",
}
