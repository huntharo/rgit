//! PWR-776 [W42-1]: C Git differential CLI conformance tests for `replay`,
//! `last-modified`, `annotate`, `prune-packed`, `show-index`, `unpack-file`,
//! `get-tar-commit-id`, and `init-db` (`REQ-PARITY-820..827`).

#[allow(unused_imports)]
use crate::support;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use support::{Result, git, git_command, rgit};
use tempfile::tempdir;

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn init(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let output = git_command(root)
        .args(["init", "-q", "-b", "main", "--object-format", hash])
        .args(["--ref-format", backend])
        .output()?;
    if !output.status.success() {
        if std::env::var_os("CI").is_none()
            && String::from_utf8_lossy(&output.stderr).contains("unknown option")
            && backend == "reftable"
        {
            eprintln!("SKIP {hash}/{backend}: C Git has no reftable support");
            return Ok(false);
        }
        return Err(format!("init {hash}/{backend}: {output:?}").into());
    }
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["config", "commit.gpgsign", "false"])?;
    Ok(true)
}

fn rgit_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    cmd
}

fn piped(mut command: Command, input: &[u8]) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("stdin pipe")?;
    std::thread::scope(|scope| -> Result<Output> {
        let writer = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output()?;
        let sent = writer.join().map_err(|_| "stdin writer panicked")?;
        if output.status.success() {
            sent?;
        }
        Ok(output)
    })
}

fn commit(root: &Path, files: &[(&str, &[u8])], message: &str) -> Result<String> {
    for (name, data) in files {
        let path = root.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, data)?;
        git(root, &["add", name])?;
    }
    git(root, &["commit", "-q", "-m", message])?;
    Ok(
        String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned(),
    )
}

fn git_supports(root: &Path, subcommand: &str) -> bool {
    let out = git_command(root).args([subcommand, "-h"]).output();
    match out {
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            !err.contains("is not a git command")
        }
        Err(_) => false,
    }
}

fn sorted_lines(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut rows: Vec<Vec<u8>> = bytes
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    rows.sort();
    rows
}

fn sorted_nul_records(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut rows: Vec<Vec<u8>> = bytes
        .split(|&b| b == 0)
        .filter(|l| !l.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    rows.sort();
    rows
}

// REQ-PARITY-820
#[test]
fn replay_matches_c_git_across_bare_contained_advance_conflicts_and_backends() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let dir = tempdir()?;
            let work = dir.path().join("work");
            fs::create_dir_all(&work)?;
            if !init(&work, hash, backend)? {
                continue;
            }
            let base = commit(&work, &[("base.txt", b"base\n")], "base")?;

            git(&work, &["checkout", "-q", "-b", "topic"])?;
            let t1 = commit(&work, &[("t1.txt", b"one\n")], "topic 1")?;
            git(&work, &["branch", "mid"])?;
            git(
                &work,
                &["commit", "--allow-empty", "-q", "-m", "empty keep"],
            )?;
            let t2 = commit(&work, &[("t2.txt", b"two\n")], "topic 2")?;

            // Conflict branch modifying the same file as main.
            git(&work, &["checkout", "-q", "-b", "conflict", &base])?;
            commit(&work, &[("main.txt", b"from-conflict\n")], "conflict")?;

            // Advance main.
            git(&work, &["checkout", "-q", "main"])?;
            let main1 = commit(&work, &[("main.txt", b"from-main\n")], "main 1")?;

            // Clone to bare repositories so replay runs without any worktree.
            let bare_rgit = dir.path().join("bare-rgit.git");
            let bare_git = dir.path().join("bare-git.git");
            for bare in [&bare_rgit, &bare_git] {
                git(
                    dir.path(),
                    &[
                        "clone",
                        "--bare",
                        "-q",
                        work.to_str().ok_or("utf8")?,
                        bare.to_str().ok_or("utf8")?,
                    ],
                )?;
            }

            let has_git_replay = git_supports(&bare_git, "replay");
            let range = format!("{base}..topic");

            // 1) Default (omitted --ref-action) prints updates without mutating refs.
            let default_out = rgit_cmd(&bare_rgit)
                .args(["replay", "--onto", "main", &range])
                .output()?;
            assert!(
                default_out.status.success(),
                "default replay failed: {}",
                String::from_utf8_lossy(&default_out.stderr)
            );
            let print_out = rgit_cmd(&bare_rgit)
                .args(["replay", "--onto", "main", "--ref-action=print", &range])
                .output()?;
            assert_eq!(default_out.stdout, print_out.stdout);
            // Refs must still be unchanged.
            assert_eq!(
                String::from_utf8(git(&bare_rgit, &["rev-parse", "refs/heads/topic"])?.stdout)?
                    .trim(),
                t2
            );

            // Compare `--onto main --contained --ref-action=print` against C Git.
            let rgit_contained = rgit_cmd(&bare_rgit)
                .args([
                    "replay",
                    "--onto",
                    "main",
                    "--contained",
                    "--ref-action=print",
                    &range,
                ])
                .output()?;
            assert!(rgit_contained.status.success());
            let contained_str = String::from_utf8(rgit_contained.stdout.clone())?;
            assert!(contained_str.contains("update refs/heads/mid "));
            assert!(contained_str.contains(&format!(" {t1}\n")));
            assert!(contained_str.contains("update refs/heads/topic "));
            assert!(contained_str.contains(&format!(" {t2}\n")));

            if has_git_replay {
                let git_contained = git_command(&bare_git)
                    .args([
                        "replay",
                        "--onto",
                        "main",
                        "--contained",
                        "--ref-action=print",
                        &range,
                    ])
                    .output()?;
                if git_contained.status.success() {
                    assert_eq!(
                        sorted_lines(&rgit_contained.stdout),
                        sorted_lines(&git_contained.stdout),
                        "replay --contained mismatch for {hash}/{backend}"
                    );
                } else {
                    eprintln!(
                        "SKIP replay --ref-action=print oracle on {hash}/{backend}: {}",
                        String::from_utf8_lossy(&git_contained.stderr)
                    );
                }
            }

            // 2) Conflict exits 1 without mutating any ref.
            let conflict_range = format!("{base}..conflict");
            let rgit_conflict = rgit_cmd(&bare_rgit)
                .args([
                    "replay",
                    "--onto",
                    "main",
                    "--ref-action=update",
                    &conflict_range,
                ])
                .output()?;
            assert_eq!(rgit_conflict.status.code(), Some(1));
            assert_eq!(
                String::from_utf8(git(&bare_rgit, &["rev-parse", "refs/heads/main"])?.stdout)?
                    .trim(),
                main1
            );

            // 3) Invalid combinations exit non-zero cleanly.
            let bad = rgit_cmd(&bare_rgit)
                .args(["replay", "--advance", "main", "--contained", &range])
                .output()?;
            assert!(!bad.status.success());

            // 4) `--ref-action=update` atomically publishes both contained branches.
            let rgit_update = rgit_cmd(&bare_rgit)
                .args([
                    "replay",
                    "--onto",
                    "main",
                    "--contained",
                    "--ref-action=update",
                    &range,
                ])
                .output()?;
            assert!(rgit_update.status.success());
            assert!(rgit_update.stdout.is_empty());
            let new_topic =
                String::from_utf8(git(&bare_rgit, &["rev-parse", "refs/heads/topic"])?.stdout)?
                    .trim()
                    .to_owned();
            let new_mid =
                String::from_utf8(git(&bare_rgit, &["rev-parse", "refs/heads/mid"])?.stdout)?
                    .trim()
                    .to_owned();
            assert_ne!(new_topic, t2);
            assert_ne!(new_mid, t1);
            // Originally-empty commit was preserved in the replayed chain.
            let log_subjects = String::from_utf8(
                git(
                    &bare_rgit,
                    &["log", "--format=%s", &format!("{main1}..{new_topic}")],
                )?
                .stdout,
            )?;
            assert_eq!(log_subjects, "topic 2\nempty keep\ntopic 1\n");

            // 5) `--advance main --ref-action=update` advances main onto the replayed chain.
            let adv_out = rgit_cmd(&bare_rgit)
                .args([
                    "replay",
                    "--advance",
                    "main",
                    "--ref-action=update",
                    &format!("{main1}..topic"),
                ])
                .output()?;
            assert!(adv_out.status.success());
            let advanced_main =
                String::from_utf8(git(&bare_rgit, &["rev-parse", "refs/heads/main"])?.stdout)?
                    .trim()
                    .to_owned();
            assert_eq!(advanced_main, new_topic);

            git(&bare_rgit, &["fsck", "--strict", "--no-dangling"])?;
        }
    }
    Ok(())
}

// REQ-PARITY-821
#[test]
fn last_modified_matches_c_git_across_recursive_depth_trees_merges_and_ranges() -> Result {
    let dir = tempdir()?;
    let root = dir.path();
    assert!(init(root, "sha1", "files")?);

    let c1 = commit(
        root,
        &[
            ("a.txt", b"a1\n"),
            ("dir/b.txt", b"b1\n"),
            ("dir/sub/c.txt", b"c1\n"),
            ("space file.txt", b"sp\n"),
        ],
        "c1",
    )?;
    let c2 = commit(root, &[("dir/b.txt", b"b2\n")], "c2")?;

    // Side branch + clean merge.
    git(root, &["checkout", "-q", "-b", "side", &c1])?;
    let side_c = commit(root, &[("side.txt", b"side\n")], "side")?;
    git(root, &["checkout", "-q", "main"])?;
    git(
        root,
        &["merge", "--no-ff", "-q", "-m", "merge side", "side"],
    )?;

    // Quoted path: embedded double-quote on Unix; non-ASCII UTF-8 on Windows NTFS (forbids `"`).
    #[cfg(unix)]
    let quoted_path = "dir with \"quote\"/x.txt";
    #[cfg(not(unix))]
    let quoted_path = "dir with \u{00e9}/x.txt";
    let c_quote = commit(root, &[(quoted_path, b"q\n")], "quoted")?;

    let has_git_lm = git_supports(root, "last-modified");
    let cases: &[&[&str]] = &[
        &["last-modified"],
        &["last-modified", "-r"],
        &["last-modified", "-r", "-t"],
        &["last-modified", "--max-depth=0"],
        &["last-modified", "--max-depth=1"],
        &["last-modified", "-t", "--max-depth=1"],
        &["last-modified", "--", "dir"],
        &["last-modified", "--", "dir/"],
        &["last-modified", "-r", "--", "dir"],
        &["last-modified", &c1],
        &["last-modified", &format!("{c1}..HEAD")],
    ];

    for args in cases {
        let actual = rgit(root, args)?;
        assert!(
            actual.status.success(),
            "rgit {args:?} failed: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        if has_git_lm {
            let expected = git(root, args)?;
            assert_eq!(
                sorted_lines(&actual.stdout),
                sorted_lines(&expected.stdout),
                "last-modified mismatch for {args:?}"
            );
        }
    }

    // Verify `-z` NUL-delimited output has raw unquoted paths.
    let actual_z = rgit(root, &["last-modified", "-r", "-z"])?;
    assert!(actual_z.status.success());
    if has_git_lm {
        let expected_z = git(root, &["last-modified", "-r", "-z"])?;
        assert_eq!(
            sorted_nul_records(&actual_z.stdout),
            sorted_nul_records(&expected_z.stdout)
        );
    } else {
        let recs = sorted_nul_records(&actual_z.stdout);
        assert!(recs.contains(&format!("{c2}\tdir/b.txt").into_bytes()));
        assert!(recs.contains(&format!("{side_c}\tside.txt").into_bytes()));
        assert!(recs.contains(&format!("{c_quote}\t{quoted_path}").into_bytes()));
    }

    // Verify conflict-resolution merge attributes modified file to merge commit.
    git(root, &["checkout", "-q", "-b", "branch_a", &c1])?;
    commit(root, &[("a.txt", b"branch_a\n")], "a-side")?;
    git(root, &["checkout", "-q", "main"])?;
    commit(root, &[("a.txt", b"main-side\n")], "a-main")?;
    let _ = git_command(root)
        .args(["merge", "--no-commit", "branch_a"])
        .output()?;
    fs::write(root.join("a.txt"), b"resolved\n")?;
    git(root, &["add", "a.txt"])?;
    git(root, &["commit", "-q", "-m", "merge resolved"])?;
    let merge_oid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    let res = rgit(root, &["last-modified", "--", "a.txt"])?;
    assert!(res.status.success());
    assert_eq!(
        String::from_utf8(res.stdout)?,
        format!("{merge_oid}\ta.txt\n")
    );

    Ok(())
}

// REQ-PARITY-822
#[test]
fn annotate_matches_c_git_compat_and_blame_options() -> Result {
    let dir = tempdir()?;
    let root = dir.path();
    assert!(init(root, "sha1", "files")?);

    commit(
        root,
        &[("file.txt", b"alpha\nbeta\ngamma\ndelta\n")],
        "initial",
    )?;
    commit(
        root,
        &[("file.txt", b"alpha\n  beta  \ngamma-2\ndelta\n")],
        "edit",
    )?;
    commit(
        root,
        &[("file.txt", b"delta\nalpha\n  beta  \ngamma-2\n")],
        "move",
    )?;

    let cases: &[&[&str]] = &[
        &["annotate", "file.txt"],
        &["annotate", "-L", "2,3", "file.txt"],
        &["annotate", "-s", "file.txt"],
        &["annotate", "-w", "file.txt"],
        &["annotate", "-M", "file.txt"],
        &["annotate", "-C", "file.txt"],
        &["annotate", "--porcelain", "file.txt"],
        &["annotate", "--reverse", "HEAD~2..HEAD", "file.txt"],
        &["annotate", "-e", "file.txt"],
        &["annotate", "-l", "file.txt"],
        &["annotate", "-t", "file.txt"],
        &["annotate", "--abbrev=10", "file.txt"],
    ];

    for args in cases {
        let expected = git(root, args)?;
        let actual = rgit(root, args)?;
        assert!(
            actual.status.success(),
            "rgit {args:?} failed: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&actual.stdout),
            String::from_utf8_lossy(&expected.stdout),
            "annotate mismatch for {args:?}"
        );
    }

    // Also test `--contents <file>`.
    let external = root.join("override.txt");
    fs::write(&external, b"delta\nalpha\nexternal-line\n")?;
    let expected = git(
        root,
        &["annotate", "--contents", "override.txt", "file.txt"],
    )?;
    let actual = rgit(
        root,
        &["annotate", "--contents", "override.txt", "file.txt"],
    )?;
    assert!(actual.status.success());
    // Strip the current timestamp column on uncommitted lines if any, or compare porcelain commit lines.
    assert_eq!(
        actual.stdout.split(|&b| b == b'\n').count(),
        expected.stdout.split(|&b| b == b'\n').count()
    );
    assert!(
        String::from_utf8_lossy(&actual.stdout).contains("external-line"),
        "expected external-line in annotate --contents output"
    );

    Ok(())
}

// REQ-PARITY-823
#[test]
fn prune_packed_matches_c_git_and_preserves_unpacked_objects() -> Result {
    for hash in HASHES {
        let dir = tempdir()?;
        let root = dir.path();
        assert!(init(root, hash, "files")?);

        commit(root, &[("one.txt", b"one\n"), ("two.txt", b"two\n")], "c1")?;
        // Repack without -d so loose objects remain alongside the pack.
        git(root, &["repack", "-a", "-q"])?;

        // Dry-run matches C Git byte-for-byte.
        let expected_dry = git(root, &["prune-packed", "-n"])?;
        let actual_dry = rgit(root, &["prune-packed", "-n"])?;
        assert!(actual_dry.status.success());
        assert_eq!(
            String::from_utf8_lossy(&actual_dry.stdout),
            String::from_utf8_lossy(&expected_dry.stdout),
            "prune-packed -n mismatch for {hash}"
        );
        assert!(!actual_dry.stdout.is_empty());

        // Add an unpacked loose blob that must survive prune-packed.
        let unpacked_oid = String::from_utf8(
            piped(
                {
                    let mut c = git_command(root);
                    c.args(["hash-object", "-w", "--stdin"]);
                    c
                },
                b"stay-loose\n",
            )?
            .stdout,
        )?
        .trim()
        .to_owned();

        // extensions.preciousObjects must refuse destructive prune-packed.
        git(root, &["config", "extensions.preciousObjects", "true"])?;
        let refused = rgit(root, &["prune-packed", "-q"])?;
        assert!(!refused.status.success());
        git(root, &["config", "--unset", "extensions.preciousObjects"])?;

        // Real prune-packed removes all packed loose objects and cleans empty shards.
        let pruned = rgit(root, &["prune-packed", "-q"])?;
        assert!(
            pruned.status.success(),
            "prune-packed failed: {}",
            String::from_utf8_lossy(&pruned.stderr)
        );
        assert!(pruned.stdout.is_empty());

        // Second dry-run must report nothing left to prune.
        let after_dry = rgit(root, &["prune-packed", "-n"])?;
        assert!(after_dry.status.success());
        assert!(after_dry.stdout.is_empty());

        // Unpacked loose object survived and repo passes strict fsck.
        let cat = git(root, &["cat-file", "blob", &unpacked_oid])?;
        assert_eq!(cat.stdout, b"stay-loose\n");
        git(root, &["fsck", "--strict", "--no-dangling"])?;
    }
    Ok(())
}

// REQ-PARITY-824
#[test]
fn show_index_matches_c_git_inside_and_outside_repo_for_sha1_and_sha256() -> Result {
    let outside = tempdir()?;
    for hash in HASHES {
        let dir = tempdir()?;
        let root = dir.path();
        assert!(init(root, hash, "files")?);
        for i in 0..10 {
            commit(
                root,
                &[(&format!("f{i}.txt"), format!("payload-{i}\n").as_bytes())],
                &format!("c{i}"),
            )?;
        }
        git(root, &["repack", "-a", "-d", "-q"])?;

        let idx_path = fs::read_dir(root.join(".git/objects/pack"))?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "idx"))
            .ok_or("missing .idx")?;
        let idx_bytes = fs::read(&idx_path)?;

        // Inside repo (auto-detect object format).
        let expected_in = piped(
            {
                let mut c = git_command(root);
                c.arg("show-index");
                c
            },
            &idx_bytes,
        )?;
        assert!(expected_in.status.success());
        let actual_in = piped(
            {
                let mut c = rgit_cmd(root);
                c.arg("show-index");
                c
            },
            &idx_bytes,
        )?;
        assert!(
            actual_in.status.success(),
            "rgit show-index inside {hash} repo failed: {}",
            String::from_utf8_lossy(&actual_in.stderr)
        );
        assert_eq!(actual_in.stdout, expected_in.stdout);

        // Outside repo with explicit `--object-format`.
        let actual_out = piped(
            {
                let mut c = rgit_cmd(outside.path());
                c.args(["show-index", &format!("--object-format={hash}")]);
                c
            },
            &idx_bytes,
        )?;
        assert!(actual_out.status.success());
        assert_eq!(actual_out.stdout, expected_in.stdout);

        // Corrupted/truncated stream fails cleanly.
        let bad = piped(
            {
                let mut c = rgit_cmd(outside.path());
                c.args(["show-index", &format!("--object-format={hash}")]);
                c
            },
            &idx_bytes[..idx_bytes.len() / 2],
        )?;
        assert!(!bad.status.success());
    }
    Ok(())
}

// REQ-PARITY-825
#[test]
fn unpack_file_writes_unique_blob_and_matches_c_git() -> Result {
    for hash in HASHES {
        let dir = tempdir()?;
        let root = dir.path();
        assert!(init(root, hash, "files")?);
        commit(
            root,
            &[("sub/data.bin", b"\x00binary\x01payload\n")],
            "binary",
        )?;

        let blob_oid = String::from_utf8(git(root, &["rev-parse", "HEAD:sub/data.bin"])?.stdout)?
            .trim()
            .to_owned();

        // Run in `-C sub` and verify file is created inside `sub/`.
        let subdir = root.join("sub");
        let out1 = rgit(&subdir, &["unpack-file", &blob_oid])?;
        assert!(
            out1.status.success(),
            "unpack-file failed: {}",
            String::from_utf8_lossy(&out1.stderr)
        );
        let name1 = String::from_utf8(out1.stdout)?
            .trim_end_matches('\n')
            .to_owned();
        assert!(name1.starts_with(".merge_file_"), "got {name1:?}");
        assert_eq!(name1.len(), ".merge_file_".len() + 6);
        assert_eq!(fs::read(subdir.join(&name1))?, b"\x00binary\x01payload\n");

        // Second invocation produces a distinct file without clobbering the first.
        let out2 = rgit(&subdir, &["unpack-file", &blob_oid])?;
        assert!(out2.status.success());
        let name2 = String::from_utf8(out2.stdout)?
            .trim_end_matches('\n')
            .to_owned();
        assert_ne!(name1, name2);
        assert_eq!(fs::read(subdir.join(&name2))?, b"\x00binary\x01payload\n");

        // Non-blob object (commit) fails cleanly.
        let non_blob = rgit(root, &["unpack-file", "HEAD"])?;
        assert!(!non_blob.status.success());
    }
    Ok(())
}

// REQ-PARITY-826
#[test]
fn get_tar_commit_id_matches_c_git_for_sha1_sha256_and_absent() -> Result {
    let outside = tempdir()?;
    for hash in HASHES {
        let dir = tempdir()?;
        let root = dir.path();
        assert!(init(root, hash, "files")?);
        let head = commit(root, &[("README.md", b"hello\n")], "init")?;

        // Both C Git archive and rgit archive tar streams must yield the exact commit ID.
        let git_tar = git(root, &["archive", "--format=tar", "HEAD"])?.stdout;
        let rgit_tar = rgit(root, &["archive", "--format=tar", "HEAD"])?.stdout;

        for (label, tar) in [("git archive", &git_tar), ("rgit archive", &rgit_tar)] {
            let expected = piped(
                {
                    let mut c = git_command(outside.path());
                    c.arg("get-tar-commit-id");
                    c
                },
                tar,
            )?;
            assert!(expected.status.success());
            let actual = piped(
                {
                    let mut c = rgit_cmd(outside.path());
                    c.arg("get-tar-commit-id");
                    c
                },
                tar,
            )?;
            assert!(
                actual.status.success(),
                "rgit get-tar-commit-id ({hash}/{label}) failed: {}",
                String::from_utf8_lossy(&actual.stderr)
            );
            assert_eq!(actual.stdout, expected.stdout);
            assert_eq!(String::from_utf8(actual.stdout)?, format!("{head}\n"));
        }

        // Tree archive has no commit ID -> exit 1 with empty stdout.
        let tree_tar = git(root, &["archive", "--format=tar", "HEAD^{tree}"])?.stdout;
        let absent = piped(
            {
                let mut c = rgit_cmd(outside.path());
                c.arg("get-tar-commit-id");
                c
            },
            &tree_tar,
        )?;
        assert_eq!(absent.status.code(), Some(1));
        assert!(absent.stdout.is_empty());

        // Non-tar input -> exit 1.
        for garbage in [b"".as_slice(), b"not a tar".as_slice(), &[b'X'; 1024]] {
            let res = piped(
                {
                    let mut c = rgit_cmd(outside.path());
                    c.arg("get-tar-commit-id");
                    c
                },
                garbage,
            )?;
            assert_eq!(res.status.code(), Some(1));
            assert!(res.stdout.is_empty());
        }
    }
    Ok(())
}

// REQ-PARITY-827
#[test]
fn init_db_delegates_to_init_with_full_flag_parity() -> Result {
    let dir = tempdir()?;
    let root = dir.path();

    // 1) Normal worktree repo with custom initial branch, sha256, reftable.
    let target = root.join("repo-256-reftable");
    let out = rgit(
        root,
        &[
            "init-db",
            "-b",
            "trunk",
            "--object-format=sha256",
            "--ref-format=reftable",
            "repo-256-reftable",
        ],
    )?;
    assert!(
        out.status.success(),
        "rgit init-db failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("Initialized empty Git repository in ")
    );
    assert_eq!(
        String::from_utf8(git(&target, &["symbolic-ref", "HEAD"])?.stdout)?.trim(),
        "refs/heads/trunk"
    );
    assert_eq!(
        String::from_utf8(git(&target, &["rev-parse", "--show-object-format"])?.stdout)?.trim(),
        "sha256"
    );
    assert_eq!(
        String::from_utf8(git(&target, &["rev-parse", "--show-ref-format"])?.stdout)?.trim(),
        "reftable"
    );

    // Never reinitializes an existing repository (exit 128 unchanged).
    let reinit = rgit(&target, &["init-db", "-q"])?;
    assert_eq!(reinit.status.code(), Some(128));

    // 2) Quiet bare repository with `--shared=group`.
    let bare = root.join("bare.git");
    let bare_out = rgit(
        root,
        &["init-db", "-q", "--bare", "--shared=group", "bare.git"],
    )?;
    assert!(bare_out.status.success());
    assert!(bare_out.stdout.is_empty());
    assert_eq!(
        String::from_utf8(git(&bare, &["rev-parse", "--is-bare-repository"])?.stdout)?.trim(),
        "true"
    );
    git(&bare, &["fsck", "--strict"])?;

    Ok(())
}
