//! PWR-637. Exercise the private clone path above its 2048-entry batch size.
use crate::{
    support::{Result, fixture, git, git_command},
    transport_local::file_url,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const DEEP: &str = "a/b/c/d/e/f";

// Populate C Git's index directly, so the host need not represent aliases
// and no donor exists for the generated leaves.
fn populate(root: &Path, names: impl Iterator<Item = String>) -> Result {
    fs::write(root.join("payload"), b"line\n")?;
    let oid = String::from_utf8(git(root, &["hash-object", "-w", "payload"])?.stdout)?;
    let mut update = git_command(root)
        .args([
            "-c",
            "core.ignorecase=false",
            "update-index",
            "--index-info",
        ])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = update.stdin.take().ok_or("index input")?;
    for name in names {
        writeln!(input, "100644 {}\t{name}", oid.trim())?;
    }
    drop(input);
    assert!(update.wait()?.success());
    git(root, &["commit", "-qm", "deep tree"])?;
    git(root, &["repack", "-adq"])?;
    Ok(())
}

fn siblings() -> impl Iterator<Item = String> {
    (0..2100).map(|n| format!("{DEEP}/{n:04}.txt"))
}

fn clone_command(root: &Path) -> Result<Command> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .args(["clone", "--depth=1", &file_url(root)?, "copy"]);
    Ok(command)
}

#[test]
fn clone_command_encodes_windows_drive_paths() -> Result {
    let command = clone_command(Path::new(r"C:\Users\Test User\repo"))?;
    assert!(
        command
            .get_args()
            .any(|arg| arg == "file:///C:/Users/Test%20User/repo")
    );
    Ok(())
}

fn checked_clone(root: &Path) -> Result<PathBuf> {
    let output = clone_command(root)?.output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let copy = root.join("copy");
    assert_eq!(
        git(&copy, &["write-tree"])?.stdout,
        git(root, &["rev-parse", "HEAD^{tree}"])?.stdout
    );
    git(&copy, &["diff", "--exit-code"])?;
    git(&copy, &["fsck", "--strict"])?;
    Ok(copy)
}

#[test]
fn deep_checkout_matches_git_across_batches() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        fs::create_dir_all(root.join(DEEP))?;
        fs::write(
            root.join("a/.gitattributes"),
            b"*.txt text eol=crlf\n*.lf text eol=lf\n",
        )?;
        git(root, &["add", "a"])?;
        populate(root, siblings().chain([format!("{DEEP}/last.lf")]))?;
        let copy = checked_clone(root)?;
        git(root, &["clone", "-q", ".", "reference"])?;
        for name in ["0000.txt", "2099.txt", "last.lf"] {
            let path = Path::new(DEEP).join(name);
            let bytes = fs::read(copy.join(&path))?;
            assert_eq!(bytes, fs::read(root.join("reference").join(path))?);
            assert_eq!(
                bytes,
                if name.ends_with(".lf") {
                    b"line\n".as_slice()
                } else {
                    b"line\r\n"
                }
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn executable_symlink_and_donor_isolation() -> Result {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = fixture("sha1")?;
    let root = dir.path();
    fs::write(root.join("tool"), b"executable\n")?;
    fs::set_permissions(root.join("tool"), fs::Permissions::from_mode(0o755))?;
    symlink("tool", root.join("link"))?;
    git(root, &["add", "link", "tool"])?;
    populate(root, siblings())?;
    let copy = checked_clone(root)?;
    assert_eq!(fs::read_link(copy.join("link"))?, Path::new("tool"));
    assert_ne!(
        fs::metadata(copy.join("tool"))?.permissions().mode() & 0o111,
        0
    );
    assert_eq!(
        fs::metadata(copy.join(DEEP).join("0000.txt"))?
            .permissions()
            .mode()
            & 0o111,
        0
    );
    fs::write(copy.join("tool"), b"new\n")?;
    assert_eq!(fs::read(root.join("tool"))?, b"executable\n");
    Ok(())
}

#[test]
fn folded_leaf_and_directory_conflicts() -> Result {
    for second in ["case", "case/child"] {
        let dir = fixture("sha1")?;
        let root = dir.path();
        populate(
            root,
            siblings().chain(["Case".to_owned(), second.to_owned()]),
        )?;
        if root.join("FILE.TXT").exists() || cfg!(windows) {
            let out = clone_command(root)?.output()?;
            assert!(!out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("obstruction"),
                "{out:?}"
            );
            assert!(!root.join("copy").exists());
        } else {
            let copy = checked_clone(root)?;
            for name in ["Case", second] {
                assert_eq!(fs::read(copy.join(name))?, b"line\n");
            }
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
fn staging(root: &Path) -> Result<Option<PathBuf>> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(".rgit-clone-")
        {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_batch_discards_staging_and_retries() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    populate(root, siblings())?;
    let out = clone_command(root)?
        .env("RGIT_FAILPOINT", "clone.after-checkout-batch:error")
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "unexpected success: {stderr}");
    assert!(
        stderr.contains("clone.after-checkout-batch"),
        "unexpected stderr: {stderr}"
    );
    assert!(!root.join("copy").exists());
    assert!(staging(root)?.is_none());
    checked_clone(root)?;
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
#[test]
fn rejects_raced_parent_and_existing_leaf() -> Result {
    use crate::lifecycle_support::crash::Paused;
    use std::os::unix::fs::symlink;
    let dir = fixture("sha1")?;
    let root = dir.path();
    populate(root, siblings())?;
    let outside = tempfile::tempdir()?;
    let sentinel = outside.path().join("sentinel");
    fs::write(&sentinel, b"outside")?;
    enum Swap {
        ParentLink,
        ParentDirectory,
        LeafLink,
    }
    for swap in [Swap::ParentLink, Swap::ParentDirectory, Swap::LeafLink] {
        let paused = Paused::spawn(&mut clone_command(root)?, "checkout.after-leaf")?;
        let stage = staging(root)?.ok_or("missing private clone")?;
        let held = stage.join(DEEP);
        assert_eq!(fs::read(held.join("0000.txt"))?, b"line\n");
        if matches!(swap, Swap::ParentLink | Swap::ParentDirectory) {
            fs::rename(&held, stage.join("saved"))?;
        }
        match swap {
            Swap::ParentLink => symlink(outside.path(), &held)?,
            Swap::ParentDirectory => fs::create_dir(&held)?,
            Swap::LeafLink => symlink(&sentinel, held.join("0001.txt"))?,
        }
        let out = paused.release()?;
        assert!(!out.status.success(), "{out:?}");
        assert!(!root.join("copy").exists());
        assert_eq!(fs::read_dir(outside.path())?.count(), 1);
        assert_eq!(fs::read(&sentinel)?, b"outside");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn deep_and_wide_checkout_under_descriptor_limit() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    let deep = format!("{}leaf", "d/".repeat(96));
    populate(
        root,
        (0..2112)
            .map(|n| format!("wide/{:03}/file-{n}", n / 16))
            .chain([deep.clone()]),
    )?;
    let clone = clone_command(root)?;
    // Limit only the child. Other tests share this process.
    let out = Command::new("sh")
        .args(["-c", r#"ulimit -n 80 && exec "$@""#, "clone"])
        .arg(clone.get_program())
        .args(clone.get_args())
        .envs(clone.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .current_dir(root)
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(root.join("copy").join(deep))?, b"line\n");
    git(&root.join("copy"), &["diff", "--exit-code"])?;
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn directory_checks_do_not_scale_with_siblings() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    populate(root, siblings())?;
    let out = clone_command(root)?
        .env("RGIT_TEST_COUNT_IO", "1")
        .output()?;
    let stderr = std::str::from_utf8(&out.stderr)?;
    assert!(out.status.success(), "unexpected stderr: {stderr}");
    let stats = stderr
        .lines()
        .filter(|line| *line == "rgit-test-io lstat 1")
        .count();
    assert!(
        (1..1000).contains(&stats),
        "{stats} anchored stats for two sibling batches"
    );
    Ok(())
}

#[test]
#[ignore = "manual release benchmark on a private 20,000-file tree"]
fn shallow_clone_benchmark() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    populate(
        root,
        (0..20_000).map(|n| format!("manifests/a/vendor/pkg-{:04}/1/0/{n}.yaml", n / 40)),
    )?;
    let start = std::time::Instant::now();
    let out = clone_command(root)?.output()?;
    assert!(out.status.success(), "{out:?}");
    eprintln!(
        "20,000 manifests, depth-one file clone: {:?}",
        start.elapsed()
    );
    git(&root.join("copy"), &["diff", "--exit-code"])?;
    Ok(())
}
