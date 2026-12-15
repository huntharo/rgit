use crate::support::{Result, git, same};
use std::fs;

#[test]
fn follow_reordered_lines_across_a_rename() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-b", "main"])?;
    fs::write(root.join("before"), "header\nalpha\nbeta\n\nfooter\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "initial"])?;
    fs::write(root.join("before"), "header\nbeta\n\nalpha\n\nfooter\n")?;
    git(root, &["commit", "-am", "reorder"])?;
    git(root, &["mv", "before", "after"])?;
    git(root, &["commit", "-m", "rename"])?;
    same(root, &["blame", "--line-porcelain", "HEAD", "--", "after"])
}

#[test]
fn oversized_deletion_keeps_exact_renames_and_new_origins() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(
            root,
            &["init", "-b", "main", &format!("--object-format={hash}")],
        )?;
        fs::create_dir(root.join("gone"))?;
        for i in 0..140 {
            fs::write(root.join(format!("gone/{i}")), format!("discard {i}\n"))?;
        }
        let contents = "one\ntwo\nthree\nfour\nfive\n";
        fs::write(root.join("old"), contents)?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "before"])?;
        git(root, &["rm", "-qr", "gone", "old"])?;
        fs::write(root.join("exact"), contents)?;
        fs::write(root.join("new"), "unrelated\n")?;
        fs::write(root.join("edited"), format!("{contents}six\n"))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "after"])?;
        git(root, &["repack", "-ad"])?;
        for limit in [None, Some("1"), Some("0")] {
            if let Some(value) = limit {
                git(root, &["config", "diff.renameLimit", value])?;
            }
            for path in ["new", "exact"] {
                same(root, &["blame", "--line-porcelain", "HEAD", "--", path])?;
            }
            if limit != Some("1") {
                same(root, &["blame", "--line-porcelain", "HEAD", "--", "edited"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn default_limit_skips_similarity_but_still_scans_for_exact_ids() -> Result {
    use crate::support::{git_command, rgit_subprocess};
    use std::{io::Write, process::Stdio};

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-b", "main"])?;
    let original = "a long first line\na long second line\n";
    fs::write(root.join("z-old"), original)?;
    fs::write(root.join("junk"), "junk\n")?;
    git(root, &["add", "z-old"])?;
    let junk = String::from_utf8(git(root, &["hash-object", "-w", "junk"])?.stdout)?;
    let mut index = git_command(root)
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = index.stdin.take().ok_or("missing stdin")?;
    for i in 0..1001 {
        writeln!(input, "100644 {}\tjunk-{i}", junk.trim())?;
    }
    drop(input);
    assert!(index.wait()?.success());
    git(root, &["commit", "-m", "before"])?;
    git(root, &["read-tree", "--empty"])?;
    fs::write(root.join("exact"), original)?;
    fs::write(root.join("edited"), format!("{original}extra\n"))?;
    git(root, &["add", "exact", "edited"])?;
    git(root, &["commit", "-m", "after"])?;
    same(root, &["blame", "--line-porcelain", "HEAD", "--", "exact"])?;
    let args = ["blame", "--line-porcelain", "HEAD", "--", "edited"];
    let capped = rgit_subprocess(root, &args)?;
    assert!(capped.status.success());
    let tip = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    assert!(capped.stdout.starts_with(tip.trim().as_bytes()));
    git(root, &["config", "diff.renameLimit", "1002"])?;
    same(root, &args)?;
    Ok(())
}

#[test]
fn repeated_separators_at_matching_tail_boundaries() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-b", "main"])?;
    for n in [511, 1023, 1024, 2047] {
        let tail = "x".repeat(n - 2);
        fs::write(root.join(n.to_string()), format!("foo\nbar\n\n{tail}\n"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "initial"])?;
    for n in [511, 1023, 1024, 2047] {
        let tail = "x".repeat(n - 2);
        fs::write(
            root.join(n.to_string()),
            format!("foo\nbar\n\nadd\nbar\n\n{tail}\n"),
        )?;
    }
    git(root, &["commit", "-am", "repeat separator"])?;
    for n in [511, 1023, 1024, 2047] {
        same(
            root,
            &["blame", "--line-porcelain", "HEAD", "--", &n.to_string()],
        )?;
    }
    Ok(())
}
