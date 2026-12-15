//! PWR-663. Independent fixtures for the clean-room P1 pathspec catalog.
//! Git reads both resulting repositories, including paths that must stay untouched.
use crate::support::{Result, git, git_command, rgit};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::{TempDir, tempdir};

const FILES: &[&str] = &[
    "one file",
    "src/A1.rs",
    "src/deep/B2.rs",
    "src/[ab]",
    "src/a",
    "other/x",
    "keep",
];

fn base(root: &Path, hash: &str, backend: &str) -> Result {
    git(
        root,
        &[
            "init",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ],
    )?;
    git(root, &["config", "core.autocrlf", "false"])?;
    fs::create_dir_all(root.join("src/deep"))?;
    fs::create_dir(root.join("other"))?;
    fs::write(
        root.join(".gitattributes"),
        b"*.rs language=rust chosen\nsrc/deep/* -chosen\n",
    )?;
    for name in FILES {
        fs::write(root.join(name), format!("base {name}\n"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "base"])?;
    fs::write(root.join("src/A1.rs"), "second\n")?;
    git(root, &["commit", "-am", "second"])?;
    Ok(())
}

fn fixture() -> Result<TempDir> {
    let dir = tempdir()?;
    base(dir.path(), "sha1", "files")?;
    Ok(dir)
}

fn read(root: &Path, args: &[&str]) -> Result {
    let expected = git(root, args)?;
    let actual = rgit(root, args)?;
    assert!(
        actual.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(expected.stdout, actual.stdout, "{args:?}");
    Ok(())
}

fn rgit_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.current_dir(root);
    // Use the same fixed identities, clock and config isolation on both sides.
    for (key, value) in git_command(root).get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        } else {
            command.env_remove(key);
        }
    }
    command
}

struct Pair([TempDir; 2]);

impl Pair {
    fn new(hash: &str, backend: &str) -> Result<Self> {
        let pair = Self([tempdir()?, tempdir()?]);
        for root in pair.roots() {
            base(root, hash, backend)?;
        }
        Ok(pair)
    }

    fn roots(&self) -> [&Path; 2] {
        [self.0[0].path(), self.0[1].path()]
    }

    fn compare(&self, args: &[&str]) -> Result {
        let [a, b] = self.roots();
        assert_eq!(git(a, args)?.stdout, git(b, args)?.stdout, "{args:?}");
        Ok(())
    }

    fn run(&self, args: &[&str], code: i32) -> Result<[Output; 2]> {
        let [a, b] = self.roots();
        let invoke = |mut command: Command, root: &Path| -> Result<Output> {
            if args.contains(&"--pathspec-from-file=-") {
                command.stdin(fs::File::open(root.join(".git/list"))?);
            }
            Ok(command.args(args).env("LC_ALL", "C").output()?)
        };
        let expected = invoke(git_command(a), a)?;
        let actual = invoke(rgit_command(b), b)?;
        for o in [&expected, &actual] {
            assert_eq!(
                o.status.code(),
                Some(code),
                "{args:?} {}",
                String::from_utf8_lossy(&o.stderr)
            );
        }
        self.compare(&["ls-files", "-t", "--stage", "-z"])?;
        self.compare(&["rev-parse", "HEAD"])?;
        self.compare(&["status", "--porcelain=v1", "-z"])?;
        for name in FILES {
            let contents = |p: &Path| -> Result<_> {
                let f = p.join(name);
                Ok(if f.try_exists()? {
                    Some(fs::read(f)?)
                } else {
                    None
                })
            };
            assert_eq!(contents(a)?, contents(b)?, "{args:?} {name}");
        }
        Ok([expected, actual])
    }
}

fn path_files(command: &[&str]) -> Result {
    for (hash, backend, nul) in [("sha1", "files", false), ("sha256", "reftable", true)] {
        let pair = Pair::new(hash, backend)?;
        for root in pair.roots() {
            if command[0] != "rm" {
                for name in FILES {
                    fs::write(root.join(name), format!("staged {name}\n"))?;
                }
                git(root, &["add", "-u"])?;
                for name in FILES {
                    fs::write(root.join(name), format!("worktree {name}\n"))?;
                }
            }
            let records: &[u8] = if nul {
                b"one file\0:(glob)src/**/*.rs\0:(exclude)src/deep\0"
            } else {
                b"\"one\\040file\"\r\n:(glob)src/**/*.rs\n:(exclude)src/deep"
            };
            fs::write(root.join(".git/list"), records)?;
        }
        let mut args = command.to_vec();
        args.push(if nul {
            "--pathspec-from-file=-"
        } else {
            "--pathspec-from-file=.git/list"
        });
        if nul {
            args.push("--pathspec-file-nul");
        }
        let [expected, actual] = pair.run(&args, 0)?;
        if command[0] == "stash" {
            pair.compare(&["rev-parse", "stash@{0}^{tree}", "stash@{0}^2^{tree}"])?;
        } else if matches!(command[0], "rm" | "reset" | "commit" | "restore") {
            assert_eq!(expected.stdout, actual.stdout);
        }
        git(pair.roots()[1], &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t2026
#[test]
fn checkout_files() -> Result {
    path_files(&["checkout", "HEAD^"])
}

// upstream=t2072
#[test]
fn restore_files() -> Result {
    path_files(&["restore", "--source=HEAD^", "--staged", "--worktree"])
}

// upstream=t3601
#[test]
fn rm_files() -> Result {
    path_files(&["rm"])
}

// upstream=t3909
#[test]
fn stash_files() -> Result {
    path_files(&["stash", "push", "-m", "selected"])
}

// upstream=t7107
#[test]
fn reset_files() -> Result {
    path_files(&["reset", "HEAD^"])
}

// upstream=t7526
#[test]
fn commit_files() -> Result {
    path_files(&["commit", "--only", "-qm", "selected"])?;
    path_files(&["commit", "--include", "-qm", "included"])?;
    let pair = Pair::new("sha1", "files")?;
    for root in pair.roots() {
        fs::write(root.join(".git/list"), b"")?;
        fs::write(root.join("keep"), "other staging\n")?;
        git(root, &["add", "keep"])?;
    }
    pair.run(
        &[
            "commit",
            "--amend",
            "--only",
            "--pathspec-from-file=.git/list",
            "-qm",
            "message",
        ],
        0,
    )?;
    Ok(())
}

#[test]
fn file_option_errors_leave_state_unchanged() -> Result {
    let pair = Pair::new("sha1", "files")?;
    for root in pair.roots() {
        fs::write(root.join(".git/empty"), b"")?;
        fs::write(root.join(".git/list"), b"one file\n")?;
    }
    for args in [
        &["checkout", "--detach", "--pathspec-from-file=.git/list"][..],
        &["restore", "--pathspec-file-nul"],
        &["restore", "--pathspec-from-file=.git/empty"],
        &["rm", "--pathspec-from-file=.git/empty"],
        &[
            "commit",
            "--only",
            "--pathspec-from-file=.git/empty",
            "-m",
            "empty",
        ],
        &[
            "commit",
            "--include",
            "--pathspec-from-file=.git/empty",
            "-m",
            "empty",
        ],
        &["checkout", "--patch", "--pathspec-from-file=.git/list"],
        &["restore", "--patch", "--pathspec-from-file=.git/list"],
        &["reset", "--patch", "--pathspec-from-file=.git/list"],
        &["commit", "--interactive", "--pathspec-from-file=.git/list"],
        &["commit", "--patch", "--pathspec-from-file=.git/list"],
        &["rm", "--pathspec-from-file=.git/list", "--", "keep"],
        &["stash", "push", "--patch", "--pathspec-from-file=.git/list"],
        &["reset", "--soft", "--pathspec-from-file=.git/list"],
        &[
            "commit",
            "--all",
            "-m",
            "refuse",
            "--pathspec-from-file=.git/list",
        ],
    ] {
        let [expected, actual] = pair.run(args, 128)?;
        assert_eq!(expected.stderr, actual.stderr, "{args:?}");
    }
    Ok(())
}

// upstream=t3600
#[test]
fn rm_checks_before_removal() -> Result {
    let pair = Pair::new("sha1", "files")?;
    for root in pair.roots() {
        fs::write(root.join("keep"), "dirty\n")?;
    }
    for (args, code) in [
        (&["rm", "src"][..], 128),
        (&["rm", "keep"], 1),
        (&["rm", "--dry-run", "-r", "src"], 0),
        (&["rm", "--cached", "keep"], 0),
        (&["rm", "--ignore-unmatch", "absent", "one file"], 0),
        (&["rm", "-r", "src", ":!src/a"], 0),
    ] {
        let [a, b] = pair.run(args, code)?;
        assert_eq!(a.stdout, b.stdout);
    }
    for root in pair.roots() {
        fs::write(root.join("src/a"), "dirty\n")?;
    }
    pair.run(&["rm", "-f", "src/a"], 0)?;
    Ok(())
}

// upstream=t3602
#[test]
fn rm_sparse_selection() -> Result {
    for mode in ["--sparse-index", "--no-sparse-index"] {
        let pair = Pair::new("sha1", "files")?;
        for root in pair.roots() {
            git(root, &["sparse-checkout", "set", "--cone", mode, "src"])?;
        }
        for (args, code) in [
            (&["rm", "-f", "other/x"][..], 1),
            (&["rm", "--ignore-unmatch", "other/x"], 0),
            (&["rm", "--dry-run", "-r", "."], 0),
            (&["rm", "--sparse", "--dry-run", "other/x"], 0),
            (&["rm", "src/a"], 0),
            (&["rm", "--sparse", "other/x"], 0),
        ] {
            let [a, b] = pair.run(args, code)?;
            assert_eq!(a.stdout, b.stdout);
        }
    }
    Ok(())
}

// upstream=t3070
#[test]
fn wildmatch_boundaries() -> Result {
    let dir = fixture()?;
    for pattern in [
        "src/**/[AB][[:digit:]].rs",
        "src/**/B?.rs",
        r"src/**\/B?.rs",
        r"src/**\/A?.rs",
        "src/[a-9]",
        "src/[!a-9]",
        "src/*/*.rs",
        "src/[!B]*.rs",
        r"src/\[ab\]",
        "**/*.rs",
        "src/**",
    ] {
        read(
            dir.path(),
            &["--glob-pathspecs", "ls-files", "-z", "--", pattern],
        )?;
    }
    for pattern in [
        "src/[A]1.rs",
        "src/[a]1.rs",
        "src/[A-Z]1.rs",
        "src/[[:upper:]]1.rs",
    ] {
        read(
            dir.path(),
            &[
                "--glob-pathspecs",
                "--icase-pathspecs",
                "ls-files",
                "-z",
                "--",
                pattern,
            ],
        )?;
    }
    Ok(())
}

// upstream=t3300
#[cfg(unix)]
#[test]
fn funny_names_are_byte_exact() -> Result {
    let dir = fixture()?;
    let root = dir.path();
    for name in ["line\nbreak", "a\tb", "a\"b", "a\\b", "star*"] {
        fs::write(root.join(name), "odd")?;
    }
    git(root, &["add", "."])?;
    for args in [
        &["ls-files"][..],
        &["ls-files", "-z"],
        &["diff", "--cached", "--name-status"],
        &["diff", "--cached", "--name-status", "-z"],
    ] {
        read(root, args)?;
    }
    Ok(())
}

// upstream=t3902
#[test]
fn quote_path_controls_high_bytes() -> Result {
    let dir = fixture()?;
    let root = dir.path();
    fs::write(root.join("雪.txt"), "snow\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "snow"])?;
    for setting in ["true", "false"] {
        git(root, &["config", "core.quotePath", setting])?;
        for args in [
            &["ls-files"][..],
            &["ls-files", "-z"],
            &["ls-tree", "-r", "--name-only", "HEAD"],
            &["diff", "--name-only", "HEAD^", "HEAD"],
        ] {
            read(root, args)?;
        }
    }
    read(root, &["-c", "core.quotePath=true", "ls-files"])
}

// upstream=t3703
#[test]
fn add_magic_preview_and_stage() -> Result {
    let pair = Pair::new("sha1", "files")?;
    for root in pair.roots() {
        for name in FILES {
            fs::write(root.join(name), "modified\n")?;
        }
    }
    for args in [
        &["-C", "src", "add", "-n", ":(top,glob)**/*.rs", ":!deep"][..],
        &[
            "-C",
            "src",
            "add",
            ":(top,glob)**/*.rs",
            ":!deep",
            ":(literal)[ab]",
        ],
    ] {
        let [a, b] = pair.run(args, 0)?;
        assert_eq!(a.stdout, b.stdout);
    }
    Ok(())
}

// upstream=t4010
// upstream=t4208
// upstream=t6131
// upstream=t6132
// upstream=t6135
#[test]
fn magic_selects_diff_and_history() -> Result {
    let dir = fixture()?;
    let root = dir.path();
    for name in FILES {
        fs::write(root.join(name), "modified\n")?;
    }
    git(root, &["add", "-u"])?;
    for specs in [
        &[":(icase)src/a1.RS"][..],
        &[":(glob)src/**/*.rs", ":(exclude)src/deep"],
        &[":(literal)src/[ab]"],
        &[":(attr:chosen language=rust)"],
        &[":(attr:-chosen)"],
        &[":!src/deep"],
    ] {
        for prefix in [
            &["diff", "--cached", "--name-only", "--"][..],
            &["log", "--format=%s", "--"],
            &["ls-files", "--"],
        ] {
            read(root, &[prefix, specs].concat())?;
        }
    }
    read(
        &root.join("other"),
        &["log", "--format=%s", "--", ":(top)src/A1.rs"],
    )
}

// upstream=t6130
#[test]
fn global_pathspec_modes() -> Result {
    let dir = fixture()?;
    for (flag, pattern) in [
        ("--noglob-pathspecs", "src/[ab]"),
        ("--literal-pathspecs", "src/[ab]"),
        ("--noglob-pathspecs", ":(glob)src/*.rs"),
        ("--icase-pathspecs", "src/a1.RS"),
    ] {
        read(dir.path(), &[flag, "log", "--format=%s", "--", pattern])?;
        read(dir.path(), &[flag, "ls-files", "--", pattern])?;
    }
    Ok(())
}

// upstream=t6136
#[test]
fn bare_pathspecs() -> Result {
    let dir = fixture()?;
    git(dir.path(), &["clone", "--bare", ".", "bare.git"])?;
    let bare = dir.path().join("bare.git");
    read(
        &bare,
        &["log", "--format=%s", "--", ":(top,icase)src/a1.rs"],
    )?;
    read(&bare, &["ls-files", "--", ":(glob)src/**"])?;
    for cmd in ["log", "ls-files"] {
        let args = [cmd, "--", ".."];
        let expected = git_command(&bare).args(args).env("LC_ALL", "C").output()?;
        let actual = rgit(&bare, &args)?;
        assert_eq!(expected.status.code(), Some(128));
        assert_eq!(actual.status.code(), expected.status.code());
        assert_eq!(actual.stdout, expected.stdout);
        for output in [expected, actual] {
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            assert!(
                diagnostic.contains("outside repository") && diagnostic.contains("bare.git"),
                "{diagnostic}"
            );
        }
    }
    Ok(())
}

// upstream=t3650
#[test]
fn replay_print_mode_does_not_move_refs() -> Result {
    let dir = fixture()?;
    let root = dir.path();
    let before = git(root, &["show-ref"])?;
    let args = [
        "replay",
        "--onto=HEAD^",
        "--ref-action=print",
        "HEAD^..HEAD",
    ];
    let oracle = git_command(root).args(args).output()?;
    let actual = rgit(root, &args)?;
    assert!(
        actual.status.success(),
        "rgit replay failed: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(before.stdout, git(root, &["show-ref"])?.stdout);
    if oracle.status.success() {
        assert_eq!(actual.stdout, oracle.stdout);
        assert_eq!(before.stdout, git(root, &["show-ref"])?.stdout);
    }
    Ok(())
}

#[test]
fn file_misses_and_staged_deletions() -> Result {
    let pair = Pair::new("sha1", "files")?;
    for root in pair.roots() {
        fs::write(root.join(".git/list"), "absent\n")?;
        git(root, &["rm", "one file"])?;
        git(root, &["rm", "--cached", "keep"])?;
        fs::write(root.join("keep"), "new content\n")?;
    }
    for cmd in ["restore", "checkout", "commit", "rm", "reset"] {
        let mut args = vec![cmd, "--pathspec-from-file=.git/list"];
        if cmd == "commit" {
            args.extend(["-m", "miss"]);
        }
        let [a, b] = pair.run(
            &args,
            match cmd {
                "rm" => 128,
                "reset" => 0,
                _ => 1,
            },
        )?;
        assert_eq!(a.stderr, b.stderr, "{cmd}");
    }
    for root in pair.roots() {
        fs::write(root.join(".git/list"), "one file\nkeep\n")?;
    }
    pair.run(
        &["commit", "-qm", "partial", "--pathspec-from-file=.git/list"],
        0,
    )?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn nul_records_preserve_newlines_and_quotes() -> Result {
    let pair = Pair::new("sha1", "files")?;
    for root in pair.roots() {
        for name in ["line\nbreak", "\"quoted\"", "quoted"] {
            fs::write(root.join(name), "before\n")?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "odd"])?;
        fs::write(root.join(".git/list"), b"line\nbreak\0\"quoted\"\0")?;
    }
    let [a, b] = pair.run(
        &[
            "rm",
            "--pathspec-file-nul",
            "--pathspec-from-file=.git/list",
        ],
        0,
    )?;
    assert_eq!(a.stdout, b.stdout);
    for root in pair.roots() {
        assert!(!root.join("line\nbreak").exists());
        assert!(!root.join("\"quoted\"").exists());
        assert!(root.join("quoted").exists());
    }
    Ok(())
}

#[test]
fn partial_commit_recovery_keeps_unrelated_staging() -> Result {
    use crate::lifecycle_support::observe;
    for point in ["commit-all.before-ref", "commit-all.after-ref"] {
        let pair = Pair::new("sha1", "files")?;
        let [expected, actual] = pair.roots();
        for root in pair.roots() {
            fs::write(root.join("keep"), "unrelated staging\n")?;
            git(root, &["add", "keep"])?;
            fs::write(root.join("one file"), "commit this\n")?;
            fs::write(root.join(".git/list"), "one file\n")?;
        }
        let args = ["commit", "-qm", "partial", "--pathspec-from-file=.git/list"];
        let old = observe::resolve(actual, "HEAD")?;
        let mut command = rgit_command(actual);
        let result = command
            .current_dir(actual)
            .env("RGIT_FAILPOINT", point)
            .args(args)
            .output()?;
        assert!(
            !result.status.success() && result.status.code() != Some(128),
            "{point}: {result:?}"
        );
        assert_eq!(
            observe::resolve(actual, "HEAD")? == old,
            point == "commit-all.before-ref"
        );
        assert_eq!(observe::index(actual)?, observe::index(expected)?);
        for lock in observe::locks(&actual.join(".git"))? {
            fs::remove_file(lock)?;
        }
        pair.run(&args, 0)?;
        observe::fsck(actual)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_path_commit() -> Result {
    use crate::{
        lifecycle_support::{model::Hash, observe},
        lifecycle_write_gates::apfs,
    };
    for phase in ["live", "final-unmap"] {
        let mut scenario = apfs::mapped_fixture(Hash::Sha1)?;
        let root = scenario.root();
        fs::write(root.join(".git/list"), b"mapped\0")?;
        fs::write(root.join("unrelated"), "staged\n")?;
        git(&root, &["add", "unrelated"])?;
        let command = vec![
            env!("CARGO_BIN_EXE_rgit").into(),
            "-C".into(),
            root.display().to_string(),
            "commit".into(),
            "-qm".into(),
            "partial".into(),
            "--pathspec-file-nul".into(),
            "--pathspec-from-file=.git/list".into(),
        ];
        let evidence = apfs::map_and_run(&root, phase, scenario.model.tick(), &[command])?;
        if let Some(reason) = evidence.skipped {
            eprintln!("SKIP {reason}");
            return Ok(());
        }
        assert_eq!(evidence.results[0].0, 0, "{:?}", evidence.results);
        let tree = observe::tree(&root, "HEAD")?;
        assert_eq!(
            tree[b"mapped".as_slice()].oid,
            Hash::Sha1.object_hex("blob", &apfs::changed_bytes())
        );
        assert!(!tree.contains_key(b"unrelated".as_slice()));
        assert!(observe::index(&root)?.contains_key(b"unrelated".as_slice()));
    }
    Ok(())
}
