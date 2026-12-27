//! Object-read budgets and model tests for patch rendering.
use crate::common::{Result, git, git_command};
use rgit_core::{BStr, Repository, measure_status_perf};
use std::{io::Write, process::Stdio};

#[test]
fn single_mail_patch_prunes_unchanged_subtrees() -> Result {
    let mut baseline = None;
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
