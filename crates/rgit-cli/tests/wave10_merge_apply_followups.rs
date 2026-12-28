//! Reduced Wave 9 merges. Compare the entire tree ID and stage listing
//! with Git in both parent orders, including the exit code for clean union.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};

fn branches(hash: &str, write: impl Fn(&Path, usize) -> Result) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    for (i, name) in ["main", "left", "right"].into_iter().enumerate() {
        if i != 0 {
            git(root, &["switch", "-qc", name, "main"])?;
        }
        write(root, i)?;
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", name])?;
    }
    Ok(dir)
}

fn compare(root: &Path, status: i32) -> Result {
    for [a, b] in [["left", "right"], ["right", "left"]] {
        let args = ["merge-tree", "--write-tree", "--no-messages", a, b];
        let expected = git_command(root).args(args).output()?;
        assert_eq!(expected.status.code(), Some(status));
        let actual = rgit(root, &args)?;
        assert_eq!(actual.status.code(), Some(status), "{:?}", actual.stderr);
        assert_eq!(
            String::from_utf8(actual.stdout)?,
            String::from_utf8(expected.stdout)?
        );
    }
    Ok(())
}

#[test]
fn union_emits_shared_context_once_after_refinement() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = branches(hash, |root, i| {
            fs::write(root.join(".gitattributes"), b"changes merge=union\n")?;
            let entry = ["", "first\n\n", "second\n\n"][i];
            fs::write(root.join("changes"), format!("title\n\n{entry}previous\n"))?;
            Ok(())
        })?;
        for style in ["merge", "diff3", "zdiff3"] {
            git(dir.path(), &["config", "merge.conflictStyle", style])?;
            compare(dir.path(), 0)?;
        }
    }
    Ok(())
}

#[test]
fn split_rename_follows_directory_move_before_staging() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = branches(hash, |root, i| {
            match i {
                0 => {
                    fs::create_dir_all(root.join("old/nested"))?;
                    fs::write(root.join("old/anchor"), b"anchor\n")?;
                    fs::write(root.join("old/file"), b"same directory\nsecond\nthird\n")?;
                    fs::write(root.join("old/nested/build"), b"nested\nscript\nlines\n")?;
                }
                1 => fs::rename(root.join("old"), root.join("new"))?,
                _ => {
                    // Redis renamed within a directory, dotnet also
                    // lifted a script from a child to its parent.
                    fs::rename(root.join("old/file"), root.join("old/renamed"))?;
                    fs::write(
                        root.join("old/renamed"),
                        b"same directory\nsecond\nchanged\n",
                    )?;
                    fs::rename(root.join("old/nested/build"), root.join("old/build"))?;
                }
            }
            Ok(())
        })?;
        for policy in ["conflict", "true", "false"] {
            git(dir.path(), &["config", "merge.directoryRenames", policy])?;
            compare(dir.path(), 1)?;
        }
    }
    Ok(())
}

#[test]
fn repeated_lines_do_not_swallow_remaining_histogram_matches() -> Result {
    // One byte per line. Node has a long chain of unbalanced anchors.
    // Redis has a high-frequency prefix that exhausts the scan budget
    // before a shorter region containing one shared Y on the left.
    let node = |unit: &str, tail: &str| unit.repeat(24) + tail;
    let redis = |first: &str| "XA".repeat(55) + "BC" + first + &"DY".repeat(9) + "EF";
    let examples = [
        (
            "depth",
            [
                node("AXXX", "XXAXX"),
                node("AYYY", "YYAYY"),
                node("AXXX", "ZXAXX"),
            ],
        ),
        (
            "scan",
            [redis("DY"), "WA".repeat(200) + "BCWWWWYWWWWEF", redis("ZY")],
        ),
    ];
    for hash in ["sha1", "sha256"] {
        let dir = branches(hash, |root, i| {
            for (name, sides) in &examples {
                let data: Vec<_> = sides[i].bytes().flat_map(|b| [b, b'\n']).collect();
                fs::write(root.join(name), data)?;
            }
            Ok(())
        })?;
        compare(dir.path(), 1)?;
    }
    Ok(())
}
