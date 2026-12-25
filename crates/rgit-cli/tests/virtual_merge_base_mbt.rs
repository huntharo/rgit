//! Seeded differential MBT, pinned parity regressions, DST failpoint recovery,
//! and native APFS write gates for recursive virtual merge bases (PWR-991).
#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::Path,
    process::{Output, Stdio},
};

use crate::support::{Result, git, git_command, rgit};
use crate::wave6_support::init;
#[cfg(any(debug_assertions, target_os = "macos"))]
use crate::wave6_support::{Driver::Rgit, command, success};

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

    fn range(&mut self, upper: usize) -> usize {
        (self.next() as usize) % upper
    }

    fn coin(&mut self) -> bool {
        self.next() & 1 == 1
    }
}

fn format_matrix(mut check: impl FnMut(&str, &str) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            check(hash, backend)?;
        }
    }
    Ok(())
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

fn init_clean(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    if !init(root, hash, backend)? {
        return Ok(false);
    }
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    Ok(true)
}

fn make_tree(root: &Path, files: &[(&str, &str, &[u8])]) -> Result<String> {
    if files.is_empty() {
        let mut child = git_command(root)
            .args(["mktree"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdin.take();
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "{out:?}");
        return Ok(String::from_utf8(out.stdout)?.trim().to_owned());
    }
    git(root, &["read-tree", "--empty"])?;
    for &(path, mode, content) in files {
        let oid = if mode == "160000" {
            std::str::from_utf8(content)?.to_owned()
        } else {
            let mut child = git_command(root)
                .args(["hash-object", "-w", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            child
                .stdin
                .take()
                .ok_or("missing stdin")?
                .write_all(content)?;
            let out = child.wait_with_output()?;
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout)?.trim().to_owned()
        };
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("{mode},{oid},{path}"),
            ],
        )?;
    }
    Ok(String::from_utf8(git(root, &["write-tree"])?.stdout)?
        .trim()
        .to_owned())
}

fn commit_tree(root: &Path, name: &str, parents: &[&str], tree: &str, t: usize) -> Result<String> {
    let mut cmd = git_command(root);
    cmd.args(["commit-tree", tree, "-m", name])
        .env("GIT_AUTHOR_DATE", format!("{} +0000", 1_800_000_000 + t))
        .env("GIT_COMMITTER_DATE", format!("{} +0000", 1_800_000_000 + t));
    for parent in parents {
        cmd.args(["-p", parent]);
    }
    let out = cmd.output()?;
    assert!(out.status.success(), "{out:?}");
    let oid = String::from_utf8(out.stdout)?.trim().to_owned();
    git(root, &["update-ref", &format!("refs/heads/{name}"), &oid])?;
    Ok(oid)
}

#[derive(Debug, PartialEq, Eq)]
struct MergeSnapshot {
    status: Option<i32>,
    stages: Vec<(String, String, Vec<u8>)>,
    worktree: BTreeMap<String, (bool, Vec<u8>)>,
}

fn capture_worktree(root: &Path) -> Result<BTreeMap<String, (bool, Vec<u8>)>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, (bool, Vec<u8>)>) -> Result {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_name() == ".git" {
                continue;
            }
            let meta = fs::symlink_metadata(&path)?;
            let rel = path
                .strip_prefix(base)?
                .to_string_lossy()
                .replace('\\', "/");
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path)?;
                out.insert(rel, (true, target.to_string_lossy().as_bytes().to_vec()));
            } else if meta.is_dir() {
                walk(base, &path, out)?;
            } else {
                out.insert(rel, (false, fs::read(&path)?));
            }
        }
        Ok(())
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map)?;
    Ok(map)
}

fn capture_merge_snapshot(root: &Path, out: &Output) -> Result<MergeSnapshot> {
    let raw = String::from_utf8(git(root, &["ls-files", "-s"])?.stdout)?;
    let mut stages = Vec::new();
    for line in raw.lines() {
        let (meta, path) = line.split_once('\t').ok_or("ls-files tab")?;
        let mut parts = meta.split_whitespace();
        let mode = parts.next().ok_or("mode")?;
        let oid = parts.next().ok_or("oid")?;
        let stage = parts.next().ok_or("stage")?;
        let bytes = if mode == "160000" {
            oid.as_bytes().to_vec()
        } else {
            git(root, &["cat-file", "blob", oid])?.stdout
        };
        stages.push((format!("{mode} {stage}"), path.to_owned(), bytes));
    }
    Ok(MergeSnapshot {
        status: out.status.code(),
        stages,
        worktree: capture_worktree(root)?,
    })
}

fn compare_twins(
    label: &str,
    hash: &str,
    backend: &str,
    build: impl Fn(&Path) -> Result<(String, String)>,
    merge_args: &[&str],
    check_merge_tree: bool,
) -> Result {
    let expected_dir = tempfile::tempdir()?;
    let actual_dir = tempfile::tempdir()?;
    let (expected, actual) = (expected_dir.path(), actual_dir.path());
    if !init_clean(expected, hash, backend)? {
        return Ok(());
    }
    assert!(init_clean(actual, hash, backend)?);
    let (left, right) = build(expected)?;
    let (left2, right2) = build(actual)?;
    assert_eq!((&left, &right), (&left2, &right2));

    if check_merge_tree {
        let mt_args = ["merge-tree", "--write-tree", "--no-messages", &left, &right];
        let want_mt = git_command(expected).args(mt_args).output()?;
        let got_mt = rgit(actual, &mt_args)?;
        assert_eq!(
            got_mt.status.code(),
            want_mt.status.code(),
            "{label} ({hash}/{backend}) merge-tree exit mismatch\ngot: {got_mt:?}\nwant: {want_mt:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&got_mt.stdout),
            String::from_utf8_lossy(&want_mt.stdout),
            "{label} ({hash}/{backend}) merge-tree stdout mismatch"
        );
        // Every blob referenced by merge-tree's output tree and conflict stages
        // must be readable and pass strict fsck.
        let mt_text = String::from_utf8(got_mt.stdout)?;
        if let Some(tree_id) = mt_text.lines().next() {
            git(actual, &["cat-file", "-p", tree_id])?;
        }
        for line in mt_text.lines().skip(1) {
            let mut parts = line.split_whitespace();
            let mode = parts.next().unwrap_or("");
            if let Some(oid) = parts.next()
                && mode != "160000"
            {
                git(actual, &["cat-file", "blob", oid])?;
            }
        }
    }

    git(
        expected,
        &["reset", "--hard", &format!("refs/heads/{left}")],
    )?;
    git(actual, &["reset", "--hard", &format!("refs/heads/{left}")])?;

    let mut args = vec!["merge"];
    args.extend_from_slice(merge_args);
    args.extend(["-m", "combine", &right]);
    let want_m = git_command(expected).args(&args).output()?;
    let got_m = rgit(actual, &args)?;
    let want_snap = capture_merge_snapshot(expected, &want_m)?;
    let got_snap = capture_merge_snapshot(actual, &got_m)?;
    assert_eq!(
        got_snap,
        want_snap,
        "{label} ({hash}/{backend}) merge snapshot mismatch\nrgit stderr: {}\ngit stderr: {}",
        String::from_utf8_lossy(&got_m.stderr),
        String::from_utf8_lossy(&want_m.stderr),
    );
    git(actual, &["fsck", "--strict"])?;
    Ok(())
}

type TreeSpec = Vec<(String, String, Vec<u8>)>;

fn commit_spec(
    root: &Path,
    name: &str,
    parents: &[&str],
    spec: &TreeSpec,
    t: usize,
) -> Result<String> {
    let refs: Vec<(&str, &str, &[u8])> = spec
        .iter()
        .map(|(p, m, c)| (p.as_str(), m.as_str(), c.as_slice()))
        .collect();
    let tree = make_tree(root, &refs)?;
    commit_tree(root, name, parents, &tree, t)
}

fn mutate_tree(rng: &mut SplitMix64, base: &TreeSpec, tag: &str, allow_symlinks: bool) -> TreeSpec {
    let mut map: BTreeMap<String, (String, Vec<u8>)> = base
        .iter()
        .map(|(p, m, c)| (p.clone(), (m.clone(), c.clone())))
        .collect();

    // 1. Text file: keep, edit top, edit bottom, edit middle, or delete.
    match rng.range(5) {
        0 => {}
        1 => {
            map.insert(
                "text.txt".into(),
                (
                    "100644".into(),
                    format!("{tag}\nmid1\nmid2\nmid3\nend\n").into_bytes(),
                ),
            );
        }
        2 => {
            map.insert(
                "text.txt".into(),
                (
                    "100644".into(),
                    format!("top\nmid1\nmid2\nmid3\n{tag}\n").into_bytes(),
                ),
            );
        }
        3 => {
            map.insert(
                "text.txt".into(),
                ("100644".into(), format!("{tag}-all\n").into_bytes()),
            );
        }
        _ => {
            map.remove("text.txt");
        }
    }

    // 2. Mode file: toggle 100644 / 100755 with same or edited content.
    match rng.range(4) {
        0 => {}
        1 => {
            map.insert("mode.sh".into(), ("100644".into(), b"same\n".to_vec()));
        }
        2 => {
            map.insert("mode.sh".into(), ("100755".into(), b"same\n".to_vec()));
        }
        _ => {
            let mode = if rng.coin() { "100755" } else { "100644" };
            map.insert(
                "mode.sh".into(),
                (mode.into(), format!("{tag}\n").into_bytes()),
            );
        }
    }

    // 3. Binary file: absent, keep, or distinct NUL-containing payload.
    match rng.range(4) {
        0 => {}
        1 => {
            map.insert(
                "bin.dat".into(),
                ("100644".into(), format!("\0bin-{tag}").into_bytes()),
            );
        }
        2 => {
            map.insert(
                "bin.dat".into(),
                ("100755".into(), format!("\0bin-{tag}").into_bytes()),
            );
        }
        _ => {
            map.remove("bin.dat");
        }
    }

    // 4. Symlink / regular distinct-type path (Unix only).
    if allow_symlinks {
        match rng.range(4) {
            0 => {}
            1 => {
                map.insert(
                    "link".into(),
                    ("120000".into(), format!("target-{tag}").into_bytes()),
                );
            }
            2 => {
                map.insert(
                    "link".into(),
                    ("100644".into(), format!("reg-{tag}\n").into_bytes()),
                );
            }
            _ => {
                map.remove("link");
            }
        }
    }

    // 5. D/F path: file `df`, directory `df/child`, or absent.
    match rng.range(3) {
        0 => {
            map.remove("df/child");
            map.insert(
                "df".into(),
                ("100644".into(), format!("file-{tag}\n").into_bytes()),
            );
        }
        1 => {
            map.remove("df");
            map.insert(
                "df/child".into(),
                ("100644".into(), format!("child-{tag}\n").into_bytes()),
            );
        }
        _ => {}
    }

    // 6. Rename candidate: keep `orig.txt`, rename to `ren_a.txt` or `ren_b.txt`.
    match rng.range(4) {
        0 => {}
        1 => {
            map.remove("orig.txt");
            map.remove("ren_b.txt");
            map.insert(
                "ren_a.txt".into(),
                (
                    "100644".into(),
                    format!("l1\nl2\nl3\nl4\n{tag}\n").into_bytes(),
                ),
            );
        }
        2 => {
            map.remove("orig.txt");
            map.remove("ren_a.txt");
            map.insert(
                "ren_b.txt".into(),
                (
                    "100644".into(),
                    format!("l1\nl2\nl3\nl4\n{tag}\n").into_bytes(),
                ),
            );
        }
        _ => {
            if map.contains_key("orig.txt") {
                map.insert(
                    "orig.txt".into(),
                    (
                        "100644".into(),
                        format!("{tag}\nl2\nl3\nl4\nl5\n").into_bytes(),
                    ),
                );
            }
        }
    }

    map.into_iter().map(|(p, (m, c))| (p, m, c)).collect()
}

fn run_mbt_seed(seed: u64) -> Result {
    let mut rng = SplitMix64::new(seed);
    let hash = if rng.coin() { "sha1" } else { "sha256" };
    let backend = if rng.coin() { "files" } else { "reftable" };
    let depth = 1 + rng.range(3); // depth 1..=3
    let three_bases = depth == 1 && rng.coin();
    let style = match rng.range(3) {
        0 => "merge",
        1 => "diff3",
        _ => "zdiff3",
    };
    let strategy_opt: Option<&str> = match rng.range(5) {
        0 => None,
        1 => Some("ours"),
        2 => Some("theirs"),
        3 => Some("ignore-space-change"),
        _ => {
            if git_version_at_least(2, 45) {
                Some("no-renames")
            } else {
                // Git 2.43's merge-ort ignores -X no-renames inside virtual
                // merge bases (fixed in Git 2.45+); record skip and exercise
                // high-threshold rename propagation on older C Git instead.
                eprintln!(
                    "SKIP mbt seed={seed} -X no-renames: C Git < 2.45 ignores no-renames in virtual bases"
                );
                Some("find-renames=95%")
            }
        }
    };
    let allow_symlinks = cfg!(unix);

    let root_spec: TreeSpec = vec![
        (
            "orig.txt".into(),
            "100644".into(),
            b"l1\nl2\nl3\nl4\nl5\n".to_vec(),
        ),
        (
            "text.txt".into(),
            "100644".into(),
            b"top\nmid1\nmid2\nmid3\nend\n".to_vec(),
        ),
    ];

    let mut levels: Vec<Vec<(String, TreeSpec)>> = Vec::new();
    let mut prev_spec_a = root_spec.clone();
    let mut prev_spec_b = root_spec.clone();
    for lvl in 0..depth {
        let mut layer = Vec::new();
        let sa = mutate_tree(&mut rng, &prev_spec_a, &format!("a{lvl}"), allow_symlinks);
        let sb = mutate_tree(&mut rng, &prev_spec_b, &format!("b{lvl}"), allow_symlinks);
        layer.push((format!("a{lvl}"), sa.clone()));
        layer.push((format!("b{lvl}"), sb.clone()));
        if three_bases {
            let sc = mutate_tree(&mut rng, &root_spec, "c0", allow_symlinks);
            layer.push(("c0".into(), sc));
        }
        prev_spec_a = sa;
        prev_spec_b = sb;
        levels.push(layer);
    }
    let left_spec = mutate_tree(&mut rng, &prev_spec_a, "L", allow_symlinks);
    let right_spec = mutate_tree(&mut rng, &prev_spec_b, "R", allow_symlinks);

    let merge_args: Vec<&str> = match strategy_opt {
        Some(opt) => vec!["-X", opt],
        None => Vec::new(),
    };
    let check_mt = strategy_opt.is_none();

    compare_twins(
        &format!(
            "mbt seed={seed} depth={depth} three_bases={three_bases} style={style} opt={strategy_opt:?}"
        ),
        hash,
        backend,
        |root| {
            git(root, &["config", "merge.conflictStyle", style])?;
            let o = commit_spec(root, "O", &[], &root_spec, 0)?;
            let mut prev = vec![o];
            let mut time = 1usize;
            for layer in &levels {
                let mut next = Vec::new();
                for (idx, (name, spec)) in layer.iter().enumerate() {
                    let parents: Vec<&str> = if prev.len() == 1 {
                        vec![prev[0].as_str()]
                    } else if idx % 2 == 0 {
                        prev.iter().map(String::as_str).collect()
                    } else {
                        prev.iter().rev().map(String::as_str).collect()
                    };
                    next.push(commit_spec(root, name, &parents, spec, time)?);
                    time += 1;
                }
                prev = next;
            }
            let p_left: Vec<&str> = prev.iter().map(String::as_str).collect();
            let p_right: Vec<&str> = prev.iter().rev().map(String::as_str).collect();
            commit_spec(root, "L", &p_left, &left_spec, time + 1)?;
            commit_spec(root, "R", &p_right, &right_spec, time + 2)?;
            Ok(("L".into(), "R".into()))
        },
        &merge_args,
        check_mt,
    )
}

// upstream=t6401
#[test]
fn criss_cross_dag_mbt_matches_c_git_across_formats() -> Result {
    let runs: u64 = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(12);
    for seed in 1..=runs {
        run_mbt_seed(seed)?;
    }
    Ok(())
}

// upstream=t6401
#[test]
fn virtual_base_binary_mode_symlink_df_and_dir_rename_match_c_git() -> Result {
    type Entries<'a> = Vec<(&'a str, &'a str, &'a [u8])>;
    type CrissCrossCase<'a> = (
        &'a str,
        Entries<'a>,
        Entries<'a>,
        Entries<'a>,
        Entries<'a>,
        Entries<'a>,
        Option<(&'a str, &'a str)>,
    );
    let cases: Vec<CrissCrossCase<'_>> = vec![
        (
            "binary add/add 100644",
            vec![],
            vec![("b", "100644", b"\0A")],
            vec![("b", "100644", b"\0B")],
            vec![("b", "100644", b"\0A")],
            vec![("b", "100644", b"\0C")],
            None,
        ),
        (
            "binary add/add 100755 vs 100644",
            vec![],
            vec![("b", "100755", b"\0A")],
            vec![("b", "100644", b"\0B")],
            vec![("b", "100644", b"\0A")],
            vec![("b", "100755", b"\0C")],
            None,
        ),
        (
            "binary mod/mod",
            vec![("b", "100644", b"\0O")],
            vec![("b", "100644", b"\0A")],
            vec![("b", "100644", b"\0B")],
            vec![("b", "100644", b"\0A")],
            vec![("b", "100644", b"\0C")],
            None,
        ),
        (
            "binary mod/mod preserves merged executable mode in virtual base (shrunk from MBT seed 20)",
            vec![("b", "100644", b"\0O")],
            vec![("b", "100755", b"\0A")],
            vec![("b", "100644", b"\0B")],
            vec![("b", "100755", b"\0L")],
            vec![("b", "100755", b"\0R")],
            None,
        ),
        (
            "mode add/add 644 vs 755 same blob",
            vec![],
            vec![("f", "100644", b"same\n")],
            vec![("f", "100755", b"same\n")],
            vec![("f", "100644", b"same\n")],
            vec![("f", "100755", b"same\n")],
            None,
        ),
        (
            "mode add/add 755 vs 644 same blob",
            vec![],
            vec![("f", "100755", b"same\n")],
            vec![("f", "100644", b"same\n")],
            vec![("f", "100644", b"same\n")],
            vec![("f", "100755", b"same\n")],
            None,
        ),
        (
            "D/F in virtual base L=file R=dir",
            vec![],
            vec![("d", "100644", b"fileA\n")],
            vec![("d/x", "100644", b"xB\n")],
            vec![("d", "100644", b"fileL\n")],
            vec![("d/x", "100644", b"xR\n")],
            None,
        ),
        (
            "D/F in virtual base L=file R=file2",
            vec![],
            vec![("d", "100644", b"fileA\n")],
            vec![("d/x", "100644", b"xB\n")],
            vec![("d", "100644", b"fileA\n")],
            vec![("d", "100644", b"fileR\n")],
            None,
        ),
        (
            "D/F in virtual base identical L==R",
            vec![],
            vec![("d", "100644", b"fileA\n")],
            vec![("d/x", "100644", b"xB\n")],
            vec![("d", "100644", b"fileA\n")],
            vec![("d", "100644", b"fileA\n")],
            None,
        ),
        (
            "dir rename suppressed in virtual base (true)",
            vec![
                ("old/f1", "100644", b"one\n"),
                ("old/f2", "100644", b"two\n"),
            ],
            vec![
                ("new/f1", "100644", b"one\n"),
                ("new/f2", "100644", b"two\n"),
            ],
            vec![
                ("old/added", "100644", b"added\n"),
                ("old/f1", "100644", b"one\n"),
                ("old/f2", "100644", b"two\n"),
            ],
            vec![
                ("new/added", "100644", b"addedL\n"),
                ("new/f1", "100644", b"one\n"),
                ("new/f2", "100644", b"two\n"),
            ],
            vec![
                ("new/f1", "100644", b"one\n"),
                ("new/f2", "100644", b"two\n"),
                ("old/added", "100644", b"addedR\n"),
            ],
            Some(("merge.directoryRenames", "true")),
        ),
        (
            "dir rename suppressed in virtual base (conflict)",
            vec![
                ("old/f1", "100644", b"one\n"),
                ("old/f2", "100644", b"two\n"),
            ],
            vec![
                ("new/f1", "100644", b"one\n"),
                ("new/f2", "100644", b"two\n"),
            ],
            vec![
                ("old/added", "100644", b"added\n"),
                ("old/f1", "100644", b"one\n"),
                ("old/f2", "100644", b"two\n"),
            ],
            vec![
                ("new/added", "100644", b"addedL\n"),
                ("new/f1", "100644", b"one\n"),
                ("new/f2", "100644", b"two\n"),
            ],
            vec![
                ("new/f1", "100644", b"one\n"),
                ("new/f2", "100644", b"two\n"),
                ("old/added", "100644", b"addedR\n"),
            ],
            Some(("merge.directoryRenames", "conflict")),
        ),
        (
            "1-to-2 rename/rename content conflict in virtual base (shrunk from MBT seed 1)",
            vec![("ren.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nO\n")],
            vec![("ren_a.txt", "100644", b"l1\nl2\nl3\nl4\nl5\na0\n")],
            vec![("ren_b.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nb0\n")],
            vec![("ren_a.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nL\n")],
            vec![("ren_b.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nR\n")],
            None,
        ),
        (
            "1-to-2 rename/rename occupied destination in virtual base",
            vec![("ren.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nO\n")],
            vec![("ren_a.txt", "100644", b"l1\nl2\nl3\nl4\nl5\na0\n")],
            vec![
                ("ren_b.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nb0\n"),
                ("ren_a.txt", "100644", b"other_a\n"),
            ],
            vec![("ren_a.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nL\n")],
            vec![
                ("ren_b.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nR\n"),
                ("ren_a.txt", "100644", b"other_a\n"),
            ],
            None,
        ),
        (
            "rename/delete in virtual base preserves base blob",
            vec![("ren.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nO\n")],
            vec![("ren_a.txt", "100644", b"l1\nl2\nl3\nl4\nl5\na0\n")],
            vec![],
            vec![("ren_a.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nL\n")],
            vec![("ren_a.txt", "100644", b"l1\nl2\nl3\nl4\nl5\nR\n")],
            None,
        ),
    ];

    // Also pin 3-base binary add/add/add (shrunk from MBT seed 3: empty virtual
    // blob from first binary add/add colliding with a third binary base).
    format_matrix(|hash, backend| {
        compare_twins(
            "3-base binary add/add/add keeps empty virtual blob (shrunk from MBT seed 3)",
            hash,
            backend,
            |root| {
                let co = commit_tree(root, "O", &[], &make_tree(root, &[])?, 0)?;
                let b0 = commit_tree(
                    root,
                    "B0",
                    &[&co],
                    &make_tree(root, &[("bin.dat", "100755", b"\0A")])?,
                    1,
                )?;
                let b1 = commit_tree(
                    root,
                    "B1",
                    &[&co],
                    &make_tree(root, &[("bin.dat", "100644", b"\0B")])?,
                    2,
                )?;
                let b2 = commit_tree(
                    root,
                    "B2",
                    &[&co],
                    &make_tree(root, &[("bin.dat", "100755", b"\0C")])?,
                    3,
                )?;
                commit_tree(
                    root,
                    "L",
                    &[&b0, &b1, &b2],
                    &make_tree(root, &[("bin.dat", "100644", b"\0L")])?,
                    4,
                )?;
                commit_tree(
                    root,
                    "R",
                    &[&b2, &b1, &b0],
                    &make_tree(root, &[("bin.dat", "100755", b"\0R")])?,
                    5,
                )?;
                Ok(("L".into(), "R".into()))
            },
            &[],
            true,
        )
    })?;

    for (name, o, a, b, l, r, cfg) in &cases {
        format_matrix(|hash, backend| {
            compare_twins(
                name,
                hash,
                backend,
                |root| {
                    if let Some((k, v)) = cfg {
                        git(root, &["config", k, v])?;
                    }
                    let co = commit_tree(root, "O", &[], &make_tree(root, o)?, 0)?;
                    let ca = commit_tree(root, "A", &[&co], &make_tree(root, a)?, 1)?;
                    let cb = commit_tree(root, "B", &[&co], &make_tree(root, b)?, 2)?;
                    commit_tree(root, "L", &[&ca, &cb], &make_tree(root, l)?, 3)?;
                    commit_tree(root, "R", &[&cb, &ca], &make_tree(root, r)?, 4)?;
                    Ok(("L".into(), "R".into()))
                },
                &[],
                true,
            )
        })?;
    }

    #[cfg(unix)]
    {
        let symlink_cases = [
            (
                "symlink vs regular add/add in virtual base (both pick symlink)",
                vec![],
                vec![("s", "120000", b"targetA".as_slice())],
                vec![("s", "100644", b"regB\n".as_slice())],
                vec![("s", "120000", b"targetA".as_slice())],
                vec![("s", "120000", b"targetR".as_slice())],
            ),
            (
                "symlink vs regular mod/mod in virtual base (O=reg)",
                vec![("s", "100644", b"reg0\n".as_slice())],
                vec![("s", "120000", b"targetA".as_slice())],
                vec![("s", "100644", b"regB\n".as_slice())],
                vec![("s", "100644", b"regB\n".as_slice())],
                vec![("s", "100644", b"regR\n".as_slice())],
            ),
            (
                "symlink vs regular add/add in virtual base (opposite in L/R)",
                vec![],
                vec![("s", "120000", b"targetA".as_slice())],
                vec![("s", "100644", b"regB\n".as_slice())],
                vec![("s", "100644", b"regB\n".as_slice())],
                vec![("s", "120000", b"targetA".as_slice())],
            ),
            (
                "symlink base replaced by two regular files in virtual base (shrunk from MBT seed 46)",
                vec![("link", "120000", b"target-base".as_slice())],
                vec![("link", "100644", b"reg-a\n".as_slice())],
                vec![("link", "100644", b"reg-b\n".as_slice())],
                vec![("link", "120000", b"target-L".as_slice())],
                vec![("link", "100644", b"reg-R\n".as_slice())],
            ),
        ];
        for (name, o, a, b, l, r) in &symlink_cases {
            compare_twins(
                name,
                "sha1",
                "files",
                |root| {
                    let co = commit_tree(root, "O", &[], &make_tree(root, o)?, 0)?;
                    let ca = commit_tree(root, "A", &[&co], &make_tree(root, a)?, 1)?;
                    let cb = commit_tree(root, "B", &[&co], &make_tree(root, b)?, 2)?;
                    commit_tree(root, "L", &[&ca, &cb], &make_tree(root, l)?, 3)?;
                    commit_tree(root, "R", &[&cb, &ca], &make_tree(root, r)?, 4)?;
                    Ok(("L".into(), "R".into()))
                },
                &[],
                true,
            )?;
        }
        // Symlink base replaced by differing-mode regular files keeps mode
        // conflicts unmerged even when one side is empty or -X ours/-X theirs
        // resolves content cleanly.
        compare_twins(
            "symlink base replaced by 644 vs 755 empty stays conflicted",
            "sha1",
            "files",
            |root| {
                let o = commit_tree(
                    root,
                    "O",
                    &[],
                    &make_tree(root, &[("f", "120000", b"target")])?,
                    0,
                )?;
                commit_tree(
                    root,
                    "L",
                    &[&o],
                    &make_tree(root, &[("f", "100644", b"a\n")])?,
                    1,
                )?;
                commit_tree(
                    root,
                    "R",
                    &[&o],
                    &make_tree(root, &[("f", "100755", b"")])?,
                    2,
                )?;
                Ok(("L".into(), "R".into()))
            },
            &[],
            true,
        )?;
        for opt in ["ours", "theirs"] {
            compare_twins(
                &format!("symlink base replaced by 644 vs 755 with -X {opt} stays conflicted"),
                "sha1",
                "files",
                |root| {
                    let o = commit_tree(
                        root,
                        "O",
                        &[],
                        &make_tree(root, &[("f", "120000", b"target")])?,
                        0,
                    )?;
                    commit_tree(
                        root,
                        "L",
                        &[&o],
                        &make_tree(root, &[("f", "100644", b"a\n")])?,
                        1,
                    )?;
                    commit_tree(
                        root,
                        "R",
                        &[&o],
                        &make_tree(root, &[("f", "100755", b"b\n")])?,
                        2,
                    )?;
                    Ok(("L".into(), "R".into()))
                },
                &["-X", opt],
                false,
            )?;
        }
    }

    // Add/add with differing executable bits stays unmerged even when one side
    // is empty or -X ours/-X theirs resolves content cleanly.
    compare_twins(
        "add/add 644 vs 755 empty stays conflicted",
        "sha1",
        "files",
        |root| {
            let o = commit_tree(root, "O", &[], &make_tree(root, &[])?, 0)?;
            commit_tree(
                root,
                "L",
                &[&o],
                &make_tree(root, &[("f", "100644", b"a\n")])?,
                1,
            )?;
            commit_tree(
                root,
                "R",
                &[&o],
                &make_tree(root, &[("f", "100755", b"")])?,
                2,
            )?;
            Ok(("L".into(), "R".into()))
        },
        &[],
        true,
    )?;
    for opt in ["ours", "theirs"] {
        compare_twins(
            &format!("add/add 644 vs 755 with -X {opt} stays conflicted"),
            "sha1",
            "files",
            |root| {
                let o = commit_tree(root, "O", &[], &make_tree(root, &[])?, 0)?;
                commit_tree(
                    root,
                    "L",
                    &[&o],
                    &make_tree(root, &[("f", "100644", b"a\n")])?,
                    1,
                )?;
                commit_tree(
                    root,
                    "R",
                    &[&o],
                    &make_tree(root, &[("f", "100755", b"b\n")])?,
                    2,
                )?;
                Ok(("L".into(), "R".into()))
            },
            &["-X", opt],
            false,
        )?;
    }

    // merge-tree must still enforce custom merge-driver and conflict-marker-size
    // capability refusals on binary add/add merges before writing any objects.
    for attr_line in [
        b"*.bin merge=custom\n".as_slice(),
        b"*.bin conflict-marker-size=10\n".as_slice(),
    ] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        assert!(init_clean(root, "sha1", "files")?);
        let o = commit_tree(
            root,
            "O",
            &[],
            &make_tree(root, &[(".gitattributes", "100644", attr_line)])?,
            0,
        )?;
        commit_tree(
            root,
            "L",
            &[&o],
            &make_tree(
                root,
                &[
                    (".gitattributes", "100644", attr_line),
                    ("a.bin", "100644", b"\0L"),
                ],
            )?,
            1,
        )?;
        commit_tree(
            root,
            "R",
            &[&o],
            &make_tree(
                root,
                &[
                    (".gitattributes", "100644", attr_line),
                    ("a.bin", "100644", b"\0R"),
                ],
            )?,
            2,
        )?;
        let before = git(root, &["count-objects", "-v"])?.stdout;
        let out = rgit(root, &["merge-tree", "--write-tree", "L", "R"])?;
        assert!(
            !out.status.success(),
            "expected capability refusal for {:?}: {out:?}",
            String::from_utf8_lossy(attr_line)
        );
        assert_eq!(git(root, &["count-objects", "-v"])?.stdout, before);
    }
    Ok(())
}

// upstream=t6401
#[test]
fn virtual_base_strategy_options_and_zdiff3_depth3_match_c_git() -> Result {
    // 1. -X ours / -X theirs apply only to the outer merge, not the inner virtual base.
    for (opt, l_content, r_content) in [
        ("theirs", b"A\n2\nL\n".as_slice(), b"B\n2\n3\n".as_slice()),
        ("ours", b"A\n2\n3\n".as_slice(), b"B\n2\nR\n".as_slice()),
    ] {
        compare_twins(
            &format!("-X {opt} outer-only"),
            "sha1",
            "files",
            |root| {
                let co = commit_tree(
                    root,
                    "O",
                    &[],
                    &make_tree(root, &[("f", "100644", b"1\n2\n3\n")])?,
                    0,
                )?;
                let ca = commit_tree(
                    root,
                    "A",
                    &[&co],
                    &make_tree(root, &[("f", "100644", b"A\n2\n3\n")])?,
                    1,
                )?;
                let cb = commit_tree(
                    root,
                    "B",
                    &[&co],
                    &make_tree(root, &[("f", "100644", b"B\n2\n3\n")])?,
                    2,
                )?;
                commit_tree(
                    root,
                    "L",
                    &[&ca, &cb],
                    &make_tree(root, &[("f", "100644", l_content)])?,
                    3,
                )?;
                commit_tree(
                    root,
                    "R",
                    &[&cb, &ca],
                    &make_tree(root, &[("f", "100644", r_content)])?,
                    4,
                )?;
                Ok(("L".into(), "R".into()))
            },
            &["-X", opt],
            false,
        )?;
    }

    // 2. -X ignore-space-change propagates into inner virtual base.
    compare_twins(
        "-X ignore-space-change in virtual base",
        "sha256",
        "reftable",
        |root| {
            let co = commit_tree(
                root,
                "O",
                &[],
                &make_tree(root, &[("f", "100644", b"a b\n")])?,
                0,
            )?;
            let ca = commit_tree(
                root,
                "A",
                &[&co],
                &make_tree(root, &[("f", "100644", b"a  b\n")])?,
                1,
            )?;
            let cb = commit_tree(
                root,
                "B",
                &[&co],
                &make_tree(root, &[("f", "100644", b"a   b\n")])?,
                2,
            )?;
            commit_tree(
                root,
                "L",
                &[&ca, &cb],
                &make_tree(root, &[("f", "100644", b"a  b\nc\n")])?,
                3,
            )?;
            commit_tree(
                root,
                "R",
                &[&cb, &ca],
                &make_tree(root, &[("f", "100644", b"a   b\nd\n")])?,
                4,
            )?;
            Ok(("L".into(), "R".into()))
        },
        &["-X", "ignore-space-change"],
        false,
    )?;

    // 3. -X renormalize propagates into inner virtual base.
    compare_twins(
        "-X renormalize in virtual base",
        "sha1",
        "files",
        |root| {
            let attrs = (".gitattributes", "100644", b"* text=auto\n".as_slice());
            let co = commit_tree(
                root,
                "O",
                &[],
                &make_tree(root, &[attrs, ("f", "100644", b"a\r\nb\r\n")])?,
                0,
            )?;
            let ca = commit_tree(
                root,
                "A",
                &[&co],
                &make_tree(root, &[attrs, ("f", "100644", b"a\nb\n")])?,
                1,
            )?;
            let cb = commit_tree(
                root,
                "B",
                &[&co],
                &make_tree(root, &[attrs, ("f", "100644", b"a\r\nb\r\nc\r\n")])?,
                2,
            )?;
            commit_tree(
                root,
                "L",
                &[&ca, &cb],
                &make_tree(root, &[attrs, ("f", "100644", b"a\nb\nd\n")])?,
                3,
            )?;
            commit_tree(
                root,
                "R",
                &[&cb, &ca],
                &make_tree(root, &[attrs, ("f", "100644", b"a\r\nb\r\nc\r\ne\r\n")])?,
                4,
            )?;
            Ok(("L".into(), "R".into()))
        },
        &["-X", "renormalize"],
        false,
    )?;

    // 4. zdiff3 at depth 3 with shared prefix line pulled outside inner markers.
    format_matrix(|hash, backend| {
        compare_twins(
            "zdiff3 depth-3",
            hash,
            backend,
            |root| {
                git(root, &["config", "merge.conflictStyle", "zdiff3"])?;
                let o = commit_tree(
                    root,
                    "O",
                    &[],
                    &make_tree(root, &[("f", "100644", b"top\nO\nbottom\n")])?,
                    0,
                )?;
                let a1 = commit_tree(
                    root,
                    "A1",
                    &[&o],
                    &make_tree(root, &[("f", "100644", b"top\nCOMMON\nA1\nbottom\n")])?,
                    1,
                )?;
                let b1 = commit_tree(
                    root,
                    "B1",
                    &[&o],
                    &make_tree(root, &[("f", "100644", b"top\nCOMMON\nB1\nbottom\n")])?,
                    2,
                )?;
                let a2 = commit_tree(
                    root,
                    "A2",
                    &[&a1, &b1],
                    &make_tree(root, &[("f", "100644", b"top\nA2\nbottom\n")])?,
                    3,
                )?;
                let b2 = commit_tree(
                    root,
                    "B2",
                    &[&b1, &a1],
                    &make_tree(root, &[("f", "100644", b"top\nB2\nbottom\n")])?,
                    4,
                )?;
                let a3 = commit_tree(
                    root,
                    "A3",
                    &[&a2, &b2],
                    &make_tree(root, &[("f", "100644", b"top\nA3\nbottom\n")])?,
                    5,
                )?;
                let b3 = commit_tree(
                    root,
                    "B3",
                    &[&b2, &a2],
                    &make_tree(root, &[("f", "100644", b"top\nB3\nbottom\n")])?,
                    6,
                )?;
                commit_tree(
                    root,
                    "L",
                    &[&a3, &b3],
                    &make_tree(root, &[("f", "100644", b"top\nL\nbottom\n")])?,
                    7,
                )?;
                commit_tree(
                    root,
                    "R",
                    &[&b3, &a3],
                    &make_tree(root, &[("f", "100644", b"top\nR\nbottom\n")])?,
                    8,
                )?;
                Ok(("L".into(), "R".into()))
            },
            &[],
            true,
        )?;
        // Symlink conflict under -X ours / -X theirs in a criss-cross merge
        // (shrunk from MBT seed 17): virtual base stays neutral while outer
        // symlink/symlink resolves cleanly to the favored side.
        #[cfg(unix)]
        for opt in ["ours", "theirs"] {
            compare_twins(
                &format!("symlink conflict with -X {opt} (shrunk from MBT seed 17)"),
                hash,
                backend,
                |root| {
                    let o = commit_tree(root, "O", &[], &make_tree(root, &[])?, 0)?;
                    let a = commit_tree(
                        root,
                        "A",
                        &[&o],
                        &make_tree(root, &[("link", "120000", b"target-a")])?,
                        1,
                    )?;
                    let b = commit_tree(
                        root,
                        "B",
                        &[&o],
                        &make_tree(root, &[("link", "120000", b"target-b")])?,
                        2,
                    )?;
                    commit_tree(
                        root,
                        "L",
                        &[&a, &b],
                        &make_tree(root, &[("link", "120000", b"target-L")])?,
                        3,
                    )?;
                    commit_tree(
                        root,
                        "R",
                        &[&b, &a],
                        &make_tree(root, &[("link", "120000", b"target-R")])?,
                        4,
                    )?;
                    Ok(("L".into(), "R".into()))
                },
                &["-X", opt],
                false,
            )?;
        }
        // Rename/delete colliding with add at destination under -X ours/-X theirs
        // (shrunk from MBT seed 64): worktree picks favored content while index
        // keeps stages 2 & 3 unmerged.
        for opt in ["ours", "theirs"] {
            compare_twins(
                &format!("rename/delete + add/add with -X {opt} (shrunk from MBT seed 64)"),
                hash,
                backend,
                |root| {
                    let o = commit_tree(
                        root,
                        "O",
                        &[],
                        &make_tree(root, &[("x", "100644", b"file-b\n")])?,
                        0,
                    )?;
                    commit_tree(
                        root,
                        "L",
                        &[&o],
                        &make_tree(root, &[("df", "100644", b"file-L\n")])?,
                        1,
                    )?;
                    commit_tree(
                        root,
                        "R",
                        &[&o],
                        &make_tree(root, &[("df", "100644", b"file-b\n")])?,
                        2,
                    )?;
                    Ok(("L".into(), "R".into()))
                },
                &["-X", opt],
                false,
            )?;
        }
        Ok(())
    })?;

    // 5. -X patience propagates into inner virtual merge bases (matching C Git
    // and producing a distinct stage-1 virtual blob from default Histogram:
    // Histogram anchors on count-2 `b` lines while Patience skips non-unique
    // lines and aligns the repeated `x` runs).
    let build_patience_criss_cross = |root: &Path| -> Result<(String, String)> {
        let co = commit_tree(
            root,
            "O",
            &[],
            &make_tree(
                root,
                &[("f", "100644", b"a\na\nx\nx\nx\nb\nb\nx\nx\nx\nc\n")],
            )?,
            0,
        )?;
        let ca = commit_tree(
            root,
            "A",
            &[&co],
            &make_tree(
                root,
                &[("f", "100644", b"b\nb\nx\nx\nx\na\na\nx\nx\nx\nc\n")],
            )?,
            1,
        )?;
        let cb = commit_tree(
            root,
            "B",
            &[&co],
            &make_tree(
                root,
                &[("f", "100644", b"A\na\nx\nx\nx\nb\nb\nx\nx\nx\nc\n")],
            )?,
            2,
        )?;
        commit_tree(
            root,
            "L",
            &[&ca, &cb],
            &make_tree(
                root,
                &[("f", "100644", b"b\nb\nx\nx\nx\na\na\nx\nx\nx\nL\n")],
            )?,
            3,
        )?;
        commit_tree(
            root,
            "R",
            &[&cb, &ca],
            &make_tree(
                root,
                &[("f", "100644", b"b\nb\nx\nx\nx\na\na\nx\nx\nx\nR\n")],
            )?,
            4,
        )?;
        Ok(("L".into(), "R".into()))
    };
    compare_twins(
        "-X patience in virtual base",
        "sha1",
        "files",
        build_patience_criss_cross,
        &["-X", "patience"],
        false,
    )?;
    {
        let def_dir = tempfile::tempdir()?;
        let pat_dir = tempfile::tempdir()?;
        assert!(init_clean(def_dir.path(), "sha1", "files")?);
        assert!(init_clean(pat_dir.path(), "sha1", "files")?);
        build_patience_criss_cross(def_dir.path())?;
        build_patience_criss_cross(pat_dir.path())?;
        git(def_dir.path(), &["reset", "--hard", "refs/heads/L"])?;
        git(pat_dir.path(), &["reset", "--hard", "refs/heads/L"])?;
        let def_out = rgit(def_dir.path(), &["merge", "R"])?;
        let pat_out = rgit(pat_dir.path(), &["merge", "-X", "patience", "R"])?;
        let def_snap = capture_merge_snapshot(def_dir.path(), &def_out)?;
        let pat_snap = capture_merge_snapshot(pat_dir.path(), &pat_out)?;
        assert_ne!(
            def_snap.stages, pat_snap.stages,
            "-X patience must change the inner virtual-base stage-1 merge vs default Myers"
        );
    }

    // 6. -X find-renames=<threshold> and -X no-renames propagate into inner
    // virtual merge bases.
    let build_rename_threshold_criss_cross = |root: &Path| -> Result<(String, String)> {
        let co = commit_tree(
            root,
            "O",
            &[],
            &make_tree(root, &[("orig.txt", "100644", b"l1\nl2\nl3\nl4\nl5\n")])?,
            0,
        )?;
        let b0 = commit_tree(
            root,
            "B0",
            &[&co],
            &make_tree(root, &[("orig.txt", "100644", b"b0\nl2\nl3\nl4\nl5\n")])?,
            1,
        )?;
        let b1 = commit_tree(
            root,
            "B1",
            &[&co],
            &make_tree(root, &[("ren_a.txt", "100644", b"l1\nl2\nl3\nl4\nc0\n")])?,
            2,
        )?;
        commit_tree(
            root,
            "L",
            &[&b0, &b1],
            &make_tree(root, &[("orig.txt", "100644", b"l1\nl2\nl3\nl4\nl5\n")])?,
            3,
        )?;
        commit_tree(
            root,
            "R",
            &[&b1, &b0],
            &make_tree(root, &[("orig.txt", "100644", b"R\nl2\nl3\nl4\nl5\n")])?,
            4,
        )?;
        Ok(("L".into(), "R".into()))
    };
    compare_twins(
        "-X find-renames=50% detects virtual-base rename",
        "sha1",
        "files",
        build_rename_threshold_criss_cross,
        &["-X", "find-renames=50%"],
        false,
    )?;
    compare_twins(
        "-X find-renames=95% suppresses virtual-base rename",
        "sha1",
        "files",
        build_rename_threshold_criss_cross,
        &["-X", "find-renames=95%"],
        false,
    )?;
    if git_version_at_least(2, 45) {
        compare_twins(
            "-X no-renames suppresses virtual-base rename",
            "sha1",
            "files",
            build_rename_threshold_criss_cross,
            &["-X", "no-renames"],
            false,
        )?;
    } else {
        eprintln!(
            "SKIP -X no-renames C Git twin check: C Git < 2.45 ignores no-renames in virtual bases"
        );
        let dir = tempfile::tempdir()?;
        assert!(init_clean(dir.path(), "sha1", "files")?);
        build_rename_threshold_criss_cross(dir.path())?;
        git(dir.path(), &["reset", "--hard", "refs/heads/L"])?;
        let out = rgit(dir.path(), &["merge", "-X", "no-renames", "R"])?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            fs::read(dir.path().join("orig.txt"))?,
            b"R\nl2\nl3\nl4\nl5\n"
        );
        git(dir.path(), &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t6401
#[test]
fn resolve_octopus_and_rebase_multiple_merge_bases_match_c_git() -> Result {
    // 1. -s resolve multi-base parity across clean, delete, multi-file, and conflict cases.
    type ResolveCase<'a> = (
        &'a str,
        Option<&'a [u8]>,
        Option<&'a [u8]>,
        Option<&'a [u8]>,
        Option<&'a [u8]>,
    );
    let resolve_clean_cases: [ResolveCase<'_>; 8] = [
        (
            "L=A R=R",
            Some(b"A\n"),
            Some(b"B\n"),
            Some(b"A\n"),
            Some(b"R\n"),
        ),
        (
            "L=B R=R",
            Some(b"A\n"),
            Some(b"B\n"),
            Some(b"B\n"),
            Some(b"R\n"),
        ),
        (
            "L=L R=B",
            Some(b"A\n"),
            Some(b"B\n"),
            Some(b"L\n"),
            Some(b"B\n"),
        ),
        (
            "L=L R=A",
            Some(b"A\n"),
            Some(b"B\n"),
            Some(b"L\n"),
            Some(b"A\n"),
        ),
        (
            "A=A B=None L=A R=None",
            Some(b"A\n"),
            None,
            Some(b"A\n"),
            None,
        ),
        (
            "A=None B=B L=None R=R",
            None,
            Some(b"B\n"),
            None,
            Some(b"R\n"),
        ),
        (
            "A=A B=B L=A R=None",
            Some(b"A\n"),
            Some(b"B\n"),
            Some(b"A\n"),
            None,
        ),
        (
            "A=A B=B L=None R=A",
            Some(b"A\n"),
            Some(b"B\n"),
            None,
            Some(b"A\n"),
        ),
    ];
    for (name, fa, fb, fl, fr) in resolve_clean_cases {
        compare_twins(
            &format!("-s resolve {name}"),
            "sha1",
            "files",
            |root| {
                let tree_of = |f: Option<&[u8]>| -> Result<String> {
                    match f {
                        Some(bytes) => make_tree(root, &[("f", "100644", bytes)]),
                        None => make_tree(root, &[]),
                    }
                };
                let o = commit_tree(root, "O", &[], &tree_of(Some(b"O\n"))?, 0)?;
                let a = commit_tree(root, "A", &[&o], &tree_of(fa)?, 1)?;
                let b = commit_tree(root, "B", &[&o], &tree_of(fb)?, 2)?;
                commit_tree(root, "L", &[&a, &b], &tree_of(fl)?, 3)?;
                commit_tree(root, "R", &[&b, &a], &tree_of(fr)?, 4)?;
                Ok(("L".into(), "R".into()))
            },
            &["-s", "resolve"],
            false,
        )?;
    }

    // Multi-file -s resolve choosing different bases per file.
    compare_twins(
        "-s resolve multi-file criss-cross",
        "sha256",
        "reftable",
        |root| {
            let o = commit_tree(
                root,
                "O",
                &[],
                &make_tree(
                    root,
                    &[("f1", "100644", b"O1\n"), ("f2", "100644", b"O2\n")],
                )?,
                0,
            )?;
            let a = commit_tree(
                root,
                "A",
                &[&o],
                &make_tree(
                    root,
                    &[("f1", "100644", b"A1\n"), ("f2", "100644", b"O2\n")],
                )?,
                1,
            )?;
            let b = commit_tree(
                root,
                "B",
                &[&o],
                &make_tree(
                    root,
                    &[("f1", "100644", b"O1\n"), ("f2", "100644", b"B2\n")],
                )?,
                2,
            )?;
            commit_tree(
                root,
                "L",
                &[&a, &b],
                &make_tree(
                    root,
                    &[("f1", "100644", b"A1\n"), ("f2", "100644", b"L2\n")],
                )?,
                3,
            )?;
            commit_tree(
                root,
                "R",
                &[&b, &a],
                &make_tree(
                    root,
                    &[("f1", "100644", b"R1\n"), ("f2", "100644", b"B2\n")],
                )?,
                4,
            )?;
            Ok(("L".into(), "R".into()))
        },
        &["-s", "resolve"],
        false,
    )?;

    // 1b. -s resolve multi-base conflict parity (both (false, false) fallback
    // scanning newest->older bases and (true, true) (Some, Some) add/add).
    type ResolveConflictCase<'a> = (
        &'a str,
        Option<&'a [u8]>,
        Option<&'a [u8]>,
        &'a [u8],
        &'a [u8],
    );
    let resolve_conflict_cases: [ResolveConflictCase<'_>; 4] = [
        (
            "older=OLD newer=None L=L R=R",
            Some(b"OLD\n"),
            None,
            b"L\n",
            b"R\n",
        ),
        (
            "older=None newer=NEW L=L R=R",
            None,
            Some(b"NEW\n"),
            b"L\n",
            b"R\n",
        ),
        (
            "older=OLD newer=NEW L=L R=R",
            Some(b"OLD\n"),
            Some(b"NEW\n"),
            b"L\n",
            b"R\n",
        ),
        (
            "L=OLD R=NEW",
            Some(b"OLD\n"),
            Some(b"NEW\n"),
            b"OLD\n",
            b"NEW\n",
        ),
    ];
    for (name, b0_val, b1_val, l_val, r_val) in resolve_conflict_cases {
        let expected_dir = tempfile::tempdir()?;
        let actual_dir = tempfile::tempdir()?;
        let (expected, actual) = (expected_dir.path(), actual_dir.path());
        assert!(init_clean(expected, "sha1", "files")?);
        assert!(init_clean(actual, "sha1", "files")?);
        for root in [expected, actual] {
            let tree_of = |f: Option<&[u8]>| -> Result<String> {
                match f {
                    Some(bytes) => make_tree(root, &[("f", "100644", bytes)]),
                    None => make_tree(root, &[]),
                }
            };
            let o = commit_tree(root, "O", &[], &tree_of(Some(b"O\n"))?, 0)?;
            let b0 = commit_tree(root, "B0", &[&o], &tree_of(b0_val)?, 1)?;
            let b1 = commit_tree(root, "B1", &[&o], &tree_of(b1_val)?, 2)?;
            commit_tree(root, "L", &[&b0, &b1], &tree_of(Some(l_val))?, 3)?;
            commit_tree(root, "R", &[&b1, &b0], &tree_of(Some(r_val))?, 4)?;
            git(root, &["reset", "--hard", "refs/heads/L"])?;
        }
        let want = git_command(expected)
            .args(["merge", "-s", "resolve", "R"])
            .output()?;
        let got = rgit(actual, &["merge", "-s", "resolve", "R"])?;
        let want_snap = capture_merge_snapshot(expected, &want)?;
        let got_snap = capture_merge_snapshot(actual, &got)?;
        assert_eq!(got_snap.status, Some(1), "-s resolve {name}");
        assert_eq!(got_snap.status, want_snap.status, "-s resolve {name}");
        assert_eq!(
            got_snap.stages, want_snap.stages,
            "-s resolve {name} index stages mismatch"
        );
        git(actual, &["fsck", "--strict"])?;
    }

    // 2. Octopus merge with criss-cross merge bases (clean + pending .gitattributes + conflict refusal).
    format_matrix(|hash, backend| {
        let expected_dir = tempfile::tempdir()?;
        let actual_dir = tempfile::tempdir()?;
        let (expected, actual) = (expected_dir.path(), actual_dir.path());
        if !init_clean(expected, hash, backend)? {
            return Ok(());
        }
        assert!(init_clean(actual, hash, backend)?);
        for root in [expected, actual] {
            let o = commit_tree(
                root,
                "O",
                &[],
                &make_tree(
                    root,
                    &[("f", "100644", b"1\n2\n3\n4\n5\n"), ("g", "100644", b"g\n")],
                )?,
                0,
            )?;
            let a = commit_tree(
                root,
                "A",
                &[&o],
                &make_tree(
                    root,
                    &[
                        ("f", "100644", b"1a\n2\n3\n4\n5\n"),
                        ("g", "100644", b"g\n"),
                    ],
                )?,
                1,
            )?;
            let b = commit_tree(
                root,
                "B",
                &[&o],
                &make_tree(
                    root,
                    &[
                        ("f", "100644", b"1\n2\n3\n4\n5b\n"),
                        ("g", "100644", b"g\n"),
                    ],
                )?,
                2,
            )?;
            commit_tree(
                root,
                "L",
                &[&a, &b],
                &make_tree(
                    root,
                    &[
                        ("f", "100644", b"1a\n2\n3\n4\n5b\n"),
                        ("g", "100644", b"g\n"),
                        ("l", "100644", b"l\n"),
                    ],
                )?,
                3,
            )?;
            commit_tree(
                root,
                "R1",
                &[&b, &a],
                &make_tree(
                    root,
                    &[
                        ("f", "100644", b"1a\n2\n3\n4\n5b\n"),
                        ("g", "100644", b"g\n"),
                        ("r1", "100644", b"r1\n"),
                    ],
                )?,
                4,
            )?;
            commit_tree(
                root,
                "R2",
                &[&a],
                &make_tree(
                    root,
                    &[
                        ("f", "100644", b"1a\n2\n3\n4\n5\n"),
                        ("g", "100644", b"g2\n"),
                    ],
                )?,
                5,
            )?;
            git(root, &["reset", "--hard", "refs/heads/L"])?;
        }
        let want = git_command(expected)
            .args(["merge", "-m", "oct", "R1", "R2"])
            .output()?;
        let got = rgit(actual, &["merge", "-m", "oct", "R1", "R2"])?;
        assert_eq!(
            capture_merge_snapshot(actual, &got)?,
            capture_merge_snapshot(expected, &want)?
        );
        assert_eq!(
            git(actual, &["show", "-s", "--format=%P", "HEAD"])?.stdout,
            git(expected, &["show", "-s", "--format=%P", "HEAD"])?.stdout
        );
        git(actual, &["fsck", "--strict"])?;
        Ok(())
    })?;

    // Octopus merge where head 1 updates .gitattributes (kept only in pending
    // memory until publication) and head 2 performs a content merge reading
    // .gitattributes through pending rather than directly from the ODB.
    // Use merge/diff attributes (not bare `text`) so worktree bytes do not
    // depend on Windows default `core.eol=crlf`, which rgit's unified checkout
    // honors while C Git's legacy git-merge-one-file ignores.
    {
        let expected_dir = tempfile::tempdir()?;
        let actual_dir = tempfile::tempdir()?;
        let (expected, actual) = (expected_dir.path(), actual_dir.path());
        assert!(init_clean(expected, "sha1", "files")?);
        assert!(init_clean(actual, "sha1", "files")?);
        for root in [expected, actual] {
            let o = commit_tree(
                root,
                "O",
                &[],
                &make_tree(
                    root,
                    &[
                        (
                            ".gitattributes",
                            "100644",
                            b"*.a diff\n*.b diff\n*.c diff\n*.d diff\n*.txt merge=text\n",
                        ),
                        ("f.txt", "100644", b"1\n2\n3\n4\n5\n"),
                    ],
                )?,
                0,
            )?;
            commit_tree(
                root,
                "L",
                &[&o],
                &make_tree(
                    root,
                    &[
                        (
                            ".gitattributes",
                            "100644",
                            b"*.md diff\n*.b diff\n*.c diff\n*.d diff\n*.txt merge=text\n",
                        ),
                        ("f.txt", "100644", b"1L\n2\n3\n4\n5\n"),
                    ],
                )?,
                1,
            )?;
            commit_tree(
                root,
                "R1",
                &[&o],
                &make_tree(
                    root,
                    &[
                        (
                            ".gitattributes",
                            "100644",
                            b"*.a diff\n*.b diff\n*.c diff\n*.d diff\n*.txt merge=text\n*.rs diff\n",
                        ),
                        ("f.txt", "100644", b"1\n2\n3\n4\n5\n"),
                    ],
                )?,
                2,
            )?;
            commit_tree(
                root,
                "R2",
                &[&o],
                &make_tree(
                    root,
                    &[
                        (
                            ".gitattributes",
                            "100644",
                            b"*.a diff\n*.b diff\n*.c diff\n*.d diff\n*.txt merge=text\n",
                        ),
                        ("f.txt", "100644", b"1\n2\n3\n4\n5R2\n"),
                    ],
                )?,
                3,
            )?;
            git(root, &["reset", "--hard", "refs/heads/L"])?;
        }
        let want = git_command(expected)
            .args(["merge", "-m", "oct-attrs", "R1", "R2"])
            .output()?;
        let got = rgit(actual, &["merge", "-m", "oct-attrs", "R1", "R2"])?;
        assert_eq!(
            capture_merge_snapshot(actual, &got)?,
            capture_merge_snapshot(expected, &want)?
        );
        git(actual, &["fsck", "--strict"])?;
    }

    // Conflicting criss-cross octopus refuses cleanly before any write.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        assert!(init_clean(root, "sha1", "files")?);
        let o = commit_tree(
            root,
            "O",
            &[],
            &make_tree(root, &[("f", "100644", b"O\n")])?,
            0,
        )?;
        let a = commit_tree(
            root,
            "A",
            &[&o],
            &make_tree(root, &[("f", "100644", b"A\n")])?,
            1,
        )?;
        let b = commit_tree(
            root,
            "B",
            &[&o],
            &make_tree(root, &[("f", "100644", b"B\n")])?,
            2,
        )?;
        commit_tree(
            root,
            "L",
            &[&a, &b],
            &make_tree(root, &[("f", "100644", b"A\n"), ("l", "100644", b"l\n")])?,
            3,
        )?;
        commit_tree(
            root,
            "R1",
            &[&b, &a],
            &make_tree(root, &[("f", "100644", b"B\n"), ("r1", "100644", b"r1\n")])?,
            4,
        )?;
        commit_tree(
            root,
            "R2",
            &[&a],
            &make_tree(root, &[("f", "100644", b"A\n"), ("r2", "100644", b"r2\n")])?,
            5,
        )?;
        git(root, &["reset", "--hard", "refs/heads/L"])?;
        let head_before = git(root, &["rev-parse", "HEAD"])?.stdout;
        let idx_before = fs::read(root.join(".git/index"))?;
        let out = rgit(root, &["merge", "-m", "oct", "R1", "R2"])?;
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, head_before);
        assert_eq!(fs::read(root.join(".git/index"))?, idx_before);
        assert!(!root.join(".git/MERGE_HEAD").exists());
    }

    // 3. Rebase over criss-cross history (linear, --onto, and empty-above-bases).
    format_matrix(|hash, backend| {
        let expected_dir = tempfile::tempdir()?;
        let actual_dir = tempfile::tempdir()?;
        let (expected, actual) = (expected_dir.path(), actual_dir.path());
        if !init_clean(expected, hash, backend)? {
            return Ok(());
        }
        assert!(init_clean(actual, hash, backend)?);
        for root in [expected, actual] {
            let o = commit_tree(
                root,
                "O",
                &[],
                &make_tree(root, &[("f", "100644", b"0\n")])?,
                0,
            )?;
            let a = commit_tree(
                root,
                "A",
                &[&o],
                &make_tree(root, &[("f", "100644", b"0\n"), ("fa", "100644", b"a\n")])?,
                1,
            )?;
            let b = commit_tree(
                root,
                "B",
                &[&o],
                &make_tree(root, &[("f", "100644", b"0\n"), ("fb", "100644", b"b\n")])?,
                2,
            )?;
            commit_tree(
                root,
                "U",
                &[&a, &b],
                &make_tree(
                    root,
                    &[
                        ("f", "100644", b"0\n"),
                        ("fa", "100644", b"a\n"),
                        ("fb", "100644", b"b\n"),
                        ("fu", "100644", b"u\n"),
                    ],
                )?,
                3,
            )?;
            let h1 = commit_tree(
                root,
                "H1",
                &[&b, &a],
                &make_tree(
                    root,
                    &[
                        ("f", "100644", b"0\n"),
                        ("fa", "100644", b"a\n"),
                        ("fb", "100644", b"b\n"),
                    ],
                )?,
                4,
            )?;
            commit_tree(
                root,
                "H2",
                &[&h1],
                &make_tree(
                    root,
                    &[
                        ("f", "100644", b"0\n"),
                        ("fa", "100644", b"a\n"),
                        ("fb", "100644", b"b\n"),
                        ("fh2", "100644", b"h2\n"),
                    ],
                )?,
                5,
            )?;
            commit_tree(
                root,
                "ONTO",
                &[&o],
                &make_tree(
                    root,
                    &[
                        ("f", "100644", b"0\n"),
                        ("fa", "100644", b"a\n"),
                        ("fb", "100644", b"b\n"),
                        ("fonto", "100644", b"onto\n"),
                    ],
                )?,
                6,
            )?;
        }
        for (start, args) in [
            ("H2", &["rebase", "U"][..]),
            ("H1", &["rebase", "U"][..]),
            ("H2", &["rebase", "--onto", "ONTO", "U"][..]),
        ] {
            git(
                expected,
                &["reset", "--hard", &format!("refs/heads/{start}")],
            )?;
            git(actual, &["reset", "--hard", &format!("refs/heads/{start}")])?;
            let want = git_command(expected).args(args).output()?;
            let got = rgit(actual, args)?;
            assert_eq!(
                got.status.code(),
                want.status.code(),
                "{start} {args:?}: {got:?}"
            );
            assert_eq!(
                git(actual, &["rev-parse", "HEAD^{tree}"])?.stdout,
                git(expected, &["rev-parse", "HEAD^{tree}"])?.stdout
            );
            assert_eq!(
                git(actual, &["log", "--format=%s", "HEAD"])?.stdout,
                git(expected, &["log", "--format=%s", "HEAD"])?.stdout
            );
            git(actual, &["fsck", "--strict"])?;
        }
        Ok(())
    })
}

// upstream=t6401
#[test]
fn overlapping_rename_destinations_and_rename_add_edits_match_c_git() -> Result {
    let cases = [
        (
            "H1: rename/rename with occupied destination",
            vec![
                ("x", "100644", b"1\n2\n3\n4\n5\n".as_slice()),
                ("y", "100644", b"a\nb\nc\nd\ne\n".as_slice()),
            ],
            vec![
                ("a", "100644", b"1\n2\n3\n4\n5\n".as_slice()),
                ("y", "100644", b"a\nb\nc\nd\ne\n".as_slice()),
            ],
            vec![
                ("a", "100644", b"other\n".as_slice()),
                ("b", "100644", b"1\n2\n3\n4\n5\n".as_slice()),
                ("y", "100644", b"a\nb\nc\nd\ne\n".as_slice()),
            ],
        ),
        (
            "H2: rename/add with clean non-overlapping edits on both sides",
            vec![("x", "100644", b"1\n2\n3\n4\n5\n".as_slice())],
            vec![("a", "100644", b"1L\n2\n3\n4\n5\n".as_slice())],
            vec![
                ("a", "100644", b"addedR\n".as_slice()),
                ("x", "100644", b"1\n2\n3\n4\n5R\n".as_slice()),
            ],
        ),
        (
            "6a: rename/add where inner merge conflicts (nested 8-char markers)",
            vec![("x", "100644", b"1\n2\n3\n4\n5\n".as_slice())],
            vec![("a", "100644", b"1L\n2\n3\n4\n5\n".as_slice())],
            vec![
                ("a", "100644", b"addedR\n".as_slice()),
                ("x", "100644", b"1R\n2\n3\n4\n5\n".as_slice()),
            ],
        ),
        (
            "6b: rename/rename(2to1) with edits on both sides of one source",
            vec![
                ("x", "100644", b"1\n2\n3\n4\n5\n".as_slice()),
                ("y", "100644", b"a\nb\nc\nd\ne\n".as_slice()),
            ],
            vec![
                ("y", "100644", b"a\nb\nc\nd\ne\n".as_slice()),
                ("z", "100644", b"1L\n2\n3\n4\n5\n".as_slice()),
            ],
            vec![
                ("x", "100644", b"1\n2\n3\n4\n5R\n".as_slice()),
                ("z", "100644", b"a\nb\nc\nd\ne\n".as_slice()),
            ],
        ),
    ];

    for (name, o, l, r) in &cases {
        format_matrix(|hash, backend| {
            compare_twins(
                name,
                hash,
                backend,
                |root| {
                    let co = commit_tree(root, "O", &[], &make_tree(root, o)?, 0)?;
                    commit_tree(root, "L", &[&co], &make_tree(root, l)?, 1)?;
                    commit_tree(root, "R", &[&co], &make_tree(root, r)?, 2)?;
                    Ok(("L".into(), "R".into()))
                },
                &[],
                true,
            )
        })?;
    }

    // 6a under -X ours / -X theirs resolves inner collision cleanly and matches C Git.
    for opt in ["ours", "theirs"] {
        compare_twins(
            &format!("6a: conflicted rename/add with -X {opt}"),
            "sha1",
            "files",
            |root| {
                let co = commit_tree(
                    root,
                    "O",
                    &[],
                    &make_tree(root, &[("x", "100644", b"1\n2\n3\n4\n5\n")])?,
                    0,
                )?;
                commit_tree(
                    root,
                    "L",
                    &[&co],
                    &make_tree(root, &[("a", "100644", b"1L\n2\n3\n4\n5\n")])?,
                    1,
                )?;
                commit_tree(
                    root,
                    "R",
                    &[&co],
                    &make_tree(
                        root,
                        &[
                            ("a", "100644", b"addedR\n"),
                            ("x", "100644", b"1R\n2\n3\n4\n5\n"),
                        ],
                    )?,
                    2,
                )?;
                Ok(("L".into(), "R".into()))
            },
            &["-X", opt],
            false,
        )?;
    }

    // Conflicted nested rename/add collision must NEVER commit raw conflict
    // markers as a clean merge even when the colliding path is empty or matches
    // the conflict-marked bytes.
    let inner_conflict = b"<<<<<<<< HEAD:a\n1L\n========\n1R\n>>>>>>>> R:x\n2\n3\n4\n5\n";
    let mt_inner_conflict = b"<<<<<<<< L:a\n1L\n========\n1R\n>>>>>>>> R:x\n2\n3\n4\n5\n";
    for (label, merge_other, mt_other) in [
        ("empty colliding file", b"".as_slice(), b"".as_slice()),
        (
            "colliding file identical to conflict-marked merge",
            inner_conflict.as_slice(),
            mt_inner_conflict.as_slice(),
        ),
    ] {
        // 1) rgit merge must exit 1 with unmerged stages and never commit HEAD.
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        assert!(init_clean(root, "sha1", "files")?);
        let co = commit_tree(
            root,
            "O",
            &[],
            &make_tree(root, &[("x", "100644", b"1\n2\n3\n4\n5\n")])?,
            0,
        )?;
        let cl = commit_tree(
            root,
            "L",
            &[&co],
            &make_tree(root, &[("a", "100644", b"1L\n2\n3\n4\n5\n")])?,
            1,
        )?;
        commit_tree(
            root,
            "R",
            &[&co],
            &make_tree(
                root,
                &[
                    ("a", "100644", merge_other),
                    ("x", "100644", b"1R\n2\n3\n4\n5\n"),
                ],
            )?,
            2,
        )?;
        git(root, &["reset", "--hard", "refs/heads/L"])?;
        let out = rgit(root, &["merge", "R"])?;
        assert_eq!(out.status.code(), Some(1), "merge {label}: {out:?}");
        assert_eq!(
            String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?.trim(),
            cl
        );
        let stages = String::from_utf8(git(root, &["ls-files", "-u"])?.stdout)?;
        assert!(
            stages.contains("\ta\n"),
            "merge {label} missing stages: {stages}"
        );
        git(root, &["fsck", "--strict"])?;

        // 2) rgit merge-tree --write-tree must also exit 1 with unmerged stages.
        let mt_dir = tempfile::tempdir()?;
        let mt_root = mt_dir.path();
        assert!(init_clean(mt_root, "sha1", "files")?);
        let co = commit_tree(
            mt_root,
            "O",
            &[],
            &make_tree(mt_root, &[("x", "100644", b"1\n2\n3\n4\n5\n")])?,
            0,
        )?;
        commit_tree(
            mt_root,
            "L",
            &[&co],
            &make_tree(mt_root, &[("a", "100644", b"1L\n2\n3\n4\n5\n")])?,
            1,
        )?;
        commit_tree(
            mt_root,
            "R",
            &[&co],
            &make_tree(
                mt_root,
                &[
                    ("a", "100644", mt_other),
                    ("x", "100644", b"1R\n2\n3\n4\n5\n"),
                ],
            )?,
            2,
        )?;
        let mt = rgit(mt_root, &["merge-tree", "--write-tree", "L", "R"])?;
        assert_eq!(mt.status.code(), Some(1), "merge-tree {label}: {mt:?}");
        let mt_stdout = String::from_utf8(mt.stdout)?;
        assert!(
            mt_stdout.contains("\ta\n"),
            "merge-tree {label} missing stages: {mt_stdout}"
        );
        git(mt_root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
fn build_dst_criss_cross(root: &Path, conflicted: bool) -> Result {
    let o = commit_tree(
        root,
        "O",
        &[],
        &make_tree(root, &[("mapped", "100644", b"first\nanchor\nlast\n")])?,
        0,
    )?;
    let (fa, fb, fl, fr) = if conflicted {
        (
            b"A\n".as_slice(),
            b"B\n".as_slice(),
            b"L\n".as_slice(),
            b"R\n".as_slice(),
        )
    } else {
        (
            b"A\nanchor\nlast\n".as_slice(),
            b"first\nanchor\nB\n".as_slice(),
            b"L\nanchor\nB\n".as_slice(),
            b"A\nanchor\nR\n".as_slice(),
        )
    };
    let a = commit_tree(
        root,
        "A",
        &[&o],
        &make_tree(root, &[("mapped", "100644", fa)])?,
        1,
    )?;
    let b = commit_tree(
        root,
        "B",
        &[&o],
        &make_tree(root, &[("mapped", "100644", fb)])?,
        2,
    )?;
    commit_tree(
        root,
        "L",
        &[&a, &b],
        &make_tree(root, &[("mapped", "100644", fl)])?,
        3,
    )?;
    commit_tree(
        root,
        "R",
        &[&b, &a],
        &make_tree(root, &[("mapped", "100644", fr)])?,
        4,
    )?;
    git(root, &["reset", "--hard", "refs/heads/L"])?;
    Ok(())
}

// upstream=t6401
#[cfg(debug_assertions)]
#[test]
fn criss_cross_merge_failpoint_dst_recovers_every_cut() -> Result {
    format_matrix(|hash, backend| {
        // 1. Clean criss-cross merge crash cuts: abort restores, continue converges.
        for point in [
            "integration.before-checkout",
            "integration.after-index",
            "integration.after-ref",
        ] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            if !init_clean(root, hash, backend)? {
                return Ok(());
            }
            build_dst_criss_cross(root, false)?;
            let before_head = git(root, &["rev-parse", "HEAD"])?.stdout;
            let before_stage = git(root, &["ls-files", "-s"])?.stdout;

            let mut cmd = command(Rgit, root);
            cmd.args(["merge", "-m", "clean-cc", "R"]).env(
                "RGIT_FAILPOINT",
                if point == "integration.before-checkout" {
                    format!("{point}:error")
                } else {
                    point.to_owned()
                },
            );
            let out = cmd.output()?;
            assert!(!out.status.success(), "{point}: {out:?}");
            git(root, &["fsck", "--strict"])?;

            if point != "integration.before-checkout" {
                assert!(root.join(".git/rgit-integration").is_file(), "{point}");
                success(Rgit, root, &["merge", "--abort"], b"")?;
                assert_eq!(
                    git(root, &["rev-parse", "HEAD"])?.stdout,
                    before_head,
                    "{point}"
                );
                assert_eq!(
                    git(root, &["ls-files", "-s"])?.stdout,
                    before_stage,
                    "{point}"
                );
                assert_eq!(fs::read(root.join("mapped"))?, b"L\nanchor\nB\n");

                // Replay the same crash cut and finish with --continue.
                let out2 = command(Rgit, root)
                    .args(["merge", "-m", "clean-cc", "R"])
                    .env("RGIT_FAILPOINT", point)
                    .output()?;
                assert!(!out2.status.success(), "{point}: {out2:?}");
                success(Rgit, root, &["merge", "--continue"], b"")?;
                assert_eq!(fs::read(root.join("mapped"))?, b"L\nanchor\nR\n");
                assert!(!root.join(".git/rgit-integration").exists());
                git(root, &["fsck", "--strict"])?;
            } else {
                success(Rgit, root, &["merge", "--abort"], b"")?;
                assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before_head);
            }
        }

        // 2. Conflicted criss-cross merge crash cuts: stage-1 virtual blob survives
        //    crash; resolution + --continue publishes exact 2-parent merge commit.
        for point in ["integration.marker-written", "integration.stopped"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            if !init_clean(root, hash, backend)? {
                return Ok(());
            }
            build_dst_criss_cross(root, true)?;
            let before_head = git(root, &["rev-parse", "HEAD"])?.stdout;
            let out = command(Rgit, root)
                .args(["merge", "-m", "conflict-cc", "R"])
                .env("RGIT_FAILPOINT", point)
                .output()?;
            assert!(!out.status.success(), "{point}: {out:?}");
            git(root, &["fsck", "--strict"])?;
            if point == "integration.stopped" {
                let stage1 = git(root, &["show", ":1:mapped"])?.stdout;
                assert!(stage1.starts_with(b"<<<<<<<<< Temporary merge branch 1\n"));
                fs::write(root.join("mapped"), b"resolved\n")?;
                success(Rgit, root, &["add", "mapped"], b"")?;
                let out_c = command(Rgit, root)
                    .args(["merge", "--continue"])
                    .env("RGIT_FAILPOINT", "integration.manual-merge-before-ref")
                    .output()?;
                assert!(!out_c.status.success(), "{out_c:?}");
                git(root, &["fsck", "--strict"])?;
                success(Rgit, root, &["merge", "--continue"], b"")?;
                assert_eq!(fs::read(root.join("mapped"))?, b"resolved\n");
                assert!(!root.join(".git/rgit-integration").exists());
            } else {
                // Before index publication: abort restores HEAD cleanly.
                let _ = fs::remove_file(root.join(".git/index.lock"));
                let _ = fs::remove_file(root.join(".git/HEAD.lock"));
                let _ = fs::remove_file(root.join(".git/packed-refs.lock"));
                let _ = fs::remove_file(root.join(".git/refs/heads/main.lock"));
                success(Rgit, root, &["merge", "--abort"], b"")?;
                assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before_head);
            }
            git(root, &["fsck", "--strict"])?;
        }

        // 3. Criss-cross merge --squash failpoints.
        for point in ["merge.squash-before-message", "merge.squash-before-journal"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            if !init_clean(root, hash, backend)? {
                return Ok(());
            }
            build_dst_criss_cross(root, false)?;
            let before_head = git(root, &["rev-parse", "HEAD"])?.stdout;
            let out = command(Rgit, root)
                .args(["merge", "--squash", "R"])
                .env("RGIT_FAILPOINT", point)
                .output()?;
            assert!(!out.status.success(), "{point}: {out:?}");
            git(root, &["fsck", "--strict"])?;
            success(Rgit, root, &["merge", "--continue"], b"")?;
            assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before_head);
            assert_eq!(fs::read(root.join("mapped"))?, b"L\nanchor\nR\n");
            assert!(root.join(".git/SQUASH_MSG").is_file());
            assert!(!root.join(".git/rgit-integration").exists());
        }

        // 4. Criss-cross -s resolve failpoint recovery.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            if !init_clean(root, hash, backend)? {
                return Ok(());
            }
            let o = commit_tree(
                root,
                "O",
                &[],
                &make_tree(root, &[("mapped", "100644", b"O\n")])?,
                0,
            )?;
            let a = commit_tree(
                root,
                "A",
                &[&o],
                &make_tree(root, &[("mapped", "100644", b"A\n")])?,
                1,
            )?;
            let b = commit_tree(
                root,
                "B",
                &[&o],
                &make_tree(root, &[("mapped", "100644", b"B\n")])?,
                2,
            )?;
            commit_tree(
                root,
                "L",
                &[&a, &b],
                &make_tree(root, &[("mapped", "100644", b"A\n")])?,
                3,
            )?;
            commit_tree(
                root,
                "R",
                &[&b, &a],
                &make_tree(root, &[("mapped", "100644", b"R\n")])?,
                4,
            )?;
            git(root, &["reset", "--hard", "refs/heads/L"])?;
            let out = command(Rgit, root)
                .args(["merge", "-s", "resolve", "-m", "res-cc", "R"])
                .env("RGIT_FAILPOINT", "integration.after-index")
                .output()?;
            assert!(!out.status.success(), "{out:?}");
            git(root, &["fsck", "--strict"])?;
            success(Rgit, root, &["merge", "--continue"], b"")?;
            assert_eq!(fs::read(root.join("mapped"))?, b"R\n");
            assert!(!root.join(".git/rgit-integration").exists());
        }
        Ok(())
    })
}

// upstream=t6401
#[test]
#[cfg(target_os = "macos")]
fn criss_cross_virtual_merge_apfs_live_and_final_unmap_gate() -> Result {
    use std::process::Command;
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        for mode in ["ort", "resolve", "octopus"] {
            format_matrix(|hash, backend| {
                let dir = tempfile::tempdir()?;
                let root = dir.path();
                if !init_clean(root, hash, backend)? {
                    return Ok(());
                }
                let o = commit_tree(
                    root,
                    "O",
                    &[],
                    &make_tree(root, &[("mapped", "100644", b"1\n2\n3\n4\n5\n")])?,
                    0,
                )?;
                let a = commit_tree(
                    root,
                    "A",
                    &[&o],
                    &make_tree(root, &[("mapped", "100644", b"1a\n2\n3\n4\n5\n")])?,
                    1,
                )?;
                let b = commit_tree(
                    root,
                    "B",
                    &[&o],
                    &make_tree(root, &[("mapped", "100644", b"1\n2\n3\n4\n5b\n")])?,
                    2,
                )?;
                commit_tree(
                    root,
                    "L",
                    &[&a, &b],
                    &make_tree(root, &[("mapped", "100644", b"1a\n2\n3\n4\n5b\n")])?,
                    3,
                )?;
                commit_tree(
                    root,
                    "R1",
                    &[&b, &a],
                    &make_tree(root, &[("mapped", "100644", b"1R\n2\n3\n4\n5b\n")])?,
                    4,
                )?;
                commit_tree(
                    root,
                    "R2",
                    &[&a],
                    &make_tree(
                        root,
                        &[
                            ("mapped", "100644", b"1a\n2\n3\n4\n5\n"),
                            ("extra", "100644", b"x\n"),
                        ],
                    )?,
                    5,
                )?;
                git(root, &["reset", "--hard", "refs/heads/L"])?;
                let _ = git_command(root)
                    .args(["update-ref", "-d", "ORIG_HEAD"])
                    .output();

                let before_index = fs::read(root.join(".git/index"))?;
                let before_mapped = fs::read(root.join("mapped"))?;
                let before_head = git(root, &["rev-parse", "HEAD"])?.stdout;
                let before_objects = git(root, &["count-objects", "-v"])?.stdout;

                let mut cmd = Command::new("python3");
                cmd.arg(&helper)
                    .arg(root)
                    .arg(phase)
                    .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                    .arg(root)
                    .arg("merge");
                match mode {
                    "ort" => {
                        cmd.args(["-m", "apfs-ort", "R1"]);
                    }
                    "resolve" => {
                        cmd.args(["-s", "resolve", "-m", "apfs-resolve", "R1"]);
                    }
                    _ => {
                        cmd.args(["-m", "apfs-oct", "R1", "R2"]);
                    }
                }
                let out = cmd.output()?;
                assert!(out.status.success(), "{phase} {mode}: {out:?}");
                let stdout = String::from_utf8(out.stdout)?;
                if stdout.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{stdout}");
                    return Ok(());
                }
                assert!(
                    stdout.contains("STATUS PASS APFS")
                        && stdout.contains("RESULT 128 ")
                        && stdout.contains("6d6170706564"),
                    "{phase} {mode}: {stdout}"
                );
                assert_eq!(fs::read(root.join(".git/index"))?, before_index);
                assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before_head);
                assert_eq!(git(root, &["count-objects", "-v"])?.stdout, before_objects);
                assert!(!root.join(".git/rgit-integration").exists());
                assert!(!root.join(".git/MERGE_HEAD").exists());
                assert_eq!(
                    fs::read(root.join("mapped"))?,
                    before_mapped
                        .iter()
                        .map(|byte| byte ^ 1)
                        .collect::<Vec<_>>()
                );
                eprintln!("PASS APFS {phase} {mode} {hash}/{backend}");
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[test]
#[cfg(not(target_os = "macos"))]
fn criss_cross_virtual_merge_apfs_live_and_final_unmap_gate() {
    eprintln!("SKIP live/final-unmap requires native APFS");
}
