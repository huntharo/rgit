//! PWR-664. Independent fixtures built from the clean-room family catalog.
use crate::support::{Result, git, git_command, rgit};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::{TempDir, tempdir};

fn init(hash: &str) -> Result<TempDir> {
    let repo = tempdir()?;
    git(
        repo.path(),
        &["init", "-b", "main", "--object-format", hash],
    )?;
    git(repo.path(), &["config", "core.autocrlf", "false"])?;
    Ok(repo)
}

fn commit(p: &Path, file: &str, contents: &str, subject: &str) -> Result {
    fs::write(p.join(file), contents)?;
    git(p, &["add", "--", file])?;
    git(p, &["commit", "-qm", subject])?;
    Ok(())
}

fn history() -> Result<TempDir> {
    let repo = init("sha1")?;
    let p = repo.path();
    commit(p, "lines", "one\nneedle red\nthree\n", "base")?;
    commit(p, "lines", "zero\none\nneedle red\nthree\n", "insert")?;
    commit(p, "lines", "zero\none\nneedle blue\nthree\n", "replace")?;
    commit(p, "elsewhere", "other\n", "unrelated")?;
    Ok(repo)
}

fn compare(p: &Path, args: &[&str]) -> Result {
    let expected = git(p, args)?;
    let actual = rgit(p, args)?;
    assert!(
        actual.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        actual.stdout,
        expected.stdout,
        "{args:?}\nactual {:?}\nexpected {:?}",
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout)
    );
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    Ok(())
}

fn stdin_git(p: &Path, args: &[&str], bytes: &[u8]) -> Result<String> {
    let mut proc = git_command(p)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    proc.stdin
        .take()
        .ok_or("missing git fixture stdin")?
        .write_all(bytes)?;
    let result = proc.wait_with_output()?;
    assert!(result.status.success(), "{args:?}");
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

// upstream=t4202
#[test]
fn log_selection_before_reverse() -> Result {
    let r = history()?;
    compare(
        r.path(),
        &[
            "log",
            "--reverse",
            "--skip=1",
            "-n2",
            "--format=%H %s",
            "--",
            "lines",
        ],
    )
}

// upstream=t4203
#[test]
fn mailmap_preserves_original_and_canonical_fields() -> Result {
    let r = history()?;
    let p = r.path();
    fs::write(
        p.join(".mailmap"),
        "Canonical Person <real@example.invalid> Test <test@example.invalid>\n",
    )?;
    for flag in ["--use-mailmap", "--no-use-mailmap"] {
        compare(p, &["log", "-1", flag, "--pretty=full"])?;
        compare(
            p,
            &[
                "log",
                "-1",
                flag,
                "--format=%an %aN %ae %aE %al %aL %cl %cL",
            ],
        )?;
    }
    Ok(())
}

// upstream=t4205
#[test]
fn format_separators_and_parent_bytes() -> Result {
    let r = history()?;
    for flag in [
        "--pretty=format:%H%x00%P%n%s",
        "--format=tformat:%h %ad %s%%",
        "--pretty=fuller",
    ] {
        compare(r.path(), &["log", flag, "--date=iso-strict"])?;
    }
    Ok(())
}

// upstream=t4209
#[test]
fn count_change_differs_from_line_match() -> Result {
    let r = history()?;
    for flag in ["-Sneedle", "-Gneedle (red|blue)", "-Sneedle blue"] {
        compare(r.path(), &["log", "--format=%s", "--name-only", flag])?;
    }
    compare(
        r.path(),
        &["log", "--format=%s", "--pickaxe-regex", "-Sneedle.*blue"],
    )
}

// upstream=t4210
#[test]
fn commit_encoding_and_output_encoding_are_independent() -> Result {
    let r = init("sha1")?;
    let p = r.path();
    let message = b"caf\xe9\n\ncr\xe8me\n";
    stdin_git(
        p,
        &[
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit",
            "-q",
            "--allow-empty",
            "-F",
            "-",
        ],
        message,
    )?;
    let stored = git(p, &["cat-file", "commit", "HEAD"])?.stdout;
    assert!(stored.ends_with(message));
    for flag in [
        "--encoding=UTF-8",
        "--encoding=ISO-8859-1",
        "--encoding=none",
    ] {
        compare(p, &["log", flag, "--format=%e:%s%n%b"])?;
        compare(p, &["log", flag, "--pretty=raw"])?;
    }
    compare(p, &["log", "--format=%s", "--grep=café"])
}

// upstream=t4211
#[test]
fn line_history_tracks_shifted_range() -> Result {
    let r = history()?;
    compare(r.path(), &["log", "--format=%s", "-L3,3:lines"])?;
    compare(r.path(), &["log", "-s", "--format=%s", "-L", "3,+1:lines"])
}

// upstream=t4212
#[test]
fn malformed_tree_header_fails_before_output() -> Result {
    let r = history()?;
    let p = r.path();
    let id = stdin_git(
        p,
        &[
            "hash-object",
            "--literally",
            "-w",
            "-t",
            "commit",
            "--stdin",
        ],
        b"tree broken\nauthor A <a@b> 1234567890 +0000\n\
          committer A <a@b> 1234567890 +0000\n\ninvalid\n",
    )?;
    let args = ["log", "-1", "--format=%s", &id];
    for o in [git_command(p).args(args).output()?, rgit(p, &args)?] {
        assert!(!o.status.success() && o.stdout.is_empty() && !o.stderr.is_empty());
    }
    Ok(())
}

// upstream=t4213
#[test]
fn tabs_in_indented_messages() -> Result {
    let r = init("sha1")?;
    let p = r.path();
    commit(p, "file", "v", "abc\tx\ty\n\né\tz")?;
    for flag in [
        "--pretty=medium",
        "--pretty=short",
        "--expand-tabs",
        "--expand-tabs=4",
        "--no-expand-tabs",
        "--expand-tabs=0",
    ] {
        compare(p, &["log", flag])?;
        compare(p, &["show", "-s", flag])?;
    }
    Ok(())
}

fn node(p: &Path, msg: &str, time: u32, parents: &[&str]) -> Result<String> {
    let mut cmd = git_command(p);
    cmd.args(["commit-tree", "HEAD^{tree}", "-m", msg])
        .env("GIT_COMMITTER_DATE", format!("{time} +0000"));
    for parent in parents {
        cmd.args(["-p", parent]);
    }
    let out = cmd.output()?;
    assert!(out.status.success());
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

// upstream=t4214
#[test]
fn octopus_shared_base_collapses_lanes() -> Result {
    let r = init("sha256")?;
    let p = r.path();
    commit(p, "f", "v", "root")?;
    let parents = (0..4)
        .map(|i| node(p, &format!("arm{i}"), 1800000000 + i, &["HEAD"]))
        .collect::<Result<Vec<_>>>()?;
    let tip = node(
        p,
        "octopus",
        1800000010,
        &parents.iter().map(String::as_str).collect::<Vec<_>>(),
    )?;
    compare(p, &["log", "--graph", "--format=%s", &tip])
}

// upstream=t4215
#[test]
fn graph_order_with_parent_newer_than_merge() -> Result {
    let r = init("sha1")?;
    let p = r.path();
    commit(p, "f", "v", "root")?;
    let left = node(p, "left", 1900000000, &["HEAD"])?;
    let right = node(p, "right", 1800000000, &["HEAD"])?;
    let tip = node(p, "join", 1700000000, &[&left, &right])?;
    compare(p, &["log", "--graph", "--format=%s", &tip])?;
    for order in ["--date-order", "--topo-order", "--author-date-order"] {
        compare(p, &["log", order, "--format=%s", &tip])?;
    }
    Ok(())
}

// upstream=t4216
#[test]
fn bloom_misses_preserve_path_history() -> Result {
    let r = history()?;
    let p = r.path();
    git(
        p,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    let bytes = fs::read(p.join(".git/objects/info/commit-graph"))?;
    assert!(bytes.windows(4).any(|w| w == b"BDAT"));
    for path in ["lines", "elsewhere", "absent", "li*"] {
        compare(p, &["log", "--format=%H", "--", path])?;
    }
    // HEAD only changed "elsewhere". Removing its loose tree makes the
    // difference between an actual negative lookup and a full walk observable.
    let tree = String::from_utf8(git(p, &["rev-parse", "HEAD^{tree}"])?.stdout)?;
    let (dir, name) = tree.trim().split_at(2);
    fs::rename(
        p.join(".git/objects").join(dir).join(name),
        p.join("held-tree"),
    )?;
    let args = ["log", "--format=%H", "--", "lines"];
    compare(p, &args)?;
    git(p, &["config", "core.commitGraph", "false"])?;
    for out in [git_command(p).args(args).output()?, rgit(p, &args)?] {
        assert!(!out.status.success() && out.stdout.is_empty());
    }
    Ok(())
}

fn refuses_filter(p: &Path, flags: &[&str]) -> Result {
    let refs = git(p, &["show-ref"])?.stdout;
    let index = fs::read(p.join(".git/index"))?;
    let out = rgit(p, flags)?;
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("filter-branch"));
    assert!(!p.join("executed").exists());
    assert_eq!(refs, git(p, &["show-ref"])?.stdout);
    assert_eq!(index, fs::read(p.join(".git/index"))?);
    Ok(())
}

// upstream=t7003
#[test]
fn refuse_shell_filter_without_rewriting_refs() -> Result {
    let r = history()?;
    refuses_filter(
        r.path(),
        &[
            "filter-branch",
            "--tree-filter",
            "echo touched >executed",
            "HEAD",
        ],
    )
}

// upstream=t7008
#[test]
fn refuse_null_object_index_filter() -> Result {
    let r = history()?;
    let p = r.path();
    let tree = stdin_git(
        p,
        &["mktree", "--missing"],
        b"100644 blob 0000000000000000000000000000000000000000\tmissing\n",
    )?;
    let tip = String::from_utf8(
        git(p, &["commit-tree", &tree, "-p", "HEAD", "-m", "null entry"])?.stdout,
    )?;
    git(p, &["update-ref", "refs/heads/broken", tip.trim()])?;
    assert!(
        git(p, &["ls-tree", "broken"])?
            .stdout
            .ends_with(b"\tmissing\n")
    );
    refuses_filter(
        p,
        &[
            "filter-branch",
            "--force",
            "--prune-empty",
            "--index-filter",
            "echo touched >executed",
            "broken",
        ],
    )
}

// upstream=t7010
#[test]
fn setup_from_subdirectory() -> Result {
    let r = history()?;
    let p = r.path();
    let sub = p.join("nested");
    fs::create_dir(&sub)?;
    commit(p, "nested/lines", "v", "nested")?;
    compare(&sub, &["log", "--format=%s", "--", "lines"])?;
    compare(&sub, &["ls-files", "--full-name", "--", "."])
}

// upstream=t7011
#[test]
fn skipped_worktree_paths_hide_missing_and_dirty_files() -> Result {
    let r = history()?;
    let p = r.path();
    git(
        p,
        &["update-index", "--skip-worktree", "lines", "elsewhere"],
    )?;
    fs::remove_file(p.join("lines"))?;
    fs::write(p.join("elsewhere"), "dirty")?;
    compare(p, &["ls-files", "-t"])?;
    compare(p, &["status", "--porcelain=v2"])?;
    compare(p, &["diff", "--name-only"])
}

// upstream=t7012
#[test]
fn toggle_skip_worktree_preserves_blob_and_worktree() -> Result {
    let r = history()?;
    let p = r.path();
    fs::write(p.join("lines"), "local")?;
    let before = git(p, &["ls-files", "--stage"])?.stdout;
    for flag in ["--skip-worktree", "--no-skip-worktree"] {
        let old = fs::read(p.join(".git/index"))?;
        let args = ["update-index", flag, "lines"];
        git(p, &args)?;
        let expected = git(p, &["ls-files", "-t", "--stage"])?.stdout;
        fs::write(p.join(".git/index"), old)?;
        let o = rgit(p, &args)?;
        assert!(o.status.success(), "{:?}", o.stderr);
        assert_eq!(git(p, &["ls-files", "-t", "--stage"])?.stdout, expected);
        assert_eq!(git(p, &["ls-files", "--stage"])?.stdout, before);
        assert_eq!(fs::read(p.join("lines"))?, b"local");
        compare(p, &["status", "--short"])?;
    }
    Ok(())
}

// upstream=t7030
#[test]
fn unsigned_tag_never_emits_verified_format() -> Result {
    let r = history()?;
    let p = r.path();
    git(p, &["tag", "-a", "unsigned", "-m", "no signature"])?;
    for flag in ["--format=%(tag)", "--verbose", "--raw"] {
        let args = ["verify-tag", flag, "unsigned"];
        let expected = git_command(p).args(args).output()?;
        let actual = rgit(p, &args)?;
        assert_eq!(expected.status.code(), Some(1));
        assert_eq!(actual.status.code(), expected.status.code());
        assert_eq!(actual.stdout, expected.stdout);
        assert_eq!(actual.stderr, expected.stderr);
    }
    Ok(())
}

// upstream=t7031
#[test]
fn ssh_signature_requires_allowed_git_signer() -> Result {
    let r = history()?;
    let p = r.path();
    let key = Command::new("ssh-keygen")
        .current_dir(p)
        .args(["-q", "-t", "ed25519", "-N", "", "-f", "key"])
        .output();
    if key
        .as_ref()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        eprintln!("SKIP t7031: ssh-keygen unavailable");
        return Ok(());
    }
    assert!(key?.status.success());
    for (name, value) in [
        ("gpg.format", "ssh"),
        ("user.signingKey", "key"),
        ("gpg.ssh.allowedSignersFile", "signers"),
    ] {
        git(p, &["config", name, value])?;
    }
    git(p, &["tag", "-s", "release", "-m", "signed release"])?;
    let public = fs::read_to_string(p.join("key.pub"))?;
    fs::write(
        p.join("signers"),
        format!("test@example.invalid namespaces=\"git\" {public}"),
    )?;
    compare(p, &["verify-tag", "-v", "release"])?;
    compare(
        p,
        &[
            "verify-tag",
            "--format=%(tag) %(objectname) %(subject)",
            "release",
        ],
    )?;
    fs::write(
        p.join("signers"),
        format!("test@example.invalid namespaces=\"other\" {public}"),
    )?;
    let args = ["verify-tag", "--format=%(tag)", "release"];
    for o in [git_command(p).args(args).output()?, rgit(p, &args)?] {
        assert_eq!(o.status.code(), Some(1));
        assert!(o.stdout.is_empty());
    }
    Ok(())
}

// upstream=t7060
#[test]
fn unborn_then_staged_and_dirty() -> Result {
    let r = init("sha256")?;
    let p = r.path();
    fs::write(p.join("two words"), "new")?;
    git(p, &["add", "two words"])?;
    fs::write(p.join("two words"), "modified")?;
    for format in ["--short", "--porcelain=v1", "--porcelain=v2"] {
        compare(p, &["status", format, "--branch"])?;
    }
    Ok(())
}

// upstream=t7061
#[test]
fn ignored_directories_and_matching_files() -> Result {
    let r = init("sha1")?;
    let p = r.path();
    commit(p, ".gitignore", "out/\n*.tmp\n", "patterns")?;
    for dir in ["out", "only", "mixed"] {
        fs::create_dir(p.join(dir))?;
        fs::write(p.join(dir).join("a.tmp"), "x")?;
    }
    fs::write(p.join("mixed/visible"), "x")?;
    fs::create_dir(p.join("mixed/cache"))?;
    fs::write(p.join("mixed/cache/only.tmp"), "x")?;
    fs::create_dir_all(p.join("empty/out"))?;
    let invalid = ["status", "--ignored=matching", "-uno"];
    assert_eq!(
        git_command(p).args(invalid).output()?.status.code(),
        Some(128)
    );
    assert_eq!(rgit(p, &invalid)?.status.code(), Some(128));
    for flag in [
        "--ignored=traditional",
        "--ignored=matching",
        "--ignored=no",
        "--ignored",
    ] {
        for mode in ["-unormal", "-uall"] {
            compare(p, &["status", "--porcelain", flag, mode])?;
        }
    }
    Ok(())
}

// upstream=t7508
#[test]
fn staged_rename_and_untracked_paths() -> Result {
    let r = history()?;
    let p = r.path();
    git(p, &["mv", "elsewhere", "two words"])?;
    fs::write(p.join("lines"), "changed")?;
    fs::write(p.join("other"), "new")?;
    for format in ["--short", "--porcelain=v1", "--porcelain=v2"] {
        compare(p, &["status", format, "--branch", "-z"])?;
    }
    compare(p, &["status"])
}

// upstream=t7512
#[test]
fn conflict_and_operation_hints() -> Result {
    let r = history()?;
    let p = r.path();
    git(p, &["checkout", "-b", "topic"])?;
    commit(p, "lines", "topic\n", "topic change")?;
    git(p, &["checkout", "main"])?;
    commit(p, "lines", "main\n", "main change")?;
    for op in ["merge", "rebase"] {
        assert_eq!(
            git_command(p).args([op, "topic"]).output()?.status.code(),
            Some(1)
        );
        compare(p, &["status", "--porcelain=v2", "--branch"])?;
        compare(p, &["status"])?;
        git(p, &["add", "lines"])?;
        compare(p, &["status"])?;
        git(p, &[op, "--abort"])?;
    }
    Ok(())
}

// upstream=t7515
#[cfg(unix)]
#[test]
fn symlink_target_change_and_type_change() -> Result {
    let r = history()?;
    let p = r.path();
    let link = p.join("link");
    std::os::unix::fs::symlink("lines", &link)?;
    git(p, &["add", "link"])?;
    git(p, &["commit", "-m", "link"])?;
    fs::remove_file(&link)?;
    std::os::unix::fs::symlink("missing", &link)?;
    compare(p, &["status", "--porcelain=v2"])?;
    fs::remove_file(&link)?;
    fs::write(&link, "missing")?;
    compare(p, &["status", "--short"])
}

// upstream=t7519
#[test]
fn missing_monitor_falls_back_without_index_refresh() -> Result {
    let r = history()?;
    let p = r.path();
    fs::write(p.join("lines"), "edited")?;
    fs::remove_file(p.join("elsewhere"))?;
    let expected = git(p, &["status", "--porcelain=v2"])?.stdout;
    git(p, &["config", "core.fsmonitor", ".git/unavailable-monitor"])?;
    let before = fs::read(p.join(".git/index"))?;
    let actual = rgit(p, &["status", "--porcelain=v2"])?;
    assert!(actual.status.success());
    assert_eq!(actual.stdout, expected);
    assert_eq!(before, fs::read(p.join(".git/index"))?);
    Ok(())
}
