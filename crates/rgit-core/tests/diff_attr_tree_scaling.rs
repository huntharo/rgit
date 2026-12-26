//! Deterministic scaling proof for tree-backed `.gitattributes` lookups during
//! bare-repo diffs (PWR-1008).
//!
//! Proves that `attr.tree` / `--attr-source` only traverses ancestor directories
//! along the diffed path (`O(depth)` ODB tree reads), independent of the total
//! number of sibling directories in the tree (`10`, `100`, `500`), and caches
//! directory rules across multiple changed files in the same directory.

use std::{io::Write, path::Path, process::Stdio};

use rgit_core::{
    BStr, Combined, DiffRequest, DiffSource, Repository, SimilarityOptions,
    diff_options::{ContentDiff, DiffFilter, DiffOrder},
    log_show::HistoryDiff,
    store::{HotpathCounters, discover::Selection, hotpath_counters, reset_hotpath_counters},
    submodule::SubmoduleFormat,
};

use crate::common::{Result, git, git_command};

const C_BEFORE: &str = "\
static void cifs_prepare_write(void)
{
retry:
\t/* 1 */
\t/* 2 */
\t/* 3 */
\t/* 4 */
\t/* 5 */
\treturn; /* old */
}
";

const C_AFTER: &str = "\
static void cifs_prepare_write(void)
{
retry:
\t/* 1 */
\t/* 2 */
\t/* 3 */
\t/* 4 */
\t/* 5 */
\treturn; /* new */
}
";

fn import(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing fast-import stdin")?
        .write_all(stream)?;
    assert!(child.wait()?.success());
    Ok(())
}

/// Build a bare repository with `siblings` unrelated top-level directories
/// (each containing its own `.gitattributes` and `.c` file) plus `changed`
/// files inside `deep/l1/l2/l3/` that change between `one` and `two`.
fn build_bare_repo(siblings: usize, changed: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "--bare", "-b", "main"])?;
    git(root, &["config", "gc.auto", "0"])?;

    let mut stream = Vec::new();
    let root_attr = b"*.c diff=cpp\n";
    let nested_attr = b"*.c diff=cpp\n";
    let sibling_attr = b"*.c diff=rust\n";

    write!(
        stream,
        "commit refs/heads/main\nmark :1\ncommitter Test <t@e.invalid> 1767300000 +0000\ndata 3\none\n"
    )?;
    write!(
        stream,
        "M 100644 inline .gitattributes\ndata {}\n",
        root_attr.len()
    )?;
    stream.extend_from_slice(root_attr);
    write!(
        stream,
        "M 100644 inline deep/l1/l2/.gitattributes\ndata {}\n",
        nested_attr.len()
    )?;
    stream.extend_from_slice(nested_attr);
    for s in 0..siblings {
        write!(
            stream,
            "M 100644 inline sib{s:04}/.gitattributes\ndata {}\n",
            sibling_attr.len()
        )?;
        stream.extend_from_slice(sibling_attr);
        write!(
            stream,
            "M 100644 inline sib{s:04}/sub/f.c\ndata {}\n",
            C_BEFORE.len()
        )?;
        stream.extend_from_slice(C_BEFORE.as_bytes());
    }
    for i in 0..changed {
        write!(
            stream,
            "M 100644 inline deep/l1/l2/l3/target{i:03}.c\ndata {}\n",
            C_BEFORE.len()
        )?;
        stream.extend_from_slice(C_BEFORE.as_bytes());
    }
    stream.push(b'\n');

    write!(
        stream,
        "commit refs/heads/main\nmark :2\ncommitter Test <t@e.invalid> 1767300060 +0000\ndata 3\ntwo\nfrom :1\n"
    )?;
    for i in 0..changed {
        write!(
            stream,
            "M 100644 inline deep/l1/l2/l3/target{i:03}.c\ndata {}\n",
            C_AFTER.len()
        )?;
        stream.extend_from_slice(C_AFTER.as_bytes());
    }
    stream.push(b'\n');
    stream.extend_from_slice(b"reset refs/tags/one\nfrom :1\n\n");
    stream.extend_from_slice(b"reset refs/tags/two\nfrom :2\n\n");
    import(root, &stream)?;
    Ok(dir)
}

fn run_diff_with_attr_source(
    root: &Path,
    attr_source: Option<&[u8]>,
) -> Result<(Vec<u8>, HotpathCounters)> {
    let repo = Repository::discover_history(root)?;
    let filter = DiffFilter::default();
    let request = DiffRequest {
        relative: b"",
        pickaxe: Default::default(),
        style: HistoryDiff::Patch,
        renames: None,
        similarity: SimilarityOptions::default(),
        content: ContentDiff::default(),
        order: DiffOrder::default(),
        filter: &filter,
        dirstat_changes: false,
        raw: false,
        check: false,
        submodule: SubmoduleFormat::Short,
        ignore_submodules: None,
        whitespace: None,
        combined: Combined::Dense,
    };
    let selection = Selection {
        start: root.to_path_buf(),
        attr_source: attr_source.map(|s| s.to_vec()),
        ..Default::default()
    };
    reset_hotpath_counters();
    let report = selection.run(|| {
        repo.diff_report(
            DiffSource::Trees(BStr::new(b"one"), BStr::new(b"two")),
            &[],
            &request,
        )
    })?;
    Ok((report.diff.patch, hotpath_counters()))
}

#[test]
fn bare_attr_tree_lookup_is_o_depth_independent_of_total_directories() -> Result {
    let mut tree_reads_by_width = Vec::new();
    let mut blob_reads_by_width = Vec::new();
    for siblings in [10, 100, 500] {
        let dir = build_bare_repo(siblings, 1)?;
        let root = dir.path();

        // Compare baseline (no attr.tree) vs explicit `--attr-source=HEAD`.
        let (baseline_patch, base_work) = run_diff_with_attr_source(root, None)?;
        let (attr_patch, attr_work) = run_diff_with_attr_source(root, Some(b"HEAD"))?;

        let baseline_text = String::from_utf8_lossy(&baseline_patch);
        let attr_text = String::from_utf8_lossy(&attr_patch);
        assert!(
            baseline_text.contains("@@ -6,5 +6,5 @@ retry:"),
            "baseline bare diff should not read HEAD .gitattributes: {baseline_text}"
        );
        assert!(
            attr_text.contains("@@ -6,5 +6,5 @@ static void cifs_prepare_write(void)"),
            "attr-source=HEAD bare diff should apply diff=cpp: {attr_text}"
        );

        let extra_trees = attr_work
            .odb_tree_reads
            .saturating_sub(base_work.odb_tree_reads);
        let extra_blobs = attr_work
            .odb_blob_reads
            .saturating_sub(base_work.odb_blob_reads);
        // Depth is 4 (`root`, `deep`, `l1`, `l2`, `l3` => 5 trees) and 2 `.gitattributes` blobs.
        assert!(
            extra_trees <= 6,
            "siblings={siblings}: expected O(depth) tree reads (<= 6), got {extra_trees} (base={base_work:?}, attr={attr_work:?})"
        );
        assert!(
            extra_blobs <= 2,
            "siblings={siblings}: expected <= 2 .gitattributes blob reads, got {extra_blobs}"
        );
        tree_reads_by_width.push((siblings, extra_trees));
        blob_reads_by_width.push((siblings, extra_blobs));

        // Also verify configured `attr.tree=HEAD` matches identical O(depth) work.
        git(root, &["config", "attr.tree", "HEAD"])?;
        let (cfg_patch, cfg_work) = run_diff_with_attr_source(root, None)?;
        assert_eq!(
            cfg_patch, attr_patch,
            "siblings={siblings}: attr.tree=HEAD patch mismatch"
        );
        assert_eq!(
            cfg_work.odb_tree_reads, attr_work.odb_tree_reads,
            "siblings={siblings}: attr.tree=HEAD tree reads diverged"
        );
    }

    // Extra tree & blob reads must remain completely flat from 10 -> 100 -> 500 sibling dirs.
    assert_eq!(
        tree_reads_by_width[0].1, tree_reads_by_width[1].1,
        "tree reads grew with sibling count: {tree_reads_by_width:?}"
    );
    assert_eq!(
        tree_reads_by_width[0].1, tree_reads_by_width[2].1,
        "tree reads grew with sibling count: {tree_reads_by_width:?}"
    );
    assert_eq!(
        blob_reads_by_width[0].1, blob_reads_by_width[2].1,
        "blob reads grew with sibling count: {blob_reads_by_width:?}"
    );

    // Caching across many changed files in the same directory adds ZERO extra attribute reads.
    let dir_many = build_bare_repo(20, 40)?;
    let (_, base_many) = run_diff_with_attr_source(dir_many.path(), None)?;
    let (patch_many, attr_many) = run_diff_with_attr_source(dir_many.path(), Some(b"HEAD"))?;
    let headings_count = String::from_utf8_lossy(&patch_many)
        .matches("@@ -6,5 +6,5 @@ static void cifs_prepare_write(void)")
        .count();
    assert_eq!(headings_count, 40);
    let extra_trees_many = attr_many
        .odb_tree_reads
        .saturating_sub(base_many.odb_tree_reads);
    let extra_blobs_many = attr_many
        .odb_blob_reads
        .saturating_sub(base_many.odb_blob_reads);
    assert_eq!(
        extra_trees_many, tree_reads_by_width[0].1,
        "40 files in one dir should reuse cached ancestor trees: {extra_trees_many} vs {}",
        tree_reads_by_width[0].1
    );
    assert_eq!(
        extra_blobs_many, blob_reads_by_width[0].1,
        "40 files in one dir should reuse cached .gitattributes blobs: {extra_blobs_many} vs {}",
        blob_reads_by_width[0].1
    );
    Ok(())
}

/// Changing files across many sibling directories under a wide root reads the
/// root tree at most once and each touched sibling tree once (linear `O(M)`).
#[test]
fn bare_attr_tree_lookup_scales_linearly_across_changed_siblings() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "--bare", "-b", "main"])?;
    git(root, &["config", "gc.auto", "0"])?;

    let width = 120usize;
    let mut stream = Vec::new();
    let attr = b"*.c diff=cpp\n";
    write!(
        stream,
        "commit refs/heads/main\nmark :1\ncommitter Test <t@e.invalid> 1767300000 +0000\ndata 3\none\n"
    )?;
    for s in 0..width {
        write!(
            stream,
            "M 100644 inline sib{s:04}/.gitattributes\ndata {}\n",
            attr.len()
        )?;
        stream.extend_from_slice(attr);
        write!(
            stream,
            "M 100644 inline sib{s:04}/f.c\ndata {}\n",
            C_BEFORE.len()
        )?;
        stream.extend_from_slice(C_BEFORE.as_bytes());
    }
    stream.push(b'\n');

    write!(
        stream,
        "commit refs/heads/main\nmark :2\ncommitter Test <t@e.invalid> 1767300060 +0000\ndata 3\ntwo\nfrom :1\n"
    )?;
    for s in 0..width {
        write!(
            stream,
            "M 100644 inline sib{s:04}/f.c\ndata {}\n",
            C_AFTER.len()
        )?;
        stream.extend_from_slice(C_AFTER.as_bytes());
    }
    stream.push(b'\n');
    stream.extend_from_slice(b"reset refs/tags/one\nfrom :1\n\n");
    stream.extend_from_slice(b"reset refs/tags/two\nfrom :2\n\n");
    import(root, &stream)?;

    let (_, base_work) = run_diff_with_attr_source(root, None)?;
    let (attr_patch, attr_work) = run_diff_with_attr_source(root, Some(b"HEAD"))?;
    assert_eq!(
        String::from_utf8_lossy(&attr_patch)
            .matches("@@ -6,5 +6,5 @@ static void cifs_prepare_write(void)")
            .count(),
        width
    );
    let extra_trees = attr_work
        .odb_tree_reads
        .saturating_sub(base_work.odb_tree_reads);
    // Root tree read once + each of the `width` sibling trees read once (+1 commit peel slack).
    assert!(
        extra_trees <= width + 2,
        "expected <= {} extra tree reads for {width} changed siblings, got {extra_trees}",
        width + 2
    );
    Ok(())
}
