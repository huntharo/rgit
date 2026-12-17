//! Clean-room differential and recovery cases for Wave 6-C commands.
#[allow(unused_imports)]
use crate::support;

use std::fs;
use std::path::Path;
use std::process::Output;

use support::{Result, git, git_command, rgit, same};

fn fixture(hash: &str, backend: &str) -> Result<Option<tempfile::TempDir>> {
    let root = tempfile::tempdir()?;
    let out = git_command(root.path())
        .args([
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ])
        .output()?;
    if !out.status.success()
        && std::env::var_os("CI").is_none()
        && String::from_utf8_lossy(&out.stderr).contains("unknown option")
    {
        if backend == "reftable" {
            eprintln!("SKIP C Git lacks reftable support for {hash}");
            return Ok(None);
        }
        git(
            root.path(),
            &["init", "-qb", "main", "--object-format", hash],
        )?;
    } else {
        assert!(out.status.success(), "{hash}/{backend}: {out:?}");
    }
    Ok(Some(root))
}

fn text(output: Output) -> Result<String> {
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

fn commit(root: &Path, tree: &str, parents: &[&str], time: u64, title: &str) -> Result<String> {
    let mut command = git_command(root);
    command
        .env("GIT_COMMITTER_DATE", format!("@{time} +0000"))
        .args(["commit-tree", tree, "-m", title]);
    for parent in parents {
        command.args(["-p", parent]);
    }
    let output = command.output()?;
    assert!(output.status.success(), "{output:?}");
    text(output)
}

#[test]
fn describe_counts_shared_parent_seen_before_tag_under_clock_skew() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(root) = fixture(hash, backend)? else {
                continue;
            };
            let root = root.path();
            let tree = text(git(root, &["write-tree"])?)?;
            let base = commit(root, &tree, &[], 1_000_000_004, "shared parent")?;
            let tag = commit(root, &tree, &[&base], 1_000_000_001, "tagged")?;
            let other = commit(root, &tree, &[&base], 1_000_000_005, "other")?;
            let tip = commit(root, &tree, &[&other, &tag], 1_000_000_006, "merge")?;
            git(root, &["update-ref", "refs/heads/main", &tip])?;
            git(root, &["tag", "v1", &tag])?;
            let args = ["describe", "--tags", "--abbrev=12", "--match=v*"];
            let expected = format!("v1-3-g{}", &tip[..12]);
            assert_eq!(text(git(root, &args)?)?, expected, "{hash}/{backend}");
            same(root, &args)?;
            same(root, &["rev-list", "--first-parent", "HEAD"])?;
            same(
                root,
                &["rev-list", "--objects", "--left-right", "v1...HEAD"],
            )?;
        }
    }
    Ok(())
}

#[test]
fn sparse_cone_rejects_indexed_file_without_changing_projection() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(root) = fixture(hash, backend)? else {
                continue;
            };
            let root = root.path();
            fs::create_dir(root.join("app"))?;
            fs::write(root.join("app/leaf"), b"keep\n")?;
            git(root, &["add", "app/leaf"])?;
            git(root, &["commit", "-qm", "initial projection"])?;
            let id = text(git(root, &["rev-parse", "HEAD"])?)?;
            let entry = format!("160000,{id},module");
            git(root, &["update-index", "--add", "--cacheinfo", &entry])?;
            let index = fs::read(root.join(".git/index"))?;
            for path in ["app/leaf", "module"] {
                let args = ["sparse-checkout", "set", "--cone", path];
                let oracle = git_command(root).args(args).output()?;
                assert_eq!(oracle.status.code(), Some(128), "{oracle:?}");
                let output = rgit(root, &args)?;
                assert_eq!(
                    output.status.code(),
                    Some(128),
                    "{hash}/{backend}/{path}: {output:?}"
                );
                assert_eq!(fs::read(root.join("app/leaf"))?, b"keep\n");
                assert_eq!(fs::read(root.join(".git/index"))?, index);
                assert!(!root.join(".git/info/sparse-checkout").exists());
                assert!(!root.join(".git/rgit-sparse-checkout").exists());
            }
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn sparse_journal_recovers_aborted_writers_across_ref_backends() -> Result {
    use std::process::Command;

    const CUTS: [(&str, bool); 7] = [
        ("sparse-checkout.prepared", false),
        ("sparse-checkout.journaled", true),
        ("checkout.after-leaf", true),
        ("sparse-checkout.worktree", true),
        ("sparse-checkout.patterns", true),
        ("sparse-checkout.config", true),
        ("sparse-checkout.index", true),
    ];
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(expected) = fixture(hash, backend)? else {
                continue;
            };
            let index_state = |root: &Path| -> Result<Vec<u8>> {
                Ok(git(root, &["ls-files", "-t", "-z"])?.stdout)
            };
            let seed = |root: &Path| -> Result {
                for name in ["app", "docs"] {
                    fs::create_dir(root.join(name))?;
                    fs::write(root.join(name).join("tracked"), name)?;
                }
                git(root, &["add", "app", "docs"])?;
                git(root, &["commit", "-qm", "projection fixture"])?;
                Ok(())
            };
            seed(expected.path())?;
            let initial = index_state(expected.path())?;
            git(expected.path(), &["sparse-checkout", "set", "app"])?;
            let projected = index_state(expected.path())?;

            for (point, journaled) in CUTS {
                let Some(actual) = fixture(hash, backend)? else {
                    return Err("C Git ref format availability changed during the test".into());
                };
                let root = actual.path();
                seed(root)?;
                let gitdir = root.join(".git");
                let journal = gitdir.join("rgit-sparse-checkout");
                let untracked = root.join("docs/untracked");
                fs::write(&untracked, b"preserve")?;
                let crashed = Command::new(env!("CARGO_BIN_EXE_rgit"))
                    .env("RGIT_FAILPOINT", point)
                    .arg("-C")
                    .arg(root)
                    .args(["sparse-checkout", "set", "app"])
                    .output()?;
                assert!(!crashed.status.success(), "{hash}/{backend}/{point}");
                assert_ne!(crashed.status.code(), Some(128), "{crashed:?}");
                assert_eq!(journal.try_exists()?, journaled, "{hash}/{backend}/{point}");
                let operation_lock = gitdir.join("rgit-sparse-checkout-operation.lock");
                assert!(!operation_lock.exists());
                let live_writer =
                    fs::File::open(gitdir.join(".guard-rgit-sparse-checkout-operation"))?;
                live_writer.try_lock()?;
                let args = if journaled {
                    &["sparse-checkout", "reapply"][..]
                } else {
                    assert_eq!(index_state(root)?, initial);
                    assert_eq!(fs::read(root.join("docs/tracked"))?, b"docs");
                    &["sparse-checkout", "set", "app"][..]
                };
                assert_eq!(rgit(root, args)?.status.code(), Some(128));
                live_writer.unlock()?;
                drop(live_writer);
                for name in [
                    "index.lock",
                    "config.lock",
                    "config.worktree.lock",
                    "info/sparse-checkout.lock",
                ] {
                    let path = gitdir.join(name);
                    if path.try_exists()? {
                        fs::remove_file(path)?;
                    }
                }
                let output = rgit(root, args)?;
                assert!(
                    output.status.success(),
                    "{hash}/{backend}/{point}: {output:?}"
                );
                assert!(!journal.try_exists()?);
                assert!(!root.join("docs/tracked").try_exists()?);
                assert_eq!(fs::read(untracked)?, b"preserve");
                assert_eq!(fs::read(root.join("app/tracked"))?, b"app");
                assert_eq!(index_state(root)?, projected, "{hash}/{backend}/{point}");
                git(root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn submodule_status_checks_parent_initialization_for_present_checkout() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(parent) = fixture(hash, backend)? else {
                continue;
            };
            let Some(child) = fixture(hash, backend)? else {
                continue;
            };
            git(child.path(), &["commit", "--allow-empty", "-qm", "module"])?;
            git(child.path(), &["tag", "module-release"])?;
            let id = text(git(child.path(), &["rev-parse", "HEAD"])?)?;
            let root = parent.path();
            fs::create_dir(root.join("dep"))?;
            fs::rename(child.path().join(".git"), root.join("dep/.git"))?;
            fs::write(
                root.join(".gitmodules"),
                b"[submodule \"custom-name\"]\n\tpath = dep\n\turl = ./dep\n",
            )?;
            git(root, &["add", ".gitmodules"])?;
            git(
                root,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{id},dep"),
                ],
            )?;
            git(root, &["commit", "-qm", "parent"])?;
            let args = ["submodule", "status", "--recursive"];
            assert_eq!(git(root, &args)?.stdout.first(), Some(&b'-'));
            same(root, &args)?;
            git(root, &["submodule", "init"])?;
            assert_eq!(git(root, &args)?.stdout.first(), Some(&b' '));
            same(root, &args)?;
            git(
                &root.join("dep"),
                &["commit", "--allow-empty", "-qm", "changed"],
            )?;
            assert_eq!(git(root, &args)?.stdout.first(), Some(&b'+'));
            same(root, &args)?;
            git(root, &["config", "submodule.custom-name.active", "false"])?;
            assert_eq!(git(root, &args)?.stdout.first(), Some(&b'-'));
            same(root, &args)?;
            git(root, &["config", "--unset", "submodule.custom-name.active"])?;
            assert_eq!(git(root, &args)?.stdout.first(), Some(&b'+'));
            same(root, &args)?;
            git(root, &["config", "submodule.active", "another"])?;
            assert_eq!(git(root, &args)?.stdout.first(), Some(&b'-'));
            same(root, &args)?;
            git(root, &["config", "--add", "submodule.active", "dep"])?;
            assert_eq!(git(root, &args)?.stdout.first(), Some(&b'+'));
            same(root, &args)?;
        }
    }
    Ok(())
}

#[test]
fn rev_parse_mixed_queries_match_git_in_linked_worktrees() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(root) = fixture(hash, backend)? else {
                continue;
            };
            let root = root.path();
            git(root, &["commit", "--allow-empty", "-qm", "base"])?;
            fs::create_dir(root.join("nested"))?;
            let args = [
                "rev-parse",
                "--git-dir",
                "--git-common-dir",
                "--show-prefix",
                "--show-object-format",
                "--show-ref-format",
                "HEAD",
            ];
            same(root, &args)?;
            same(&root.join("nested"), &args)?;
            if backend == "files" {
                let linked = tempfile::tempdir()?;
                let path = linked.path().to_str().ok_or("linked fixture path")?;
                git(root, &["worktree", "add", "--detach", path, "HEAD"])?;
                same(linked.path(), &args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn describe_selects_winner_before_finishing_distance_at_candidate_limit() -> Result {
    let Some(root) = fixture("sha1", "files")? else {
        return Err("files fixture unavailable".into());
    };
    let root = root.path();
    let tree = text(git(root, &["write-tree"])?)?;
    let graph: &[(u64, &[usize])] = &[
        (48, &[]),
        (378, &[0]),
        (159, &[1, 0]),
        (21, &[1]),
        (0, &[3, 2]),
        (174, &[3, 2, 4]),
        (15, &[0, 2, 5]),
        (6, &[5]),
        (21, &[3, 7]),
        (177, &[3, 7, 8]),
        (351, &[3, 9]),
        (75, &[0, 6]),
        (225, &[10]),
        (381, &[4, 9]),
        (21, &[12, 11, 13]),
    ];
    let mut ids = Vec::<String>::new();
    for (i, (date, links)) in graph.iter().enumerate() {
        let parents: Vec<_> = links.iter().map(|&id| ids[id].as_str()).collect();
        ids.push(commit(
            root,
            &tree,
            &parents,
            1_000_000_000 + date,
            &format!("node {i}"),
        )?);
        if i != 0 && i < graph.len() - 1 {
            git(root, &["tag", &format!("v{i:02}"), &ids[i]])?;
        }
    }
    let tip = ids.last().ok_or("missing DAG tip")?;
    let args = ["describe", "--tags", "--abbrev=12", tip];
    assert_eq!(text(git(root, &args)?)?, format!("v12-8-g{}", &tip[..12]));
    same(root, &args)
}

#[test]
fn rev_list_symmetric_range_keeps_left_first_for_equal_dates() -> Result {
    let Some(root) = fixture("sha1", "files")? else {
        return Err("files fixture unavailable".into());
    };
    let root = root.path();
    let tree = text(git(root, &["write-tree"])?)?;
    let time = 1_000_000_000;
    let base = commit(root, &tree, &[], time, "base")?;
    for branch in ["left", "right"] {
        let parent = commit(root, &tree, &[&base], time, &format!("{branch} parent"))?;
        let tip = commit(root, &tree, &[&parent], time, branch)?;
        git(root, &["update-ref", &format!("refs/heads/{branch}"), &tip])?;
    }
    same(root, &["rev-list", "--left-right", "left...right"])?;
    same(root, &["rev-list", "--left-right", "right...left"])
}

#[test]
fn sparse_init_does_not_replace_existing_non_cone_patterns() -> Result {
    let Some(root) = fixture("sha1", "files")? else {
        return Err("files fixture unavailable".into());
    };
    let root = root.path();
    fs::create_dir(root.join("docs"))?;
    fs::write(root.join("docs/tracked"), b"keep\n")?;
    git(root, &["add", "docs/tracked"])?;
    git(root, &["commit", "-qm", "non-cone projection fixture"])?;
    git(
        root,
        &["sparse-checkout", "set", "--no-cone", "/docs/tracked"],
    )?;
    let sparse_file = root.join(".git/info/sparse-checkout");
    let index = root.join(".git/index");
    let config = root.join(".git/config");
    let patterns = fs::read(&sparse_file)?;
    let entries = fs::read(&index)?;
    let config_bytes = fs::read(&config)?;

    let args = ["sparse-checkout", "init", "--cone"];
    let actual = rgit(root, &args)?;
    assert_eq!(actual.status.code(), Some(128), "{actual:?}");
    assert_eq!(fs::read(&sparse_file)?, patterns);
    assert_eq!(fs::read(&index)?, entries);
    assert_eq!(fs::read(config)?, config_bytes);
    assert_eq!(fs::read(root.join("docs/tracked"))?, b"keep\n");

    git(root, &args)?;
    assert_eq!(fs::read(sparse_file)?, patterns);
    assert_eq!(fs::read(root.join("docs/tracked"))?, b"keep\n");
    Ok(())
}
