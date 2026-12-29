//! Merge bases, ranged logs and decoration walks above a commit-graph.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    history_filter::FilterOptions,
    log_show::{Decorate, HistoryDiff, HistoryEntry, HistoryOptions},
    rev_list::RevListOptions,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, path::Path, process::Stdio};

fn import(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(stream)?;
    assert!(child.wait()?.success());
    Ok(())
}

fn init(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    git(
        dir.path(),
        &["init", "-qb", "main", "--object-format", hash],
    )?;
    git(dir.path(), &["config", "gc.auto", "0"])?;
    Ok(dir)
}

/// One commit of a fast-import stream, named by its mark. It writes
/// `file`, a path and its content, when given one.
fn commit(
    stream: &mut Vec<u8>,
    branch: &str,
    mark: usize,
    time: i64,
    parents: &[usize],
    file: Option<(&str, &str)>,
) -> Result {
    let message = mark.to_string();
    writeln!(
        stream,
        "commit refs/heads/{branch}\nmark :{mark}\ncommitter A <a@a> {time} +0000\ndata {}\n{message}",
        message.len()
    )?;
    for (nth, parent) in parents.iter().enumerate() {
        let edge = if nth == 0 { "from" } else { "merge" };
        writeln!(stream, "{edge} :{parent}")?;
    }
    if let Some((path, content)) = file {
        writeln!(
            stream,
            "M 100644 inline {path}\ndata {}\n{content}",
            content.len()
        )?;
    }
    writeln!(stream)?;
    Ok(())
}

struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % bound
    }
}

/// Commits `c1..=cN`, each on up to three earlier ones, with dates that
/// often run backwards. Merges cross each other and share several bases.
/// The last four are a plain criss-cross: two commits on `cN-4` and the
/// two merges of them.
fn tangled(root: &Path, seed: u64, commits: usize) -> Result {
    let mut random = Random(seed);
    let mut stream = Vec::new();
    for mark in 1..=commits - 4 {
        let wanted = match random.below(8) {
            _ if mark == 1 => 0,
            0 if mark > 6 => 0,
            1..=3 => 2,
            4 => 3,
            _ => 1,
        };
        let mut parents = Vec::new();
        // Recent parents keep the histories entangled.
        for _ in 0..wanted {
            let reach = (mark - 1).min(9);
            let parent = mark - 1 - random.below(reach);
            if !parents.contains(&parent) {
                parents.push(parent);
            }
        }
        // No two commits share a date, so the order of several bases is
        // never a tie.
        let time = 1_700_000_000 + 40 * mark as i64 - 7 * random.below(23) as i64;
        commit(&mut stream, &format!("c{mark}"), mark, time, &parents, None)?;
    }
    let stem = commits - 4;
    for (mark, parents) in [
        (stem + 1, vec![stem]),
        (stem + 2, vec![stem]),
        (stem + 3, vec![stem + 1, stem + 2]),
        (stem + 4, vec![stem + 2, stem + 1]),
    ] {
        let time = 1_700_000_000 + 40 * mark as i64;
        commit(&mut stream, &format!("c{mark}"), mark, time, &parents, None)?;
    }
    import(root, &stream)
}

fn lines(root: &Path, args: &[&str]) -> Result<Vec<String>> {
    let out = git_command(root).args(args).output()?;
    Ok(String::from_utf8(out.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
}

#[test]
fn merge_bases_of_tangled_histories_match_git() -> Result {
    const COMMITS: usize = 44;
    // The graph holds every commit, an older part of them, or none.
    for (hash, generation, covered, seed) in [
        ("sha1", "1", COMMITS, 7),
        ("sha1", "2", 30, 11),
        ("sha1", "2", 0, 19),
        ("sha256", "2", COMMITS, 23),
        ("sha256", "1", 27, 31),
    ] {
        let dir = init(hash)?;
        let root = dir.path();
        tangled(root, seed, COMMITS)?;
        git(
            root,
            &["config", "commitGraph.generationVersion", generation],
        )?;
        if covered > 0 {
            let mut child = git_command(root)
                .args(["commit-graph", "write", "--stdin-commits"])
                .stdin(Stdio::piped())
                .spawn()?;
            let mut tips = Vec::new();
            for mark in 1..=covered {
                tips.extend(lines(root, &["rev-parse", &format!("c{mark}")])?);
            }
            child
                .stdin
                .take()
                .ok_or("stdin")?
                .write_all((tips.join("\n") + "\n").as_bytes())?;
            assert!(child.wait()?.success());
        }
        let repo = Repository::discover_history(root)?;
        let mut random = Random(seed ^ 0x5eed);
        let (mut several, mut none) = (0, 0);
        for pair in 0..70 {
            let (left, right) = match pair {
                0 => (COMMITS - 1, COMMITS),
                1 => (COMMITS, COMMITS - 1),
                _ => (1 + random.below(COMMITS), 1 + random.below(COMMITS)),
            };
            let (left, right) = (format!("c{left}"), format!("c{right}"));
            let (a, b) = (BStr::new(left.as_bytes()), BStr::new(right.as_bytes()));
            let expected = lines(root, &["merge-base", "--all", &left, &right])?;
            let all: Vec<_> = repo
                .merge_bases(a, b, GraphLimits::default())?
                .iter()
                .map(ToString::to_string)
                .collect();
            assert_eq!(
                all, expected,
                "{hash} v{generation} covered={covered}: {left} {right}"
            );
            let one = repo.merge_base(a, b, GraphLimits::default())?;
            assert_eq!(
                one.map(|id| id.to_string()),
                lines(root, &["merge-base", &left, &right])?.pop(),
                "{hash} v{generation} covered={covered}: {left} {right}"
            );
            several += usize::from(expected.len() > 1);
            none += usize::from(expected.is_empty());
        }
        // The two orders of the plain criss-cross, at least.
        assert!(
            several >= 2,
            "{hash} seed {seed}: {several} criss-cross pairs"
        );
        eprintln!("{hash} v{generation} covered={covered}: several={several} none={none}");
    }
    Ok(())
}

/// A shared stem of `stem` commits under two branches of `length` each.
/// One commit of `side` repeats the change of one commit of `main`.
fn forked(root: &Path, stem: usize, length: usize) -> Result {
    let mut stream = Vec::new();
    for mark in 1..=stem {
        let parents = if mark == 1 { vec![] } else { vec![mark - 1] };
        let time = 1_700_000_000 + mark as i64;
        commit(
            &mut stream,
            "main",
            mark,
            time,
            &parents,
            Some(("stem", &mark.to_string())),
        )?;
    }
    for (branch, offset) in [("main", 0), ("side", length)] {
        for nth in 1..=length {
            let mark = stem + offset + nth;
            let parent = if nth == 1 { stem } else { mark - 1 };
            let time = 1_700_000_000 + (stem + 2 * nth + usize::from(offset > 0)) as i64;
            // The third commit of each branch makes the same change.
            let (path, content) = if nth == 3 {
                ("same".to_owned(), "same".to_owned())
            } else {
                (format!("{branch}{nth}"), mark.to_string())
            };
            commit(
                &mut stream,
                branch,
                mark,
                time,
                &[parent],
                Some((&path, &content)),
            )?;
        }
    }
    import(root, &stream)?;
    git(root, &["repack", "-adq"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    Ok(())
}

#[test]
fn merge_base_reads_the_tips_and_the_answer_only() -> Result {
    let mut reads = Vec::new();
    for length in [48, 96, 192] {
        let dir = init("sha1")?;
        let root = dir.path();
        forked(root, 40, length)?;
        let repo = Repository::discover_history(root)?;
        reset_hotpath_counters();
        let base = repo
            .merge_base(
                BStr::new(b"main"),
                BStr::new(b"side"),
                GraphLimits::default(),
            )?
            .ok_or("missing base")?;
        let work = hotpath_counters();
        assert_eq!(
            vec![base.to_string()],
            lines(root, &["merge-base", "main", "side"])?
        );
        // The walk stops at the base instead of descending the stem.
        assert!(
            (1..=2 * length + 8).contains(&work.graph_visited_nodes),
            "{length}: rows={}",
            work.graph_visited_nodes
        );
        eprintln!(
            "length={length} merge-base rows={} commit reads={}",
            work.graph_visited_nodes, work.odb_commit_reads
        );
        reads.push(work.odb_commit_reads);
    }
    assert!(reads[0] <= 8, "{reads:?}");
    assert!(reads.iter().all(|&count| count == reads[0]), "{reads:?}");
    Ok(())
}

fn history<'a>(walk: RevListOptions) -> HistoryOptions<'a> {
    HistoryOptions {
        walk,
        filters: FilterOptions::default(),
        paths: &[],
        diff: HistoryDiff::None,
        similarity: Default::default(),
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

fn marked(entries: &[HistoryEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| {
            let mark = entry
                .mark
                .map_or(String::new(), |mark| char::from(mark).to_string());
            format!("{mark}{}", entry.id)
        })
        .collect()
}

#[test]
fn ranged_logs_leave_the_excluded_history_unread() -> Result {
    let mut work = Vec::new();
    for stem in [150, 300, 600] {
        let dir = init("sha1")?;
        let root = dir.path();
        forked(root, stem, 9)?;
        let repo = Repository::discover_history(root)?;
        let mut counts = Vec::new();
        for (revision, walk, format) in [
            (
                "main...side",
                RevListOptions {
                    left_right: true,
                    ..Default::default()
                },
                vec!["--left-right", "--format=%m%H"],
            ),
            (
                "main...side",
                RevListOptions {
                    left_right: true,
                    cherry: rgit_core::rev_list::PatchEquivalence::Mark,
                    ..Default::default()
                },
                vec!["--left-right", "--cherry-mark", "--format=%m%H"],
            ),
            (
                "main~4..main",
                RevListOptions {
                    boundary: true,
                    ..Default::default()
                },
                vec!["--boundary", "--format=%m%H"],
            ),
        ] {
            reset_hotpath_counters();
            let entries =
                repo.history_filtered(&[BStr::new(revision.as_bytes())], &history(walk))?;
            let spent = hotpath_counters();
            let mut args = vec!["log"];
            args.extend(format);
            args.push(revision);
            let expected = lines(root, &args)?;
            let got = marked(&entries);
            // `%m` prints `>` where no side or boundary applies.
            let expected: Vec<_> = expected
                .iter()
                .map(|line| line.strip_prefix('>').map_or(line.clone(), str::to_owned))
                .collect();
            let got: Vec<_> = got
                .iter()
                .map(|line| line.strip_prefix('>').map_or(line.clone(), str::to_owned))
                .collect();
            assert_eq!(got, expected, "stem={stem} {revision}");
            eprintln!(
                "stem={stem} {revision}: rows={} commit reads={}",
                spent.graph_visited_nodes, spent.odb_commit_reads
            );
            counts.push((spent.graph_visited_nodes, spent.odb_commit_reads));
        }
        work.push(counts);
    }
    // Three times the history below the range costs nothing more.
    assert_eq!(work[0], work[1]);
    assert_eq!(work[0], work[2]);
    for &(rows, reads) in &work[0] {
        assert!(rows <= 150 && reads <= 80, "{:?}", work[0]);
    }
    Ok(())
}

#[test]
fn decoration_walks_read_only_what_they_show() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut reads = Vec::new();
        for length in [120, 240, 480] {
            let dir = init(hash)?;
            let root = dir.path();
            let mut stream = Vec::new();
            for mark in 1..=length {
                let parents = if mark == 1 { vec![] } else { vec![mark - 1] };
                let time = 1_700_000_000 + mark as i64;
                commit(&mut stream, "main", mark, time, &parents, None)?;
                // Three tags, at the same distances from the tip each time.
                if [10, 50, 90].contains(&(length - mark)) {
                    writeln!(stream, "reset refs/tags/t{}\nfrom :{mark}\n", length - mark)?;
                }
            }
            import(root, &stream)?;
            git(root, &["commit-graph", "write", "--reachable"])?;
            let repo = Repository::discover_history(root)?;
            reset_hotpath_counters();
            let entries = repo.history_filtered(
                &[BStr::new(b"main")],
                &history(RevListOptions {
                    simplify_by_decoration: true,
                    max_count: Some(2),
                    ..Default::default()
                }),
            )?;
            let spent = hotpath_counters();
            let expected = lines(
                root,
                &[
                    "log",
                    "--simplify-by-decoration",
                    "-n",
                    "2",
                    "--format=%H",
                    "main",
                ],
            )?;
            assert_eq!(expected.len(), 2);
            assert_eq!(marked(&entries), expected, "{hash} {length}");
            eprintln!(
                "{hash} length={length}: rows={} commit reads={}",
                spent.graph_visited_nodes, spent.odb_commit_reads
            );
            reads.push(spent.odb_commit_reads);
        }
        // The tip is compared with its row and each shown commit is read,
        // however long the history between them.
        assert!(reads[0] <= 12, "{hash} {reads:?}");
        assert!(
            reads.iter().all(|&count| count == reads[0]),
            "{hash} {reads:?}"
        );
    }
    Ok(())
}
