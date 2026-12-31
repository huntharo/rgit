//! PWR-1287. Count physical work on a Git-generated indexed table.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Repository,
    ref_format::{Format, RefQuery, RefSource},
    reftable::{Hash, Stack, take_record_visits, take_scan_io},
    store::{hotpath_counters, reset_hotpath_counters},
    write::{RefAction, RefEdit, RefExpectation, RefLog, Signature},
};
use std::{io::Write, process::Stdio};

#[test]
fn indexed_batch_and_first_page_have_bounded_io() -> Result {
    let mut work = Vec::new();
    for n in [2_000, 20_000] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--ref-format=reftable"])?;
        git(root, &["config", "core.ignoreCase", "false"])?;
        git(root, &["commit", "--allow-empty", "-qm", "first"])?;
        git(root, &["commit", "--allow-empty", "-qm", "second"])?;
        let repo = Repository::discover_history(root)?;
        let old = repo.resolve(BStr::new("HEAD"))?;
        let new = repo.resolve(BStr::new("HEAD^"))?;
        let mut child = git_command(root)
            .args(["update-ref", "--stdin"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut input = std::io::BufWriter::new(child.stdin.take().ok_or("stdin")?);
        for i in 0..n {
            writeln!(input, "create refs/heads/b_{i} {old}")?;
        }
        input.flush()?;
        drop(input);
        assert!(child.wait()?.success());
        git(root, &["pack-refs", "--all"])?;

        // An obsolete candidate can be classified by its verified footer.
        let tables = root.join(".git/reftable");
        let list = std::fs::read_to_string(tables.join("tables.list"))?;
        let original = tables.join(list.lines().next().ok_or("no table")?);
        let spare = tables.join("obsolete.ref");
        std::fs::copy(&original, &spare)?;
        take_scan_io();
        assert!(Stack::open(&root.join(".git"), Hash::Sha1)?.prune()? >= 1);
        let headers = take_scan_io();
        assert!(!spare.exists() && original.exists());
        assert!(
            (4..=16).contains(&headers.reads) && headers.bytes <= 1024,
            "{headers:?}"
        );

        let format = Format::parse("%(refname)")?;
        take_record_visits();
        let mut query = RefQuery {
            source: RefSource::All,
            patterns: &[],
            include_root: false,
            exclude: &[],
            start_after: None,
            quote: None,
            merged: &[],
            no_merged: &[],
            contains: &[],
            no_contains: &[],
            points_at: &[],
            ignore_case: false,
            sort: &[],
            count: Some(100),
            format: &format,
            config_directory: None,
            config_overrides: &[],
        };
        let page = repo.ref_rows(&query)?;
        let io = take_scan_io();
        let visits = take_record_visits();
        assert_eq!(page.len(), 100);
        assert_eq!(page[0], b"refs/heads/b_0");
        assert!((100..=145).contains(&visits), "{visits}");
        assert!(
            (1..=14).contains(&io.reads) && io.bytes <= 32 * 1024,
            "{io:?}"
        );

        let metadata = Format::parse("%(objecttype) %(objectsize)")?;
        query.format = &metadata;
        reset_hotpath_counters();
        let page = repo.ref_rows(&query)?;
        let headers_read = hotpath_counters();
        assert_eq!(page.len(), 100);
        assert_eq!(headers_read.header_lookups, 1, "{headers_read:?}");
        assert_eq!(
            headers_read.object_reads + headers_read.pack_record_reads,
            0
        );
        take_record_visits();
        take_scan_io();

        let edits: Vec<_> = (0..1000)
            .map(|i| RefEdit {
                name: format!("refs/heads/b_{i}").into_bytes(),
                action: RefAction::Set(new),
                expected: RefExpectation::MustEqual(old),
            })
            .collect();
        let log = RefLog {
            committer: Signature {
                name: b"Test".to_vec(),
                email: b"test@example.invalid".to_vec(),
                seconds: 1_800_000_000,
                offset_minutes: 0,
            },
            message: Vec::new(),
        };
        assert!(repo.edit_refs(&edits, &log, || Ok(true))?);
        let batch = take_scan_io();
        let visits = take_record_visits();
        eprintln!("refs={n} prune={headers:?} page={io:?} batch={batch:?} visits={visits}");
        assert!(
            (1..=32).contains(&batch.reads) && batch.opens <= 4,
            "{batch:?}"
        );
        assert!((1000..=60_000).contains(&visits), "{visits}");
        work.push((io.bytes, batch.reads, visits));
        assert_eq!(
            git(root, &["rev-parse", "b_999"])?.stdout,
            format!("{new}\n").as_bytes()
        );

        // Force indexed log reads even when automatic logging is enabled.
        // Keys span more than one log block, with history in both layers.
        if n == 20_000 {
            let deletes: Vec<_> = (100..200)
                .map(|i| RefEdit {
                    name: format!("refs/heads/b_{i}").into_bytes(),
                    action: RefAction::Delete,
                    expected: RefExpectation::MustEqual(new),
                })
                .collect();
            assert!(repo.edit_refs(&deletes, &log, || Ok(true))?);
            let delete_visits = take_record_visits();
            assert!((100..16_000).contains(&delete_visits), "{delete_visits}");
            for i in [99, 100, 150, 199, 200] {
                let name = format!("refs/heads/b_{i}");
                let keep = !(100..200).contains(&i);
                for args in [
                    ["reflog", "exists", name.as_str()],
                    ["show-ref", "--verify", name.as_str()],
                ] {
                    let out = git_command(root).args(args).output()?;
                    assert_eq!(out.status.success(), keep, "{args:?} {out:?}");
                }
            }
        }
    }
    assert!(
        work[1].0 <= work[0].0 * 2 && work[1].1 <= work[0].1 * 2 && work[1].2 <= work[0].2 * 3,
        "{work:?}"
    );
    Ok(())
}
