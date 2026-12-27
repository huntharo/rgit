//! Independent C Git comparisons for special index rows and gitlinks.
use crate::support::{Result, fixture, git, git_command, in_process, rgit};
use std::fs;
use std::{path::Path, process::Command};

const FORMATS: [&str; 2] = ["sha1", "sha256"];

#[test]
fn write_tree_dot_reports_a_missing_prefix_without_relaxing_path_checks() -> Result {
    for format in FORMATS {
        let dir = fixture(format)?;
        let root = dir.path();
        fs::create_dir(root.join("sub"))?;
        fs::write(root.join("sub/file"), b"nested")?;
        git(root, &["add", "sub"])?;
        for arg in ["--prefix=.", "--prefix=./", "--prefix=sub", "--prefix=sub/"] {
            let args = ["write-tree", arg];
            let expected = git_command(root).args(args).output()?;
            let actual = rgit(root, &args)?;
            assert_eq!(actual.status.code(), expected.status.code(), "{arg}");
            assert_eq!(actual.stdout, expected.stdout, "{arg}");
            assert_eq!(actual.stderr, expected.stderr, "{arg}");
        }
        for arg in ["--prefix=..", "--prefix=sub/../sub", "--prefix=.git"] {
            let out = rgit(root, &["write-tree", arg])?;
            assert_eq!(out.status.code(), Some(128));
            assert!(String::from_utf8_lossy(&out.stderr).contains("unsafe repository path"));
        }
    }
    Ok(())
}

fn command(root: &Path, ours: bool) -> Command {
    let git = git_command(root);
    let mut cmd = if ours {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root);
        for (key, value) in git.get_envs() {
            match value {
                Some(value) => cmd.env(key, value),
                None => cmd.env_remove(key),
            };
        }
        cmd
    } else {
        git
    };
    cmd.env("LC_ALL", "C")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_ALLOW_PROTOCOL")
        .env_remove("GIT_PROTOCOL_FROM_USER");
    cmd
}

// Compare modes, IDs, stages, names and all persisted flag bits. The stat
// cache contains inode numbers and timestamps specific to each fixture.
fn index(root: &Path) -> Result<(Vec<u8>, Vec<String>)> {
    let rows = git(root, &["ls-files", "-svz"])?.stdout;
    let details = git(root, &["ls-files", "--debug"])?.stdout;
    let flags = String::from_utf8(details)?
        .lines()
        .filter_map(|line| line.split_once("flags: ").map(|(_, bits)| bits.to_owned()))
        .collect();
    Ok((rows, flags))
}

fn step(expected: &Path, actual: &Path, args: &[&str]) -> Result {
    let reference = command(expected, false).args(args).output()?;
    assert!(reference.status.success(), "git {args:?}: {reference:?}");
    let output = in_process(command(actual, true).args(args), &[])?;
    assert_eq!(
        output.status.code(),
        reference.status.code(),
        "{args:?}: {output:?}"
    );
    assert_eq!(index(actual)?, index(expected)?, "{args:?}");
    let head = ["rev-parse", "HEAD", "HEAD^{tree}"];
    assert_eq!(
        git(actual, &head)?.stdout,
        git(expected, &head)?.stdout,
        "{args:?}"
    );
    Ok(())
}

#[test]
fn special_rows_survive_staging_renames_removals_and_branch_creation() -> Result {
    for format in FORMATS {
        let (left, right) = (fixture(format)?, fixture(format)?);
        let (expected, actual) = (left.path(), right.path());
        for root in [expected, actual] {
            fs::create_dir_all(root.join("pending/deep"))?;
            for path in ["a", "b", "c", "skip", "pending/deep/ita"] {
                fs::write(root.join(path), path)?;
            }
            git(root, &["add", "a", "b", "c", "skip"])?;
            git(root, &["commit", "-qm", "base"])?;
        }
        for args in [
            &["add", "-N", "pending/deep/ita"][..],
            &["commit", "--allow-empty", "-m", "empty"],
            &["update-index", "--assume-unchanged", "a"],
            &["update-index", "--skip-worktree", "skip"],
            &["mv", "b", "b2"],
            &["rm", "--cached", "b2"],
            &["rm", "c"],
            &["checkout", "-b", "br2"],
            &["switch", "-c", "br3"],
            &["commit", "-m", "remove paths"],
            &["mv", "pending", "renamed"],
            &["mv", "a", "assumed"],
            &["mv", "skip", "skipped"],
            &["commit", "-m", "rename"],
            &["rm", "--cached", "renamed/deep/ita"],
        ] {
            step(expected, actual, args)?;
        }
        assert_eq!(
            fs::read(actual.join("renamed/deep/ita"))?,
            b"pending/deep/ita"
        );
        assert_eq!(fs::read(actual.join("b2"))?, b"b");
        assert!(!actual.join("c").exists());
        assert_eq!(git(actual, &["branch", "--show-current"])?.stdout, b"br3\n");
        git(actual, &["fsck", "--strict"])?;
    }
    Ok(())
}

fn remotes(root: &Path) -> Result<[String; 2]> {
    let path = dunce::canonicalize(root)?;
    let raw = path.to_str().ok_or("UTF-8 fixture path")?;
    let native = if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw.to_owned()
    };
    let url = if cfg!(windows) {
        format!("file:///{native}")
    } else {
        format!("file://{native}")
    };
    Ok([native, url])
}

#[test]
fn file_policy_and_gitlink_lifecycle_match_git() -> Result {
    for format in FORMATS {
        let child = tempfile::tempdir()?;
        git(
            child.path(),
            &["init", "-qb", "main", "--object-format", format],
        )?;
        fs::write(child.path().join("child"), b"external")?;
        git(child.path(), &["add", "child"])?;
        git(child.path(), &["commit", "-qm", "external"])?;
        let pin = git(child.path(), &["rev-parse", "HEAD"])?.stdout;
        for remote in remotes(child.path())? {
            let (left, right) = (fixture(format)?, fixture(format)?);
            let (expected, actual) = (left.path(), right.path());
            let add = ["submodule", "add", &remote, "deps/sub"];
            let before = fs::read(actual.join(".git/index"))?;
            for local in [false, true] {
                if local {
                    for root in [expected, actual] {
                        git(root, &["config", "protocol.file.allow", "always"])?;
                    }
                }
                let reference = command(expected, false).args(add).output()?;
                let output = command(actual, true).args(add).output()?;
                assert_eq!(reference.status.code(), Some(128), "{reference:?}");
                assert_eq!(output.status.code(), reference.status.code(), "{output:?}");
                assert!(
                    String::from_utf8_lossy(&output.stderr)
                        .contains("transport 'file' not allowed"),
                    "{output:?}"
                );
                assert_eq!(fs::read(actual.join(".git/index"))?, before);
                for path in ["deps", ".git/modules", ".gitmodules", ".git/index.lock"] {
                    assert!(!actual.join(path).exists(), "{path}");
                }
            }
            for (root, ours) in [(expected, false), (actual, true)] {
                let output = command(root, ours)
                    .args(["-c", "protocol.file.allow=always"])
                    .args(add)
                    .output()?;
                assert!(output.status.success(), "{remote}: {output:?}");
            }
            assert_eq!(index(actual)?, index(expected)?);
            assert_eq!(
                fs::read(actual.join(".gitmodules"))?,
                fs::read(expected.join(".gitmodules"))?
            );
            step(expected, actual, &["commit", "-m", "add sub"])?;
            assert_eq!(git(actual, &["rev-parse", "HEAD:deps/sub"])?.stdout, pin);
            assert!(
                !git_command(actual)
                    .args(["cat-file", "-e", "HEAD:deps/sub"])
                    .status()?
                    .success()
            );
            for args in [
                &["submodule", "status"][..],
                &["ls-tree", "-r", "HEAD"],
                &["fsck", "--strict"],
            ] {
                let reference = git(expected, args)?;
                let output = rgit(actual, args)?;
                assert!(output.status.success(), "{args:?}: {output:?}");
                assert_eq!(output.stdout, reference.stdout, "{args:?}");
            }
            git(actual, &["fsck", "--strict"])?;
            git(&actual.join("deps/sub"), &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn file_grant_from_command_environment_respects_protocol_list_and_resumes() -> Result {
    for format in FORMATS {
        let child = fixture(format)?;
        let dir = fixture(format)?;
        let root = dir.path();
        let [_, url] = remotes(child.path())?;
        let add = || {
            let mut cmd = command(root, true);
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
                .env("GIT_CONFIG_VALUE_0", "always")
                .args(["submodule", "add", &url, "deps/sub"]);
            cmd
        };
        let index = fs::read(root.join(".git/index"))?;
        let denied = add().env("GIT_ALLOW_PROTOCOL", "https:ssh").output()?;
        assert_eq!(denied.status.code(), Some(128));
        assert!(!root.join("deps").exists());
        #[cfg(debug_assertions)]
        {
            let failed = add()
                .env("RGIT_FAILPOINT", "submodule.add-before-index:error")
                .output()?;
            assert_eq!(failed.status.code(), Some(128), "{failed:?}");
            assert!(root.join(".gitmodules").exists());
            assert!(!root.join(".git/index.lock").exists());
        }
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        let output = add().output()?;
        assert!(output.status.success(), "{output:?}");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

// Each replay alternates the hash and varies the order of independent
// index operations, the flag on the moved path and the read queries.
#[test]
fn seeded_index_to_history_replay() -> Result {
    use crate::w50_read_hotspot_audit::{SplitMix64, runs};
    for seed in 0..runs(2)? {
        let hash = FORMATS[(seed % 2) as usize];
        let mut rng = SplitMix64(seed ^ 0x1037_1042);
        let (left, right) = (fixture(hash)?, fixture(hash)?);
        let (a, b) = (left.path(), right.path());
        let child = fixture(hash)?;
        let remote = &remotes(child.path())?[1];
        let pending = format!("new{}/pending", rng.below(9));
        let quiet = if rng.chance(50) { "-q" } else { "--quiet" };
        let selected = ["assume", "skip", &pending, "ordinary"][rng.below(4)];
        let destination = format!("moved{}", rng.below(10));
        let module = format!("deps/m{}", rng.below(5));
        eprintln!("seed={seed} {hash} mv {selected} {destination}");
        for root in [a, b] {
            fs::create_dir(root.join(&pending).parent().ok_or("parent")?)?;
            for name in ["assume", "skip", "ordinary", "remove", "text", &pending] {
                fs::write(root.join(name), format!("{name} {seed}\n"))?;
            }
            git(
                root,
                &["add", "assume", "skip", "ordinary", "remove", "text"],
            )?;
            git(root, &["commit", "-qm", "tracked"])?;
            git(root, &["branch", "base"])?;
            git(root, &["tag", "start"])?;
        }
        let mut ops = [
            &["add", "-N", &pending][..],
            &["update-index", "--assume-unchanged", "assume"],
            &["update-index", "--skip-worktree", "skip"],
        ];
        for i in (1..ops.len()).rev() {
            ops.swap(i, rng.below(i + 1));
        }
        for args in ops {
            step(a, b, args)?;
        }
        let remove = if rng.chance(50) {
            &["rm", "--cached", "remove"][..]
        } else {
            &["rm", "remove"]
        };
        let mut edits = [&["mv", selected, &destination][..], remove];
        if rng.chance(50) {
            edits.reverse();
        }
        for args in edits {
            step(a, b, args)?;
        }
        step(a, b, &["checkout", quiet, "-b", "topic"])?;
        step(a, b, &["switch", "-c", "next"])?;
        step(a, b, &["commit", "-m", "stage"])?;
        for root in [a, b] {
            fs::write(root.join("text"), format!("changed {seed}\n"))?;
        }
        step(a, b, &["add", "text"])?;
        step(
            a,
            b,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                remote,
                &module,
            ],
        )?;
        step(a, b, &["commit", "-m", "pin"])?;
        for root in [a, b] {
            git(root, &["tag", "tip"])?;
            git(root, &["fsck", "--strict"])?;
            git(&root.join(&module), &["fsck", "--strict"])?;
        }
        if rng.chance(50) {
            git(b, &["repack", "-adq"])?;
            git(b, &["commit-graph", "write", "--reachable"])?;
        }
        let range = ["base..HEAD", "HEAD^..HEAD", "HEAD"][rng.below(3)];
        let filter = [
            "--diff-filter=A",
            "--diff-filter=d",
            "--diff-filter=M*",
            "--diff-filter=R",
        ][rng.below(4)];
        let width = ["--abbrev=0", "--abbrev=5", "--abbrev=12"][rng.below(3)];
        for args in [
            &["write-tree", "--prefix=."][..],
            &["branch", quiet, "--show-current"],
            &["log", "--format=%s", "--name-status", filter, range],
            &["show", "--format=%s", "--name-status", filter, "HEAD"],
            &["diff-tree", "-r", "--name-status", filter, "HEAD"],
            &["blame", width, "HEAD", "--", "text"],
        ] {
            crate::support::same(b, args)?;
        }
        for opt in [
            "--filter=blob:none",
            "--filter=blob:limit=12",
            "--filter=tree:0",
            "--disk-usage",
        ] {
            crate::support::same(b, &["rev-list", "--objects", opt, range])?;
        }
        for cmd in ["branch", "tag"] {
            for flag in ["--contains", "--no-contains", "--merged", "--no-merged"] {
                let target = ["base", "topic", "HEAD"][rng.below(3)];
                crate::support::same(b, &[cmd, flag, target])?;
            }
        }
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn crash_cuts_keep_special_rows_and_gitlinks_recoverable() -> Result {
    use crate::lifecycle_support::crash::crash;
    for hash in FORMATS {
        let dir = fixture(hash)?;
        let root = dir.path();
        let child = fixture(hash)?;
        let [_, url] = remotes(child.path())?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        for file in ["assume", "skip", "ordinary", "pending", "next"] {
            fs::write(root.join(file), file)?;
        }
        git(root, &["add", "assume", "skip", "ordinary"])?;
        git(root, &["commit", "-qm", "before"])?;
        git(root, &["update-index", "--assume-unchanged", "assume"])?;
        git(root, &["update-index", "--skip-worktree", "skip"])?;
        git(root, &["add", "-N", "pending"])?;
        let head = git(root, &["rev-parse", "HEAD"])?.stdout;
        let add = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &url,
            "deps/sub",
        ];
        let before = fs::read(root.join(".git/index"))?;
        for (args, cut) in [
            (&["add", "-N", "next"][..], "add.index-locked"),
            (&["mv", "pending", "moved"], "mv.before-worktree"),
            (&["rm", "ordinary"], "rm.before-worktree"),
            (&["checkout", "-qb", "new"], "switch.before-worktree"),
            (&["switch", "-c", "new"], "switch.before-worktree"),
            (&add, "submodule.add-before-index"),
        ] {
            crash(root, args, cut)?;
            assert_eq!(fs::read(root.join(".git/index"))?, before, "{cut}");
            assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, head, "{cut}");
            assert_eq!(fs::read(root.join("pending"))?, b"pending");
            assert_eq!(fs::read(root.join("ordinary"))?, b"ordinary");
            assert!(!root.join(".git/refs/heads/new").exists());
        }
        let output = command(root, true).args(add).output()?;
        assert!(output.status.success(), "{output:?}");
        let staged = index(root)?;
        let commit = ["commit", "-m", "publish"];
        for cut in ["commit.objects-written", "commit.ref-locked"] {
            crash(root, &commit, cut)?;
            assert_eq!(index(root)?, staged, "{cut}");
            assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, head);
        }
        let output = command(root, true).args(commit).output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(index(root)?, staged);
        assert_eq!(git(root, &["rev-parse", "HEAD^"])?.stdout, head);
        assert_eq!(
            git(root, &["rev-parse", "HEAD:deps/sub"])?.stdout,
            git(child.path(), &["rev-parse", "HEAD"])?.stdout
        );
        assert!(
            git(root, &["ls-tree", "HEAD", "--", "pending"])?
                .stdout
                .is_empty()
        );
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
