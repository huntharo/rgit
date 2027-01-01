//! Seeded model and fault audits for graph counts, blame and ref listing.
//!
//! Each scenario derives every choice from its seed, so a failure names the
//! seed to replay. `RGIT_MBT_RUNS` widens the search locally.
use crate::support::{Result, git, git_command, rgit, same};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
};

pub(crate) struct SplitMix64(pub(crate) u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    pub(crate) fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound.max(1) as u64) as usize
    }

    pub(crate) fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

pub(crate) fn runs(default: u64) -> Result<u64> {
    Ok(std::env::var("RGIT_MBT_RUNS")
        .ok()
        .map(|value| value.parse())
        .transpose()?
        .unwrap_or(default))
}

pub(crate) fn init(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    git(
        dir.path(),
        &["init", "-qb", "main", "--object-format", hash],
    )?;
    git(dir.path(), &["config", "gc.auto", "0"])?;
    Ok(dir)
}

/// Run one fast-import stream and return the ID of every mark, in order.
pub(crate) fn import(root: &Path, stream: &[u8]) -> Result<Vec<String>> {
    let marks = root.join(".git/marks");
    let mut child = git_command(root)
        .arg("fast-import")
        .arg("--quiet")
        .arg(format!("--export-marks={}", marks.display()))
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing fast-import stdin")?
        .write_all(stream)?;
    assert!(child.wait()?.success());
    let mut ids = Vec::new();
    // No file is written when the stream defines no mark.
    for line in fs::read_to_string(marks).unwrap_or_default().lines() {
        let (mark, id) = line.split_once(' ').ok_or("mark row")?;
        let at: usize = mark.trim_start_matches(':').parse()?;
        if ids.len() < at {
            ids.resize(at, String::new());
        }
        ids[at - 1] = id.to_owned();
    }
    Ok(ids)
}

fn overwrite(path: &Path, bytes: &[u8]) -> Result {
    fs::rename(path, path.with_extension("old"))?;
    fs::write(path, bytes)?;
    fs::remove_file(path.with_extension("old"))?;
    Ok(())
}

fn chunk(raw: &[u8], name: &[u8; 4]) -> Result<usize> {
    let entry = raw[8..]
        .as_chunks::<12>()
        .0
        .iter()
        .take(raw[6] as usize)
        .find(|entry| &entry[..4] == name)
        .ok_or("missing graph chunk")?;
    Ok(u64::from_be_bytes(entry[4..].try_into()?) as usize)
}

struct Query {
    args: Vec<String>,
    positive: Vec<usize>,
    negative: Vec<usize>,
    first_parent: bool,
    exclude_first_parent: bool,
    parents: std::ops::RangeInclusive<usize>,
}

/// Brute-force reachability. Exclusions stop the positive traversal.
fn model(dag: &[Vec<usize>], query: &Query) -> usize {
    let walk = |starts: &[usize], limit: usize, stop: &[bool]| {
        let mut seen = vec![false; dag.len()];
        let mut stack = starts.to_vec();
        while let Some(commit) = stack.pop() {
            if stop[commit] || std::mem::replace(&mut seen[commit], true) {
                continue;
            }
            stack.extend(dag[commit].iter().take(limit));
        }
        seen
    };
    let limit = |first: bool| if first { 1 } else { usize::MAX };
    let excluded = walk(
        &query.negative,
        limit(query.exclude_first_parent),
        &vec![false; dag.len()],
    );
    let included = walk(&query.positive, limit(query.first_parent), &excluded);
    (0..dag.len())
        .filter(|&commit| included[commit] && query.parents.contains(&dag[commit].len()))
        .count()
}

fn graph_write(root: &Path, ids: &[String], split: bool, bloom: bool) -> Result {
    let mut command = git_command(root);
    command.args(["commit-graph", "write", "--stdin-commits"]);
    if split {
        command.arg("--split=no-merge");
    }
    if bloom {
        command.arg("--changed-paths");
    }
    let mut child = command.stdin(Stdio::piped()).spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing commit-graph stdin")?
        .write_all(ids.join("\n").as_bytes())?;
    assert!(child.wait()?.success());
    Ok(())
}

fn layer_files(root: &Path) -> Result<Vec<PathBuf>> {
    let info = root.join(".git/objects/info");
    let single = info.join("commit-graph");
    if single.is_file() {
        return Ok(vec![single]);
    }
    let Ok(chain) = fs::read_to_string(info.join("commit-graphs/commit-graph-chain")) else {
        return Ok(Vec::new());
    };
    Ok(chain
        .lines()
        .map(|name| info.join(format!("commit-graphs/graph-{name}.graph")))
        .collect())
}

fn assert_count(root: &Path, dag: &[Vec<usize>], query: &Query, label: &str) -> Result {
    let args: Vec<&str> = query.args.iter().map(String::as_str).collect();
    let out = rgit(root, &args)?;
    assert!(out.status.success(), "{label} {args:?}: {out:?}");
    let expected = format!("{}\n", model(dag, query));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        expected,
        "{label} {args:?}"
    );
    Ok(())
}

/// A random DAG, counted through a random graph layout, then through
/// damaged, truncated, shallow and replaced variants of the same history.
fn count_scenario(hash: &str, seed: u64, large: bool) -> Result {
    let label = format!("count hash={hash} seed={seed} large={large}");
    let mut rng = SplitMix64(seed ^ 0x5050_0004_c0de_0001);
    let dir = init(hash)?;
    let root = dir.path();
    let total = if large {
        4300 + rng.below(400)
    } else {
        12 + rng.below(90)
    };
    let clock = rng.below(3);
    let mut dag: Vec<Vec<usize>> = Vec::with_capacity(total);
    let mut stream = Vec::new();
    for commit in 0..total {
        let mut parents = Vec::new();
        let wanted = match rng.below(100) {
            _ if commit == 0 => 0,
            0..2 => 0,
            2..70 => 1,
            70..92 => 2,
            _ => 3 + rng.below(4),
        };
        while parents.len() < wanted.min(commit) {
            // Prefer recent parents, so long histories stay deep.
            let reach = if rng.chance(80) { 6 } else { commit };
            let parent = commit - 1 - rng.below(reach.min(commit));
            if !parents.contains(&parent) {
                parents.push(parent);
            }
        }
        let date = 1_767_300_000
            + match clock {
                0 => commit * 60,
                1 => 0,
                _ => rng.below(100_000),
            };
        if parents.is_empty() && commit != 0 {
            stream.extend_from_slice(b"reset refs/heads/work\n\n");
        }
        let message = format!("c{commit}");
        write!(
            stream,
            "commit refs/heads/work\nmark :{}\ncommitter Test <test@example.invalid> {date} +0000\ndata {}\n{message}\n",
            commit + 1,
            message.len()
        )?;
        for (nth, parent) in parents.iter().enumerate() {
            let verb = if nth == 0 { "from" } else { "merge" };
            writeln!(stream, "{verb} :{}", parent + 1)?;
        }
        stream.push(b'\n');
        dag.push(parents);
    }
    let mut tips = vec![total - 1];
    for _ in 0..3 {
        tips.push(total - 1 - rng.below(total.min(40)));
    }
    for (nth, tip) in tips.iter().enumerate() {
        let name = if nth == 0 {
            "main".to_owned()
        } else {
            format!("t{nth}")
        };
        writeln!(stream, "reset refs/heads/{name}\nfrom :{}\n", tip + 1)?;
    }
    let ids = import(root, &stream)?;
    assert_eq!(ids.len(), total);
    git(root, &["update-ref", "-d", "refs/heads/work"])?;

    // Leave a fringe above the graph in some runs, as a fetch would.
    let covered = if rng.chance(35) {
        total - 1 - rng.below(8.min(total / 4))
    } else {
        total
    };
    let bloom = rng.chance(40);
    match rng.below(4) {
        0 if !large => {}
        1 => graph_write(root, &ids[..covered], false, bloom)?,
        _ => {
            let base = if large {
                4100 + rng.below(100)
            } else {
                1 + rng.below(covered)
            };
            let mut cuts = vec![base.min(covered)];
            for _ in 0..rng.below(3) {
                cuts.push(cuts[cuts.len() - 1] + rng.below(covered - cuts[cuts.len() - 1] + 1));
            }
            cuts.push(covered);
            cuts.dedup();
            for cut in cuts {
                graph_write(root, &ids[..cut], true, bloom)?;
            }
        }
    }
    let layers = layer_files(root)?;
    if !layers.is_empty() {
        git(root, &["commit-graph", "verify"])?;
    }

    let name = |rng: &mut SplitMix64, commit: usize| -> String {
        match tips.iter().position(|&tip| tip == commit) {
            Some(0) if rng.chance(50) => "main".to_owned(),
            Some(nth @ 1..) if rng.chance(50) => format!("t{nth}"),
            _ => ids[commit].clone(),
        }
    };
    let pick = |rng: &mut SplitMix64| -> usize {
        if rng.chance(60) {
            tips[rng.below(tips.len())]
        } else {
            total - 1 - rng.below(total)
        }
    };
    let mut queries = Vec::new();
    for kind in 0..if large { 8 } else { 14 } {
        let mut query = Query {
            args: vec!["rev-list".to_owned(), "--count".to_owned()],
            positive: Vec::new(),
            negative: Vec::new(),
            first_parent: false,
            exclude_first_parent: false,
            parents: 0..=usize::MAX,
        };
        match rng.below(6) {
            0 => {
                query.args.push("--first-parent".to_owned());
                query.first_parent = true;
            }
            1 => {
                query.args.push("--merges".to_owned());
                query.parents = 2..=usize::MAX;
            }
            2 => {
                query.args.push("--no-merges".to_owned());
                query.parents = 0..=1;
            }
            3 => {
                let low = rng.below(4);
                let high = low + rng.below(3);
                query.args.push(format!("--min-parents={low}"));
                query.args.push(format!("--max-parents={high}"));
                query.parents = low..=high;
            }
            _ => {}
        }
        // The first three stay simple. The fault phase reuses them.
        match if kind < 3 { kind } else { 3 + rng.below(5) } {
            0 | 3 => {
                let tip = if kind == 0 { total - 1 } else { pick(&mut rng) };
                query.args.push(name(&mut rng, tip));
                query.positive.push(tip);
            }
            1 | 4 => {
                let (tip, base) = (pick(&mut rng), pick(&mut rng));
                query.args.push(name(&mut rng, tip));
                query.args.push(format!("^{}", name(&mut rng, base)));
                query.positive.push(tip);
                query.negative.push(base);
                if kind != 1 && rng.chance(30) {
                    query
                        .args
                        .insert(2, "--exclude-first-parent-only".to_owned());
                    query.exclude_first_parent = true;
                }
            }
            2 | 5 => {
                let (tip, base) = (pick(&mut rng), pick(&mut rng));
                query
                    .args
                    .push(format!("{}..{}", name(&mut rng, base), name(&mut rng, tip)));
                query.positive.push(tip);
                query.negative.push(base);
            }
            6 => {
                for _ in 0..2 + rng.below(3) {
                    let tip = pick(&mut rng);
                    query.args.push(name(&mut rng, tip));
                    query.positive.push(tip);
                }
            }
            _ => {
                query.args.push("--all".to_owned());
                query.positive.clone_from(&tips);
            }
        }
        queries.push(query);
    }
    for query in &queries {
        assert_count(root, &dag, query, &label)?;
        // Under wild random committer-date skew (`clock == 2`), C Git's
        // date-ordered walk (`SLOP` / `--exclude-first-parent-only`) can stop
        // negative traversal early and leak excluded commits, whereas rgit and
        // `model` always compute exact parent-edge reachability (ADR 0002).
        if !(clock == 2 && !query.negative.is_empty()) {
            let args: Vec<&str> = query.args.iter().map(String::as_str).collect();
            same(root, &args)?;
        }
    }
    let simple = &queries[..3];

    // Under amended ADR 0002 (lazy query reads), `commit-graph verify` rejects
    // every damaged layer, while ordinary `rev-list --count` validates headers,
    // BASE links, split-layer trailer identities, entry rows (tips and crossings)
    // and visited generation recurrences, passing generation-consistent interior
    // rows as stored (matching C Git). Truncations, chain/missing-layer damage,
    // tip edits and checked header/BASE/split-trailer edits must fall back to ODB.
    let width = if hash == "sha1" { 20 } else { 32 };
    let id_bytes: Vec<Vec<u8>> = ids
        .iter()
        .map(|hex| {
            Ok(rgit_core::ObjectId::from_hex(hex.as_bytes())?
                .as_slice()
                .to_vec())
        })
        .collect::<Result<_>>()?;
    let mut global_commits: Vec<usize> = Vec::new();
    for path in &layers {
        let original = fs::read(path)?;
        let oidl = chunk(&original, b"OIDL")?;
        let data = chunk(&original, b"CDAT")?;
        for oid in original[oidl..data].chunks_exact(width) {
            let commit = id_bytes
                .iter()
                .position(|bytes| bytes.as_slice() == oid)
                .ok_or("commit-graph row commit")?;
            global_commits.push(commit);
        }
    }
    struct GraphFault {
        kind: &'static str,
        bytes: Vec<u8>,
        edited_edge: Option<(usize, u32)>,
        must_odb: bool,
    }
    for path in &layers {
        let original = fs::read(path)?;
        let mut faults = Vec::new();
        // Redirect first parents, which an unverified walk would follow.
        let oidl = chunk(&original, b"OIDL")?;
        let data = chunk(&original, b"CDAT")?;
        let rows = (data - oidl) / width;
        let base_range = chunk(&original, b"BASE")
            .ok()
            .map(|start| start..start + width * original[7] as usize);
        let trailer_start = original.len() - width;
        for _ in 0..3 {
            let mut bad = original.clone();
            let row = rng.below(rows);
            let at = data + row * (width + 16) + width;
            let parent = match rng.below(3) {
                0 => 0x7000_0000_u32,
                1 => 0,
                _ => rng.below(rows) as u32,
            };
            if bad[at..at + 4] == parent.to_be_bytes() {
                bad[at + 3] ^= 1;
            } else {
                bad[at..at + 4].copy_from_slice(&parent.to_be_bytes());
            }
            let new_parent = u32::from_be_bytes(bad[at..at + 4].try_into()?);
            let edited_oid = &original[oidl + row * width..oidl + (row + 1) * width];
            let edited_edge = id_bytes
                .iter()
                .position(|bytes| bytes == edited_oid)
                .map(|commit| (commit, new_parent));
            faults.push(GraphFault {
                kind: "edge",
                bytes: bad,
                edited_edge,
                must_odb: false,
            });
        }
        for _ in 0..3 {
            let mut bad = original.clone();
            let at = rng.below(bad.len());
            bad[at] ^= 1 << rng.below(8);
            let must_odb = at < 8
                || base_range.as_ref().is_some_and(|range| range.contains(&at))
                || (layers.len() > 1 && at >= trailer_start);
            faults.push(GraphFault {
                kind: "flip",
                bytes: bad,
                edited_edge: None,
                must_odb,
            });
        }
        for _ in 0..3 {
            faults.push(GraphFault {
                kind: "cut",
                bytes: original[..rng.below(original.len())].to_vec(),
                edited_edge: None,
                must_odb: true,
            });
        }
        for GraphFault {
            kind,
            bytes: bad,
            edited_edge,
            must_odb,
        } in faults
        {
            overwrite(path, &bad)?;
            let verify = rgit(root, &["commit-graph", "verify"])?;
            assert!(
                !verify.status.success(),
                "{label} {kind} {path:?}: commit-graph verify accepted damaged layer"
            );
            for query in simple {
                let is_tip = edited_edge.is_some_and(|(commit, _)| {
                    query.positive.contains(&commit) || query.negative.contains(&commit)
                });
                let fault_label = format!("{label} {kind} {path:?}");
                if must_odb || is_tip {
                    assert_count(root, &dag, query, &fault_label)?;
                } else {
                    let args: Vec<&str> = query.args.iter().map(String::as_str).collect();
                    let out = rgit(root, &args)?;
                    assert!(out.status.success(), "{fault_label} {args:?}: {out:?}");
                    let expected = format!("{}\n", model(&dag, query));
                    let actual = String::from_utf8_lossy(&out.stdout);
                    if actual != expected {
                        // Bypassing the damaged commit-graph must recover the
                        // exact ODB reachability count.
                        let mut no_graph = vec!["-c", "core.commitGraph=false"];
                        no_graph.extend_from_slice(&args);
                        let recovered = rgit(root, &no_graph)?;
                        assert!(
                            recovered.status.success(),
                            "{fault_label} {no_graph:?}: {recovered:?}"
                        );
                        assert_eq!(
                            String::from_utf8_lossy(&recovered.stdout),
                            expected,
                            "{fault_label} {no_graph:?}"
                        );
                        if let Some((commit, new_parent)) = edited_edge {
                            let mut edited = dag.clone();
                            if new_parent == 0x7000_0000 {
                                edited[commit].clear();
                            } else if let Some(&target) = global_commits.get(new_parent as usize) {
                                if edited[commit].is_empty() {
                                    edited[commit].push(target);
                                } else {
                                    edited[commit][0] = target;
                                }
                            }
                            let edited_expected = format!("{}\n", model(&edited, query));
                            assert_eq!(
                                actual, edited_expected,
                                "{fault_label} {args:?}: rgit={actual:?} model={expected:?} edited_model={edited_expected:?}"
                            );
                        } else {
                            assert!(
                                actual.trim().parse::<usize>().is_ok(),
                                "{fault_label} {args:?}: non-numeric count {actual:?}"
                            );
                        }
                        if !(clock == 2 && !query.negative.is_empty()) {
                            let theirs = git_command(root).args(&args).output()?;
                            assert!(
                                theirs.status.success() && out.stdout == theirs.stdout,
                                "{fault_label} {args:?}: rgit={actual:?} model={expected:?} git={theirs:?}"
                            );
                        }
                    }
                }
            }
        }
        overwrite(path, &original)?;
    }
    if layers.len() > 1 {
        let chain = root.join(".git/objects/info/commit-graphs/commit-graph-chain");
        let original = fs::read(&chain)?;
        let text = String::from_utf8(original.clone())?;
        let first = text.lines().next().ok_or("chain row")?;
        for bad in [
            String::new(),
            format!("{text}{first}\n"),
            format!("{}\n", "0".repeat(width * 2)),
            text.lines().rev().map(|line| format!("{line}\n")).collect(),
            text[..text.len() / 2].to_owned(),
        ] {
            overwrite(&chain, bad.as_bytes())?;
            for query in simple {
                assert_count(root, &dag, query, &format!("{label} chain {bad:?}"))?;
            }
        }
        overwrite(&chain, &original)?;
        let top = &layers[layers.len() - 1];
        let saved = fs::read(top)?;
        fs::remove_file(top)?;
        for query in simple {
            assert_count(root, &dag, query, &format!("{label} missing layer"))?;
        }
        fs::write(top, saved)?;
    }

    // A shallow boundary and a replacement both override graph edges.
    let children: Vec<usize> = (0..total).filter(|&c| !dag[c].is_empty()).collect();
    if let Some(&cut) = children.get(rng.below(children.len())) {
        let mut shallow = dag.clone();
        shallow[cut].clear();
        fs::write(root.join(".git/shallow"), format!("{}\n", ids[cut]))?;
        for query in simple {
            assert_count(root, &shallow, query, &format!("{label} shallow {cut}"))?;
            if !(clock == 2 && !query.negative.is_empty()) {
                let args: Vec<&str> = query.args.iter().map(String::as_str).collect();
                same(root, &args)?;
            }
        }
        fs::remove_file(root.join(".git/shallow"))?;

        let mut parent = rng.below(cut);
        let mut replaced = dag.clone();
        if dag[cut] == [parent] {
            if cut > 1 {
                parent = (parent + 1) % cut;
                replaced[cut] = vec![parent];
                git(root, &["replace", "--graft", &ids[cut], &ids[parent]])?;
            } else {
                replaced[cut].clear();
                git(root, &["replace", "--graft", &ids[cut]])?;
            }
        } else {
            replaced[cut] = vec![parent];
            git(root, &["replace", "--graft", &ids[cut], &ids[parent]])?;
        }
        for query in simple {
            // A replaced commit keeps its name but lists the new parent.
            assert_count(root, &replaced, query, &format!("{label} replace {cut}"))?;
            if !(clock == 2 && !query.negative.is_empty()) {
                let args: Vec<&str> = query.args.iter().map(String::as_str).collect();
                same(root, &args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn seeded_graph_counts_match_the_reachability_model() -> Result {
    let runs = runs(3)?;
    for hash in ["sha1", "sha256"] {
        for seed in 0..runs {
            count_scenario(hash, seed, false)?;
        }
    }
    // One history large enough to count beside its verification.
    for seed in 0..runs.div_ceil(3) {
        count_scenario(if seed % 2 == 0 { "sha1" } else { "sha256" }, seed, true)?;
    }
    Ok(())
}

/// Regression for SHA-1 seed 5 (`large=false`): redirecting an interior row's
/// parent in a split commit-graph layer to another parent with identical
/// generation level and corrected commit date passes the lazy ADR 0002 checks
/// and matches C Git's reading, while `commit-graph verify` rejects the file
/// and `core.commitGraph=false` recovers the object count.
#[test]
fn split_graph_interior_edge_fault_follows_adr_0002() -> Result {
    count_scenario("sha1", 5, false)
}

/// A long history of one file that moves between nested directories.
/// The run is long enough for blame to resolve its trees ahead of the walk.
fn blame_scenario(hash: &str, seed: u64, commits: usize) -> Result {
    let label = format!("blame hash={hash} seed={seed} commits={commits}");
    let mut rng = SplitMix64(seed ^ 0x5050_0004_b1a3_0002);
    let dir = init(hash)?;
    let root = dir.path();
    let homes = [
        "deep/er/and/deeper/file.txt",
        "deep/er/moved.txt",
        "top.txt",
        "other/tree/of/some/depth/file.txt",
        "deep/er/and/back.txt",
    ];
    let mut home = rng.below(homes.len());
    let mut lines: Vec<String> = (0..24).map(|line| format!("seed line {line}")).collect();
    let mut stream = Vec::new();
    let mut fresh = 0;
    fn blob(lines: &[String], path: &str, stream: &mut Vec<u8>) -> Result {
        let text = lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        write!(
            stream,
            "M 100644 inline {path}\ndata {}\n{text}",
            text.len()
        )?;
        Ok(())
    }
    // One side branch merges back, which ends a look-ahead run.
    let fork = commits / 2 + rng.below(commits / 4);
    for commit in 0..commits {
        if commit == fork {
            write!(
                stream,
                "commit refs/heads/side\ncommitter Test <test@example.invalid> {} +0000\ndata 4\nside\nfrom refs/heads/main\nM 100644 inline side.txt\ndata 5\nside\n\n",
                1_767_300_000 + commit * 60 + 30
            )?;
        }
        let message = format!("c{commit}");
        write!(
            stream,
            "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\ndata {}\n{message}\n",
            1_767_300_000 + commit * 60,
            message.len()
        )?;
        if commit == fork + 3 {
            stream.extend_from_slice(b"merge refs/heads/side\n");
        }
        if commit == 0 {
            blob(&lines, homes[home], &mut stream)?;
        } else if rng.chance(2) {
            // Move, sometimes with an edit that keeps the file similar.
            let next = (home + 1 + rng.below(homes.len() - 1)) % homes.len();
            writeln!(stream, "R {} {}", homes[home], homes[next])?;
            home = next;
            if rng.chance(50) {
                let at = rng.below(lines.len());
                fresh += 1;
                lines[at] = format!("moved {fresh}");
                blob(&lines, homes[home], &mut stream)?;
            }
        } else if rng.chance(45) {
            fresh += 1;
            let at = rng.below(lines.len());
            match rng.below(3) {
                0 => lines[at] = format!("edit {fresh}"),
                1 => lines.insert(at, format!("insert {fresh}")),
                _ if lines.len() > 8 => drop(lines.remove(at)),
                _ => lines.push(format!("append {fresh}")),
            }
            blob(&lines, homes[home], &mut stream)?;
        } else {
            let text = format!("unrelated {commit}\n");
            write!(
                stream,
                "M 100644 inline deep/er/noise.txt\ndata {}\n{text}",
                text.len()
            )?;
        }
        stream.push(b'\n');
    }
    import(root, &stream)?;
    git(root, &["reset", "-q", "--hard", "main"])?;
    let path = homes[home];
    for graph in [
        &["commit-graph", "write", "--reachable"][..],
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    ] {
        git(root, graph)?;
        for args in [
            &["blame", "--line-porcelain", "HEAD", "--", path][..],
            &["blame", "-s", "--", path],
        ] {
            let expected = git(root, args)?;
            let out = rgit(root, args)?;
            assert!(out.status.success(), "{label} {args:?}: {out:?}");
            assert!(
                out.stdout == expected.stdout,
                "{label} {args:?} {graph:?} differs from git"
            );
        }
    }
    Ok(())
}

#[test]
fn seeded_blame_follows_nested_and_moved_paths() -> Result {
    let runs = runs(1)?;
    for seed in 0..runs {
        blame_scenario("sha1", seed, 60 + (seed as usize % 5) * 40)?;
        blame_scenario("sha256", seed, 2500)?;
    }
    Ok(())
}

/// Random loose, packed, peeled and symbolic refs, listed at each step of
/// an interleaved writer. The reader must match C Git in every state.
fn ref_scenario(hash: &str, seed: u64) -> Result {
    let label = format!("refs hash={hash} seed={seed}");
    let mut rng = SplitMix64(seed ^ 0x5050_0004_4ef5_0003);
    let dir = init(hash)?;
    let root = dir.path();
    let mut commits = Vec::new();
    for commit in 0..5 {
        git(
            root,
            &["commit", "-q", "--allow-empty", "-m", &format!("c{commit}")],
        )?;
        commits.push(String::from_utf8(
            git(root, &["rev-parse", "HEAD"])?.stdout,
        )?);
    }
    let listings: [&[&str]; 7] = [
        &["for-each-ref"],
        &[
            "for-each-ref",
            "--format=%(refname) %(objecttype) %(objectname) %(*objecttype) %(*objectname) %(symref)",
        ],
        &["for-each-ref", "--sort=-refname", "refs/tags"],
        &["for-each-ref", "--count=3", "--format=%(refname:short)"],
        &["for-each-ref", "refs/heads/dir/", "refs/remotes"],
        &["show-ref"],
        &["show-ref", "--dereference", "--tags"],
    ];
    let check = |step: &str| -> Result {
        for args in listings {
            let expected = git_command(root).args(args).output()?;
            let out = rgit(root, args)?;
            assert_eq!(
                out.status.code(),
                expected.status.code(),
                "{label} {step} {args:?}: {out:?}"
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&expected.stdout),
                "{label} {step} {args:?}"
            );
        }
        Ok(())
    };
    let mut names: Vec<String> = Vec::new();
    for step in 0..24 {
        let id = commits[rng.below(commits.len())].trim().to_owned();
        let nth = step;
        let step = match rng.below(9) {
            0 | 1 => {
                let name = [
                    format!("refs/heads/b{nth}"),
                    format!("refs/heads/dir/b{nth}"),
                    format!("refs/remotes/origin/r{nth}"),
                    format!("refs/notes/n{nth}"),
                ][rng.below(4)]
                .clone();
                git(root, &["update-ref", &name, &id])?;
                names.push(name);
                format!("{step} create")
            }
            2 => {
                git(root, &["tag", &format!("light{nth}"), &id])?;
                names.push(format!("refs/tags/light{nth}"));
                format!("{step} tag")
            }
            3 => {
                let name = format!("ann{nth}");
                git(root, &["tag", "-a", "-m", "annotated", &name, &id])?;
                if rng.chance(50) {
                    // A tag of a tag peels through both.
                    git(
                        root,
                        &["tag", "-a", "-m", "outer", &format!("{name}-outer"), &name],
                    )?;
                    names.push(format!("refs/tags/{name}-outer"));
                }
                names.push(format!("refs/tags/{name}"));
                format!("{step} annotated")
            }
            4 => {
                let target = match names.get(rng.below(names.len())) {
                    Some(name) if rng.chance(80) => name.clone(),
                    _ => "refs/heads/unborn".to_owned(),
                };
                git(
                    root,
                    &["symbolic-ref", &format!("refs/heads/sym{nth}"), &target],
                )?;
                names.push(format!("refs/heads/sym{nth}"));
                format!("{step} symref")
            }
            5 => {
                let args: &[&str] = if rng.chance(50) {
                    &["pack-refs", "--all"]
                } else {
                    &["pack-refs", "--all", "--no-prune"]
                };
                git(root, args)?;
                format!("{step} pack")
            }
            6 if !names.is_empty() => {
                // Overwrite, leaving a loose value above any packed one.
                let name = names[rng.below(names.len())].clone();
                if name.starts_with("refs/heads/b") || name.starts_with("refs/remotes") {
                    git(root, &["update-ref", &name, &id])?;
                }
                format!("{step} update")
            }
            7 if !names.is_empty() => {
                let name = names.swap_remove(rng.below(names.len()));
                if name.contains("/sym") {
                    git(root, &["symbolic-ref", "-d", &name])?;
                } else {
                    git(root, &["update-ref", "-d", &name])?;
                }
                format!("{step} delete")
            }
            _ => {
                // A writer stopped part-way: its locks hold candidate
                // values that no reader may publish.
                let packed = root.join(".git/packed-refs");
                let lock = root.join(".git/packed-refs.lock");
                fs::write(
                    &lock,
                    format!("{id} refs/heads/from-packed-lock\n{id} refs/heads/main\n"),
                )?;
                let loose = root.join(".git/refs/heads/pending.lock");
                fs::write(&loose, format!("{id}\n"))?;
                check(&format!("{step} locks held"))?;
                fs::remove_file(lock)?;
                fs::remove_file(loose)?;
                if packed.is_file() {
                    // A reader between a writer's update and the next
                    // pack sees one name both packed and loose. Loose wins.
                    let text = fs::read_to_string(&packed)?;
                    if let Some(row) = text.lines().find(|row| row.contains(" refs/heads/b")) {
                        let (_, name) = row.split_once(' ').ok_or("packed row")?;
                        let file = root.join(".git").join(name);
                        if !file.exists() {
                            fs::write(&file, format!("{id}\n"))?;
                            check(&format!("{step} packed and loose"))?;
                            fs::remove_file(file)?;
                        }
                    }
                }
                format!("{step} interleaved")
            }
        };
        check(&step)?;
    }
    Ok(())
}

/// Git reports the end of a symbolic chain as a listed reference's target
/// and as the current branch. It leaves a symbolic reference whose chain
/// ends at a missing name out of every listing.
#[test]
fn symbolic_chains_and_dangling_targets_list_as_git() -> Result {
    for (hash, storage) in [("sha1", "files"), ("sha256", "files"), ("sha1", "reftable")] {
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
        git(root, &["commit", "-q", "--allow-empty", "-m", "base"])?;
        git(root, &["tag", "-a", "-m", "note", "v1"])?;
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        for (name, target) in [
            ("refs/heads/s1", "refs/heads/main"),
            ("refs/heads/s2", "refs/heads/s1"),
            ("refs/heads/s3", "refs/heads/s2"),
            ("refs/remotes/origin/HEAD", "refs/heads/s2"),
            ("refs/tags/alias", "refs/tags/v1"),
            ("refs/tags/alias2", "refs/tags/alias"),
            ("refs/heads/gone", "refs/heads/missing"),
            ("refs/heads/gone2", "refs/heads/gone"),
            ("refs/remotes/up/HEAD", "refs/remotes/up/deleted"),
            ("refs/tags/lost", "refs/tags/missing"),
            ("refs/heads/loop1", "refs/heads/loop2"),
            ("refs/heads/loop2", "refs/heads/loop1"),
        ] {
            git(root, &["symbolic-ref", name, target])?;
        }
        // The current branch is first a plain branch, then a chain of three.
        for head in ["refs/heads/main", "refs/heads/s3"] {
            git(root, &["symbolic-ref", "HEAD", head])?;
            for args in [
                &["for-each-ref"][..],
                &[
                    "for-each-ref",
                    "--format=%(HEAD)%(refname) [%(symref)] [%(symref:short)] [%(symref:lstrip=2)]",
                ],
                &[
                    "for-each-ref",
                    "--sort=symref",
                    "--format=%(refname) %(symref)",
                ],
                &["for-each-ref", "--format=%(refname)", "refs/heads/gone*"],
                &["show-ref"],
                &["branch"],
                &["branch", "-a"],
                &["branch", "-r"],
                &["branch", "-vv"],
                &["branch", "--format=%(HEAD) %(refname) [%(symref)]"],
                &[
                    "branch",
                    "-a",
                    "--format=%(refname:short) -> %(symref:short)",
                ],
                &["tag", "--format=%(refname) [%(symref)] %(objecttype)"],
            ] {
                let expected = git_command(root).args(args).output()?;
                let out = rgit(root, args)?;
                assert_eq!(
                    (out.status.code(), String::from_utf8_lossy(&out.stdout)),
                    (
                        expected.status.code(),
                        String::from_utf8_lossy(&expected.stdout)
                    ),
                    "{hash} {storage} HEAD={head} {args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }
    Ok(())
}

/// A listing that took its `packed-refs` snapshot before another writer
/// packed, created, moved and deleted references still lists every
/// reference the writer left alone exactly once, with its value. A
/// reference the writer touched appears in its old or its new state.
#[cfg(debug_assertions)]
#[test]
fn ref_listings_cross_concurrent_packing_and_updates() -> Result {
    use crate::lifecycle_support::crash::Paused;
    use std::process::Command;

    const FORMAT: &str = "--format=%(refname) %(objectname) %(*objectname) %(symref)";
    fn rows(out: &[u8]) -> Result<Vec<String>> {
        Ok(std::str::from_utf8(out)?
            .lines()
            .map(str::to_owned)
            .collect())
    }
    fn name(row: &str) -> &str {
        row.split(' ').next().unwrap_or(row)
    }
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        for commit in 0..3 {
            git(
                root,
                &["commit", "-q", "--allow-empty", "-m", &format!("c{commit}")],
            )?;
        }
        git(root, &["tag", "-a", "-m", "note", "packed-tag", "HEAD~1"])?;
        for branch in 0..4 {
            let at = format!("HEAD~{}", branch % 3);
            git(root, &["branch", &format!("packed/b{branch}"), &at])?;
        }
        git(root, &["pack-refs", "--all", "--prune"])?;
        for branch in 0..4 {
            let at = format!("HEAD~{}", branch % 3);
            git(root, &["branch", &format!("loose/b{branch}"), &at])?;
        }
        git(root, &["tag", "-a", "-m", "note", "loose-tag", "HEAD"])?;
        git(
            root,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/loose/b1"],
        )?;
        // Packed and loose at once, with the loose value newer.
        git(root, &["update-ref", "refs/heads/packed/b0", "HEAD~1"])?;
        for round in 0..4 {
            if round == 3 {
                // Packed at one value and loose at a newer one.
                git(root, &["pack-refs", "--all", "--prune"])?;
                git(root, &["update-ref", "refs/heads/packed/b0", "HEAD"])?;
            }
            let before = rows(&git(root, &["for-each-ref", FORMAT])?.stdout)?;
            let mut read = Command::new(env!("CARGO_BIN_EXE_rgit"));
            read.arg("-C").arg(root).args(["for-each-ref", FORMAT]);
            let paused = Paused::spawn(&mut read, "inspect.refs-snapshot")?;
            let touched: &[&str] = match round {
                0 => {
                    git(root, &["pack-refs", "--all", "--prune"])?;
                    &[]
                }
                1 => {
                    git(root, &["update-ref", "refs/heads/new/r1", "HEAD~1"])?;
                    git(root, &["update-ref", "-d", "refs/heads/loose/b3"])?;
                    git(root, &["pack-refs", "--all", "--prune"])?;
                    &["refs/heads/new/r1", "refs/heads/loose/b3"]
                }
                3 => {
                    git(root, &["update-ref", "-d", "refs/heads/packed/b0"])?;
                    &["refs/heads/packed/b0"]
                }
                _ => {
                    git(root, &["update-ref", "refs/heads/packed/b2", "HEAD"])?;
                    git(root, &["update-ref", "-d", "refs/heads/packed/b1"])?;
                    &["refs/heads/packed/b2", "refs/heads/packed/b1"]
                }
            };
            let out = paused.release()?;
            assert!(out.status.success(), "{hash} round {round}: {out:?}");
            let listed = rows(&out.stdout)?;
            let after = rows(&git(root, &["for-each-ref", FORMAT])?.stdout)?;
            let label = format!("{hash} round {round}: {listed:?}");
            assert!(
                listed
                    .windows(2)
                    .all(|pair| name(&pair[0]) < name(&pair[1])),
                "{label}"
            );
            let untouched = |rows: &[String]| -> Vec<String> {
                rows.iter()
                    .filter(|row| !touched.contains(&name(row)))
                    .cloned()
                    .collect()
            };
            assert_eq!(untouched(&listed), untouched(&before), "{label}");
            assert_eq!(untouched(&before), untouched(&after), "{label}");
            for row in listed.iter().filter(|row| touched.contains(&name(row))) {
                assert!(
                    before.contains(row) || after.contains(row),
                    "{row}: {label}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn seeded_ref_listings_match_git_in_every_writer_state() -> Result {
    for hash in ["sha1", "sha256"] {
        for seed in 0..runs(2)? {
            ref_scenario(hash, seed)?;
        }
    }
    Ok(())
}

/// Regression for widened-seed `ref_scenario`: deleting earlier refs must not
/// cause subsequent tag creations (`ann*`/`light*`) to collide with existing tags.
#[test]
fn ref_scenario_widened_seeds_never_collide_tag_names() -> Result {
    for seed in [2_u64, 5, 11] {
        ref_scenario("sha1", seed)?;
    }
    Ok(())
}

/// Flip seeded bytes of the only pack. A reader may fail, or may print
/// exactly what the intact pack gives. It may never print anything else.
#[test]
fn damaged_packs_fail_closed_for_diff_and_blame() -> Result {
    for (hash, seed) in [("sha1", 0_u64), ("sha256", 1)] {
        let mut rng = SplitMix64(seed ^ 0x5050_0004_fa17_0004);
        let dir = init(hash)?;
        let root = dir.path();
        let mut stream = Vec::new();
        let mut lines: Vec<String> = (0..40).map(|line| format!("line {line}")).collect();
        for commit in 0..40 {
            let at = rng.below(lines.len());
            lines[at] = format!("edit {commit}");
            let text = lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>();
            let message = format!("c{commit}");
            write!(
                stream,
                "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\ndata {}\n{message}\nM 100644 inline dir/file.txt\ndata {}\n{text}\n",
                1_767_300_000 + commit * 60,
                message.len(),
                text.len()
            )?;
        }
        import(root, &stream)?;
        git(root, &["reset", "-q", "--hard", "main"])?;
        git(root, &["repack", "-adq", "--depth=20", "--window=20"])?;
        let pack = fs::read_dir(root.join(".git/objects/pack"))?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
            .ok_or("pack")?;
        let commands: [&[&str]; 4] = [
            &["blame", "--line-porcelain", "HEAD", "--", "dir/file.txt"],
            &["diff", "HEAD~20", "HEAD"],
            &["diff", "--stat", "HEAD~35", "HEAD~5"],
            &["rev-list", "--count", "HEAD"],
        ];
        let mut intact = Vec::new();
        for args in commands {
            same(root, args)?;
            intact.push(rgit(root, args)?.stdout);
        }
        let original = fs::read(&pack)?;
        let width = if hash == "sha1" { 20 } else { 32 };
        let mut refused = 0;
        for fault in 0..runs(24)? {
            let mut bad = original.clone();
            // Stay inside the object records. The header and trailer have
            // their own checks.
            let at = 12 + rng.below(bad.len() - 12 - width);
            bad[at] ^= 1 << rng.below(8);
            overwrite(&pack, &bad)?;
            for (args, intact) in commands.iter().zip(&intact) {
                let out = rgit(root, args)?;
                if out.status.success() {
                    assert!(
                        &out.stdout == intact,
                        "hash={hash} fault={fault} at={at} {args:?}: wrong answer"
                    );
                } else {
                    refused += 1;
                    assert_eq!(out.status.code(), Some(128), "{args:?}: {out:?}");
                }
            }
        }
        overwrite(&pack, &original)?;
        // The sweep must reach objects these commands read.
        assert!(refused > 0, "hash={hash}: no fault was observed");
    }
    Ok(())
}

/// Anchored I/O of one fresh process: `[lstat, open_read, sub, scan]`.
#[cfg(debug_assertions)]
fn io(root: &Path, args: &[&str]) -> Result<[usize; 4]> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("RGIT_TEST_COUNT_IO", "1")
        .output()?;
    assert!(out.status.success(), "{args:?}: {out:?}");
    let mut counts = [0; 4];
    for line in std::str::from_utf8(&out.stderr)?.lines() {
        if let Some(record) = line.strip_prefix("rgit-test-io ") {
            let slot = match record.split_once(' ').ok_or("missing IO weight")?.0 {
                "lstat" => 0,
                "open_read" => 1,
                "sub" => 2,
                "scan" => 3,
                _ => continue,
            };
            counts[slot] += 1;
        }
    }
    Ok(counts)
}

/// `files` tracked files in eight directories, checked out with stat data
/// old enough that no entry is racily clean.
#[cfg(debug_assertions)]
fn checkout(files: usize) -> Result<tempfile::TempDir> {
    let dir = init("sha1")?;
    let root = dir.path();
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(root.join(".git/config"))?,
        "[rgit]\n\tapfsGenCache = never"
    )?;
    let mut stream = b"commit refs/heads/main\ncommitter Test <test@example.invalid> 1767300000 +0000\ndata 4\nbase\n".to_vec();
    for file in 0..files {
        let text = format!("file {file}\nsecond line\n");
        write!(
            stream,
            "M 100644 inline d{}/sub/f{file:05}.txt\ndata {}\n{text}",
            file % 8,
            text.len()
        )?;
    }
    stream.push(b'\n');
    import(root, &stream)?;
    git(root, &["reset", "-q", "--hard", "main"])?;
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    for file in 0..files {
        fs::File::options()
            .write(true)
            .open(root.join(format!("d{}/sub/f{file:05}.txt", file % 8)))?
            .set_modified(old)?;
    }
    git(root, &["update-index", "--refresh"])?;
    Ok(dir)
}

/// A clean worktree diff stats each tracked file once and opens none. A
/// staged diff never touches the worktree. Neither rescans as files grow.
#[cfg(debug_assertions)]
#[test]
fn diff_stat_io_is_linear_in_tracked_files_and_never_reads_clean_ones() -> Result {
    let mut rows = Vec::new();
    for files in [64, 128, 256] {
        let dir = checkout(files)?;
        let root = dir.path();
        for args in [&["diff", "--stat"][..], &["diff", "--cached", "--stat"]] {
            same(root, args)?;
        }
        let clean = io(root, &["diff", "--stat"])?;
        let cached = io(root, &["diff", "--cached", "--stat"])?;
        for file in [0, files / 2, files - 1] {
            fs::write(
                root.join(format!("d{}/sub/f{file:05}.txt", file % 8)),
                format!("file {file}\nchanged line\n"),
            )?;
        }
        git(root, &["add", "d0/sub/f00000.txt"])?;
        for args in [&["diff", "--stat"][..], &["diff", "--cached", "--stat"]] {
            same(root, args)?;
        }
        let dirty = io(root, &["diff", "--stat"])?;
        let staged = io(root, &["diff", "--cached", "--stat"])?;
        rows.push([clean, cached, dirty, staged]);
    }
    eprintln!("diff --stat io [lstat, open_read, sub, scan] by size: {rows:?}");
    let [small, _, large] = rows[..] else {
        return Err("three sizes".into());
    };
    let [clean, cached, dirty, staged] = large;
    let [clean0, cached0, dirty0, staged0] = small;
    // One stat per tracked file, and no more than a second look at each.
    assert!(clean[0] >= 256 && clean[0] <= 4 * 256, "{clean:?}");
    assert!(clean[0] <= 4 * clean0[0] + 64, "{clean0:?} -> {clean:?}");
    // Clean files are never opened: opens do not grow with the tree.
    assert!(clean[1] <= clean0[1] + 4, "{clean0:?} -> {clean:?}");
    // Two changed files remain unstaged. Reading them and their attribute
    // files costs the same at every size.
    assert!(dirty[1] <= clean[1] + 24, "{clean:?} -> {dirty:?}");
    assert!(dirty[1] <= dirty0[1] + 4, "{dirty0:?} -> {dirty:?}");
    // The staged comparison is independent of the worktree size.
    for slot in 0..4 {
        assert!(
            cached[slot] <= cached0[slot] + 4,
            "{cached0:?} -> {cached:?}"
        );
        assert!(
            staged[slot] <= staged0[slot] + 4,
            "{staged0:?} -> {staged:?}"
        );
    }
    assert!(cached[0] <= 64 && staged[0] <= 64, "{cached:?} {staged:?}");
    Ok(())
}

/// Blame places a change that can slide through repeated lines by
/// indentation, as `diff` does.
#[test]
fn seeded_blame_of_sliding_changes_matches_git() -> Result {
    for seed in 0..runs(24)? {
        let mut rng = SplitMix64(seed ^ 0x5050_0004_51de_000a);
        let dir = init("sha1")?;
        let root = dir.path();
        let mut fresh = 0;
        let mut lines = text(&mut rng, 40, &mut fresh);
        let mut stream = Vec::new();
        for commit in 0..6 {
            if commit > 0 {
                edit(&mut rng, &mut lines, &mut fresh);
            }
            let data = bytes(&lines, "\n", true);
            write!(
                stream,
                "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\ndata 1\n{commit}\nM 100644 inline f.c\ndata {}\n",
                1_767_300_000 + commit,
                data.len()
            )?;
            stream.extend_from_slice(&data);
            stream.push(b'\n');
        }
        import(root, &stream)?;
        for args in [
            &["blame", "-s", "main", "--", "f.c"][..],
            &["blame", "-s", "-w", "main", "--", "f.c"],
            &["blame", "-s", "--minimal", "main", "--", "f.c"],
        ] {
            let expected = git_command(root).args(args).output()?;
            let out = rgit(root, args)?;
            assert!(
                out.status.code() == expected.status.code() && out.stdout == expected.stdout,
                "seed={seed} {args:?}\n--- git\n{}--- rgit\n{}{}",
                String::from_utf8_lossy(&expected.stdout),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    Ok(())
}

/// The added function can start at its own first line or at the blank line
/// and brace before it. Git picks the split by indentation.
#[test]
fn line_history_places_a_sliding_change_by_indentation() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    let function = |name: &str| format!("int {name}(void)\n{{\n\treturn 0;\n}}\n\n");
    let [one, two, three] = ["one", "two", "three"].map(function);
    for (text, message) in [
        (format!("{one}{three}"), "first"),
        (format!("{one}{two}{three}"), "second"),
    ] {
        fs::write(root.join("f.c"), text)?;
        git(root, &["add", "f.c"])?;
        git(root, &["commit", "-qm", message])?;
    }
    let args = ["log", "--format=%s", "-L1,15:f.c"];
    let expected = git(root, &args)?;
    let out = rgit(root, &args)?;
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&expected.stdout)
    );
    let patch = String::from_utf8_lossy(&out.stdout);
    assert!(patch.contains("+int two(void)\n+{\n"), "{patch}");
    Ok(())
}

/// One generated file version: mode and bytes.
type Version = (&'static str, Vec<u8>);

/// Lines drawn from a small pool, so files repeat lines and blocks the way
/// source code does. Repeats are what make hunk boundaries ambiguous.
pub(crate) fn text(rng: &mut SplitMix64, lines: usize, fresh: &mut usize) -> Vec<String> {
    const POOL: [&str; 12] = [
        "",
        "}",
        "{",
        "\treturn 0;",
        "\tif (ready) {",
        "\t}",
        "static int probe(void)",
        "int main(void)",
        "/* note */",
        "\tcount++;",
        "#include <stdio.h>",
        "\tbreak;",
    ];
    (0..lines)
        .map(|_| {
            if rng.chance(45) {
                POOL[rng.below(POOL.len())].to_owned()
            } else {
                *fresh += 1;
                format!("\tvalue_{fresh} = {};", rng.below(9))
            }
        })
        .collect()
}

pub(crate) fn edit(rng: &mut SplitMix64, lines: &mut Vec<String>, fresh: &mut usize) {
    for _ in 0..1 + rng.below(5) {
        let at = rng.below(lines.len() + 1);
        match rng.below(6) {
            0 => {
                let end = (at + 1 + rng.below(4)).min(lines.len());
                lines.drain(at.min(end)..end);
            }
            1 => {
                let count = 1 + rng.below(4);
                let added = text(rng, count, fresh);
                lines.splice(at..at, added);
            }
            2 if !lines.is_empty() => {
                // Repeat a block elsewhere.
                let from = rng.below(lines.len());
                let block = lines[from..(from + 1 + rng.below(4)).min(lines.len())].to_vec();
                lines.splice(at..at, block);
            }
            3 if lines.len() > 4 => {
                // Move a block.
                let from = rng.below(lines.len() - 2);
                let block: Vec<String> = lines.drain(from..from + 2).collect();
                let to = rng.below(lines.len() + 1);
                lines.splice(to..to, block);
            }
            4 if at < lines.len() => {
                *fresh += 1;
                lines[at] = format!("\tchanged_{fresh}();");
            }
            _ => lines.insert(at, String::new()),
        }
    }
}

pub(crate) fn bytes(lines: &[String], ending: &str, final_newline: bool) -> Vec<u8> {
    let mut out = lines.join(ending).into_bytes();
    if final_newline && !lines.is_empty() {
        out.extend_from_slice(ending.as_bytes());
    }
    out
}

/// Commit the old and then the new version of every file to `main`.
fn two_commits(root: &Path, sides: &[(String, Option<Version>, Option<Version>)]) -> Result {
    let mut stream = Vec::new();
    for (side, message) in ["old", "new"].into_iter().enumerate() {
        write!(
            stream,
            "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\ndata 3\n{message}\ndeleteall\n",
            1_767_300_000 + side
        )?;
        for (name, before, after) in sides {
            if let Some((mode, data)) = if side == 0 { before } else { after } {
                // C-style quoting covers every generated name.
                let quoted = name
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\t', "\\t");
                write!(
                    stream,
                    "M {mode} inline \"{quoted}\"\ndata {}\n",
                    data.len()
                )?;
                stream.extend_from_slice(data);
                stream.push(b'\n');
            }
        }
        stream.push(b'\n');
    }
    import(root, &stream)?;
    Ok(())
}

/// Two trees that differ by every kind of change a tree diff reports.
fn diff_scenario(hash: &str, seed: u64) -> Result {
    let mut rng = SplitMix64(seed ^ 0x5050_0004_d1ff_0005);
    let dir = init(hash)?;
    let root = dir.path();
    let mut fresh = 0;
    let mut sides: Vec<(String, Option<Version>, Option<Version>)> = Vec::new();
    // A Windows file name cannot hold a tab, a double quote or a backslash,
    // and Git there refuses to import one. Other platforms cover those names.
    let [tab, quote, backslash] = if cfg!(windows) {
        ["tab-here.txt", "quo-te.txt", "back-slash.txt"]
    } else {
        ["tab\there.txt", "quo\"te.txt", "back\\slash.txt"]
    };
    let names = [
        "plain.c",
        "dir/nested.c",
        "dir/deep/er/file.h",
        "sp ace.txt",
        tab,
        quote,
        "uni-\u{e9}.txt",
        backslash,
        "z-last.c",
    ];
    for file in 0..14 {
        let name = match names.get(file) {
            Some(name) => (*name).to_owned(),
            None => format!("gen/f{file}.c"),
        };
        let count = 4 + rng.below(90);
        let mut lines = text(&mut rng, count, &mut fresh);
        let ending = if rng.chance(10) { "\r\n" } else { "\n" };
        let old = bytes(&lines, ending, !rng.chance(10));
        let regular = |data: Vec<u8>| Some(("100644", data));
        let (before, after) = match rng.below(16) {
            0 => (None, regular(old)),
            1 => (regular(old), None),
            2 => (regular(old.clone()), Some(("100755", old))),
            3 => (regular(old), Some(("120000", b"plain.c".to_vec()))),
            4 => (
                Some(("120000", b"plain.c".to_vec())),
                Some(("120000", b"dir/nested.c".to_vec())),
            ),
            5 => (
                regular(b"\0binary\xff one".to_vec()),
                regular(b"\0binary\xff two".to_vec()),
            ),
            6 => (regular(Vec::new()), regular(old)),
            7 => (regular(old), regular(Vec::new())),
            8 => (None, regular(Vec::new())),
            9 => (regular(old.clone()), regular(old)),
            _ => {
                edit(&mut rng, &mut lines, &mut fresh);
                (
                    regular(old),
                    regular(bytes(&lines, ending, !rng.chance(10))),
                )
            }
        };
        sides.push((name, before, after));
    }
    // A rename, a rename with an edit, and a copy of an unchanged file.
    let mut lines = text(&mut rng, 30, &mut fresh);
    let exact = bytes(&lines, "\n", true);
    sides.push(("moved/from.c".into(), Some(("100644", exact.clone())), None));
    sides.push(("moved/to.c".into(), None, Some(("100644", exact.clone()))));
    edit(&mut rng, &mut lines, &mut fresh);
    sides.push((
        "edited/from.c".into(),
        Some(("100644", exact.clone())),
        None,
    ));
    sides.push((
        "edited/to.c".into(),
        None,
        Some(("100644", bytes(&lines, "\n", true))),
    ));
    sides.push((
        "kept.c".into(),
        Some(("100644", exact.clone())),
        Some(("100644", exact.clone())),
    ));
    sides.push(("copied.c".into(), None, Some(("100644", exact))));

    two_commits(root, &sides)?;
    for options in [
        &[][..],
        &["--stat"],
        &["--numstat"],
        &["--shortstat"],
        &["--raw"],
        &["--name-status"],
        &["--summary"],
        &["-M"],
        &["-M", "--stat", "--summary"],
        &["-C", "--find-copies-harder", "--raw"],
        &["-U0"],
        &["-U1"],
        &["-U9"],
        &["--inter-hunk-context=2"],
        &["-z", "--raw"],
        &["-R"],
        &["--full-index", "--binary"],
    ] {
        let args = [&["diff"][..], options, &["main~1", "main"]].concat();
        let expected = git_command(root).args(&args).output()?;
        let out = rgit(root, &args)?;
        assert_eq!(
            out.status.code(),
            expected.status.code(),
            "diff hash={hash} seed={seed} {options:?}: {out:?}"
        );
        if out.stdout != expected.stdout {
            let ours = String::from_utf8_lossy(&out.stdout);
            let theirs = String::from_utf8_lossy(&expected.stdout);
            let at = ours
                .lines()
                .zip(theirs.lines())
                .position(|(ours, theirs)| ours != theirs)
                .unwrap_or_else(|| ours.lines().count().min(theirs.lines().count()));
            let window = |text: &str| -> String {
                text.lines()
                    .skip(at.saturating_sub(12))
                    .take(30)
                    .map(|line| format!("{line}\n"))
                    .collect()
            };
            panic!(
                "diff hash={hash} seed={seed} {options:?} differs at line {at}\n--- git\n{}--- rgit\n{}",
                window(&theirs),
                window(&ours)
            );
        }
    }
    Ok(())
}

#[test]
fn seeded_tree_diffs_match_git() -> Result {
    for seed in 0..runs(6)? {
        diff_scenario(if seed % 3 == 2 { "sha256" } else { "sha1" }, seed)?;
    }
    Ok(())
}

/// One line made of indentation, a unique word and a tail, any of which
/// can hold the blanks Git checks.
fn blank_line(rng: &mut SplitMix64, word: &str) -> Vec<u8> {
    const BLANKS: [&[u8]; 7] = [b" ", b"  ", b"\t", b"\t\t", b"        ", b"    ", b"\x0c"];
    let mut line = Vec::new();
    for _ in 0..rng.below(5) {
        line.extend_from_slice(BLANKS[rng.below(BLANKS.len())]);
    }
    line.extend_from_slice(word.as_bytes());
    if rng.chance(30) {
        line.extend_from_slice(b" mid\tdle");
    }
    for _ in 0..rng.below(3) {
        line.extend_from_slice(BLANKS[rng.below(BLANKS.len())]);
    }
    if rng.chance(20) {
        line.push(b'\r');
    }
    line.push(b'\n');
    line
}

#[test]
fn colored_whitespace_marks_match_git() -> Result {
    for seed in 0..runs(4)? {
        let mut rng = SplitMix64(seed ^ 0x5050_0004_c010_0007);
        let dir = init("sha1")?;
        let root = dir.path();
        // Unique words leave one alignment. The shared first and last
        // lines are context with errors of their own.
        let mut sides = [b"\tfirst \n".to_vec(), b"\tfirst \n".to_vec()];
        for (side, text) in sides.iter_mut().enumerate() {
            for line in 0..24 {
                let word = if rng.chance(12) {
                    String::new()
                } else {
                    format!("w{side}x{line}")
                };
                // Lines of blanks alone could pair across the sides.
                let word = if word.is_empty() && side == 0 {
                    "only".to_owned()
                } else {
                    word
                };
                text.extend(blank_line(&mut rng, &word));
            }
            text.extend_from_slice(b"  \tlast\t\n");
        }
        for (side, message) in sides.iter().zip(["old", "new"]) {
            fs::write(root.join("f.txt"), side)?;
            git(root, &["add", "f.txt"])?;
            git(root, &["commit", "-qm", message])?;
        }
        for rules in [
            "blank-at-eol",
            "-space-before-tab",
            "indent-with-non-tab",
            "indent-with-non-tab,tabwidth=4",
            "tab-in-indent",
            "tab-in-indent,-space-before-tab",
            "-trailing-space",
            "cr-at-eol",
            "cr-at-eol,-trailing-space",
            "-blank-at-eol,-space-before-tab",
            // Git warns about a width out of range and keeps the last one.
            "indent-with-non-tab,tabwidth=4,tabwidth=99",
            "indent-with-non-tab,tabwidth=0",
            "indent-with-non-tab,tabwidth=x",
            "indent-with-non-tab,tabwidth=4x",
        ] {
            let rules = format!("core.whitespace={rules}");
            for extra in [
                &[][..],
                &["--ws-error-highlight=all"],
                &["--ws-error-highlight=old,context"],
                &["--ws-error-highlight=none"],
                &["-R", "--ws-error-highlight=new,old"],
            ] {
                let args = [
                    &["-c", rules.as_str(), "diff", "--color=always"][..],
                    extra,
                    &["HEAD~1", "HEAD"],
                ]
                .concat();
                let expected = git_command(root).args(&args).output()?;
                let out = rgit(root, &args)?;
                assert!(
                    out.status.code() == expected.status.code() && out.stdout == expected.stdout,
                    "seed={seed} {args:?}\n--- git\n{}--- rgit\n{}",
                    expected.stdout.escape_ascii(),
                    out.stdout.escape_ascii()
                );
                if rules.contains("=99") {
                    let warning = String::from_utf8_lossy(&out.stderr);
                    assert_eq!(warning, "warning: tabwidth 99 out of range\n");
                }
            }
        }
    }
    Ok(())
}

/// Colored headers and statistics, the IDs of a binary patch, and a patch
/// printed after raw rows, over one change of every kind.
#[test]
fn headers_statistics_and_combined_formats_match_git() -> Result {
    let numbered = |range: std::ops::Range<usize>, tail: &str| -> Vec<u8> {
        let mut text: String = range.map(|line| format!("line {line}\n")).collect();
        text.push_str(tail);
        text.into_bytes()
    };
    let file = |data: Vec<u8>| Some(("100644", data));
    let sides: Vec<(String, Option<Version>, Option<Version>)> = vec![
        ("added.txt".into(), None, file(b"new\n".to_vec())),
        ("gone.txt".into(), file(b"old\n".to_vec()), None),
        (
            "data.bin".into(),
            file(b"\0one".to_vec()),
            file(b"\0three".to_vec()),
        ),
        (
            "tool.sh".into(),
            file(numbered(200..230, "")),
            Some(("100755", numbered(200..230, ""))),
        ),
        ("from.txt".into(), file(numbered(1..40, "")), None),
        ("to.txt".into(), None, file(numbered(1..40, "extra\n"))),
        (
            "keep.txt".into(),
            file(numbered(100..140, "")),
            file(numbered(100..140, "")),
        ),
        ("copy.txt".into(), None, file(numbered(100..140, "more\n"))),
        (
            "rewritten.txt".into(),
            file(numbered(300..340, "")),
            file(numbered(900..960, "")),
        ),
        (
            "edited.txt".into(),
            file(numbered(500..520, "")),
            file(numbered(503..525, "")),
        ),
        ("link".into(), None, Some(("120000", b"keep.txt".to_vec()))),
    ];
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        two_commits(root, &sides)?;
        for options in [
            &["--color=always"][..],
            &["--color=always", "-M", "-C", "--find-copies-harder"],
            &["--color=always", "-B", "-M"],
            &["--color=always", "--stat"],
            &["--color=always", "--stat", "-p"],
            &["--color=always", "--stat", "--summary"],
            &["--color=always", "--stat=40", "-M"],
            &["--color=always", "--word-diff", "--stat"],
            &["--color=always", "--binary"],
            &["--binary"],
            &["--binary", "-M"],
            &["--binary", "--abbrev=12"],
            &["--binary", "--full-index"],
            &["-p", "--raw"],
            &["-u", "--raw", "-M"],
            &["--raw", "--stat", "-p"],
            &["--raw", "-p", "--abbrev=9"],
            &["-p", "--raw", "-z"],
            &["--stat", "-p", "-z"],
            &["--numstat", "-p", "-z"],
        ] {
            let args = [&["diff"][..], options, &["main~1", "main"]].concat();
            let expected = git_command(root).args(&args).output()?;
            let out = rgit(root, &args)?;
            assert!(
                out.status.code() == expected.status.code() && out.stdout == expected.stdout,
                "{hash} {args:?}\n--- git\n{}\n--- rgit\n{}",
                expected.stdout.escape_ascii(),
                out.stdout.escape_ascii()
            );
        }
    }
    Ok(())
}
