//! PWR-657. Independent fixtures suggested by the clean-room family catalog.
//! Compare raw bytes (including NULs, missing newlines and SGR escapes).
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};
use tempfile::{TempDir, tempdir};

fn base(hash: &str, text: impl AsRef<[u8]>) -> Result<TempDir> {
    let dir = tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    fs::write(root.join("notes"), text)?;
    commit(root, "initial")?;
    Ok(dir)
}

fn commit(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-m", subject])?;
    Ok(())
}

fn compare(root: &Path, args: &[&str], code: i32) -> Result<Vec<u8>> {
    let expected = git_command(root).args(args).output()?;
    assert_eq!(
        expected.status.code(),
        Some(code),
        "git {args:?}: {expected:?}"
    );
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        Some(code),
        "rgit {args:?}: {actual:?}"
    );
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    assert!(
        actual.stdout == expected.stdout,
        "{args:?}\ngit {:?}\nrgit {:?}",
        String::from_utf8_lossy(&expected.stdout),
        String::from_utf8_lossy(&actual.stdout)
    );
    Ok(actual.stdout)
}

// upstream=t3206
#[test]
fn range_diff_reworded_series() -> Result {
    let dir = base("sha1", "heading\n")?;
    let root = dir.path();
    git(root, &["branch", "start"])?;
    fs::write(root.join("notes"), "heading\nsecond\nthird\n")?;
    commit(root, "expand")?;
    git(root, &["branch", "previous"])?;
    git(root, &["commit", "--amend", "-m", "expand notes"])?;
    fs::write(root.join("appendix"), "more\n")?;
    commit(root, "append")?;
    let rows = compare(root, &["range-diff", "start..previous", "start..main"], 0)?;
    assert!(rows.contains(&b'!') && rows.contains(&b'>'));
    assert_eq!(
        compare(root, &["range-diff", "start", "previous", "main"], 0)?,
        rows
    );
    Ok(())
}

// upstream=t4001
#[test]
fn rename_threshold_and_copy_source() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = base(hash, "one\ntwo\nsix\nten\n")?;
        let root = dir.path();
        git(root, &["mv", "notes", "revised"])?;
        fs::write(root.join("revised"), "one\ntwo\nsix\nnew\n")?;
        git(root, &["add", "-A"])?;
        for flag in ["-M", "-M75%", "-M76%", "--no-renames"] {
            compare(root, &["diff", "--cached", flag, "--name-status", "-z"], 0)?;
        }
        compare(root, &["diff", "--cached", "-M"], 0)?;
        commit(root, "rename")?;
        fs::copy(root.join("revised"), root.join("excerpt"))?;
        fs::write(root.join("revised"), "different\n")?;
        git(root, &["add", "-A"])?;
        compare(root, &["diff", "--cached", "-C", "--summary"], 0)?;
    }
    Ok(())
}

// upstream=t4004
#[cfg(unix)]
#[test]
fn symlink_rename_and_type_boundary() -> Result {
    let dir = base("sha1", "absent")?;
    let root = dir.path();
    std::os::unix::fs::symlink("absent", root.join("link"))?;
    commit(root, "dangling")?;
    git(root, &["mv", "link", "shortcut"])?;
    fs::remove_file(root.join("notes"))?;
    std::os::unix::fs::symlink("absent", root.join("pointer"))?;
    git(root, &["add", "-A"])?;
    compare(root, &["diff", "--cached", "-C", "--name-status"], 0)?;
    compare(root, &["diff", "--cached", "-M"], 0)?;
    Ok(())
}

// upstream=t4006
#[cfg(unix)]
#[test]
fn executable_mode_without_content_change() -> Result {
    use std::os::unix::fs::PermissionsExt;
    let dir = base("sha1", "unchanged\n")?;
    let root = dir.path();
    git(root, &["config", "core.filemode", "true"])?;
    fs::set_permissions(root.join("notes"), fs::Permissions::from_mode(0o755))?;
    compare(root, &["diff", "--summary", "--exit-code"], 0)?;
    compare(root, &["diff", "--summary", "-p", "--exit-code"], 1)?;
    for flag in ["--stat", "--shortstat", "-p"] {
        compare(root, &["diff", flag, "--exit-code"], 1)?;
    }
    Ok(())
}

// upstream=t4007
#[test]
fn three_destinations_share_one_source() -> Result {
    let dir = base("sha1", "shared\nbody\n")?;
    let root = dir.path();
    for name in ["alpha", "beta", "gamma"] {
        fs::copy(root.join("notes"), root.join(name))?;
    }
    git(root, &["add", "-A"])?;
    for remove in [false, true] {
        if remove {
            git(root, &["rm", "notes"])?;
        }
        compare(
            root,
            &["diff", "--cached", "--find-copies-harder", "--name-status"],
            0,
        )?;
        compare(root, &["diff", "--cached", "-C", "--summary"], 0)?;
        compare(
            root,
            &["diff", "--cached", "--quiet", "--find-copies-harder"],
            1,
        )?;
    }
    // Divergent renames on two tips. Compare each side from the common
    // base and the direct transition between the two destinations.
    git(root, &["restore", "--staged", "."])?;
    git(root, &["restore", "notes"])?;
    git(root, &["branch", "start"])?;
    git(root, &["mv", "notes", "catalog"])?;
    git(root, &["commit", "-m", "catalog"])?;
    git(root, &["checkout", "-b", "alternate", "start"])?;
    git(root, &["mv", "notes", "ledger"])?;
    git(root, &["commit", "-m", "ledger"])?;
    for range in ["main...alternate", "alternate...main", "main..alternate"] {
        compare(root, &["diff", "-M", "--name-status", range], 0)?;
    }
    Ok(())
}

// upstream=t4011
#[cfg(unix)]
#[test]
fn symlink_target_and_regular_file_transition() -> Result {
    let dir = base("sha1", "value\n")?;
    let root = dir.path();
    let link = root.join("link");
    std::os::unix::fs::symlink("notes", &link)?;
    commit(root, "link")?;
    fs::remove_file(&link)?;
    std::os::unix::fs::symlink("missing", &link)?;
    compare(root, &["diff", "-w"], 0)?;
    fs::remove_file(&link)?;
    fs::write(&link, "notes")?;
    compare(root, &["diff", "--exit-code"], 1)?;
    Ok(())
}

// upstream=t4012
#[test]
fn binary_literal_and_summary() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = base(hash, b"one\0two\xff")?;
        let root = dir.path();
        fs::write(root.join("notes"), b"three\0four\xfe")?;
        for flag in ["-p", "--binary", "--stat", "--numstat", "--shortstat"] {
            compare(root, &["diff", flag, "--exit-code"], 1)?;
        }
    }
    Ok(())
}

// upstream=t4013
#[test]
fn formats_distinguish_index_and_worktree() -> Result {
    let dir = base("sha256", "first\n")?;
    let root = dir.path();
    fs::write(root.join("new item"), "next\n")?;
    fs::write(root.join("notes"), "second\n")?;
    git(root, &["add", "-A"])?;
    fs::write(root.join("notes"), "third\n")?;
    for flag in ["--raw", "--name-only", "--name-status", "--numstat"] {
        compare(root, &["diff", flag, "--cached", "-z"], 0)?;
        compare(root, &["diff", flag, "-z", "--", "notes"], 0)?;
    }
    compare(root, &["diff", "HEAD", "--stat", "-p"], 0)?;
    fs::write(root.join("new item"), "two\n")?;
    compare(root, &["diff", "--", "new item"], 0)?;
    Ok(())
}

// upstream=t4015
#[test]
fn ignore_cr_is_narrower_than_ignore_eol() -> Result {
    let dir = base("sha1", "ab cd\nef\ngh\n")?;
    let root = dir.path();
    fs::write(root.join("notes"), "ab cd\r\nef \r\ngh\n")?;
    compare(root, &["diff", "--ignore-space-at-eol", "--exit-code"], 0)?;
    compare(root, &["diff", "--ignore-cr-at-eol", "--exit-code"], 1)?;
    fs::write(root.join("notes"), "ab cd\r\nef\r\ngh\r\n")?;
    compare(root, &["diff", "--ignore-cr-at-eol", "--quiet"], 0)?;
    fs::write(root.join("notes"), "ab cd\nef\ngh\r")?;
    compare(root, &["diff", "--ignore-cr-at-eol", "--exit-code"], 1)?;
    Ok(())
}

// upstream=t4017
#[test]
fn check_combines_error_and_change_bits() -> Result {
    let dir = base("sha1", "header\n")?;
    let root = dir.path();
    fs::write(root.join("notes"), "header\n \tvalue  \n\n")?;
    compare(root, &["diff", "--check"], 2)?;
    compare(root, &["diff", "--check", "--exit-code"], 3)?;
    git(root, &["add", "notes"])?;
    compare(root, &["diff", "--check", "--exit-code"], 0)?;
    compare(root, &["diff", "--cached", "--exit-code"], 1)?;
    Ok(())
}

// upstream=t4018
#[test]
fn attribute_function_heading() -> Result {
    let dir = base("sha1", "## Topic\nordinary\n  old\n")?;
    let root = dir.path();
    fs::write(root.join(".gitattributes"), "notes diff=outline\n")?;
    git(root, &["config", "diff.outline.xfuncname", "^## .+$"])?;
    fs::write(root.join("notes"), "## Topic\nordinary\n  new\n")?;
    compare(root, &["diff", "-U1"], 0)?;
    compare(root, &["diff", "-U0"], 0)?;
    git(root, &["config", "diff.outline.funcname", "^ordinary"])?;
    compare(root, &["diff", "-U0"], 0)?;
    git(root, &["config", "--unset", "diff.outline.funcname"])?;
    git(
        root,
        &["config", "diff.outline.xfuncname", "!^ordinary\n^[a-z#]"],
    )?;
    compare(root, &["diff", "-U0"], 0)?;
    Ok(())
}

// upstream=t4020
#[test]
fn external_diff_requires_explicit_opt_out() -> Result {
    let dir = base("sha1", "old\n")?;
    let root = dir.path();
    fs::write(root.join("notes"), "new\n")?;
    git(
        root,
        &["config", "diff.external", "echo unexpected > invoked"],
    )?;
    let refused = rgit(root, &["diff"])?;
    assert!(!root.join("invoked").exists());
    assert_eq!(refused.status.code(), Some(128));
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("diff.external"));
    compare(root, &["diff", "--no-ext-diff"], 0)?;
    compare(root, &["diff", "--quiet"], 1)?;
    assert!(!root.join("invoked").exists());
    Ok(())
}

// upstream=t4025
#[test]
fn hunk_heading_is_bounded_and_trims_space() -> Result {
    let title = "Chapter".repeat(14);
    let dir = base("sha1", format!("{title}\n  before\n_short  \n  last\n"))?;
    fs::write(
        dir.path().join("notes"),
        format!("{title}\n  after\n_short  \n  end\n"),
    )?;
    compare(dir.path(), &["diff", "-U0"], 0)?;
    Ok(())
}

// upstream=t4026
#[test]
fn color_only_when_requested() -> Result {
    let dir = base("sha1", "header\nold\n")?;
    fs::write(dir.path().join("notes"), "header\nnew\n")?;
    for mode in ["--color", "--color=always", "--color=auto", "--no-color"] {
        compare(dir.path(), &["diff", mode, "-U0"], 0)?;
    }
    Ok(())
}

// upstream=t4033
#[test]
fn patience_aligns_unique_anchors() -> Result {
    let dir = base("sha1", "x\nx\nx\nx\nx\nA\ny\ny\ny\ny\ny\n")?;
    let root = dir.path();
    fs::write(root.join("notes"), "A\nx\nx\nx\nx\nx\ny\ny\ny\ny\ny\n")?;
    let patch = compare(root, &["diff", "--patience"], 0)?;
    assert_ne!(patch, git(root, &["diff", "--minimal"])?.stdout);
    git(root, &["config", "diff.algorithm", "patience"])?;
    assert_eq!(compare(root, &["diff"], 0)?, patch);
    compare(root, &["diff", "--diff-algorithm=myers"], 0)?;
    Ok(())
}

// upstream=t4034
#[test]
fn words_across_line_breaks() -> Result {
    let dir = base("sha1", "common blue\nriver bank\n")?;
    fs::write(dir.path().join("notes"), "common green hill\nriver shore\n")?;
    for mode in ["--word-diff", "--word-diff=porcelain", "--word-diff=none"] {
        compare(dir.path(), &["diff", mode], 0)?;
    }
    Ok(())
}

// upstream=t4035
#[test]
fn quiet_honors_ignored_content_and_paths() -> Result {
    let dir = base("sha1", "a b\n")?;
    let root = dir.path();
    fs::write(root.join("notes"), "ab  \n")?;
    compare(root, &["diff", "--quiet", "-w"], 0)?;
    compare(root, &["diff", "--quiet", "-b"], 1)?;
    compare(root, &["diff", "--quiet", "--", "elsewhere"], 0)?;
    compare(root, &["diff", "--quiet", "--stat", "-p"], 1)?;
    Ok(())
}

// upstream=t4038
#[test]
fn combined_merge_resolution() -> Result {
    let dir = base("sha1", "shared\nbase\n")?;
    let root = dir.path();
    git(root, &["checkout", "-b", "topic"])?;
    fs::write(root.join("notes"), "shared\nright\n")?;
    commit(root, "right")?;
    git(root, &["checkout", "main"])?;
    fs::write(root.join("notes"), "shared\nleft\n")?;
    commit(root, "left")?;
    assert_eq!(
        git_command(root)
            .args(["merge", "topic"])
            .output()?
            .status
            .code(),
        Some(1)
    );
    fs::write(root.join("notes"), "shared\nresolution\n")?;
    for flag in ["-c", "--cc"] {
        compare(root, &["diff", flag], 0)?;
    }
    commit(root, "resolved")?;
    for flag in ["-c", "--cc"] {
        compare(root, &["diff", flag, "HEAD^!"], 0)?;
    }
    Ok(())
}

// upstream=t4040
#[test]
fn cached_whitespace_status() -> Result {
    let dir = base("sha1", "a b\n")?;
    let root = dir.path();
    fs::write(root.join("notes"), "a\t  b\n")?;
    git(root, &["add", "notes"])?;
    compare(root, &["diff", "--cached", "--exit-code", "-b"], 0)?;
    compare(root, &["diff", "--cached", "--quiet", "-b"], 0)?;
    compare(
        root,
        &["diff", "--cached", "--exit-code", "--ignore-space-at-eol"],
        1,
    )?;
    fs::write(root.join("notes"), "a b\n\n")?;
    compare(
        root,
        &["diff", "HEAD", "--ignore-blank-lines", "--exit-code"],
        0,
    )?;
    Ok(())
}

#[test]
fn adaptive_patch_abbreviations() -> Result {
    use std::{io::Write, process::Stdio};
    let repo = base("sha1", "20738")?;
    let root = repo.path();
    git(root, &["config", "core.abbrev", "auto"])?;
    fs::write(root.join("notes"), "37901")?;
    git(root, &["add", "notes"])?;
    // Both stored blobs start with 65ba8ca.
    compare(root, &["diff", "--cached"], 0)?;
    fs::write(root.join("notes"), "unique")?;
    compare(root, &["diff"], 0)?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let mut pipe =
            std::io::BufWriter::new(child.stdin.take().ok_or("missing fast-import stdin")?);
        for i in 0..16384 {
            writeln!(pipe, "blob\ndata 8\n{i:08}")?;
        }
        pipe.flush()?;
    }
    assert!(child.wait()?.success());
    compare(root, &["diff"], 0)?;
    compare(root, &["diff", "--abbrev=6"], 0)?;
    git(root, &["clone", "--shared", ".", "borrower"])?;
    let borrower = root.join("borrower");
    fs::write(borrower.join("notes"), "unique")?;
    compare(&borrower, &["diff"], 0)?;
    Ok(())
}

#[test]
fn slide_deletion_past_blank_separator() -> Result {
    // orca 499bde7..001846c, reduced to the repeated separator.
    let repo = base(
        "sha1",
        "one\ntwo\nthree\n\n// cache\nfunction drop() {\n  work()\n}\n\nfunction keep() {}\n",
    )?;
    let root = repo.path();
    fs::write(
        root.join("notes"),
        "one\ntwo\nthree\n\nfunction keep() {}\n",
    )?;
    for option in [
        "--full-index",
        "--histogram",
        "--patience",
        "--no-indent-heuristic",
    ] {
        compare(root, &["diff", option], 0)?;
    }
    // Repeating the first line of the next block makes either split valid.
    let repo = base("sha1", "one\ntwo\nthree\n\na\n\na\n}\n\nb\n")?;
    fs::write(repo.path().join("notes"), "one\ntwo\nthree\n\na\n}\n\nb\n")?;
    compare(repo.path(), &["diff", "--full-index"], 0)?;
    Ok(())
}

#[test]
fn binary_append_delta_matches_and_reverses() -> Result {
    let mut seed = 12_u32;
    let mut bytes = vec![0; 2048];
    for b in &mut bytes[1..] {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (seed >> 24) as u8;
    }
    let repo = base("sha1", &bytes)?;
    let root = repo.path();
    bytes.extend_from_slice(b"xyz");
    fs::write(root.join("notes"), &bytes)?;
    let patch = compare(root, &["diff", "--binary"], 0)?;
    assert!(patch.windows(6).any(|w| w == b"delta "));
    fs::write(root.join("p"), patch)?;
    git(root, &["apply", "-R", "p"])?;
    assert!(rgit(root, &["apply", "p"])?.status.success());
    assert_eq!(fs::read(root.join("notes"))?, bytes);
    Ok(())
}

#[test]
#[ignore = "large patch differential, writes over 128 MiB"]
fn apply_stream_over_128_mib() -> Result {
    use std::io::Write;
    let repo = tempdir()?;
    let root = repo.path();
    git(root, &["init"])?;
    let mut patch = fs::File::create(root.join("large.patch"))?;
    let body = vec![b'x'; 1024 * 1024];
    for i in 0..129 {
        writeln!(
            patch,
            "diff --git a/p{i} b/p{i}\nnew file mode 100644\n--- /dev/null\n+++ b/p{i}\n@@ -0,0 +1 @@"
        )?;
        write!(patch, "+{i}")?;
        patch.write_all(&body)?;
        writeln!(patch)?;
    }
    drop(patch);
    git(root, &["apply", "--check", "large.patch"])?;
    let out = crate::support::rgit_subprocess(root, &["apply", "large.patch"])?;
    assert!(out.status.success(), "{out:?}");
    git(root, &["apply", "--check", "-R", "large.patch"])?;
    Ok(())
}

#[test]
fn join_insertion_across_repeated_blank() -> Result {
    // gitoxide 5cd746b..57737c2, reduced dependency table.
    let repo = base("sha1", "[deps]\na\nb\n\n[bin]\nc\nd\ne\n")?;
    let root = repo.path();
    fs::write(
        root.join("notes"),
        "[deps]\na\nb\nextra\n\n[lib]\nx\ny\n\n[bin]\nc\nd\ne\n",
    )?;
    compare(root, &["diff", "--full-index"], 0)?;
    Ok(())
}
