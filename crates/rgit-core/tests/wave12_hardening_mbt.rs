//! Wave 12 hardening (mbt). Seeded models of the library entry points behind
//! the Wave 12 walks and listings (PWR-1121, PWR-1123, PWR-1124).
//!
//! The oracle for ancestry is a transitive closure computed here from the
//! generated parent lists, never a second walk. The oracle for an object
//! listing is the set of blobs the test wrote, and C Git for the rest.
//! `RGIT_MBT_RUNS` widens the search and `RGIT_MBT_SEED` replays one seed.
use crate::common::{Result, git, git_command};
use rgit_core::{BStr, GraphLimits, Repository, rev_list::RevListOptions};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::Path,
    process::Stdio,
};

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound.max(1) as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

fn seeds(base: u64, default: u64) -> Result<Vec<u64>> {
    if let Ok(seed) = std::env::var("RGIT_MBT_SEED") {
        return Ok(vec![seed.parse()?]);
    }
    let runs = match std::env::var("RGIT_MBT_RUNS") {
        Ok(runs) => runs.parse()?,
        Err(_) => default,
    };
    Ok((0..runs).map(|run| base + run).collect())
}

fn init(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "gc.auto", "0"])?;
    Ok(())
}

fn piped(root: &Path, args: &[&str], stdin: &[u8]) -> Result {
    let mut child = git_command(root).args(args).stdin(Stdio::piped()).spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(stdin)?;
    assert!(child.wait()?.success(), "git {args:?}");
    Ok(())
}

/// A generated history: each commit's parents, all of them older, and its
/// committer date.
struct Dag {
    parents: Vec<Vec<usize>>,
    times: Vec<usize>,
    graph: &'static str,
    ids: Vec<String>,
}

/// Merges of two and three parents that cross each other, unrelated roots
/// and dates that run backwards or collide, under no commit-graph, a full
/// one, one that stops below the newest commits, or a chain of two layers.
fn dag(root: &Path, hash: &str, rng: &mut SplitMix64) -> Result<Dag> {
    init(root, hash)?;
    let commits = 8 + rng.below(40);
    let tied = rng.chance(30);
    let (mut parents, mut times) = (Vec::new(), Vec::new());
    let mut stream = Vec::new();
    for commit in 0..commits {
        let wanted = match rng.below(10) {
            _ if commit == 0 => 0,
            0 if commit > 5 => 0,
            1..4 => 2,
            4 if commit > 3 => 3,
            _ => 1,
        };
        let mut chosen: Vec<usize> = Vec::new();
        for _ in 0..wanted {
            let reach = if rng.chance(85) { 7 } else { commit };
            let parent = commit - 1 - rng.below(commit.min(reach));
            if !chosen.contains(&parent) {
                chosen.push(parent);
            }
        }
        let time = if tied {
            1_700_000_000 + 100 * rng.below(5)
        } else {
            1_700_000_000 + 40 * commit - 7 * rng.below(23)
        };
        let mark = commit + 1;
        let message = mark.to_string();
        writeln!(
            stream,
            "reset refs/heads/work\n\ncommit refs/heads/work\nmark :{mark}\nauthor A <a@a> {} +0000\ncommitter C <c@c> {time} +0000\ndata {}\n{message}",
            1_700_010_000 - mark,
            message.len()
        )?;
        for (nth, parent) in chosen.iter().enumerate() {
            let verb = if nth == 0 { "from" } else { "merge" };
            writeln!(stream, "{verb} :{}", parent + 1)?;
        }
        writeln!(stream, "M 100644 inline file\ndata 2\n{}\n", commit % 7)?;
        if rng.chance(20) {
            writeln!(stream, "reset refs/heads/b{mark}\nfrom :{mark}\n")?;
        }
        parents.push(chosen);
        times.push(time);
    }
    writeln!(stream, "reset refs/heads/main\nfrom :{commits}\n")?;
    let marks = root.join(".git/w12-marks");
    let export = format!("--export-marks={}", marks.display());
    piped(root, &["fast-import", "--quiet", &export], &stream)?;
    let mut ids = vec![String::new(); commits];
    for line in fs::read_to_string(marks)?.lines() {
        let (mark, id) = line.split_once(' ').ok_or("mark row")?;
        let at: usize = mark.trim_start_matches(':').parse()?;
        ids[at - 1] = id.to_owned();
    }
    git(root, &["update-ref", "-d", "refs/heads/work"])?;
    let generation = ["1", "2"][rng.below(2)];
    git(
        root,
        &["config", "commitGraph.generationVersion", generation],
    )?;
    let older = ids[..commits / 2 + 1].join("\n") + "\n";
    let graph = ["none", "reachable", "reachable", "partial", "split"][rng.below(5)];
    match graph {
        "none" => {}
        "reachable" => drop(git(root, &["commit-graph", "write", "--reachable"])?),
        "partial" => piped(
            root,
            &["commit-graph", "write", "--stdin-commits"],
            older.as_bytes(),
        )?,
        _ => {
            piped(
                root,
                &["commit-graph", "write", "--stdin-commits", "--split"],
                older.as_bytes(),
            )?;
            git(
                root,
                &["commit-graph", "write", "--reachable", "--split=no-merge"],
            )?;
        }
    }
    Ok(Dag {
        parents,
        times,
        graph,
        ids,
    })
}

/// Each commit's ancestors, itself included, as a bit set.
fn closure(parents: &[Vec<usize>]) -> Vec<u64> {
    let mut sets: Vec<u64> = Vec::with_capacity(parents.len());
    for (commit, parents) in parents.iter().enumerate() {
        let set = parents
            .iter()
            .fold(1 << commit, |set, &parent| set | sets[parent]);
        sets.push(set);
    }
    sets
}

/// The members of `common` that no other member descends from.
fn best(common: u64, ancestors: &[u64]) -> BTreeSet<usize> {
    let member = |commit: usize| common >> commit & 1 == 1;
    (0..ancestors.len())
        .filter(|&commit| {
            member(commit)
                && !(0..ancestors.len()).any(|other| {
                    other != commit && member(other) && ancestors[other] >> commit & 1 == 1
                })
        })
        .collect()
}

#[test]
fn seeded_merge_bases_and_range_counts_match_a_reachability_model() -> Result {
    for seed in seeds(1_123_500, 4)? {
        for hash in ["sha1", "sha256"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let mut rng = SplitMix64(seed ^ 0x1123_c105_0000_000a);
            let dag = dag(root, hash, &mut rng)?;
            let ancestors = closure(&dag.parents);
            let repo = Repository::discover_history(root)?;
            let limits = GraphLimits::default();
            let commits = dag.ids.len();
            let names = |commits: &BTreeSet<usize>| -> BTreeSet<String> {
                commits
                    .iter()
                    .map(|&commit| dag.ids[commit].clone())
                    .collect()
            };
            for _ in 0..40 {
                let mut pick = || {
                    if rng.chance(50) {
                        commits - 1 - rng.below(commits.min(8))
                    } else {
                        rng.below(commits)
                    }
                };
                let (a, b, c) = (pick(), pick(), pick());
                let label = format!(
                    "seed={seed} hash={hash} graph={} a=c{a} b=c{b} c=c{c}\n  replay: RGIT_MBT_SEED={seed} cargo test -p rgit-core -p rgit-cli --test core_suite wave12_hardening_mbt::seeded_merge_bases\n  parents: {:?}\n  committer dates: {:?}",
                    dag.graph, dag.parents, dag.times
                );
                let name = |commit: usize| BStr::new(dag.ids[commit].as_bytes());

                let expected = names(&best(ancestors[a] & ancestors[b], &ancestors));
                let all = repo.merge_bases(name(a), name(b), limits)?;
                let found: BTreeSet<String> = all.iter().map(ToString::to_string).collect();
                assert_eq!(found, expected, "merge_bases {label}");
                assert_eq!(all.len(), found.len(), "a base twice: {label}");
                let one = repo.merge_base(name(a), name(b), limits)?;
                match one {
                    None => assert!(expected.is_empty(), "merge_base found none: {label}"),
                    Some(id) => assert!(
                        expected.contains(&id.to_string()),
                        "merge_base {id} is not a best common ancestor: {label}"
                    ),
                }

                let merged = ancestors[b] | ancestors[c];
                let expected = names(&best(ancestors[a] & merged, &ancestors));
                let many = repo.merge_bases_many(name(a), &[name(b), name(c)], limits)?;
                let found: BTreeSet<String> = many.iter().map(ToString::to_string).collect();
                assert_eq!(found, expected, "merge_bases_many {label}");

                assert_eq!(
                    repo.is_ancestor(name(a), name(b), limits)?,
                    ancestors[b] >> a & 1 == 1,
                    "is_ancestor {label}"
                );

                let exclude = format!("^{}", dag.ids[b]);
                let range = [name(a), BStr::new(exclude.as_bytes())];
                if let Some(count) =
                    repo.rev_list_count(&range, &RevListOptions::default(), limits)?
                {
                    assert_eq!(
                        count,
                        (ancestors[a] & !ancestors[b]).count_ones() as usize,
                        "rev_list_count a ^b {label}"
                    );
                }
            }
        }
    }
    Ok(())
}

fn numbered(lines: usize, version: usize, salt: usize) -> String {
    (0..lines)
        .map(|line| {
            format!(
                "file {salt} line {line} revision {}\n",
                version * (line % 7)
            )
        })
        .collect()
}

/// Commits of generated files in random storage: loose objects, packs that
/// repeat each other, offset and reference deltas, and loose copies of
/// packed objects. Returns the size of every blob written, by name, and
/// the steps taken.
fn stored_blobs(
    root: &Path,
    hash: &str,
    rng: &mut SplitMix64,
) -> Result<(BTreeMap<String, u64>, Vec<String>)> {
    init(root, hash)?;
    let (mut blobs, mut steps) = (BTreeMap::new(), Vec::new());
    let mut version = 0;
    for _ in 0..2 + rng.below(4) {
        for _ in 0..1 + rng.below(3) {
            version += 1;
            for _ in 0..1 + rng.below(3) {
                let file = rng.below(5);
                let data = match rng.below(10) {
                    0 => Vec::new(),
                    1 => b"\0binary\xff\n".repeat(1 + rng.below(600)),
                    _ => numbered(5 + rng.below(200), version, file).into_bytes(),
                };
                let path = format!("f{file}");
                fs::write(root.join(&path), &data)?;
                // Stored at once: a later write to this path may replace the
                // file before a commit names it.
                let id = git(root, &["hash-object", "-w", &path])?.stdout;
                blobs.insert(String::from_utf8(id)?.trim().to_owned(), data.len() as u64);
            }
            git(root, &["add", "-A", "."])?;
            // A file can get the content it already had.
            git(root, &["commit", "-q", "--allow-empty", "-m", "next"])?;
            steps.push(format!("commit {version}"));
        }
        if rng.chance(30) {
            git(root, &["tag", "-am", "annotated", &format!("v{version}")])?;
        }
        let mut saved = Vec::new();
        if rng.chance(40) {
            for entry in fs::read_dir(root.join(".git/objects"))? {
                let fanout = entry?.path();
                let hex = |name: &std::ffi::OsStr| {
                    name.to_str()
                        .is_some_and(|name| name.bytes().all(|byte| byte.is_ascii_hexdigit()))
                };
                if fanout
                    .file_name()
                    .is_some_and(|name| name.len() == 2 && hex(name))
                    && saved.len() < 3
                    && rng.chance(30)
                {
                    for file in fs::read_dir(&fanout)? {
                        let path = file?.path();
                        saved.push((path.clone(), fs::read(&path)?));
                    }
                }
            }
        }
        let step: &[&str] = match rng.below(7) {
            0 | 1 => &[],
            2 => &["repack", "-qd"],
            3 => &["repack", "-qa"],
            4 => &["repack", "-qad"],
            5 => &["repack", "-qadf", "--depth=40", "--window=8"],
            _ => &["-c", "repack.useDeltaBaseOffset=false", "repack", "-qadf"],
        };
        if !step.is_empty() {
            git(root, step)?;
            steps.push(step.join(" "));
        }
        for (path, bytes) in saved {
            if !path.exists() {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, bytes)?;
                steps.push("restore a loose copy".to_owned());
            }
        }
    }
    Ok((blobs, steps))
}

#[test]
fn seeded_header_scans_report_every_stored_object_once() -> Result {
    const FORMAT: &str = "--batch-check=%(objectname) %(objecttype) %(objectsize)";
    for seed in seeds(1_121_500, 4)? {
        for hash in ["sha1", "sha256"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let mut rng = SplitMix64(seed ^ 0x1121_5ca9_0000_000b);
            let (blobs, steps) = stored_blobs(root, hash, &mut rng)?;
            let label = format!(
                "seed={seed} hash={hash}\n  replay: RGIT_MBT_SEED={seed} cargo test -p rgit-core -p rgit-cli --test core_suite wave12_hardening_mbt::seeded_header_scans\n  steps: {steps:?}"
            );
            let repo = Repository::discover(root)?;
            let scan = |ordered: bool| -> Result<Vec<String>> {
                let mut rows = Vec::new();
                let scanned = repo.scan_object_headers(ordered, &mut |id, info, _| {
                    rows.push(format!("{id} {} {}", info.kind.as_str(), info.size));
                    Ok(())
                })?;
                assert!(scanned, "{label}");
                Ok(rows)
            };
            let ordered = scan(true)?;
            // Each name once, in name order.
            assert!(
                ordered
                    .windows(2)
                    .all(|pair| pair[0][..pair[0].find(' ').unwrap_or(0)]
                        < pair[1][..pair[1].find(' ').unwrap_or(0)]),
                "{label}"
            );
            // The model: every blob written is stored, with its size.
            let listed: BTreeSet<&String> = ordered.iter().collect();
            for (id, size) in &blobs {
                assert!(
                    listed.contains(&format!("{id} blob {size}")),
                    "blob {id} of {size} bytes: {label}"
                );
            }
            // C Git names the trees, commits and tags around them.
            let oracle = git(root, &["cat-file", "--batch-all-objects", FORMAT])?.stdout;
            let oracle: Vec<String> = String::from_utf8(oracle)?
                .lines()
                .map(str::to_owned)
                .collect();
            assert_eq!(ordered, oracle, "{label}");
            let mut unordered = scan(false)?;
            unordered.sort();
            assert_eq!(unordered, ordered, "unordered: {label}");
        }
    }
    Ok(())
}
