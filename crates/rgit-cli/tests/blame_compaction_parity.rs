//! Black-box blame oracles for ambiguous shortest edits (PWR-828).
use crate::support::{Result, git, rgit, same};
use std::fs;

fn history(hash: &str, files: &[(String, String)]) -> Result<tempfile::TempDir> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    for revision in ["parent", "child"] {
        for (index, (old, new)) in files.iter().enumerate() {
            let contents = if revision == "parent" { old } else { new };
            fs::write(root.join(index.to_string()), contents)?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", revision])?;
    }
    Ok(temp)
}

fn compare(old: &str, new: &str) -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = history(hash, &[(old.into(), new.into())])?;
        same(
            temp.path(),
            &["blame", "--line-porcelain", "HEAD", "--", "0"],
        )?;
    }
    Ok(())
}

#[test]
fn replacement_keeps_the_trailing_blank() -> Result {
    // The common suffix supplies the blank. Sliding the insertion down
    // would split the replacement and credit the first blank instead.
    compare("a\nold\n\nend\n", "a\n\nnew\n\nend\n")
}

#[test]
fn fixed_tail_cannot_choose_between_braces() -> Result {
    // The second q is inside the final 1024 bytes. Counting it as a
    // partner for the leading q selects parent line 3 instead of 5.
    let tail = format!("anchor\nq\n{}\n", "t".repeat(1019));
    compare(
        &format!("q\np\n}}\nx\n}}\nz\n{tail}"),
        &format!("}}\ny\np\n{tail}"),
    )
}

#[test]
fn repeated_separator_moves_back_to_the_deletion() -> Result {
    // Without a shared suffix the initial match is the first blank.
    // The insertion must slide up to pair with the deletion.
    compare("a\nold\n\nend\nremoved\n", "a\n\nnew\n\nend\n")
}

#[test]
fn repeated_heading_stays_with_its_block() -> Result {
    let short = "a\n\nheading\nbody\nend\n";
    let long = "a\n\nheading\nbody\nextra\n\nheading\nbody\nend\n";
    compare(short, long)?;
    compare(long, short)
}

#[test]
fn compacted_origins_conserve_lines_and_order() -> Result {
    // Exhaust all pairs of three-line blank/brace sequences between
    // distinct edits. Check the published origins against the two blobs.
    let sequence = |bits: usize| -> String {
        (0..3)
            .map(|i| if bits & (1 << i) == 0 { "\n" } else { "}\n" })
            .collect()
    };
    let files: Vec<_> = (0..64)
        .map(|n| {
            (
                format!("old\n{}end\n", sequence(n / 8)),
                format!("{}new\nend\n", sequence(n % 8)),
            )
        })
        .collect();
    let temp = history("sha1", &files)?;
    let root = temp.path();
    let oid = |rev| -> Result<String> {
        Ok(String::from_utf8(git(root, &["rev-parse", rev])?.stdout)?
            .trim()
            .to_owned())
    };
    let parent = oid("HEAD^")?;
    let child = oid("HEAD")?;
    for (index, (old, new)) in files.iter().enumerate() {
        let output = rgit(
            root,
            &[
                "blame",
                "--line-porcelain",
                "HEAD",
                "--",
                &index.to_string(),
            ],
        )?;
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout)?;
        let mut lines = text.lines();
        let mut previous = 0;
        for (j, expected) in new.lines().enumerate() {
            let mut header = lines
                .next()
                .ok_or("missing blame header")?
                .split_whitespace();
            let origin = header.next().ok_or("missing commit")?;
            let original: usize = header.next().ok_or("missing origin")?.parse()?;
            let final_line: usize = header.next().ok_or("missing destination")?.parse()?;
            assert_eq!(final_line, j + 1);
            assert_eq!(
                lines.find_map(|line| line.strip_prefix('\t')),
                Some(expected)
            );
            if origin == parent {
                assert!(original > previous);
                assert_eq!(old.lines().nth(original - 1), Some(expected));
                previous = original;
            } else {
                assert_eq!(origin, child);
                assert_eq!(original, final_line);
            }
        }
        assert!(lines.next().is_none());
    }
    Ok(())
}

#[test]
fn frequent_separator_inside_a_rewrite() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut seed = 917u64;
        let mut files = Vec::new();
        for n in [16, 32, 64] {
            for width in [3, 4, 8] {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let separator = if seed >> 63 == 0 { "\n" } else { "x\n" };
                let version = |word: &str| {
                    let run = word.repeat(width);
                    format!(
                        "{run}{separator}{run}{}",
                        format!("s\n{separator}").repeat(n)
                    )
                };
                files.push((version("a\n"), version("b\n")));
            }
        }
        let dir = history(hash, &files)?;
        for i in 0..files.len() {
            for mode in ["--minimal", "--diff-algorithm=myers"] {
                same(
                    dir.path(),
                    &[
                        "blame",
                        mode,
                        "--line-porcelain",
                        "HEAD",
                        "--",
                        &i.to_string(),
                    ],
                )?;
            }
        }
    }
    Ok(())
}
