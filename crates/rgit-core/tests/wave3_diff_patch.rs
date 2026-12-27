//! Object-read budgets and model tests for patch rendering.
use crate::common::{Result, git, git_command};
use rgit_core::{BStr, Repository, measure_status_perf};
use std::{io::Write, process::Stdio};

#[test]
fn mail_and_combined_diffs_prune_unrelated_subtrees() -> Result {
    let mut baseline = None;
    let mut combined_baseline = None;
    for width in [10, 100, 1000] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "--bare", "-b", "main"])?;
        let mut import = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        {
            let mut input = import.stdin.take().ok_or("missing fast-import input")?;
            writeln!(
                input,
                "commit refs/heads/main\nmark :1\ncommitter Test <t@example.org> 1700000000 +0000\ndata 4\nbase"
            )?;
            for i in 0..width {
                writeln!(input, "M 100644 inline static/{i}/f\ndata 4\n{i:04}")?;
            }
            writeln!(input, "M 100644 inline edit\ndata 4\nold\n\n")?;
            writeln!(
                input,
                "commit refs/heads/main\ncommitter Test <t@example.org> 1700000001 +0000\ndata 4\nnext\nfrom :1\nM 100644 inline edit\ndata 4\nnew\n\n"
            )?;
            // This parent predates the entire static/ subtree. It differs
            // everywhere, but only edit differs from the first parent too.
            writeln!(
                input,
                "commit refs/heads/topic\ncommitter Test <t@example.org> 1700000002 +0000\ndata 4\nside\nM 100644 inline edit\ndata 4\nalt\n\n"
            )?;
        }
        assert!(import.wait()?.success());
        let repo = Repository::discover_scripting(root)?;
        let (patches, work) =
            measure_status_perf(|| repo.format_patches(Some(BStr::new(b"HEAD")), Some(1)));
        let patches = patches?;
        assert_eq!(patches.len(), 1);
        assert!(patches[0].patch.ends_with(b"\n-old\n+new\n"));
        assert_eq!(patches[0].stats.len(), 1);
        assert_eq!(patches[0].stats[0].insertions, 1);
        assert_eq!(patches[0].stats[0].deletions, 1);
        let reads = work.tree_reads;
        assert_eq!(reads, *baseline.get_or_insert(reads), "width={width}");
        assert!((2..=4).contains(&reads), "width={width} {work:?}");
        for renames in [None, Some(50)] {
            let (rows, work) = measure_status_perf(|| {
                repo.combined_rows(
                    BStr::new(b"HEAD"),
                    &[BStr::new(b"HEAD^"), BStr::new(b"topic")],
                    &[],
                    renames,
                )
            });
            let rows = rows?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].path(), b"edit");
            assert_eq!(rows[0].statuses().collect::<Vec<_>>(), b"MM");
            let reads = work.tree_reads;
            assert_eq!(
                reads,
                *combined_baseline.get_or_insert(reads),
                "width={width}"
            );
            assert!((3..=5).contains(&reads), "width={width} {work:?}");
        }
    }
    Ok(())
}

#[test]
fn word_spans_preserve_the_new_bytes_and_old_identifiers() {
    use rgit_core::diff_options::{WordDriver, WordSegment, word_segments_for};
    let mut seed = 1015u32;
    let mut sample = || {
        let mut s = Vec::new();
        for _ in 0..16 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let parts: &[&[u8]] = &[b"x", b" n", b"\t", b"\n", b"(", b"->", b"xy", b";"];
            s.extend_from_slice(parts[(seed >> 29) as usize]);
        }
        s
    };
    assert_eq!(
        word_segments_for(b"\told \n", b"", None, WordDriver::Cpp),
        [WordSegment::Removed(b"\told \n".to_vec())]
    );
    for _ in 0..256 {
        let (old, new) = (sample(), sample());
        let (mut left, mut right) = (Vec::new(), Vec::new());
        for segment in word_segments_for(&old, &new, None, WordDriver::Cpp) {
            match segment {
                WordSegment::Added(bytes) => right.extend(bytes),
                WordSegment::Removed(bytes) => left.extend(bytes),
                WordSegment::Common(bytes) => {
                    left.extend_from_slice(&bytes);
                    right.extend(bytes);
                }
            }
        }
        assert_eq!(right, new);
        assert!(
            left.iter()
                .filter(|b| !b.is_ascii_whitespace())
                .eq(old.iter().filter(|b| !b.is_ascii_whitespace()))
        );
    }
}

#[test]
fn combined_columns_reconstruct_each_parent_and_result() {
    use rgit_core::{
        combined_diff::{CombinedSide, combined_hunks},
        diff_options::DiffAlgorithm,
    };
    for count in [2, 3, 8, 32] {
        let bodies: Vec<_> = (0..count)
            .map(|i| format!("base\nleft {}\nshared\npart {i}\nend\n", i % 2))
            .collect();
        let parents: Vec<_> = bodies
            .iter()
            .map(|s| CombinedSide { data: s.as_bytes() })
            .collect();
        let result = b"base\nresolution\nshared\npart 1\nend\n";
        let hunks = combined_hunks(&parents, result, false, 10, DiffAlgorithm::Myers);
        let mut rebuilt = vec![Vec::<u8>::new(); count + 1];
        for line in hunks.split_inclusive(|&b| b == b'\n').skip(1) {
            let (prefix, body) = line.split_at(count);
            let deletion = prefix.contains(&b'-');
            for (i, &column) in prefix.iter().enumerate() {
                if column == b'-' || (!deletion && column == b' ') {
                    rebuilt[i].extend_from_slice(body);
                }
            }
            if !deletion {
                rebuilt[count].extend_from_slice(body);
            }
        }
        assert_eq!(rebuilt[count], result);
        for (bytes, body) in rebuilt.iter().zip(bodies) {
            assert_eq!(bytes, body.as_bytes());
        }
    }
}

#[test]
fn dense_octopus_keeps_three_variants_even_when_one_parent_matches() {
    use rgit_core::{
        combined_diff::{CombinedSide, combined_hunks},
        diff_options::DiffAlgorithm,
    };
    let parents = [b"one\n".as_slice(), b"two\n", b"three\n"].map(|data| CombinedSide { data });
    assert_eq!(
        combined_hunks(&parents, b"three\n", true, 3, DiffAlgorithm::Myers),
        b"@@@@ -1,1 -1,1 -1,1 +1,1 @@@@\n-  one\n - two\n++ three\n"
    );
}

#[test]
fn combined_large_deletions_share_equal_lines() {
    use rgit_core::{
        combined_diff::{CombinedSide, combined_hunks},
        diff_options::DiffAlgorithm,
    };
    let common = (0..2048).map(|i| format!("{i}\n")).collect::<String>();
    let left = format!("{common}ours\n");
    let right = format!("{common}theirs\n");
    let sides = [left.as_bytes(), right.as_bytes()].map(|data| CombinedSide { data });
    let hunks = combined_hunks(&sides, b"", true, 3, DiffAlgorithm::Myers);
    assert!(hunks.starts_with(b"@@@ -1,2049 -1,2049 +1,0 @@@\n--0\n"));
    assert!(hunks.ends_with(b"--2047\n- ours\n -theirs\n"));
    assert_eq!(hunks.iter().filter(|&&c| c == b'\n').count(), 2051);
}
