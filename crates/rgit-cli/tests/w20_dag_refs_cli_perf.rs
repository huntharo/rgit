//! Wave 20 CLI differential parity and deterministic work-count gates for
//! PWR-1237 (`status -uno` / `branch -vv` / `for-each-ref %(upstream:track)`),
//! PWR-1242 (`log --raw -c --merges`, `log -n 50 --oneline -- <path>`,
//! `merge-base --independent <all tags>`), and PWR-1243 (reftable delete,
//! tombstone scan, `tag --sort=-v:refname`, and `for-each-ref`).
use crate::support::{Result, git, git_command};
use rgit_core::{
    reftable::take_record_visits,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, path::Path, process::Stdio};

fn run_in_proc(root: &Path, args: &[&str]) -> Vec<u8> {
    let out = rgit_cli::run_in_process(rgit_cli::RunRequest {
        cwd: root.to_owned(),
        args: args.iter().map(Into::into).collect(),
        env: vec![
            ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
            (
                "GIT_CONFIG_GLOBAL".into(),
                Some(root.join("no-global-config").into_os_string()),
            ),
            ("GIT_AUTHOR_NAME".into(), Some("Test".into())),
            (
                "GIT_AUTHOR_EMAIL".into(),
                Some("test@example.invalid".into()),
            ),
            ("GIT_COMMITTER_NAME".into(), Some("Test".into())),
            (
                "GIT_COMMITTER_EMAIL".into(),
                Some("test@example.invalid".into()),
            ),
        ],
        stdin: Vec::new(),
    });
    assert_eq!(
        out.status_code,
        0,
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn git_stdin(root: &Path, args: &[&str], input: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)?;
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn cli_status_uno_and_branch_vv_ahead_behind_bounded_parity() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    let mut stream = String::from("blob\nmark :1\ndata 5\ndata\n");
    for i in 1..=1000 {
        let msg = format!("c{i}\n");
        stream.push_str(&format!(
            "commit refs/heads/origin-main\nmark :{}\ncommitter Test <t@e> {} +0000\ndata {}\n{msg}",
            i + 1,
            1_700_000_000 + i,
            msg.len()
        ));
        if i == 1 {
            stream.push_str("M 100644 :1 README\n");
        } else {
            stream.push_str(&format!("from :{i}\n"));
        }
    }
    stream.push_str("done\n");
    git_stdin(root, &["fast-import", "--quiet"], stream.as_bytes())?;
    git(
        root,
        &[
            "update-ref",
            "refs/remotes/origin/main",
            "refs/heads/origin-main",
        ],
    )?;
    git(
        root,
        &["update-ref", "refs/heads/main", "refs/heads/origin-main~5"],
    )?;
    git(root, &["update-ref", "-d", "refs/heads/origin-main"])?;
    git(
        root,
        &["remote", "add", "origin", "https://example.invalid/r.git"],
    )?;
    git(root, &["config", "branch.main.remote", "origin"])?;
    git(root, &["config", "branch.main.merge", "refs/heads/main"])?;
    git(root, &["checkout", "-qf", "main"])?;
    git(root, &["repack", "-adq"])?;

    for with_cg in [false, true] {
        if with_cg {
            git(root, &["commit-graph", "write", "--reachable"])?;
        }
        for args in [
            &["status", "-uno"][..],
            &["branch", "-vv"][..],
            &[
                "for-each-ref",
                "--format=%(refname:short) %(upstream:track)",
                "refs/heads/main",
            ][..],
        ] {
            let expected = git(root, args)?.stdout;
            reset_hotpath_counters();
            let actual = run_in_proc(root, args);
            let work = hotpath_counters();
            assert_eq!(actual, expected, "with_cg={with_cg} args={args:?}");
            assert!(
                work.odb_frontier_visits <= 32 && work.graph_visited_nodes <= 32,
                "with_cg={with_cg} args={args:?} walked too much history: {work:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn cli_combined_range_all_tags_log_path_and_refs_parity() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    let mut stream = String::from("blob\nmark :1\ndata 4\nval\n");
    let mut mark = 2usize;
    stream.push_str(
        "commit refs/heads/main\nmark :2\ncommitter T <t@e> 1700000000 +0000\ndata 5\ninit\nM 100644 :1 src/rare.rs\nM 100644 :1 src/hot.rs\n",
    );
    let mut main_mark = mark;
    mark += 1;
    let mut tag_marks = Vec::new();
    for m in 0..80usize {
        for k in 0..3usize {
            let msg = format!("m{m}-{k}\n");
            let path = if m % 4 == 0 && k == 0 {
                "src/rare.rs"
            } else {
                "src/hot.rs"
            };
            let blob = format!("b{m}-{k}\n");
            stream.push_str(&format!(
                "commit refs/heads/main\nmark :{mark}\ncommitter T <t@e> {} +0000\ndata {}\n{msg}from :{main_mark}\nM 100644 inline {path}\ndata {}\n{blob}",
                1_700_000_000 + mark,
                msg.len(),
                blob.len()
            ));
            main_mark = mark;
            mark += 1;
        }
        let side_base = main_mark - 2;
        let msg = format!("s{m}\n");
        let blob = format!("s{m}\n");
        stream.push_str(&format!(
            "commit refs/heads/side\nmark :{mark}\ncommitter T <t@e> {} +0000\ndata {}\n{msg}from :{side_base}\nM 100644 inline src/side.rs\ndata {}\n{blob}",
            1_700_000_000 + mark,
            msg.len(),
            blob.len()
        ));
        let side_tip = mark;
        mark += 1;
        let msg = format!("merge {m}\n");
        stream.push_str(&format!(
            "commit refs/heads/main\nmark :{mark}\ncommitter T <t@e> {} +0000\ndata {}\n{msg}from :{main_mark}\nmerge :{side_tip}\n",
            1_700_000_000 + mark,
            msg.len()
        ));
        if m % 5 == 0 {
            let blob = format!("res{m}\n");
            stream.push_str(&format!(
                "M 100644 inline src/side.rs\ndata {}\n{blob}",
                blob.len()
            ));
        }
        main_mark = mark;
        tag_marks.push(main_mark);
        mark += 1;
    }
    for (i, tm) in tag_marks.iter().enumerate() {
        let msg = format!("v{i}\n");
        stream.push_str(&format!(
            "tag v{}.{}.0\nfrom :{tm}\ntagger T <t@e> {} +0000\ndata {}\n{msg}",
            i / 10,
            i % 10,
            1_700_050_000 + i,
            msg.len()
        ));
    }
    stream.push_str("done\n");
    git_stdin(root, &["fast-import", "--quiet"], stream.as_bytes())?;
    git(root, &["pack-refs", "--all"])?;
    git(root, &["repack", "-adq"])?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;

    for args in [
        &[
            "log",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            "-c",
            "--merges",
            "v1.0.0..v7.9.0",
        ][..],
        &["log", "-n", "50", "--oneline", "--", "src/rare.rs"][..],
        &["tag", "--sort=-v:refname"][..],
        &["for-each-ref"][..],
    ] {
        let expected = git(root, args)?.stdout;
        let actual = run_in_proc(root, args);
        assert_eq!(actual, expected, "args={args:?}");
    }

    let tag_refs: Vec<String> = (0..tag_marks.len())
        .map(|i| format!("refs/tags/v{}.{}.0", i / 10, i % 10))
        .collect();
    let mut mb_args = vec!["merge-base", "--independent"];
    mb_args.extend(tag_refs.iter().map(String::as_str));
    let expected = git(root, &mb_args)?.stdout;
    reset_hotpath_counters();
    let actual = run_in_proc(root, &mb_args);
    let work = hotpath_counters();
    assert_eq!(actual, expected);
    assert!(
        work.object_reads <= 4,
        "merge-base --independent read tag objects: {work:?}"
    );
    Ok(())
}

#[test]
fn cli_reftable_delete_and_tombstone_scan_bounded_parity() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main", "--ref-format=reftable"])?;
    git(root, &["commit", "--allow-empty", "-qm", "init"])?;
    let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    let create: String = (0..2000)
        .map(|i| format!("create refs/heads/r_{i:05} {head}\n"))
        .collect();
    git_stdin(root, &["update-ref", "--stdin"], create.as_bytes())?;
    git(root, &["pack-refs", "--all"])?;

    let _ = take_record_visits();
    let out = run_in_proc(root, &["update-ref", "-d", "refs/heads/r_01000"]);
    let visits = take_record_visits();
    assert!(out.is_empty());
    assert!(
        visits <= 256,
        "CLI reftable delete visited {visits} records (expected O(log n))"
    );

    let dels: String = (0..2000)
        .filter(|&i| i != 1000 && i % 10 != 0)
        .map(|i| format!("delete refs/heads/r_{i:05}\n"))
        .collect();
    git_stdin(root, &["update-ref", "--stdin"], dels.as_bytes())?;
    let expected = git(root, &["for-each-ref", "refs/heads/"])?.stdout;
    let actual = run_in_proc(root, &["for-each-ref", "refs/heads/"]);
    assert_eq!(actual, expected);
    Ok(())
}
