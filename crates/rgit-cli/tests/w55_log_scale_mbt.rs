//! Seeded differential models for the bounded log walk, `--follow`,
//! pickaxe searches and patch equivalence (PWR-1009).
//!
//! C Git is the oracle: each query must give the same exit code and the
//! same bytes. `RGIT_MBT_RUNS` and `RGIT_MBT_KEEP` work as in
//! [`crate::w52_read_hotspot_mbt`].
use std::{collections::BTreeMap, fs, io::Write as _, path::Path};

use crate::support::{Result, git, git_command};
use crate::w50_read_hotspot_audit::{SplitMix64, import, init, runs};
use crate::w52_read_hotspot_mbt::{History, NAMES, Report, START, agree, history};

fn hash(seed: u64) -> &'static str {
    if seed % 3 == 2 { "sha256" } else { "sha1" }
}

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|&word| word.to_owned()).collect()
}

/// Replace whatever commit-graph the history has. The walk must give one
/// answer for a full graph, one that ends below the tips, a chain, one
/// without corrected dates, and none at all.
fn regraph(root: &Path, ids: &[String], rng: &mut SplitMix64) -> Result<&'static str> {
    let info = root.join(".git/objects/info");
    let _ = fs::remove_file(info.join("commit-graph"));
    let _ = fs::remove_dir_all(info.join("commit-graphs"));
    let write = |tip: &str, extra: &[&str]| -> Result {
        let mut command = git_command(root);
        command.args(extra).stdin(std::process::Stdio::piped());
        let mut child = command.spawn()?;
        let mut stdin = child.stdin.take().ok_or("missing commit-graph stdin")?;
        writeln!(stdin, "{tip}")?;
        drop(stdin);
        assert!(child.wait()?.success());
        Ok(())
    };
    let last = ids.len() - 1;
    let below = &ids[last - rng.below(ids.len().min(12))];
    const WRITE: [&str; 3] = ["commit-graph", "write", "--stdin-commits"];
    let split = [&WRITE[..], &["--split=no-merge", "--changed-paths"]].concat();
    Ok(match rng.below(6) {
        0 => "no graph",
        1 => {
            write(&ids[last], &WRITE)?;
            "full graph"
        }
        2 => {
            write(below, &WRITE)?;
            "graph below the tips"
        }
        3 => {
            write(below, &[&WRITE[..], &["--changed-paths"]].concat())?;
            "graph with path filters below the tips"
        }
        4 => {
            write(below, &split)?;
            write(&ids[last], &split)?;
            "graph chain"
        }
        _ => {
            let old = ["-c", "commitGraph.generationVersion=1"];
            write(below, &[&old[..], &WRITE].concat())?;
            "graph without corrected dates"
        }
    })
}

fn pick(history: &History, rng: &mut SplitMix64) -> String {
    let commits = history.ids.len();
    history.ids[commits - 1 - rng.below(commits.min(20))].clone()
}

fn bounded_scenario(report: &mut Report, seed: u64) -> Result {
    let mut rng = SplitMix64(seed ^ 0x5052_1009_1093_0001);
    let commits = 15 + rng.below(60);
    let history = history(hash(seed), &mut rng, commits)?;
    let root = history.dir.path();
    for tag in 0..2 {
        // An annotated tag is not itself a commit-graph row.
        let at = rng.below(commits);
        git(
            root,
            &["tag", "-am", "note", &format!("t{tag}"), &history.ids[at]],
        )?;
    }
    let graph = regraph(root, &history.ids, &mut rng)?;
    let label = format!("bounded hash={} seed={seed} {graph}", hash(seed));
    let mut queries = Vec::new();
    for _ in 0..32 {
        let mut query = args(&["log"]);
        let drawn = rng.chance(35);
        let format = if drawn {
            // Lanes are compared for one line of history, below.
            "--format=%H"
        } else {
            ["--format=%H %P", "--oneline", "--format=%h %p %s"][rng.below(3)]
        };
        query.push(format.into());
        let order = ["--topo-order", "--date-order", "--author-date-order"][rng.below(3)];
        query.push(order.into());
        if rng.chance(75) {
            query.extend(["-n".into(), (1 + rng.below(12)).to_string()]);
        }
        if rng.chance(35) {
            query.push(format!("--skip={}", rng.below(8)));
        }
        let mut path = None;
        match rng.below(16) {
            0 => query.push("--first-parent".into()),
            1 => query.push("--merges".into()),
            2 => query.push("--no-merges".into()),
            3 => query.push(format!("--since=@{}", START + rng.below(commits) * 60)),
            4 => query.push(format!("--until=@{}", START + rng.below(commits) * 60)),
            5 => query.extend(args(&["--grep=word1", "-i"])),
            6 => query.push("--reverse".into()),
            7 => query.push("-Sreturn 0;".into()),
            8 => query.push("-Gvalue_[0-9]+ = 3".into()),
            9 => query.push("--name-status".into()),
            10..13 => path = Some(NAMES[rng.below(NAMES.len())]),
            _ => {}
        }
        match rng.below(8) {
            0 => query.push(format!("{}..main", pick(&history, &mut rng))),
            1 => {
                let bottom = pick(&history, &mut rng);
                query.extend([format!("^{bottom}"), pick(&history, &mut rng)]);
            }
            2 => query.push(pick(&history, &mut rng)),
            3 => query.push("t0".into()),
            4 => query.push("--all".into()),
            5 => query.extend(args(&["main", "t1"])),
            6 => query.push("main~1".into()),
            _ => {}
        }
        if let Some(path) = path {
            query.extend(["--".into(), path.into()]);
        }
        queries.push(query);
    }
    // A reversed search shows its commits in a second pass, which must still
    // know the simplified parents. C Git searches a merge against those too,
    // which rgit does not, so merges are left out.
    for _ in 0..6 {
        let mut query = args(&["log", "--reverse", "--no-merges", "--format=%H %P"]);
        query.push(["--parents", "--children"][rng.below(2)].into());
        query.push(["-Sreturn", "-Gvalue_[0-9]+ = 3"][rng.below(2)].into());
        if rng.chance(70) {
            query.push(["--topo-order", "--date-order"][rng.below(2)].into());
        }
        if rng.chance(50) {
            query.extend(["-n".into(), (1 + rng.below(12)).to_string()]);
        }
        query.push("main".into());
        query.extend(["--".into(), NAMES[rng.below(NAMES.len())].into()]);
        queries.push(query);
    }
    report.check(history.dir, &queries, &label)
}

#[test]
fn seeded_bounded_orders_match_git() -> Result {
    let mut report = Report::default();
    for seed in 0..runs(9)? {
        bounded_scenario(&mut report, seed)?;
    }
    report.finish()
}

/// Topic branches of a few commits, each merged before the next starts.
/// C Git and rgit draw these lanes alike.
fn merges(
    hash: &str,
    rng: &mut SplitMix64,
    topics: usize,
) -> Result<(tempfile::TempDir, Vec<String>)> {
    let dir = init(hash)?;
    let mut stream = Vec::new();
    let mut mark = 0;
    let mut commit = |stream: &mut Vec<u8>, parents: &[usize]| -> Result<usize> {
        mark += 1;
        let body = format!("change {mark}");
        write!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter Test <t@x.invalid> {} +0000\ndata {}\n{body}\n",
            START + mark * 60,
            body.len()
        )?;
        for (nth, parent) in parents.iter().enumerate() {
            writeln!(
                stream,
                "{} :{parent}",
                if nth == 0 { "from" } else { "merge" }
            )?;
        }
        let file = mark % 3;
        write!(
            stream,
            "M 100644 inline f{file}\ndata {}\n{body}\n\n",
            body.len()
        )?;
        Ok(mark)
    };
    let mut main = commit(&mut stream, &[])?;
    for _ in 0..topics {
        let base = main;
        for _ in 0..rng.below(3) {
            main = commit(&mut stream, &[main])?;
        }
        let mut topic = base;
        for _ in 0..1 + rng.below(3) {
            topic = commit(&mut stream, &[topic])?;
        }
        main = commit(&mut stream, &[main, topic])?;
    }
    let ids = import(dir.path(), &stream)?;
    git(dir.path(), &["reset", "-q", "--hard", "main"])?;
    Ok((dir, ids))
}

#[test]
fn seeded_bounded_graph_lanes_match_git() -> Result {
    let mut report = Report::default();
    for seed in 0..runs(9)? {
        let mut rng = SplitMix64(seed ^ 0x5052_1009_67a4_0002);
        let topics = 4 + rng.below(12);
        let (dir, ids) = merges(hash(seed), &mut rng, topics)?;
        let graph = regraph(dir.path(), &ids, &mut rng)?;
        let label = format!("lanes hash={} seed={seed} {graph}", hash(seed));
        let mut queries = Vec::new();
        for _ in 0..16 {
            let mut query = args(&["log", "--graph"]);
            query.push(["--oneline", "--format=%h %p%d", "--pretty=short"][rng.below(3)].into());
            query.extend(["-n".into(), (1 + rng.below(20)).to_string()]);
            if rng.chance(35) {
                query.push(format!("--skip={}", rng.below(10)));
            }
            match rng.below(6) {
                0 => query.push("--first-parent".into()),
                1 => query.push("--date-order".into()),
                2 => query.push("--topo-order".into()),
                _ => {}
            }
            let at = ids.len() - 1 - rng.below(ids.len() / 2);
            query.push(ids[at].clone());
            queries.push(query);
        }
        report.check(dir, &queries, &label)?;
    }
    report.finish()
}

#[test]
fn seeded_follow_matches_git_in_worktrees_and_bare_repositories() -> Result {
    let mut report = Report::default();
    for seed in 0..runs(9)? {
        let mut rng = SplitMix64(seed ^ 0x5052_1009_f011_0003);
        let commits = 15 + rng.below(50);
        let history = history(hash(seed), &mut rng, commits)?;
        let graph = regraph(history.dir.path(), &history.ids, &mut rng)?;
        let label = format!("follow hash={} seed={seed} {graph}", hash(seed));
        let mut queries = Vec::new();
        for _ in 0..16 {
            let mut query = args(&["log", "--follow", "--format=%H %s"]);
            if rng.chance(60) {
                query.extend(["-n".into(), (1 + rng.below(6)).to_string()]);
            }
            if rng.chance(20) {
                query.push(format!("--skip={}", rng.below(6)));
            }
            match rng.below(8) {
                0 => query.push("--name-status".into()),
                1 => query.push("--first-parent".into()),
                2 => query.push("--reverse".into()),
                3 => query.push("--no-merges".into()),
                // Not `-p`: log prints no hunk heading text yet.
                4 => query.push("--stat".into()),
                _ => {}
            }
            query.push(pick(&history, &mut rng));
            query.extend(["--".into(), NAMES[rng.below(NAMES.len())].into()]);
            queries.push(query);
        }
        // The same objects without a worktree.
        let bare = tempfile::tempdir()?;
        let origin = history.dir.path().to_str().ok_or("path")?;
        git(bare.path(), &["clone", "-q", "--mirror", origin, "."])?;
        let source = history.dir.path().join(".git/objects");
        fs::write(
            bare.path().join("objects/info/alternates"),
            format!("{}\n", source.display()),
        )?;
        for query in &queries {
            let query: Vec<_> = query.iter().map(String::as_str).collect();
            agree(bare.path(), &query, &format!("bare {label}"))?;
        }
        report.check(history.dir, &queries, &label)?;
    }
    report.finish()
}

/// `--git-dir` names a repository from a directory that is no worktree.
#[test]
fn follow_from_a_bare_repository_reads_paths_from_the_top() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::create_dir_all(root.join("a/b"))?;
    let text: String = (0..40).map(|line| format!("line {line}\n")).collect();
    fs::write(root.join("a/b/old.c"), &text)?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "add"])?;
    git(root, &["mv", "a/b/old.c", "a/new.c"])?;
    git(root, &["commit", "-qm", "move"])?;
    let bare = tempfile::tempdir()?;
    let origin = root.to_str().ok_or("path")?;
    git(bare.path(), &["clone", "-q", "--bare", origin, "."])?;
    let git_dir = format!("--git-dir={}", bare.path().display());
    let outside = tempfile::tempdir()?;
    for (at, prefix) in [
        (bare.path(), None),
        (outside.path(), Some(git_dir.as_str())),
    ] {
        for tail in [
            &["--", "a/new.c"][..],
            &["-n", "1", "--", "a/new.c"],
            &["HEAD", "--", "./a//new.c"],
            &["--name-status", "HEAD", "--", "a/new.c"],
            &["--", "missing.c"],
        ] {
            let mut query: Vec<_> = prefix.into_iter().collect();
            query.extend(["log", "--follow", "--format=%H %s"]);
            query.extend(tail);
            agree(at, &query, "bare follow")?;
        }
    }
    Ok(())
}

/// `--follow` pairs the followed path alone. The same content wins, then the
/// most similar removed file, then the most similar other file.
#[test]
fn follow_prefers_sources_as_git_does() -> Result {
    let text = |name: &str, same: usize, other: usize| -> String {
        let same = (0..same).map(|line| format!("{name} line {line} here\n"));
        same.chain((0..other).map(|line| format!("other {name} text {line}\n")))
            .collect()
    };
    for kind in ["sha1", "sha256"] {
        let dir = init(kind)?;
        let root = dir.path();
        let write = |path: &str, text: String| -> Result {
            fs::create_dir_all(root.join(path).parent().ok_or("parent")?)?;
            Ok(fs::write(root.join(path), text)?)
        };
        // Sources of n/<case>: (case, path, shared lines, other lines, kept).
        let sources = [
            // A removed file wins over a closer one that stays.
            ("removed", "a/removed-gone", 60, 40, false),
            ("removed", "a/removed-stays", 90, 10, true),
            // The same content wins over a removed file of the same name.
            ("exact", "a/exact", 90, 10, false),
            ("exact", "z/exact-stays", 100, 0, true),
            // The closest removed file wins over one of the same name.
            ("closest", "c/closest", 80, 20, false),
            ("closest", "a/closest-other", 95, 5, false),
            // Another new file with the same content takes nothing away.
            ("shared", "a/shared-gone", 100, 0, false),
            // Too different, so the file that stays is copied.
            ("copied", "a/copied-gone", 30, 70, false),
            ("copied", "a/copied-stays", 80, 20, true),
            // Equal candidates: the same name, then the first path.
            ("named", "a/named-first", 80, 20, true),
            ("named", "b/named", 80, 20, true),
            ("named", "c/named-last", 80, 20, true),
            ("first", "a/first-1", 80, 20, false),
            ("first", "a/first-2", 80, 20, false),
            // Four closer files leave no room for the removed one.
            ("crowded", "a/crowded-gone", 60, 40, false),
            ("crowded", "k/crowded-1", 90, 10, true),
            ("crowded", "k/crowded-2", 90, 11, true),
            ("crowded", "k/crowded-3", 90, 12, true),
            ("crowded", "k/crowded-4", 90, 13, true),
        ];
        for (case, path, same, other, _) in sources {
            write(path, text(case, same, other))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "sources"])?;
        for (case, path, _, _, kept) in sources {
            if !kept {
                fs::remove_file(root.join(path))?;
            }
            let same = if case == "shared" { 70 } else { 100 };
            write(&format!("n/{case}"), text(case, same, 100 - same))?;
        }
        write("n/shared-exact", text("shared", 100, 0))?;
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "move"])?;
        for case in sources.map(|source| source.0) {
            let path = format!("n/{case}");
            for option in ["--name-status", "--stat", "--first-parent"] {
                let query = ["log", "--follow", "--format=%s", option, "--", &path];
                agree(root, &query, kind)?;
            }
        }
    }
    Ok(())
}

type Files = BTreeMap<&'static str, (&'static str, Vec<u8>)>;

/// One change that another branch may repeat, on top of other content.
fn change(files: &mut Files, kind: usize, value: usize) {
    let edit = |files: &mut Files, name, line: usize, text: String| {
        if let Some((_, data)) = files.get_mut(name) {
            let mut lines: Vec<_> = data.split(|&byte| byte == b'\n').collect();
            if line < lines.len() {
                lines[line] = text.as_bytes();
                *data = lines.join(&b'\n');
            }
        }
    };
    match kind {
        0 | 1 => edit(files, "a", 20, format!("a{value}")),
        2 => edit(files, "b", 20, format!("b{value}")),
        3 => {
            edit(files, "a", 20, format!("both{value}"));
            edit(files, "b", 20, format!("both{value}"));
        }
        4 => {
            files.insert("new", ("100644", format!("new {value}\n").into_bytes()));
        }
        5 => {
            files.remove("new");
        }
        6 => {
            files.insert("bin", ("100644", format!("\0{value}").into_bytes()));
        }
        7 => {
            // A mode change beside a repeated edit.
            edit(files, "a", 20, format!("a{value}"));
            if let Some(file) = files.get_mut("b") {
                file.0 = if file.0 == "100644" {
                    "100755"
                } else {
                    "100644"
                };
            }
        }
        8 => {
            if let Some(file) = files.get_mut("b") {
                file.0 = if file.0 == "100644" {
                    "100755"
                } else {
                    "100644"
                };
            }
        }
        9 => {
            files.insert("new", ("120000", format!("link{value}").into_bytes()));
        }
        10 => edit(files, "a", 22, format!("a \t {value}")),
        // An empty commit.
        _ => {}
    }
}

fn equivalence_scenario(report: &mut Report, seed: u64) -> Result {
    let mut rng = SplitMix64(seed ^ 0x5052_1009_c4e1_0004);
    let dir = init(hash(seed))?;
    let mut stream = Vec::new();
    let base: Vec<u8> = (0..40)
        .flat_map(|n| format!("{n}\n").into_bytes())
        .collect();
    let mut start = Files::new();
    start.insert("a", ("100644", base.clone()));
    start.insert("b", ("100644", base));
    // Each branch has a head mark and its files.
    let mut heads = [(1, start.clone()), (1, start.clone())];
    let mut mark = 0;
    let commits = 14 + rng.below(24);
    let mut date = START;
    for step in 0..commits {
        let side = rng.below(2);
        let mut parents = Vec::new();
        let mut files = heads[side].1.clone();
        if step > 0 {
            parents.push(heads[side].0);
            if step > 4 && rng.chance(8) && heads[0].0 != heads[1].0 {
                parents.push(heads[1 - side].0);
            } else {
                change(&mut files, rng.below(12), rng.below(3));
            }
        }
        mark += 1;
        date += if rng.chance(20) { 0 } else { 60 };
        write!(
            stream,
            "commit refs/heads/side{side}\nmark :{mark}\ncommitter Test <t@x.invalid> {date} +0000\ndata 1\nx\n"
        )?;
        for (nth, parent) in parents.iter().enumerate() {
            writeln!(
                stream,
                "{} :{parent}",
                if nth == 0 { "from" } else { "merge" }
            )?;
        }
        stream.extend_from_slice(b"deleteall\n");
        for (name, (mode, data)) in &files {
            write!(stream, "M {mode} inline {name}\ndata {}\n", data.len())?;
            stream.extend_from_slice(data);
            stream.push(b'\n');
        }
        heads[side] = (mark, files.clone());
        if step == 0 {
            heads = [(mark, files.clone()), (mark, files)];
        }
    }
    let ids = import(dir.path(), &stream)?;
    let graph = regraph(dir.path(), &ids, &mut rng)?;
    let label = format!("equivalence hash={} seed={seed} {graph}", hash(seed));
    let range = format!("{}...{}", ids[heads[0].0 - 1], ids[heads[1].0 - 1]);
    let mut queries = Vec::new();
    for _ in 0..20 {
        let mark = ["--cherry-mark", "--cherry-pick", "--cherry"][rng.below(3)];
        let mut query = args(&["rev-list", mark]);
        for (option, percent) in [
            ("--left-right", 60),
            ("--no-merges", 25),
            ("--topo-order", 20),
            ("--reverse", 10),
            ("--parents", 10),
        ] {
            if rng.chance(percent) {
                query.push(option.into());
            }
        }
        if mark != "--cherry" && rng.chance(20) {
            query.push(["--left-only", "--right-only"][rng.below(2)].into());
        }
        if rng.chance(60) {
            query.push(format!("--max-count={}", 1 + rng.below(12)));
        }
        if rng.chance(20) {
            query.push(format!("--skip={}", rng.below(5)));
        }
        if rng.chance(10) {
            query.push("--count".into());
        }
        query.push(range.clone());
        if rng.chance(15) {
            query.push(format!("^{}", ids[rng.below(ids.len())]));
        }
        queries.push(query);
    }
    for option in ["--ancestry-path", "--boundary", "--count", "--left-right"] {
        queries.push(args(&["rev-list", option, &range]));
    }
    report.check(dir, &queries, &label)
}

#[test]
fn seeded_patch_equivalence_matches_git() -> Result {
    let mut report = Report::default();
    for seed in 0..runs(12)? {
        equivalence_scenario(&mut report, seed)?;
    }
    report.finish()
}

/// Many large blobs, each small enough to read. Their sum is beyond every
/// limit on one file.
#[test]
fn searches_and_patch_ids_have_no_cumulative_blob_limit() -> Result {
    // `side1` has 33 versions of 16 MiB. Counting each of them once already
    // passes 512 MiB. `-G` and patch IDs read them as old and new sides.
    const SIZE: usize = 16 << 20;
    const VERSIONS: usize = 36;
    let dir = init("sha1")?;
    let root = dir.path();
    let mut stream = Vec::new();
    let mut body = vec![b'x'; SIZE];
    for at in (4095..SIZE).step_by(4096) {
        body[at] = b'\n';
    }
    let mut versions = [0; 2];
    for version in 0..VERSIONS {
        let side = usize::from(version == 1 || version > 3);
        let line = format!("needle_{:04}", versions[side]);
        versions[side] += 1;
        body[..line.len()].copy_from_slice(line.as_bytes());
        write!(
            stream,
            "commit refs/heads/side{side}\nmark :{}\ncommitter Test <t@x.invalid> {} +0000\ndata 1\nx\n",
            version + 1,
            START + version * 60
        )?;
        if version == 1 {
            stream.extend_from_slice(b"from :1\n");
        }
        write!(stream, "M 100644 inline big\ndata {SIZE}\n")?;
        stream.extend_from_slice(&body);
        stream.push(b'\n');
    }
    assert!(versions[1] * SIZE > 512 << 20);
    // One pack would store the versions as a long delta chain, slow to read.
    git(root, &["config", "fastimport.unpackLimit", "1000"])?;
    import(root, &stream)?;
    drop(stream);
    let tip = "side1";
    agree(
        root,
        &["log", "-n", "2", "-Sabsent", "--format=%H", tip],
        "sum",
    )?;
    agree(
        root,
        &["log", "-n", "30", "-Gneedle_0+1$", "--format=%H", tip],
        "sum",
    )?;
    agree(
        root,
        &[
            "rev-list",
            "--cherry-mark",
            "--left-right",
            "--max-count=30",
            "side0...side1",
        ],
        "sum",
    )
}
