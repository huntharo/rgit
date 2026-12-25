//! Model-based hunt over the index stat data that writers publish (PWR-918).
//!
//! C Git and rgit apply the same random edits and commands to two copies of a
//! repository. After each command both must agree on every ref, index row and
//! file. In addition, `git diff-files`, which only compares stat data, must
//! report exactly the files that really differ after a branch change:
//! a missing name hides an edit and an extra one is a stale row.
//! `RGIT_MBT_RUNS` widens the search and `RGIT_MBT_SEED` replays one case.
#![cfg(unix)]
use crate::support::{Result, git, git_command};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Output},
    time::{Duration, SystemTime},
};

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        from[self.below(from.len())]
    }
}

const NAMES: &[&str] = &[
    "a",
    "b.txt",
    "dir/c",
    "dir/sub/d",
    "dir/sub/e.crlf",
    "f.crlf",
    "g.auto",
    "h.id",
    "run.sh",
    "link",
    "dir/link2",
    "big",
    "zz/last",
];
const BRANCHES: &[&str] = &["main", "one", "two"];

fn run(root: &Path, program: &str, args: &[&str]) -> Result<Output> {
    let mut command = Command::new(program);
    command.current_dir(root).args(args);
    for (key, value) in git_command(root).get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    Ok(command.output()?)
}

fn text(root: &Path, args: &[&str]) -> Result<String> {
    // Observation must not refresh the index under test.
    let args = [&["--no-optional-locks"], args].concat();
    Ok(String::from_utf8(git(root, &args)?.stdout)?)
}

fn edit(root: &Path, name: &str, kind: usize, value: u8) -> Result {
    let path = root.join(name);
    if kind == 0 {
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    fs::create_dir_all(path.parent().ok_or("parent")?)?;
    let exists = path.symlink_metadata();
    // The same file in a new inode: only its stat data differs.
    if kind == 5
        && let Ok(meta) = &exists
    {
        let copy = root.join(".git/copy");
        if meta.is_symlink() {
            symlink(fs::read_link(&path)?, &copy)?;
        } else {
            fs::copy(&path, &copy)?;
        }
        return Ok(fs::rename(copy, path)?);
    }
    if name.contains("link") {
        let _ = fs::remove_file(&path);
        return Ok(symlink(format!("t{value}"), &path)?);
    }
    if kind == 1 && exists.is_ok() {
        let mode = if value.is_multiple_of(2) {
            0o755
        } else {
            0o644
        };
        return Ok(fs::set_permissions(
            &path,
            fs::Permissions::from_mode(mode),
        )?);
    }
    // Few distinct values of equal length provoke racy and reverted edits.
    let line = format!("value {}", value % 4);
    let data = match name.rsplit('.').next() {
        Some("crlf") => format!("{line}\r\nsecond\r\n"),
        // As long as the expanded form. C Git reports a phantom change when
        // only the length of a keyword differs from the recorded size.
        Some("id") => {
            let sha256 = fs::read_to_string(root.join(".git/config"))?.contains("sha256");
            let id = "0".repeat(if sha256 { 64 } else { 40 });
            format!("$Id: {id} $\n{line}\n")
        }
        _ if name == "big" => format!("{line}\n").repeat(40_000),
        _ => format!("{line}\nsecond\n"),
    };
    Ok(fs::write(&path, data)?)
}

fn age(root: &Path, name: &str, time: SystemTime) -> Result {
    let path = root.join(name);
    if path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(time)?;
    }
    Ok(())
}

/// Refs, index rows, status and all files, but no stat data.
fn state(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for args in [
        &["symbolic-ref", "HEAD"][..],
        &["for-each-ref"],
        &["ls-files", "--stage"],
        &["status", "--porcelain=v2", "--untracked-files=all"],
    ] {
        out.insert(args.join(" "), text(root, args)?);
    }
    for name in NAMES {
        let path = root.join(name);
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        let value = if meta.is_symlink() {
            fs::read_link(&path)?.display().to_string()
        } else {
            let data = fs::read(&path)?;
            let shown = String::from_utf8_lossy(&data[..data.len().min(80)]).into_owned();
            format!(
                "{:o} {} {shown}",
                meta.permissions().mode() & 0o111,
                data.len()
            )
        };
        out.insert((*name).to_owned(), value);
    }
    Ok(out)
}

fn modified(root: &Path) -> Result<BTreeSet<String>> {
    // A rename row would be followed by its old path.
    let args = ["status", "--porcelain", "-uno", "-z", "--no-renames"];
    Ok(text(root, &args)?
        .split('\0')
        .filter(|row| row.len() > 3 && row.as_bytes()[1] != b' ')
        .map(|row| row[3..].to_owned())
        .collect())
}

fn stat_differences(root: &Path) -> Result<BTreeSet<String>> {
    Ok(text(root, &["diff-files", "--name-only", "-z"])?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
}

fn replay(seed: u64) -> Result {
    let mut random = Random(seed);
    let tmp = tempfile::tempdir()?;
    let (left, right) = (tmp.path().join("git"), tmp.path().join("rgit"));
    let both = [left.as_path(), right.as_path()];
    let version = random.pick(&["2", "4"]);
    let hash = random.pick(&["sha1", "sha256"]);
    let refs = random.pick(&["files", "files", "reftable"]);
    for root in both {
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
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        git(root, &["config", "index.version", version])?;
        git(root, &["config", "merge.conflictStyle", "merge"])?;
        fs::write(
            root.join(".gitattributes"),
            "*.crlf text eol=crlf\n*.auto text=auto\n*.id ident\n",
        )?;
        for (i, name) in NAMES.iter().enumerate() {
            edit(root, name, 2, i as u8)?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["branch", "one"])?;
        git(root, &["branch", "two"])?;
    }
    let program = env!("CARGO_BIN_EXE_rgit");
    // C Git misses a same-size edit that also restores the whole second of
    // the old modification time. Every aged edit gets a second of its own.
    let mut second = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut history = Vec::new();
    for step in 0..14 {
        for _ in 0..random.below(4) {
            let (name, kind, value) = (random.pick(NAMES), random.below(6), random.next() as u8);
            history.push(format!("edit {name} {kind} {value}"));
            for root in both {
                edit(root, name, kind, value)?;
            }
            if random.below(3) == 0 {
                second += Duration::from_secs(1);
                let time = second + Duration::from_millis([0, 100, 900][random.below(3)]);
                history.push(format!("age {name} {time:?}"));
                for root in both {
                    age(root, name, time)?;
                }
            }
        }
        let branch = random.pick(BRANCHES);
        let name = random.pick(NAMES);
        let message = format!("step {step}");
        let commands: Vec<Vec<&str>> = match random.below(9) {
            0 => vec![vec!["add", "-A"]],
            1 => vec![vec!["add", "-u"]],
            2 | 3 => vec![vec!["add", "-A"], vec!["commit", "-m", &message]],
            4 => vec![vec!["checkout", branch]],
            5 => vec![
                vec!["add", "-A"],
                vec!["commit", "-m", &message],
                vec!["switch", branch],
            ],
            6 => vec![vec!["merge", "--ff-only", branch]],
            7 => vec![
                vec!["add", "-A"],
                vec!["commit", "-m", &message],
                vec!["merge", "--no-ff", "-m", &message, branch],
            ],
            _ => vec![vec!["checkout", "--", name]],
        };
        for args in commands {
            // rgit also refuses to fast-forward over a staged change that
            // equals the incoming file, and over a deleted one.
            if args[..2] == ["merge", "--ff-only"] {
                let status = text(&left, &["status", "--porcelain", "-uno"])?;
                if status
                    .lines()
                    .any(|row| !row.starts_with(' ') || row.starts_with(" D"))
                {
                    continue;
                }
            }
            let moves = matches!(args[0], "checkout" | "switch" | "merge");
            if moves {
                // Usually leave rewritten but equal files for the command to
                // refresh. Otherwise start clean, and sometimes let the index
                // share an instant with its files.
                let fresh = random.below(3) == 0;
                if fresh {
                    history.push("refresh".to_owned());
                    for root in both {
                        let _ = run(root, "git", &["update-index", "-q", "--refresh"])?;
                    }
                }
                if fresh && random.below(2) == 0 {
                    for root in both {
                        fs::File::options()
                            .write(true)
                            .open(root.join(".git/index"))?
                            .set_modified(second + Duration::from_millis(900))?;
                    }
                    history.push("index age".to_owned());
                }
            }
            history.push(args.join(" "));
            let context = || format!("seed {seed}: {history:#?}");
            let before = (
                stat_differences(&right)?,
                text(&right, &["rev-parse", "HEAD"])?,
            );
            let expected = run(&left, "git", &args)?;
            let actual = run(&right, program, &args)?;
            assert_eq!(
                actual.status.success(),
                expected.status.success(),
                "{}\ngit: {expected:?}\nrgit: {actual:?}",
                context()
            );
            if !expected.status.success() && args[0] == "merge" && args[1] == "--no-ff" {
                let merging = left.join(".git/MERGE_HEAD").exists();
                assert_eq!(
                    merging,
                    right.join(".git/MERGE_HEAD").exists(),
                    "{}",
                    context()
                );
                if merging {
                    git(&left, &["merge", "--abort"])?;
                    let aborted = run(&right, program, &["merge", "--abort"])?;
                    assert!(aborted.status.success(), "{}: {aborted:?}", context());
                }
            }
            if moves && expected.status.success() {
                let (stale, changed) = (stat_differences(&right)?, modified(&right)?);
                let hidden: Vec<_> = changed.difference(&stale).collect();
                // C Git's refresh keeps a row whose size changed without a
                // content change, for example by a shorter `$Id$`. A command
                // that had nothing to do may leave the index as it was.
                let kept = stat_differences(&left)?;
                let idle = text(&right, &["rev-parse", "HEAD"])? == before.1;
                let newly_stale: Vec<_> = stale
                    .difference(&changed)
                    .filter(|&name| !kept.contains(name) && !(idle && before.0.contains(name)))
                    .collect();
                assert!(
                    hidden.is_empty() && newly_stale.is_empty(),
                    "{}\nhidden {hidden:?} newly stale {newly_stale:?}\n{}",
                    context(),
                    text(&right, &["ls-files", "--stage", "--debug"])?
                );
            }
            let (ours, theirs) = (state(&right)?, state(&left)?);
            let wrong: Vec<_> = theirs
                .keys()
                .chain(ours.keys())
                .filter(|&key| ours.get(key) != theirs.get(key))
                .map(|key| (key, theirs.get(key), ours.get(key)))
                .collect();
            assert!(wrong.is_empty(), "{}: {wrong:#?}", context());
            // Uses, and so verifies, the cached trees rgit wrote.
            assert_eq!(
                git(&right, &["write-tree"])?.stdout,
                git(&left, &["write-tree"])?.stdout,
                "{}",
                context()
            );
        }
    }
    git(&right, &["fsck", "--strict", "--no-dangling"])
        .map_err(|error| format!("seed {seed}: {error}"))?;
    Ok(())
}

#[test]
fn random_edits_and_branch_changes_match_git() -> Result {
    let number = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    if let Some(seed) = number("RGIT_MBT_SEED") {
        return replay(seed);
    }
    (0..number("RGIT_MBT_RUNS").unwrap_or(6)).try_for_each(replay)
}
