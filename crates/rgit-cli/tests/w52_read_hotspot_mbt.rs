//! Seeded differential models for blame, log filters, ref listing and diff
//! statistics (PWR-988).
//!
//! Every choice derives from the seed, so a failure names the seed to
//! replay. `RGIT_MBT_RUNS` widens the search and `RGIT_MBT_KEEP` keeps the
//! repositories of failing queries. C Git is the oracle: each query must
//! give the same exit code and the same bytes.
use std::{collections::BTreeMap, fmt::Write as _, fs, io::Write as _, path::Path};

use crate::support::{Result, git, git_command, rgit};
use crate::w50_read_hotspot_audit::{SplitMix64, bytes, edit, import, init, runs, text};

pub(crate) const START: usize = 1_767_300_000;

fn window(bytes: &[u8], at: usize) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .skip(at.saturating_sub(6))
        .take(16)
        .fold(String::new(), |mut out, line| {
            let _ = writeln!(out, "{}", line.escape_debug());
            out
        })
}

/// Compare one command with C Git. A failure shows where output diverges.
pub(crate) fn agree(root: &Path, args: &[&str], label: &str) -> Result {
    let expected = git_command(root).args(args).output()?;
    let out = rgit(root, args)?;
    if out.status.code() != expected.status.code() || out.stdout != expected.stdout {
        let at = out
            .stdout
            .split(|&byte| byte == b'\n')
            .zip(expected.stdout.split(|&byte| byte == b'\n'))
            .take_while(|(ours, theirs)| ours == theirs)
            .count();
        return Err(format!(
            "{label} {args:?} differs at line {at}\n--- git {:?}\n{}{}--- rgit {:?}\n{}{}",
            expected.status.code(),
            window(&expected.stdout, at),
            String::from_utf8_lossy(&expected.stderr),
            out.status.code(),
            window(&out.stdout, at),
            String::from_utf8_lossy(&out.stderr),
        )
        .into());
    }
    Ok(())
}

/// Every disagreement of a test, so that one run shows them all.
#[derive(Default)]
pub(crate) struct Report {
    failures: String,
    kept: Vec<tempfile::TempDir>,
}

impl Report {
    pub(crate) fn check(
        &mut self,
        dir: tempfile::TempDir,
        queries: &[Vec<String>],
        label: &str,
    ) -> Result {
        let mut failed = false;
        for query in queries {
            let args: Vec<&str> = query.iter().map(String::as_str).collect();
            if let Err(error) = agree(dir.path(), &args, label) {
                writeln!(self.failures, "{error}")?;
                failed = true;
            }
        }
        if failed && std::env::var_os("RGIT_MBT_KEEP").is_some() {
            writeln!(self.failures, "kept {label} in {}", dir.path().display())?;
            self.kept.push(dir);
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result {
        for dir in &mut self.kept {
            dir.disable_cleanup(true);
        }
        assert!(self.failures.is_empty(), "{}", self.failures);
        Ok(())
    }
}

type Tree = BTreeMap<&'static str, (bool, Vec<u8>)>;

pub(crate) const NAMES: [&str; 6] = [
    "a.c",
    "b.c",
    "dir/a.c",
    "dir/sub/n.txt",
    "dir/z.c",
    "other/a.c",
];

pub(crate) struct History {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) ids: Vec<String>,
    trees: Vec<Tree>,
    /// The commits reachable from the last one, without it.
    ancestors: Vec<usize>,
}

fn split(data: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(data)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A random history with merges, extra roots, renames, moved blocks, binary
/// and empty files, mode changes, clock skew and untidy messages.
pub(crate) fn history(hash: &str, rng: &mut SplitMix64, commits: usize) -> Result<History> {
    let dir = init(hash)?;
    let mut stream = Vec::new();
    let mut trees: Vec<Tree> = Vec::new();
    let mut dag: Vec<Vec<usize>> = Vec::new();
    let mut fresh = 0;
    let skewed = rng.chance(30);
    for commit in 0..commits {
        let mut parents = Vec::new();
        let wanted = match rng.below(100) {
            _ if commit == 0 => 0,
            0..4 => 0,
            4..75 => 1,
            75..97 => 2,
            _ => 3,
        };
        while parents.len() < wanted.min(commit) {
            let reach = if rng.chance(85) { 4 } else { commit };
            let parent = commit - 1 - rng.below(reach.min(commit));
            if !parents.contains(&parent) {
                parents.push(parent);
            }
        }
        let mut tree = parents
            .first()
            .map(|&parent: &usize| trees[parent].clone())
            .unwrap_or_default();
        for &other in parents.iter().skip(1) {
            for (&name, theirs) in &trees[other] {
                match tree.get_mut(name) {
                    None if rng.chance(60) => {
                        tree.insert(name, theirs.clone());
                    }
                    Some(ours) if ours != theirs => match rng.below(3) {
                        0 => *ours = theirs.clone(),
                        1 => {
                            // The upper half of one side over the lower
                            // half of the other.
                            let (top, bottom) = (split(&ours.1), split(&theirs.1));
                            let mut lines = top[..top.len() / 2].to_vec();
                            lines.extend_from_slice(&bottom[bottom.len() / 2..]);
                            ours.1 = bytes(&lines, "\n", true);
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
        let changes = usize::from(parents.len() < 2 || rng.chance(30)) * (1 + rng.below(2));
        for _ in 0..changes {
            let present: Vec<_> = tree.keys().copied().collect();
            let free = NAMES[rng.below(NAMES.len())];
            let Some(&name) = present.get(rng.below(present.len())) else {
                let lines = text(rng, 30, &mut fresh);
                tree.insert(free, (false, bytes(&lines, "\n", true)));
                continue;
            };
            let mut lines = split(&tree[name].1);
            match rng.below(100) {
                0..55 => {
                    edit(rng, &mut lines, &mut fresh);
                    let ending = if rng.chance(3) { "\r\n" } else { "\n" };
                    let data = bytes(&lines, ending, !rng.chance(6));
                    tree.insert(name, (tree[name].0, data));
                }
                55..68 if !tree.contains_key(free) => {
                    let mut file = tree.remove(name).unwrap_or_default();
                    if rng.chance(50) && !lines.is_empty() {
                        let at = rng.below(lines.len());
                        fresh += 1;
                        lines[at] = format!("\trenamed_{fresh}();");
                        file.1 = bytes(&lines, "\n", true);
                    }
                    tree.insert(free, file);
                }
                68..82 if lines.len() > 12 => {
                    // Move or copy a block into another file.
                    let at = rng.below(lines.len() - 10);
                    let block = lines[at..at + 10].to_vec();
                    let mut target = tree.get(free).map_or(Vec::new(), |file| split(&file.1));
                    let to = rng.below(target.len() + 1);
                    if free != name {
                        target.splice(to..to, block);
                        tree.insert(free, (false, bytes(&target, "\n", true)));
                        if rng.chance(50) {
                            lines.drain(at..at + 10);
                            tree.insert(name, (false, bytes(&lines, "\n", true)));
                        }
                    }
                }
                82..86 => {
                    tree.insert(free, (false, b"\0bin\nary\n\0\n".repeat(1 + rng.below(3))));
                }
                86..89 => {
                    tree.insert(free, (false, Vec::new()));
                }
                89..93 => {
                    if let Some(file) = tree.get_mut(name) {
                        file.0 = !file.0;
                    }
                }
                93..96 if present.len() > 1 => {
                    tree.remove(name);
                }
                _ => {}
            }
        }
        let date = START
            + if skewed && rng.chance(25) {
                rng.below(commits * 60)
            } else {
                commit * 60
            };
        let message = match rng.below(8) {
            0 => format!(
                "subject {commit}  \n\nbody word{}\t \n  indented \n\n\n",
                commit % 3
            ),
            1 => format!("\n  \n lead {commit}\nsecond line \n\n\n\nlast\r\n"),
            2 => format!("form\u{c}feed {commit}\n\u{b}\n\nTopic: x{}\n", commit % 4),
            3 => String::new(),
            _ => format!("change {commit} word{}\n", commit % 5),
        };
        let person = ["Ann <ann@x.invalid>", "Bo B <bo@y.invalid>"][rng.below(2)];
        writeln!(stream, "reset refs/heads/work\n")?;
        write!(
            stream,
            "commit refs/heads/work\nmark :{}\nauthor {person} {} +0130\ncommitter Test <t@x.invalid> {date} -0200\ndata {}\n{message}\n",
            commit + 1,
            date - 30,
            message.len()
        )?;
        for (nth, parent) in parents.iter().enumerate() {
            let verb = if nth == 0 { "from" } else { "merge" };
            writeln!(stream, "{verb} :{}", parent + 1)?;
        }
        stream.extend_from_slice(b"deleteall\n");
        for (name, (executable, data)) in &tree {
            let mode = if *executable { "100755" } else { "100644" };
            write!(stream, "M {mode} inline {name}\ndata {}\n", data.len())?;
            stream.extend_from_slice(data);
            stream.push(b'\n');
        }
        stream.push(b'\n');
        trees.push(tree);
        dag.push(parents);
    }
    writeln!(stream, "reset refs/heads/main\nfrom :{commits}\n")?;
    let ids = import(dir.path(), &stream)?;
    let root = dir.path();
    git(root, &["update-ref", "-d", "refs/heads/work"])?;
    git(root, &["reset", "-q", "--hard", "main"])?;
    match rng.below(3) {
        0 => {}
        1 => drop(git(root, &["commit-graph", "write", "--reachable"])?),
        _ => drop(git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?),
    }
    if rng.chance(50) {
        // Queries also name commits that no ref reaches.
        git(root, &["repack", "-adkq"])?;
    }
    let mut ancestors = Vec::new();
    let mut stack = dag[commits - 1].clone();
    while let Some(commit) = stack.pop() {
        if !ancestors.contains(&commit) {
            ancestors.push(commit);
            stack.extend(&dag[commit]);
        }
    }
    Ok(History {
        dir,
        ids,
        trees,
        ancestors,
    })
}

fn blame_scenario(report: &mut Report, hash: &str, seed: u64) -> Result {
    let mut rng = SplitMix64(seed ^ 0x5052_0988_b1a3_0001);
    let commits = 12 + rng.below(40);
    let history = history(hash, &mut rng, commits)?;
    let label = format!("blame hash={hash} seed={seed}");
    let mut queries: Vec<Vec<String>> = Vec::new();
    for _ in 0..14 {
        // rgit refuses a reverse blame that does not start at an ancestor.
        let reverse = rng.chance(20) && !history.ancestors.is_empty();
        let at = if reverse {
            history.ancestors[rng.below(history.ancestors.len())]
        } else if rng.chance(60) {
            commits - 1
        } else {
            rng.below(commits)
        };
        let names: Vec<_> = history.trees[at].keys().copied().collect();
        let Some(&name) = names.get(rng.below(names.len())) else {
            continue;
        };
        let lines = history.trees[at][name]
            .1
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        let mut args = vec!["blame".to_owned()];
        args.push(["-s", "--porcelain", "--line-porcelain", "-l", "-e", "-f"][rng.below(6)].into());
        for option in ["-w", "--first-parent", "--root", "-b", "-n"] {
            if rng.chance(15) {
                args.push(option.into());
            }
        }
        match rng.below(8) {
            0 | 1 => args.push("-M".into()),
            2 => args.push("-C".into()),
            3 => args.extend(["-C".into(), "-C".into()]),
            4 => args.push("-M5".into()),
            _ => {}
        }
        if rng.chance(35) && lines > 0 {
            let first = 1 + rng.below(lines);
            args.push(match rng.below(4) {
                0 => format!("-L{first},+{}", 1 + rng.below(5)),
                1 => format!("-L{first},"),
                2 => format!("-L,{first}"),
                _ => format!("-L{first},{}", first + rng.below(lines - first + 1)),
            });
        }
        if reverse {
            args.push("--reverse".into());
            args.push(format!("{}..{}", history.ids[at], history.ids[commits - 1]));
        } else if rng.chance(20) {
            let bound = rng.below(at + 1);
            args.push(format!("{}..{}", history.ids[bound], history.ids[at]));
        } else {
            args.push(history.ids[at].clone());
        }
        args.extend(["--".into(), name.into()]);
        queries.push(args);
    }
    report.check(history.dir, &queries, &label)
}

#[test]
fn seeded_blame_over_merges_and_moves_matches_git() -> Result {
    let mut report = Report::default();
    for seed in 0..runs(6)? {
        blame_scenario(
            &mut report,
            if seed % 3 == 2 { "sha256" } else { "sha1" },
            seed,
        )?;
    }
    report.finish()
}

fn log_scenario(report: &mut Report, hash: &str, seed: u64) -> Result {
    let mut rng = SplitMix64(seed ^ 0x5052_0988_1093_0002);
    let commits = 15 + rng.below(50);
    let history = history(hash, &mut rng, commits)?;
    let root = history.dir.path();
    let label = format!("log hash={hash} seed={seed}");
    for tag in 0..3 {
        let at = rng.below(commits);
        git(root, &["tag", &format!("t{tag}"), &history.ids[at]])?;
    }
    let mut queries: Vec<Vec<String>> = Vec::new();
    for _ in 0..24 {
        let log = rng.chance(70);
        let mut args = vec![if log { "log" } else { "rev-list" }.to_owned()];
        if log {
            args.push(
                [
                    "--oneline",
                    "--pretty=short",
                    "--pretty=medium",
                    "--pretty=full",
                    "--pretty=fuller",
                    "--pretty=raw",
                    "--pretty=reference",
                    "--format=%H|%P|%an|%ae|%ad|%cn|%ct|%s|%f",
                    "--format=[%b][%B][%h %t %p]",
                ][rng.below(9)]
                .into(),
            );
        }
        let pick = |rng: &mut SplitMix64| {
            let from_end = rng.below(commits.min(20));
            history.ids[commits - 1 - from_end].clone()
        };
        let name = NAMES[rng.below(NAMES.len())];
        let mut path = None;
        match rng.below(14) {
            0 => args.push("--first-parent".into()),
            1 => args.push("--merges".into()),
            2 => args.push("--no-merges".into()),
            3 => args.push("--author=Bo".into()),
            4 => args.extend(["--grep=word1".into(), "-i".into()]),
            5 => args.push(format!("--since=@{}", START + rng.below(commits) * 60)),
            6 => args.push(format!("--until=@{}", START + rng.below(commits) * 60)),
            7 if log => args.push("-Sreturn 0;".into()),
            8 if log => args.push("-Gvalue_[0-9]+ = 3".into()),
            9 => args.push("--simplify-by-decoration".into()),
            10 if log => {
                args.push("--follow".into());
                path = Some(name);
            }
            11 => args.push("--reverse".into()),
            12 => args.push(["--topo-order", "--date-order"][rng.below(2)].into()),
            _ => path = rng.chance(60).then_some(name),
        }
        if rng.chance(50) {
            args.extend(["-n".into(), (1 + rng.below(12)).to_string()]);
        }
        if rng.chance(25) {
            args.push(format!("--skip={}", rng.below(6)));
        }
        let follow = args.iter().any(|arg| arg == "--follow");
        match rng.below(6) {
            _ if follow => args.push("main".into()),
            0 => args.push(format!("{}..main", pick(&mut rng))),
            1 => args.extend([format!("^{}", pick(&mut rng)), pick(&mut rng)]),
            2 => {
                let bottom = pick(&mut rng);
                args.push("--ancestry-path".into());
                args.push(format!("{bottom}..main"));
            }
            3 => args.push("--all".into()),
            _ => args.push("main".into()),
        }
        if let Some(path) = path {
            args.extend(["--".into(), path.into()]);
        }
        queries.push(args);
    }
    report.check(history.dir, &queries, &label)
}

#[test]
fn seeded_history_filters_match_git() -> Result {
    let mut report = Report::default();
    for seed in 0..runs(5)? {
        log_scenario(
            &mut report,
            if seed % 3 == 2 { "sha256" } else { "sha1" },
            seed,
        )?;
    }
    report.finish()
}

/// Several tips under options that change which parents count in the order,
/// with and without a commit-graph.
fn order_scenario(report: &mut Report, hash: &str, seed: u64) -> Result {
    let mut rng = SplitMix64(seed ^ 0x5052_0988_0d3e_0005);
    let commits = 12 + rng.below(16);
    let history = history(hash, &mut rng, commits)?;
    let label = format!("order hash={hash} seed={seed}");
    let mut queries: Vec<Vec<String>> = Vec::new();
    for _ in 0..32 {
        let mut pick = || history.ids[rng.below(commits)].clone();
        let (a, b, c) = (pick(), pick(), pick());
        let mut args: Vec<String> = match rng.below(2) {
            0 => vec!["rev-list".into()],
            _ => vec!["log".into(), "--format=%h %p".into()],
        };
        let order = ["--topo-order", "--date-order"][rng.below(2)];
        match rng.below(8) {
            // `--graph` uses the same order, but its lanes for several tips
            // are a known difference.
            0 => args.extend([
                "--first-parent".into(),
                "--reverse".into(),
                order.into(),
                b,
                c,
            ]),
            1 => args.extend(["--first-parent".into(), order.into(), b, c]),
            2 | 3 => args.extend([
                "--first-parent".into(),
                order.into(),
                format!("{a}..{b}"),
                c,
            ]),
            4 => args.extend([
                "--first-parent".into(),
                order.into(),
                format!("{a}...{b}"),
                c,
            ]),
            5 => args.extend([
                "--first-parent".into(),
                "--ancestry-path".into(),
                order.into(),
                format!("{a}..{b}"),
                c,
            ]),
            6 => args.extend([
                "--simplify-merges".into(),
                ["--parents", "--boundary"][rng.below(2)].into(),
                format!("{a}..{b}"),
            ]),
            _ => args.extend([
                "--first-parent".into(),
                "--simplify-merges".into(),
                format!("{a}..{b}"),
                c,
            ]),
        }
        queries.push(args);
    }
    report.check(history.dir, &queries, &label)
}

#[test]
fn seeded_orders_with_several_tips_match_git() -> Result {
    let mut report = Report::default();
    for seed in 0..runs(6)? {
        order_scenario(
            &mut report,
            if seed % 3 == 2 { "sha256" } else { "sha1" },
            seed,
        )?;
    }
    report.finish()
}

/// Regression for SHA-1 seed 10 (`log --simplify-merges --boundary`) and
/// unified boundary ordering across default, `--topo-order`, `--simplify-merges`,
/// `--date-order`, and `--author-date-order` (with skewed dates and `-n`).
#[test]
fn boundary_order_matches_git_across_simplify_merges_and_sort_modes() -> Result {
    let mut report = Report::default();
    order_scenario(&mut report, "sha1", 10)?;
    report.finish()?;

    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let stream = "\
commit refs/heads/main
mark :1
author A <a@x.invalid> 900 +0000
committer C <c@x.invalid> 100 +0000
data 2
b0

commit refs/heads/main
mark :2
author A <a@x.invalid> 100 +0000
committer C <c@x.invalid> 500 +0000
data 2
b1
from :1

commit refs/heads/main
mark :3
author A <a@x.invalid> 800 +0000
committer C <c@x.invalid> 300 +0000
data 2
b2
from :1

commit refs/heads/main
mark :4
author A <a@x.invalid> 700 +0000
committer C <c@x.invalid> 200 +0000
data 2
b3
from :2

commit refs/heads/main
mark :5
author A <a@x.invalid> 200 +0000
committer C <c@x.invalid> 400 +0000
data 2
b4
from :3

commit refs/heads/e0
mark :6
author A <a@x.invalid> 600 +0000
committer C <c@x.invalid> 600 +0000
data 2
e0
from :4
merge :5

commit refs/heads/main
mark :7
author A <a@x.invalid> 700 +0000
committer C <c@x.invalid> 700 +0000
data 2
s1
from :3

commit refs/heads/main
mark :8
author A <a@x.invalid> 710 +0000
committer C <c@x.invalid> 710 +0000
data 2
s2
from :2

commit refs/heads/main
mark :9
author A <a@x.invalid> 720 +0000
committer C <c@x.invalid> 720 +0000
data 2
s3
from :7
merge :4

commit refs/heads/main
mark :10
author A <a@x.invalid> 730 +0000
committer C <c@x.invalid> 730 +0000
data 2
s4
from :8
merge :5

commit refs/heads/main
mark :11
author A <a@x.invalid> 800 +0000
committer C <c@x.invalid> 800 +0000
data 2
s5
from :9
merge :10
";
        import(root, stream.as_bytes())?;
        for graph in [false, true] {
            if graph {
                git(root, &["commit-graph", "write", "--reachable"])?;
            }
            for cmd in ["log", "rev-list"] {
                for extra in [
                    &[][..],
                    &["--topo-order"],
                    &["--date-order"],
                    &["--author-date-order"],
                    &["--simplify-merges"],
                    &["--simplify-merges", "--date-order"],
                    &["--simplify-merges", "--author-date-order"],
                    &["-n", "2"],
                    &["-n", "2", "--topo-order"],
                    &["-n", "2", "--date-order"],
                    &["-n", "2", "--author-date-order"],
                    &["-n", "2", "--simplify-merges"],
                    &["-n", "3"],
                    &["-n", "3", "--topo-order"],
                    &["-n", "3", "--date-order"],
                    &["-n", "3", "--author-date-order"],
                    &["-n", "3", "--simplify-merges"],
                ] {
                    let mut args = vec![cmd, "--boundary"];
                    if cmd == "log" {
                        args.push("--format=%h %p %s");
                    }
                    args.extend_from_slice(extra);
                    args.push("e0..main");
                    agree(root, &args, &format!("boundary hash={hash} graph={graph}"))?;
                }
            }
        }
    }
    Ok(())
}

/// Regression for `QueryWalk::boundary_time`:
/// 1. `--date-order --boundary` on unopened boundary commits (`--first-parent`,
///    `--no-walk`) must give identical ordering with and without a commit-graph.
/// 2. `--author-date-order --boundary --missing=...` must honor `--missing`
///    instead of failing on a missing boundary commit object.
#[test]
fn boundary_time_matches_across_graph_odb_and_missing_commits() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        // s2 (discovered first from m2) has a newer committer date than s1
        // (discovered second from m1), while s1 has a newer author date than s2.
        let stream = "\
commit refs/heads/main
mark :1
author A <a@x.invalid> 100 +0000
committer C <c@x.invalid> 100 +0000
data 2
c0

commit refs/heads/s1
mark :2
author A <a@x.invalid> 250 +0000
committer C <c@x.invalid> 150 +0000
data 2
s1
from :1

commit refs/heads/s2
mark :3
author A <a@x.invalid> 150 +0000
committer C <c@x.invalid> 250 +0000
data 2
s2
from :1

commit refs/heads/main
mark :4
author A <a@x.invalid> 300 +0000
committer C <c@x.invalid> 300 +0000
data 2
m1
from :1
merge :2

commit refs/heads/main
mark :5
author A <a@x.invalid> 400 +0000
committer C <c@x.invalid> 400 +0000
data 2
m2
from :4
merge :3
";
        let ids = import(root, stream.as_bytes())?;
        let queries: [&[&str]; 4] = [
            &[
                "rev-list",
                "--boundary",
                "--date-order",
                "--first-parent",
                "main",
            ],
            &[
                "rev-list",
                "--boundary",
                "--author-date-order",
                "--first-parent",
                "main",
            ],
            &[
                "rev-list",
                "--boundary",
                "--date-order",
                "--no-walk",
                "main",
                "main~1",
            ],
            &[
                "rev-list",
                "--boundary",
                "--author-date-order",
                "--no-walk",
                "main",
                "main~1",
            ],
        ];
        let mut without_graph = Vec::new();
        for args in queries {
            let out = rgit(root, args)?;
            assert!(out.status.success(), "{hash} odb {args:?}: {out:?}");
            without_graph.push(out.stdout);
        }
        git(root, &["commit-graph", "write", "--reachable"])?;
        for (args, expected) in queries.into_iter().zip(&without_graph) {
            let out = rgit(root, args)?;
            assert!(out.status.success(), "{hash} graph {args:?}: {out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(expected),
                "{hash} graph vs odb mismatch for {args:?}"
            );
        }
        // Under `--first-parent --date-order --boundary`, s2 (t=250) must precede
        // s1 (t=150) on both ODB and commit-graph paths.
        let fp_date = String::from_utf8_lossy(&without_graph[0]);
        let s1_pos = fp_date.find(&ids[1]).ok_or("missing s1 boundary")?;
        let s2_pos = fp_date.find(&ids[2]).ok_or("missing s2 boundary")?;
        assert!(s2_pos < s1_pos, "{hash} expected s2 before s1: {fp_date}");

        // Delete loose object for s2 (unpack first so s2 is loose) and verify
        // `--author-date-order --boundary --missing=...` succeeds instead of
        // failing with MissingObject.
        let dir_missing = init(hash)?;
        let root_missing = dir_missing.path();
        let ids_missing = import(root_missing, stream.as_bytes())?;
        // Unpack so we can remove s2 cleanly.
        let pack_dir = root_missing.join(".git/objects/pack");
        for entry in fs::read_dir(&pack_dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "pack") {
                let pack = fs::read(&path)?;
                fs::remove_file(&path)?;
                let idx = path.with_extension("idx");
                if idx.exists() {
                    fs::remove_file(idx)?;
                }
                let mut child = git_command(root_missing)
                    .arg("unpack-objects")
                    .arg("-q")
                    .stdin(std::process::Stdio::piped())
                    .spawn()?;
                child.stdin.take().ok_or("unpack stdin")?.write_all(&pack)?;
                assert!(child.wait()?.success());
            }
        }
        let s2_id = &ids_missing[2];
        fs::remove_file(
            root_missing
                .join(".git/objects")
                .join(&s2_id[..2])
                .join(&s2_id[2..]),
        )?;
        for missing_mode in ["--missing=allow-any", "--missing=print"] {
            for order in ["--author-date-order", "--date-order"] {
                let args = ["rev-list", "--boundary", order, missing_mode, "main"];
                let out = rgit(root_missing, &args)?;
                assert!(out.status.success(), "{hash} {args:?}: {out:?}");
            }
        }
    }
    Ok(())
}

fn ref_scenario(report: &mut Report, hash: &str, storage: &str, seed: u64) -> Result {
    let mut rng = SplitMix64(seed ^ 0x5052_0988_4ef5_0003);
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(
        root,
        &[
            "init",
            "-qb",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            storage,
        ],
    )?;
    let commits = 6 + rng.below(8);
    let mut stream = Vec::new();
    for commit in 0..commits {
        let message = format!("c{commit}\n\nbody {commit}\n");
        write!(
            stream,
            "commit refs/heads/main\nmark :{}\nauthor {} {} +0100\ncommitter Test <t@x.invalid> {} +0000\ndata {}\n{message}\nM 100644 inline f\ndata 2\n{}\n",
            commit + 1,
            ["Ann <ann@x.invalid>", "Bo <bo@y.invalid>"][commit % 2],
            START + commit * 50,
            START + commit * 60,
            message.len(),
            commit % 10,
        )?;
    }
    let ids = import(root, &stream)?;
    // Updates arrive in batches, with packing between some of them, so that
    // a name can be loose, packed or both.
    let mut names = vec!["refs/heads/main".to_owned()];
    for batch in 0..4 {
        let mut input = String::new();
        for nth in 0..12 {
            let id = &ids[rng.below(commits)];
            let name = match rng.below(7) {
                0 => format!("refs/heads/b{batch}{nth}"),
                1 => format!("refs/heads/topic/deep/x{nth}{batch}"),
                2 => format!("refs/remotes/origin/r{batch}-{nth}"),
                3 => format!("refs/tags/v{}.{nth}.{batch}", rng.below(12)),
                4 => format!("refs/notes/n{batch}{nth}"),
                5 => format!("refs/heads-like/h{batch}{nth}"),
                _ => names[rng.below(names.len())].clone(),
            };
            if !input.contains(&format!(" {name} ")) {
                writeln!(input, "update {name} {id}")?;
            }
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let mut child = git_command(root)
            .args(["update-ref", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("stdin")?
            .write_all(input.as_bytes())?;
        assert!(child.wait()?.success());
        let tag = format!("ann{batch}");
        git(
            root,
            &[
                "tag",
                "-a",
                "-m",
                "tag subject\n\ntag body",
                &tag,
                &ids[batch],
            ],
        )?;
        if rng.chance(50) {
            git(
                root,
                &[
                    "tag",
                    "-a",
                    "-m",
                    "it's \"outer\" $x",
                    &format!("{tag}-o"),
                    &tag,
                ],
            )?;
        }
        if rng.chance(60) {
            git(root, &["pack-refs", "--all"])?;
        }
        if rng.chance(30) {
            let gone = names.swap_remove(1 + rng.below(names.len() - 1));
            git(root, &["update-ref", "-d", &gone])?;
        }
    }
    git(root, &["tag", "tree-tag", "HEAD^{tree}"])?;
    git(root, &["tag", "blob-tag", "HEAD:f"])?;
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/heads/main",
        ],
    )?;
    git(
        root,
        &["symbolic-ref", "refs/heads/dangling", "refs/heads/none"],
    )?;
    let label = format!("refs hash={hash} storage={storage} seed={seed}");
    let formats = [
        "%(refname)",
        "%(refname:short) %(objectname:short) %(objecttype)",
        "%(objectname) %(refname) %(*objectname) %(*objecttype)",
        "%(refname:lstrip=2)|%(refname:rstrip=1)|%(symref)|%(symref:short)",
        "%(objectsize) %(tree) %(parent) %(numparent)",
        "%(authorname)|%(authoremail)|%(authordate:unix)|%(committerdate:iso)|%(creatordate:short)",
        "%(taggername) %(taggerdate:raw) %(tag) %(type) %(object)",
        "%(subject)|%(body)|%(contents:lines=1)",
        "%(if)%(symref)%(then)S %(symref)%(else)D%(end) %(refname)",
        "%(align:30,right)%(refname:short)%(end)|%(HEAD)",
        "%(if:equals=commit)%(objecttype)%(then)%(ahead-behind:main)%(end)",
        "%(color:red)%(refname)%(color:reset) %% %00%(refname)",
    ];
    let sorts = [
        "refname",
        "-refname",
        "objectname",
        "-objecttype",
        "creatordate",
        "-committerdate",
        "version:refname",
        "-v:refname",
        "objectsize",
        "refname:short",
        "symref",
        "authorname",
    ];
    let mut queries: Vec<Vec<String>> = Vec::new();
    for _ in 0..30 {
        let mut args = vec!["for-each-ref".to_owned()];
        if rng.chance(85) {
            args.push(format!("--format={}", formats[rng.below(formats.len())]));
        }
        for _ in 0..rng.below(3) {
            args.push(format!("--sort={}", sorts[rng.below(sorts.len())]));
        }
        if rng.chance(30) {
            args.push(format!("--count={}", 1 + rng.below(9)));
        }
        if rng.chance(20) {
            args.push(["--shell", "--perl", "--python", "--tcl"][rng.below(4)].into());
        }
        if rng.chance(10) {
            args.push("--ignore-case".into());
        }
        let id = ids[rng.below(commits)].clone();
        match rng.below(12) {
            0 => args.extend(["--contains".into(), id]),
            1 => args.extend(["--no-contains".into(), id]),
            2 => args.extend(["--merged".into(), id]),
            3 => args.extend(["--no-merged".into(), id]),
            4 => args.extend(["--points-at".into(), id]),
            5 => args.push("--exclude=refs/tags".into()),
            _ => {}
        }
        for _ in 0..rng.below(3) {
            args.push(
                [
                    "refs/heads",
                    "refs/heads/",
                    "refs/heads/topic",
                    "refs/heads/topic/deep/x1*",
                    "refs/tags/v*",
                    "refs/tags/v1.[0-5].*",
                    "refs/remotes/**",
                    "refs/*/ann?",
                    "refs/head",
                    "refs/heads/main",
                    "refs",
                    "REFS/heads",
                    "refs/none",
                    "refs/tags/ann1",
                ][rng.below(14)]
                .into(),
            );
        }
        queries.push(args);
    }
    report.check(dir, &queries, &label)
}

#[test]
fn seeded_ref_queries_match_git_for_both_storages() -> Result {
    let mut report = Report::default();
    for seed in 0..runs(4)? {
        for (hash, storage) in [("sha1", "files"), ("sha256", "files"), ("sha1", "reftable")] {
            if seed % 2 == 0 || hash == "sha1" {
                ref_scenario(&mut report, hash, storage, seed)?;
            }
        }
    }
    report.finish()
}

/// Commit one version of each file, stage a second and leave a third in the
/// worktree, so that every pair of sides differs.
fn diff_scenario(report: &mut Report, hash: &str, seed: u64) -> Result {
    let mut rng = SplitMix64(seed ^ 0x5052_0988_d1ff_0004);
    let dir = init(hash)?;
    let root = dir.path();
    let mut fresh = 0;
    let mut files: Vec<(String, Vec<String>)> = Vec::new();
    for file in 0..16 {
        let name = match file {
            0 => "top.c".to_owned(),
            1 => "sp ace.txt".to_owned(),
            _ => format!("d{}/s{}/f{file}.c", file % 3, file % 2),
        };
        let count = rng.below(70);
        files.push((name, text(&mut rng, count, &mut fresh)));
    }
    for (name, lines) in &files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().ok_or("parent")?)?;
        fs::write(path, bytes(lines, "\n", true))?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "base"])?;
    let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    for stage in 0..2 {
        for (nth, (name, lines)) in files.iter_mut().enumerate() {
            let path = root.join(&*name);
            if !path.is_file() || path.is_symlink() {
                continue;
            }
            match rng.below(16) {
                0..6 => {
                    edit(&mut rng, lines, &mut fresh);
                    let ending = if rng.chance(12) { "\r\n" } else { "\n" };
                    fs::write(path, bytes(lines, ending, !rng.chance(15)))?;
                }
                6 => {
                    // Whitespace alone.
                    let changed: Vec<String> = lines
                        .iter()
                        .map(|line| match rng.below(4) {
                            0 => format!("{line} "),
                            1 => line.replace('\t', "    "),
                            2 => line.replace(' ', "  "),
                            _ => line.clone(),
                        })
                        .collect();
                    fs::write(path, bytes(&changed, "\n", true))?;
                }
                7 => fs::write(path, b"\0binary\n\xff\n".repeat(1 + rng.below(4)))?,
                8 => fs::write(path, b"")?,
                9 => fs::remove_file(path)?,
                10 => {
                    let to = root.join(format!("moved{stage}-{nth}.c"));
                    if rng.chance(50) {
                        edit(&mut rng, lines, &mut fresh);
                        fs::write(&path, bytes(lines, "\n", true))?;
                    }
                    fs::rename(path, to)?;
                }
                11 => {
                    fs::copy(&path, root.join(format!("copied{stage}-{nth}.c")))?;
                    edit(&mut rng, lines, &mut fresh);
                    fs::write(path, bytes(lines, "\n", true))?;
                }
                #[cfg(unix)]
                12 => {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
                }
                #[cfg(unix)]
                13 => {
                    fs::remove_file(&path)?;
                    std::os::unix::fs::symlink("top.c", path)?;
                }
                _ => {}
            }
        }
        if stage == 0 {
            git(root, &["add", "-A"])?;
            if rng.chance(50) {
                let link = format!("160000,{},module", head.trim());
                git(root, &["update-index", "--add", "--cacheinfo", &link])?;
            }
        }
    }
    let label = format!("diff hash={hash} seed={seed}");
    let mut queries: Vec<Vec<String>> = Vec::new();
    for _ in 0..36 {
        let mut args = vec!["diff"];
        args.push(
            [
                "--stat",
                "--stat",
                "--numstat",
                "--shortstat",
                "--dirstat",
                "--stat=60,30,5",
                "--summary",
            ][rng.below(7)],
        );
        args.extend(
            [
                // `w52_read_parity` covers histogram. These files repeat too
                // many lines for it (see docs/compatibility.md).
                None,
                None,
                Some("--patience"),
                Some("--minimal"),
                Some("--diff-algorithm=myers"),
            ][rng.below(5)],
        );
        args.extend(
            [
                None,
                None,
                None,
                Some("-w"),
                Some("-b"),
                Some("--ignore-space-at-eol"),
                Some("--ignore-cr-at-eol"),
                Some("--ignore-blank-lines"),
            ][rng.below(8)],
        );
        args.extend_from_slice(
            [
                &[][..],
                &["--no-renames"],
                &["-M"],
                &["-M30%"],
                &["-C"],
                &["-C", "--find-copies-harder"],
                &["-B"],
            ][rng.below(7)],
        );
        args.extend_from_slice(
            [&[][..], &["--cached"], &["HEAD"], &["--cached", "HEAD"]][rng.below(4)],
        );
        if rng.chance(20) {
            args.extend(["--", "d1", "top.c"]);
        }
        queries.push(args.into_iter().map(str::to_owned).collect());
    }
    report.check(dir, &queries, &label)
}

#[test]
fn seeded_diff_statistics_match_git() -> Result {
    let mut report = Report::default();
    for seed in 0..runs(5)? {
        diff_scenario(
            &mut report,
            if seed % 3 == 2 { "sha256" } else { "sha1" },
            seed,
        )?;
    }
    report.finish()
}
