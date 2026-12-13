//! PWR-680. Independent graphs and object stores, with C Git as the oracle.
use crate::support::{Result, fixture, git, git_command, rgit, same};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::{TempDir, tempdir};

fn oid(p: &Path, rev: &str) -> Result<String> {
    Ok(String::from_utf8(git(p, &["rev-parse", rev])?.stdout)?
        .trim()
        .into())
}

fn dated(p: &Path, time: u32, args: &[&str]) -> Result {
    let date = format!("@{} +0000", 1767225600 + time);
    let out = git_command(p)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", date)
        .args(args)
        .output()?;
    assert!(out.status.success(), "{args:?}: {out:?}");
    Ok(())
}

fn commit(p: &Path, time: u32, file: &str) -> Result {
    fs::write(p.join(file), format!("version {time}\n"))?;
    git(p, &["add", file])?;
    dated(p, time, &["commit", "-m", file])
}

// A merge with an unchanged path on each side. The two sibling tips are
// timestamped independently so ordering is observable on every platform.
fn graph(hash: &str, refs: &str) -> Result<TempDir> {
    let repo = tempdir()?;
    let p = repo.path();
    git(
        p,
        &[
            "init",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ],
    )?;
    fs::create_dir(p.join("sub"))?;
    commit(p, 0, "sub/base")?;
    git(p, &["tag", "base"])?;
    commit(p, 1, "noise")?;
    git(p, &["checkout", "-b", "topic"])?;
    commit(p, 2, "sub/file")?;
    commit(p, 3, "more")?;
    git(p, &["checkout", "main"])?;
    commit(p, 4, "local")?;
    dated(p, 5, &["merge", "--no-ff", "-m", "join", "topic"])?;
    git(p, &["tag", "-a", "-m", "joined", "v1"])?;
    commit(p, 6, "last")?;
    Ok(repo)
}

// upstream=t6010
// upstream=t6099
#[test]
fn bases_after_one_side_runs_out() -> Result {
    let repo = graph("sha1", "files")?;
    let p = repo.path();
    git(p, &["checkout", "-b", "fork", "main~3"])?;
    commit(p, 20, "forked")?;
    for indexed in [false, true] {
        if indexed {
            git(p, &["commit-graph", "write", "--reachable"])?;
        }
        for args in [
            &["merge-base", "--all", "main", "fork"][..],
            &["merge-base", "--octopus", "main", "topic", "fork"],
            &[
                "merge-base",
                "--independent",
                "base",
                "fork",
                "topic",
                "main",
                "fork",
            ],
            &["merge-base", "--is-ancestor", "topic", "main"],
            &["merge-base", "--is-ancestor", "fork", "main"],
            &["merge-base", "--fork-point", "topic", "main"],
            &["show-branch", "--merge-base", "main", "fork", "topic"],
            &[
                "show-branch",
                "--independent",
                "base",
                "fork",
                "topic",
                "main",
            ],
            &["name-rev", "topic", "main", "main~1"],
            &["describe", "main"],
            &["describe", "--contains", "main~1", "main~2", "topic"],
        ] {
            same(p, args)?;
        }
    }
    Ok(())
}

fn remove_object(p: &Path, id: &str) -> Result {
    fs::remove_file(p.join(".git/objects").join(&id[..2]).join(&id[2..]))?;
    Ok(())
}

// upstream=t6011
#[test]
fn broken_parent_is_fatal_with_and_without_graph() -> Result {
    let repo = graph("sha1", "files")?;
    let p = repo.path();
    git(p, &["commit-graph", "write", "--reachable"])?;
    remove_object(p, &oid(p, "topic~1")?)?;
    for graph in ["true", "false"] {
        git(p, &["config", "core.commitGraph", graph])?;
        let args = ["rev-list", "--all"];
        // A cached C Git graph can hide the missing parent. ADR 0002
        // requires both rgit paths to match the physical object walk.
        let expected = git_command(p)
            .args(["-c", "core.commitGraph=false"])
            .args(args)
            .output()?;
        let actual = rgit(p, &args)?;
        assert!(actual.stdout.is_empty());
        assert!(!expected.status.success());
        assert_eq!(actual.status.code(), expected.status.code());
        assert!(!actual.stderr.is_empty());
    }
    Ok(())
}

// upstream=t6013
// upstream=t6110
#[test]
fn rewritten_parents_and_boundary_order() -> Result {
    let repo = graph("sha256", "reftable")?;
    let p = repo.path();
    for range in ["main", "base..main", "main~2..main"] {
        for mode in ["--full-history", "--simplify-merges"] {
            for reverse in [false, true] {
                let mut args = vec!["rev-list", "--parents", mode, "--boundary"];
                if reverse {
                    args.push("--reverse");
                }
                args.extend([range, "--", "sub"]);
                same(p, &args)?;
            }
        }
        same(
            p,
            &[
                "rev-list",
                "--first-parent",
                "--boundary",
                "--parents",
                range,
            ],
        )?;
    }
    same(p, &["rev-list", "--parents", "--boundary", "-2", "main"])?;
    same(p, &["rev-list", "--parents", "--boundary", "main~1^!"])?;
    Ok(())
}

// upstream=t6014
#[test]
fn all_includes_detached_head_after_packing() -> Result {
    let repo = fixture("sha1")?;
    let p = repo.path();
    git(p, &["checkout", "--detach"])?;
    commit(p, 50, "detached")?;
    same(p, &["rev-list", "--all"])?;
    git(p, &["repack", "-ad"])?;
    same(p, &["rev-list", "--all"])?;
    same(p, &["rev-parse", "--all"])?;
    same(p, &["rev-list", "--no-walk", "--all"])?;
    same(p, &["rev-list", "--graph", "--no-walk", "HEAD"])?;
    Ok(())
}

// upstream=t6018
// upstream=t6021
#[test]
fn ordered_ref_patterns_and_hidden_namespaces() -> Result {
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let repo = graph(hash, refs)?;
        let p = repo.path();
        git(p, &["branch", "area/old", "base"])?;
        git(p, &["update-ref", "refs/remotes/up/main", "main~2"])?;
        git(p, &["update-ref", "refs/remotes/up/topic", "topic"])?;
        for cmd in ["rev-parse", "rev-list"] {
            for opts in [
                &["--branches=area"][..],
                &["--branches=ma*"],
                &["--tags=v?"],
                &["--glob=heads"],
                &["--glob=refs/heads/area/"],
                &["--glob=missing"],
                &[
                    "--exclude=area/*",
                    "--exclude=topic",
                    "--branches",
                    "--tags",
                ],
                &["--exclude=up/main", "--remotes=up/*"],
                &["--exclude=refs/heads/*", "--all", "--branches"],
                &["--exclude=refs/tags/*", "--glob=refs/*"],
            ] {
                same(p, &[&[cmd][..], opts].concat())?;
            }
            for scope in ["fetch", "receive", "uploadpack"] {
                let flag = format!("--exclude-hidden={scope}");
                let rule = format!("{scope}.hideRefs=!refs/heads/topic");
                for selector in ["--all", "--glob=heads/*"] {
                    same(
                        p,
                        &[
                            "-c",
                            "transfer.hideRefs=refs/heads/",
                            "-c",
                            &rule,
                            cmd,
                            &flag,
                            selector,
                        ],
                    )?;
                }
                same(
                    p,
                    &[
                        "-c",
                        "transfer.hideRefs=refs/remotes",
                        cmd,
                        "--all",
                        &flag,
                        "--not",
                        "--all",
                    ],
                )?;
                for bad in [
                    "--tags",
                    "--branches",
                    "--remotes",
                    "--branches=area",
                    &flag,
                ] {
                    same(p, &[cmd, &flag, bad])?;
                }
            }
            same(p, &[cmd, "--exclude-hidden=invalid", "--all"])?;
        }
        same(p, &["rev-parse", "--symbolic", "--glob=heads/*", "--tags"])?;
        same(p, &["rev-list", "--ignore-missing", "absent"])?;
        same(p, &["rev-list", "--glob=missing", "-0"])?;
    }
    Ok(())
}

// upstream=t6040
#[test]
fn tracking_counts_follow_custom_fetch_destinations() -> Result {
    let repo = graph("sha1", "files")?;
    let p = repo.path();
    git(p, &["remote", "add", "origin", "."])?;
    git(
        p,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/cache/*",
        ],
    )?;
    git(p, &["update-ref", "refs/remotes/cache/main", "main~2"])?;
    git(p, &["branch", "--set-upstream-to=cache/main", "main"])?;
    for selector in ["@{upstream}", "main@{u}", "@{push}"] {
        same(p, &["rev-parse", "--symbolic-full-name", selector])?;
        same(
            p,
            &[
                "rev-list",
                "--left-right",
                "--count",
                &format!("{selector}...topic"),
            ],
        )?;
    }
    Ok(())
}

// upstream=t6050
#[test]
fn replaced_edges_and_original_object_identity() -> Result {
    let repo = graph("sha256", "files")?;
    let p = repo.path();
    git(p, &["replace", "--graft", "main~1", "base"])?;
    for args in [
        &["rev-list", "--objects", "main"][..],
        &["rev-parse", "main~2", "main~1^@"],
        &["--no-replace-objects", "rev-list", "--objects", "main"],
        &["--no-replace-objects", "rev-parse", "main~2"],
        &["-c", "core.useReplaceRefs=false", "rev-list", "main"],
    ] {
        same(p, args)?;
    }
    git(p, &["config", "core.useReplaceRefs", "false"])?;
    same(p, &["rev-list", "main"])?;
    Ok(())
}

// upstream=t6101
#[test]
fn parent_sets_preserve_spelling_and_verify_cardinality() -> Result {
    let repo = graph("sha1", "files")?;
    let p = repo.path();
    git(p, &["repack", "-ad"])?;
    for rev in [
        "base^@",
        "base^!",
        "HEAD^@",
        "HEAD~1^@",
        "HEAD~1^!",
        "HEAD~1^-",
        "HEAD~1^-2",
        "HEAD~1^-02",
        "HEAD~1^2^0",
        "v1^!",
        "main~2..topic",
        "topic...main",
    ] {
        same(p, &["rev-parse", rev])?;
        same(p, &["rev-parse", "--symbolic", rev])?;
        same(p, &["rev-parse", "--verify", rev])?;
        same(p, &["rev-list", "--count", rev])?;
    }
    same(p, &["rev-list", "main", "--not", "topic..main~2"])?;
    same(p, &["rev-parse", "--symbolic", "--not", "topic..main"])?;
    same(p, &["rev-parse", "--symbolic-full-name", "v1^!"])?;
    for rev in [
        "HEAD^-0",
        "HEAD^-2",
        "HEAD^-oops",
        "HEAD^@^",
        "HEAD^!^2",
        "HEAD^+1",
        "HEAD^999999999999999999999",
        "HEAD~1^-999999999999999999999",
    ] {
        same(p, &["rev-parse", rev])?;
    }
    Ok(())
}

// upstream=t6022
#[test]
fn absent_objects_are_reported_once_with_context() -> Result {
    for (expr, info) in [
        ("HEAD:sub/file", " path=sub/file type=blob"),
        ("HEAD:sub", " path=sub type=tree"),
        ("HEAD^{tree}", " type=tree"),
        ("HEAD~2", " type=commit"),
        ("HEAD", ""),
    ] {
        let repo = graph("sha1", "files")?;
        let p = repo.path();
        let id = oid(p, expr)?;
        remove_object(p, &id)?;
        for action in ["allow-any", "print"] {
            same(
                p,
                &[
                    "rev-list",
                    "--objects",
                    "--no-object-names",
                    &format!("--missing={action}"),
                    "HEAD",
                ],
            )?;
        }
        // Older comparison installations lack --missing-only. Check the
        // known missing ID even where a differential oracle is unavailable.
        let args = [
            "rev-list",
            "--objects",
            "--missing=print-info",
            "--missing-only",
            "HEAD",
        ];
        let out = rgit(p, &args)?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, format!("{id}{info}\n").as_bytes());
        if git_command(p).args(args).output()?.status.success() {
            same(p, &args)?;
            same(
                p,
                &[
                    "rev-list",
                    "--objects",
                    "-z",
                    "--missing=print-info",
                    "--missing-only",
                    "HEAD",
                ],
            )?;
            for bad in ["--count", "--disk-usage"] {
                same(
                    p,
                    &[
                        "rev-list",
                        "--objects",
                        "--missing=print",
                        "--missing-only",
                        bad,
                        "HEAD",
                    ],
                )?;
            }
            same(p, &["rev-list", "--objects", "--missing-only", "HEAD"])?;
        }
    }
    Ok(())
}

// upstream=t6100
// upstream=t6601
#[test]
fn object_paths_and_first_discovery_in_commit_order() -> Result {
    let repo = graph("sha256", "files")?;
    let p = repo.path();
    git(p, &["mv", "sub/file", "renamed file"])?;
    dated(p, 8, &["commit", "-m", "move"])?;
    git(p, &["rm", "sub/base"])?;
    dated(p, 9, &["commit", "-m", "remove"])?;
    for tip in [
        "HEAD",
        "v1",
        "topic..main",
        "HEAD^{tree}",
        "HEAD:renamed file",
    ] {
        same(p, &["rev-list", "--objects", tip])?;
        same(p, &["rev-list", "--objects", "--in-commit-order", tip])?;
        same(p, &["rev-list", "--objects", "--no-object-names", tip])?;
    }
    Ok(())
}

fn pipe(mut command: Command, args: &[&str], data: &[u8]) -> Result<Vec<u8>> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("missing stdin")?.write_all(data)?;
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "{args:?}: {out:?}");
    Ok(out.stdout)
}

// upstream=t6102
#[test]
fn traversal_obeys_the_kind_declared_by_tree_edges() -> Result {
    let repo = fixture("sha1")?;
    let p = repo.path();
    for (mode, target) in [
        ("40000", "HEAD:file.txt"),
        ("40000", "HEAD"),
        ("100644", "HEAD^{tree}"),
        ("100644", "HEAD"),
    ] {
        let mut data = format!("{mode} entry\0").into_bytes();
        let hex = oid(p, target)?;
        for pos in (0..hex.len()).step_by(2) {
            data.push(u8::from_str_radix(&hex[pos..pos + 2], 16)?);
        }
        let tree = String::from_utf8(pipe(
            git_command(p),
            &["hash-object", "-w", "--literally", "-t", "tree", "--stdin"],
            &data,
        )?)?;
        let commit =
            String::from_utf8(git(p, &["commit-tree", tree.trim(), "-m", "edge"])?.stdout)?;
        let args = ["rev-list", "--objects", commit.trim()];
        if mode == "40000" {
            let expected = git_command(p).args(args).output()?;
            assert!(!expected.status.success());
            let actual = rgit(p, &args)?;
            assert_eq!(actual.status.code(), expected.status.code());
            assert!(!actual.stderr.is_empty());
        } else {
            same(p, &args)?;
        }
    }
    Ok(())
}

// upstream=t6113
#[test]
fn bitmap_filters_preserve_provided_objects() -> Result {
    let repo = graph("sha1", "files")?;
    let p = repo.path();
    git(p, &["repack", "-adb"])?;
    for filter in [
        "blob:none",
        "blob:limit=8",
        "tree:0",
        "tree:1",
        "object:type=tree",
        "object:type=blob",
        "object:type=commit",
        "object:type=tag",
    ] {
        let opt = format!("--filter={filter}");
        for tip in ["main", "--all"] {
            same(
                p,
                &["rev-list", "--use-bitmap-index", "--objects", &opt, tip],
            )?;
            same(p, &["rev-list", "--objects", &opt, tip])?;
        }
    }
    for tip in ["HEAD:last", "HEAD^{tree}"] {
        same(
            p,
            &[
                "rev-list",
                "--objects",
                "--filter=tree:0",
                "--filter-provided-objects",
                tip,
            ],
        )?;
    }
    same(
        p,
        &[
            "rev-list",
            "--objects",
            "--no-object-names",
            "--use-bitmap-index",
            "--all",
            "--unpacked",
        ],
    )?;
    Ok(())
}

// upstream=t6114
#[test]
fn kept_packs_cut_commits_but_unpacked_also_skips_blobs() -> Result {
    let repo = graph("sha256", "files")?;
    let p = repo.path();
    git(p, &["repack", "-ad"])?;
    let mut marked = 0;
    for entry in fs::read_dir(p.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "pack") {
            fs::write(path.with_extension("keep"), b"preserved\n")?;
            marked += 1;
        }
    }
    assert_eq!(marked, 1);
    commit(p, 8, "fresh")?;
    for midx in [false, true] {
        if midx {
            git(p, &["repack", "-d"])?;
            git(p, &["multi-pack-index", "write"])?;
            git(p, &["config", "core.multiPackIndex", "true"])?;
        }
        for mode in ["--no-kept-objects", "--unpacked"] {
            for tip in ["--all", "main", "main^", "v1"] {
                same(
                    p,
                    &["rev-list", "--objects", "--no-object-names", mode, tip],
                )?;
            }
        }
    }
    Ok(())
}

// upstream=t6600
#[test]
fn reachability_and_maximal_tips_across_graph_layers() -> Result {
    let repo = graph("sha1", "files")?;
    let p = repo.path();
    for version in ["1", "2"] {
        git(p, &["config", "commitGraph.generationVersion", version])?;
        git(p, &["commit-graph", "write", "--reachable"])?;
        for mode in [
            "--topo-order",
            "--date-order",
            "--ancestry-path",
            "--first-parent",
        ] {
            same(p, &["rev-list", mode, "base..main"])?;
        }
        for mode in ["--cherry-pick", "--cherry-mark"] {
            same(p, &["rev-list", "--left-right", mode, "topic...main~2"])?;
        }
        let args = ["rev-list", "--maximal-only", "--stdin"];
        let input = b"topic\nbase\nmain~2\ntopic~1\n";
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(p)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", p.join("no-config"));
        let actual = pipe(cmd, &args, input)?;
        if git_command(p)
            .args(["rev-list", "--maximal-only", "main"])
            .output()?
            .status
            .success()
        {
            assert_eq!(actual, pipe(git_command(p), &args, input)?);
            same(
                p,
                &[
                    "rev-list",
                    "--maximal-only",
                    "--first-parent",
                    "--exclude-first-parent-only",
                    "main",
                    "topic",
                    "^base",
                ],
            )?;
        } else {
            assert_eq!(
                actual,
                git(p, &["merge-base", "--independent", "main~2", "topic"])?.stdout
            );
        }
    }
    Ok(())
}
