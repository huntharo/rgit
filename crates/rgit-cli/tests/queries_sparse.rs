//! C Git interoperability, independent reachability and sparse recovery oracles.
#[allow(unused_imports)]
use crate::lifecycle_support;
#[allow(unused_imports)]
use crate::support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Output, Stdio};

use support::{Result, git, git_command, rgit};

fn fixture(hash: &str, backend: &str) -> Result<Option<tempfile::TempDir>> {
    let tmp = tempfile::tempdir()?;
    let out = git_command(tmp.path())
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
            tmp.path(),
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
            ],
        )?;
    } else {
        assert!(out.status.success(), "{hash}/{backend}: {out:?}");
    }
    git(tmp.path(), &["config", "user.name", "Test"])?;
    git(
        tmp.path(),
        &["config", "user.email", "test@example.invalid"],
    )?;
    Ok(Some(tmp))
}

fn expect(root: &Path, args: &[&str], code: i32) -> Result<Output> {
    let out = rgit(root, args)?;
    assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
    Ok(out)
}

fn same(root: &Path, args: &[&str]) -> Result {
    let actual = rgit(root, args)?;
    let expected = git_command(root).args(args).output()?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {actual:?} vs {expected:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "{args:?}"
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

fn text(result: Output) -> Result<String> {
    Ok(String::from_utf8(result.stdout)?.trim_end().to_owned())
}

fn graph_commit(
    root: &Path,
    tree: &str,
    parents: &[&str],
    time: usize,
    message: &str,
) -> Result<String> {
    let mut command = git_command(root);
    command
        .env("GIT_COMMITTER_DATE", format!("@{time} +0000"))
        .args(["commit-tree", tree, "-m", message]);
    for parent in parents {
        command.args(["-p", parent]);
    }
    let out = command.output()?;
    assert!(out.status.success(), "{out:?}");
    text(out)
}

#[test]
fn queries_match_c_git_across_hashes_and_refs() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(tmp) = fixture(hash, backend)? else {
                continue;
            };
            let root = tmp.path();
            fs::write(root.join("tracked"), b"first\n")?;
            git(root, &["add", "tracked"])?;
            let tree = text(git(root, &["write-tree"])?)?;
            let base = graph_commit(root, &tree, &[], 1_000_000_000, "base")?;
            let left = graph_commit(root, &tree, &[&base], 1_000_000_003, "left")?;
            let right = graph_commit(root, &tree, &[&base], 1_000_000_002, "right")?;
            let merge = graph_commit(root, &tree, &[&left, &right], 1_000_000_005, "merge")?;
            let later = graph_commit(root, &tree, &[&merge], 1_000_000_007, "later")?;
            git(root, &["update-ref", "refs/heads/main", &later])?;
            git(root, &["update-ref", "refs/heads/side", &left])?;
            git(root, &["update-ref", "refs/remotes/origin/main", &right])?;
            git(root, &["tag", "-am", "tag", "v0", &base])?;
            git(root, &["tag", "v1-left", &left])?;
            git(root, &["tag", "v1-right", &right])?;
            git(root, &["tag", "-am", "newer base tag", "v2", &merge])?;
            git(root, &["worktree", "list"])?;
            fs::create_dir(root.join("inner"))?;
            if backend == "files" {
                git(root, &["pack-refs", "--all"])?;
            }
            git(root, &["repack", "-ad"])?;
            for args in [
                &["describe"][..],
                &["describe", "--match", "v0", "--abbrev=12"],
                &["describe", "--long", "--exact-match", "HEAD^"],
                &["describe", "--always", "--exact-match"],
                &["describe", "--tags", "--match", "v1-*"],
                &["describe", "--abbrev=0"],
                &["describe", "--abbrev=0", "--always", "--match=missing"],
                &["describe", "--dirty=-changed"],
                &["rev-list", "HEAD"],
                &["rev-list", "--all", "--reverse", "-n", "3", "--skip=1"],
                &["rev-list", "--objects", "--all"],
                &["rev-list", "--count", "--objects", "--all"],
                &["rev-list", "--merges", "--branches"],
                &["rev-list", "--no-merges", "--first-parent", "HEAD"],
                &["rev-list", "--count", "--tags"],
                &["rev-list", "--remotes"],
                &["rev-list", "v0..HEAD", "^side"],
                &["rev-list", "--left-right", "side...origin/main"],
                &["rev-list", "--left-right", "--count", "side...origin/main"],
                &["rev-list", "--objects", "v0..HEAD"],
                &["rev-list", "--objects", "refs/tags/v0"],
                &["rev-list", "--objects", "HEAD^{tree}"],
                &["rev-list", "--objects", "HEAD:tracked"],
                &["rev-list", "--left-right", "--objects", "--count", "HEAD"],
                &["rev-parse", "HEAD", "side~1", "v0^{}"],
                &[
                    "rev-parse",
                    "--show-object-format",
                    "--show-ref-format",
                    "--git-dir",
                    "--git-common-dir",
                    "--show-prefix",
                    "--is-inside-work-tree",
                    "--is-inside-git-dir",
                ],
                &["rev-parse", "--abbrev-ref", "HEAD", "side", "HEAD^"],
                &["rev-parse", "--short=11", "HEAD"],
                &["rev-parse", "--short=1", "HEAD"],
                &["rev-parse", "--short", "HEAD", "side"],
                &["rev-parse", "--verify", "^HEAD"],
                &["rev-parse", "--verify", "-q", "no-revision"],
                &["rev-parse", "--abbrev-ref=strict", "origin/main", "HEAD"],
                &["rev-parse", "--abbrev-ref=loose", "origin/main", "HEAD"],
                &[
                    "rev-parse",
                    "--symbolic-full-name",
                    "HEAD",
                    "@",
                    "^side",
                    "HEAD~0",
                    "v0",
                ],
                &["rev-parse", "--local-env-vars", "--is-shallow-repository"],
                &[
                    "rev-parse",
                    "--git-path",
                    "index",
                    "--git-path",
                    "objects",
                    "--show-cdup",
                ],
                &["symbolic-ref", "--short", "HEAD"],
                &["symbolic-ref", "-q", "refs/heads/side"],
            ] {
                same(root, args)?;
            }
            same(
                &root.join("inner"),
                &[
                    "rev-parse",
                    "--git-dir",
                    "--git-common-dir",
                    "--git-path",
                    "index",
                    "--show-cdup",
                    "--show-prefix",
                    "--is-inside-work-tree",
                    "--is-inside-git-dir",
                ],
            )?;
            if backend == "files" {
                same(
                    &root.join(".git/objects"),
                    &[
                        "rev-parse",
                        "--git-dir",
                        "--git-common-dir",
                        "--show-prefix",
                        "--show-cdup",
                        "--git-path",
                        "index",
                        "--is-inside-work-tree",
                        "--is-inside-git-dir",
                    ],
                )?;
                let linked = tempfile::tempdir()?;
                git(
                    root,
                    &[
                        "worktree",
                        "add",
                        "--detach",
                        linked.path().to_str().ok_or("linked path")?,
                        "side",
                    ],
                )?;
                same(
                    linked.path(),
                    &[
                        "rev-parse",
                        "--git-common-dir",
                        "--git-path",
                        "index",
                        "--git-path",
                        "objects/info",
                        "--git-path",
                        "logs/HEAD",
                        "--git-path",
                        "refs/worktree/topic",
                        "--git-path",
                        "info/sparse-checkout",
                        "--path-format=relative",
                        "--git-path",
                        "config",
                    ],
                )?;
            }
            expect(
                root,
                &[
                    "symbolic-ref",
                    "-m",
                    "record alias",
                    "refs/heads/alias",
                    "refs/heads/main",
                ],
                0,
            )?;
            assert_eq!(
                text(git(root, &["symbolic-ref", "refs/heads/alias"])?)?,
                "refs/heads/main"
            );
            assert_eq!(
                text(git(
                    root,
                    &["reflog", "show", "--format=%gs", "refs/heads/alias"]
                )?)?,
                "record alias"
            );
            expect(
                root,
                &["symbolic-ref", "refs/heads/alias2", "refs/heads/alias"],
                0,
            )?;
            same(root, &["symbolic-ref", "--short", "refs/heads/alias2"])?;
            expect(
                root,
                &["symbolic-ref", "refs/heads/main", "refs/heads/alias2"],
                128,
            )?;
            expect(root, &["symbolic-ref", "-d", "refs/heads/alias2"], 0)?;
            expect(root, &["symbolic-ref", "-d", "refs/heads/alias"], 0)?;
            same(root, &["symbolic-ref", "-q", "refs/heads/alias"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn rev_parse_quotes_without_discovery_and_detects_the_immediate_superproject() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    same(
        root,
        &[
            "rev-parse",
            "--sq-quote",
            "a b",
            "a'b!",
            "",
            "--",
            "trailing",
        ],
    )?;
    same(root, &["rev-parse", "--local-env-vars"])?;
    git(root, &["init", "-qb", "main"])?;
    for current in [
        root.to_path_buf(),
        root.join(".git"),
        root.join(".git/objects"),
    ] {
        same(
            &current,
            &["rev-parse", "--show-cdup", "--git-path", "HEAD"],
        )?;
        for format in ["--path-format=absolute", "--path-format=relative"] {
            same(
                &current,
                &["rev-parse", format, "--git-path", "info/../objects"],
            )?;
        }
    }
    let args = [
        "rev-parse",
        "--git-path",
        "index",
        "--git-path",
        "info/grafts",
        "--git-path",
        "objects/info",
    ];
    let objects = dunce::canonicalize(root.join(".git/objects"))?;
    let expected = git_command(root)
        .args(args)
        .env("GIT_INDEX_FILE", "custom.index")
        .env("GIT_GRAFT_FILE", "custom.grafts")
        .env("GIT_OBJECT_DIRECTORY", &objects)
        .output()?;
    let actual = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .args(args)
        .env("GIT_INDEX_FILE", "custom.index")
        .env("GIT_GRAFT_FILE", "custom.grafts")
        .env("GIT_OBJECT_DIRECTORY", &objects)
        .output()?;
    assert_eq!(actual.status.code(), expected.status.code());
    assert_eq!(actual.stdout, expected.stdout);
    let child = root.join("child");
    fs::create_dir(&child)?;
    git(&child, &["init", "-qb", "main"])?;
    git(&child, &["commit", "--allow-empty", "-qm", "child"])?;
    same(&child, &["rev-parse", "--show-superproject-working-tree"])?;
    git(root, &["add", "child"])?;
    same(&child, &["rev-parse", "--show-superproject-working-tree"])?;
    Ok(())
}

#[test]
fn seeded_revision_ranges_match_independent_ancestor_sets() -> Result {
    for hash in ["sha1", "sha256"] {
        let Some(tmp) = fixture(hash, "files")? else {
            continue;
        };
        let root = tmp.path();
        let tree = text(git(root, &["write-tree"])?)?;
        let mut state = 42u64;
        let mut next = |limit: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 32) as usize % limit
        };
        let mut ids: Vec<String> = Vec::new();
        let mut ancestors: Vec<BTreeSet<String>> = Vec::new();
        for i in 0..32 {
            let indices = if i == 0 {
                BTreeSet::new()
            } else {
                (0..=next(3)).map(|_| next(i)).collect()
            };
            let parents: Vec<_> = indices.iter().map(|&index| ids[index].as_str()).collect();
            let commit = graph_commit(
                root,
                &tree,
                &parents,
                1_000_000_000 + next(128),
                &format!("node {i}"),
            )?;
            let closure = indices
                .into_iter()
                .flat_map(|index| ancestors[index].iter().cloned())
                .chain(std::iter::once(commit.clone()))
                .collect();
            ancestors.push(closure);
            ids.push(commit);
        }
        for i in 0..20 {
            let a = next(ids.len());
            let b = next(ids.len());
            for symmetric in [false, true] {
                let dots = if symmetric { "..." } else { ".." };
                let range = format!("{}{dots}{}", ids[a], ids[b]);
                let expected: BTreeSet<_> = if symmetric {
                    ancestors[a]
                        .symmetric_difference(&ancestors[b])
                        .cloned()
                        .collect()
                } else {
                    ancestors[b].difference(&ancestors[a]).cloned().collect()
                };
                for output in [
                    expect(root, &["rev-list", &range], 0)?,
                    git(root, &["rev-list", &range])?,
                ] {
                    let actual: BTreeSet<_> = text(output)?.lines().map(str::to_owned).collect();
                    assert_eq!(actual, expected, "{hash} graph run {i}: {a}{dots}{b}");
                }
            }
        }
    }
    Ok(())
}

fn piped(root: &Path, args: &[&str], input: &[u8], ours: bool) -> Result<Output> {
    let mut command = if ours {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
        command.arg("-C").arg(root);
        command
    } else {
        git_command(root)
    };
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin pipe")?.write_all(input)?;
    Ok(child.wait_with_output()?)
}

#[test]
fn metadata_diagnostics_match_output_and_exit_codes() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(tmp) = fixture(hash, backend)? else {
                continue;
            };
            let root = tmp.path();
            fs::create_dir_all(root.join("nested/closed"))?;
            fs::write(root.join(".gitignore"), b"*.tmp\n!open.tmp\nclosed/\n")?;
            fs::write(root.join(".git/info/exclude"), b"info-file\n")?;
            fs::write(root.join("nested/.gitignore"), b"!ok.tmp\n")?;
            fs::write(
                root.join(".gitattributes"),
                b"*.rs text linguist=rust -diff\nplain !linguist\n",
            )?;
            fs::write(
                root.join("nested/.gitattributes"),
                b"*.rs linguist=nested\n",
            )?;
            fs::write(root.join("tracked.tmp"), b"tracked\n")?;
            git(root, &["add", "-f", "tracked.tmp", "nested/.gitattributes"])?;
            fs::remove_file(root.join("nested/.gitattributes"))?;
            for args in [
                &[
                    "check-ignore",
                    "-vn",
                    "--",
                    "open.tmp",
                    "nested/closed/ok.tmp",
                    "nothing",
                    "info-file",
                ][..],
                &["check-ignore", "-v", "tracked.tmp"],
                &["check-ignore", "-v", "--no-index", "tracked.tmp"],
                &["check-ignore", "-q", "missing"],
                &["check-ignore", "-z", "tracked.tmp"],
                &[
                    "check-attr",
                    "text",
                    "linguist",
                    "diff",
                    "--",
                    "a.rs",
                    "nested/a.rs",
                    "plain",
                ],
                &["check-attr", "-a", "a.rs"],
                &["check-attr", "--all", "-z", "a.rs"],
            ] {
                same(root, args)?;
            }
            same(
                &root.join("nested"),
                &["check-ignore", "-vn", "../open.tmp", "ok.tmp"],
            )?;
            expect(root, &["check-ignore", "../escape"], 128)?;
            // Unix accepts arbitrary pathname bytes. Windows lookups use
            // UTF-16, so use a representable non-ASCII pathname there.
            #[cfg(unix)]
            let nul_input = &b"abc\xff.tmp\0open.tmp\0plain\0"[..];
            #[cfg(not(unix))]
            let nul_input = "café.tmp\0open.tmp\0plain\0".as_bytes();
            for (args, input) in [
                (&["check-ignore", "-vz", "--stdin"][..], nul_input),
                (
                    &["check-ignore", "-vn", "--stdin"][..],
                    &b"\"quoted\\040xx.tmp\"\nplain\n"[..],
                ),
                (
                    &["check-attr", "-z", "--stdin", "text"][..],
                    &b"nested/a.rs\0plain\0"[..],
                ),
            ] {
                let actual = piped(root, args, input, true)?;
                let expected = piped(root, args, input, false)?;
                assert_eq!(
                    actual.status.code(),
                    expected.status.code(),
                    "{actual:?} vs {expected:?}"
                );
                assert_eq!(actual.stdout, expected.stdout, "{args:?}");
            }
        }
    }
    Ok(())
}

fn sparse_fixture(root: &Path) -> Result {
    for path in [
        "app/src",
        "app/test",
        "docs/mapped",
        "docs/deep",
        "other/lib",
    ] {
        fs::create_dir_all(root.join(path).parent().ok_or("parent")?)?;
        let contents = if path == "docs/mapped" {
            vec![b'x'; 8192]
        } else {
            path.as_bytes().to_vec()
        };
        fs::write(root.join(path), contents)?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "tree"])?;
    Ok(())
}

type ProjectionSnapshot = BTreeMap<String, (bool, Option<Vec<u8>>)>;

fn projection(root: &Path) -> Result<ProjectionSnapshot> {
    let mut files = BTreeMap::new();
    for line in text(git(root, &["ls-files", "-t"])?)?.lines() {
        let (flag, path) = line.split_once(' ').ok_or("ls-files output")?;
        let bytes = match fs::read(root.join(path)) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        files.insert(path.to_owned(), (flag == "S", bytes));
    }
    Ok(files)
}

#[test]
fn sparse_checkout_matches_c_git_index_and_worktree_projection() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(actual) = fixture(hash, backend)? else {
                continue;
            };
            let Some(expected) = fixture(hash, backend)? else {
                continue;
            };
            sparse_fixture(actual.path())?;
            sparse_fixture(expected.path())?;
            for args in [
                &["sparse-checkout", "init"][..],
                &["sparse-checkout", "set", "app"],
                &["sparse-checkout", "add", "other"],
                &[
                    "sparse-checkout",
                    "set",
                    "--no-cone",
                    "/docs/",
                    "!/docs/deep",
                ],
                &["sparse-checkout", "add", "/other/"],
                &["sparse-checkout", "reapply"],
                &["sparse-checkout", "disable"],
            ] {
                expect(actual.path(), args, 0)?;
                git(expected.path(), args)?;
                assert_eq!(
                    projection(actual.path())?,
                    projection(expected.path())?,
                    "{hash}/{backend}: {args:?}"
                );
                assert!(
                    git(actual.path(), &["status", "--porcelain"])?
                        .stdout
                        .is_empty()
                );
                assert!(
                    git(actual.path(), &["diff", "--cached", "--name-only"])?
                        .stdout
                        .is_empty()
                );
                if !args.contains(&"disable") {
                    same(actual.path(), &["sparse-checkout", "list"])?;
                }
                git(actual.path(), &["fsck", "--strict"])?;
            }
            let root = actual.path();
            fs::write(root.join("docs/mapped"), b"dirty")?;
            let before = projection(root)?;
            expect(root, &["sparse-checkout", "set", "app"], 128)?;
            assert_eq!(projection(root)?, before);
            assert!(!root.join(".git/rgit-sparse-checkout").exists());
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn sparse_checkout_recovers_each_publication_boundary_from_fresh_process() -> Result {
    for hash in ["sha1", "sha256"] {
        for (phase, abort) in [
            ("sparse-checkout.prepared", false),
            ("sparse-checkout.journaled", false),
            ("checkout.after-leaf", true),
            ("sparse-checkout.worktree", false),
            ("sparse-checkout.patterns", false),
            ("sparse-checkout.config", false),
            ("sparse-checkout.index", false),
        ] {
            let Some(tmp) = fixture(hash, "files")? else {
                continue;
            };
            let root = tmp.path();
            sparse_fixture(root)?;
            let initial = projection(root)?;
            let signal = if abort {
                phase.to_owned()
            } else {
                format!("{phase}:error")
            };
            let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .env("RGIT_FAILPOINT", signal)
                .arg("-C")
                .arg(root)
                .args(["sparse-checkout", "set", "app"])
                .output()?;
            assert!(!out.status.success(), "{hash}/{phase}: {out:?}");
            let gitdir = root.join(".git");
            let journal = gitdir.join("rgit-sparse-checkout");
            assert_eq!(journal.exists(), phase != "sparse-checkout.prepared");
            let locks = [
                "config.lock",
                "index.lock",
                "config.worktree.lock",
                "info/sparse-checkout.lock",
                "rgit-sparse-checkout-operation.lock",
            ];
            if abort {
                let held = fs::read(gitdir.join(locks[1]))?;
                expect(root, &["sparse-checkout", "reapply"], 128)?;
                assert_eq!(fs::read(gitdir.join(locks[1]))?, held);
                for lock in locks {
                    fs::remove_file(gitdir.join(lock))?;
                }
            }
            if !journal.exists() {
                assert_eq!(projection(root)?, initial);
                expect(root, &["sparse-checkout", "set", "app"], 0)?;
            } else {
                expect(root, &["sparse-checkout", "reapply"], 0)?;
            }
            assert!(!journal.exists());
            assert_eq!(text(expect(root, &["sparse-checkout", "list"], 0)?)?, "app");
            for (path, (skipped, bytes)) in projection(root)? {
                assert_eq!(skipped, !path.starts_with("app/"), "{hash}/{phase}/{path}");
                assert_eq!(
                    bytes,
                    if skipped {
                        None
                    } else {
                        initial[&path].1.clone()
                    }
                );
            }
            git(root, &["fsck", "--strict"])?;
            expect(root, &["sparse-checkout", "disable"], 0)?;
            assert_eq!(projection(root)?, initial);
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn sparse_reapply_and_disable_recover_across_hash_and_ref_backends() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            for action in ["reapply", "disable"] {
                let Some(actual) = fixture(hash, backend)? else {
                    continue;
                };
                let Some(expected) = fixture(hash, backend)? else {
                    continue;
                };
                for root in [actual.path(), expected.path()] {
                    sparse_fixture(root)?;
                    git(root, &["sparse-checkout", "set", "--sparse-index", "app"])?;
                    fs::create_dir_all(root.join("other"))?;
                    fs::write(root.join("other/untracked"), b"leave this alone\n")?;
                }
                git(expected.path(), &["sparse-checkout", action])?;
                let root = actual.path();
                let cut = "sparse-checkout.config";
                let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
                command
                    .arg("-C")
                    .arg(root)
                    .args(["sparse-checkout", action]);
                lifecycle_support::crash::with_failpoint(&mut command, &format!("{cut}:abort"));
                lifecycle_support::crash::expect_abort(&command.output()?, cut)?;
                assert!(root.join(".git/rgit-sparse-checkout").exists());
                for lock in [
                    "index.lock",
                    "config.worktree.lock",
                    "info/sparse-checkout.lock",
                    "rgit-sparse-checkout-operation.lock",
                ] {
                    let lock = root.join(".git").join(lock);
                    if lock.exists() {
                        fs::remove_file(lock)?;
                    }
                }
                expect(root, &["sparse-checkout", "reapply"], 0)?;
                assert_eq!(
                    projection(root)?,
                    projection(expected.path())?,
                    "{hash}/{backend}/{action}"
                );
                assert_eq!(
                    fs::read(root.join("other/untracked"))?,
                    b"leave this alone\n"
                );
                assert!(!root.join(".git/rgit-sparse-checkout").exists());
                same(root, &["status", "--porcelain"])?;
                git(root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_sparse_checkout_refuses_dirty_file() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            let Some(tmp) = fixture(hash, "files")? else {
                continue;
            };
            let root = tmp.path();
            sparse_fixture(root)?;
            fs::rename(root.join("docs/mapped"), root.join("mapped"))?;
            git(root, &["add", "-A"])?;
            git(root, &["commit", "-qm", "prepare mmap path"])?;
            // A root file is excluded by this non-cone projection.
            let baseline = fs::read(root.join("mapped"))?;
            let index = fs::read(root.join(".git/index"))?;
            let config = fs::read(root.join(".git/config"))?;
            let out = std::process::Command::new("python3")
                .arg(&helper)
                .arg(root)
                .arg(phase)
                .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                .arg(root)
                .args(["sparse-checkout", "set", "--no-cone", "/app/"])
                .output()?;
            assert!(out.status.success(), "{out:?}");
            let stdout = String::from_utf8(out.stdout)?;
            if stdout.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{stdout}");
                continue;
            }
            assert!(stdout.contains("STATUS PASS APFS"), "{stdout}");
            assert!(stdout.contains("RESULT 128 "), "{stdout}");
            assert_eq!(
                fs::read(root.join("mapped"))?,
                baseline.iter().map(|byte| byte ^ 1).collect::<Vec<_>>()
            );
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert_eq!(fs::read(root.join(".git/config"))?, config);
            assert!(!root.join(".git/rgit-sparse-checkout").exists());
            eprintln!("PASS native APFS sparse checkout {hash} {phase}");

            fs::write(root.join("mapped"), &baseline)?;
            git(
                root,
                &["commit", "--allow-empty", "-qm", "replay candidate"],
            )?;
            git(root, &["sparse-checkout", "set", "--sparse-index", "app"])?;
            let index = fs::read(root.join(".git/index"))?;
            assert!(index.windows(8).any(|bytes| bytes == b"sdir\0\0\0\0"));
            let head = git(root, &["rev-parse", "HEAD"])?.stdout;
            let out = std::process::Command::new("python3")
                .arg(&helper)
                .arg(root)
                .arg(phase)
                .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                .arg(root)
                .args(["rebase", "-i", "HEAD^"])
                .env("GIT_SEQUENCE_EDITOR", ":")
                .output()?;
            assert!(out.status.success(), "{out:?}");
            let stdout = String::from_utf8(out.stdout)?;
            assert!(stdout.contains("STATUS PASS APFS"), "{stdout}");
            assert!(
                stdout.lines().any(|line| line
                    .strip_prefix("RESULT 128 ")
                    .is_some_and(|stderr| stderr.contains("6d6170706564"))),
                "{stdout}"
            );
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, head);
            assert_eq!(
                fs::read(root.join("mapped"))?,
                baseline.iter().map(|byte| byte ^ 1).collect::<Vec<_>>()
            );
            assert!(!root.join(".git/rebase-merge").exists());
            eprintln!("PASS native APFS sparse rebase {hash} {phase}");
        }
    }
    Ok(())
}

#[test]
fn submodule_status_handles_nested_uninitialized_changed_and_conflicted_gitlinks() -> Result {
    for hash in ["sha1", "sha256"] {
        let Some(parent) = fixture(hash, "files")? else {
            continue;
        };
        let Some(child) = fixture(hash, "files")? else {
            continue;
        };
        let Some(grandchild) = fixture(hash, "files")? else {
            continue;
        };
        git(
            grandchild.path(),
            &["commit", "--allow-empty", "-qm", "grandchild"],
        )?;
        let nested = grandchild.path().to_str().ok_or("fixture path")?;
        git(
            child.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                nested,
                "nested",
            ],
        )?;
        git(child.path(), &["commit", "-qm", "child"])?;
        git(child.path(), &["tag", "module-release"])?;
        let url = child.path().to_str().ok_or("fixture path")?;
        let root = parent.path();
        git(
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                url,
                "dep",
            ],
        )?;
        git(root, &["commit", "-qm", "parent"])?;
        same(root, &["submodule", "status", "--recursive"])?;
        git(
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--init",
                "--recursive",
            ],
        )?;
        same(root, &["submodule", "status", "--recursive"])?;
        git(
            &root.join("dep"),
            &["commit", "--allow-empty", "-qm", "changed"],
        )?;
        same(root, &["submodule", "status"])?;

        let expected = text(git(root, &["rev-parse", "HEAD:dep"])?)?;
        let actual = text(git(&root.join("dep"), &["rev-parse", "HEAD"])?)?;
        let mut child = git_command(root)
            .args(["update-index", "--index-info"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        write!(
            child.stdin.take().ok_or("index-info stdin")?,
            "0 {}\tdep\n160000 {expected} 1\tdep\n160000 {expected} 2\tdep\n160000 {actual} 3\tdep\n",
            "0".repeat(expected.len())
        )?;
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "{out:?}");
        same(root, &["submodule", "status"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn symbolic_ref_refusals_preserve_original_refs_and_foreign_locks() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(tmp) = fixture(hash, backend)? else {
                continue;
            };
            let root = tmp.path();
            git(root, &["commit", "--allow-empty", "-qm", "base"])?;
            git(root, &["branch", "target"])?;
            let lock = if backend == "files" {
                root.join(".git/HEAD.lock")
            } else {
                root.join(".git/reftable/tables.list.lock")
            };
            fs::write(&lock, b"foreign writer")?;
            expect(root, &["symbolic-ref", "HEAD", "refs/heads/target"], 128)?;
            assert_eq!(fs::read(&lock)?, b"foreign writer");
            fs::remove_file(&lock)?;
            let interrupted = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .env("RGIT_FAILPOINT", "symbolic-ref.prepared:error")
                .arg("-C")
                .arg(root)
                .args([
                    "symbolic-ref",
                    "-m",
                    "move HEAD",
                    "HEAD",
                    "refs/heads/target",
                ])
                .output()?;
            assert_eq!(interrupted.status.code(), Some(128), "{interrupted:?}");
            assert_eq!(
                text(git(root, &["symbolic-ref", "HEAD"])?)?,
                "refs/heads/main"
            );
            assert!(!lock.exists());
            expect(
                root,
                &[
                    "symbolic-ref",
                    "-m",
                    "move HEAD",
                    "HEAD",
                    "refs/heads/target",
                ],
                0,
            )?;
            assert_eq!(
                text(git(root, &["symbolic-ref", "HEAD"])?)?,
                "refs/heads/target"
            );
            assert_eq!(
                text(git(root, &["reflog", "-1", "--format=%gs", "HEAD"])?)?,
                "move HEAD"
            );
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn sparse_directory_indexes_interoperate_across_hashes_ref_backends_and_index_versions() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            for version in ["3", "4"] {
                let Some(fixture) = fixture(hash, backend)? else {
                    continue;
                };
                let root = fixture.path();
                sparse_fixture(root)?;
                git(root, &["config", "index.version", version])?;
                git(root, &["config", "index.threads", "2"])?;
                git(root, &["sparse-checkout", "set", "--sparse-index", "app"])?;
                let index = fs::read(root.join(".git/index"))?;
                for extension in [b"TREE", b"sdir", b"EOIE", b"IEOT"] {
                    assert!(
                        index.windows(4).any(|bytes| bytes == extension),
                        "missing C Git extension {extension:?} ({hash}/{backend}/{version})"
                    );
                }
                let sparse = text(git(root, &["ls-files", "--sparse", "-t"])?)?;
                assert!(
                    sparse.lines().any(|line| line == "S docs/"),
                    "{hash}/{backend}/{version}: {sparse}"
                );
                same(root, &["status", "--porcelain"])?;
                same(root, &["diff", "--name-only"])?;
                expect(
                    root,
                    &["sparse-checkout", "set", "--sparse-index", "docs"],
                    0,
                )?;
                let sparse = text(git(root, &["ls-files", "--sparse", "-t"])?)?;
                assert!(
                    sparse.lines().any(|line| line == "S app/"),
                    "{hash}/{backend}/{version}: {sparse}"
                );
                same(root, &["ls-files", "--sparse", "--stage"])?;
                let index = fs::read(root.join(".git/index"))?;
                assert_eq!(index.get(7).copied(), Some(version.parse::<u8>()?));
                assert!(index.windows(8).any(|bytes| bytes == b"sdir\0\0\0\0"));
                same(root, &["status", "--porcelain"])?;
                expect(root, &["sparse-checkout", "disable"], 0)?;
                same(root, &["status", "--porcelain"])?;
                assert_eq!(fs::read(root.join("app/src"))?, b"app/src");
                git(root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn sparse_rebase_preserves_hidden_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(native) = fixture(hash, backend)? else {
                continue;
            };
            let Some(control) = fixture(hash, backend)? else {
                continue;
            };
            for repo in [&native, &control] {
                let root = repo.path();
                sparse_fixture(root)?;
                git(root, &["switch", "-c", "topic"])?;
                fs::write(root.join("app/src"), b"topic change\n")?;
                git(root, &["commit", "-qam", "topic"])?;
                git(root, &["switch", "main"])?;
                fs::write(root.join("docs/deep"), b"hidden upstream change\n")?;
                git(root, &["commit", "-qam", "upstream"])?;
                git(root, &["switch", "topic"])?;
                git(root, &["sparse-checkout", "set", "--sparse-index", "app"])?;
            }
            let root = native.path();
            git(control.path(), &["rebase", "main"])?;
            expect(root, &["rebase", "main"], 0)?;
            assert_eq!(projection(root)?, projection(control.path())?);
            let tree = |root: &Path| git(root, &["ls-tree", "-r", "HEAD"]).map(|out| out.stdout);
            assert_eq!(tree(root)?, tree(control.path())?);
            assert!(!root.join("docs/deep").exists());
            same(root, &["status", "--porcelain"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn sparse_directory_stash_matches_git_snapshots_and_index() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(native) = fixture(hash, backend)? else {
                continue;
            };
            let Some(control) = fixture(hash, backend)? else {
                continue;
            };
            let mut checkpoints = Vec::new();
            for (root, use_git) in [(control.path(), true), (native.path(), false)] {
                sparse_fixture(root)?;
                git(root, &["sparse-checkout", "set", "--sparse-index", "app"])?;
                let stash = |args: &[&str]| {
                    if use_git {
                        git(root, args)
                    } else {
                        expect(root, args, 0)
                    }
                };
                let shape =
                    || git(root, &["ls-files", "--sparse", "-t", "--stage"]).map(|out| out.stdout);
                let initial = shape()?;
                assert!(
                    initial
                        .windows(b"\tdocs/".len())
                        .any(|bytes| bytes == b"\tdocs/")
                );
                for text in [b"first dirty\n".as_slice(), b"second dirty\n"] {
                    fs::write(root.join("app/src"), b"staged\n")?;
                    git(root, &["add", "app/src"])?;
                    fs::write(root.join("app/src"), text)?;
                    fs::write(root.join("app/extra"), b"untracked\n")?;
                    stash(&[
                        "stash",
                        "push",
                        "-u",
                        "-m",
                        std::str::from_utf8(text)?.trim(),
                    ])?;
                    assert_eq!(shape()?, initial);
                    assert!(!root.join("app/extra").exists());
                    assert!(!root.join("docs/deep").exists());
                }
                let patch = stash(&["stash", "show", "-p"])?;
                git(root, &["config", "core.abbrev", "no"])?;
                let full = stash(&["stash", "show", "-p"])?;
                assert_ne!(patch.stdout, full.stdout);
                let mut rows = vec![stash(&["stash", "list"])?.stdout, patch.stdout, full.stdout];
                for rev in ["stash", "stash^2", "stash^3"] {
                    rows.push(git(root, &["ls-tree", "-r", rev])?.stdout);
                }
                stash(&["stash", "apply", "stash@{1}"])?;
                assert_eq!(fs::read(root.join("app/src"))?, b"first dirty\n");
                assert_eq!(fs::read(root.join("app/extra"))?, b"untracked\n");
                assert_eq!(shape()?, initial);
                git(root, &["restore", "app/src"])?;
                fs::remove_file(root.join("app/extra"))?;
                stash(&["stash", "pop"])?;
                assert_eq!(fs::read(root.join("app/src"))?, b"second dirty\n");
                assert_eq!(shape()?, initial);
                stash(&["stash", "drop"])?;
                assert!(stash(&["stash", "list"])?.stdout.is_empty());
                let index = fs::read(root.join(".git/index"))?;
                assert!(index.windows(8).any(|bytes| bytes == b"sdir\0\0\0\0"));
                git(root, &["fsck", "--strict"])?;
                checkpoints.push(rows);
            }
            assert_eq!(checkpoints[0], checkpoints[1], "{hash}/{backend}");
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn sparse_stash_recovery_preserves_saved_state_and_skip_bits() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(native) = fixture(hash, backend)? else {
                continue;
            };
            let root = native.path();
            sparse_fixture(root)?;
            git(root, &["sparse-checkout", "set", "--sparse-index", "app"])?;
            let index = git(root, &["ls-files", "--sparse", "-t", "--stage"])?.stdout;
            fs::write(root.join("app/src"), b"captured dirty bytes\n")?;
            for (args, cut) in [
                (&["stash", "push", "-m", "crash"][..], "stash.after-save"),
                (&["stash", "pop"][..], "stash.after-apply"),
            ] {
                let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
                child.arg("-C").arg(root).args(args);
                lifecycle_support::crash::with_failpoint(&mut child, &format!("{cut}:abort"));
                lifecycle_support::crash::expect_abort(&child.output()?, cut)?;
                assert_eq!(
                    git(root, &["show", "stash:app/src"])?.stdout,
                    b"captured dirty bytes\n"
                );
                assert_eq!(fs::read(root.join("app/src"))?, b"captured dirty bytes\n");
                assert_eq!(
                    git(root, &["ls-files", "--sparse", "-t", "--stage"])?.stdout,
                    index
                );
                for name in [
                    "HEAD.lock",
                    "refs/heads/main.lock",
                    "packed-refs.lock",
                    "index.lock",
                    "rgit-sparse-checkout-operation.lock",
                ] {
                    let lock = root.join(".git").join(name);
                    if lock.is_file() {
                        fs::remove_file(lock)?;
                    }
                }
                git(root, &["restore", "app/src"])?;
            }
            expect(root, &["stash", "pop"], 0)?;
            assert_eq!(fs::read(root.join("app/src"))?, b"captured dirty bytes\n");
            assert_eq!(
                git(root, &["ls-files", "--sparse", "-t", "--stage"])?.stdout,
                index
            );
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_sparse_stash_captures_live_and_final_unmap() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            for phase in ["live", "final-unmap"] {
                let Some(native) = fixture(hash, backend)? else {
                    continue;
                };
                let root = native.path();
                sparse_fixture(root)?;
                let original = b"before\n";
                fs::write(root.join("mapped"), original)?;
                git(root, &["add", "mapped"])?;
                git(root, &["commit", "-qm", "mapped"])?;
                git(root, &["sparse-checkout", "set", "--sparse-index", "app"])?;
                let initial = git(root, &["ls-files", "--sparse", "-t", "--stage"])?.stdout;
                let result = std::process::Command::new("python3")
                    .current_dir(root)
                    .arg("-I")
                    .arg(&helper)
                    .arg(root)
                    .arg(phase)
                    .args([
                        "::command::",
                        env!("CARGO_BIN_EXE_rgit"),
                        "stash",
                        "push",
                        "-m",
                        "mapped",
                    ])
                    .output()?;
                let report = String::from_utf8(result.stdout)?;
                assert!(
                    result.status.success(),
                    "{result:?}",
                    result = result.status
                );
                if report.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{report}");
                    continue;
                }
                assert!(
                    report.contains("STATUS PASS APFS") && report.contains("RESULT 0 "),
                    "{report}"
                );
                let changed = original.iter().map(|byte| byte ^ 1).collect::<Vec<_>>();
                assert_eq!(fs::read(root.join("mapped"))?, original);
                assert_eq!(git(root, &["show", "stash:mapped"])?.stdout, changed);
                expect(root, &["stash", "pop"], 0)?;
                assert_eq!(fs::read(root.join("mapped"))?, changed);
                assert_eq!(
                    git(root, &["ls-files", "--sparse", "-t", "--stage"])?.stdout,
                    initial
                );
                git(root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn sparse_projection_applies_through_index_and_history_workflows() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(fixture) = fixture(hash, backend)? else {
                continue;
            };
            let root = fixture.path();
            fs::create_dir(root.join("app"))?;
            fs::create_dir(root.join("outside"))?;
            fs::write(root.join("app/visible"), b"main\n")?;
            fs::write(root.join("outside/hidden"), b"main hidden\n")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-m", "main"])?;
            git(root, &["switch", "-c", "side"])?;
            fs::write(root.join("app/visible"), b"side\n")?;
            fs::write(root.join("outside/hidden"), b"side hidden\n")?;
            git(root, &["commit", "-am", "side"])?;
            git(root, &["switch", "main"])?;

            expect(
                root,
                &["sparse-checkout", "init", "--cone", "--sparse-index"],
                0,
            )?;
            let mut stdin = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(["sparse-checkout", "set", "--stdin"])
                .stdin(Stdio::piped())
                .spawn()?;
            stdin
                .stdin
                .take()
                .ok_or("missing stdin")?
                .write_all(b"app\n")?;
            assert!(stdin.wait()?.success());
            let rules = expect(
                root,
                &[
                    "sparse-checkout",
                    "check-rules",
                    "-z",
                    "app/visible",
                    "outside/hidden",
                ],
                0,
            )?;
            assert_eq!(rules.stdout, b"app/visible\0");

            fs::write(root.join("app/visible"), b"edited\n")?;
            assert!(!expect(root, &["diff", "--name-only"], 0)?.stdout.is_empty());
            expect(root, &["add", "-A"], 0)?;
            assert_eq!(
                git(root, &["diff", "--cached", "--name-only"])?.stdout,
                b"app/visible\n"
            );
            assert!(!rgit(root, &["add", "outside/hidden"])?.status.success());
            expect(root, &["reset", "--hard", "HEAD"], 0)?;
            same(root, &["rev-parse", "ORIG_HEAD"])?;
            assert!(!root.join("outside/hidden").exists());

            fs::create_dir_all(root.join("outside"))?;
            fs::write(root.join("outside/untracked"), b"keep\n")?;
            expect(root, &["switch", "side"], 0)?;
            assert_eq!(fs::read(root.join("app/visible"))?, b"side\n");
            assert_eq!(fs::read(root.join("outside/untracked"))?, b"keep\n");
            assert!(!root.join("outside/hidden").exists());
            expect(root, &["switch", "main"], 0)?;
            expect(root, &["merge", "--ff-only", "side"], 0)?;
            assert_eq!(fs::read(root.join("app/visible"))?, b"side\n");
            assert_eq!(fs::read(root.join("outside/untracked"))?, b"keep\n");
            assert!(!root.join("outside/hidden").exists());
            same(root, &["status", "--porcelain"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}
