//! Compare independent clients of the same source, including cuts whose
//! parents remain in the local object database.
use crate::{
    support::{Result, git, git_command, rgit, rgit_subprocess, same},
    transport_http::Server,
    transport_local::file_url,
};
use std::{fs, path::Path};

fn commit(root: &Path, file: &str) -> Result {
    fs::write(root.join(file), file)?;
    git(root, &["add", file])?;
    git(root, &["commit", "-m", file])?;
    Ok(())
}

fn source(hash: &str) -> Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    git(
        root.path(),
        &["init", "-b", "main", "--object-format", hash],
    )?;
    for name in ["one", "two", "three", "four"] {
        commit(root.path(), name)?;
    }
    Ok(root)
}

fn run(root: &Path, args: &[&str]) -> Result {
    let out = rgit_subprocess(root, args)?;
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn configure(root: &Path) -> Result {
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    Ok(())
}

fn clients(root: &Path, url: &str, backend: &str) -> Result {
    let clone = |name| ["clone", "--ref-format", backend, "--depth", "1", url, name];
    run(root, &clone("actual"))?;
    git(root, &clone("oracle"))?;
    configure(&root.join("actual"))?;
    compare_clients(root)
}

fn cuts(root: &Path) -> Result<Vec<String>> {
    let mut ids = match fs::read_to_string(root.join(".git/shallow")) {
        Ok(data) => data.lines().map(str::to_owned).collect::<Vec<_>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    ids.sort();
    Ok(ids)
}

fn compare_clients(root: &Path) -> Result {
    let actual = root.join("actual");
    let oracle = root.join("oracle");
    assert_eq!(cuts(&actual)?, cuts(&oracle)?);
    for args in [
        &["rev-list", "--parents", "HEAD"][..],
        &["log", "--format=%H %P"],
        &["status", "-sb"],
        &["rev-parse", "origin/main"],
    ] {
        let out = rgit(&actual, args)?;
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert_eq!(out.stdout, git(&oracle, args)?.stdout, "{args:?}");
    }
    Ok(())
}

fn both(root: &Path, args: &[&str]) -> Result {
    git(&root.join("oracle"), args)?;
    run(&root.join("actual"), args)?;
    compare_clients(root)
}

#[test]
fn local_depth_one_pull_and_merge_match_git() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let temp = source(hash)?;
        let root = temp.path();
        clients(root, &file_url(root)?, backend)?;
        both(root, &["pull", "--ff-only"])?;
        commit(root, "five")?;
        both(root, &["pull", "--ff-only"])?;
        commit(root, "six")?;
        both(root, &["fetch"])?;
        both(root, &["merge", "--ff-only", "origin/main"])?;
        both(root, &["fetch", "--deepen=1"])?;
        both(root, &["fetch", "--unshallow"])?;
        git(&root.join("actual"), &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn absolute_and_relative_depth_match_git_over_file_and_http_v2() -> Result {
    for http in [false, true] {
        let temp = source("sha1")?;
        let root = temp.path();
        git(root, &["clone", "--bare", ".", "server.git"])?;
        let server = http.then(|| Server::start(root, None, false)).transpose()?;
        let url = match &server {
            Some(s) => s.url.clone(),
            None => file_url(&root.join("server.git"))?,
        };
        clients(root, &url, "files")?;
        for arg in ["--depth=3", "--depth=1", "--deepen=1", "--unshallow"] {
            both(root, &["fetch", arg])?;
        }
        git(&root.join("actual"), &["fsck", "--strict"])?;
        if let Some(s) = server {
            s.finish();
        }
    }
    Ok(())
}

#[test]
fn shallow_source_caps_deepening() -> Result {
    let temp = source("sha256")?;
    let root = temp.path();
    git(root, &["clone", "--depth=2", &file_url(root)?, "server"])?;
    clients(root, &file_url(&root.join("server"))?, "files")?;
    both(root, &["fetch", "--deepen=3"])?;
    both(root, &["fetch", "--unshallow"])?;
    git(&root.join("actual"), &["fsck", "--strict"])?;
    Ok(())
}

fn oid(root: &Path, rev: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", rev])?.stdout)?
        .trim()
        .to_owned())
}

fn queries(root: &Path) -> Result {
    for args in [
        &["merge-base", "main", "middle"][..],
        &["merge-base", "--is-ancestor", "middle", "main"],
        &["merge-base", "--independent", "main", "middle"],
        &["branch", "--contains", "middle"],
        &["branch", "--merged", "main"],
        &["branch", "--no-merged", "main"],
        &["status", "-sb"],
        &["rev-list", "--parents", "main"],
    ] {
        same(root, args)?;
    }
    Ok(())
}

fn tracked(root: &Path) -> Result {
    git(root, &["branch", "middle", "HEAD~2"])?;
    git(root, &["branch", "--set-upstream-to=middle"])?;
    git(root, &["gc", "--quiet"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    Ok(())
}

#[test]
fn stored_parents_beyond_the_cut_are_invisible() -> Result {
    let temp = source("sha1")?;
    let root = temp.path();
    tracked(root)?;
    fs::write(
        root.join(".git/shallow"),
        git(root, &["rev-parse", "HEAD^"])?.stdout,
    )?;
    queries(root)?;
    same(root, &["log", "--format=%H %P", "main"])?;
    same(root, &["log", "-2", "--format=%H %P", "main"])
}

#[test]
fn grafted_edges_override_stored_and_accelerated_parents() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = source(hash)?;
        let root = temp.path();
        tracked(root)?;
        git(root, &["config", "advice.graftFileDeprecated", "false"])?;
        let tip = oid(root, "main")?;
        let base = oid(root, "middle^")?;
        fs::write(
            root.join(".git/info/grafts"),
            format!("# bypass middle\n{tip} {base}\n{base}\n"),
        )?;
        queries(root)?;
        fs::write(root.join(".git/shallow"), format!("{tip}\n"))?;
        queries(root)?;
    }
    Ok(())
}

#[test]
fn invalid_grafts_fail_before_output() -> Result {
    let temp = source("sha1")?;
    let root = temp.path();
    git(root, &["config", "advice.graftFileDeprecated", "false"])?;
    fs::create_dir_all(root.join(".git/info"))?;
    fs::write(
        root.join(".git/info/grafts"),
        format!("{} invalid\n", oid(root, "HEAD")?),
    )?;
    for args in [
        &["merge-base", "main", "main"][..],
        &["branch", "--contains", "HEAD"],
        &["log", "--oneline"],
        &["rev-list", "HEAD"],
    ] {
        // C Git diagnoses bad grafts but may still print an unmodified
        // history. rgit deliberately refuses to emit misleading results.
        let oracle = git_command(root).args(args).output()?;
        assert!(
            String::from_utf8_lossy(&oracle.stderr).contains("graft"),
            "{oracle:?}"
        );
        let out = rgit(root, args)?;
        assert_eq!(out.status.code(), Some(128), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("graft"));
    }
    Ok(())
}

fn divergent() -> Result<tempfile::TempDir> {
    let temp = source("sha1")?;
    let root = temp.path();
    git(root, &["clone", "--depth=1", &file_url(root)?, "work"])?;
    let work = root.join("work");
    configure(&work)?;
    git(&work, &["checkout", "-b", "side"])?;
    commit(&work, "side")?;
    git(&work, &["checkout", "main"])?;
    commit(&work, "ours")?;
    Ok(temp)
}

#[test]
fn shallow_three_way_uses_visible_base() -> Result {
    let temp = divergent()?;
    let work = temp.path().join("work");
    same(&work, &["merge-base", "main", "side"])?;
    let before = cuts(&work)?;
    let args = ["merge", "--no-edit", "side"];
    run(&work, &args)?;
    let result = git(&work, &["log", "-1", "--format=%T %P"])?.stdout;
    git(&work, &["reset", "--hard", "HEAD^"])?;
    git(&work, &args)?;
    assert_eq!(result, git(&work, &["log", "-1", "--format=%T %P"])?.stdout);
    assert_eq!(cuts(&work)?, before);
    git(&work, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn truncated_merge_refuses_before_writing() -> Result {
    let temp = divergent()?;
    let work = temp.path().join("work");
    let tip = oid(&work, "main")?;
    fs::write(
        work.join(".git/shallow"),
        format!("{tip}\n{}\n", oid(&work, "side^")?),
    )?;
    same(&work, &["merge-base", "main", "side"])?;
    let args = ["merge", "--no-edit", "side"];
    let expected = git_command(&work).args(args).output()?;
    assert!(!expected.status.success());
    let before = fs::read(work.join(".git/index"))?;
    let actual = rgit(&work, &args)?;
    assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
    assert!(String::from_utf8_lossy(&actual.stderr).contains("unrelated"));
    assert_eq!(oid(&work, "main")?, tip);
    assert_eq!(fs::read(work.join(".git/index"))?, before);
    assert!(!work.join(".git/rgit-integration").exists());
    assert!(!work.join("side").exists());
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn shallow_three_way_recovers_interrupted_publication() -> Result {
    for (point, action) in [
        ("integration.before-checkout", "--abort"),
        ("integration.after-index", "--continue"),
        ("integration.after-ref", "--continue"),
    ] {
        let temp = divergent()?;
        let work = temp.path().join("work");
        let before = cuts(&work)?;
        let original = oid(&work, "main")?;
        let side = oid(&work, "side")?;
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(&work)
            .args(["merge", "--no-edit", "side"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", work.join("no-global-config"))
            .env("RGIT_FAILPOINT", format!("{point}:error"))
            .output()?;
        assert!(
            !out.status.success() && String::from_utf8_lossy(&out.stderr).contains(point),
            "{out:?}"
        );
        let journal = work.join(".git/rgit-integration");
        assert!(journal.exists());
        if point == "integration.after-index" {
            // A different cut hides the base. Keep both the old name and
            // the recoverable journal until the original cut is restored.
            let saved = fs::read(&journal)?;
            let cut = work.join(".git/shallow");
            let initial = fs::read_to_string(&cut)?;
            fs::write(&cut, format!("{initial}{original}\n"))?;
            assert!(!rgit(&work, &["merge", action])?.status.success());
            assert_eq!(fs::read(&journal)?, saved);
            assert_eq!(oid(&work, "HEAD")?, original);
            fs::write(cut, initial)?;
        }
        run(&work, &["merge", action])?;
        if action == "--abort" {
            assert_eq!(oid(&work, "HEAD")?, original);
            assert!(!work.join("side").exists());
        } else {
            assert_eq!(oid(&work, "HEAD^")?, original);
            assert_eq!(oid(&work, "HEAD^2")?, side);
            assert_eq!(fs::read(work.join("side"))?, b"side");
        }
        assert_eq!(cuts(&work)?, before);
        assert!(!journal.exists());
        assert!(git(&work, &["status", "--porcelain"])?.stdout.is_empty());
        git(&work, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn unshallow_does_not_request_cuts_absent_from_the_source() -> Result {
    for http in [false, true] {
        let temp = source("sha1")?;
        let root = temp.path();
        let full = file_url(root)?;
        clients(root, &full, "files")?;
        both(root, &["fetch", "--depth=3"])?;
        git(root, &["clone", "--bare", "--depth=2", &full, "server.git"])?;
        let server = http.then(|| Server::start(root, None, false)).transpose()?;
        let url = match &server {
            Some(s) => s.url.clone(),
            None => file_url(&root.join("server.git"))?,
        };
        both(root, &["fetch", "--unshallow", &url, "main"])?;
        assert_eq!(cuts(&root.join("actual"))?.len(), 2);
        both(root, &["fetch", "--unshallow", "origin"])?;
        git(&root.join("actual"), &["fsck", "--strict"])?;
        if let Some(s) = server {
            s.finish();
        }
    }
    Ok(())
}

#[test]
fn diverged_pull_needs_a_merge_and_preserves_the_cut() -> Result {
    let temp = source("sha1")?;
    let root = temp.path();
    clients(root, &file_url(root)?, "files")?;
    let actual = root.join("actual");
    let oracle = root.join("oracle");
    let before = cuts(&actual)?;
    for path in [&actual, &oracle] {
        commit(path, "local")?;
    }
    commit(root, "remote")?;
    let ff = ["pull", "--ff-only"];
    let expected = git_command(&oracle).args(ff).output()?;
    assert!(!expected.status.success());
    let refused = rgit_subprocess(&actual, &ff)?;
    assert_eq!(refused.status.code(), expected.status.code(), "{refused:?}");
    compare_clients(root)?;
    let merge = ["pull", "--no-rebase"];
    git(&oracle, &merge)?;
    run(&actual, &merge)?;
    let result = ["log", "-1", "--format=%T %P"];
    assert_eq!(git(&actual, &result)?.stdout, git(&oracle, &result)?.stdout);
    assert_eq!(cuts(&actual)?, before);
    git(&actual, &["fsck", "--strict"])?;
    Ok(())
}

fn graft(root: &Path, record: &str) -> Result {
    fs::create_dir_all(root.join(".git/info"))?;
    fs::write(root.join(".git/info/grafts"), format!("{record}\n"))?;
    Ok(())
}

fn compare_logs(root: &Path, cases: &[&[&str]]) -> Result {
    for args in cases {
        for limit in [&[][..], &["-n", "2"]] {
            let mut command = vec!["log"];
            command.extend_from_slice(limit);
            command.extend_from_slice(args);
            same(root, &command)?;
        }
    }
    Ok(())
}

#[test]
fn grafted_log_roots_replacements_and_shallow_precedence() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = source(hash)?;
        let root = temp.path();
        git(root, &["config", "advice.graftFileDeprecated", "false"])?;
        let tip = oid(root, "HEAD")?;
        let middle = oid(root, "HEAD~2")?;
        let cases = [
            &["--format=%H %P / %p"][..],
            &["--parents", "--oneline"],
            &["--graph", "--format=%h %p %s"],
            &["--pretty=raw"],
            &["--format=%H %P", "--", "three"],
            &["--parents", "--format=%H %P", "--", "three"],
        ];
        for packed in [false, true] {
            if packed {
                fs::remove_file(root.join(".git/info/grafts"))?;
                git(root, &["gc", "--quiet"])?;
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--changed-paths"],
                )?;
                assert!(root.join(".git/objects/info/commit-graph").is_file());
            }
            graft(root, &tip)?;
            compare_logs(root, &cases)?;
            graft(root, &format!("{tip} {middle}\n{middle}"))?;
            compare_logs(root, &cases)?;
            same(root, &["show", "-s", "--format=%H %P %p"])?;
            same(root, &["show", "-s", "--pretty=raw"])?;
            fs::write(root.join(".git/shallow"), format!("{tip}\n"))?;
            compare_logs(root, &cases)?;
            fs::remove_file(root.join(".git/shallow"))?;
        }
    }
    Ok(())
}

#[test]
fn grafted_log_merge_selection_lanes_and_headers() -> Result {
    let temp = source("sha1")?;
    let root = temp.path();
    git(root, &["config", "advice.graftFileDeprecated", "false"])?;
    let tip = oid(root, "HEAD")?;
    let first = oid(root, "HEAD~2")?;
    let second = oid(root, "HEAD^")?;
    let base = oid(root, "HEAD~3")?;
    git(root, &["branch", "side", &second])?;
    git(root, &["gc", "--quiet"])?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    graft(root, &format!("{tip} {first} {second}\n{second} {base}"))?;
    compare_logs(
        root,
        &[
            &["--format=%H %P %p"],
            &["--parents"],
            &["--parents", "--oneline"],
            &["--merges", "--format=%H %P"],
            &["--no-merges", "--format=%H %P"],
            &["--first-parent", "--format=%H %P"],
            &["--first-parent", "--graph", "--parents", "--oneline"],
            &["--graph", "--format=%h %p %s"],
            &["--graph", "--parents", "--oneline", "side..main"],
            &["--simplify-by-decoration", "--format=%H %P"],
            &["--ancestry-path", "--format=%H %P", "side..main"],
            &["--pretty=raw"],
        ],
    )?;
    same(root, &["show", "-s", "--format=%H %P %p"])
}

#[test]
fn grafted_log_root_suppresses_stored_merge_header_but_preserves_raw() -> Result {
    let temp = source("sha1")?;
    let root = temp.path();
    git(root, &["config", "advice.graftFileDeprecated", "false"])?;
    let raw = git(
        root,
        &[
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-p",
            "HEAD~2",
            "-m",
            "merge",
        ],
    )?;
    let merge = std::str::from_utf8(&raw.stdout)?.trim();
    let stored = git(root, &["cat-file", "commit", merge])?.stdout;
    graft(root, merge)?;
    compare_logs(
        root,
        &[
            &[merge],
            &["--pretty=raw", merge],
            &["--format=%H %P %p", merge],
        ],
    )?;
    assert_eq!(rgit(root, &["cat-file", "commit", merge])?.stdout, stored);
    Ok(())
}

#[test]
fn grafted_log_rejects_malformed_records_before_output() -> Result {
    let temp = source("sha1")?;
    let root = temp.path();
    let tip = oid(root, "HEAD")?;
    graft(root, &format!("{tip}\n{tip} invalid"))?;
    for args in [
        &["log", "--parents"][..],
        &["log", "-1", "--format=%H %P"],
        &["log", "--graph", "--oneline"],
        &["show", "-s", "--pretty=raw"],
    ] {
        let out = rgit(root, args)?;
        assert_eq!(out.status.code(), Some(128), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("malformed commit grafts"));
    }
    Ok(())
}
