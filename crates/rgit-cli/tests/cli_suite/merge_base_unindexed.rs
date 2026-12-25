//! Merge bases of commits newer than the commit-graph file, against C Git.
use crate::support::{Result, git, git_command};
use std::{fmt::Write as _, io::Write as _, path::Path, process::Command, process::Stdio};

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// Import commits `range` of one random DAG. Marks persist between calls.
fn import(root: &Path, parents: &[Vec<usize>], from: usize, marks: &Path) -> Result {
    let mut stream = String::new();
    for (i, parents) in parents.iter().enumerate().skip(from) {
        // Dates repeat and run backwards, so they cannot stand in for
        // topology.
        let date = 1_700_000_000 + (i * 7919) % 50;
        write!(
            stream,
            "commit refs/heads/c{i}\nmark :{}\ncommitter t <t@example.invalid> {date} +0000\ndata 2\nc\n",
            i + 1
        )?;
        for (n, parent) in parents.iter().enumerate() {
            let verb = if n == 0 { "from" } else { "merge" };
            writeln!(stream, "{verb} :{}", parent + 1)?;
        }
        stream.push('\n');
    }
    let mut command = git_command(root);
    command
        .args(["fast-import", "--quiet", "--force"])
        .arg(format!("--export-marks={}", marks.display()));
    if from > 0 {
        command.arg(format!("--import-marks={}", marks.display()));
    }
    let mut child = command.stdin(Stdio::piped()).spawn()?;
    child
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(stream.as_bytes())?;
    assert!(child.wait()?.success());
    Ok(())
}

fn bases(mut command: Command, left: usize, right: usize) -> Result<Vec<String>> {
    let output = command
        .args([
            "merge-base",
            "--all",
            &format!("c{left}"),
            &format!("c{right}"),
        ])
        .output()?;
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    let mut ids: Vec<_> = String::from_utf8(output.stdout)?
        .lines()
        .map(str::to_owned)
        .collect();
    ids.sort();
    Ok(ids)
}

#[test]
fn merge_bases_match_git_when_the_graph_file_is_behind() -> Result {
    let seeds = std::env::var("RGIT_MBT_SEEDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(6u64);
    for seed in 1..=seeds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main"])?;
        let count = 24;
        let indexed = 1 + rng.below(count - 1);
        let parents: Vec<Vec<usize>> = (0..count)
            .map(|i| {
                let mut parents = Vec::new();
                // An occasional second root gives unrelated histories.
                let wanted = [1, 1, 2, 2, 3, 0][rng.below(6)];
                for _ in 0..wanted.min(i) {
                    let near = i - 1 - rng.below(i.min(6));
                    if !parents.contains(&near) {
                        parents.push(near);
                    }
                }
                parents
            })
            .collect();
        let marks = root.join("marks");
        import(root, &parents[..indexed], 0, &marks)?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        import(root, &parents, indexed, &marks)?;
        for _ in 0..14 {
            let (left, right) = (rng.below(count), rng.below(count));
            let mut rgit = Command::new(env!("CARGO_BIN_EXE_rgit"));
            rgit.current_dir(root);
            assert_eq!(
                bases(rgit, left, right)?,
                bases(git_command(root), left, right)?,
                "seed {seed}: c{left} c{right}, {indexed} indexed, {parents:?}"
            );
        }
    }
    Ok(())
}

/// Commits and links outside the graph file count against the same caller
/// budgets as the indexed ones.
#[test]
fn unindexed_commits_share_the_graph_budgets() -> Result {
    use rgit_core::{BStr, Error, GraphLimits, Repository};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    let commit = |message| git(root, &["commit", "--allow-empty", "-qm", message]);
    commit("base")?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    git(root, &["checkout", "-qb", "side"])?;
    commit("side")?;
    git(root, &["checkout", "-q", "main"])?;
    commit("main")?;
    let repo = Repository::discover(root)?;
    let bases = |left: &str, right: &str, max_commits, max_parent_links| {
        let limits = GraphLimits {
            max_commits,
            max_parent_links,
        };
        repo.merge_bases(BStr::new(left), BStr::new(right), limits)
    };
    let expected = text(&git(root, &["rev-parse", "main~1"])?.stdout);
    // Two unindexed tips with one link each, and their indexed parent.
    let found = bases("main", "side", 3, 2)?;
    assert_eq!(
        found.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [expected]
    );
    for (commits, links, limited) in [(2, 2, "commits"), (3, 1, "parent links")] {
        assert!(
            matches!(
                bases("main", "side", commits, links),
                Err(Error::GraphLimit { resource, .. }) if resource == limited
            ),
            "{commits} commits, {links} links"
        );
    }
    // The answer is the other tip itself, so no indexed link is followed.
    assert_eq!(bases("main", "main~1", 2, 1)?.len(), 1);
    assert!(matches!(
        bases("main", "main~1", 2, 0),
        Err(Error::GraphLimit { .. })
    ));
    Ok(())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}
