//! Seeded 3-way differential MBT oracle for Layer 4 commit-graph-free
//! `merge-base`, `merge-base --all`, `merge-base --is-ancestor`, and
//! `merge-tree --write-tree` parity.
//!
//! Compares:
//!   (1) `rgit` WITHOUT `commit-graph` (ODB frontier-collapse path)
//!   (2) `rgit` WITH `commit-graph` (generation v2 path)
//!   (3) black-box C Git
//! across randomized DAGs with severe intentional clock skew (inverted, equal,
//! zero, and far-future timestamps), criss-cross merges, octopus merges (3–5
//! parents), unrelated roots, self/duplicate inputs, shallow boundaries,
//! corrupt/missing parents, and both SHA-1 & SHA-256 repositories.

use std::{collections::BTreeSet, fmt::Write as _, fs, io::Write as _, path::Path, process::Stdio};

use crate::support::{Result, git, git_command, rgit};

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, upper: usize) -> usize {
        (self.next() as usize) % upper
    }
}

fn git_version_at_least(major: u32, minor: u32) -> bool {
    let Ok(out) = std::process::Command::new("git").arg("--version").output() else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(ver) = text.split_whitespace().nth(2) else {
        return false;
    };
    let mut parts = ver.split('.');
    let Some(maj) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    let Some(min) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    (maj, min) >= (major, minor)
}

fn remove_commit_graph(root: &Path) -> Result {
    let info = root.join(".git/objects/info");
    let single = info.join("commit-graph");
    if single.exists() {
        fs::remove_file(single)?;
    }
    let dir = info.join("commit-graphs");
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}

fn fast_import(root: &Path, stream: &str) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet", "--force"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(stream.as_bytes())?;
    assert!(child.wait()?.success(), "fast-import failed");
    Ok(())
}

fn sorted_lines(bytes: &[u8]) -> Result<BTreeSet<String>> {
    Ok(std::str::from_utf8(bytes)?
        .lines()
        .map(str::to_owned)
        .collect())
}

fn exact_lines(bytes: &[u8]) -> Result<Vec<String>> {
    Ok(std::str::from_utf8(bytes)?
        .lines()
        .map(str::to_owned)
        .collect())
}

fn run_git_raw(root: &Path, args: &[&str]) -> Result<(Option<i32>, Vec<u8>)> {
    let out = git_command(root).args(args).output()?;
    Ok((out.status.code(), out.stdout))
}

fn run_rgit_raw(root: &Path, args: &[&str]) -> Result<(Option<i32>, Vec<u8>)> {
    let out = rgit(root, args)?;
    Ok((out.status.code(), out.stdout))
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_owned()
}

/// Generate a random DAG with intentional clock skew (inverted, identical,
/// zero, and far-future dates), criss-crosses, octopus merges (up to 4
/// parents), and unrelated roots, then verify 3-way parity across:
///   - rgit WITHOUT commit-graph
///   - rgit WITH commit-graph
///   - black-box C Git
fn verify_seeded_dag(seed: u64, object_format: &str, repack: bool) -> Result {
    let mut rng = SplitMix64::new(
        seed.wrapping_mul(0xD1B5_4A32_D192_ED03)
            ^ if object_format == "sha256" { 0x5A5A } else { 0 },
    );
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(
        root,
        &["init", "-qb", "main", "--object-format", object_format],
    )?;
    git(root, &["config", "gc.auto", "0"])?;

    let count = 20 + rng.below(10);
    // Skew timestamp modes: 0=all identical, 1=strictly backwards, 2=random extreme mix
    let date_mode = rng.below(3);
    let mut parents: Vec<Vec<usize>> = Vec::with_capacity(count);
    let mut stream = String::new();

    for i in 0..count {
        let mut ps = Vec::new();
        // Deliberately inject a canonical criss-cross gadget around nodes 6..10
        // when possible so every seed tests criss-cross LCAs too.
        if (i == 7 || i == 8) && count >= 11 {
            ps.push(5);
        } else if i == 9 && count >= 11 {
            ps.push(7);
            ps.push(8);
        } else if i == 10 && count >= 11 {
            ps.push(8);
            ps.push(7);
        } else if i > 0 {
            // Mix of roots (unrelated history), linear, 2-parent, and 3-4 parent octopus.
            let wanted = [0, 1, 1, 2, 2, 3, 4][rng.below(7)];
            for _ in 0..wanted.min(i) {
                let p = if rng.below(3) == 0 {
                    // Reach far back to create skewed shortcuts over ancient commits.
                    rng.below(i)
                } else {
                    i - 1 - rng.below(i.min(6))
                };
                if !ps.contains(&p) {
                    ps.push(p);
                }
            }
        }
        parents.push(ps.clone());

        let date: u64 = match date_mode {
            0 => 1_700_000_000,                      // all identical timestamps
            1 => 1_800_000_000 - (i as u64) * 3_600, // strictly decreasing (child < parent!)
            _ => match rng.below(6) {
                0 => 0,
                1 => 4_070_908_800, // year 2099
                2 => 100,
                3 => 1_700_000_000 + (rng.next() % 5),
                _ => 1_700_000_000 + (rng.next() % 100_000),
            },
        };
        let msg = format!("n{i}");
        write!(
            stream,
            "commit refs/heads/c{i}\nmark :{}\nauthor Skew <s@e.invalid> {date} +0000\ncommitter Skew <s@e.invalid> {date} +0000\ndata {}\n{msg}\n",
            i + 1,
            msg.len()
        )?;
        for (idx, &p) in ps.iter().enumerate() {
            let verb = if idx == 0 { "from" } else { "merge" };
            writeln!(stream, "{verb} :{}", p + 1)?;
        }
        let body = format!("seed={seed} node={i}\n");
        let fname = format!("f{}.txt", i % 4);
        write!(
            stream,
            "M 100644 inline {fname}\ndata {}\n{body}\n",
            body.len()
        )?;
    }

    fast_import(root, &stream)?;
    if repack {
        git(root, &["pack-refs", "--all"])?;
        git(root, &["repack", "-adq"])?;
    }

    // Build test query pairs including: self, roots, criss-cross, and random pairs.
    let mut pairs = vec![
        (0, 0),
        (0, count - 1),
        (count - 1, 0),
        (9, 10), // injected criss-cross
        (10, 9),
    ];
    for _ in 0..10 {
        pairs.push((rng.below(count), rng.below(count)));
    }
    let triples: Vec<(usize, usize, usize)> = (0..4)
        .map(|_| (rng.below(count), rng.below(count), rng.below(count)))
        .collect();

    // Phase A: rgit WITHOUT commit-graph + C Git baseline
    remove_commit_graph(root)?;
    let mut no_graph_all = Vec::new();
    let mut no_graph_plain = Vec::new();
    let mut no_graph_anc = Vec::new();
    let mut no_graph_many = Vec::new();
    let mut no_graph_mt = Vec::new();
    let check_merge_tree = git_version_at_least(2, 38);

    for &(l, r) in &pairs {
        let (ls, rs) = (format!("c{l}"), format!("c{r}"));
        let rg_all = run_rgit_raw(root, &["merge-base", "--all", &ls, &rs])?;
        let cg_all = run_git_raw(root, &["merge-base", "--all", &ls, &rs])?;
        assert_eq!(
            rg_all.0, cg_all.0,
            "seed={seed} {object_format} merge-base --all status mismatch ({ls},{rs})"
        );
        assert_eq!(
            sorted_lines(&rg_all.1)?,
            sorted_lines(&cg_all.1)?,
            "seed={seed} {object_format} merge-base --all set mismatch ({ls},{rs}) parents={parents:?}"
        );
        no_graph_all.push(exact_lines(&rg_all.1)?);

        let rg_plain = run_rgit_raw(root, &["merge-base", &ls, &rs])?;
        let cg_plain = run_git_raw(root, &["merge-base", &ls, &rs])?;
        assert_eq!(rg_plain.0, cg_plain.0);
        if rg_plain.0 == Some(0) {
            let valid = sorted_lines(&cg_all.1)?;
            assert!(
                valid.contains(&first_line(&rg_plain.1)),
                "seed={seed} plain merge-base not in valid LCA set"
            );
        }
        no_graph_plain.push(first_line(&rg_plain.1));

        let rg_anc = run_rgit_raw(root, &["merge-base", "--is-ancestor", &ls, &rs])?;
        let cg_anc = run_git_raw(root, &["merge-base", "--is-ancestor", &ls, &rs])?;
        assert_eq!(
            rg_anc.0, cg_anc.0,
            "seed={seed} {object_format} --is-ancestor mismatch ({ls},{rs}) parents={parents:?}"
        );
        assert!(rg_anc.1.is_empty());
        no_graph_anc.push(rg_anc.0);
    }

    for &(a, b, c) in &triples {
        let (sa, sb, sc) = (format!("c{a}"), format!("c{b}"), format!("c{c}"));
        let rg = run_rgit_raw(root, &["merge-base", "--all", &sa, &sb, &sc])?;
        let cg = run_git_raw(root, &["merge-base", "--all", &sa, &sb, &sc])?;
        assert_eq!(rg.0, cg.0);
        assert_eq!(
            sorted_lines(&rg.1)?,
            sorted_lines(&cg.1)?,
            "seed={seed} {object_format} 3-way merge-base --all mismatch ({sa},{sb},{sc})"
        );
        no_graph_many.push(exact_lines(&rg.1)?);
    }

    // Check merge-tree --write-tree on a handful of pairs (skipping unrelated
    // where C Git exits 128 without --allow-unrelated-histories).
    if check_merge_tree {
        for &(l, r) in pairs.iter().take(6) {
            let (ls, rs) = (format!("c{l}"), format!("c{r}"));
            let rg_mt = run_rgit_raw(root, &["merge-tree", "--write-tree", &ls, &rs])?;
            let cg_mt = run_git_raw(root, &["merge-tree", "--write-tree", &ls, &rs])?;
            assert_eq!(
                rg_mt.0, cg_mt.0,
                "seed={seed} {object_format} merge-tree exit code mismatch ({ls},{rs})"
            );
            if cg_mt.0 == Some(0) {
                assert_eq!(
                    first_line(&rg_mt.1),
                    first_line(&cg_mt.1),
                    "seed={seed} {object_format} merge-tree clean tree OID mismatch ({ls},{rs})"
                );
            }
            no_graph_mt.push((rg_mt.0, first_line(&rg_mt.1)));
        }
    }

    // The full list and the virtual merge must remain unchanged. For
    // multiple bases Git 2.56 can select a different single answer in
    // generation order, so compare against Git with the same graph.
    let generation_order = git_version_at_least(2, 56);
    git(root, &["commit-graph", "write", "--reachable"])?;
    for (idx, &(l, r)) in pairs.iter().enumerate() {
        let (ls, rs) = (format!("c{l}"), format!("c{r}"));
        let rg_all = run_rgit_raw(root, &["merge-base", "--all", &ls, &rs])?;
        assert_eq!(
            exact_lines(&rg_all.1)?,
            no_graph_all[idx],
            "seed={seed} {object_format} no-graph vs with-graph --all order mismatch ({ls},{rs})"
        );
        let rg_plain = run_rgit_raw(root, &["merge-base", &ls, &rs])?;
        if no_graph_all[idx].len() > 1 {
            assert_eq!(rg_plain.0, Some(0));
            assert!(no_graph_all[idx].contains(&first_line(&rg_plain.1)));
            if generation_order {
                let expected = run_git_raw(root, &["merge-base", &ls, &rs])?;
                assert_eq!(
                    rg_plain, expected,
                    "seed={seed} {object_format} graphed plain mismatch ({ls},{rs})"
                );
            }
        } else {
            assert_eq!(
                first_line(&rg_plain.1),
                no_graph_plain[idx],
                "seed={seed} {object_format} no-graph vs with-graph plain mismatch ({ls},{rs})"
            );
        }
        let rg_anc = run_rgit_raw(root, &["merge-base", "--is-ancestor", &ls, &rs])?;
        assert_eq!(rg_anc.0, no_graph_anc[idx]);
    }
    for (idx, &(a, b, c)) in triples.iter().enumerate() {
        let (sa, sb, sc) = (format!("c{a}"), format!("c{b}"), format!("c{c}"));
        let rg = run_rgit_raw(root, &["merge-base", "--all", &sa, &sb, &sc])?;
        assert_eq!(exact_lines(&rg.1)?, no_graph_many[idx]);
    }
    if check_merge_tree {
        for (idx, &(l, r)) in pairs.iter().take(6).enumerate() {
            let (ls, rs) = (format!("c{l}"), format!("c{r}"));
            let rg_mt = run_rgit_raw(root, &["merge-tree", "--write-tree", &ls, &rs])?;
            assert_eq!((rg_mt.0, first_line(&rg_mt.1)), no_graph_mt[idx]);
        }
    }

    // Phase C: apply a shallow boundary cut on an interior commit and verify
    // rgit (without commit-graph) STILL matches C Git 100%!
    remove_commit_graph(root)?;
    let cut_node = 4.min(count - 1);
    let cut_oid = first_line(&git(root, &["rev-parse", &format!("c{cut_node}")])?.stdout);
    fs::write(root.join(".git/shallow"), format!("{cut_oid}\n"))?;
    for &(l, r) in pairs.iter().take(8) {
        let (ls, rs) = (format!("c{l}"), format!("c{r}"));
        let rg_all = run_rgit_raw(root, &["merge-base", "--all", &ls, &rs])?;
        let cg_all = run_git_raw(root, &["merge-base", "--all", &ls, &rs])?;
        assert_eq!(
            rg_all.0, cg_all.0,
            "seed={seed} {object_format} shallow merge-base status mismatch ({ls},{rs})"
        );
        assert_eq!(
            sorted_lines(&rg_all.1)?,
            sorted_lines(&cg_all.1)?,
            "seed={seed} {object_format} shallow merge-base set mismatch ({ls},{rs})"
        );
        let rg_anc = run_rgit_raw(root, &["merge-base", "--is-ancestor", &ls, &rs])?;
        let cg_anc = run_git_raw(root, &["merge-base", "--is-ancestor", &ls, &rs])?;
        assert_eq!(
            rg_anc.0, cg_anc.0,
            "seed={seed} {object_format} shallow --is-ancestor mismatch ({ls},{rs})"
        );
    }
    Ok(())
}

#[test]
fn mbt_commit_graph_free_merge_base_and_merge_tree_match_cgit_and_commit_graph() -> Result {
    let seeds = std::env::var("RGIT_MBT_SEEDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(4);
    for object_format in ["sha1", "sha256"] {
        for seed in 1..=seeds {
            verify_seeded_dag(seed, object_format, seed % 2 == 0)?;
        }
    }
    Ok(())
}

/// Corrupt / missing parent object must fail closed (exit 128) in CLI
/// `merge-base`, `merge-base --is-ancestor`, and `merge-tree --write-tree`
/// when no commit-graph is present.
#[test]
fn cli_commit_graph_free_corrupt_missing_parent_fails_closed() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "user.name", "T"])?;
    git(root, &["config", "user.email", "t@e.invalid"])?;
    fs::write(root.join("a"), "base\n")?;
    git(root, &["add", "a"])?;
    git(root, &["commit", "-qm", "base"])?;
    let base_oid = first_line(&git(root, &["rev-parse", "HEAD"])?.stdout);
    fs::write(root.join("a"), "tip\n")?;
    git(root, &["commit", "-qam", "tip"])?;
    let tree_oid = first_line(&git(root, &["rev-parse", "HEAD^{tree}"])?.stdout);

    // Craft a commit pointing to a missing parent OID and update a branch to it.
    let missing_parent = "22".repeat(20);
    let raw_commit = format!(
        "tree {tree_oid}\nparent {missing_parent}\nauthor T <t@e.invalid> 1700000100 +0000\ncommitter T <t@e.invalid> 1700000100 +0000\n\nbroken\n"
    );
    let mut child = git_command(root)
        .args([
            "hash-object",
            "-w",
            "-t",
            "commit",
            "--stdin",
            "--literally",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(raw_commit.as_bytes())?;
    let out = child.wait_with_output()?;
    assert!(out.status.success());
    let broken_oid = first_line(&out.stdout);
    git(root, &["update-ref", "refs/heads/broken", &broken_oid])?;
    remove_commit_graph(root)?;

    for args in [
        vec!["merge-base", "broken", &base_oid],
        vec!["merge-base", "--all", "broken", &base_oid],
        vec!["merge-base", "--is-ancestor", &base_oid, "broken"],
        vec!["merge-tree", "--write-tree", "broken", &base_oid],
    ] {
        let res = rgit(root, &args)?;
        assert_eq!(
            res.status.code(),
            Some(128),
            "expected exit 128 on missing parent for {args:?}, got {:?}",
            res.status.code()
        );
    }
    Ok(())
}
