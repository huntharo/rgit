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
