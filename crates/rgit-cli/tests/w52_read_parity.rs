//! Pinned read-path rules found by the seeded models in
//! `w52_read_hotspot_mbt` (PWR-988). C Git is the oracle for every query.
use std::{fs, io::Write as _, path::Path};

use crate::support::{Result, git};
use crate::w50_read_hotspot_audit::{SplitMix64, bytes, edit, import, init};
use crate::w52_read_hotspot_mbt::agree;

/// A fast-import stream whose commits each list their whole tree.
#[derive(Default)]
struct Stream {
    data: Vec<u8>,
    commits: usize,
}

type Files<'a> = &'a [(&'a str, &'a str)];

impl Stream {
    fn commit(&mut self, name: &str, parents: &[usize], message: &str, files: Files<'_>) -> usize {
        self.at(name, parents, message, files, self.commits)
    }

    /// `minute` sets both dates. Returns the mark of the new commit.
    fn at(
        &mut self,
        name: &str,
        parents: &[usize],
        message: &str,
        files: Files<'_>,
        minute: usize,
    ) -> usize {
        self.commits += 1;
        let out = &mut self.data;
        let time = 1_767_300_000 + 60 * minute;
        // Without parents the branch must not continue its last commit.
        if parents.is_empty() {
            let _ = write!(out, "reset refs/heads/{name}\n\n");
        }
        let _ = write!(
            out,
            "commit refs/heads/{name}\nmark :{}\nauthor A <a@x.invalid> {time} +0000\n\
             committer C <c@x.invalid> {time} +0000\ndata {}\n{message}\n",
            self.commits,
            message.len()
        );
        for (index, parent) in parents.iter().enumerate() {
            let _ = writeln!(
                out,
                "{} :{parent}",
                if index == 0 { "from" } else { "merge" }
            );
        }
        out.extend_from_slice(b"deleteall\n");
        for (path, text) in files {
            let _ = write!(
                out,
                "M 100644 inline \"{path}\"\ndata {}\n{text}\n",
                text.len()
            );
        }
        self.commits
    }
}

fn all_agree(root: &Path, queries: &[&str], label: &str) -> Result {
    let mut failures = String::new();
    for query in queries {
        let args: Vec<_> = query.split(' ').collect();
        if let Err(error) = agree(root, &args, label) {
            failures.push_str(&error.to_string());
        }
    }
    assert!(failures.is_empty(), "{failures}");
    Ok(())
}

fn lines(range: std::ops::Range<usize>) -> String {
    range.map(|i| format!("line number {i}\n")).collect()
}

/// Which copy of a repeated block takes the blame, for `-M` and each `-C`.
#[test]
fn moved_and_copied_blocks_match_git() -> Result {
    const WORDS: [&str; 8] = [
        "aa1",
        "bbbbbbbb2",
        "}",
        "",
        "cccc cccc cc3",
        "dddddddddddddddddddddddd4",
        "eeeee5",
        "x",
    ];
    fn random(rng: &mut SplitMix64, most: usize) -> Vec<String> {
        let count = 1 + rng.below(most);
        (0..count)
            .map(|_| WORDS[rng.below(WORDS.len())].to_owned())
            .collect()
    }
    let dir = init("sha1")?;
    let mut rng = SplitMix64(0x5052_0988);
    let mut stream = Stream::default();
    let mut queries = Vec::new();
    let mut fresh = 0;
    for case in 0..56 {
        // One case in seven has files past the 1 KiB blocks of common tail
        // that Git leaves out of its line comparison.
        let most = if case % 7 == 6 { 240 } else { 18 };
        let old = random(&mut rng, most);
        let other = random(&mut rng, most);
        let mut third = other.clone();
        edit(&mut rng, &mut third, &mut fresh);
        let mut new = old.clone();
        edit(&mut rng, &mut new, &mut fresh);
        let from = rng.below(other.len());
        let to = (from + 1 + rng.below(most / 2)).min(other.len());
        let at = rng.below(new.len() + 1);
        new.splice(at..at, other[from..to].iter().cloned());
        let mut changed = other.clone();
        if rng.chance(70) {
            edit(&mut rng, &mut changed, &mut fresh);
        }
        let text =
            |lines: &[String]| String::from_utf8_lossy(&bytes(lines, "\n", true)).into_owned();
        let (old, other, third) = (text(&old), text(&other), text(&third));
        let (new, changed) = (text(&new), text(&changed));
        let name = format!("case{case}");
        let parent = stream.commit(
            &name,
            &[],
            "old",
            &[("a.c", &old), ("o.c", &other), ("p.c", &third)],
        );
        stream.commit(
            &name,
            &[parent],
            "new",
            &[("a.c", &new), ("o.c", &changed), ("p.c", &third)],
        );
        let score = [1, 3, 5, 20][rng.below(4)];
        let option = match case % 4 {
            0 => format!("-M{score}"),
            1 => format!("-C{score}"),
            2 => format!("-C -C{score}"),
            _ => format!("-C -C -C{score}"),
        };
        queries.push(format!("blame -s -f -n {option} {name} -- a.c"));
    }
    import(dir.path(), &stream.data)?;
    let queries: Vec<_> = queries.iter().map(String::as_str).collect();
    all_agree(dir.path(), &queries, "blocks")
}

/// Both parents of a merge can explain a line, and one of them renamed the
/// file. Runs that meet again after a move are still compared apart.
#[test]
fn blame_through_merges_matches_git() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    let base = lines(0..24);
    let left = format!("{}left one\nleft two\n{}", lines(0..12), lines(12..24));
    let right = format!("right one\n{}{}right two\n", lines(6..24), lines(0..6));
    let both = format!(
        "right one\n{}left one\nleft two\n{}{}right two\nmerged\n",
        lines(6..12),
        lines(12..24),
        lines(0..6)
    );
    let mut s = Stream::default();
    let start = s.commit("main", &[], "base", &[("a.c", &base)]);
    let one = s.commit("main", &[start], "left", &[("a.c", &left)]);
    let two = s.commit("side", &[start], "right", &[("b.c", &right)]);
    let merge = s.commit(
        "main",
        &[one, two],
        "merge",
        &[("a.c", &both), ("b.c", &right)],
    );
    let last = s.commit(
        "main",
        &[merge],
        "move",
        &[("dir/c.c", &both), ("b.c", &right)],
    );
    let ids = import(root, &s.data)?;
    let mut queries = Vec::new();
    for style in ["-s -f -n", "--porcelain", "--line-porcelain"] {
        for option in ["", " -M", " -C", " -C -C", " --first-parent", " -w -M1"] {
            queries.push(format!("blame {style}{option} main -- dir/c.c"));
        }
    }
    // The two newest children share one starting commit. The start keeps its
    // boundary mark even with --root.
    for option in ["", " -M", " -C -C", " --root", " --first-parent"] {
        for style in ["-s -n -f", "--porcelain"] {
            let range = format!("{}..{}", ids[start - 1], ids[last - 1]);
            queries.push(format!("blame {style}{option} --reverse {range} -- a.c"));
        }
    }
    for range in ["1,999", "3,+4", ",5", "20,", "999", "5,3", "4,-2"] {
        queries.push(format!("blame -s -L {range} main -- dir/c.c"));
    }
    // A line's staged and unstaged moves come from HEAD's version.
    let queries: Vec<_> = queries.iter().map(String::as_str).collect();
    all_agree(root, &queries, "merge")?;
    git(root, &["reset", "-q", "--hard", "main"])?;
    let moved = format!("{}{}", lines(12..24), both);
    fs::write(root.join("dir/c.c"), moved)?;
    fs::write(root.join("b.c"), b"nul\0byte\nand text\n")?;
    all_agree(
        root,
        &[
            "blame -s -n -M dir/c.c",
            "blame -s -n -C -C dir/c.c",
            "blame -s b.c",
        ],
        "worktree",
    )
}

#[test]
fn ref_patterns_and_version_order_match_git() -> Result {
    for storage in ["files", "reftable"] {
        let dir = init("sha1")?;
        let root = dir.path();
        let mut stream = Stream::default();
        stream.commit("main", &[], "one", &[("a", "a\n")]);
        import(root, &stream.data)?;
        let mut names: Vec<_> = ["b/one", "b/two", "bc", "B2", "zz"]
            .iter()
            .map(|name| format!("refs/heads/{name}"))
            .collect();
        for tag in [
            "v1", "v01", "v001", "v1.9", "v1.10", "v1.009", "v1.09", "v1.0", "v1.00", "v10",
            "v2-rc1", "v2", "v2.0", "a", "a0", "a00", "a1",
        ] {
            names.push(format!("refs/tags/{tag}"));
        }
        if storage == "reftable" {
            git(root, &["refs", "migrate", "--ref-format=reftable"])?;
        } else {
            // Leave one ref loose over its packed row.
            git(root, &["branch", "bc", "main"])?;
            git(root, &["pack-refs", "--all"])?;
        }
        for name in &names {
            git(root, &["update-ref", name, "main"])?;
        }
        let mut queries: Vec<String> = Vec::new();
        for pattern in [
            "REFS/heads",
            "REFS/heads refs/tags/",
            "refs/HEADS refs/heads",
            "refs/HEADS/bc",
            "refs/HEADS/*",
            "refs/heads/B",
            "refs/heads/b",
            "refs/heads/b/",
            "refs/heads/b* refs/heads/b/**",
            "refs/heads/b refs/heads/bc",
            "refs/tags/v1.0",
        ] {
            queries.push(format!("for-each-ref {pattern}"));
            queries.push(format!("for-each-ref --ignore-case {pattern}"));
        }
        for sort in ["version:refname", "-version:refname", "v:refname:short"] {
            queries.push(format!(
                "for-each-ref --sort={sort} --format=%(refname) refs/tags"
            ));
        }
        let queries: Vec<_> = queries.iter().map(String::as_str).collect();
        all_agree(root, &queries, storage)?;
    }
    Ok(())
}

/// Order, rewritten parents and pagination over a history with merges, a
/// second root, a rename on each side and commits older than their parents.
#[test]
fn log_order_parents_and_follow_match_git() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    let (a, b) = (lines(0..20), lines(40..60));
    let a2 = format!("{a}more\n");
    let a3 = format!("{a2}again\n");
    let b2 = format!("{b}other needle\n");
    let mut s = Stream::default();
    let c1 = s.commit("main", &[], "  first  \n\n\nbody  \n\n", &[("a", &a)]);
    let c2 = s.commit(
        "main",
        &[c1],
        "a b/c..d\nsecond line\n\nbody",
        &[("a", &a2)],
    );
    let c3 = s.commit("side", &[c1], "side: rename", &[("old", &a), ("b", &b)]);
    let root2 = s.at("lone", &[], "lone", &[("b", &b)], 1);
    let c5 = s.commit("side", &[c3], "side: edit", &[("old", &a2), ("b", &b2)]);
    let c6 = s.commit("main", &[c2, c5], "merge", &[("a", &a2), ("b", &b2)]);
    let c7 = s.commit("main", &[c6, root2], "join", &[("a", &a2), ("b", &b2)]);
    let c8 = s.commit("main", &[c7], "move", &[("dir/a", &a2), ("b", &b2)]);
    let c9 = s.at("early", &[c8], "early", &[("dir/a", &a3), ("b", &b2)], 2);
    let c10 = s.commit(
        "main",
        &[c8, c9],
        "join early",
        &[("dir/a", &a3), ("b", &b)],
    );
    let c11 = s.commit("main", &[c10], "undo", &[("dir/a", &a2), ("b", &b)]);
    s.commit("main", &[c11], "\n", &[("dir/a", &a3), ("b", &b)]);
    let ids = import(root, &s.data)?;
    for (tag, at) in [("t1", c1), ("t2", c5), ("t3", root2), ("t4", c8)] {
        git(root, &["tag", tag, &ids[at - 1]])?;
    }
    let since = 1_767_300_000 + 60 * c7;
    let mut queries: Vec<String> = Vec::new();
    for range in [
        "main", "--all", "t1..main", "t2..main", "t4..main", "^t3 main",
    ] {
        for option in [
            "--simplify-by-decoration",
            "--simplify-by-decoration --first-parent",
            "--simplify-by-decoration --graph",
            "--ancestry-path",
            "--ancestry-path --graph",
            "--topo-order",
        ] {
            queries.push(format!("log --format=%h|%p|%f|%s|%d {option} {range}"));
        }
        for option in [
            "",
            "--parents ",
            "--full-history --parents ",
            "--first-parent --parents ",
        ] {
            queries.push(format!("log --format=%h|%p {option}{range} -- b"));
            queries.push(format!("rev-list {option}{range} -- b"));
        }
        queries.push(format!(
            "log --format=%h --since=@{since} --ancestry-path {range}"
        ));
    }
    for limit in [
        "",
        " -n 2",
        " --skip=1",
        " --skip=2 -n 2",
        " --reverse",
        " --reverse -n 3",
    ] {
        queries.push(format!(
            "log --format=%h --name-status --follow{limit} main -- dir/a"
        ));
        queries.push(format!("log --format=%h -Sneedle{limit} main"));
        queries.push(format!("log --format=%h -Gneedle{limit} main"));
    }
    for style in [
        "oneline",
        "short",
        "medium",
        "full",
        "fuller",
        "reference",
        "raw",
    ] {
        queries.push(format!("log --pretty={style} main"));
    }
    let queries: Vec<_> = queries.iter().map(String::as_str).collect();
    all_agree(root, &queries, "log")?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    all_agree(root, &queries, "log with a commit-graph")
}

/// What `-B`, `-M`, `-C` and dirstat count as changed content.
#[test]
fn rewrites_and_dirstat_match_git() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    git(root, &["config", "core.autocrlf", "false"])?;
    let crlf = |text: &str| text.replace('\n', "\r\n");
    let (a, b) = (lines(0..60), lines(100..160));
    let write = |name: &str, text: &str| -> Result {
        let path = root.join(name);
        fs::create_dir_all(path.parent().ok_or("parent")?)?;
        Ok(fs::write(path, text)?)
    };
    for (name, text) in [
        ("swap/a", a.as_str()),
        ("swap/b", &b),
        ("crlf/one", &crlf(&a)),
        ("crlf/mode", &crlf(&b)),
        ("lf/mode", &b),
        ("rewrite/half", &a),
        ("rewrite/small", &lines(0..8)),
        ("gone/util.c", &lines(200..240)),
        ("gone/other.c", &lines(300..340)),
        ("copy/source", &lines(400..430)),
        ("blank/a", "a\nb\nc\nd\ne\nf\ng\nh\n"),
    ] {
        write(name, text)?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "old"])?;
    write("swap/a", &b)?;
    write("swap/b", &a)?;
    write("crlf/one", &a)?;
    write(
        "rewrite/half",
        &format!("{}{}", lines(0..25), lines(500..540)),
    )?;
    write("rewrite/small", &lines(600..608))?;
    // The basename decides between two sources of equal similarity.
    write(
        "new/util.c",
        &format!("{}{}", lines(200..230), lines(700..710)),
    )?;
    write(
        "new/third.c",
        &format!("{}{}", lines(300..325), lines(710..725)),
    )?;
    write("copy/first", &lines(400..430))?;
    write("copy/second", &lines(400..430))?;
    write("copy/source", &lines(400..431))?;
    write("blank/a", "a\n\nb\nc\nX\n\n\nd\ne\nf\ng\n\t\nh\n")?;
    fs::remove_dir_all(root.join("gone"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["crlf/mode", "lf/mode"] {
            fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o755))?;
        }
    }
    let mut queries: Vec<String> = Vec::new();
    for detect in [
        "--no-renames",
        "-M",
        "-M30%",
        "-C",
        "-C --find-copies-harder",
        "-B",
        "-B1%/1% -M",
        "-B40%/70% -M",
        "-B/30% -M",
        "-B -C",
    ] {
        for style in [
            "--raw",
            "--name-status",
            "--summary",
            "--stat",
            "--dirstat=0",
            "--dirstat=lines,0",
            "--dirstat=files,0",
            "--dirstat=changes,0,cumulative",
        ] {
            queries.push(format!("diff {style} {detect}"));
        }
    }
    for space in [
        "--ignore-blank-lines",
        "--ignore-blank-lines -U0",
        "--ignore-blank-lines -w",
        "--ignore-cr-at-eol",
        "--ignore-space-at-eol",
        "-b",
    ] {
        queries.push(format!("diff {space} -- blank crlf"));
        if !space.contains("-U") {
            queries.push(format!("diff --numstat {space} -- blank crlf"));
        }
    }
    let unstaged: Vec<_> = queries.iter().map(String::as_str).collect();
    all_agree(root, &unstaged, "worktree")?;
    // Additions without staged content take part in detection too, and only
    // the files it looks at have their object IDs printed.
    git(root, &["add", "-N", "new", "copy"])?;
    let raw: Vec<_> = unstaged
        .iter()
        .copied()
        .filter(|query| query.contains("--raw"))
        .collect();
    all_agree(root, &raw, "intent to add")?;
    git(root, &["add", "-A"])?;
    let staged: Vec<_> = queries
        .iter()
        .map(|query| query.replacen("diff", "diff --cached", 1))
        .collect();
    let staged: Vec<_> = staged.iter().map(String::as_str).collect();
    all_agree(root, &staged, "index")
}

/// Files with few repeated lines. Histogram can align heavily repeated
/// lines differently from Git, as `docs/compatibility.md` records.
#[test]
fn alignment_of_mostly_distinct_lines_matches_git() -> Result {
    let dir = init("sha1")?;
    let mut rng = SplitMix64(0x5052_0988_0600);
    let mut files: [Vec<(String, String)>; 2] = Default::default();
    for case in 0..40 {
        let mut old: Vec<_> = (0..5 + rng.below(60))
            .map(|i| format!("distinct {case} {i}"))
            .collect();
        for _ in 0..rng.below(3) {
            let at = rng.below(old.len());
            old[at] = "}".to_owned();
        }
        let mut new = old.clone();
        for step in 0..1 + rng.below(6) {
            let at = rng.below(new.len());
            let end = (at + 1 + rng.below(4)).min(new.len());
            match rng.below(4) {
                0 if new.len() > 6 => drop(new.drain(at..end)),
                1 => {
                    let block: Vec<_> = new.drain(at..end).collect();
                    let to = rng.below(new.len() + 1);
                    new.splice(to..to, block);
                }
                2 => new.insert(at, format!("added {step}")),
                _ => {
                    if let Some(line) = new.get_mut(at) {
                        *line = format!("changed {step}");
                    }
                }
            }
        }
        for (side, lines) in files.iter_mut().zip([old, new]) {
            let text = String::from_utf8_lossy(&bytes(&lines, "\n", true)).into_owned();
            side.push((format!("f{case}"), text));
        }
    }
    let mut stream = Stream::default();
    let mut parents = Vec::new();
    for side in &files {
        let side: Vec<_> = side.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        parents = vec![stream.commit("main", &parents, "side", &side)];
    }
    import(dir.path(), &stream.data)?;
    let mut queries = Vec::new();
    for algorithm in ["histogram", "patience", "minimal", "myers"] {
        for style in ["-U0", "-U3", "--numstat"] {
            queries.push(format!(
                "diff --diff-algorithm={algorithm} {style} main~ main"
            ));
        }
    }
    let queries: Vec<_> = queries.iter().map(String::as_str).collect();
    all_agree(dir.path(), &queries, "alignment")
}
