//! Deterministic model-based sequences over the supported local-write surface.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;

use std::{collections::BTreeMap, fs, path::Path, process::Command};

use support::{Result, git, git_command};

#[derive(Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn choose(&mut self, length: usize) -> usize {
        (self.next() as usize) % length
    }
}

#[derive(Clone, Copy)]
enum Driver {
    Git,
    Rgit,
}

fn command(driver: Driver, root: &Path) -> Command {
    let mut command = match driver {
        Driver::Git => git_command(root),
        Driver::Rgit => {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
            command.arg("-C").arg(root);
            command
        }
    };
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_AUTHOR_NAME", "Audit")
        .env("GIT_AUTHOR_EMAIL", "audit@example.invalid")
        .env("GIT_COMMITTER_NAME", "Audit")
        .env("GIT_COMMITTER_EMAIL", "audit@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-02T03:04:05Z")
        .env("GIT_COMMITTER_DATE", "2026-01-02T03:04:05Z");
    command
}

fn run(driver: Driver, root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = command(driver, root).args(args).output()?;
    assert!(
        output.status.success(),
        "{} {args:?}: {}",
        match driver {
            Driver::Git => "git",
            Driver::Rgit => "rgit",
        },
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn write_pair(oracle: &Path, actual: &Path, path: &str, bytes: &[u8]) -> Result {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(oracle.join(parent))?;
        fs::create_dir_all(actual.join(parent))?;
    }
    fs::write(oracle.join(path), bytes)?;
    fs::write(actual.join(path), bytes)?;
    Ok(())
}

fn assert_state(
    oracle: &Path,
    actual: &Path,
    model: &BTreeMap<&'static str, Vec<u8>>,
    seed: u64,
    step: usize,
) -> Result {
    for args in [
        &["rev-parse", "HEAD"][..],
        &["ls-files", "--stage", "-z"],
        &["status", "--porcelain", "-z", "--no-renames"],
    ] {
        assert_eq!(
            git(oracle, args)?.stdout,
            git(actual, args)?.stdout,
            "seed={seed:#x}, step={step}, C Git view {args:?}"
        );
    }
    for args in [
        &["rev-parse", "--verify", "HEAD"][..],
        &["ls-files", "--stage", "-z"],
        &["status", "--porcelain", "-z", "--no-renames"],
    ] {
        assert_eq!(
            git(actual, args)?.stdout,
            run(Driver::Rgit, actual, args)?,
            "seed={seed:#x}, step={step}, rgit view {args:?}"
        );
    }
    for (path, expected) in model {
        assert_eq!(
            fs::read(actual.join(path))?,
            *expected,
            "seed={seed:#x}, step={step}, path={path}"
        );
    }
    git(actual, &["fsck", "--strict"])?;
    Ok(())
}

fn initialize(root: &Path, hash: &str, model: &BTreeMap<&str, Vec<u8>>) -> Result {
    git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    fs::create_dir(root.join("dir"))?;
    for (path, bytes) in model {
        fs::write(root.join(path), bytes)?;
    }
    git(root, &["add", "."])?;
    command(Driver::Git, root)
        .args(["commit", "-q", "-m", "model root"])
        .status()?
        .success()
        .then_some(())
        .ok_or("initial commit failed")?;
    Ok(())
}

fn scenario(hash: &str, seed: u64) -> Result {
    let oracle = tempfile::tempdir()?;
    let actual = tempfile::tempdir()?;
    let mut model = BTreeMap::from([
        ("a", b"initial a\n".to_vec()),
        ("b", b"initial b\n".to_vec()),
        ("dir/c", b"initial c\n".to_vec()),
    ]);
    initialize(oracle.path(), hash, &model)?;
    initialize(actual.path(), hash, &model)?;
    assert_state(oracle.path(), actual.path(), &model, seed, 0)?;

    let paths = ["a", "b", "dir/c"];
    let mut random = SplitMix64(seed);
    let rotation = random.choose(8);
    for step in 1..=8 {
        let path = paths[random.choose(paths.len())];
        let value = format!(
            "seed {seed:016x} step {step} value {:016x}\n",
            random.next()
        )
        .into_bytes();
        match (rotation + step - 1) % 8 {
            0 => {
                write_pair(oracle.path(), actual.path(), path, &value)?;
                for (driver, root) in [(Driver::Git, oracle.path()), (Driver::Rgit, actual.path())]
                {
                    run(driver, root, &["add", path])?;
                    run(driver, root, &["commit", "-q", "-m", "model commit"])?;
                }
                model.insert(path, value);
            }
            1 => {
                write_pair(oracle.path(), actual.path(), path, &value)?;
                for (driver, root) in [(Driver::Git, oracle.path()), (Driver::Rgit, actual.path())]
                {
                    run(driver, root, &["add", path])?;
                    run(
                        driver,
                        root,
                        &["commit", "-q", "--amend", "-m", "model amend"],
                    )?;
                }
                model.insert(path, value);
            }
            2 => {
                write_pair(oracle.path(), actual.path(), path, &value)?;
                for (driver, root) in [(Driver::Git, oracle.path()), (Driver::Rgit, actual.path())]
                {
                    run(driver, root, &["restore", "--worktree", path])?;
                }
            }
            3 => {
                write_pair(oracle.path(), actual.path(), path, &value)?;
                for (driver, root) in [(Driver::Git, oracle.path()), (Driver::Rgit, actual.path())]
                {
                    run(driver, root, &["add", path])?;
                    run(driver, root, &["restore", "--staged", path])?;
                    run(driver, root, &["restore", "--worktree", path])?;
                }
            }
            4 => {
                for (driver, root) in [(Driver::Git, oracle.path()), (Driver::Rgit, actual.path())]
                {
                    run(driver, root, &["rm", path])?;
                }
                write_pair(oracle.path(), actual.path(), path, &model[path])?;
                for (driver, root) in [(Driver::Git, oracle.path()), (Driver::Rgit, actual.path())]
                {
                    run(driver, root, &["add", path])?;
                }
            }
            5 => {
                let temporary = format!("{path}.audit-move");
                for (driver, root) in [(Driver::Git, oracle.path()), (Driver::Rgit, actual.path())]
                {
                    run(driver, root, &["mv", path, &temporary])?;
                    run(driver, root, &["mv", &temporary, path])?;
                }
            }
            6 => {
                let staged = [value.as_slice(), b"staged\n"].concat();
                let working = [value.as_slice(), b"working\n"].concat();
                write_pair(oracle.path(), actual.path(), path, &staged)?;
                for (driver, root) in [(Driver::Git, oracle.path()), (Driver::Rgit, actual.path())]
                {
                    run(driver, root, &["add", path])?;
                }
                write_pair(oracle.path(), actual.path(), path, &working)?;
                for (driver, root) in [(Driver::Git, oracle.path()), (Driver::Rgit, actual.path())]
                {
                    run(driver, root, &["stash", "push", "-m", "model stash"])?;
                    run(driver, root, &["stash", "pop"])?;
                    run(driver, root, &["restore", "--staged", path])?;
                    run(driver, root, &["restore", "--worktree", path])?;
                }
            }
            _ => {
                write_pair(oracle.path(), actual.path(), path, &value)?;
                for (driver, root) in [(Driver::Git, oracle.path()), (Driver::Rgit, actual.path())]
                {
                    run(driver, root, &["add", path])?;
                    run(driver, root, &["reset", "--hard", "HEAD"])?;
                }
            }
        }
        assert_state(oracle.path(), actual.path(), &model, seed, step)?;
    }
    Ok(())
}

#[test]
fn seeded_local_write_sequences_match_model_and_c_git() -> Result {
    let count = std::env::var("RGIT_AUDIT_SEEDS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1);
    let mut seeds = SplitMix64(0x3560_0000_0000_0001);
    for index in 0..count {
        let hash = if index.is_multiple_of(2) {
            "sha1"
        } else {
            "sha256"
        };
        scenario(hash, seeds.next())?;
    }
    Ok(())
}

#[test]
fn conflicting_stash_pop_retains_the_saved_entry() -> Result {
    let root = tempfile::tempdir()?;
    let root = root.path();
    let model = BTreeMap::from([("a", b"base\n".to_vec())]);
    initialize(root, "sha1", &model)?;
    fs::write(root.join("a"), b"saved\n")?;
    run(Driver::Rgit, root, &["stash", "push", "-m", "saved work"])?;
    fs::write(root.join("a"), b"conflicting\n")?;
    let output = command(Driver::Rgit, root)
        .args(["stash", "pop"])
        .output()?;
    assert!(
        !output.status.success(),
        "stash pop unexpectedly overwrote work"
    );
    assert_eq!(fs::read(root.join("a"))?, b"conflicting\n");
    let list = run(Driver::Rgit, root, &["stash", "list"])?;
    assert_eq!(
        list.split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .count(),
        1
    );
    git(root, &["fsck", "--strict"])?;
    Ok(())
}
