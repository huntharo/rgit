//! PWR-989: Seeded differential MBT and adversarial pathspec matrix comparing
//! `rgit` against black-box C Git across magic signatures, subdirectories,
//! wildcards, trailing slashes, non-ASCII/special names, and read/write
//! commands (`ls-files`, `status`, `diff`, `add`, `log`, `grep`, `checkout`).
//!
//! `RGIT_MBT_RUNS` widens the seeded search; `RGIT_MBT_SEED` replays one seed.
use crate::support::{Result, git_command, run_rgit_or_spawn};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const PORTABLE_SPECIAL: bool = cfg!(not(windows));

struct SplitMix64(u64);

impl SplitMix64 {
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

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn mbt_runs(default: usize) -> usize {
    std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
        .max(1)
}

fn env_seed() -> Option<u64> {
    std::env::var("RGIT_MBT_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
}

fn isolate(command: &mut Command, root: &Path) {
    for (key, value) in git_command(root).get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    command
        .env("LC_ALL", "C")
        .env_remove("GIT_LITERAL_PATHSPECS")
        .env_remove("GIT_GLOB_PATHSPECS")
        .env_remove("GIT_NOGLOB_PATHSPECS")
        .env_remove("GIT_ICASE_PATHSPECS");
}

fn run_in(
    program: &str,
    root: &Path,
    subdir: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<Output> {
    let mut cmd = Command::new(program);
    isolate(&mut cmd, root);
    cmd.current_dir(root.join(subdir)).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    run_rgit_or_spawn(&mut cmd, &[])
}

fn run_git(root: &Path, subdir: &str, args: &[&str], env: &[(&str, &str)]) -> Result<Output> {
    run_in("git", root, subdir, args, env)
}

fn run_rgit(root: &Path, subdir: &str, args: &[&str], env: &[(&str, &str)]) -> Result<Output> {
    run_in(env!("CARGO_BIN_EXE_rgit"), root, subdir, args, env)
}

fn git_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = run_git(root, ".", args, &[])?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn write_file(root: &Path, rel: &str, body: &str) -> Result {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(full, body)?;
    Ok(())
}

const BASE_FILES: &[(&str, &str)] = &[
    ("a.txt", "alpha line\ncommon\n"),
    ("b.c", "beta code\ncommon\n"),
    ("dir/x.txt", "dir x text\ncommon\n"),
    ("dir/file", "dir plain file\n"),
    ("dir/sp ace.txt", "spaced file\ncommon\n"),
    ("dir/sub/y.txt", "deep y text\ncommon\n"),
    ("dir/sub/z.c", "deep z code\ncommon\n"),
    ("dir/sub/deep/leaf.c", "leaf code\ncommon\n"),
    ("Dir2/Q.TXT", "upper q text\ncommon\n"),
    ("café/naïve.txt", "utf8 text\ncommon\n"),
    ("雪.txt", "snow text\ncommon\n"),
];

const SPECIAL_FILES: &[(&str, &str)] = &[
    ("a[b]/k.c", "bracket dir code\ncommon\n"),
    ("star*", "literal star\ncommon\n"),
    ("[x]", "literal bracket\ncommon\n"),
    (":foo", "leading colon file\ncommon\n"),
    (":!bar", "colon bang file\ncommon\n"),
    ("foo/bar.txt", "foo bar text\ncommon\n"),
];

fn build_fixture(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let init = run_git(
        root,
        ".",
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ],
        &[],
    )?;
    if !init.status.success() {
        eprintln!(
            "SKIP {hash}/{backend}: C Git cannot init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        return Ok(false);
    }
    git_ok(root, &["config", "core.autocrlf", "false"])?;
    git_ok(root, &["config", "gc.auto", "0"])?;
    write_file(
        root,
        ".gitattributes",
        "*.c attr1 val=a,b empty=\n*.txt -attr1\ndir/** subattr=yes\n",
    )?;
    write_file(root, ".gitignore", "*.ign\nign_dir/\n")?;
    for (p, body) in BASE_FILES {
        write_file(root, p, body)?;
    }
    if PORTABLE_SPECIAL {
        for (p, body) in SPECIAL_FILES {
            write_file(root, p, body)?;
        }
    }
    git_ok(root, &["add", "-A"])?;
    git_ok(root, &["commit", "-qm", "base"])?;

    // Second commit touches a subset of files across subdirs and special names.
    write_file(root, "a.txt", "alpha line\ncommon\nsecond\n")?;
    write_file(root, "dir/sub/z.c", "deep z code\ncommon\nsecond\n")?;
    write_file(root, "café/naïve.txt", "utf8 text\ncommon\nsecond\n")?;
    if PORTABLE_SPECIAL {
        write_file(root, "a[b]/k.c", "bracket dir code\ncommon\nsecond\n")?;
        write_file(root, ":foo", "leading colon file\ncommon\nsecond\n")?;
    }
    git_ok(root, &["commit", "-qam", "second"])?;

    // Worktree + staged + untracked + ignored + nested-repo state.
    write_file(root, "a.txt", "alpha line\ncommon\nsecond\nwt\n")?;
    write_file(root, "b.c", "beta code\ncommon\nstaged\n")?;
    git_ok(root, &["add", "b.c"])?;
    write_file(root, "dir/x.txt", "dir x text\ncommon\nstaged\n")?;
    git_ok(root, &["add", "dir/x.txt"])?;
    write_file(root, "dir/sub/z.c", "deep z code\ncommon\nsecond\nwt\n")?;
    write_file(root, "dir/new.c", "untracked c\ncommon\n")?;
    write_file(root, "unt/d/u.c", "nested untracked\n")?;
    write_file(root, "unt2/f.txt", "direct untracked\n")?;
    write_file(root, "unt2/sub/g.c", "deep untracked\n")?;
    write_file(root, "ignored.ign", "ignored file\n")?;
    write_file(root, "ign_dir/inside.txt", "ignored dir file\n")?;

    // Nested untracked Git repository (must not crash or leak into outer walks).
    let nested = root.join("nested_repo");
    fs::create_dir_all(&nested)?;
    git_ok(&nested, &["init", "-q", "-b", "main"])?;
    write_file(&nested, "inner.txt", "inner\n")?;
    git_ok(&nested, &["add", "inner.txt"])?;
    git_ok(&nested, &["commit", "-qm", "inner"])?;

    Ok(true)
}

fn canonical_root(path: &Path) -> Result<PathBuf> {
    Ok(dunce::canonicalize(path)?)
}

fn compare_read(
    root: &Path,
    subdir: &str,
    args: &[&str],
    env: &[(&str, &str)],
    label: &str,
) -> Result {
    let expected = run_git(root, subdir, args, env)?;
    let actual = run_rgit(root, subdir, args, env)?;
    assert_eq!(
        (
            actual.status.code(),
            String::from_utf8_lossy(&actual.stdout).into_owned()
        ),
        (
            expected.status.code(),
            String::from_utf8_lossy(&expected.stdout).into_owned()
        ),
        "{label} (cwd={subdir}, args={args:?}, env={env:?})\nrgit stderr: {}\ngit stderr: {}",
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr),
    );
    Ok(())
}

/// Regression and adversarial edge-case matrix for special pathspec forms:
/// leading-colon paths, icase tree walks, untracked dir collapse, attributes,
/// empty pathspecs, trailing slashes, and wildcard-named `-C` subdirectories.
#[test]
fn adversarial_pathspec_edge_cases_match_c_git() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let dir = tempfile::tempdir()?;
        let root = canonical_root(dir.path())?;
        if !build_fixture(&root, hash, backend)? {
            continue;
        }
        let tag = format!("{hash}/{backend}");

        // 1. Leading-colon filenames (`:foo`, `:!bar`) via `:::` and `:(literal)`.
        if PORTABLE_SPECIAL {
            for spec in [
                ":::foo",
                ":(literal):foo",
                ":::!bar",
                ":(literal):!bar",
                ":foo",
            ] {
                for cmd in [
                    &["ls-files", "--"][..],
                    &["diff", "--name-only", "HEAD~1", "HEAD", "--"],
                    &["log", "--format=%s", "--"],
                    &["-c", "core.quotePath=false", "grep", "-l", "common", "--"],
                    &["status", "--porcelain", "--"],
                ] {
                    let mut args = cmd.to_vec();
                    args.push(spec);
                    compare_read(&root, ".", &args, &[], &format!("{tag} colon {spec}"))?;
                }
            }

            // 2. `:(icase)` tree-walk match across wildcard-containing literal dir `a[b]`.
            for spec in [
                ":(icase)A[B]/*",
                ":(icase)A[B]/*.C",
                ":(icase,glob)A[B]/*.C",
                ":(icase)A[B]/K.C",
                "a[b]/*",
            ] {
                compare_read(
                    &root,
                    ".",
                    &["log", "--format=%s", "--", spec],
                    &[],
                    &format!("{tag} icase-tree {spec}"),
                )?;
            }
            compare_read(
                &root,
                ".",
                &[
                    "diff",
                    "--name-only",
                    "HEAD~1",
                    "HEAD",
                    "--",
                    ":(icase)A[B]/K.C",
                ],
                &[],
                &format!("{tag} icase-diff literal"),
            )?;

            // 3. Running from a wildcard-named subdirectory `-C a[b]`.
            for spec in [
                ".",
                "./",
                "k.c",
                "*.c",
                ":(icase)K.C",
                ":(top)a.txt",
                ":!k.c",
            ] {
                for cmd in [
                    &["ls-files", "--"][..],
                    &["log", "--format=%s", "--"],
                    &["-c", "core.quotePath=false", "grep", "-l", "common", "--"],
                ] {
                    let mut args = cmd.to_vec();
                    args.push(spec);
                    compare_read(&root, "a[b]", &args, &[], &format!("{tag} cwd=a[b] {spec}"))?;
                }
            }
        }

        // 4. Untracked-directory collapsing under glob wildcards and excludes.
        for spec in [
            vec![":(glob)unt/*"],
            vec![":(glob)unt/**"],
            vec![":(glob)unt/*/*"],
            vec![":(glob)unt/d/*"],
            vec![":(icase,glob)UNT/*"],
            vec![":(glob)unt2/*"],
            vec![":(glob)unt2/*", ":!unt2/f.txt"],
            vec!["unt2", ":!unt2/f.txt"],
            vec!["unt2", ":!unt2/sub"],
            vec![":!unt/d/u.c"],
            vec![":(glob)unt2/*.txt"],
            vec![":(glob)unt2/*.c"],
            vec!["unt/*"],
            vec![":(glob)u*"],
            vec![":(glob)*"],
        ] {
            for flags in [&[][..], &["-uall"]] {
                let mut args = vec!["status", "--porcelain"];
                args.extend_from_slice(flags);
                args.push("--");
                args.extend_from_slice(&spec);
                compare_read(&root, ".", &args, &[], &format!("{tag} unt {spec:?}"))?;
            }
        }

        // 5. Empty, root, trailing-slash, double-slash, non-ASCII, and attr edge cases.
        for (cwd, spec) in [
            (".", vec!["."]),
            (".", vec!["./"]),
            (".", vec![":(top)"]),
            (".", vec![":(icase)"]),
            (".", vec![":(glob)"]),
            (".", vec![":(exclude)"]),
            (".", vec!["dir/"]),
            (".", vec!["dir//sub//z.c"]),
            (".", vec!["dir/./sub/../sub/z.c"]),
            (".", vec!["a.txt/"]),
            (".", vec![":(literal)dir/"]),
            (".", vec![":(literal)a.txt/"]),
            (".", vec![":(icase)DIR/"]),
            (".", vec!["dir*/"]),
            (".", vec![":(glob)dir*/"]),
            (".", vec!["café/naïve.txt"]),
            (".", vec![":(glob)café/*.txt"]),
            (".", vec![":(icase)CAFÉ/naïve.txt"]),
            (".", vec![":(attr:empty=)"]),
            (".", vec![":(attr:val=a\\,b)"]),
            (".", vec![":(attr:attr1  val=a\\,b)"]),
            (".", vec![":(attr:subattr=yes -attr1)"]),
            (".", vec![":(exclude,attr:attr1)"]),
            ("dir", vec!["."]),
            ("dir", vec!["./"]),
            ("dir", vec![":/"]),
            ("dir", vec![":(top)"]),
            ("dir", vec![":!sub"]),
            ("dir", vec![":/!sub"]),
            ("dir", vec![":(top,exclude)dir/sub"]),
            ("dir/sub", vec!["."]),
            ("dir/sub", vec![".."]),
            ("dir/sub", vec!["../.."]),
            ("dir/sub", vec!["../../a.txt"]),
            ("dir/sub", vec![":(top)a.txt"]),
            ("dir/sub", vec![":(icase)../SUB/Z.C"]),
            ("dir/sub", vec![":!z.c"]),
        ] {
            for cmd in [
                &["ls-files", "--"][..],
                &["status", "--porcelain", "--"],
                &["status", "--porcelain", "-uall", "--"],
                &["diff", "--name-only", "HEAD", "--"],
                &["log", "--format=%s", "--"],
            ] {
                let mut args = cmd.to_vec();
                args.extend_from_slice(&spec);
                compare_read(
                    &root,
                    cwd,
                    &args,
                    &[],
                    &format!("{tag} edge {cwd} {spec:?}"),
                )?;
            }
            if !spec.iter().any(|s| s.contains("attr:")) {
                let mut args = vec!["-c", "core.quotePath=false", "grep", "-l", "common", "--"];
                args.extend_from_slice(&spec);
                compare_read(
                    &root,
                    cwd,
                    &args,
                    &[],
                    &format!("{tag} grep {cwd} {spec:?}"),
                )?;
            }
        }

        // 6. Empty string pathspec `""` must be refused with exit 128 like C Git.
        for args in [
            &["ls-files", "--", ""][..],
            &["status", "--", ""],
            &["diff", "--", ""],
            &["log", "--", ""],
            &["grep", "common", "--", ""],
        ] {
            let expected = run_git(&root, ".", args, &[])?;
            let actual = run_rgit(&root, ".", args, &[])?;
            assert_eq!(
                expected.status.code(),
                Some(128),
                "{tag} git empty {args:?}"
            );
            assert_eq!(actual.status.code(), Some(128), "{tag} rgit empty {args:?}");
        }

        // 7. Nested `.git` repo (`nested_repo`) status & ls-files parity.
        for args in [
            &["status", "--porcelain", "--", "nested_repo"][..],
            &["status", "--porcelain", "-uall", "--", "nested_repo"],
            &["ls-files", "-o", "--exclude-standard", "--", "nested_repo"],
        ] {
            compare_read(
                &root,
                ".",
                args,
                &[],
                &format!("{tag} nested_repo {args:?}"),
            )?;
        }

        // 8. Attribute value escape error matches C Git refusal, and unrelated
        // include items must not admit an untracked directory for `attr:` rules.
        compare_read(
            &root,
            ".",
            &[
                "ls-files",
                "-o",
                "--exclude-standard",
                "--",
                ":(glob,exclude)a.txt",
                ":/dir/sub/deep",
                ":(attr:attr1)unt2/*",
            ],
            &[],
            &format!("{tag} attr-unrelated-include"),
        )?;
        for bad in [
            ":(attr:val=a\\ )",
            ":(attr:val=a\\)b)",
            ":(attr:attr1\tval=a)",
        ] {
            let expected = run_git(&root, ".", &["ls-files", "--", bad], &[])?;
            let actual = run_rgit(&root, ".", &["ls-files", "--", bad], &[])?;
            assert_eq!(expected.status.code(), Some(128), "{tag} git bad {bad}");
            assert_eq!(actual.status.code(), Some(128), "{tag} rgit bad {bad}");
        }
    }
    Ok(())
}

/// Seeded differential MBT generating randomized multi-item pathspecs across
/// subdirectories, magic flags, globs, excludes, and attributes, comparing
/// `ls-files`, `status`, `diff`, `log`, and `grep` byte-for-byte vs C Git.
#[test]
fn seeded_pathspec_read_mbt_matches_c_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = canonical_root(dir.path())?;
    if !build_fixture(&root, "sha1", "files")? {
        return Ok(());
    }

    let cwds = [".", "dir", "dir/sub"];
    let patterns_root = [
        "*.c",
        "*.txt",
        "dir",
        "dir/",
        "dir/*",
        "dir/**",
        "dir/sub",
        "dir/sub/z.c",
        "Dir2",
        "dir2",
        "a.txt",
        "A.TXT",
        "unt",
        "unt/*",
        "unt2/*",
        "unt2/f.txt",
        "**/*.c",
        "**/*.txt",
        "café/*.txt",
        "d?r/*",
        "dir/[xy].txt",
        "dir/sub/deep",
        ".",
    ];
    let patterns_sub = [
        "*.c", "*.txt", "sub", "sub/", "x.txt", "X.TXT", "z.c", "Z.C", "deep", "..", "../a.txt",
        "../b.c", "**/*.c", ".",
    ];
    let magics = [
        "",
        ":(top)",
        ":(icase)",
        ":(glob)",
        ":(literal)",
        ":(exclude)",
        ":!",
        ":^",
        ":/",
        ":/!",
        ":(top,icase)",
        ":(top,glob)",
        ":(icase,glob)",
        ":(icase,exclude)",
        ":(glob,exclude)",
        ":(top,exclude)",
        ":(top,icase,glob)",
        ":(attr:attr1)",
        ":(attr:-attr1)",
        ":(attr:subattr=yes)",
        ":(exclude,attr:attr1)",
    ];

    let seeds: Vec<u64> = match env_seed() {
        Some(seed) => vec![seed],
        None => (0..mbt_runs(24)).map(|i| 0x9890_0001 + i as u64).collect(),
    };

    for seed in seeds {
        let mut rng = SplitMix64(seed);
        let cwd = *rng.pick(&cwds);
        let count = 1 + rng.below(3);
        let mut specs: Vec<String> = Vec::with_capacity(count);
        let mut has_attr = false;
        for _ in 0..count {
            let magic = *rng.pick(&magics);
            let is_top = magic.starts_with(":/") || magic.contains("top");
            let pool: &[&str] = if cwd == "." || is_top {
                &patterns_root
            } else {
                &patterns_sub
            };
            let pat = *rng.pick(pool);
            // Skip `:(top)` combined with `..` or `.` (C Git leaves `:(top)`
            // unnormalized; rgit explicitly documents refusing `:(top)../`).
            if is_top && (pat == "." || pat.starts_with("..")) {
                specs.push(format!("{magic}a.txt"));
            } else if cwd == "dir" && pat.starts_with("../..") {
                specs.push(format!("{magic}x.txt"));
            } else {
                specs.push(format!("{magic}{pat}"));
            }
            if magic.contains("attr:") {
                has_attr = true;
            }
        }
        let spec_refs: Vec<&str> = specs.iter().map(String::as_str).collect();
        let label = format!("seed={seed} cwd={cwd} specs={specs:?}");

        let commands: &[&[&str]] = &[
            &["ls-files", "--"],
            &["ls-files", "-o", "--exclude-standard", "--"],
            &["status", "--porcelain", "--"],
            &["status", "--porcelain", "-uall", "--"],
            &["diff", "--name-only", "--"],
            &["diff", "--cached", "--name-status", "--"],
            &["diff", "--name-only", "HEAD", "--"],
            &["log", "--format=%s", "--"],
        ];
        for base_cmd in commands {
            let mut args = base_cmd.to_vec();
            args.extend_from_slice(&spec_refs);
            compare_read(&root, cwd, &args, &[], &label)?;
        }
        if !has_attr {
            let mut args = vec!["-c", "core.quotePath=false", "grep", "-l", "common", "--"];
            args.extend_from_slice(&spec_refs);
            compare_read(&root, cwd, &args, &[], &label)?;
        }
    }
    Ok(())
}

/// Seeded differential MBT for write commands (`add`, `checkout --`,
/// `checkout HEAD~1 --`) with pathspecs on twin repositories.
#[test]
fn seeded_pathspec_write_mbt_matches_c_git() -> Result {
    let seeds: Vec<u64> = match env_seed() {
        Some(seed) => vec![seed],
        None => (0..mbt_runs(8)).map(|i| 0x9891_0001 + i as u64).collect(),
    };
    let specs_pool: &[(&str, &[&str])] = &[
        (".", &["*.c"]),
        (".", &[":(glob)*.c"]),
        (".", &[":(glob)dir/**/*.c"]),
        (".", &["dir", ":!*.c"]),
        (".", &[":(icase)A.TXT"]),
        (".", &[":(attr:attr1)"]),
        (".", &[":(glob)unt2/*"]),
        ("dir", &["*.c"]),
        ("dir", &[":/*.c"]),
        ("dir", &[":!sub"]),
        ("dir/sub", &[":(top)a.txt"]),
        (".", &["café/*.txt"]),
    ];

    for seed in seeds {
        let mut rng = SplitMix64(seed);
        let (hash, backend) = *rng.pick(&[("sha1", "files"), ("sha256", "reftable")]);
        let (left, right) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let (git_root, rgit_root) = (canonical_root(left.path())?, canonical_root(right.path())?);
        if !build_fixture(&git_root, hash, backend)? || !build_fixture(&rgit_root, hash, backend)? {
            continue;
        }
        // Remove the untracked nested repo from the write fixture so exclude-only
        // `add` does not stage a gitlink (path checkout excludes gitlinks per docs).
        fs::remove_dir_all(git_root.join("nested_repo"))?;
        fs::remove_dir_all(rgit_root.join("nested_repo"))?;

        for step in 0..3 {
            let (cwd, spec) = *rng.pick(specs_pool);
            let op = rng.below(3);
            let mut args: Vec<&str> = match op {
                0 => vec!["add", "--"],
                1 => vec!["checkout", "--"],
                _ => vec!["checkout", "HEAD~1", "--"],
            };
            args.extend_from_slice(spec);
            let label = format!("seed={seed} step={step} {hash}/{backend} cwd={cwd} args={args:?}");

            let expected = run_git(&git_root, cwd, &args, &[])?;
            let actual = run_rgit(&rgit_root, cwd, &args, &[])?;
            assert_eq!(
                actual.status.code(),
                expected.status.code(),
                "{label}\nrgit stderr: {}\ngit stderr: {}",
                String::from_utf8_lossy(&actual.stderr),
                String::from_utf8_lossy(&expected.stderr),
            );
            assert_eq!(
                String::from_utf8_lossy(&actual.stdout),
                String::from_utf8_lossy(&expected.stdout),
                "{label} stdout"
            );

            for query in [
                &["ls-files", "--stage"][..],
                &["status", "--porcelain", "-uall"],
            ] {
                assert_eq!(
                    String::from_utf8_lossy(&git_ok(&rgit_root, query)?),
                    String::from_utf8_lossy(&git_ok(&git_root, query)?),
                    "{label}: {query:?}"
                );
            }
            for (path, _) in BASE_FILES {
                assert_eq!(
                    fs::read(rgit_root.join(path)).ok(),
                    fs::read(git_root.join(path)).ok(),
                    "{label}: file {path}"
                );
            }
        }
        git_ok(&rgit_root, &["fsck", "--strict", "--no-dangling"])?;
    }
    Ok(())
}
