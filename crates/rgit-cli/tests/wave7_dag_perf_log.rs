//! Linux history reproducers on small, independent Git repositories.
use crate::support::{Result, git, git_command, in_process, same};
use crate::w50_read_hotspot_audit::{import, init};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn merge(root: &Path) -> Result<Vec<String>> {
    import(
        root,
        b"commit refs/heads/main
mark :1
committer Test <t@example.com> 1700000000 +0000
data 4
base
M 100644 inline init/main.c
data 14
stable
before

commit refs/heads/topic
mark :2
committer Test <t@example.com> 1700000001 +0000
data 4
side
from :1
M 100644 inline lib/b
data 2
b

commit refs/heads/main
mark :3
committer Test <t@example.com> 1700000002 +0000
data 4
left
from :1
M 100644 inline src/a
data 2
a

commit refs/heads/main
mark :4
committer Test <t@example.com> 1700000003 +0000
data 5
merge
from :3
merge :2
M 100644 inline lib/b
data 2
b

M 100644 inline init/main.c
data 13
stable
after

",
    )
}

#[test]
fn split_merge_pages_headers_filters_and_mode_overrides() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        merge(root)?;
        for flags in [
            "-m --name-status --format=%H HEAD",
            "-m --name-only --format=%H|%P|%s",
            "-m --stat -p --format=%H",
            "-m --stat --pretty=raw",
            "-m --oneline --parents --decorate --name-status",
            "-m --oneline --decorate=short --decorate-refs=refs/heads/main --name-status",
            "-m --oneline --graph --name-status",
            "-m --graph --format=%H --name-only",
            "-m --dirstat=files,0 --format=%H",
            "-m --dirstat=lines,0 --format=%H",
            "-m --dirstat --format=%H",
            "-m --first-parent -p --stat",
            "-m --first-parent --name-status --format=%P",
            "-m --diff-filter=M --name-status --format=%H",
            "-m --diff-filter=A --name-only --format=%H -- src",
            "-m --diff-filter=D --name-status --format=%H",
            "-m --diff-filter=A --oneline",
            "-m --diff-filter=M --stat",
            "-m --oneline",
            "-m -c -p --format=%H",
            "-m --cc -p --format=%H",
            "-m -c --name-status --oneline",
            "--cc -m --name-status --oneline",
            "-c -m -p --oneline",
            "-m --name-only --format=%H -- lib",
            "-m --name-status --format=%H -- src",
        ] {
            let mut args = vec!["log", "-n", "1"];
            args.extend(flags.split_ascii_whitespace());
            same(root, &args)?;
        }
        same(
            root,
            &["log", "-m", "-n", "2", "--name-status", "--format=%s"],
        )?;
        // An unchanged parent contributes no duplicate section. If all
        // parents match, Git retains one header unless a filter rejected it.
        let empty = git(
            root,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-p",
                "topic",
                "-m",
                "empty",
            ],
        )?;
        let empty = std::str::from_utf8(&empty.stdout)?.trim();
        let both = git(
            root,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-p",
                empty,
                "-m",
                "both",
            ],
        )?;
        let both = std::str::from_utf8(&both.stdout)?.trim();
        for id in [empty, both] {
            same(
                root,
                &["log", "-n", "1", "-m", "--name-status", "--oneline", id],
            )?;
            same(
                root,
                &[
                    "log",
                    "-n",
                    "1",
                    "-m",
                    "--name-status",
                    "--oneline",
                    "--diff-filter=A",
                    id,
                ],
            )?;
        }
    }
    Ok(())
}

fn annotate(root: &Path, args: &[&str], input: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(input)?;
    let expected = child.wait_with_output()?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"));
    let actual = in_process(&command, input)?;
    assert!(expected.status.success());
    assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    // Older fixture generators predate the Git 2.56 deprecation.
    if !expected.stderr.is_empty() || !args.contains(&"--stdin") {
        assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    }
    Ok(())
}

#[test]
fn history_queries_with_split_graph_and_newer_tip() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let ids = merge(root)?;
        git(root, &["tag", "-am", "release", "v6.18", "HEAD~2"])?;
        git(root, &["tag", "other", "HEAD"])?;
        git(
            root,
            &[
                "commit-graph",
                "write",
                "--reachable",
                "--changed-paths",
                "--split",
            ],
        )?;
        git(root, &["read-tree", "HEAD"])?;
        git(root, &["commit", "-qm", "new", "--allow-empty"])?;
        let head = git(root, &["rev-parse", "HEAD", "v6.18"])?;
        let mut input = head.stdout;
        for id in ids.iter().rev().chain(&ids) {
            writeln!(
                input,
                "commit {id} {} A{id}A {id}b",
                id.to_ascii_uppercase()
            )?;
        }
        write!(input, "missing {} and {}", "0".repeat(ids[0].len()), ids[0])?;
        for pass in 0..2 {
            if pass == 1 {
                git(root, &["repack", "-ad"])?;
                git(
                    root,
                    &[
                        "commit-graph",
                        "write",
                        "--reachable",
                        "--changed-paths",
                        "--split=no-merge",
                    ],
                )?;
            }
            for mode in ["--stdin", "--annotate-stdin"] {
                annotate(root, &["name-rev", "--tags", mode], &input)?;
                annotate(
                    root,
                    &["name-rev", "--tags", mode, "--name-only", "--exclude=other"],
                    &input,
                )?;
            }
            for args in [
                &[
                    "blame",
                    "--reverse",
                    "HEAD~3..HEAD",
                    "-L",
                    "1,2",
                    "--",
                    "init/main.c",
                ][..],
                &[
                    "blame",
                    "--reverse",
                    "--first-parent",
                    "HEAD~3..HEAD",
                    "--",
                    "init/main.c",
                ],
                &[
                    "describe",
                    "--tags",
                    "--long",
                    "--abbrev=10",
                    "--match",
                    "v6.18*",
                    "HEAD",
                ],
                &["log", "-n", "2", "--pretty=raw", "HEAD"],
                &[
                    "log",
                    "-n",
                    "5",
                    "--decorate=short",
                    "--decorate-refs=refs/tags/v6.18*",
                    "v6.18",
                ],
                &["log", "-n", "3", "--date=format:%Y/%m/%d", "HEAD"],
                &["log", "-n", "20", "--date-order", "HEAD"],
                &[
                    "log",
                    "-n",
                    "2",
                    "-m",
                    "--name-status",
                    "--format=%H",
                    "HEAD",
                ],
            ] {
                same(root, args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn graph_trailer_policy_depends_on_consumer_and_pack_damage_stops_output() -> Result {
    use crate::support::rgit;
    use std::fs;
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let ids = merge(root)?;
        git(root, &["tag", "v1", "HEAD~2"])?;
        git(root, &["tag", "tip"])?;
        git(root, &["repack", "-ad"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let objects = root.join(".git/objects");
        let graph = objects.join("info/commit-graph");
        let mut data = fs::read(&graph)?;
        *data.last_mut().ok_or("missing graph checksum")? ^= 1;
        let pack = fs::read_dir(objects.join("pack"))?
            .filter_map(|e| e.ok().map(|f| f.path()))
            .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .ok_or("pack")?;
        let check = |args: &[&str]| -> Result {
            let out = rgit(root, args)?;
            assert_eq!(out.status.code(), Some(128), "{hash} {args:?} {out:?}");
            assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{out:?}");
            Ok(())
        };
        fs::rename(&graph, objects.join("saved-graph"))?;
        fs::write(&graph, data)?;
        check(&["blame", "--reverse", "HEAD~2..HEAD", "--", "init/main.c"])?;
        // Only the trailer changed. Lazy history queries can still use these rows.
        same(root, &["describe", "--tags", "--match", "v*"])?;
        same(root, &["log", "-n", "2", "--date-order", "tip"])?;
        for mode in ["--stdin", "--annotate-stdin"] {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
            cmd.current_dir(root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
                .args(["name-rev", "--tags", mode]);
            let out = in_process(&cmd, ids[0].as_bytes())?;
            assert_eq!(out.status.code(), Some(128), "{hash} {mode}: {out:?}");
            assert!(out.stdout.is_empty());
        }
        fs::remove_file(&graph)?;
        fs::rename(objects.join("saved-graph"), &graph)?;
        let mut bytes = fs::read(&pack)?;
        *bytes.last_mut().ok_or("missing pack checksum")? ^= 1;
        fs::rename(&pack, objects.join("saved-pack"))?;
        fs::write(&pack, bytes)?;
        check(&["log", "-n", "1", "--pretty=raw", "tip"])?;
        check(&["describe", "--tags", "--match", "v*"])?;
        check(&["blame", "--reverse", "HEAD~2..HEAD", "--", "init/main.c"])?;
    }
    Ok(())
}

#[test]
fn seeded_graph_queries_match_git() -> Result {
    use crate::w50_read_hotspot_audit::{SplitMix64, runs};
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let ids = merge(root)?;
        git(root, &["tag", "v1", "HEAD~2"])?;
        git(root, &["tag", "tip"])?;
        git(root, &["repack", "-ad"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        for seed in 0..runs(3)? {
            eprintln!("seed={seed} hash={hash}");
            let mut rng = SplitMix64(0xb702 + seed);
            let mut tokens = Vec::new();
            for _ in 0..1 + rng.below(100) {
                writeln!(tokens, "{}", ids[rng.below(ids.len())])?;
            }
            let mode = if rng.chance(50) {
                "--stdin"
            } else {
                "--annotate-stdin"
            };
            annotate(root, &["name-rev", "--tags", mode], &tokens)?;
            let range = ["HEAD~2..HEAD", "HEAD^1..HEAD", "HEAD^2..HEAD"][rng.below(3)];
            let lines = if rng.chance(50) { "1,1" } else { "1,2" };
            same(
                root,
                &[
                    "blame",
                    "--reverse",
                    range,
                    "-L",
                    lines,
                    "--",
                    "init/main.c",
                ],
            )?;
            let count = (1 + rng.below(4)).to_string();
            let diff = ["--stat", "--name-only", "--name-status", "-p"][rng.below(4)];
            same(root, &["log", "-m", "-n", &count, diff, "--format=%H"])?;
        }
    }
    Ok(())
}

#[test]
fn sparse_pages_and_stdin_bound_work_by_the_requested_prefix() -> Result {
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
    for n in [128, 256, 512] {
        let dir = init("sha1")?;
        let root = dir.path();
        let mut stream = Vec::new();
        for mark in 1..=n {
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter T <t@t> {} +0000\ndata 1\nx\n",
                1700000000 + mark
            )?;
        }
        let ids = import(root, &stream)?;
        git(root, &["tag", "tip"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        for count in [1, 100] {
            let input = ids
                .iter()
                .rev()
                .take(count)
                .fold(Vec::new(), |mut bytes, id| {
                    bytes.extend_from_slice(id.as_bytes());
                    bytes.push(b'\n');
                    bytes
                });
            for mode in ["--stdin", "--annotate-stdin"] {
                reset_hotpath_counters();
                annotate(root, &["name-rev", "--tags", mode], &input)?;
                let work = hotpath_counters();
                eprintln!(
                    "n={n} {mode} {count} visits={} reads={}",
                    work.graph_visited_nodes, work.odb_commit_reads
                );
                assert_eq!(work.graph_visited_nodes, count);
                assert!(work.odb_commit_reads <= count + 4, "{work:?}");
            }
        }
        for option in [
            "--pretty=raw",
            "--decorate-refs=refs/tags/tip",
            "--date-order",
            "--date=format:%Y/%m/%d",
        ] {
            reset_hotpath_counters();
            same(root, &["log", "-n", "4", "--decorate", option, "tip"])?;
            let work = hotpath_counters();
            eprintln!(
                "n={n} {option} visits={} reads={} packed={}",
                work.graph_visited_nodes, work.odb_commit_reads, work.pack_record_reads
            );
            assert!((1..=12).contains(&work.odb_commit_reads), "{work:?}");
            assert!(
                work.graph_visited_nodes <= 6 && work.pack_record_reads <= 14,
                "{work:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn review_separate_parent_pickaxe_before_pagination() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    merge(root)?;
    let id = git(root, &["rev-parse", "HEAD:lib/b"])?;
    let object = format!("--find-object={}", std::str::from_utf8(&id.stdout)?.trim());
    for graph in [false, true] {
        if graph {
            git(root, &["commit-graph", "write", "--reachable"])?;
        }
        for filter in ["-Sb", "-G^b$", &object, "-Safter"] {
            for mode in ["--name-only", "--name-status", "-p"] {
                same(root, &["log", "-m", "-n", "1", filter, mode, "--format=%H"])?;
            }
        }
        same(
            root,
            &[
                "log",
                "-m",
                "-n1",
                "--topo-order",
                "-G^b$",
                "--name-only",
                "--format=%H",
            ],
        )?;
        same(
            root,
            &[
                "log",
                "-m",
                "-n1",
                "-G^b$",
                "--name-only",
                "--format=%H",
                "--",
                "lib",
            ],
        )?;
        same(
            root,
            &[
                "log",
                "-m",
                "-Safter",
                "--diff-filter=M",
                "--name-status",
                "--format=%H",
            ],
        )?;
    }
    Ok(())
}

#[test]
fn review_combined_directory_stats_and_patch() -> Result {
    let dir = init("sha256")?;
    let root = dir.path();
    merge(root)?;
    for mode in ["-c", "--cc"] {
        for stat in [
            "--dirstat=files,0",
            "--dirstat=lines,0",
            "--dirstat=changes,0",
        ] {
            same(root, &["log", "-n", "1", mode, stat, "-p", "--format=%H"])?;
            same(
                root,
                &["log", "-n", "1", mode, stat, "--stat", "--format=%H"],
            )?;
        }
    }
    Ok(())
}

#[test]
fn review_combined_compact_summary_uses_first_parent() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    merge(root)?;
    same(root, &["diff", "--compact-summary", "HEAD^!"])?;
    same(root, &["diff", "-p", "--compact-summary", "HEAD^!"])?;
    same(
        root,
        &[
            "diff",
            "--compact-summary",
            "HEAD",
            "HEAD^1",
            "HEAD^2",
            "--",
            "lib",
        ],
    )?;
    Ok(())
}
