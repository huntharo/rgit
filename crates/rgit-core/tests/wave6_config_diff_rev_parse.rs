//! PWR-1068. Exercise the public comparisons with deliberately unavailable payloads.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, DiffRequest, DiffSource, Repository,
    diff_options::DiffFilter,
    diff_plumbing::{TreeDiffInput, TreeDiffOptions},
    log_show::{DirstatMode, HistoryDiff},
    measure_status_perf,
    submodule::SubmoduleFormat,
};
use std::{io::Write, process::Stdio};

fn fixture(n: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    git(dir.path(), &["init", "-q", "--bare", "-b", "main"])?;
    let root = dir.path();
    // Any blob inflation fails, even through inspection paths which bypass
    // the store's general-purpose object counters.
    let tree = |input: String| -> Result<String> {
        let mut child = git_command(root)
            .args(["mktree", "--missing"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("stdin")?
            .write_all(input.as_bytes())?;
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    let cold = tree(
        (0..n)
            .map(|i| format!("040000 tree {:040x}\t{i}\n", i + 1))
            .collect(),
    )?;
    let mut parent = None;
    for (offset, name) in [(1, "old"), (n + 1, "new")] {
        let mut entries = format!("100644 blob {:040x}\t{name}\n", 3 * n);
        for i in 0..n {
            entries.push_str(&format!("100644 blob {:040x}\t{i}\n", offset + i));
        }
        let hot = tree(entries)?;
        let oid = tree(format!(
            "040000 tree {cold}\tcold\n040000 tree {hot}\thot\n"
        ))?;
        let mut args = vec!["commit-tree", &oid, "-m", "test"];
        if let Some(previous) = parent.as_deref() {
            args.extend(["-p", previous]);
        }
        let id = git(root, &args)?;
        parent = Some(String::from_utf8(id.stdout)?.trim().to_owned());
    }
    git(
        root,
        &["update-ref", "HEAD", parent.as_deref().ok_or("commit")?],
    )?;
    Ok(dir)
}

#[test]
fn recursive_rename_and_file_counts_skip_cold_subtrees_and_blob_payloads() -> Result {
    let filter = DiffFilter::parse("R")?;
    let mut counts = Vec::new();
    for n in [10, 100, 200, 400, 1000] {
        let dir = fixture(n)?;
        let repo = Repository::discover_history(dir.path())?;
        let (diff, tree) = measure_status_perf(|| {
            repo.diff_tree(
                TreeDiffInput::Commit(BStr::new(b"HEAD")),
                &TreeDiffOptions {
                    recursive: true,
                    renames: Some(50),
                    filter: Some(&filter),
                    ..Default::default()
                },
            )
        });
        let diff = diff?;
        assert_eq!(diff.rows.len(), 1);
        assert_eq!(diff.rows[0].from.as_deref(), Some(b"hot/old".as_slice()));
        assert_eq!(diff.rows[0].path, b"hot/new");
        assert_eq!(diff.rows[0].similarity, Some(100));
        let (report, files) = measure_status_perf(|| {
            repo.diff_report(
                DiffSource::Trees(BStr::new(b"HEAD^"), BStr::new(b"HEAD")),
                &[],
                &DiffRequest {
                    relative: b"",
                    pickaxe: Default::default(),
                    style: HistoryDiff::Dirstat {
                        mode: DirstatMode::Files,
                        stat: false,
                        patch: false,
                    },
                    renames: Some(50),
                    similarity: Default::default(),
                    content: Default::default(),
                    order: Default::default(),
                    filter: &DiffFilter::default(),
                    dirstat_changes: true,
                    raw: false,
                    check: false,
                    submodule: SubmoduleFormat::Short,
                    ignore_submodules: None,
                    whitespace: None,
                    combined: Default::default(),
                },
            )
        });
        let report = report?;
        assert_eq!(report.damage.len(), n);
        assert!(
            report
                .damage
                .iter()
                .all(|(p, w)| p != b"hot/new" && *w == 1)
        );
        assert!(report.diff.stats.is_empty());
        for work in [&tree, &files] {
            assert!((4..=8).contains(&work.tree_reads), "{n} {work:?}");
        }
        eprintln!(
            "width={n} diff-tree reads={} dirstat reads={}",
            tree.tree_reads, files.tree_reads
        );
        counts.push((tree.tree_reads, files.tree_reads));
    }
    assert!(counts.windows(2).all(|w| w[0] == w[1]), "{counts:?}");
    Ok(())
}

#[test]
fn config_edit_model_and_foreign_lock() -> Result {
    use rgit_core::write::{ConfigEdit, ConfigMatch};
    use std::fs;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config");
    let lock = dir.path().join("config.lock");
    let initial = b"[m \"a\"]\n\tk = x\n";
    fs::write(&path, initial)?;
    fs::write(&lock, b"theirs")?;
    for edit in [
        ConfigEdit::ReplaceAll(b"m.a.k", b"y", ConfigMatch::All),
        ConfigEdit::RenameSection(b"m.a", b"n.b"),
    ] {
        assert!(edit.apply_file(&path).is_err());
        assert_eq!(fs::read(&path)?, initial);
        assert_eq!(fs::read(&lock)?, b"theirs");
    }
    fs::remove_file(lock)?;
    for bits in 0..16 {
        let mut bytes = String::from("[multi]\n");
        let mut expected = String::from("[multi]\n");
        let last = (0..4).rfind(|i| bits & (1 << i) != 0);
        for i in 0..4 {
            let hit = bits & (1 << i) != 0;
            bytes.push_str(&format!(
                "# {i}\n k = {}\n",
                if hit { "a.b" } else { "axb" }
            ));
            expected.push_str(&format!("# {i}\n"));
            if !hit {
                expected.push_str(" k = axb\n");
            }
            if last == Some(i) || last.is_none() && i == 3 {
                expected.push_str("\tk = new\n");
            }
        }
        fs::write(&path, bytes)?;
        assert!(
            ConfigEdit::ReplaceAll(b"multi.k", b"new", ConfigMatch::Fixed(b"a.b"))
                .apply_file(&path)?
        );
        assert_eq!(fs::read_to_string(&path)?, expected);
    }
    Ok(())
}
