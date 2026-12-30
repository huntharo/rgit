use crate::support::{Result, git, git_command, rgit, same};
use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
use std::{fs, path::Path};

// Git for Windows 2.56.1.windows.2 adds an annotated-tag subtotal
// to the four reference counts printed by Git 2.56.1 on Linux.
// Check that extra value against the fixture and compare every other byte.
fn structure_2561(output: &str, annotated: usize) -> String {
    let end = if output.contains('\0') { '\0' } else { '\n' };
    let mut extra = None;
    let mut result = String::new();
    for record in output.split_inclusive(end) {
        let row = record.trim_end_matches(end);
        let value = if let Some(rest) = row.strip_prefix("|       * Annotated ") {
            rest.trim_matches(['|', ' '])
        } else if let Some((key, value)) = row.split_once(['=', '\n'])
            && key.starts_with("references.")
            && key.contains("annotated")
        {
            value
        } else {
            result.push_str(record);
            continue;
        };
        assert!(extra.replace(value).is_none(), "duplicate subtotal: {row}");
        assert_eq!(value, annotated.to_string(), "{row}");
    }
    result
}

fn same_structure(root: &Path, args: &[&str], annotated: usize) -> Result {
    if !cfg!(windows) {
        return same(root, args);
    }
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
    if expected.status.success() {
        let canonical = structure_2561(std::str::from_utf8(&expected.stdout)?, annotated);
        assert_eq!(actual.stdout, canonical.as_bytes(), "{args:?}");
        assert!(actual.stderr.is_empty(), "{args:?}: {actual:?}");
    } else {
        assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    }
    Ok(())
}

#[test]
fn structure_subtotal_preserves_other_rows_and_delimiters() {
    for (tags, subtotal, remotes) in [
        (
            "|     * Tags                |   1   |\n",
            "|       * Annotated         |   1   |\n",
            "|     * Remotes             |   0   |\n",
        ),
        (
            "references.tags.count=1\n",
            "references.tags.annotated.count=1\n",
            "references.remotes.count=0\n",
        ),
        (
            "references.tags.count\n1\0",
            "references.tags.annotated.count\n1\0",
            "references.remotes.count\n0\0",
        ),
    ] {
        let expected = format!("{tags}{remotes}");
        assert_eq!(
            structure_2561(&format!("{tags}{subtotal}{remotes}"), 1),
            expected
        );
        assert_eq!(structure_2561(&expected, 1), expected);
    }
}

#[test]
fn structure_reachable_only_and_last_modified_forced_parents() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        let structure = git_command(root)
            .args(["repo", "structure"])
            .output()?
            .status
            .success();
        if structure {
            same_structure(root, &["repo", "structure"], 0)?;
            same_structure(root, &["repo", "structure", "--format=lines"], 0)?;
        }
        fs::create_dir_all(root.join("doc/langref/sub"))?;
        fs::write(root.join("doc/langref/sub/item"), "item")?;
        fs::write(root.join("doc/langref/f"), vec![b't'; 2049])?;
        fs::write(root.join("doc/other"), "x")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "files"])?;
        git(root, &["tag", "-m", "annotated", "v1"])?;
        git(root, &["update-ref", "refs/remotes/up/main", "HEAD"])?;
        git(root, &["update-ref", "refs/custom/topic", "HEAD"])?;
        // A gitlink is an entry but its external commit is not a local
        // reachability edge. A symbolic link stores ordinary blob bytes.
        let missing = "a".repeat(if hash == "sha1" { 40 } else { 64 });
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{missing},doc/langref/module"),
            ],
        )?;
        let file = git(root, &["rev-parse", "HEAD:doc/other"])?;
        let link = std::str::from_utf8(&file.stdout)?.trim();
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("120000,{link},doc/langref/link"),
            ],
        )?;
        fs::write(root.join("doc/other"), "y")?;
        git(root, &["add", "doc/other"])?;
        git(root, &["commit", "-qm", "other"])?;
        fs::write(root.join("unreachable"), vec![1u8; 4096])?;
        git(root, &["hash-object", "-w", "unreachable"])?;
        for packed in [false, true] {
            if packed {
                git(root, &["repack", "-adq"])?;
            }
            if structure {
                for args in [
                    &["repo", "structure"][..],
                    &["repo", "structure", "--format=table", "--no-progress"],
                    &["repo", "structure", "--format=lines"],
                    &["repo", "structure", "--progress", "--format=lines"],
                    &["repo", "structure", "--format=nul"],
                    &["repo", "structure", "-z"],
                    &["repo", "structure", "-z", "--format=lines"],
                    &["repo", "structure", "--format=bogus"],
                    &["repo", "structure", "extra"],
                ] {
                    same_structure(root, args, 1)?;
                }
            }
            if git_command(root)
                .args(["last-modified", "HEAD"])
                .output()?
                .status
                .success()
            {
                for spec in [
                    "doc/langref/",
                    "doc/langref",
                    "doc/langref/f",
                    "doc/langref/missing",
                ] {
                    same(
                        root,
                        &[
                            "last-modified",
                            "-z",
                            "-t",
                            "--max-depth=0",
                            "HEAD",
                            "--",
                            spec,
                        ],
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[test]
fn extended_classes_and_bounded_alternatives() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q"])?;
    fs::write(
        root.join("sample"),
        "d\nD\n0\nword_9\n \n!\nblue = 1234567890123456\nred:\taaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
    )?;
    git(root, &["add", "sample"])?;
    for pattern in [
        r"^[0-9]{1,3}$",
        r"^[a-z]{3,5}_?[0-9]$",
        r"^[a-z]+:\s*[a-z]{40}$",
    ] {
        if !pattern.contains('\\') || cfg!(target_os = "linux") {
            same(root, &["grep", "-E", pattern])?;
        }
    }
    if cfg!(target_os = "linux") {
        for pattern in [
            r"^\d$",
            r"^\D$",
            r"^\w+$",
            r"^\W+$",
            r"^\s$",
            r"^\S+$",
            r"\w+\s*=\s*[0-9]{16}",
        ] {
            same(root, &["grep", "-E", pattern])?;
        }
    }
    for pattern in ["(x{4000}){4000}", "x{8,2}"] {
        assert!(!rgit(root, &["grep", "-E", pattern])?.status.success());
    }
    Ok(())
}

#[test]
fn repeated_classes_scan_each_index_blob_once() -> Result {
    for n in [8, 16, 32] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q"])?;
        for i in 0..n {
            fs::write(
                root.join(format!("sample{i}")),
                format!(
                    "{i}\n{}blue = 1234567890123456\n",
                    "green: 123456789012345\n".repeat(64)
                ),
            )?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "sample"])?;
        git(root, &["repack", "-adq", "--window=0"])?;
        git(root, &["prune-packed"])?;
        let pattern = if cfg!(target_os = "linux") {
            r"(blue|green)\s*(:|=>|=)\s*[0-9]{16}|(red|orange)\s*:\s*[a-z]{40}"
        } else {
            r"(blue|green) *(:|=>|=) *[0-9]{16}|(red|orange) *: *[a-z]{40}"
        };
        let args = ["grep", "--cached", "--threads=1", "-E", pattern];
        let expected = git(root, &args)?;
        reset_hotpath_counters();
        let actual = rgit(root, &args)?;
        let work = hotpath_counters();
        assert_eq!(actual.stdout, expected.stdout, "{actual:?}");
        assert_eq!(work.grep_paths, n, "{work:?}");
        assert_eq!(work.pack_record_reads, n, "{work:?}");
    }
    Ok(())
}

#[test]
fn structure_table_scales_counts_in_decimal_units() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    if !git_command(root)
        .args(["repo", "structure"])
        .output()?
        .status
        .success()
    {
        return Ok(());
    }
    fs::write(root.join("file"), "contents\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    let tip = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    for count in [999, 1000, 1005] {
        let mut refs = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        for i in 1..count {
            refs.push_str(&format!("{} refs/tags/t{i:04}\n", tip.trim()));
        }
        fs::write(root.join(".git/packed-refs"), refs)?;
        same_structure(root, &["repo", "structure"], 0)?;
        same_structure(root, &["repo", "structure", "--format=lines"], 0)?;
    }
    Ok(())
}
