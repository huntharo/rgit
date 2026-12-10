//! Black-box parity against public Git commands and independently implemented filters.

#[allow(dead_code)]
mod support;
#[path = "support/tar.rs"]
mod tar;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use support::{Result, git, git_command};
use tar::tar_member;

const ATTRIBUTES: &[u8] = b"*.bin filter=fixture diff=lfs merge=lfs -text\n";
const MOCK: &str = include_str!("filter_support/mock.py");

fn cli(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.arg("-C").arg(root);
    fixture_env(&mut command, root);
    command
}

fn fixture_env(command: &mut Command, root: &Path) {
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
}

fn checked(command: &mut Command) -> Result<Output> {
    let output = command.output()?;
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    checked(cli(root).args(args))
}

fn initialize(root: &Path, hash: &str, refs: &str) -> Result {
    fs::create_dir(root)?;
    git(
        root,
        &[
            "init",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ],
    )?;
    Ok(())
}

fn interpreter() -> Option<PathBuf> {
    for program in ["python3", "python"] {
        if let Ok(output) = Command::new(program)
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            && output.status.success()
            && let Ok(path) = std::str::from_utf8(&output.stdout)
        {
            return Some(PathBuf::from(path.trim()));
        }
    }
    eprintln!("SKIP filter subprocess fixture: Python 3 is unavailable");
    None
}

fn quote(path: &Path) -> String {
    let path = path.to_string_lossy();
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    format!("'{}'", path.replace('\'', "'\\''"))
}

fn fixture(
    root: &Path,
    interpreter: &Path,
    hash: &str,
    refs: &str,
    process: bool,
) -> Result<PathBuf> {
    initialize(root, hash, refs)?;
    let script = root.join("mock.py");
    fs::write(&script, MOCK)?;
    let log = root.join("packets.log");
    fs::write(root.join(".git/info/exclude"), b"/mock.py\n/packets.log\n")?;
    let command = format!("{} {}", quote(interpreter), quote(&script));
    if process {
        git(
            root,
            &[
                "config",
                "filter.fixture.process",
                &format!("{command} process {}", quote(&log)),
            ],
        )?;
        for direction in ["clean", "smudge"] {
            git(
                root,
                &[
                    "config",
                    &format!("filter.fixture.{direction}"),
                    "missing-one-shot-program",
                ],
            )?;
        }
    } else {
        for direction in ["clean", "smudge"] {
            git(
                root,
                &[
                    "config",
                    &format!("filter.fixture.{direction}"),
                    &format!("{command} {direction} {} %f", quote(&log)),
                ],
            )?;
        }
    }
    git(root, &["config", "filter.fixture.required", "true"])?;
    fs::write(root.join(".gitattributes"), ATTRIBUTES)?;
    Ok(log)
}

#[test]
fn mock_filters_match_git_across_hashes_and_ref_backends() -> Result {
    let Some(python) = interpreter() else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let base = dunce::canonicalize(temp.path())?;
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for process in [false, true] {
                let reference = base.join(format!("git-{hash}-{refs}-{process}"));
                let root = base.join(format!("rgit-{hash}-{refs}-{process}"));
                let log = fixture(&root, &python, hash, refs, process)?;
                fixture(&reference, &python, hash, refs, process)?;
                let special = if cfg!(windows) {
                    "space name' &.bin"
                } else {
                    "space name' ;$(false)=.bin"
                };
                let files = [
                    ("delay1.bin", b"one\n".as_slice()),
                    ("delay2.bin", b"two\0\n"),
                    (special, b"three\n"),
                ];
                for (file, bytes) in files {
                    let data = [b"work:", bytes].concat();
                    fs::write(root.join(file), &data)?;
                    fs::write(reference.join(file), &data)?;
                }
                run(&root, &["add", "."])?;
                git(&reference, &["add", "."])?;
                if process {
                    let trace = fs::read_to_string(&log)?;
                    assert_eq!(trace.matches("start:\n").count(), 1, "{trace}");
                    assert_eq!(trace.matches("eof:\n").count(), 1, "{trace}");
                } else {
                    assert!(fs::read_to_string(&log)?.contains(&format!("clean:{special}\n")));
                }
                run(&root, &["commit", "-qm", "initial"])?;
                git(&reference, &["commit", "-qm", "initial"])?;
                assert_eq!(
                    git(&root, &["rev-parse", "HEAD^{tree}"])?.stdout,
                    git(&reference, &["rev-parse", "HEAD^{tree}"])?.stdout
                );

                fs::write(&log, b"")?;
                for (file, _) in files {
                    fs::remove_file(root.join(file))?;
                    fs::remove_file(reference.join(file))?;
                }
                run(&root, &["checkout", "--", "."])?;
                git(&reference, &["checkout", "--", "."])?;
                for (file, bytes) in files {
                    assert_eq!(fs::read(root.join(file))?, fs::read(reference.join(file))?);
                    assert_eq!(fs::read(root.join(file))?, [b"work:", bytes].concat());
                }
                if process {
                    let trace = fs::read_to_string(&log)?;
                    assert_eq!(trace.matches("start:\n").count(), 1, "{trace}");
                    assert_eq!(trace.matches("eof:\n").count(), 1, "{trace}");
                    assert!(trace.contains("list:2\n"), "{trace}");
                    assert!(trace.contains("list:0\n"), "{trace}");
                }
                assert!(run(&root, &["status", "--porcelain"])?.stdout.is_empty());
                assert!(run(&root, &["diff", "--name-only"])?.stdout.is_empty());
                let data = [b"work:".as_slice(), &vec![b'x'; 150_000]].concat();
                fs::write(root.join("delay1.bin"), &data)?;
                fs::write(reference.join("delay1.bin"), &data)?;
                run(&root, &["commit", "-qam", "changed"])?;
                git(&reference, &["commit", "-qam", "changed"])?;
                assert_eq!(
                    git(&root, &["rev-parse", "HEAD^{tree}"])?.stdout,
                    git(&reference, &["rev-parse", "HEAD^{tree}"])?.stdout
                );
                assert!(run(&root, &["status", "--porcelain"])?.stdout.is_empty());
                if refs == "files" {
                    run(&root, &["reset", "--hard", "HEAD^"])?;
                } else {
                    run(&root, &["checkout", "--detach", "HEAD^"])?;
                }
                assert_eq!(fs::read(root.join("delay1.bin"))?, b"work:one\n");
                fs::remove_file(root.join("delay2.bin"))?;
                run(&root, &["restore", "delay2.bin"])?;
                assert_eq!(fs::read(root.join("delay2.bin"))?, b"work:two\0\n");
                let actual = run(&root, &["archive", "--format=tar", "HEAD", "delay1.bin"])?;
                let expected = git(
                    &reference,
                    &["archive", "--format=tar", "HEAD^", "delay1.bin"],
                )?;
                assert!(actual.stdout.windows(9).any(|data| data == b"work:one\n"));
                assert!(expected.stdout.windows(9).any(|data| data == b"work:one\n"));
                git(&root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn process_failures_preserve_data_or_refuse_before_index_publication() -> Result {
    let Some(python) = interpreter() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    for (failed, starts, converted) in [
        ("abort.bin", 1, false),
        ("broken.bin", 2, true),
        ("error.bin", 1, true),
        ("oversize.bin", 2, true),
        ("trailer.bin", 1, true),
    ] {
        let root = tmp.path().join(failed);
        let log = fixture(&root, &python, "sha1", "files", true)?;
        fs::write(root.join(failed), b"work:before\n")?;
        fs::write(root.join("z.bin"), b"work:after\n")?;
        let failure = cli(&root).args(["add", "."]).output()?;
        assert_eq!(failure.status.code(), Some(128), "{failure:?}");
        assert!(String::from_utf8_lossy(&failure.stderr).contains("required filter"));
        assert!(!root.join(".git/index").exists());
        assert!(!root.join(".git/index.lock").exists());
        fs::write(&log, b"")?;
        git(&root, &["config", "filter.fixture.required", "false"])?;
        run(&root, &["add", "."])?;
        assert_eq!(
            git(&root, &["show", &format!(":{failed}")])?.stdout,
            b"work:before\n"
        );
        let expected = if converted {
            b"repo:after\n"
        } else {
            b"work:after\n"
        };
        assert_eq!(git(&root, &["show", ":z.bin"])?.stdout, expected);
        assert_eq!(fs::read_to_string(log)?.matches("start:\n").count(), starts);
    }
    Ok(())
}

#[test]
fn protected_safe_directory_is_required_for_filter_execution_from_a_pointer() -> Result {
    let Some(python) = interpreter() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let base = dunce::canonicalize(tmp.path())?;
    let root = base.join("worktree");
    let log = fixture(&root, &python, "sha1", "files", true)?;
    let separate = base.join("gitdir");
    git(&root, &["config", "safe.directory", "*"])?;
    fs::rename(root.join(".git"), &separate)?;
    fs::write(
        root.join(".git"),
        format!("gitdir: {}\n", separate.display()),
    )?;
    fs::write(root.join("f.bin"), b"work:content\n")?;
    let output = cli(&root).args(["add", "f.bin"]).output()?;
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("untrusted repository"));
    assert!(!log.exists());
    assert!(!separate.join("index").exists());
    let safe = format!("safe.directory={}", root.display());
    run(&root, &["-c", &safe, "add", "f.bin"])?;
    assert_eq!(
        checked(git_command(&root).args(["-c", &safe, "show", ":f.bin"]))?.stdout,
        b"repo:content\n"
    );
    Ok(())
}

#[test]
fn real_git_lfs_uses_pointer_objects_and_restores_cached_content() -> Result {
    if !Command::new("git-lfs")
        .arg("version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("SKIP real Git LFS fixture: git-lfs is unavailable");
        return Ok(());
    }
    let tmp = tempfile::tempdir()?;
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let root = tmp.path().join(format!("{hash}-{refs}"));
            initialize(&root, hash, refs)?;
            for (key, value) in [
                ("filter.lfs.process", "git-lfs filter-process"),
                ("filter.lfs.clean", "git-lfs clean -- %f"),
                ("filter.lfs.smudge", "git-lfs smudge -- %f"),
                ("filter.lfs.required", "true"),
            ] {
                git(&root, &["config", key, value])?;
            }
            fs::write(
                root.join(".gitattributes"),
                b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
            )?;
            let content = b"\0git lfs fixture\n".repeat(320);
            fs::write(root.join("large.bin"), &content)?;
            run(&root, &["add", "."])?;
            let pointer = git(&root, &["show", ":large.bin"])?.stdout;
            assert!(
                pointer.starts_with(b"version https://git-lfs.github.com/spec/v1\noid sha256:")
            );
            assert!(pointer.ends_with(format!("\nsize {}\n", content.len()).as_bytes()));
            run(&root, &["commit", "-qm", "keep LFS pointer"])?;
            fs::remove_file(root.join("large.bin"))?;
            run(&root, &["checkout", "--", "large.bin"])?;
            assert_eq!(fs::read(root.join("large.bin"))?, content);
            assert!(run(&root, &["status", "--porcelain"])?.stdout.is_empty());
            assert!(run(&root, &["diff", "--name-only"])?.stdout.is_empty());
            fs::remove_file(root.join("large.bin"))?;
            git(&root, &["checkout", "--", "large.bin"])?;
            assert_eq!(fs::read(root.join("large.bin"))?, content);
        }
    }
    Ok(())
}

#[test]
fn switch_merge_and_rebase_keep_filtered_worktrees_clean() -> Result {
    let Some(python) = interpreter() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let root = tmp.path().join(format!("{hash}-{refs}"));
            fixture(&root, &python, hash, refs, true)?;
            fs::write(root.join("base.bin"), b"work:root\n")?;
            run(&root, &["add", "."])?;
            run(&root, &["commit", "-qm", "base"])?;
            git(&root, &["branch", "topic"])?;
            run(&root, &["switch", "topic"])?;
            fs::write(root.join("topic.bin"), b"work:topic\n")?;
            run(&root, &["add", "topic.bin"])?;
            run(&root, &["commit", "-qm", "topic"])?;
            run(&root, &["switch", "main"])?;
            assert!(!root.join("topic.bin").exists());
            fs::write(root.join("base.bin"), b"work:main\n")?;
            run(&root, &["commit", "-qam", "main"])?;
            run(&root, &["switch", "topic"])?;
            assert_eq!(fs::read(root.join("base.bin"))?, b"work:root\n");
            run(&root, &["rebase", "main"])?;
            assert_eq!(fs::read(root.join("base.bin"))?, b"work:main\n");
            assert_eq!(fs::read(root.join("topic.bin"))?, b"work:topic\n");
            run(&root, &["switch", "main"])?;
            run(&root, &["merge", "topic"])?;
            assert_eq!(fs::read(root.join("topic.bin"))?, b"work:topic\n");
            assert_eq!(
                git(&root, &["show", "HEAD:topic.bin"])?.stdout,
                b"repo:topic\n"
            );
            assert!(run(&root, &["status", "--porcelain"])?.stdout.is_empty());
            git(&root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn filtered_checkout_recovery_publishes_the_exact_smudged_image() -> Result {
    let Some(python) = interpreter() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for cut in ["checkout.journal-published", "checkout.after-leaf"] {
                let root = tmp.path().join(format!("{hash}-{refs}-{cut}"));
                let log = fixture(&root, &python, hash, refs, true)?;
                fs::write(root.join("delay1.bin"), b"work:old\n")?;
                fs::write(root.join("delay2.bin"), b"work:second old\n")?;
                run(&root, &["add", "."])?;
                run(&root, &["commit", "-qm", "old"])?;
                git(&root, &["branch", "topic"])?;
                run(&root, &["switch", "topic"])?;
                fs::write(root.join("delay1.bin"), b"work:new\n")?;
                fs::write(root.join("delay2.bin"), b"work:second new\n")?;
                run(&root, &["commit", "-qam", "new"])?;
                run(&root, &["switch", "main"])?;
                let config = git(&root, &["config", "filter.fixture.process"])?.stdout;
                let before = git(&root, &["rev-parse", "HEAD"])?.stdout;
                fs::write(root.join(".git/foreign.lock"), b"foreign")?;
                let crashed = cli(&root)
                    .env("RGIT_FAILPOINT", cut)
                    .args(["checkout", "topic"])
                    .output()?;
                assert!(!crashed.status.success(), "{crashed:?}");
                assert_eq!(git(&root, &["rev-parse", "HEAD"])?.stdout, before);
                assert!(root.join(".git/checkout-projection.rgit").exists());

                // Remove only known fixture-owned stale locks after the child has stopped.
                for relative in [
                    "checkout-operation.rgit.lock",
                    "worktrees.rgit.lock",
                    "index.lock",
                    "packed-refs.lock",
                    "HEAD.lock",
                    "refs/heads/main.lock",
                    "refs/heads/topic.lock",
                    "reftable/tables.list.lock",
                ] {
                    let path = root.join(".git").join(relative);
                    if path.exists() {
                        fs::remove_file(path)?;
                    }
                }
                fs::write(&log, b"")?;
                git(
                    &root,
                    &[
                        "config",
                        "filter.fixture.process",
                        "missing-recovery-filter",
                    ],
                )?;
                run(&root, &["checkout", "topic"])?;
                assert!(fs::read(&log)?.is_empty());
                assert!(!root.join(".git/checkout-projection.rgit").exists());
                assert_eq!(fs::read(root.join("delay1.bin"))?, b"work:new\n");
                assert_eq!(fs::read(root.join("delay2.bin"))?, b"work:second new\n");
                assert_eq!(fs::read(root.join(".git/foreign.lock"))?, b"foreign");
                git(
                    &root,
                    &[
                        "config",
                        "filter.fixture.process",
                        std::str::from_utf8(&config)?.trim_end(),
                    ],
                )?;
                assert!(run(&root, &["status", "--porcelain"])?.stdout.is_empty());
                assert_eq!(
                    git(&root, &["symbolic-ref", "HEAD"])?.stdout,
                    b"refs/heads/topic\n"
                );
                git(&root, &["fsck", "--strict"])?;
                let objects = git(
                    &root,
                    &[
                        "cat-file",
                        "--batch-all-objects",
                        "--batch-check=%(objectname)",
                    ],
                )?
                .stdout;
                for raw in [
                    b"work:old\n".as_slice(),
                    b"work:new\n",
                    b"work:second old\n",
                    b"work:second new\n",
                ] {
                    let file = tmp.path().join("raw-image");
                    fs::write(&file, raw)?;
                    let id = checked(
                        git_command(&root)
                            .args(["hash-object", "--no-filters", "--"])
                            .arg(file),
                    )?
                    .stdout;
                    let id = id.strip_suffix(b"\n").ok_or("missing C Git hash output")?;
                    assert!(!objects.split(|&b| b == b'\n').any(|line| line == id));
                }
            }
        }
    }
    Ok(())
}

#[test]
fn native_apfs_live_and_final_unmap_filter_gates() -> Result {
    #[cfg(not(target_os = "macos"))]
    eprintln!("SKIP native APFS filter gates require macOS");
    #[cfg(target_os = "macos")]
    {
        let Some(python) = interpreter() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/lifecycle_support/apfs_write_gate.py");
        for hash in ["sha1", "sha256"] {
            for refs in ["files", "reftable"] {
                for phase in ["live", "final-unmap"] {
                    let root = tmp.path().join(format!("{hash}-{refs}-{phase}"));
                    fixture(&root, &python, hash, refs, true)?;
                    fs::write(
                        root.join(".gitattributes"),
                        b"mapped filter=fixture -text\n",
                    )?;
                    fs::write(root.join("mapped"), b"work:original\n")?;
                    run(&root, &["add", "."])?;
                    run(&root, &["commit", "-qm", "original"])?;
                    git(&root, &["branch", "topic"])?;
                    run(&root, &["switch", "topic"])?;
                    fs::write(root.join("mapped"), b"work:topic\n")?;
                    run(&root, &["commit", "-qam", "topic"])?;
                    run(&root, &["switch", "main"])?;
                    let mut command = Command::new(&python);
                    fixture_env(&mut command, &root);
                    command.arg(&helper).arg(&root).arg(phase);
                    for args in [
                        &["diff", "--quiet"][..],
                        &["switch", "topic"],
                        &["add", "mapped"],
                        &["commit", "-qm", "mapped write"],
                    ] {
                        command
                            .arg("::command::")
                            .arg(env!("CARGO_BIN_EXE_rgit"))
                            .arg("-C")
                            .arg(&root)
                            .args(args);
                    }
                    let output = checked(&mut command)?;
                    let transcript = std::str::from_utf8(&output.stdout)?;
                    if transcript.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                        eprintln!("{transcript}");
                        continue;
                    }
                    assert!(transcript.contains("STATUS PASS APFS"), "{transcript}");
                    let codes = transcript
                        .lines()
                        .filter_map(|line| line.strip_prefix("RESULT "))
                        .filter_map(|line| line.split_once(' ').map(|(code, _)| code))
                        .collect::<Vec<_>>();
                    assert_eq!(codes, ["1", "128", "0", "0"], "{transcript}");
                    let mapped: Vec<_> = b"work:original\n".iter().map(|byte| byte ^ 1).collect();
                    assert_eq!(git(&root, &["show", "HEAD:mapped"])?.stdout, mapped);
                    assert_eq!(fs::read(root.join("mapped"))?, mapped);
                    git(&root, &["fsck", "--strict"])?;
                }
            }
        }
    }
    Ok(())
}

#[test]
fn checkout_and_archive_resolve_tree_attribute_macros_and_nested_overrides() -> Result {
    let Some(python) = interpreter() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("repo");
    fixture(&root, &python, "sha1", "files", true)?;
    fs::write(
        root.join(".gitattributes"),
        b"[attr]pack filter=fixture -text\n",
    )?;
    fs::create_dir(root.join("dir"))?;
    fs::write(
        root.join("dir/.gitattributes"),
        b"*.bin pack\nraw.bin -filter\n",
    )?;
    fs::write(root.join("dir/delay.bin"), b"work:filtered\n")?;
    fs::write(root.join("dir/raw.bin"), b"repo:raw\n")?;
    run(&root, &["add", "."])?;
    run(&root, &["commit", "-qm", "attribute macro"])?;
    assert_eq!(
        git(&root, &["show", "HEAD:dir/delay.bin"])?.stdout,
        b"repo:filtered\n"
    );
    fs::remove_file(root.join(".gitattributes"))?;
    fs::remove_file(root.join("dir/.gitattributes"))?;
    fs::remove_file(root.join("dir/delay.bin"))?;
    fs::remove_file(root.join("dir/raw.bin"))?;
    let archive = run(&root, &["archive", "HEAD", "dir"])?;
    for content in [b"work:filtered\n".as_slice(), b"repo:raw\n"] {
        assert!(
            archive
                .stdout
                .windows(content.len())
                .any(|bytes| bytes == content)
        );
    }
    run(&root, &["checkout", "HEAD", "--", "dir"])?;
    assert_eq!(fs::read(root.join("dir/delay.bin"))?, b"work:filtered\n");
    assert_eq!(fs::read(root.join("dir/raw.bin"))?, b"repo:raw\n");
    Ok(())
}

#[test]
fn explicit_empty_process_takes_precedence_over_single_shot_clean() -> Result {
    let Some(python) = interpreter() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("repo");
    let log = fixture(&root, &python, "sha1", "files", false)?;
    fs::write(root.join("a.bin"), b"work:input\n")?;
    git(&root, &["config", "filter.fixture.process", ""])?;
    let args = ["add", "a.bin"];
    for result in [
        cli(&root).args(args).output()?,
        git_command(&root).args(args).output()?,
    ] {
        assert_eq!(result.status.code(), Some(128), "{result:?}");
    }
    assert!(!log.exists());
    assert!(!root.join(".git/index").exists());
    git(&root, &["config", "filter.fixture.required", "false"])?;
    run(&root, &args)?;
    assert_eq!(git(&root, &["show", ":a.bin"])?.stdout, b"work:input\n");
    assert!(!log.exists());
    Ok(())
}

#[test]
fn filters_compose_with_crlf_and_utf16_and_replay_private_images() -> Result {
    let Some(python) = interpreter() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let probe = tmp.path().join("encoding-probe");
    initialize(&probe, "sha1", "files")?;
    fs::write(
        probe.join(".gitattributes"),
        b"file working-tree-encoding=UTF-16LE-BOM\n",
    )?;
    fs::write(probe.join("file"), b"\xff\xfex\0")?;
    let output = git_command(&probe).args(["add", "file"]).output()?;
    let bom = output.status.success();
    if !bom {
        let why = String::from_utf8_lossy(&output.stderr);
        assert!(why.contains("failed to encode"), "{why}");
        eprintln!(
            "SKIP C Git UTF-16LE-BOM alias: {why}Testing UTF-16LE with the same filter and EOL pipeline."
        );
    }

    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for process in [false, true] {
                let root = tmp.path().join(format!("rgit-{hash}-{refs}-{process}"));
                let reference = tmp.path().join(format!("git-{hash}-{refs}-{process}"));
                let reference_log = fixture(&reference, &python, hash, refs, process)?;
                let log = fixture(&root, &python, hash, refs, process)?;
                compare_composed_conversion(
                    &root,
                    &reference,
                    [&log, &reference_log],
                    bom,
                    process,
                )?;
            }
        }
    }
    Ok(())
}

fn assert_filter_input(log: &Path, direction: &str, path: &str, input: &[u8]) -> Result {
    use std::fmt::Write;

    let mut line = format!("input-{direction}:{path} ");
    for byte in input {
        write!(line, "{byte:02x}")?;
    }
    let events = fs::read_to_string(log)?;
    assert!(
        events.lines().any(|event| event == line),
        "{line}\n{events}"
    );
    Ok(())
}

fn compare_composed_conversion(
    root: &Path,
    reference: &Path,
    [log, reference_log]: [&Path; 2],
    bom: bool,
    process: bool,
) -> Result {
    let (wide, encoding) = if bom {
        ("delay-encoded.bin", "UTF-16LE-BOM")
    } else {
        ("delay-encoded-le.bin", "UTF-16LE")
    };
    let narrow = "plain-eol.bin";
    let paths = [narrow, wide];
    let data = |path, text: &str| {
        if path == wide {
            let mut bytes = if bom {
                b"\xff\xfe".to_vec()
            } else {
                Vec::new()
            };
            bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            bytes
        } else {
            text.as_bytes().to_vec()
        }
    };
    let attrs = format!(
        "{wide} filter=fixture text eol=crlf working-tree-encoding={encoding}\n{narrow} filter=fixture eol=crlf\n"
    );
    let old = "work:old λ\r\nlast\n";
    let old_checkout = "work:old λ\r\nlast\r\n";
    let new = "work:replacement λλ\r\nlast\n";
    let new_checkout = "work:replacement λλ\r\nlast\r\n";
    let compare = |args: &[&str]| -> Result<Vec<u8>> {
        let expected = git(reference, args)?.stdout;
        let actual = run(root, args)?.stdout;
        assert_eq!(actual, expected, "{args:?}");
        Ok(actual)
    };
    for directory in [root, reference] {
        fs::write(directory.join(".gitattributes"), &attrs)?;
        for path in paths {
            fs::write(directory.join(path), data(path, old))?;
        }
    }
    compare(&["add", "."])?;
    for path in paths {
        let blob = format!(":{path}");
        let actual = git(root, &["cat-file", "-p", &blob])?.stdout;
        assert_eq!(actual, git(reference, &["cat-file", "-p", &blob])?.stdout);
        assert_eq!(actual, "repo:old λ\nlast\n".as_bytes());
        for trace in [log, reference_log] {
            assert_filter_input(trace, "clean", path, &data(path, old))?;
        }
    }
    for directory in [root, reference] {
        git(directory, &["commit", "-qm", "initial"])?;
        for path in paths {
            fs::remove_file(directory.join(path))?;
        }
    }
    compare(&["checkout", "--", narrow, wide])?;
    for path in paths {
        let actual = fs::read(root.join(path))?;
        assert_eq!(actual, fs::read(reference.join(path))?);
        assert_eq!(actual, data(path, old_checkout));
        for trace in [log, reference_log] {
            assert_filter_input(trace, "smudge", path, &data(path, "repo:old λ\r\nlast\r\n"))?;
        }
    }
    assert!(compare(&["status", "--porcelain"])?.is_empty());

    for directory in [root, reference] {
        for path in paths {
            fs::write(directory.join(path), data(path, new))?;
        }
    }
    let status = compare(&["status", "--porcelain"])?;
    assert_eq!(status, format!(" M {wide}\n M {narrow}\n").as_bytes());
    let patch = compare(&["diff", "--full-index", "--", narrow, wide])?;
    assert!(String::from_utf8_lossy(&patch).contains("+repo:replacement λλ"));
    for path in paths {
        for trace in [log, reference_log] {
            assert_filter_input(trace, "clean", path, &data(path, new))?;
        }
    }

    for directory in [root, reference] {
        git(directory, &["switch", "-qc", "topic"])?;
    }
    compare(&["add", "--", narrow, wide])?;
    for directory in [root, reference] {
        git(directory, &["commit", "-qm", "replacement"])?;
    }
    let args = ["archive", "--format=tar", "HEAD", narrow, wide];
    let expected = git(reference, &args)?.stdout;
    let actual = run(root, &args)?.stdout;
    for path in paths {
        assert_eq!(
            tar_member(&actual, path.as_bytes())?,
            tar_member(&expected, path.as_bytes())?
        );
        assert_eq!(
            tar_member(&actual, path.as_bytes())?,
            data(path, new_checkout)
        );
    }

    run(root, &["switch", "main"])?;
    git(reference, &["switch", "-q", "main"])?;
    for path in paths {
        assert_eq!(fs::read(root.join(path))?, fs::read(reference.join(path))?);
        assert_eq!(fs::read(root.join(path))?, data(path, old_checkout));
    }
    assert!(compare(&["status", "--porcelain"])?.is_empty());

    fs::write(root.join(".git/composed.patch"), patch)?;
    let args = ["apply", "--index", ".git/composed.patch"];
    if cfg!(debug_assertions) {
        let stopped = cli(root)
            .env("RGIT_FAILPOINT", "apply.journal-published:error")
            .args(args)
            .output()?;
        assert!(!stopped.status.success(), "{stopped:?}");
        assert!(root.join(".git/rgit-apply").exists(), "{stopped:?}");
        for path in paths {
            assert_eq!(fs::read(root.join(path))?, data(path, old_checkout));
        }
        let calls = fs::read(log)?;
        let setting = if process {
            "filter.fixture.process"
        } else {
            "filter.fixture.smudge"
        };
        git(root, &["config", setting, "missing-recovery-filter"])?;
        run(root, &["apply"])?;
        assert_eq!(fs::read(log)?, calls);
        assert!(!root.join(".git/rgit-apply").exists());
    } else {
        run(root, &args)?;
    }
    for path in paths {
        assert_eq!(fs::read(root.join(path))?, data(path, new_checkout));
        let staged = format!(":{path}");
        assert_eq!(
            git(root, &["cat-file", "-p", &staged])?.stdout,
            "repo:replacement λλ\nlast\n".as_bytes()
        );
        let raw = String::from_utf8(git(root, &["hash-object", "--no-filters", path])?.stdout)?;
        assert!(
            !git_command(root)
                .args(["cat-file", "-e", raw.trim()])
                .output()?
                .status
                .success()
        );
    }
    Ok(())
}
