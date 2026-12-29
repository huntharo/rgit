//! Exercise the matrix boundary and ordered pipeline with packed trees.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, DiffReport, DiffRequest, DiffSource, Repository, SimilarityOptions,
    diff_options::{ContentDiff, DiffAlgorithm, DiffFilter},
    log_show::HistoryDiff,
    submodule::SubmoduleFormat,
    with_sequential_content_checks,
};
use std::{io::Write, path::Path, process::Stdio};

fn fixture(hash: &str, n: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(
        root,
        &["init", "--bare", "-b", "main", "--object-format", hash],
    )?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut data = Vec::new();
    for (mark, bytes) in [(1, "old\n"), (2, "new\n"), (3, "moved\n")] {
        writeln!(data, "blob\nmark :{mark}\ndata {}\n{bytes}", bytes.len())?;
    }
    // Force a point index (> 1 MiB for either hash width) in the
    // parallel fixture without changing the trees in the comparison.
    if n >= 2050 {
        for id in 0..38_000 {
            writeln!(data, "blob\ndata 5\n{id:05}")?;
        }
    }
    for (mark, side) in [(1, "before"), (2, "after")] {
        writeln!(
            data,
            "commit refs/heads/main\ncommitter Test <t@e.invalid> 176730000{mark} +0000\ndata {}\n{side}\ndeleteall",
            side.len()
        )?;
        writeln!(data, "M 100644 :3 {side}-exact")?;
        for index in 0..n {
            writeln!(data, "M 100644 :{mark} {side}-{index:04}")?;
        }
        writeln!(data)?;
    }
    child
        .stdin
        .take()
        .ok_or("missing fast-import stdin")?
        .write_all(&data)?;
    assert!(child.wait()?.success());
    Ok(dir)
}

fn compare(root: &Path, style: HistoryDiff, rename_limit: Option<usize>) -> Result<DiffReport> {
    let repo = Repository::discover_history(root)?;
    Ok(repo.diff_report(
        DiffSource::Trees(BStr::new(b"HEAD~"), BStr::new(b"HEAD")),
        &[],
        &DiffRequest {
            relative: b"",
            pickaxe: Default::default(),
            style,
            renames: Some(50),
            similarity: SimilarityOptions {
                rename_limit,
                ..Default::default()
            },
            content: ContentDiff {
                algorithm: Some(DiffAlgorithm::Histogram),
                abbreviation: Some(7),
                ..Default::default()
            },
            order: Default::default(),
            filter: &DiffFilter::default(),
            dirstat_changes: false,
            raw: false,
            check: false,
            submodule: SubmoduleFormat::Short,
            ignore_submodules: None,
            whitespace: None,
            combined: Default::default(),
        },
    )?)
}

#[test]
fn default_matrix_boundary_is_strict_after_exact_pruning() -> Result {
    for hash in ["sha1", "sha256"] {
        for n in [1000, 1001] {
            let dir = fixture(hash, n)?;
            let root = dir.path();
            let report = compare(root, HistoryDiff::None, None)?;
            assert_eq!(report.needed_rename_limit, if n == 1000 { 0 } else { n });
            assert_eq!(report.entries.len(), 2 * n + 1);
            let renamed = report
                .entries
                .iter()
                .find(|entry| entry.code == b'R')
                .ok_or("exact move")?;
            assert_eq!(renamed.path, b"after-exact");
            assert_eq!(renamed.rename.as_ref().ok_or("exact move")?.score, 100);
            let oracle = git(root, &["diff", "--name-status", "HEAD~", "HEAD"])?;
            assert_eq!(oracle.stderr.is_empty(), n == 1000);
            if n == 1001 {
                git(root, &["config", "diff.renameLimit", "0"])?;
                assert_eq!(
                    compare(root, HistoryDiff::None, None)?.needed_rename_limit,
                    0
                );
                assert_eq!(
                    compare(root, HistoryDiff::None, Some(1))?.needed_rename_limit,
                    n
                );
            }
        }
    }
    Ok(())
}

#[test]
fn large_histogram_patch_preserves_order_and_exact_pairs() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash, 2050)?;
        let root = dir.path();
        let run = || compare(root, HistoryDiff::Patch, None);
        use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
        reset_hotpath_counters();
        let serial = with_sequential_content_checks(run)?;
        assert_eq!(hotpath_counters().patch_worker_pairs, 0);
        let parallel = run()?;
        let pairs = hotpath_counters().patch_worker_pairs;
        if cfg!(unix) && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
            assert!(pairs > 0, "{hash}: no patch worker supplied data");
            eprintln!("{hash}: {pairs} pairs from patch workers");
        } else {
            eprintln!("{hash}: serial-only patch comparison on this platform");
        }
        assert_eq!(parallel.needed_rename_limit, 2050);
        assert_eq!(parallel.entries, serial.entries);
        assert!(parallel.diff.patch == serial.diff.patch);
        let oracle = git(
            root,
            &[
                "diff",
                "--diff-algorithm=histogram",
                "--abbrev=7",
                "HEAD~",
                "HEAD",
            ],
        )?;
        assert!(parallel.diff.patch == oracle.stdout);
    }
    Ok(())
}
