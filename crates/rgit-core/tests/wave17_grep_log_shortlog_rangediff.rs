//! Wave 17 Lane 3 (PWR-1201, PWR-1203, PWR-1206, PWR-1208):
//! Core tests for:
//! - W17-F1: GNU/Git BRE alternation `\|`, grouping `\( ... \)`, `\+`, `\?`, `\{n,m\}`,
//!   literal `\\|`, and `log --grep` BRE matching (failing closed on invalid syntax).
//! - W17-F5: Dot-separated relative approxidate (`30.days`, `2.weeks`, `1.hour.ago`, etc.).
//! - W17-F13: `LineTrace` regex anchors (`/regex/,+N`, `/regex/,-N`, `/regex/,/regex/`, `/regex/`).
//! - W17-C: `shortlog_with_options` (`--all`, `--branches`, `--since`).
//! - W17-E & W17-F11: `--simplify-by-decoration --all` equal-timestamp tie-break and
//!   `--topo-order --all` disconnected notes root placement (with and without commit-graph).

use std::fs;
use std::path::Path;

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Repository, SimilarityOptions,
    dates::{history_date_at, parse_approxidate_at},
    grep::{Binary, Query, Source},
    history_filter::{FilterOptions, LineTrace},
    log_show::{
        Commit, Decorate, HistoryDiff, HistoryEntry, HistoryOptions, MergeDiff, commit_subject,
    },
    mailmap::Mailmap,
    rev_list::{Order, RevListOptions},
    shortlog::ShortlogOptions,
    trailers,
};

fn default_history_options<'a>() -> HistoryOptions<'a> {
    HistoryOptions {
        walk: RevListOptions::default(),
        filters: FilterOptions::default(),
        paths: &[],
        diff: HistoryDiff::None,
        similarity: SimilarityOptions::default(),
        graph: false,
        show_pulls: false,
        pickaxe: None,
        find_object: None,
        show_trees: false,
        pickaxe_regex: false,
        pickaxe_lines: None,
        line_trace: None,
        pickaxe_all: false,
        follow: false,
        decorate: Decorate::No,
        abbreviation: None,
    }
}

fn entry_oneline(entry: &HistoryEntry) -> Result<String> {
    let commit = Commit::parse(&entry.data, entry.id.kind())?;
    let subject = commit_subject(commit.message);
    Ok(format!(
        "{} {}",
        entry.abbreviation,
        String::from_utf8_lossy(&subject)
    ))
}

fn commit_at(root: &Path, message: &str, timestamp: i64) -> Result {
    let date = format!("{timestamp} +0000");
    let status = git_command(root)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["commit", "-qm", message])
        .status()?;
    assert!(status.success(), "git commit failed for {message}");
    Ok(())
}

fn add_note_at(root: &Path, note: &str, timestamp: i64) -> Result {
    let date = format!("{timestamp} +0000");
    let status = git_command(root)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["notes", "add", "-m", note, "HEAD"])
        .status()?;
    assert!(status.success(), "git notes add failed");
    Ok(())
}

#[test]
fn w17_f1_bre_alternation_quantifiers_and_log_grep() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(
        root.join("sample.txt"),
        "alpha\nbeta\ngamma\na|b\na\\|b\naaa\nab\nb\na^b\na$b\n*star\n",
    )?;
    git(root, &["add", "sample.txt"])?;
    commit_at(root, "feat: add sample", 1_700_000_000)?;
    fs::write(root.join("other.txt"), "delta\n")?;
    git(root, &["add", "other.txt"])?;
    commit_at(root, "chore: add other", 1_700_000_100)?;

    let repo = Repository::discover(root)?;
    let run_grep = |pattern: &[u8], ignore_case: bool, word: bool| -> Result<Vec<usize>> {
        let patterns = vec![pattern.to_vec()];
        let query = Query {
            binary: Binary::Report,
            threads: 1,
            recurse_submodules: false,
            patterns: &patterns,
            fixed: false,
            extended: false,
            ignore_case,
            invert: false,
            word,
            without_match: false,
            summary: false,
            before: 0,
            after: 0,
            paths: &[b"sample.txt".to_vec()],
            revisions: &[],
        };
        let mut lines = Vec::new();
        repo.grep(&query, Source::Worktree, |m| {
            lines.extend(m.lines.into_iter().map(|l| l.number));
            Ok(())
        })?;
        Ok(lines)
    };

    assert_eq!(run_grep(br"alpha\|beta", false, false)?, vec![1, 2]);
    assert_eq!(run_grep(br"\(alpha\|gamma\)", false, false)?, vec![1, 3]);
    assert_eq!(run_grep(br"a\\|b", false, false)?, vec![5]);
    assert_eq!(run_grep(b"a|b", false, false)?, vec![4]);
    assert_eq!(run_grep(br"a\{2,3\}", false, false)?, vec![6]);
    assert_eq!(
        run_grep(br"a\?b", false, false)?,
        vec![2, 4, 5, 7, 8, 9, 10]
    );
    assert_eq!(run_grep(br"^alpha\|^beta", false, false)?, vec![1, 2]);
    assert_eq!(run_grep(br"beta$\|gamma$", false, false)?, vec![2, 3]);
    assert_eq!(run_grep(br"ALPHA\|BETA", true, false)?, vec![1, 2]);
    assert_eq!(
        run_grep(br"alpha\|b", false, true)?,
        vec![1, 4, 5, 8, 9, 10]
    );

    // Invalid BRE syntax must fail closed.
    for invalid in [
        br"\(alpha\|beta".as_slice(),
        br"alpha\|beta\)",
        br"a\{3,1\}",
        br"a\{2",
        br"a**",
        br"a\\",
    ] {
        if invalid == br"a\\" {
            // `a\\` is a valid literal `a\`.
            assert!(run_grep(invalid, false, false).is_ok());
        } else {
            assert!(
                run_grep(invalid, false, false).is_err(),
                "expected invalid BRE {:?} to fail closed",
                String::from_utf8_lossy(invalid)
            );
        }
    }

    // log --grep with BRE alternation
    let mut opts = default_history_options();
    opts.filters = FilterOptions {
        grep: vec![br"feat\|chore".to_vec()],
        ..Default::default()
    };
    let (history, _) =
        repo.history_diff_report(&[BStr::new(b"HEAD")], opts, None, None, MergeDiff::Ordinary)?;
    assert_eq!(history.len(), 2);

    let mut opts2 = default_history_options();
    opts2.filters = FilterOptions {
        grep: vec![br"^\(feat\|fix\):".to_vec()],
        ..Default::default()
    };
    let (only_feat, _) = repo.history_diff_report(
        &[BStr::new(b"HEAD")],
        opts2,
        None,
        None,
        MergeDiff::Ordinary,
    )?;
    assert_eq!(only_feat.len(), 1);
    Ok(())
}

#[test]
fn w17_f5_dot_separated_relative_approxidate() {
    let anchor = 1_797_269_696_i64;
    assert_eq!(
        parse_approxidate_at("30.days", anchor),
        Some(anchor - 30 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("7.days", anchor),
        Some(anchor - 7 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("2.weeks", anchor),
        Some(anchor - 14 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("1.hour.ago", anchor),
        Some(anchor - 3_600)
    );
    assert_eq!(
        parse_approxidate_at("30.days.ago", anchor),
        Some(anchor - 30 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("1.day.and.2.hours", anchor),
        Some(anchor - 86_400 - 7_200)
    );
    assert_eq!(
        history_date_at("30 days", anchor),
        Some(anchor - 30 * 86_400)
    );
    assert_eq!(parse_approxidate_at("ago", anchor), None);
    assert_eq!(parse_approxidate_at("30.foos", anchor), None);
    assert_eq!(parse_approxidate_at("not-a-date", anchor), None);
}

#[test]
fn w17_f13_line_trace_regex_anchors() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(
        root.join("lib.rs"),
        "line1\npub fn alpha() {\n    let x = 1;\n    let y = 2;\n}\nline6\n",
    )?;
    git(root, &["add", "lib.rs"])?;
    commit_at(root, "initial", 1_700_000_000)?;
    fs::write(
        root.join("lib.rs"),
        "line1\npub fn alpha() {\n    let x = 10;\n    let y = 2;\n}\nline6\n",
    )?;
    git(root, &["add", "lib.rs"])?;
    commit_at(root, "update x", 1_700_000_100)?;

    let repo = Repository::discover(root)?;
    let trace_plus = LineTrace::new(b"lib.rs".to_vec(), b"/pub fn alpha/,+3")?;
    let mut opts = default_history_options();
    opts.diff = HistoryDiff::Patch;
    opts.line_trace = Some(&trace_plus);
    let (entries, _) =
        repo.history_diff_report(&[BStr::new(b"HEAD")], opts, None, None, MergeDiff::Ordinary)?;
    assert_eq!(entries.len(), 2);
    assert!(
        entries[0]
            .diff
            .patch
            .windows(b"@@ -2,3 +2,3 @@".len())
            .any(|w| w == b"@@ -2,3 +2,3 @@")
    );

    let trace_minus = LineTrace::new(b"lib.rs".to_vec(), b"/let y/,-2")?;
    let mut opts = default_history_options();
    opts.diff = HistoryDiff::Patch;
    opts.line_trace = Some(&trace_minus);
    let (minus_entries, _) =
        repo.history_diff_report(&[BStr::new(b"HEAD")], opts, None, None, MergeDiff::Ordinary)?;
    assert_eq!(minus_entries.len(), 2);

    let trace_pair = LineTrace::new(b"lib.rs".to_vec(), b"/pub fn alpha/,/}/")?;
    let mut opts = default_history_options();
    opts.diff = HistoryDiff::Patch;
    opts.line_trace = Some(&trace_pair);
    let (pair_entries, _) =
        repo.history_diff_report(&[BStr::new(b"HEAD")], opts, None, None, MergeDiff::Ordinary)?;
    assert_eq!(pair_entries.len(), 2);

    // Invalid empty range / invalid regex fail closed.
    assert!(LineTrace::new(b"lib.rs".to_vec(), b"/pub fn alpha/,+0").is_err());
    assert!(LineTrace::new(b"lib.rs".to_vec(), b"/unterminated,+2").is_err());
    let nomatch = LineTrace::new(b"lib.rs".to_vec(), b"/never_matches/,+2")?;
    let mut opts = default_history_options();
    opts.diff = HistoryDiff::Patch;
    opts.line_trace = Some(&nomatch);
    assert!(
        repo.history_diff_report(&[BStr::new(b"HEAD")], opts, None, None, MergeDiff::Ordinary,)
            .is_err()
    );
    Ok(())
}

#[test]
fn w17_c_e_f11_shortlog_all_and_topo_notes_tie_breaks() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("root.txt"), "root\n")?;
    git(root, &["add", "root.txt"])?;
    commit_at(root, "root", 1_700_000_000)?;

    git(root, &["checkout", "-qb", "topic"])?;
    fs::write(root.join("topic.txt"), "topic\n")?;
    git(root, &["add", "topic.txt"])?;
    commit_at(root, "topic tip", 1_700_001_000)?;

    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("main.txt"), "main\n")?;
    git(root, &["add", "main.txt"])?;
    commit_at(root, "main tip", 1_700_001_000)?;

    add_note_at(root, "note", 1_700_001_000)?;

    for with_graph in [false, true] {
        if with_graph {
            git(root, &["commit-graph", "write", "--reachable"])?;
        }
        let repo = Repository::discover(root)?;
        let expected_subjects = |args: &[&str]| -> Result<Vec<String>> {
            let out = git(root, args)?;
            Ok(String::from_utf8(out.stdout)?
                .lines()
                .map(str::to_owned)
                .collect())
        };

        // W17-E: simplify-by-decoration --all equal-timestamp tie-break (main before topic)
        let mut opts = default_history_options();
        opts.walk = RevListOptions {
            all: true,
            simplify_by_decoration: true,
            ..Default::default()
        };
        opts.decorate = Decorate::Short;
        let (simplified, _) =
            repo.history_diff_report(&[], opts, None, None, MergeDiff::Ordinary)?;
        let got_simplified: Vec<String> = simplified
            .iter()
            .map(entry_oneline)
            .collect::<Result<_>>()?;
        let want_simplified =
            expected_subjects(&["log", "--simplify-by-decoration", "--oneline", "--all"])?;
        assert_eq!(got_simplified, want_simplified, "with_graph={with_graph}");

        // W17-F11: topo-order --all with disconnected notes root
        let mut opts = default_history_options();
        opts.walk = RevListOptions {
            all: true,
            order: Order::Topo,
            ..Default::default()
        };
        let (topo, _) = repo.history_diff_report(&[], opts, None, None, MergeDiff::Ordinary)?;
        let got_topo: Vec<String> = topo.iter().map(entry_oneline).collect::<Result<_>>()?;
        let want_topo = expected_subjects(&["log", "--topo-order", "--oneline", "--all"])?;
        assert_eq!(got_topo, want_topo, "with_graph={with_graph}");

        // W17-C: shortlog_with_options --all counts every reachable commit across refs
        let summary = repo.shortlog_with_options(
            &[],
            &ShortlogOptions {
                include_email: true,
                by_count: true,
                summary_only: true,
                groups: &[],
            },
            &RevListOptions {
                all: true,
                ..Default::default()
            },
            None,
            &Mailmap::default(),
            &trailers::Config::default(),
        )?;
        let total: usize = summary.iter().map(|entry| entry.count).sum();
        assert_eq!(total, 4, "all refs include main, topic, root, and notes");
    }
    Ok(())
}
