//! Cross-tool tree, index and patch series interchange.

#[allow(dead_code)]
mod support;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use support::{Result, git, git_command, rgit, same};

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn init(root: &Path, hash: &str, backend: &str, bare: bool) -> Result {
    let mut command = git_command(root);
    command.args(["init", "-b", "main", "--object-format", hash]);
    command.arg(format!("--ref-format={backend}"));
    if bare {
        command.arg("--bare");
    }
    let output = command.output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

fn commit(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", subject])?;
    Ok(())
}

fn rg(root: &Path, args: &[&str], status: i32) -> Result<Output> {
    let output = rgit(root, args)?;
    assert_eq!(output.status.code(), Some(status), "{args:?}: {output:?}");
    Ok(output)
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim_end()
        .to_owned())
}

fn index(root: &Path) -> Result<Vec<u8>> {
    Ok(git(root, &["ls-files", "--stage", "-z"])?.stdout)
}

fn pipe(mut command: Command, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("child stdin")?.write_all(input)?;
    Ok(child.wait_with_output()?)
}

fn binary(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.arg("-C").arg(root).env_remove("RGIT_FAILPOINT");
    command
}

#[test]
fn merge_tree_interoperates_in_bare_and_worktree_repositories() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            fs::write(root.join("shared"), b"base\n")?;
            fs::write(root.join("rename-me"), b"start\nalpha\nbeta\nend\n")?;
            commit(root, "base")?;
            git(root, &["checkout", "-qb", "left"])?;
            fs::write(root.join("shared"), b"left\n")?;
            commit(root, "ours")?;
            git(root, &["checkout", "-qb", "right", "main"])?;
            fs::write(root.join("shared"), b"right\n")?;
            commit(root, "theirs")?;
            git(root, &["checkout", "-qb", "renamed", "main"])?;
            fs::rename(root.join("rename-me"), root.join("renamed-file"))?;
            commit(root, "rename")?;
            git(root, &["checkout", "-qb", "modified", "main"])?;
            fs::write(root.join("rename-me"), b"start\nalpha\nbeta\nchange\n")?;
            commit(root, "modify")?;
            git(root, &["checkout", "-qb", "deleted", "main"])?;
            fs::remove_file(root.join("rename-me"))?;
            commit(root, "delete")?;
            git(root, &["checkout", "-qb", "other-rename", "main"])?;
            fs::rename(root.join("rename-me"), root.join("different-file"))?;
            commit(root, "rename again")?;

            let bare = tempfile::tempdir()?;
            init(bare.path(), hash, backend, true)?;
            git(
                bare.path(),
                &[
                    "fetch",
                    "-q",
                    root.to_str().ok_or("fixture path")?,
                    "+refs/heads/*:refs/heads/*",
                ],
            )?;

            let before = fs::read(root.join(".git/index"))?;
            let head = rev(root, "HEAD")?;
            fs::write(root.join("untracked"), b"keep me")?;
            for (left, right, status) in [
                ("left", "right", 1),
                ("main", "left", 0),
                ("renamed", "modified", 0),
                ("renamed", "deleted", 1),
                ("renamed", "other-rename", 1),
            ] {
                for options in [
                    vec![],
                    vec!["--name-only", "-z"],
                    vec!["--no-messages"],
                    vec!["--merge-base=main"],
                ] {
                    let mut args = vec!["merge-tree", "--write-tree"];
                    args.extend(options);
                    args.extend([left, right]);
                    let actual = rg(bare.path(), &args, status)?;
                    let tree = actual
                        .stdout
                        .split(|byte| matches!(byte, b'\n' | 0))
                        .next()
                        .ok_or("tree id")?;
                    let tree = std::str::from_utf8(tree)?;
                    // Read the rgit-written object with C Git before asking C Git to merge.
                    let bare_tree = git(bare.path(), &["ls-tree", "-r", tree])?.stdout;
                    let expected = git_command(root).args(&args).output()?;
                    assert_eq!(
                        actual.status.code(),
                        expected.status.code(),
                        "{hash}/{backend} {args:?}"
                    );
                    assert_eq!(actual.stdout, expected.stdout, "{hash}/{backend} {args:?}");
                    assert_eq!(bare_tree, git(root, &["ls-tree", "-r", tree])?.stdout);
                    assert_eq!(rg(root, &args, status)?.stdout, expected.stdout);
                    assert_eq!(
                        rg(bare.path(), &["cat-file", "-p", tree], 0)?.stdout,
                        git(root, &["cat-file", "-p", tree])?.stdout
                    );
                }
            }
            assert_eq!(fs::read(root.join(".git/index"))?, before);
            assert_eq!(fs::read(root.join("untracked"))?, b"keep me");
            assert_eq!(rev(root, "HEAD")?, head);
            assert!(!bare.path().join("index").exists());
            git(bare.path(), &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn tree_and_index_commands_round_trip_c_git_state() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            git(root, &["config", "core.filemode", "false"])?;
            fs::create_dir(root.join("dir"))?;
            fs::write(root.join("dir/name"), b"original\n")?;
            fs::write(root.join("rename"), b"original name\n")?;
            commit(root, "first")?;
            let first = rev(root, "HEAD")?;
            fs::rename(root.join("rename"), root.join("moved name"))?;
            fs::write(root.join("dir/name"), b"changed\n")?;
            commit(root, "second")?;
            let second = rev(root, "HEAD")?;
            for args in [
                vec!["diff-tree", &first, &second],
                vec![
                    "diff-tree",
                    "-r",
                    "-M100%",
                    "--name-status",
                    "-z",
                    &first,
                    &second,
                ],
                vec!["diff-tree", "--root", "-r", &first],
                vec!["diff-tree", "--no-commit-id", "--name-only", "HEAD"],
                vec!["diff-tree", "-r", &first, &second, "--", "dir"],
                vec!["write-tree"],
                vec!["write-tree", "--prefix=dir/"],
            ] {
                same(root, &args)?;
            }
            let input = format!(
                "{first}\n{second}\n{} {}\n",
                rev(root, "HEAD^1^{tree}")?,
                rev(root, "HEAD^{tree}")?
            );
            let args = ["diff-tree", "--stdin", "-r", "--root"];
            let actual = pipe(binary(root), &args, input.as_bytes())?;
            let expected = pipe(git_command(root), &args, input.as_bytes())?;
            assert!(actual.status.success(), "{actual:?}");
            assert_eq!(actual.stdout, expected.stdout, "{hash}/{backend}");

            rg(root, &["read-tree", "--empty"], 0)?;
            assert!(index(root)?.is_empty());
            rg(root, &["read-tree", "--prefix=copy/", &first], 0)?;
            assert_eq!(
                rg(root, &["write-tree", "--prefix=copy/"], 0)?.stdout,
                git(root, &["rev-parse", "HEAD^1^{tree}"])?.stdout
            );
            rg(root, &["read-tree", &second], 0)?;
            assert_eq!(
                rg(root, &["write-tree"], 0)?.stdout,
                git(root, &["rev-parse", "HEAD^{tree}"])?.stdout
            );
            rg(root, &["read-tree", "-m", "-u", &second, &first], 0)?;
            assert_eq!(fs::read(root.join("dir/name"))?, b"original\n");
            assert_eq!(fs::read(root.join("rename"))?, b"original name\n");
            assert!(!root.join("moved name").exists());
            rg(root, &["read-tree", "--reset", "-u", "HEAD"], 0)?;

            fs::write(root.join("new,name"), b"staged with rgit\n")?;
            rg(
                root,
                &["update-index", "--add", "--chmod=+x", "--", "new,name"],
                0,
            )?;
            let id = String::from_utf8(git(root, &["hash-object", "new,name"])?.stdout)?;
            let id = id.trim_end();
            let line = format!("100755 {id} 0\tnew,name\0");
            assert!(
                index(root)?
                    .windows(line.len())
                    .any(|window| window == line.as_bytes())
            );
            assert_eq!(
                git(root, &["cat-file", "blob", id])?.stdout,
                b"staged with rgit\n"
            );
            let cache = format!("100644,{id},cached,only");
            rg(root, &["update-index", "--add", "--cacheinfo", &cache], 0)?;
            rg(root, &["update-index", "--skip-worktree", "dir/name"], 0)?;
            rg(
                root,
                &["update-index", "--assume-unchanged", "moved name"],
                0,
            )?;
            let flags = git(root, &["ls-files", "-v"])?.stdout;
            assert!(
                flags.starts_with(b"H cached,only\nS dir/name\nh moved name\n"),
                "{flags:?}"
            );
            rg(root, &["update-index", "--no-skip-worktree", "dir/name"], 0)?;
            rg(
                root,
                &["update-index", "--no-assume-unchanged", "moved name"],
                0,
            )?;
            rg(root, &["update-index", "--force-remove", "cached,only"], 0)?;
            // Git's raw worktree diff can report unrefreshed stat entries as
            // modified. Populate its cache before creating the actual edits.
            let staged = index(root)?;
            git(root, &["update-index", "--refresh"])?;
            assert_eq!(index(root)?, staged);
            fs::write(root.join("dir/name"), b"dirty\n")?;
            fs::remove_file(root.join("moved name"))?;
            for args in [
                vec!["diff-files"],
                vec!["diff-files", "--name-only", "-z"],
                vec!["diff-files", "--name-status", "--exit-code", "--", "dir"],
                vec!["diff-files", "--quiet"],
                vec!["diff-index", "HEAD"],
                vec!["diff-index", "--cached", "HEAD"],
                vec!["diff-index", "--name-status", "-z", "--exit-code", "HEAD"],
            ] {
                same(root, &args)?;
            }
            rg(root, &["update-index", "--remove", "moved name"], 0)?;
            assert!(!index(root)?.ends_with(b"moved name\0"));
            same(root, &["write-tree"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn range_diff_matches_reordered_amended_added_and_dropped_patches() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            fs::write(root.join("file"), b"base\n")?;
            commit(root, "base")?;
            git(root, &["checkout", "-qb", "previous"])?;
            let contents =
                |line| format!("one\ntwo\nthree\nfour\nfive\n{line}\nseven\neight\nnine\n");
            fs::write(root.join("file"), contents("old"))?;
            commit(root, "old message")?;
            fs::write(root.join("obsolete"), b"obsolete\n")?;
            commit(root, "drop this")?;
            fs::write(root.join("unchanged"), b"unchanged\n")?;
            commit(root, "keep this")?;
            git(root, &["checkout", "-qb", "next", "main"])?;
            fs::write(root.join("unchanged"), b"unchanged\n")?;
            commit(root, "keep this")?;
            fs::write(root.join("file"), contents("new"))?;
            commit(root, "new message")?;
            fs::write(root.join("added"), b"new\n")?;
            commit(root, "add this")?;
            for args in [
                vec!["range-diff", "main", "previous", "next"],
                vec!["range-diff", "main..previous", "main..next"],
                vec!["range-diff", "previous...next"],
            ] {
                same(root, &args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn check_ref_format_matches_c_git_boundary_cases() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init(root, "sha1", "files", false)?;
    fs::write(root.join("file"), b"initial")?;
    commit(root, "initial")?;
    git(root, &["checkout", "-qb", "topic"])?;
    for args in [
        vec!["refs/heads/topic"],
        vec!["refs/heads/topic.lock"],
        vec!["refs/heads//topic"],
        vec!["refs/../topic"],
        vec!["refs/topic@{0}"],
        vec!["refs/heads/two words"],
        vec!["--normalize", "///refs//heads/topic"],
        vec!["--normalize", "/refs/heads/topic/"],
        vec!["--refspec-pattern", "refs/heads/t*pi?"],
        vec!["--refspec-pattern", "refs/heads/t*pic"],
        vec!["--refspec-pattern", "refs/*/t*pic"],
        vec!["--allow-onelevel", "topic"],
        vec!["--allow-onelevel", "@"],
        vec!["--branch", "topic"],
        vec!["--branch", "HEAD"],
        vec!["--branch", "-topic"],
        vec!["--branch", "@{-1}"],
    ] {
        let mut command = vec!["check-ref-format"];
        command.extend(args);
        same(root, &command)?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn index_publication_recovers_after_errors_and_a_crash() -> Result {
    for hash in HASHES {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files", false)?;
        fs::write(root.join("first"), b"old")?;
        commit(root, "old")?;
        let old = rev(root, "HEAD")?;
        fs::write(root.join("first"), b"new")?;
        fs::write(root.join("second"), b"added")?;
        commit(root, "new")?;
        let new = rev(root, "HEAD")?;
        git(root, &["reset", "--hard", &old])?;
        let before = index(root)?;
        for (point, first, second) in [
            ("read-tree.before-lock", b"old", false),
            ("read-tree.before-worktree", b"old", false),
            ("checkout.after-leaf", b"new", false),
            ("read-tree.after-worktree", b"new", true),
        ] {
            git(root, &["reset", "--hard", &old])?;
            if root.join("second").exists() {
                fs::remove_file(root.join("second"))?;
            }
            let result = binary(root)
                .args(["read-tree", "--reset", "-u", &new])
                .env("RGIT_FAILPOINT", format!("{point}:error"))
                .output()?;
            assert_eq!(result.status.code(), Some(128), "{point}: {result:?}");
            assert_eq!(index(root)?, before, "{point}");
            assert_eq!(fs::read(root.join("first"))?, first, "{point}");
            assert_eq!(root.join("second").exists(), second, "{point}");
            assert!(!root.join(".git/index.lock").exists());
            rg(root, &["read-tree", "--reset", "-u", &new], 0)?;
            assert_eq!(
                git(root, &["write-tree"])?.stdout,
                git(root, &["rev-parse", &format!("{new}^{{tree}}")])?.stdout
            );
            assert_eq!(fs::read(root.join("second"))?, b"added");
        }
        git(root, &["reset", "--hard", &old])?;
        fs::write(root.join("first"), b"worktree bytes")?;
        let result = binary(root)
            .args(["update-index", "first"])
            .env("RGIT_FAILPOINT", "update-index.before-publish")
            .output()?;
        assert!(!result.status.success(), "{result:?}");
        assert_eq!(index(root)?, before);
        let lock = root.join(".git/index.lock");
        let crashed = fs::read(&lock)?;
        assert!(crashed.starts_with(b"DIRC"));
        rg(root, &["update-index", "first"], 128)?;
        assert_eq!(fs::read(&lock)?, crashed);
        assert_eq!(index(root)?, before);
        fs::remove_file(&lock)?;
        rg(root, &["update-index", "first"], 0)?;
        assert_eq!(git(root, &["show", ":first"])?.stdout, b"worktree bytes");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_read_tree_and_update_index_with_mapped_bytes() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in HASHES {
        for phase in ["live", "final-unmap"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, "files", false)?;
            let old_bytes = vec![b'A'; 8192];
            fs::write(root.join("mapped"), &old_bytes)?;
            commit(root, "old")?;
            let old = rev(root, "HEAD")?;
            fs::write(root.join("mapped"), vec![b'B'; 8192])?;
            commit(root, "new")?;
            let new = rev(root, "HEAD")?;
            git(root, &["reset", "--hard", &old])?;
            let output = Command::new("python3")
                .arg(&helper)
                .arg(root)
                .arg(phase)
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(["read-tree", "-m", "-u", &old, &new])
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(["update-index", "mapped"])
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let evidence = String::from_utf8(output.stdout)?;
            if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{evidence}");
                continue;
            }
            assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
            let codes = evidence
                .lines()
                .filter(|line| line.starts_with("RESULT "))
                .collect::<Vec<_>>();
            assert!(
                matches!(codes.as_slice(), [first, second] if first.starts_with("RESULT 128 ") && second.starts_with("RESULT 0 ")),
                "{evidence}"
            );
            let mapped = old_bytes.iter().map(|byte| byte ^ 1).collect::<Vec<_>>();
            assert_eq!(fs::read(root.join("mapped"))?, mapped);
            assert_eq!(git(root, &["show", ":mapped"])?.stdout, mapped);
            assert_eq!(rev(root, "HEAD")?, old);
            eprintln!("PASS native APFS {hash} {phase}");
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_read_tree_and_update_index_with_mapped_bytes() {
    eprintln!("SKIP read-tree/update-index mapping cases require native APFS");
}

#[test]
fn read_tree_preserves_file_directory_stages_and_write_tree_checks_objects() -> Result {
    for hash in HASHES {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files", false)?;
        fs::write(root.join("file"), b"base")?;
        commit(root, "base")?;
        git(root, &["checkout", "-qb", "left"])?;
        fs::write(root.join("file"), b"left")?;
        fs::write(root.join("collision"), b"file")?;
        commit(root, "left")?;
        git(root, &["checkout", "-qb", "right", "main"])?;
        fs::write(root.join("file"), b"right")?;
        fs::create_dir(root.join("collision"))?;
        fs::write(root.join("collision/child"), b"child")?;
        commit(root, "right")?;
        git(root, &["checkout", "-q", "left"])?;

        let merge = &["read-tree", "-m", "main", "left", "right"];
        git(root, merge)?;
        let expected = index(root)?;
        git(root, &["read-tree", "--reset", "left"])?;
        rg(root, merge, 0)?;
        assert_eq!(index(root)?, expected);
        rg(root, &["write-tree"], 128)?;
        for args in [
            &["diff-files", "--name-status"][..],
            &["diff-index", "--cached", "left"][..],
            &["diff-index", "--name-status", "left"][..],
        ] {
            same(root, args)?;
        }
        rg(root, &["read-tree", "--reset", "left"], 0)?;

        let fake = "12".repeat(if hash == "sha1" { 20 } else { 32 });
        let cache = format!("100644,{fake},unavailable");
        let before = index(root)?;
        rg(root, &["update-index", "--add", "--cacheinfo", &cache], 128)?;
        assert_eq!(index(root)?, before);
        git(root, &["update-index", "--add", "--cacheinfo", &cache])?;
        rg(root, &["write-tree"], 128)?;
        same(root, &["write-tree", "--missing-ok"])?;
        rg(root, &["update-index", "--force-remove", "unavailable"], 0)?;
    }
    Ok(())
}

#[test]
fn range_diff_compares_a_split_patch_after_an_upstream_rebase() -> Result {
    for hash in HASHES {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files", false)?;
        fs::write(root.join("initial"), b"initial")?;
        commit(root, "base")?;
        git(root, &["checkout", "-qb", "previous"])?;
        fs::write(root.join("component"), b"line\n".repeat(22))?;
        fs::write(root.join("tiny"), b"one\n")?;
        commit(root, "combined")?;
        git(root, &["checkout", "-qb", "upstream", "main"])?;
        fs::write(root.join("upstream"), b"new upstream file")?;
        commit(root, "upstream")?;
        git(root, &["checkout", "-qb", "next"])?;
        fs::write(root.join("component"), b"line\n".repeat(22))?;
        commit(root, "combined")?;
        fs::write(root.join("tiny"), b"one\n")?;
        commit(root, "split")?;
        same(root, &["range-diff", "main..previous", "upstream..next"])?;
        same(root, &["range-diff", "previous^!", "next^!"])?;
    }
    Ok(())
}

#[test]
fn seeded_index_edit_sequences_match_an_independent_path_model() -> Result {
    use std::collections::BTreeMap;

    for hash in HASHES {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files", false)?;
        let mut expected = BTreeMap::new();
        let mut state = 0x3456631au32;
        for step in 0..32 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let name = format!("path-{}", state >> 29);
            let path = root.join(&name);
            match (state >> 26) & 3 {
                kind @ (0 | 1) => {
                    fs::write(&path, format!("seed={state} step={step}\n"))?;
                    let oid = String::from_utf8(git(root, &["hash-object", &name])?.stdout)?;
                    let (mode, chmod) = if kind == 0 {
                        ("100644", "--chmod=-x")
                    } else {
                        ("100755", "--chmod=+x")
                    };
                    rg(root, &["update-index", "--add", chmod, &name], 0)?;
                    expected.insert(name, (mode, oid.trim_end().to_owned()));
                }
                2 => {
                    rg(root, &["update-index", "--force-remove", &name], 0)?;
                    expected.remove(&name);
                }
                _ => {
                    if path.exists() {
                        fs::remove_file(&path)?;
                    }
                    rg(root, &["update-index", "--remove", &name], 0)?;
                    expected.remove(&name);
                }
            }
            let mut listing = Vec::new();
            for (path, (mode, oid)) in &expected {
                write!(listing, "{mode} {oid} 0\t{path}\0")?;
            }
            assert_eq!(index(root)?, listing, "{hash} step {step} seed {state}");
        }
        same(root, &["write-tree"])?;
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
