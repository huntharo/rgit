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
