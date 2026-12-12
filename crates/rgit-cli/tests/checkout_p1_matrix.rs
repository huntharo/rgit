//! PWR-662. Independent fixtures derived from the clean-room t2xxx catalog.
//! C Git constructs both repositories and inspects each transition.
use crate::{
    checkout_index_refs_geometric::{native, stream},
    support::{Result, git, git_command},
};
use std::{fs, path::Path, process::Command};

struct Repo<'a> {
    root: &'a Path,
    command: fn(&Path) -> Command,
    observations: Vec<Vec<u8>>,
}

impl Repo<'_> {
    fn write(&self, name: &str, data: &str) -> Result {
        fs::write(self.root.join(name), data)?;
        Ok(())
    }
    fn setup(&self, args: &[&str]) -> Result {
        git(self.root, args)?;
        Ok(())
    }
    fn commit(&self, subject: &str) -> Result {
        self.setup(&["add", "-A"])?;
        self.setup(&["commit", "-qm", subject])
    }
    fn observe(&mut self, args: &[&str]) -> Result {
        self.observations.push(git(self.root, args)?.stdout);
        Ok(())
    }
    fn file(&mut self, name: &str) -> Result {
        self.observations.push(fs::read(self.root.join(name))?);
        Ok(())
    }
    fn run(&mut self, args: &[&str], ok: bool) -> Result {
        self.run_in(self.root, args, ok)
    }
    fn run_in(&mut self, cwd: &Path, args: &[&str], ok: bool) -> Result {
        let output = (self.command)(cwd).args(args).output()?;
        assert_eq!(
            output.status.success(),
            ok,
            "{args:?} in {:?}: {output:?}",
            self.root
        );
        // Include symbolic/detached/unborn HEAD and the index even on refusal.
        self.observe(&["status", "--porcelain=v2", "--branch", "-z"])?;
        self.observe(&["ls-files", "--stage", "--resolve-undo", "-z"])?;
        self.observe(&[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(upstream)",
            "refs/heads",
        ])?;
        Ok(())
    }
    fn remote(&self, name: &str, rev: &str) -> Result {
        self.setup(&["remote", "add", name, "."])?;
        self.setup(&["update-ref", &format!("refs/remotes/{name}/topic"), rev])
    }
    fn conflict(&self) -> Result {
        self.setup(&["switch", "-q", "side"])?;
        self.write("file", "other\n")?;
        self.commit("other")?;
        let out = git_command(self.root).args(["merge", "main"]).output()?;
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        Ok(())
    }
}

fn compare(scenario: impl Fn(&mut Repo<'_>) -> Result) -> Result {
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let dir = tempfile::tempdir()?;
        let exercise = |name: &str, command: fn(&Path) -> Command| -> Result<Vec<Vec<u8>>> {
            let root = dir.path().join(name).join("repo");
            fs::create_dir_all(&root)?;
            let mut r = Repo {
                root: &root,
                command,
                observations: Vec::new(),
            };
            r.setup(&[
                "init",
                "-qb",
                "main",
                "--object-format",
                hash,
                "--ref-format",
                refs,
            ])?;
            r.setup(&["config", "core.autocrlf", "false"])?;
            r.write("file", "base\n")?;
            r.commit("base")?;
            r.setup(&["branch", "side"])?;
            r.write("file", "tip\n")?;
            r.commit("tip")?;
            scenario(&mut r)?;
            Ok(r.observations)
        };
        let expected = exercise("oracle", git_command)?;
        let actual = exercise("native", native)?;
        assert!(!expected.is_empty());
        assert_eq!(actual.len(), expected.len());
        for (i, (left, right)) in expected.iter().zip(actual).enumerate() {
            assert_eq!(
                *left,
                right,
                "{hash}/{refs} observation {i}: Git {:?}, rgit {:?}",
                String::from_utf8_lossy(left),
                String::from_utf8_lossy(&right)
            );
        }
    }
    Ok(())
}

// upstream=t2000
#[test]
fn checkout_index_directory_collision() -> Result {
    compare(|r| {
        fs::remove_file(r.root.join("file"))?;
        fs::create_dir(r.root.join("file"))?;
        r.run(&["checkout-index", "-a"], false)?;
        assert!(r.root.join("file").is_dir());
        r.run(&["checkout-index", "-af"], true)?;
        r.file("file")
    })
}

// upstream=t2006
#[test]
fn checkout_index_stdin_and_temp() -> Result {
    compare(|r| {
        r.write("file", "local")?;
        let out = stream(
            (r.command)(r.root),
            &["checkout-index", "--stdin", "-z", "--temp"],
            b"file\0",
        )?;
        assert!(out.status.success(), "{out:?}");
        let name = std::str::from_utf8(&out.stdout)?
            .strip_suffix("\tfile\0")
            .ok_or("invalid checkout-index temporary record")?;
        r.file(name)?;
        fs::remove_file(r.root.join(name))?;
        r.file("file")?;
        r.run(&["checkout-index", "--", "unknown"], false)?;
        r.run(&["checkout-index", "-f", "--", "file"], true)?;
        r.file("file")
    })
}

// upstream=t2007
#[cfg(unix)]
#[test]
fn symlink_and_directory_exchange() -> Result {
    compare(|r| {
        fs::create_dir(r.root.join("tree"))?;
        r.write("tree/leaf", "inside")?;
        r.commit("directory")?;
        r.setup(&["branch", "directory"])?;
        r.setup(&["rm", "-qr", "tree"])?;
        std::os::unix::fs::symlink("file", r.root.join("tree"))?;
        r.commit("link")?;
        r.run(&["checkout", "directory"], true)?;
        r.file("tree/leaf")?;
        r.run(&["checkout", "-f", "main"], true)?;
        assert_eq!(fs::read_link(r.root.join("tree"))?, Path::new("file"));
        r.file("file")
    })
}

// upstream=t2008
#[test]
fn checkout_subdirectory_relative_paths() -> Result {
    compare(|r| {
        fs::create_dir(r.root.join("sub"))?;
        r.write("sub/file", "nested")?;
        r.commit("nested")?;
        r.write("file", "changed")?;
        r.write("sub/file", "local")?;
        r.run(&["-C", "sub", "checkout", "side", "--", "../file"], true)?;
        r.file("file")?;
        r.file("sub/file")?;
        r.run(&["-C", "sub", "checkout", "HEAD", "--", "file"], true)?;
        r.run(
            &["-C", "sub", "checkout", "HEAD", "--", "../../file"],
            false,
        )?;
        r.file("sub/file")
    })
}

// upstream=t2010
#[test]
fn branch_precedes_path_unless_separated() -> Result {
    compare(|r| {
        r.write("side", "tracked")?;
        r.commit("ambiguous")?;
        r.run(&["checkout", "side", "file"], false)?;
        r.write("side", "dirty")?;
        r.run(&["checkout", "--", "side"], true)?;
        r.file("side")?;
        r.write("file", "dirty")?;
        r.run(&["checkout", "file"], true)?;
        r.file("file")?;
        r.run(&["checkout", "side"], true)?;
        assert!(!r.root.join("side").exists());
        r.run(&["checkout", "main", "--", "side"], true)?;
        r.file("side")
    })
}

// upstream=t2011
#[test]
fn bad_start_and_missing_head_recovery() -> Result {
    compare(|r| {
        r.setup(&["pack-refs", "--all", "--prune"])?;
        r.run(&["checkout", "-b", "new", "nonexistent"], false)?;
        // An otherwise well-formed detached HEAD names a missing object.
        let width = git(r.root, &["rev-parse", "HEAD"])?.stdout.len() - 1;
        r.setup(&["update-ref", "--no-deref", "HEAD", "HEAD"])?;
        if git(r.root, &["rev-parse", "--show-ref-format"])?.stdout == b"files\n" {
            r.write(".git/HEAD", &format!("{}\n", "1".repeat(width)))?;
        }
        r.run(&["checkout", "main", "--"], true)?;
        r.file("file")
    })
}

// upstream=t2012
#[test]
fn checkout_last_branch_and_detached_commit() -> Result {
    compare(|r| {
        r.run(&["checkout", "side"], true)?;
        r.run(&["checkout", "-"], true)?;
        r.run(&["checkout", "--detach", "side"], true)?;
        r.run(&["checkout", "@{-1}"], true)?;
        r.run(&["checkout", "-"], true)?;
        r.file("file")
    })
}

// upstream=t2017
#[test]
fn orphan_projects_start_without_creating_ref() -> Result {
    compare(|r| {
        r.run(&["checkout", "--orphan", "side"], false)?;
        r.run(&["checkout", "--orphan", "fresh", "side"], true)?;
        r.file("file")?;
        r.commit("root")?;
        r.observe(&["rev-list", "--parents", "HEAD"])
    })
}

// upstream=t2018
#[test]
fn reset_branch_only_after_successful_projection() -> Result {
    compare(|r| {
        r.setup(&["branch", "topic", "main"])?;
        r.write("file", "dirty")?;
        r.run(&["checkout", "-B", "topic", "side"], false)?;
        r.file("file")?;
        r.run(&["checkout", "-f", "-B", "topic", "side"], true)?;
        r.file("file")
    })
}

// upstream=t2020
#[test]
fn head_stays_attached_until_detach() -> Result {
    compare(|r| {
        r.run(&["checkout", "HEAD"], true)?;
        r.run(&["checkout", "--detach"], true)?;
        r.run(&["checkout", "side"], true)?;
        r.run(&["checkout", "--detach", "main"], true)?;
        r.file("file")
    })
}

// upstream=t2022
#[test]
fn path_checkout_uses_index_then_tree() -> Result {
    compare(|r| {
        r.write("file", "stage")?;
        r.setup(&["add", "file"])?;
        r.write("file", "work")?;
        r.run(&["checkout", "--", "file"], true)?;
        r.file("file")?;
        r.run(&["checkout", "side", "file"], true)?;
        r.file("file")
    })
}

// upstream=t2023
#[test]
fn merge_recreates_selected_conflict() -> Result {
    compare(|r| {
        r.conflict()?;
        r.run(&["checkout", "--ours", "--", "file"], true)?;
        r.file("file")?;
        r.run(&["checkout", "-m", "--", "file"], true)?;
        r.file("file")
    })
}

// upstream=t2024
#[test]
fn guess_respects_config_and_default_remote() -> Result {
    compare(|r| {
        r.remote("one", "side")?;
        r.write("topic", "untracked")?;
        r.run(&["checkout", "topic"], false)?;
        r.file("topic")?;
        fs::remove_file(r.root.join("topic"))?;
        r.run(&["checkout", "--no-guess", "topic"], false)?;
        r.setup(&["config", "checkout.guess", "false"])?;
        r.run(&["checkout", "topic"], false)?;
        r.remote("two", "main")?;
        r.run(&["checkout", "--guess", "topic"], false)?;
        r.setup(&["config", "checkout.defaultRemote", "one"])?;
        r.run(&["checkout", "--guess", "topic"], true)?;
        r.file("file")
    })
}

// upstream=t2025
#[test]
fn no_overlay_removes_only_selected_tracked_paths() -> Result {
    compare(|r| {
        fs::create_dir(r.root.join("sub"))?;
        r.write("sub/extra", "staged")?;
        r.write("outside", "preserved")?;
        r.setup(&["add", "."])?;
        r.write("sub/local", "untracked")?;
        r.run(&["checkout", "--overlay", "side", "--", "."], true)?;
        r.file("sub/extra")?;
        r.run(&["checkout", "--no-overlay", "side", "--", "sub"], true)?;
        assert!(!r.root.join("sub/extra").exists());
        r.file("outside")?;
        r.file("sub/local")
    })
}

// upstream=t2027
#[test]
fn explicit_tracking_local_and_remote() -> Result {
    compare(|r| {
        r.remote("origin", "side")?;
        r.run(&["checkout", "--track", "-b", "local", "main"], true)?;
        r.run(&["checkout", "-t", "origin/topic"], true)?;
        r.file("file")?;
        r.run(
            &["switch", "--track", "-c", "another", "origin/topic"],
            true,
        )?;
        r.observe(&["config", "--get-regexp", "^branch[.]"])
    })
}

// upstream=t2030
#[test]
fn resolved_path_consumes_undo_and_restores_stages() -> Result {
    compare(|r| {
        r.conflict()?;
        r.write("file", "resolved")?;
        r.setup(&["add", "file"])?;
        r.observe(&["ls-files", "--resolve-undo"])?;
        r.run(&["checkout", "--conflict=diff3", "--", "file"], true)?;
        r.file("file")
    })
}

// upstream=t2060
#[test]
fn switch_requires_branch_and_supports_force_create() -> Result {
    compare(|r| {
        r.run(&["switch", "HEAD~1"], false)?;
        r.run(&["switch", "-d", "HEAD~1"], true)?;
        r.run(&["switch", "-c", "main"], false)?;
        r.run(&["switch", "-C", "main"], true)?;
        r.write("file", "dirty")?;
        r.run(&["switch", "--discard-changes", "--orphan", "empty"], true)?;
        assert!(!r.root.join("file").exists());
        Ok(())
    })
}

// upstream=t2500
#[test]
fn merge_never_overwrites_untracked_file() -> Result {
    compare(|r| {
        r.write("incoming", "tracked")?;
        r.commit("incoming")?;
        r.setup(&["checkout", "-q", "side"])?;
        r.write("file", "local edit")?;
        r.write("incoming", "private")?;
        r.run(&["checkout", "-m", "main"], false)?;
        r.file("file")?;
        r.file("incoming")
    })
}

// upstream=t2501
#[test]
fn switching_preserves_emptied_current_directory() -> Result {
    compare(|r| {
        fs::create_dir(r.root.join("sub"))?;
        r.write("sub/only", "content")?;
        r.commit("sub")?;
        r.run_in(&r.root.join("sub"), &["checkout", "side"], true)?;
        assert!(r.root.join("sub").is_dir());
        assert!(fs::read_dir(r.root.join("sub"))?.next().is_none());
        r.run_in(&r.root.join("sub"), &["switch", "main"], true)?;
        r.file("sub/only")
    })
}

// upstream=t2023
#[test]
fn branch_merge_conflicts_leave_three_stages() -> Result {
    compare(|r| {
        r.write("file", "local\n")?;
        r.run(&["checkout", "-m", "side"], true)?;
        r.file("file")?;
        r.observe(&["ls-files", "-u"])?;
        r.setup(&["fsck", "--strict"])
    })
}

// upstream=t2060
#[test]
fn switch_merge_keeps_nonoverlapping_edits_unstaged() -> Result {
    compare(|r| {
        r.write("file", "a\nb\nc\nd\ne\n")?;
        r.commit("shared")?;
        r.setup(&["branch", "shared"])?;
        r.write("file", "A\nb\nc\nd\ne\n")?;
        r.commit("first line")?;
        r.write("file", "A\nb\nc\nd\nE\n")?;
        r.run(&["switch", "--merge", "shared"], true)?;
        r.file("file")?;
        r.observe(&["diff", "--cached"])
    })
}

// upstream=t2023
#[test]
fn interrupted_branch_merge_replays_local_and_merged_images() -> Result {
    for cut in [
        "checkout.journal-published",
        "checkout.after-leaf",
        "switch.after-index",
    ] {
        compare(|r| {
            r.write("file", "local\n")?;
            if r.root.ends_with("native/repo") {
                let failed = native(r.root)
                    .env("RGIT_FAILPOINT", format!("{cut}:error"))
                    .args(["checkout", "-m", "side"])
                    .output()?;
                assert_eq!(failed.status.code(), Some(128), "{cut}: {failed:?}");
            }
            r.run(&["checkout", "-m", "side"], true)?;
            assert!(!r.root.join(".git/checkout-projection.rgit").exists());
            r.file("file")?;
            r.setup(&["fsck", "--strict"])
        })?;
    }
    Ok(())
}

// upstream=t2027
#[test]
fn inherited_and_disabled_tracking() -> Result {
    compare(|r| {
        r.remote("origin", "side")?;
        r.run(&["checkout", "-b", "auto", "origin/topic"], true)?;
        r.run(&["switch", "--track=inherit", "-c", "child", "auto"], true)?;
        r.run(
            &[
                "checkout",
                "--no-track",
                "-b",
                "independent",
                "origin/topic",
            ],
            true,
        )?;
        r.setup(&["config", "branch.autoSetupMerge", "inherit"])?;
        r.run(&["checkout", "-b", "grandchild", "child"], true)?;
        r.run(
            &["checkout", "--track=direct", "-b", "direct", "auto"],
            true,
        )?;
        r.observe(&["config", "--get-regexp", "^branch[.].*[.](remote|merge)$"])
    })
}

// upstream=t2060
#[test]
fn switch_shared_branch_requires_explicit_override() -> Result {
    compare(|r| {
        r.setup(&["worktree", "add", "-q", "../linked", "side"])?;
        r.run(&["switch", "side"], false)?;
        r.run(&["switch", "--ignore-other-worktrees", "side"], true)?;
        r.file("file")?;
        r.file("../linked/file")
    })
}

// upstream=t2025
#[test]
fn no_overlay_missing_stage_removes_only_worktree_copy() -> Result {
    compare(|r| {
        r.setup(&["checkout", "-q", "side"])?;
        r.setup(&["rm", "-q", "file"])?;
        r.commit("delete")?;
        let out = git_command(r.root).args(["merge", "main"]).output()?;
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        r.run(&["checkout", "--no-overlay", "--ours", "--", "file"], true)?;
        assert!(!r.root.join("file").exists());
        r.run(&["checkout", "--theirs", "--", "file"], true)?;
        r.file("file")
    })
}
