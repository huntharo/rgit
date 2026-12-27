//! Exercise worktree conversion without the patch/driver attribute reader.
use crate::common::{Result, git};
use rgit_core::{
    DiffSource, Repository, measure_status_perf,
    store::{
        discover::Selection,
        odb::{odb_perf_counters, reset_odb_perf_counters},
    },
};
use std::fs;

#[test]
fn worktree_conversion_reads_each_selected_ancestor_once() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    let nested = root.join("a/b/c");
    fs::create_dir_all(&nested)?;
    fs::write(root.join(".gitattributes"), b"*.txt text\n")?;
    fs::write(root.join("a/b/.gitattributes"), b"*.txt ident\n")?;
    for i in 0..100 {
        fs::create_dir(root.join(format!("a-{i}")))?;
        fs::write(root.join(format!("a-{i}/.gitattributes")), b"* -text\n")?;
        fs::write(nested.join(format!("{i:03}.txt")), b"$Id$\n")?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "attribute tree"])?;
    // A non-file in the worktree would be refused if opened for conversion.
    fs::remove_file(root.join(".gitattributes"))?;
    fs::create_dir(root.join(".gitattributes"))?;
    fs::write(root.join("a/b/.gitattributes"), b"* -text -ident\n")?;
    let repo = Repository::discover_history(root)?;
    let mut paths = Vec::new();
    for count in [1, 10, 100] {
        for i in paths.len()..count {
            fs::write(nested.join(format!("{i:03}.txt")), b"$Id: expanded $\r\n")?;
            paths.push(format!("a/b/c/{i:03}.txt").into_bytes());
        }
        let selection = Selection {
            start: root.to_owned(),
            attr_source: Some(b"HEAD".to_vec()),
            ..Default::default()
        };
        reset_odb_perf_counters();
        let (result, work) = measure_status_perf(|| {
            selection.run(|| repo.diff_selected(DiffSource::IndexToWorktree, &paths, false))
        });
        assert!(result?.0.is_empty(), "{count} files");
        assert_eq!(work.tree_reads, 4, "{count} files: {work:?}");
        // One commit, four ancestor trees and two rule blobs. Inspection
        // opens loose objects directly, bypassing the ODB kind counters.
        assert_eq!(odb_perf_counters().loose_probes, 7, "{count} files");
    }
    Ok(())
}

#[test]
fn worktree_conversion_uses_configured_tree_across_siblings() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    // Cross the parallel content planner threshold. Each sibling has one
    // rule file and both clean and changed postimages after normalization.
    const WIDTH: usize = 32;
    for i in 0..WIDTH {
        let sub = root.join(format!("d{i:02}"));
        fs::create_dir(&sub)?;
        fs::write(sub.join(".gitattributes"), b"*.txt text\n")?;
        for j in 0..16 {
            fs::write(sub.join(format!("{j:02}.txt")), b"old\n")?;
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "rules"])?;
    git(root, &["repack", "-adq"])?;
    git(root, &["config", "attr.tree", "HEAD"])?;
    let mut expected = Vec::new();
    for i in 0..WIDTH {
        let sub = root.join(format!("d{i:02}"));
        fs::write(sub.join(".gitattributes"), b"*.txt -text\n")?;
        expected.push(format!("d{i:02}/.gitattributes").into_bytes());
        for j in 0..16 {
            let changed = (i + j) % 3 == 0;
            let data = if changed { b"new\r\n" } else { b"old\r\n" };
            fs::write(sub.join(format!("{j:02}.txt")), data)?;
            if changed {
                expected.push(format!("d{i:02}/{j:02}.txt").into_bytes());
            }
        }
    }
    let repo = Repository::discover_history(root)?;
    let (changes, work) = measure_status_perf(|| repo.diff_entries(false));
    let actual: Vec<_> = changes?.into_iter().map(|change| change.path).collect();
    assert_eq!(actual, expected);
    assert_eq!(work.tree_reads, WIDTH + 1, "{work:?}");
    assert!(work.attribute_lookups >= WIDTH * 16, "{work:?}");
    Ok(())
}

#[test]
fn local_defaults_preserve_inspection_restrictions() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join("file"), b"old\n")?;
    git(root, &["add", "file"])?;
    fs::write(root.join("file"), b"old\r\n")?;
    fs::write(root.join("rules"), b"file text\n")?;
    git(root, &["config", "core.attributesFile", "rules"])?;
    let repo = Repository::discover_history(root)?;
    assert!(repo.diff_entries(false)?.is_empty());
    assert!(repo.status(rgit_core::UntrackedMode::None).is_err());
    for (key, value) in [
        ("filter.test.clean", "unavailable"),
        ("core.excludesFile", "other"),
        ("core.attributesFile", "../outside"),
    ] {
        git(root, &["config", key, value])?;
        let repo = Repository::discover_history(root)?;
        assert!(repo.diff_entries(false).is_err(), "{key}");
        git(root, &["config", "--unset", key])?;
    }
    Ok(())
}
