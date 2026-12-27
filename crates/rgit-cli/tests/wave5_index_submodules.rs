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
