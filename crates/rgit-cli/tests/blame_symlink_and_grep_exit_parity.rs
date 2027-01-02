//! Differential parity and seeded MBT for symlink (`120000`) blame and `grep`
//! CLI exit-code parity (PWR-1010, Wave 2 Clusters #10 & #13).
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};

use crate::support::{Result, git, git_command, rgit};
use crate::w50_read_hotspot_audit::{SplitMix64, import, init, runs};
use crate::w52_read_hotspot_mbt::agree;

fn fi_entry(out: &mut Vec<u8>, mode: &str, path: &str, data: &[u8]) {
    let _ = write!(out, "M {mode} inline \"{path}\"\ndata {}\n", data.len());
    out.extend_from_slice(data);
    out.push(b'\n');
}

fn import_repo(root: &Path, bare: bool, stream: &[u8]) -> Result<Vec<String>> {
    let marks = root.join(if bare { "marks" } else { ".git/marks" });
    let mut child = git_command(root)
        .arg("fast-import")
        .arg("--quiet")
        .arg(format!("--export-marks={}", marks.display()))
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stream)?;
    }
    assert!(child.wait()?.success());
    let mut ids = Vec::new();
    for line in fs::read_to_string(&marks).unwrap_or_default().lines() {
        let (mark, id) = line.split_once(' ').ok_or("mark row")?;
        let at: usize = mark.trim_start_matches(':').parse()?;
        if ids.len() < at {
            ids.resize(at, String::new());
        }
        ids[at - 1] = id.to_owned();
    }
    let _ = fs::remove_file(marks);
    Ok(ids)
}

/// Mask volatile timestamp/tz lines in uncommitted blame porcelain output so
/// rgit and C Git can be compared byte-for-byte on every semantic line.
fn normalize_uncommitted_porcelain(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut in_uncommitted = false;
    for line in raw.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(b"0000000000000000000000000000000000000000 ")
            || line
                .starts_with(b"0000000000000000000000000000000000000000000000000000000000000000 ")
        {
            in_uncommitted = true;
            out.extend_from_slice(line);
        } else if line.starts_with(b"\t") {
            in_uncommitted = false;
            out.extend_from_slice(line);
        } else if in_uncommitted
            && (line.starts_with(b"author-time ")
                || line.starts_with(b"author-tz ")
                || line.starts_with(b"committer-time ")
                || line.starts_with(b"committer-tz "))
        {
            let key = line.split(|&b| b == b' ').next().unwrap_or(b"");
            out.extend_from_slice(key);
            out.extend_from_slice(b" <MASKED>\n");
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

fn agree_uncommitted(root: &Path, args: &[&str], stdin: Option<&[u8]>, label: &str) -> Result {
    let mut git_cmd = git_command(root);
    git_cmd.args(args);
    let expected = if let Some(input) = stdin {
        let mut child = git_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(input)?;
        }
        child.wait_with_output()?
    } else {
        git_cmd.output()?
    };
    let actual = if let Some(input) = stdin {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(input)?;
        }
        child.wait_with_output()?
    } else {
        rgit(root, args)?
    };
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{label} {args:?} status mismatch\ngit stderr: {}\nrgit stderr: {}",
        String::from_utf8_lossy(&expected.stderr),
        String::from_utf8_lossy(&actual.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&normalize_uncommitted_porcelain(&actual.stdout)),
        String::from_utf8_lossy(&normalize_uncommitted_porcelain(&expected.stdout)),
        "{label} {args:?} stdout mismatch",
    );
    Ok(())
}

/// Committed symlink (`120000`) blame parity across SHA-1 and SHA-256, bare
/// and worktree repos, transitions, renames, copies, `-L`, `-w`, `-M`, `-C`,
/// `--reverse`, `--contents`, commit-graph, and non-blameable dir/gitlink errors.
#[test]
fn blame_symlink_committed_and_modes_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for bare in [false, true] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            if bare {
                git(
                    root,
                    &[
                        "init",
                        "--bare",
                        "-q",
                        "-b",
                        "main",
                        &format!("--object-format={hash}"),
                    ],
                )?;
            } else {
                git(
                    root,
                    &[
                        "init",
                        "-q",
                        "-b",
                        "main",
                        &format!("--object-format={hash}"),
                    ],
                )?;
            }

            // Build a submodule commit OID for a valid 160000 gitlink entry.
            let sub = init(hash)?;
            let mut sub_stream = Vec::new();
            let _ = write!(
                sub_stream,
                "commit refs/heads/main\nmark :1\nauthor A <a@x.invalid> 1700000000 +0000\n\
                 committer C <c@x.invalid> 1700000000 +0000\ndata 3\nsub\n"
            );
            fi_entry(&mut sub_stream, "100644", "x", b"x\n");
            let sub_ids = import(sub.path(), &sub_stream)?;
            let sub_oid = &sub_ids[0];

            let long_sym = b"alpha_beta_gamma_delta_epsilon_zeta_eta_theta_1234";
            let long_reg = b"gamma_delta_epsilon_zeta_eta_theta_iota_kappa_9999";
            let multi_a = b"line1_abcdefghij\nline2_abcdefghij\nline3_abcdefghij\nline4_abcdefghij\nline5_abcdefghij\n";
            let multi_b = b"line1_abcdefghij\nline2_abcdefghij\nline3_abcdefghij\nline4_abcdefghij\nline5_MODIFIED\n";

            let mut stream = Vec::new();
            let mut commit = |mark: usize,
                              parent: Option<usize>,
                              ts: usize,
                              msg: &str,
                              body: &dyn Fn(&mut Vec<u8>)| {
                let _ = write!(
                    stream,
                    "commit refs/heads/main\nmark :{mark}\nauthor A <a@x.invalid> {ts} +0000\n\
                     committer C <c@x.invalid> {ts} +0000\ndata {}\n{msg}\n",
                    msg.len()
                );
                if let Some(p) = parent {
                    let _ = writeln!(stream, "from :{p}");
                }
                body(&mut stream);
                stream.push(b'\n');
            };

            commit(1, None, 1_700_000_000, "c1", &|s| {
                fi_entry(s, "120000", "AGENTS.md", b"README");
                fi_entry(
                    s,
                    "120000",
                    "tools/testing/selftests/vfio/lib/drivers/mlx5/mlx5_ifc.h",
                    b"../../../../../../../include/linux/mlx5/mlx5_ifc.h",
                );
                fi_entry(s, "120000", "sym_update", b"old_target");
                fi_entry(s, "120000", "sym_multi", b"l1\nl2\nl3\n");
                fi_entry(s, "120000", "sym_ws", b"a b c");
                fi_entry(s, "100644", "reg_to_sym", b"same_bytes");
                fi_entry(s, "120000", "sym_to_reg", b"same_bytes");
                fi_entry(s, "100644", "exec_flip", b"run_me\n");
                fi_entry(s, "120000", "old_exact_sym", b"exact_target");
                fi_entry(s, "120000", "old_inexact_sym", multi_a);
                fi_entry(s, "100644", "old_reg_to_sym_rename", long_reg);
                fi_entry(s, "120000", "copy_src_sym", long_sym);
                fi_entry(s, "100644", "copy_src_reg", long_reg);
                fi_entry(s, "100644", "dir_becomes_sym/inside", b"inside\n");
                let _ = writeln!(s, "M 160000 {sub_oid} mod_becomes_sym");
                let _ = writeln!(s, "M 160000 {sub_oid} still_mod");
                fi_entry(s, "100644", "still_dir/file", b"dir\n");
            });

            commit(2, Some(1), 1_700_000_060, "c2", &|s| {
                fi_entry(s, "120000", "sym_update", b"new_target");
                fi_entry(s, "120000", "sym_multi", b"l1\nl2_mod\nl3\n");
                fi_entry(s, "120000", "sym_ws", b"a   b   c");
                fi_entry(s, "120000", "reg_to_sym", b"same_bytes");
                fi_entry(s, "100644", "sym_to_reg", b"same_bytes");
                fi_entry(s, "100755", "exec_flip", b"run_me\n");
                s.extend_from_slice(b"D old_exact_sym\n");
                fi_entry(s, "120000", "new_exact_sym", b"exact_target");
                s.extend_from_slice(b"D old_inexact_sym\n");
                fi_entry(s, "120000", "new_inexact_sym", multi_b);
                s.extend_from_slice(b"D old_reg_to_sym_rename\n");
                fi_entry(s, "120000", "new_sym_from_reg", long_reg);
                fi_entry(s, "100644", "copied_sym_to_reg", long_sym);
                fi_entry(s, "120000", "copied_sym_to_sym", long_sym);
                fi_entry(s, "120000", "copied_reg_to_sym", long_reg);
                s.extend_from_slice(b"D dir_becomes_sym/inside\n");
                fi_entry(s, "120000", "dir_becomes_sym", b"replaced_dir");
                s.extend_from_slice(b"D mod_becomes_sym\n");
                fi_entry(s, "120000", "mod_becomes_sym", b"replaced_mod");
            });

            commit(3, Some(2), 1_700_000_120, "c3", &|s| {
                fi_entry(s, "120000", "reg_to_sym", b"updated_after_sym");
                fi_entry(s, "100644", "sym_to_reg", b"updated_after_reg");
            });

            let ids = import_repo(root, bare, &stream)?;
            let (c1, c2, c3) = (&ids[0], &ids[1], &ids[2]);

            for with_graph in [false, true] {
                if with_graph {
                    git(
                        root,
                        &["commit-graph", "write", "--reachable", "--changed-paths"],
                    )?;
                }
                let label = format!("{hash} bare={bare} graph={with_graph}");
                let queries: Vec<Vec<String>> = vec![
                    vec!["blame", "--porcelain", c1, "--", "AGENTS.md"],
                    vec!["blame", "-L", "1,30", "--porcelain", c1, "--", "AGENTS.md"],
                    vec!["blame", "-L", "2,5", "--porcelain", c1, "--", "AGENTS.md"],
                    vec!["blame", "--line-porcelain", c3, "--", "AGENTS.md"],
                    vec!["blame", "--incremental", c3, "--", "AGENTS.md"],
                    vec!["blame", c3, "--", "AGENTS.md"],
                    vec!["blame", "-c", c3, "--", "AGENTS.md"],
                    vec![
                        "blame",
                        "--porcelain",
                        c3,
                        "--",
                        "tools/testing/selftests/vfio/lib/drivers/mlx5/mlx5_ifc.h",
                    ],
                    vec!["blame", "--porcelain", c3, "--", "sym_update"],
                    vec!["blame", "--porcelain", c3, "--", "sym_multi"],
                    vec!["blame", "--porcelain", "-L", "2,2", c3, "--", "sym_multi"],
                    vec!["blame", "--porcelain", "-w", c3, "--", "sym_ws"],
                    vec!["blame", "--porcelain", c2, "--", "reg_to_sym"],
                    vec!["blame", "--porcelain", c2, "--", "sym_to_reg"],
                    vec!["blame", "--porcelain", c3, "--", "reg_to_sym"],
                    vec!["blame", "--porcelain", c3, "--", "sym_to_reg"],
                    vec!["blame", "--porcelain", c3, "--", "exec_flip"],
                    vec!["blame", "--porcelain", c3, "--", "new_exact_sym"],
                    vec!["blame", "--porcelain", c3, "--", "new_inexact_sym"],
                    vec!["blame", "--porcelain", "-C", c3, "--", "new_inexact_sym"],
                    vec!["blame", "--porcelain", c3, "--", "new_sym_from_reg"],
                    vec![
                        "blame",
                        "--porcelain",
                        "-C",
                        "-C",
                        c3,
                        "--",
                        "copied_sym_to_reg",
                    ],
                    vec![
                        "blame",
                        "--porcelain",
                        "-C",
                        "-C",
                        c3,
                        "--",
                        "copied_sym_to_sym",
                    ],
                    vec![
                        "blame",
                        "--porcelain",
                        "-C",
                        "-C",
                        c3,
                        "--",
                        "copied_reg_to_sym",
                    ],
                    vec![
                        "blame",
                        "--porcelain",
                        "-C",
                        "-C",
                        "-C",
                        c3,
                        "--",
                        "copied_sym_to_reg",
                    ],
                    vec!["blame", "--porcelain", c3, "--", "dir_becomes_sym"],
                    vec!["blame", "--porcelain", c3, "--", "mod_becomes_sym"],
                    vec![
                        "blame",
                        "--porcelain",
                        "--reverse",
                        &format!("{c1}..{c3}"),
                        "--",
                        "sym_update",
                    ],
                    vec![
                        "blame",
                        "--porcelain",
                        "--reverse",
                        &format!("{c1}..{c3}"),
                        "--",
                        "reg_to_sym",
                    ],
                    vec![
                        "blame",
                        "--porcelain",
                        "--reverse",
                        &format!("{c1}..{c3}"),
                        "--",
                        "sym_to_reg",
                    ],
                    // Directories (040000) and gitlinks (160000) must fail with exit 128.
                    vec!["blame", "--porcelain", c3, "--", "still_dir"],
                    vec!["blame", "--porcelain", c3, "--", "still_mod"],
                ]
                .into_iter()
                .map(|v| v.into_iter().map(str::to_owned).collect())
                .collect();

                for q in &queries {
                    let args: Vec<&str> = q.iter().map(String::as_str).collect();
                    agree(root, &args, &label)?;
                }

                // `--contents -` against a committed symlink (exact match, partial match, `-M1`).
                agree_uncommitted(
                    root,
                    &[
                        "blame",
                        "--porcelain",
                        "--contents",
                        "-",
                        c3,
                        "--",
                        "AGENTS.md",
                    ],
                    Some(b"README"),
                    &label,
                )?;
                agree_uncommitted(
                    root,
                    &[
                        "blame",
                        "--porcelain",
                        "--contents",
                        "-",
                        c3,
                        "--",
                        "sym_multi",
                    ],
                    Some(b"l1\nchanged\nl3\n"),
                    &label,
                )?;
                agree_uncommitted(
                    root,
                    &[
                        "blame",
                        "--porcelain",
                        "-M1",
                        "--contents",
                        "-",
                        c3,
                        "--",
                        "sym_multi",
                    ],
                    Some(b"l3\nl1\nl2_mod\n"),
                    &label,
                )?;
            }
        }
    }
    Ok(())
}

/// Worktree symlink blame parity: never follow the symlink target on disk,
/// blame uncommitted target edits, type-change transitions, filter attributes,
/// and `core.symlinks = false` emulation.
#[test]
fn blame_worktree_symlinks_match_git() -> Result {
    // Cross-platform `core.symlinks = false` check (works on Linux, macOS, Windows).
    {
        let dir = init("sha1")?;
        let root = dir.path();
        git(root, &["config", "core.symlinks", "false"])?;
        let mut stream = Vec::new();
        let _ = write!(
            stream,
            "commit refs/heads/main\nmark :1\nauthor A <a@x.invalid> 1700000000 +0000\n\
             committer C <c@x.invalid> 1700000000 +0000\ndata 2\nc1\n"
        );
        fi_entry(&mut stream, "120000", "link_file", b"target_value");
        fi_entry(&mut stream, "120000", "link_multi", b"l1\nl2\nl3\n");
        import(root, &stream)?;
        git(root, &["checkout", "-f", "main"])?;
        agree_uncommitted(
            root,
            &["blame", "--porcelain", "link_file"],
            None,
            "symlinks=false clean",
        )?;
        // Indexed 120000 symlinks inherit symlink mode for `--contents -`
        // (exact match attributes to c1; partial match attributes surviving
        // lines to c1 and changed lines to External file with `previous`).
        agree_uncommitted(
            root,
            &["blame", "--porcelain", "--contents", "-", "--", "link_file"],
            Some(b"target_value"),
            "indexed symlink --contents exact",
        )?;
        agree_uncommitted(
            root,
            &[
                "blame",
                "--porcelain",
                "--contents",
                "-",
                "HEAD",
                "--",
                "link_multi",
            ],
            Some(b"l1\nchanged\nl3\n"),
            "indexed symlink --contents partial",
        )?;
        agree_uncommitted(
            root,
            &[
                "blame",
                "--porcelain",
                "-M1",
                "--contents",
                "-",
                "HEAD",
                "--",
                "link_multi",
            ],
            Some(b"l3\nl1\nl2\n"),
            "indexed symlink --contents -M1",
        )?;
        fs::write(root.join("link_file"), b"edited_target_value")?;
        agree_uncommitted(
            root,
            &["blame", "--porcelain", "link_file"],
            None,
            "symlinks=false edited",
        )?;
        agree(
            root,
            &["blame", "--porcelain", "HEAD", "--", "link_file"],
            "symlinks=false HEAD",
        )?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir()?;
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, b"TOP_SECRET_OUTSIDE_FILE_DO_NOT_READ\n")?;
        let secret_str = secret.to_string_lossy().into_owned();

        for hash in ["sha1", "sha256"] {
            let dir = init(hash)?;
            let root = dir.path();
            fs::write(root.join("target.txt"), b"target line 1\ntarget line 2\n")?;
            fs::write(
                root.join(".gitattributes"),
                b"sym_to_file filter=nonexistent\n",
            )?;
            fs::create_dir_all(root.join("sub"))?;
            fs::write(root.join("sub/file.txt"), b"sub file\n")?;
            symlink("target.txt", root.join("sym_to_file"))?;
            symlink("does-not-exist", root.join("sym_dangling"))?;
            symlink("sub", root.join("sym_to_dir"))?;
            symlink(&secret, root.join("sym_outside"))?;
            symlink("../target.txt", root.join("sub/nested_sym"))?;

            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "c1"])?;

            // Clean worktree symlinks must blame c1 and NEVER read target file bytes.
            for path in [
                "sym_to_file",
                "sym_dangling",
                "sym_to_dir",
                "sym_outside",
                "sub/nested_sym",
            ] {
                agree(
                    root,
                    &["blame", "--porcelain", path],
                    &format!("{hash} clean {path}"),
                )?;
                agree(
                    root,
                    &["blame", path],
                    &format!("{hash} clean human {path}"),
                )?;
            }
            let out = rgit(root, &["blame", "--porcelain", "sym_outside"])?;
            assert!(out.status.success());
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                !stdout.contains("TOP_SECRET_OUTSIDE_FILE_DO_NOT_READ"),
                "rgit followed symlink target outside repo: {stdout}"
            );
            assert!(
                stdout.contains(&format!("\t{secret_str}\n")),
                "expected raw symlink target path in output: {stdout}"
            );

            // Checked-out Unix symlink inherits 120000 mode from the index under `--contents -`.
            agree_uncommitted(
                root,
                &[
                    "blame",
                    "--porcelain",
                    "--contents",
                    "-",
                    "--",
                    "sym_to_file",
                ],
                Some(b"target.txt"),
                &format!("{hash} unix indexed symlink --contents exact"),
            )?;
            agree_uncommitted(
                root,
                &[
                    "blame",
                    "--porcelain",
                    "--contents",
                    "-",
                    "--",
                    "sym_to_file",
                ],
                Some(b"other_target"),
                &format!("{hash} unix indexed symlink --contents mismatch"),
            )?;

            // Modified worktree symlink target -> Not Committed Yet with `previous`.
            fs::remove_file(root.join("sym_to_file"))?;
            symlink("uncommitted_target", root.join("sym_to_file"))?;
            agree_uncommitted(
                root,
                &["blame", "--porcelain", "sym_to_file"],
                None,
                &format!("{hash} modified worktree sym"),
            )?;

            // Regular file replaced by symlink in worktree -> Not Committed Yet, NO `previous`.
            fs::remove_file(root.join("target.txt"))?;
            symlink("target line 1", root.join("target.txt"))?;
            agree_uncommitted(
                root,
                &["blame", "--porcelain", "target.txt"],
                None,
                &format!("{hash} worktree reg->sym"),
            )?;

            // Symlink replaced by regular file in worktree -> Not Committed Yet, NO `previous`.
            fs::remove_file(root.join("sym_dangling"))?;
            fs::write(root.join("sym_dangling"), b"does-not-exist\n")?;
            agree_uncommitted(
                root,
                &["blame", "--porcelain", "sym_dangling"],
                None,
                &format!("{hash} worktree sym->reg"),
            )?;
        }
    }
    Ok(())
}

/// Seeded differential MBT over random commit DAGs containing symlinks
/// (`120000`), regular/executable files (`100644`/`100755`), type transitions,
/// exact renames, merges, and copy sources, comparing rgit vs C Git byte-for-byte.
#[test]
fn seeded_blame_symlink_history_mbt_matches_git() -> Result {
    const NAMES: [&str; 5] = ["a", "b", "dir/c", "dir/d", "e"];
    const TOKENS: [&str; 6] = [
        "alpha_beta_gamma_1111",
        "delta_epsilon_zeta_2222",
        "eta_theta_iota_3333",
        "../README",
        "a b c",
        "a   b   c",
    ];
    let count = runs(12)?;
    let mut failures = String::new();
    for seed in 0..count {
        let hash = if seed % 2 == 0 { "sha1" } else { "sha256" };
        let mut rng = SplitMix64(0x5052_1010_u64 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let dir = init(hash)?;
        let root = dir.path();
        let mut stream = Vec::new();
        // Track each commit's (mode, bytes) map.
        let mut trees: Vec<BTreeMap<&'static str, (&'static str, Vec<u8>)>> = Vec::new();
        let commits = 6 + rng.below(5);
        for c in 0..commits {
            let mut parents = Vec::new();
            if c > 0 {
                let p1 = c - 1;
                parents.push(p1);
                if c >= 2 && rng.chance(25) {
                    let p2 = rng.below(c - 1);
                    if p2 != p1 {
                        parents.push(p2);
                    }
                }
            }
            let mut tree = parents
                .first()
                .map(|&p| trees[p].clone())
                .unwrap_or_default();
            if let Some(&p2) = parents.get(1) {
                for (&k, v) in &trees[p2] {
                    if rng.chance(40) {
                        tree.insert(k, v.clone());
                    }
                }
            }
            let edits = 1 + rng.below(3);
            for _ in 0..edits {
                let name = NAMES[rng.below(NAMES.len())];
                let action = rng.below(10);
                if action == 0 && tree.len() > 1 {
                    tree.remove(name);
                } else if action == 1 && !tree.is_empty() {
                    // Exact rename or copy of an existing entry (often a symlink).
                    let keys: Vec<_> = tree.keys().copied().collect();
                    let src = keys[rng.below(keys.len())];
                    if src != name {
                        let (mode, data) = tree[src].clone();
                        let new_mode = if rng.chance(70) {
                            mode
                        } else if mode == "120000" {
                            "100644"
                        } else {
                            "120000"
                        };
                        tree.insert(name, (new_mode, data));
                        if rng.chance(50) {
                            tree.remove(src);
                        }
                    }
                } else {
                    let mode = match rng.below(10) {
                        0..=4 => "120000",
                        5..=7 => "100644",
                        _ => "100755",
                    };
                    let mut data = Vec::new();
                    let lines = if mode == "120000" && rng.chance(65) {
                        1
                    } else {
                        1 + rng.below(3)
                    };
                    for i in 0..lines {
                        let tok = TOKENS[rng.below(TOKENS.len())];
                        data.extend_from_slice(tok.as_bytes());
                        if i + 1 < lines || mode != "120000" || rng.chance(30) {
                            data.push(b'\n');
                        }
                    }
                    tree.insert(name, (mode, data));
                }
            }
            if tree.is_empty() {
                tree.insert("a", ("120000", b"fallback".to_vec()));
            }
            let time = 1_767_300_000 + 60 * c;
            let _ = write!(
                stream,
                "commit refs/heads/main\nmark :{}\nauthor A <a@x.invalid> {time} +0000\n\
                 committer C <c@x.invalid> {time} +0000\ndata 2\nc{c}\n",
                c + 1
            );
            for (idx, &p) in parents.iter().enumerate() {
                let _ = writeln!(
                    stream,
                    "{} :{}",
                    if idx == 0 { "from" } else { "merge" },
                    p + 1
                );
            }
            stream.extend_from_slice(b"deleteall\n");
            for (&path, (mode, data)) in &tree {
                fi_entry(&mut stream, mode, path, data);
            }
            trees.push(tree);
        }
        let ids = import(root, &stream)?;
        if rng.chance(50) {
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;
        }
        let tip_tree = trees.last().ok_or("empty history")?;
        let tip = ids.last().ok_or("empty ids")?;
        let first = ids.first().ok_or("empty ids")?;
        for &path in tip_tree.keys() {
            let mut queries: Vec<Vec<&str>> = vec![
                vec!["blame", "--porcelain", tip, "--", path],
                vec!["blame", "--line-porcelain", "-w", tip, "--", path],
                vec!["blame", "-s", "-f", "-n", "-M1", tip, "--", path],
                vec!["blame", "--porcelain", "-C1", "-C1", tip, "--", path],
                vec!["blame", "--porcelain", "-L", "1,30", tip, "--", path],
            ];
            let range = format!("{first}..{tip}");
            if trees[0].contains_key(path) {
                queries.push(vec![
                    "blame",
                    "--porcelain",
                    "--reverse",
                    &range,
                    "--",
                    path,
                ]);
            }
            for q in queries {
                if let Err(err) = agree(root, &q, &format!("seed={seed} hash={hash}")) {
                    let _ = writeln!(failures, "{err}");
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures}");
    Ok(())
}

/// Differential exit-code and output parity for `grep` across match (`0`),
/// no-match (`1`), fatal errors (`128`), and CLI usage/option errors (`129`).
#[test]
fn grep_exit_codes_match_git_across_usage_match_and_fatal_errors() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::write(
        root.join("read_write.c"),
        b"file->f_op->read();\nplain line\n",
    )?;
    git(root, &["add", "read_write.c"])?;
    git(root, &["commit", "-qm", "c1"])?;
    let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();

    // Cases where exit code AND stdout must match C Git byte-for-byte.
    let exact_output_cases: Vec<(&str, Vec<&str>, i32)> = vec![
        (
            "match with -e and rev",
            vec![
                "grep",
                "-F",
                "-n",
                "-e",
                "->f_op",
                &head,
                "--",
                "read_write.c",
            ],
            0,
        ),
        (
            "no match with -e and rev",
            vec![
                "grep",
                "-F",
                "-n",
                "-e",
                "nope",
                &head,
                "--",
                "read_write.c",
            ],
            1,
        ),
        (
            "match with -- before hyphen pattern",
            vec!["grep", "-F", "-n", "--", "->f_op"],
            0,
        ),
        (
            "match with -- before hyphen pattern and rev",
            vec!["grep", "-F", "-n", "--", "->f_op", &head],
            0,
        ),
        (
            "match with -- before hyphen pattern, rev, and second -- path",
            vec![
                "grep",
                "-F",
                "-n",
                "--",
                "->f_op",
                &head,
                "--",
                "read_write.c",
            ],
            0,
        ),
        (
            "match with -- before hyphen pattern and path",
            vec!["grep", "-F", "-n", "--", "->f_op", "read_write.c"],
            0,
        ),
        (
            "no match with -- before path-like pattern",
            vec!["grep", "-F", "-n", "--", "read_write.c"],
            1,
        ),
    ];
    for (label, args, want_code) in &exact_output_cases {
        let expected = git_command(root).args(args).output()?;
        let actual = rgit(root, args)?;
        assert_eq!(expected.status.code(), Some(*want_code), "oracle {label}");
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{label} exit code mismatch\ngit stderr: {}\nrgit stderr: {}",
            String::from_utf8_lossy(&expected.stderr),
            String::from_utf8_lossy(&actual.stderr),
        );
        assert_eq!(actual.stdout, expected.stdout, "{label} stdout mismatch");
    }

    // Error cases where exact exit code (129 usage vs 128 fatal) must match C Git.
    let error_cases: Vec<(&str, Vec<&str>, i32)> = vec![
        // Wave 2 Cluster #13 exact reproducer shape:
        (
            "cluster 13 unknown short switch ->f_op",
            vec!["grep", "-F", "-n", "->f_op", &head, "--", "read_write.c"],
            129,
        ),
        ("unknown short switch -Z", vec!["grep", "-Z", "plain"], 129),
        (
            "unknown long option",
            vec!["grep", "--no-such-flag", "plain"],
            129,
        ),
        ("missing -e value", vec!["grep", "-e"], 129),
        ("missing -A value", vec!["grep", "-A"], 129),
        ("invalid -A value", vec!["grep", "-A", "abc", "plain"], 129),
        (
            "invalid --binary-files value",
            vec!["grep", "--binary-files=bogus", "plain"],
            129,
        ),
        ("missing pattern", vec!["grep"], 128),
        ("missing pattern after --", vec!["grep", "--"], 128),
        ("invalid regex", vec!["grep", "["], 128),
        (
            "missing revision",
            vec!["grep", "plain", "deadbeef12345678", "--", "read_write.c"],
            128,
        ),
        (
            "cached + revision",
            vec!["grep", "--cached", "plain", &head],
            128,
        ),
        (
            "cached + untracked",
            vec!["grep", "--cached", "--untracked", "plain"],
            128,
        ),
        (
            "cached + no-index",
            vec!["grep", "--cached", "--no-index", "plain"],
            128,
        ),
        (
            "untracked + recurse-submodules",
            vec!["grep", "--untracked", "--recurse-submodules", "plain"],
            128,
        ),
        (
            "negative threads",
            vec!["grep", "--threads=-1", "plain"],
            128,
        ),
    ];
    for (label, args, want_code) in &error_cases {
        let expected = git_command(root).args(args).output()?;
        let actual = rgit(root, args)?;
        assert_eq!(
            expected.status.code(),
            Some(*want_code),
            "oracle {label} stderr: {}",
            String::from_utf8_lossy(&expected.stderr),
        );
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{label}: expected {:?}, got {:?}\ngit stderr: {}\nrgit stderr: {}",
            expected.status.code(),
            actual.status.code(),
            String::from_utf8_lossy(&expected.stderr),
            String::from_utf8_lossy(&actual.stderr),
        );
    }

    // `-C <dir> grep <bad-option>` must still exit 129.
    let outside = tempfile::tempdir()?;
    let with_c = rgit(
        outside.path(),
        &[
            "-C",
            &root.to_string_lossy(),
            "grep",
            "-F",
            "-n",
            "->f_op",
            &head,
            "--",
            "read_write.c",
        ],
    )?;
    assert_eq!(with_c.status.code(), Some(129));

    // Running grep outside a repository exits 128 like C Git.
    let git_out = git_command(outside.path())
        .args(["grep", "plain"])
        .output()?;
    let rgit_out = rgit(outside.path(), &["grep", "plain"])?;
    assert_eq!(git_out.status.code(), Some(128));
    assert_eq!(rgit_out.status.code(), Some(128));

    Ok(())
}

/// Differential CLI regression coverage for missing paths, worktree edge cases,
/// and symlink/traversal safety in `rgit blame` vs black-box C Git.
#[test]
fn blame_missing_path_classification_and_safety_match_c_git() -> Result {
    let missing = "third_party/sqlite/amalgamation/sqlite3.c";

    for (hash, ref_format) in [("sha1", "files"), ("sha256", "reftable")] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
                &format!("--ref-format={ref_format}"),
            ],
        )?;

        // Unborn HEAD must fail cleanly (not "unsafe repository path").
        let unborn_git = git_command(root).args(["blame", "--", missing]).output()?;
        let unborn_rgit = rgit(root, &["blame", "--", missing])?;
        assert_eq!(unborn_rgit.status.code(), unborn_git.status.code());
        assert_eq!(unborn_rgit.status.code(), Some(128));
        assert!(unborn_rgit.stdout.is_empty());
        assert!(
            !String::from_utf8_lossy(&unborn_rgit.stderr).contains("unsafe repository path"),
            "unborn HEAD stderr: {}",
            String::from_utf8_lossy(&unborn_rgit.stderr)
        );

        fs::create_dir_all(root.join("sub"))?;
        fs::write(root.join("a.txt"), b"line 1\n")?;
        fs::write(root.join("sub/b.txt"), b"sub line\n")?;
        fs::write(root.join("del_wt.txt"), b"deleted in worktree\n")?;
        fs::write(root.join("dir_wt.txt"), b"replaced by dir\n")?;
        fs::write(root.join("rm_cached_clean.txt"), b"rm cached clean\n")?;
        fs::write(root.join("rm_cached_dirty.txt"), b"rm cached dirty\n")?;
        fs::write(root.join("rm_both.txt"), b"rm both\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "c1"])?;

        fs::write(root.join("a.txt"), b"line 1\nline 2\n")?;
        git(root, &["commit", "-qam", "c2"])?;

        fs::write(root.join("staged_only.txt"), b"staged only\n")?;
        git(root, &["add", "staged_only.txt"])?;
        fs::write(root.join("untracked.txt"), b"untracked\n")?;
        fs::remove_file(root.join("del_wt.txt"))?;
        fs::remove_file(root.join("dir_wt.txt"))?;
        fs::create_dir(root.join("dir_wt.txt"))?;
        git(root, &["rm", "--cached", "-q", "rm_cached_clean.txt"])?;
        git(root, &["rm", "--cached", "-q", "rm_cached_dirty.txt"])?;
        fs::write(root.join("rm_cached_dirty.txt"), b"dirty worktree\n")?;
        git(root, &["rm", "-q", "rm_both.txt"])?;

        for with_graph in [false, true] {
            if with_graph {
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--changed-paths"],
                )?;
            }
            let label = format!("{hash}/{ref_format} graph={with_graph}");

            // Exact stderr parity for missing worktree/HEAD paths.
            for args in [
                vec!["blame", "--", missing],
                vec!["blame", missing],
                vec!["blame", "--", "untracked.txt"],
                vec!["blame", "--", "sub"],
                vec!["blame", "--", "sub/"],
                vec!["blame", "--", "a.txt/child"],
                vec!["blame", "HEAD..HEAD", "--", missing],
            ] {
                let expected = git_command(root).args(&args).output()?;
                let actual = rgit(root, &args)?;
                assert_eq!(actual.status.code(), Some(128), "{label} {args:?}");
                assert_eq!(
                    actual.status.code(),
                    expected.status.code(),
                    "{label} {args:?}"
                );
                assert!(actual.stdout.is_empty(), "{label} {args:?}");
                assert_eq!(
                    String::from_utf8_lossy(&actual.stderr),
                    String::from_utf8_lossy(&expected.stderr),
                    "{label} {args:?} stderr mismatch"
                );
            }

            // Explicit revision & range missing paths report `no such path '<path>' in <rev>`.
            for (args, want_rev) in [
                (vec!["blame", "HEAD", "--", missing], "HEAD"),
                (vec!["blame", "HEAD~1", "--", missing], "HEAD~1"),
                (vec!["blame", "HEAD~1..HEAD", "--", missing], "HEAD"),
                (
                    vec!["blame", "--reverse", "HEAD~1..HEAD", "--", missing],
                    "HEAD~1",
                ),
            ] {
                let expected = git_command(root).args(&args).output()?;
                let actual = rgit(root, &args)?;
                assert_eq!(actual.status.code(), Some(128), "{label} {args:?}");
                assert_eq!(actual.status.code(), expected.status.code());
                assert!(actual.stdout.is_empty());
                assert_eq!(
                    String::from_utf8_lossy(&actual.stderr),
                    format!("fatal: no such path '{missing}' in {want_rev}\n"),
                    "{label} {args:?} stderr mismatch"
                );
            }

            // `--contents -` on missing path reports missing path, on staged_only succeeds.
            for args in [
                vec!["blame", "--contents", "-", "--", missing],
                vec!["blame", "--contents", "-", "HEAD", "--", missing],
            ] {
                let mut child = Command::new(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(&args)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
                    .env_remove("GIT_CONFIG_COUNT")
                    .env_remove("GIT_CONFIG_PARAMETERS")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                if let Some(mut pipe) = child.stdin.take() {
                    pipe.write_all(b"override\n")?;
                }
                let actual = child.wait_with_output()?;
                assert_eq!(actual.status.code(), Some(128), "{label} {args:?}");
                assert!(actual.stdout.is_empty());
                assert_eq!(
                    String::from_utf8_lossy(&actual.stderr),
                    format!("fatal: no such path '{missing}' in HEAD\n"),
                    "{label} {args:?}"
                );
            }
            agree_uncommitted(
                root,
                &[
                    "blame",
                    "--porcelain",
                    "--contents",
                    "-",
                    "--",
                    "staged_only.txt",
                ],
                Some(b"override\n"),
                &format!("{label} --contents staged_only"),
            )?;
            agree_uncommitted(
                root,
                &[
                    "blame",
                    "--porcelain",
                    "--contents",
                    "-",
                    "HEAD~1",
                    "--",
                    "staged_only.txt",
                ],
                Some(b"override\n"),
                &format!("{label} --contents HEAD~1 staged_only"),
            )?;

            // Subdirectory relative missing paths match C Git verbatim.
            let sub = root.join("sub");
            for args in [
                vec!["blame", "--", "missing.txt"],
                vec!["blame", "--", "../missing.txt"],
            ] {
                let expected = git_command(&sub).args(&args).output()?;
                let actual = rgit(&sub, &args)?;
                assert_eq!(actual.status.code(), Some(128));
                assert_eq!(actual.status.code(), expected.status.code());
                assert!(actual.stdout.is_empty());
                assert_eq!(
                    String::from_utf8_lossy(&actual.stderr),
                    String::from_utf8_lossy(&expected.stderr),
                    "{label} sub {args:?}"
                );
            }

            // Deleted-in-worktree, replaced-by-dir, staged-only, and `rm --cached`.
            for deleted in ["del_wt.txt", "rm_both.txt"] {
                let expected = git_command(root).args(["blame", "--", deleted]).output()?;
                let actual = rgit(root, &["blame", "--", deleted])?;
                assert_eq!(actual.status.code(), Some(128));
                assert_eq!(actual.status.code(), expected.status.code());
                assert_eq!(
                    String::from_utf8_lossy(&actual.stderr),
                    String::from_utf8_lossy(&expected.stderr),
                    "{label} {deleted}"
                );
                agree(
                    root,
                    &["blame", "--porcelain", "HEAD", "--", deleted],
                    &label,
                )?;
            }
            let dir_expected = git_command(root)
                .args(["blame", "--", "dir_wt.txt"])
                .output()?;
            let dir_actual = rgit(root, &["blame", "--", "dir_wt.txt"])?;
            assert_eq!(dir_actual.status.code(), Some(128));
            assert_eq!(dir_actual.status.code(), dir_expected.status.code());
            assert!(
                !String::from_utf8_lossy(&dir_actual.stderr).contains("unsafe repository path"),
                "{label} dir_wt stderr: {}",
                String::from_utf8_lossy(&dir_actual.stderr)
            );
            agree_uncommitted(
                root,
                &["blame", "--porcelain", "--", "staged_only.txt"],
                None,
                &format!("{label} staged_only"),
            )?;
            agree(
                root,
                &["blame", "--porcelain", "--", "rm_cached_clean.txt"],
                &format!("{label} rm_cached_clean"),
            )?;
            agree_uncommitted(
                root,
                &["blame", "--porcelain", "--", "rm_cached_dirty.txt"],
                None,
                &format!("{label} rm_cached_dirty"),
            )?;

            // Traversal and `.git` paths stay strictly rejected.
            for traversal in ["../outside", "/etc/passwd"] {
                let actual = rgit(root, &["blame", "--", traversal])?;
                assert_eq!(actual.status.code(), Some(128), "{label} {traversal}");
                assert!(actual.stdout.is_empty());
            }
            let sub_escape = rgit(&sub, &["blame", "--", "../../outside"])?;
            assert_eq!(sub_escape.status.code(), Some(128));
            assert!(sub_escape.stdout.is_empty());
            for dotgit in [".git/config", ".GIT/config", ".git/"] {
                for args in [
                    vec!["blame", "--", dotgit],
                    vec!["blame", "HEAD", "--", dotgit],
                ] {
                    let actual = rgit(root, &args)?;
                    assert_eq!(actual.status.code(), Some(128), "{label} {args:?}");
                    assert!(actual.stdout.is_empty());
                    assert!(
                        String::from_utf8_lossy(&actual.stderr).contains("unsafe repository path"),
                        "{label} {args:?} must remain unsafe repository path, got: {}",
                        String::from_utf8_lossy(&actual.stderr)
                    );
                }
            }
        }

        // Bare repo parity.
        let bare_dir = tempfile::tempdir()?;
        git(
            bare_dir.path(),
            &["clone", "--bare", "-q", &root.to_string_lossy(), "."],
        )?;
        for (args, want_rev) in [
            (vec!["blame", "--", missing], "HEAD"),
            (vec!["blame", "HEAD", "--", missing], "HEAD"),
            (vec!["blame", "HEAD~1", "--", missing], "HEAD~1"),
        ] {
            let expected = git_command(bare_dir.path()).args(&args).output()?;
            let actual = rgit(bare_dir.path(), &args)?;
            assert_eq!(actual.status.code(), Some(128));
            assert_eq!(actual.status.code(), expected.status.code());
            assert!(actual.stdout.is_empty());
            assert_eq!(
                String::from_utf8_lossy(&actual.stderr),
                format!("fatal: no such path '{missing}' in {want_rev}\n")
            );
        }
        agree(
            bare_dir.path(),
            &["blame", "--porcelain", "--", "a.txt"],
            "bare a.txt",
        )?;
    }

    // Sparse checkout: skipped tracked path reports Cannot lstat, missing path reports no such path.
    {
        let dir = init("sha1")?;
        let root = dir.path();
        fs::create_dir_all(root.join("a"))?;
        fs::create_dir_all(root.join("b"))?;
        fs::write(root.join("a/f.txt"), b"a\n")?;
        fs::write(root.join("b/g.txt"), b"b\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "c1"])?;
        git(root, &["sparse-checkout", "set", "a"])?;

        for path in ["b/g.txt", "b/missing.txt"] {
            let expected = git_command(root).args(["blame", "--", path]).output()?;
            let actual = rgit(root, &["blame", "--", path])?;
            assert_eq!(actual.status.code(), Some(128));
            assert_eq!(actual.status.code(), expected.status.code());
            assert_eq!(
                String::from_utf8_lossy(&actual.stderr),
                String::from_utf8_lossy(&expected.stderr),
                "sparse {path}"
            );
        }
        agree(
            root,
            &["blame", "--porcelain", "HEAD", "--", "b/g.txt"],
            "sparse HEAD",
        )?;
    }

    // Unix symlink traversal safety: untracked/tracked symlink dirs and parent replacement.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir()?;
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, b"TOP_SECRET_BLAME_ESCAPE\n")?;
        fs::write(outside.path().join("b.txt"), b"TOP_SECRET_DIR_ESCAPE\n")?;

        let dir = init("sha1")?;
        let root = dir.path();
        fs::create_dir_all(root.join("sub"))?;
        fs::write(root.join("sub/b.txt"), b"tracked sub\n")?;
        symlink("sub", root.join("tracked_linkdir"))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "c1"])?;

        symlink(&secret, root.join("untracked_sym"))?;
        symlink(outside.path(), root.join("escape_dir"))?;

        for path in [
            "untracked_sym",
            "escape_dir/secret.txt",
            "tracked_linkdir/b.txt",
        ] {
            let expected = git_command(root).args(["blame", "--", path]).output()?;
            let actual = rgit(root, &["blame", "--", path])?;
            assert_eq!(actual.status.code(), Some(128), "symlink {path}");
            assert_eq!(actual.status.code(), expected.status.code());
            assert!(actual.stdout.is_empty());
            assert_eq!(
                String::from_utf8_lossy(&actual.stderr),
                String::from_utf8_lossy(&expected.stderr),
                "symlink {path} stderr"
            );
            assert!(!String::from_utf8_lossy(&actual.stdout).contains("TOP_SECRET"));
            assert!(!String::from_utf8_lossy(&actual.stderr).contains("TOP_SECRET"));
        }

        // Replacing a tracked parent directory with a symlink outside the repo must fail closed.
        fs::remove_dir_all(root.join("sub"))?;
        symlink(outside.path(), root.join("sub"))?;
        let actual = rgit(root, &["blame", "--", "sub/b.txt"])?;
        assert_eq!(actual.status.code(), Some(128));
        assert!(actual.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&actual.stdout).contains("TOP_SECRET"));
        assert!(!String::from_utf8_lossy(&actual.stderr).contains("TOP_SECRET"));
    }

    Ok(())
}

/// Seeded MBT comparing `rgit blame` against black-box C Git across randomized
/// combinations of tracked, staged, `rm --cached`, deleted, untracked, missing,
/// directory, and revision queries.
#[test]
fn blame_missing_and_edge_path_seeded_mbt_matches_c_git() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::create_dir_all(root.join("dir/nested"))?;
    fs::write(root.join("tracked.txt"), b"l1\nl2\n")?;
    fs::write(root.join("dir/nested/deep.txt"), b"deep1\n")?;
    fs::write(root.join("deleted_in_head.txt"), b"gone\n")?;
    fs::write(root.join("deleted_in_wt.txt"), b"wtgone\n")?;
    fs::write(root.join("rm_cached.txt"), b"cached\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "c1"])?;

    git(root, &["rm", "-q", "deleted_in_head.txt"])?;
    fs::write(root.join("tracked.txt"), b"l1\nl2\nl3\n")?;
    git(root, &["commit", "-qam", "c2"])?;

    fs::remove_file(root.join("deleted_in_wt.txt"))?;
    git(root, &["rm", "--cached", "-q", "rm_cached.txt"])?;
    fs::write(root.join("staged_new.txt"), b"new\n")?;
    git(root, &["add", "staged_new.txt"])?;
    fs::write(root.join("untracked.txt"), b"untracked\n")?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;

    let paths = [
        "tracked.txt",
        "dir/nested/deep.txt",
        "deleted_in_head.txt",
        "deleted_in_wt.txt",
        "rm_cached.txt",
        "staged_new.txt",
        "untracked.txt",
        "dir",
        "dir/",
        "dir/nested/",
        "third_party/sqlite/amalgamation/sqlite3.c",
        "tracked.txt/bogus",
    ];
    let revs: [Option<&str>; 5] = [
        None,
        Some("HEAD"),
        Some("HEAD~1"),
        Some("HEAD~1..HEAD"),
        Some("HEAD..HEAD"),
    ];

    let mut rng = SplitMix64(0xB1A3_E001_2027_0101);
    for step in 0..80usize {
        let path = paths[rng.below(paths.len())];
        let rev = revs[rng.below(revs.len())];
        let use_sep = rng.chance(50);
        let mut args: Vec<&str> = vec!["blame", "--porcelain"];
        if let Some(r) = rev {
            args.push(r);
        }
        if use_sep {
            args.push("--");
        }
        args.push(path);

        let expected = git_command(root).args(&args).output()?;
        let actual = rgit(root, &args)?;
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "step={step} {args:?}\ngit stderr: {}\nrgit stderr: {}",
            String::from_utf8_lossy(&expected.stderr),
            String::from_utf8_lossy(&actual.stderr),
        );
        if expected.status.success() {
            assert_eq!(
                String::from_utf8_lossy(&normalize_uncommitted_porcelain(&actual.stdout)),
                String::from_utf8_lossy(&normalize_uncommitted_porcelain(&expected.stdout)),
                "step={step} {args:?} stdout mismatch"
            );
        } else {
            assert!(actual.stdout.is_empty(), "step={step} {args:?}");
            let rgit_err = String::from_utf8_lossy(&actual.stderr);
            assert!(
                !rgit_err.contains("unsafe repository path"),
                "step={step} {args:?} falsely reported unsafe repository path: {rgit_err}"
            );
        }
    }
    Ok(())
}

/// Failpoint DST boundary test: `rgit-cli`'s dev-dependency enables
/// `rgit-core/failpoints` in normal debug CI builds. Proves worktree blame
/// propagates index-read and leaf-open faults for tracked and `rm --cached`
/// files, while missing/untracked paths never reach worktree leaf-open and
/// committed HEAD blame never reads the index.
#[cfg(debug_assertions)]
#[test]
fn blame_failpoints_enforce_index_and_leaf_open_boundaries() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::write(root.join("tracked.txt"), b"hello\n")?;
    fs::write(root.join("rm_cached.txt"), b"cached\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "c1"])?;
    git(root, &["rm", "--cached", "-q", "rm_cached.txt"])?;
    fs::write(root.join("untracked.txt"), b"untracked\n")?;

    let run_fp = |args: &[&str], fp: &str| -> Result<std::process::Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("RGIT_FAILPOINT", fp)
            .output()?)
    };

    // Index-read failpoint propagates for worktree blame (tracked + missing),
    // and is not touched by committed HEAD blame.
    for path in ["tracked.txt", "third_party/sqlite/amalgamation/sqlite3.c"] {
        let out = run_fp(&["blame", "--", path], "inspect.before-index-read:error")?;
        assert_eq!(out.status.code(), Some(128));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("inspect.before-index-read"),
            "expected index-read failpoint for {path}, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let head_out = run_fp(
        &[
            "blame",
            "HEAD",
            "--",
            "third_party/sqlite/amalgamation/sqlite3.c",
        ],
        "inspect.before-index-read:error",
    )?;
    assert_eq!(head_out.status.code(), Some(128));
    let head_err = String::from_utf8_lossy(&head_out.stderr);
    assert!(head_err.contains("no such path") && !head_err.contains("inspect.before-index-read"));

    // Leaf-open failpoint trips for tracked and `rm --cached` files,
    // and NEVER trips for missing or untracked paths.
    for path in ["tracked.txt", "rm_cached.txt"] {
        let out = run_fp(&["blame", "--", path], "inspect.before-leaf-open:error")?;
        assert_eq!(out.status.code(), Some(128));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("inspect.before-leaf-open"),
            "expected leaf-open failpoint for {path}, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    for path in ["third_party/sqlite/amalgamation/sqlite3.c", "untracked.txt"] {
        let out = run_fp(&["blame", "--", path], "inspect.before-leaf-open:error")?;
        assert_eq!(out.status.code(), Some(128));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("no such path") && !err.contains("inspect.before-leaf-open"),
            "missing/untracked {path} must not reach leaf-open failpoint, got: {err}"
        );
    }
    Ok(())
}

/// Modify/delete conflict: when HEAD deleted a file and stage 3 holds the
/// other side's version under MERGE_HEAD, `blame --contents - -- file` must
/// attribute surviving lines to the merge parent just like ordinary worktree
/// blame and C Git.
#[test]
fn blame_contents_retains_merge_parents_on_modify_delete_conflict() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::write(root.join("conflict.txt"), b"base line 1\nbase line 2\n")?;
    git(root, &["add", "conflict.txt"])?;
    git(root, &["commit", "-qm", "base"])?;

    git(root, &["checkout", "-qb", "side"])?;
    fs::write(root.join("conflict.txt"), b"base line 1\nside line 2\n")?;
    git(root, &["commit", "-qam", "side modify"])?;

    git(root, &["checkout", "-q", "main"])?;
    git(root, &["rm", "-q", "conflict.txt"])?;
    git(root, &["commit", "-qm", "main delete"])?;

    let merge = git_command(root).args(["merge", "side"]).output()?;
    assert!(!merge.status.success(), "expected modify/delete conflict");

    let bytes = b"base line 1\nside line 2\n";
    agree_uncommitted(
        root,
        &["blame", "--porcelain", "--", "conflict.txt"],
        None,
        "modify/delete conflict worktree blame",
    )?;
    agree_uncommitted(
        root,
        &[
            "blame",
            "--porcelain",
            "--contents",
            "-",
            "--",
            "conflict.txt",
        ],
        Some(bytes),
        "modify/delete conflict --contents blame",
    )?;
    let wt_out = rgit(root, &["blame", "--porcelain", "--", "conflict.txt"])?;
    let mut contents_child = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args([
            "blame",
            "--porcelain",
            "--contents",
            "-",
            "--",
            "conflict.txt",
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut pipe) = contents_child.stdin.take() {
        pipe.write_all(bytes)?;
    }
    let contents_out = contents_child.wait_with_output()?;
    assert!(wt_out.status.success() && contents_out.status.success());
    assert_eq!(contents_out.stdout, wt_out.stdout);
    Ok(())
}

/// Non-UTF-8 native path bytes must be preserved verbatim on stderr for
/// missing-path diagnostics, matching black-box C Git byte-for-byte.
#[cfg(unix)]
#[test]
fn blame_missing_path_preserves_non_utf8_bytes_on_stderr() -> Result {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = init("sha1")?;
    let root = dir.path();
    fs::write(root.join("ok.txt"), b"ok\n")?;
    git(root, &["add", "ok.txt"])?;
    git(root, &["commit", "-qm", "c1"])?;

    let raw_missing = OsStr::from_bytes(b"third_party/bad\xffpath.c");
    let expected = git_command(root)
        .arg("blame")
        .arg("--")
        .arg(raw_missing)
        .output()?;
    let actual = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .arg("blame")
        .arg("--")
        .arg(raw_missing)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .output()?;

    assert_eq!(actual.status.code(), Some(128));
    assert_eq!(actual.status.code(), expected.status.code());
    assert!(actual.stdout.is_empty());
    assert_eq!(
        actual.stderr, expected.stderr,
        "non-UTF-8 missing-path stderr bytes diverged from C Git"
    );
    assert!(
        actual.stderr.windows(1).any(|w| w == [0xff]),
        "expected raw 0xff byte preserved in stderr: {:?}",
        actual.stderr
    );
    Ok(())
}
