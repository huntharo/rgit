//! Wave 17 Lane 4 (PWR-1202: W17-F2 & W17-F3) CLI differential parity tests:
//! - W17-F2: `rgit branch` linked-worktree `+ ` prefix, `(<worktree-path>)` in
//!   `-vv`, `color.branch.worktree` ANSI codes, `%(HEAD)` / `%(worktreepath)`,
//!   and primary/linked/detached/orphan/bare invocations byte-for-byte vs C Git.
//! - W17-F3: `rgit worktree list` dynamic repository auto-abbreviation
//!   (`core.abbrev`, scaling with packed object count, collision padding,
//!   `--verbose`, `--porcelain`, `--porcelain -z`) across SHA-1 and SHA-256.

use crate::support::{Result, git, git_command, rgit, same};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

fn path_str(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(|| "non-utf8 path".into())
}

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

#[test]
fn w17_f2_branch_linked_worktree_parity_across_layouts() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let temp = tempfile::tempdir()?;
            let main = temp.path().join("main");
            let bare_remote = temp.path().join("origin.git");
            fs::create_dir(&main)?;
            git(
                &main,
                &[
                    "init",
                    "-qb",
                    "main",
                    &format!("--object-format={hash}"),
                    &format!("--ref-format={refs}"),
                ],
            )?;
            fs::write(main.join("a.txt"), b"alpha\n")?;
            commit(&main, "initial commit")?;
            git(&main, &["branch", "feat/beta"])?;
            git(&main, &["branch", "feat/gamma"])?;
            git(&main, &["branch", "feat/prunable"])?;
            git(&main, &["checkout", "-q", "feat/beta"])?;
            fs::write(main.join("b.txt"), b"beta\n")?;
            commit(&main, "beta base")?;
            git(&main, &["checkout", "-q", "main"])?;

            git(
                temp.path(),
                &[
                    "clone",
                    "-q",
                    "--bare",
                    path_str(&main)?,
                    path_str(&bare_remote)?,
                ],
            )?;
            git(&main, &["remote", "add", "origin", path_str(&bare_remote)?])?;
            git(&main, &["fetch", "-q", "origin"])?;
            git(&main, &["branch", "--set-upstream-to=origin/main", "main"])?;
            git(
                &main,
                &["branch", "--set-upstream-to=origin/feat/beta", "feat/beta"],
            )?;

            let wt_beta = temp.path().join("wt-beta");
            let wt_detached = temp.path().join("wt-detached");
            let wt_orphan = temp.path().join("wt-orphan");
            let wt_prunable = temp.path().join("wt-prunable");
            git(
                &main,
                &["worktree", "add", "-q", path_str(&wt_beta)?, "feat/beta"],
            )?;
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    path_str(&wt_detached)?,
                    "HEAD",
                ],
            )?;
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--orphan",
                    "-b",
                    "orphan-br",
                    path_str(&wt_orphan)?,
                ],
            )?;
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    path_str(&wt_prunable)?,
                    "feat/prunable",
                ],
            )?;
            fs::remove_dir_all(&wt_prunable)?;

            // Advance feat/beta inside wt_beta so upstream shows [origin/feat/beta: ahead 1].
            fs::write(wt_beta.join("b2.txt"), b"ahead\n")?;
            commit(&wt_beta, "beta ahead")?;

            // Add a symbolic local branch pointing to a linked-worktree branch.
            git(
                &main,
                &[
                    "symbolic-ref",
                    "refs/heads/sym-beta",
                    "refs/heads/feat/beta",
                ],
            )?;

            let base_cases: &[&[&str]] = &[
                &["branch"],
                &["branch", "--list"],
                &["branch", "-a"],
                &["branch", "-r"],
                &["branch", "-v"],
                &["branch", "-vv"],
                &["branch", "-av"],
                &["branch", "-avv"],
                &["branch", "--contains", "main"],
                &["branch", "--no-merged", "main"],
                &["branch", "--merged", "feat/beta"],
                &["branch", "-i"],
                &["branch", "-a", "-i"],
                &["branch", "--sort=-committerdate"],
                &["branch", "--sort=-committerdate", "-v"],
                &["branch", "--sort=-committerdate", "-vv"],
                &["branch", "--sort=-refname"],
                &["branch", "-a", "--sort=-refname"],
                &["-c", "color.branch=always", "branch"],
                &["-c", "color.branch=always", "branch", "-v"],
                &["-c", "color.branch=always", "branch", "-vv"],
                &["-c", "color.branch=always", "branch", "-avv"],
                &[
                    "-c",
                    "color.branch=always",
                    "-c",
                    "color.branch.worktree=yellow",
                    "branch",
                ],
                &[
                    "-c",
                    "color.branch=always",
                    "-c",
                    "color.branch.worktree=yellow",
                    "branch",
                    "-vv",
                ],
                &[
                    "-c",
                    "color.branch=always",
                    "-c",
                    "color.branch.worktree=normal",
                    "branch",
                    "-vv",
                ],
                &["-c", "color.branch=always", "branch", "--sort=-refname"],
                &[
                    "branch",
                    "--format=%(HEAD)|%(refname:short)|%(worktreepath)",
                ],
                &[
                    "for-each-ref",
                    "--format=%(HEAD)|%(refname:short)|%(worktreepath)",
                    "refs/heads/",
                ],
            ];

            for dir in [&main, &wt_beta, &wt_detached, &wt_orphan] {
                for args in base_cases {
                    same(dir, args)?;
                }
            }
            git(&wt_beta, &["symbolic-ref", "HEAD", "refs/heads/sym-beta"])?;
            git(
                &main,
                &["symbolic-ref", "refs/heads/sym-main", "refs/heads/main"],
            )?;
            git(&main, &["symbolic-ref", "HEAD", "refs/heads/sym-main"])?;
            for dir in [&main, &wt_beta] {
                same(dir, &["branch", "-vv"])?;
                same(
                    dir,
                    &[
                        "branch",
                        "--format=%(HEAD)|%(refname:short)|%(worktreepath)",
                    ],
                )?;
            }
        }
    }
    Ok(())
}

#[test]
fn w17_f2_bare_repo_branch_parity() -> Result {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("src");
    fs::create_dir(&src)?;
    git(&src, &["init", "-qb", "main"])?;
    fs::write(src.join("f"), b"1\n")?;
    commit(&src, "c1")?;
    git(&src, &["branch", "topic"])?;

    let bare = temp.path().join("bare.git");
    git(
        temp.path(),
        &["clone", "-q", "--bare", path_str(&src)?, path_str(&bare)?],
    )?;
    let wt_topic = temp.path().join("wt-topic");
    git(
        &bare,
        &["worktree", "add", "-q", path_str(&wt_topic)?, "topic"],
    )?;

    let cases: &[&[&str]] = &[
        &["branch"],
        &["branch", "-v"],
        &["branch", "-vv"],
        &["-c", "color.branch=always", "branch", "-vv"],
        &[
            "branch",
            "--format=%(HEAD)|%(refname:short)|%(worktreepath)",
        ],
    ];
    for dir in [&bare, &wt_topic] {
        for args in cases {
            same(dir, args)?;
        }
    }

    // Add a linked worktree on `main` as well and verify non-bare linked beats bare main.
    let wt_main = temp.path().join("wt-main");
    git(
        &bare,
        &["worktree", "add", "-q", path_str(&wt_main)?, "main"],
    )?;
    for dir in [&bare, &wt_topic, &wt_main] {
        for args in cases {
            same(dir, args)?;
        }
    }
    Ok(())
}

#[test]
fn w17_f3_worktree_list_abbrev_verbose_porcelain_and_collision_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path().join("main");
            fs::create_dir(&root)?;
            git(
                &root,
                &[
                    "init",
                    "-qb",
                    "main",
                    &format!("--object-format={hash}"),
                    &format!("--ref-format={refs}"),
                ],
            )?;
            fs::write(root.join("f"), b"seed\n")?;
            commit(&root, "seed")?;
            git(&root, &["branch", "topic"])?;

            let wt_topic = temp.path().join("wt-topic");
            let wt_locked_reason = temp.path().join("wt-locked-reason");
            let wt_locked_empty = temp.path().join("wt-locked-empty");
            let wt_orphan = temp.path().join("wt-orphan");
            let wt_prunable = temp.path().join("wt-prunable");
            git(
                &root,
                &["worktree", "add", "-q", path_str(&wt_topic)?, "topic"],
            )?;
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--lock",
                    "--reason",
                    "held for audit",
                    "-b",
                    "locked-r",
                    path_str(&wt_locked_reason)?,
                ],
            )?;
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "locked-e",
                    path_str(&wt_locked_empty)?,
                ],
            )?;
            git(&root, &["worktree", "lock", path_str(&wt_locked_empty)?])?;
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--orphan",
                    "-b",
                    "orph",
                    path_str(&wt_orphan)?,
                ],
            )?;
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    path_str(&wt_prunable)?,
                    "HEAD",
                ],
            )?;
            fs::remove_dir_all(&wt_prunable)?;

            for args in [
                &["worktree", "list"][..],
                &["worktree", "list", "--verbose"],
                &["worktree", "list", "--porcelain"],
                &["worktree", "list", "--porcelain", "-z"],
                &["-c", "core.abbrev=4", "worktree", "list"],
                &["-c", "core.abbrev=8", "worktree", "list"],
                &["-c", "core.abbrev=12", "worktree", "list"],
                &["-c", "core.abbrev=40", "worktree", "list"],
                &["-c", "core.abbrev=50", "worktree", "list"],
                &["-c", "core.abbrev=no", "worktree", "list"],
                &["-c", "core.abbrev=false", "worktree", "list"],
                &["-c", "core.abbrev=auto", "worktree", "list"],
                &["-c", "core.abbrev=10", "worktree", "list", "--porcelain"],
            ] {
                same(&root, args)?;
            }

            // Invalid core.abbrev values must fail with exit 128 like C Git.
            for bad in ["3", "0", "true"] {
                let cgit = git_command(&root)
                    .args(["-c", &format!("core.abbrev={bad}"), "worktree", "list"])
                    .output()?;
                let native = rgit(
                    &root,
                    &["-c", &format!("core.abbrev={bad}"), "worktree", "list"],
                )?;
                assert_eq!(
                    native.status.code(),
                    cgit.status.code(),
                    "core.abbrev={bad}"
                );
                assert!(!native.status.success(), "core.abbrev={bad}");
            }
        }
    }

    // Dynamic auto-abbrev scaling (>16,384 packed objects -> 8 chars) + collision padding.
    let temp = tempfile::tempdir()?;
    let large = temp.path().join("large");
    fs::create_dir(&large)?;
    git(&large, &["init", "-qb", "main"])?;
    let mut child = git_command(&large)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing stdin")?;
    writeln!(stdin, "commit refs/heads/main")?;
    writeln!(stdin, "committer T <t@example.invalid> 1700000000 +0000")?;
    writeln!(stdin, "data 4\ninit")?;
    for i in 0..17_000u32 {
        let payload = format!("obj-{i}\n");
        writeln!(
            stdin,
            "M 100644 inline s{:02}/f{i:05}\ndata {}\n{payload}",
            i / 1000,
            payload.len()
        )?;
    }
    writeln!(stdin, "commit refs/heads/second")?;
    writeln!(stdin, "committer T <t@example.invalid> 1700000001 +0000")?;
    writeln!(stdin, "data 6\nsecond")?;
    writeln!(stdin, "from refs/heads/main")?;
    writeln!(stdin, "M 100644 inline extra\ndata 2\nx\n")?;
    writeln!(stdin, "done")?;
    drop(stdin);
    assert!(child.wait()?.success());
    git(&large, &["checkout", "-q", "main"])?;
    git(&large, &["repack", "-adq"])?;

    let wt_second = temp.path().join("wt-second");
    let wt_orphan = temp.path().join("wt-orphan");
    git(
        &large,
        &["worktree", "add", "-q", path_str(&wt_second)?, "second"],
    )?;
    git(
        &large,
        &[
            "worktree",
            "add",
            "-q",
            "--orphan",
            "-b",
            "empty-orph",
            path_str(&wt_orphan)?,
        ],
    )?;

    // Auto-abbrev must be 8 chars and byte-identical to C Git (including orphan 8 zeros),
    // and core.abbrev=4 tests collision column-width alignment across 17k objects.
    for args in [
        &["worktree", "list"][..],
        &["worktree", "list", "--verbose"],
        &["worktree", "list", "--porcelain"],
        &["-c", "core.abbrev=4", "worktree", "list"],
    ] {
        same(&large, args)?;
    }
    let out = String::from_utf8(rgit(&large, &["worktree", "list"])?.stdout)?;
    assert!(
        out.contains(" 00000000 [empty-orph]"),
        "expected 8-char auto-abbrev on >16k packed objects, got:\n{out}"
    );
    Ok(())
}
