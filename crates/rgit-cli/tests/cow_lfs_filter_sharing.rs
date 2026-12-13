//! PWR-668. Compare physical sharing separately from recipient filter output.
use crate::{
    cow_reflink_worktree::{Probe, init, payload, rgit_command, unshare},
    support::{Result, git, git_command},
};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const FILE: &str = "big.bin";
const SIZE: usize = 128 * 1024;

fn checked(command: &mut Command) -> Result<Output> {
    let out = command.output()?;
    assert!(
        out.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn add(main: &Path, dest: &Path, skip: bool) -> Command {
    let mut command = rgit_command(main);
    command
        .env("GIT_LFS_SKIP_SMUDGE", if skip { "1" } else { "0" })
        .args(["worktree", "add", "--detach"])
        .arg(dest)
        .arg("HEAD");
    command
}

fn link(main: &Path, path: &Path) -> Result {
    checked(
        git_command(main)
            .env_remove("GIT_LFS_SKIP_SMUDGE")
            .args(["worktree", "add", "-q", "--detach"])
            .arg(path)
            .arg("HEAD"),
    )?;
    unshare(&path.join(FILE))?;
    Ok(())
}

fn driver(script: &str, action: &str, log: &Path) -> String {
    let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\"'\"'"));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/filter_support")
        .join(script);
    format!("python3 -I {} {action} {}", quote(&script), quote(log))
}

fn commit(main: &Path) -> Result {
    git(main, &["add", "."])?;
    git(main, &["commit", "-qm", "filtered bytes"])?;
    Ok(())
}

fn lfs(root: &Path, len: usize, real: bool) -> Result<PathBuf> {
    let main = root.join("main");
    init(&main, if real { "sha1" } else { "sha256" }, "files")?;
    let log = root.join("launches");
    let actions: &[&str] = if real {
        &["process"]
    } else {
        &["clean", "smudge"]
    };
    for action in actions {
        git(
            &main,
            &[
                "config",
                &format!("filter.lfs.{action}"),
                &driver("cow_lfs.py", action, &log),
            ],
        )?;
    }
    git(&main, &["config", "filter.lfs.required", "true"])?;
    fs::write(
        main.join(".gitattributes"),
        b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )?;
    fs::write(main.join(FILE), payload(6, len))?;
    fs::write(main.join("tool.sh"), payload(7, 8192))?;
    commit(&main)?;
    assert!(fs::read_to_string(&log)?.contains(if real { "process" } else { "clean" }));
    fs::remove_file(log)?;
    Ok(main)
}

fn pointer(main: &Path) -> Result<Vec<u8>> {
    let pointer = git(main, &["cat-file", "blob", "HEAD:big.bin"])?.stdout;
    assert!(pointer.starts_with(b"version https://git-lfs.github.com/spec/v1\noid sha256:"));
    Ok(pointer)
}

#[test]
fn recipient_filters_run_despite_different_donor_attributes_and_config() -> Result {
    for process in [false, true] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let probe = Probe::new(&root);
        let main = root.join("main");
        init(&main, "sha256", "reftable")?;
        let log = root.join("events");
        let path = "delay.bin";
        let data = [b"work:".as_slice(), &payload(5, SIZE)].concat();
        git(&main, &["config", "extensions.worktreeConfig", "true"])?;
        git(&main, &["config", "filter.fixture.required", "true"])?;
        for action in ["clean", "smudge"] {
            let cmd = driver("mock.py", action, &log);
            git(
                &main,
                &[
                    "config",
                    &format!("filter.fixture.{action}"),
                    &format!("{cmd} %f"),
                ],
            )?;
        }
        if process {
            git(
                &main,
                &[
                    "config",
                    "filter.fixture.process",
                    &driver("mock.py", "process", &log),
                ],
            )?;
        }
        fs::write(main.join(".gitattributes"), b"*.bin filter=fixture -text\n")?;
        fs::write(main.join(path), &data)?;
        commit(&main)?;
        assert!(
            git(&main, &["show", ":delay.bin"])?
                .stdout
                .starts_with(b"repo:")
        );
        assert!(fs::read_to_string(&log)?.contains("clean:delay.bin"));
        let donor = root.join("donor");
        checked(
            git_command(&main)
                .args(["worktree", "add", "--detach"])
                .arg(&donor)
                .arg("HEAD"),
        )?;
        assert_eq!(fs::read(donor.join(path))?, data);
        unshare(&donor.join(path))?;
        git(
            &donor,
            &["config", "--worktree", "filter.fixture.smudge", "false"],
        )?;
        fs::write(donor.join(".gitattributes"), b"*.bin -filter -text\n")?;
        fs::remove_file(&log)?;
        let dest = root.join("dest");
        checked(add(&main, &dest, false).arg("--reflink-source=donor"))?;
        let events = fs::read_to_string(log)?;
        assert_eq!(
            events.matches("smudge:delay.bin").count(),
            if process { 2 } else { 1 },
            "{events}"
        );
        if process {
            assert!(
                events.contains("smudge:delay.bin\nlist:1\nsmudge:delay.bin\nlist:0"),
                "{events}"
            );
        }
        assert_eq!(fs::read(dest.join(path))?, data);
        probe.assert_sharing(&donor.join(path), &dest.join(path), true);
    }
    Ok(())
}

fn check_lfs(real: bool) -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let probe = Probe::new(&root);
    let main = lfs(&root, SIZE, real)?;
    let pointer = pointer(&main)?;
    let hydrated = root.join("hydrated");
    let first = root.join("pointer");
    let second = root.join("pointer2");
    for (dest, skip) in [(&hydrated, false), (&first, true), (&second, true)] {
        let log = root.join("launches");
        checked(&mut add(&main, dest, skip))?;
        assert!(fs::read_to_string(&log)?.contains(if real { "process" } else { "smudge" }));
        fs::remove_file(log)?;
        let expected = if skip {
            pointer.clone()
        } else {
            payload(6, SIZE)
        };
        assert_eq!(fs::read(dest.join(FILE))?, expected);
        assert_eq!(pointer, git(dest, &["show", ":big.bin"])?.stdout);
    }
    probe.assert_sharing(&main.join(FILE), &hydrated.join(FILE), true);
    probe.assert_sharing(&first.join(FILE), &second.join(FILE), true);
    Ok(())
}

#[test]
fn local_lfs_shares_hydrated_and_skip_smudge_bytes() -> Result {
    check_lfs(false)
}

#[test]
fn real_lfs_shares_payloads_and_pointers_and_reshare_never_launches_it() -> Result {
    if !Command::new("git-lfs")
        .arg("version")
        .output()
        .is_ok_and(|out| out.status.success())
    {
        eprintln!("SKIP: git-lfs unavailable");
        return Ok(());
    }
    check_lfs(true)?;
    check_reshare(true)
}

#[test]
fn equal_length_pointer_rejects_payload_then_becomes_the_next_donor() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let probe = Probe::new(&root);
    // A canonical v1 pointer to a 128-byte payload is itself 128 bytes.
    let main = lfs(&root, 128, false)?;
    let pointer = pointer(&main)?;
    assert_eq!(pointer.len(), 128);
    assert_ne!(fs::read(main.join(FILE))?, pointer);
    let fallback = root.join("fallback");
    let retry = root.join("retry");
    for dest in [&fallback, &retry] {
        checked(&mut add(&main, dest, true))?;
        assert_eq!(fs::read(dest.join(FILE))?, pointer);
        probe.assert_sharing(&main.join(FILE), &dest.join(FILE), false);
    }
    probe.assert_sharing(&fallback.join(FILE), &retry.join(FILE), true);
    assert_eq!(fs::read(main.join(FILE))?, payload(6, 128));
    Ok(())
}

#[test]
fn required_smudge_failure_prevents_publication_despite_clean_donor() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let main = lfs(&root, SIZE, false)?;
    let dest = root.join("failed");
    fs::remove_file(root.join(pointer_oid(&pointer(&main)?)?))?;
    let out = add(&main, &dest, false).output()?;
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr)?;
    assert!(
        stderr.contains("required filter") && stderr.contains(FILE),
        "{stderr}"
    );
    assert!(fs::read_to_string(root.join("launches"))?.contains("smudge"));
    assert!(!dest.exists());
    assert!(!main.join(".git/worktrees/failed").exists());
    assert_eq!(fs::read(main.join(FILE))?, payload(6, SIZE));
    Ok(())
}

fn pointer_oid(bytes: &[u8]) -> Result<&str> {
    Ok(std::str::from_utf8(bytes)?
        .lines()
        .nth(1)
        .and_then(|line| line.strip_prefix("oid sha256:"))
        .ok_or("missing oid")?)
}

fn check_reshare(real: bool) -> Result {
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        eprintln!("SKIP: reshare unsupported on this platform");
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let probe = Probe::new(&root);
    let main = lfs(&root, SIZE, real)?;
    let linked = root.join("linked");
    link(&main, &linked)?;
    let path = linked.join(FILE);
    let source = main.join(FILE);
    probe.assert_sharing(&source, &path, false);
    git(&linked, &["update-index", "--refresh"])?;
    fs::write(linked.join(".gitattributes"), b"big.bin filter=lfs -text\n")?;
    let log = root.join("launches");
    assert!(fs::read_to_string(&log)?.contains(if real { "process" } else { "smudge" }));
    fs::remove_file(&log)?;
    let before = fs::metadata(&path)?;
    let dry = checked(rgit_command(&main).args(["worktree", "reshare", "-nv"]))?;
    assert!(
        String::from_utf8(dry.stdout)?.contains(&format!("would reshare {} from ", path.display()))
    );
    assert_eq!(fs::metadata(&path)?.ino(), before.ino());
    assert!(!log.exists());
    let live = rgit_command(&main)
        .args(["worktree", "reshare", "-v"])
        .output()?;
    assert!(!log.exists());
    if probe.cow {
        assert!(
            live.status.success(),
            "{}",
            String::from_utf8_lossy(&live.stderr)
        );
        assert_ne!(fs::metadata(&path)?.ino(), before.ino());
        probe.assert_sharing(&source, &path, true);
    } else {
        assert!(!live.status.success());
        assert!(String::from_utf8_lossy(&live.stderr).contains("copy-on-write"));
    }
    assert_eq!(fs::read(&path)?, payload(6, SIZE));
    assert_eq!(fs::metadata(&path)?.modified()?, before.modified()?);
    Ok(())
}

#[test]
fn reshare_verifies_hydrated_bytes_without_filter_launches() -> Result {
    check_reshare(false)
}

#[cfg(target_os = "macos")]
#[test]
fn apfs_mapped_payload_is_neither_reshared_nor_donated() -> Result {
    for phase in ["live", "final-unmap"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let probe = Probe::new(&root);
        if !probe.cow {
            eprintln!("SKIP: APFS mapping gate needs a cloning volume");
            return Ok(());
        }
        let main = lfs(&root, SIZE, false)?;
        let linked = root.join("linked");
        let dest = root.join("dest");
        link(&main, &linked)?;
        unshare(&linked.join("tool.sh"))?;
        git(&linked, &["update-index", "--refresh"])?;
        let log = root.join("launches");
        fs::remove_file(&log)?;
        let out = checked(
            Command::new("python3")
                .arg("-I")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/reshare_mmap.py"))
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg(&main)
                .arg(&linked)
                .arg(phase)
                .arg(&dest)
                .arg(&log)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", main.join("no-global-config"))
                .env_remove("GIT_LFS_SKIP_SMUDGE"),
        )?;
        let evidence = String::from_utf8(out.stdout)?;
        eprintln!("{evidence}");
        if evidence.starts_with("SKIP:") {
            return Ok(());
        }
        assert!(evidence.starts_with("PASS: APFS reshare"));
        assert_eq!(fs::read(dest.join(FILE))?, payload(6, SIZE));
        probe.assert_sharing(&linked.join(FILE), &dest.join(FILE), false);
        probe.assert_sharing(&main.join("tool.sh"), &linked.join("tool.sh"), true);
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn reshare_rejects_identical_dirty_payloads_and_skips_external_clean() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let main = lfs(&root, SIZE, false)?;
    let log = root.join("launches");
    let mock = root.join("events");
    for action in ["clean", "smudge"] {
        let cmd = driver("mock.py", action, &mock);
        git(
            &main,
            &[
                "config",
                &format!("filter.fixture.{action}"),
                &format!("{cmd} %f"),
            ],
        )?;
    }
    fs::write(
        main.join(".gitattributes"),
        b"*.bin filter=lfs -text\ncustom filter=fixture -text\ndoc text eol=crlf\n",
    )?;
    fs::write(main.join("custom"), b"work:local\n")?;
    fs::write(main.join("doc"), b"line one\r\nline two\r\n")?;
    commit(&main)?;
    let linked = root.join("linked");
    link(&main, &linked)?;
    assert!(fs::read_to_string(&mock)?.contains("smudge:custom"));
    fs::remove_file(&mock)?;
    fs::remove_file(&log)?;
    // Grouping by physical digest alone would now offer both dirty files.
    for tree in [&main, &linked] {
        fs::write(tree.join(FILE), payload(8, SIZE))?;
    }
    let dry = checked(rgit_command(&main).args(["worktree", "reshare", "-nv"]))?;
    let report = String::from_utf8(dry.stdout)?;
    for tree in [&main, &linked] {
        assert!(
            report.contains(&format!("skipped {}: modified", tree.join(FILE).display())),
            "{report}"
        );
    }
    assert!(
        report.contains(&format!(
            "would reshare {} from ",
            linked.join("doc").display()
        )),
        "{report}"
    );
    assert!(
        !report.contains(&format!(
            "would reshare {} from ",
            linked.join("custom").display()
        )),
        "{report}"
    );
    assert!(!log.exists() && !mock.exists());
    Ok(())
}
