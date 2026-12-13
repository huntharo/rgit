//! Verified copy-on-write checkout and `worktree reshare` (PWR-579,
//! decision 0011).
//!
//! C Git is the independent oracle for checked-out bytes, conversions and
//! cleanliness. Physical extent sharing is observed independently of rgit:
//! on macOS through `fcntl(F_LOG2PHYS_EXT)` (via Python), on Linux through
//! `filefrag`. When the test volume cannot clone, or no extent probe is
//! available, the sharing assertions are skipped with a SKIP note and every
//! content, isolation and fallback assertion still runs.

use crate::support::{Result, git, git_command};

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha256", "files"),
    ("sha1", "reftable"),
    ("sha256", "reftable"),
];

pub(super) fn rgit_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("RGIT_FAILPOINT")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
    command
}

fn rgit(root: &Path, args: &[&str]) -> Result<Output> {
    let output = rgit_command(root).args(args).output()?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn rgit_failing(root: &Path, args: &[&str]) -> Result<Output> {
    let output = rgit_command(root).args(args).output()?;
    assert!(
        !output.status.success(),
        "rgit {args:?} unexpectedly succeeded"
    );
    Ok(output)
}

fn rgit_failpoint(root: &Path, point: &str, args: &[&str]) -> Result<Output> {
    Ok(rgit_command(root)
        .env("RGIT_FAILPOINT", point)
        .args(args)
        .output()?)
}

/// Deterministic incompressible payload.
pub(super) fn payload(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

/// Whether this temporary volume can clone, judged by the system `cp`.
fn cow_volume(dir: &Path) -> bool {
    let source = dir.join(".probe-source");
    let target = dir.join(".probe-target");
    if fs::write(&source, payload(99, 8192)).is_err() {
        return false;
    }
    let flag = if cfg!(target_os = "macos") {
        "-c"
    } else {
        "--reflink=always"
    };
    let cloned = Command::new("cp")
        .arg(flag)
        .arg(&source)
        .arg(&target)
        .output()
        .is_ok_and(|output| output.status.success());
    let _ = fs::remove_file(&source);
    let _ = fs::remove_file(&target);
    cloned
}

/// Physical blocks of a dense test file, observed outside rgit.
fn physical(path: &Path) -> Option<Vec<u64>> {
    if cfg!(target_os = "macos") {
        // F_LOG2PHYS_EXT = 65; struct log2phys is packed(4). fsync first so
        // delayed allocation has assigned real extents.
        const SCRIPT: &str = r#"import fcntl,os,struct,sys
fd=os.open(sys.argv[1],os.O_RDONLY)
os.fsync(fd)
for offset in range(0, os.fstat(fd).st_size, 4096):
    out=fcntl.fcntl(fd,65,struct.pack('=Iqq',0,4096,offset))
    print(struct.unpack('=Iqq',out)[2])
"#;
        let output = Command::new("python3")
            .args(["-I", "-c", SCRIPT])
            .arg(path)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        std::str::from_utf8(&output.stdout)
            .ok()?
            .lines()
            .map(|line| line.parse().ok())
            .collect()
    } else {
        let output = Command::new("filefrag")
            .args(["-s", "-v"])
            .arg(path)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        // "   0:        0..      15:     123456..    123471:     16: ..."
        let text = String::from_utf8(output.stdout).ok()?;
        let mut blocks = Vec::new();
        for line in text.lines() {
            let mut fields = line.split(':');
            if fields.next()?.trim().parse::<usize>().is_err() {
                continue;
            }
            let physical = fields.nth(1)?;
            let start: u64 = physical.split("..").next()?.trim().parse().ok()?;
            let count: u64 = fields.next()?.trim().parse().ok()?;
            blocks.extend(start..start.checked_add(count)?);
        }
        (!blocks.is_empty()).then_some(blocks)
    }
}

/// Compare all corresponding blocks, including the tail of the file.
fn shares(a: &Path, b: &Path) -> Option<bool> {
    Some(physical(a)? == physical(b)?)
}

pub(super) struct Probe {
    pub(super) cow: bool,
    extents: bool,
}

impl Probe {
    pub(super) fn new(dir: &Path) -> Self {
        let cow = cow_volume(dir);
        let sample = dir.join(".probe-extent");
        let extents =
            cow && fs::write(&sample, payload(7, 65536)).is_ok() && physical(&sample).is_some();
        let _ = fs::remove_file(&sample);
        if !cow {
            eprintln!(
                "SKIP: {} cannot clone; asserting fallback only",
                dir.display()
            );
        } else if !extents {
            eprintln!("SKIP: no physical extent probe; asserting content only");
        }
        Self { cow, extents }
    }

    /// Assert that `a` and `b` share extents exactly when `expected` and the
    /// volume clones.
    #[track_caller]
    pub(super) fn assert_sharing(&self, a: &Path, b: &Path, expected: bool) {
        if !self.extents {
            return;
        }
        assert_eq!(
            shares(a, b),
            Some(expected && self.cow),
            "{} vs {}",
            a.display(),
            b.display()
        );
    }
}

pub(super) fn init(root: &Path, hash: &str, refs: &str) -> Result {
    fs::create_dir_all(root)?;
    git(
        root,
        &[
            "init",
            "-q",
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

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", message])?;
    Ok(())
}

fn write_executable(path: &Path, bytes: &[u8]) -> Result {
    fs::write(path, bytes)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// The bytes C Git stores for `rev:path`.
fn blob(root: &Path, spec: &str) -> Result<Vec<u8>> {
    Ok(git(root, &["cat-file", "blob", spec])?.stdout)
}

pub(super) fn clean(root: &Path) -> Result {
    let status = git(root, &["status", "--porcelain", "--untracked-files=no"])?;
    assert!(
        status.stdout.is_empty(),
        "{} not clean: {}",
        root.display(),
        String::from_utf8_lossy(&status.stdout)
    );
    Ok(())
}

/// A repository with large regular, nested and executable files on `main`
/// and changed content on `feature`.
fn repository(root: &Path, hash: &str, refs: &str) -> Result<PathBuf> {
    let main = root.join("main");
    init(&main, hash, refs)?;
    fs::create_dir_all(main.join("lib/deep"))?;
    fs::write(main.join("big.bin"), payload(1, 256 * 1024))?;
    fs::write(main.join("lib/deep/nested.bin"), payload(2, 96 * 1024))?;
    write_executable(
        &main.join("tool.sh"),
        &[b"#!/bin/sh\n".as_slice(), &payload(3, 70000)].concat(),
    )?;
    fs::write(main.join("small.txt"), b"small\n")?;
    commit(&main, "main")?;
    git(&main, &["checkout", "-q", "-b", "feature"])?;
    fs::write(main.join("lib/deep/nested.bin"), payload(4, 96 * 1024))?;
    fs::write(main.join("feature.bin"), payload(5, 128 * 1024))?;
    commit(&main, "feature")?;
    git(&main, &["checkout", "-q", "main"])?;
    Ok(main)
}

#[test]
fn checkout_paths_clone_verified_donors_across_the_parity_matrix() -> Result {
    for (hash, refs) in MATRIX {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let probe = Probe::new(&root);
        let main = repository(&root, hash, refs)?;
        let linked = root.join("linked");

        // worktree add clones from the main worktree.
        rgit(
            &main,
            &["worktree", "add", linked.to_str().ok_or("path")?, "feature"],
        )?;
        for path in ["big.bin", "tool.sh", "small.txt"] {
            assert_eq!(
                fs::read(linked.join(path))?,
                blob(&main, &format!("feature:{path}"))?
            );
        }
        assert_eq!(
            fs::read(linked.join("lib/deep/nested.bin"))?,
            blob(&main, "feature:lib/deep/nested.bin")?
        );
        assert_eq!(fs::metadata(linked.join("tool.sh"))?.mode() & 0o111, 0o111);
        assert_eq!(fs::metadata(linked.join("big.bin"))?.mode() & 0o111, 0);
        probe.assert_sharing(&main.join("big.bin"), &linked.join("big.bin"), true);
        probe.assert_sharing(&main.join("tool.sh"), &linked.join("tool.sh"), true);
        // Different blobs never share.
        probe.assert_sharing(
            &main.join("lib/deep/nested.bin"),
            &linked.join("lib/deep/nested.bin"),
            false,
        );
        clean(&linked)?;
        if probe.cow {
            assert!(main.join(".git/rgit-cow-ledger").exists(), "{hash}/{refs}");
        }

        // Writing the clone never writes the donor.
        let original = fs::read(main.join("big.bin"))?;
        fs::write(linked.join("big.bin"), payload(77, 256 * 1024))?;
        assert_eq!(fs::read(main.join("big.bin"))?, original);
        git(&linked, &["checkout", "--", "big.bin"])?;

        // switch in the main worktree takes feature files from the linked one.
        git(&main, &["branch", "topic", "feature"])?;
        rgit(&main, &["switch", "topic"])?;
        assert_eq!(
            fs::read(main.join("feature.bin"))?,
            blob(&main, "topic:feature.bin")?
        );
        probe.assert_sharing(&main.join("feature.bin"), &linked.join("feature.bin"), true);
        probe.assert_sharing(
            &main.join("lib/deep/nested.bin"),
            &linked.join("lib/deep/nested.bin"),
            true,
        );
        clean(&main)?;

        // checkout back, then reset --hard forward again.
        rgit(&main, &["checkout", "main"])?;
        assert!(!main.join("feature.bin").exists());
        assert_eq!(
            fs::read(main.join("lib/deep/nested.bin"))?,
            blob(&main, "main:lib/deep/nested.bin")?
        );
        rgit(&main, &["reset", "--hard", "topic"])?;
        assert_eq!(
            fs::read(main.join("feature.bin"))?,
            blob(&main, "topic:feature.bin")?
        );
        probe.assert_sharing(&main.join("feature.bin"), &linked.join("feature.bin"), true);
        clean(&main)?;
        clean(&linked)?;
        git(&main, &["fsck", "--no-progress"])?;
    }
    Ok(())
}

#[test]
fn local_clone_checkout_clones_from_the_origin_worktree() -> Result {
    for (hash, refs) in MATRIX {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let probe = Probe::new(&root);
        let main = repository(&root, hash, refs)?;
        let clone = root.join("clone");
        rgit(
            &root,
            &[
                "clone",
                &format!("--ref-format={refs}"),
                main.to_str().ok_or("path")?,
                clone.to_str().ok_or("path")?,
            ],
        )?;
        for path in ["big.bin", "tool.sh", "lib/deep/nested.bin"] {
            assert_eq!(
                fs::read(clone.join(path))?,
                fs::read(main.join(path))?,
                "{path}"
            );
            probe.assert_sharing(&main.join(path), &clone.join(path), true);
        }
        assert_eq!(fs::metadata(clone.join("tool.sh"))?.mode() & 0o111, 0o111);
        clean(&clone)?;
        let before = fs::read(main.join("tool.sh"))?;
        fs::write(clone.join("tool.sh"), b"changed\n")?;
        assert_eq!(fs::read(main.join("tool.sh"))?, before);
    }
    Ok(())
}

#[test]
fn never_mode_and_unsupported_volumes_fall_back_to_ordinary_writes() -> Result {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let probe = Probe::new(&root);
    let main = repository(&root, "sha1", "files")?;

    git(&main, &["config", "rgit.cowCheckout", "never"])?;
    let never = root.join("never");
    rgit(
        &main,
        &["worktree", "add", never.to_str().ok_or("path")?, "feature"],
    )?;
    assert_eq!(
        fs::read(never.join("big.bin"))?,
        fs::read(main.join("big.bin"))?
    );
    probe.assert_sharing(&main.join("big.bin"), &never.join("big.bin"), false);
    assert!(!main.join(".git/rgit-cow-ledger").exists());

    // A volume that refuses cloning (simulated) still gets exact bytes.
    git(&main, &["config", "rgit.cowCheckout", "auto"])?;
    let refused = root.join("refused");
    let output = rgit_failpoint(
        &main,
        "cow.before-clone:error",
        &[
            "worktree",
            "add",
            "--detach",
            refused.to_str().ok_or("path")?,
            "feature",
        ],
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(refused.join("big.bin"))?,
        fs::read(main.join("big.bin"))?
    );
    probe.assert_sharing(&main.join("big.bin"), &refused.join("big.bin"), false);
    clean(&refused)?;

    // `always` refuses before the first write when the volume cannot clone.
    git(&main, &["config", "rgit.cowCheckout", "always"])?;
    let strict = root.join("strict");
    let before = git(&main, &["worktree", "list", "--porcelain"])?.stdout;
    let output = rgit_failpoint(
        &main,
        "cow.before-clone:error",
        &[
            "worktree",
            "add",
            "--detach",
            strict.to_str().ok_or("path")?,
            "feature",
        ],
    )?;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("copy-on-write"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!strict.exists());
    assert_eq!(
        git(&main, &["worktree", "list", "--porcelain"])?.stdout,
        before
    );
    let leftovers: Vec<_> = fs::read_dir(&root)?
        .chain(fs::read_dir(&main)?)
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".rgit"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    if probe.cow {
        // With a cloning volume, `always` works and shares.
        rgit(
            &main,
            &[
                "worktree",
                "add",
                "--detach",
                strict.to_str().ok_or("path")?,
                "feature",
            ],
        )?;
        probe.assert_sharing(&main.join("big.bin"), &strict.join("big.bin"), true);
    }

    git(&main, &["config", "rgit.cowCheckout", "sometimes"])?;
    let output = rgit_failing(&main, &["reset", "--hard", "HEAD"])?;
    assert!(String::from_utf8_lossy(&output.stderr).contains("rgit.cowCheckout"));
    Ok(())
}

#[test]
fn converted_files_share_only_with_matching_attributes_and_bytes() -> Result {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let probe = Probe::new(&root);
    let main = root.join("main");
    init(&main, "sha1", "files")?;
    fs::write(main.join("base.txt"), b"base\n")?;
    commit(&main, "base")?;
    git(&main, &["tag", "base"])?;
    fs::write(
        main.join(".gitattributes"),
        b"*.crlf text eol=crlf\n*.id ident\n*.up filter=upper\n",
    )?;
    git(&main, &["config", "filter.upper.smudge", "tr a-z A-Z"])?;
    git(&main, &["config", "filter.upper.clean", "tr A-Z a-z"])?;
    let text: Vec<u8> = (0..4000)
        .flat_map(|n| format!("line {n} of text\n").into_bytes())
        .collect();
    fs::write(main.join("doc.crlf"), &text)?;
    fs::write(
        main.join("stamp.id"),
        [b"$Id$\n".as_slice(), &text].concat(),
    )?;
    fs::write(main.join("shout.up"), &text)?;
    commit(&main, "converted")?;
    git(&main, &["tag", "conv"])?;
    // C Git materializes the converted bytes in the donor: the oracle.
    let linked = root.join("linked");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().ok_or("path")?,
            "main",
        ],
    )?;
    let paths = ["doc.crlf", "stamp.id", "shout.up"];
    let oracle: Vec<Vec<u8>> = paths
        .iter()
        .map(|path| Ok(fs::read(linked.join(path))?))
        .collect::<Result<_>>()?;
    assert!(oracle[0].windows(2).any(|pair| pair == b"\r\n"));
    assert!(oracle[1].starts_with(b"$Id: "));
    assert!(oracle[2].starts_with(b"LINE 0"));

    // The main worktree leaves and re-enters the converted commit.
    rgit(&main, &["reset", "--hard", "base"])?;
    rgit(&main, &["reset", "--hard", "conv"])?;
    for (path, bytes) in paths.iter().zip(&oracle) {
        assert_eq!(&fs::read(main.join(path))?, bytes, "{path}");
        probe.assert_sharing(&linked.join(path), &main.join(path), true);
    }
    clean(&main)?;

    // A donor whose attribute file differs from the target's is never used,
    // even when its bytes happen to match.
    rgit(&main, &["reset", "--hard", "base"])?;
    fs::write(
        linked.join(".gitattributes"),
        b"*.crlf -text\n*.id ident\n*.up filter=upper\n",
    )?;
    rgit(&main, &["reset", "--hard", "conv"])?;
    assert_eq!(fs::read(main.join("doc.crlf"))?, oracle[0]);
    probe.assert_sharing(&linked.join("doc.crlf"), &main.join("doc.crlf"), false);
    git(&linked, &["checkout", "--", ".gitattributes"])?;

    // A dirty donor of the same length fails the byte proof and is not used.
    rgit(&main, &["reset", "--hard", "base"])?;
    let mut dirty = oracle[1].clone();
    let last = dirty.len() - 2;
    dirty[last] ^= 0x20;
    fs::write(linked.join("stamp.id"), &dirty)?;
    rgit(&main, &["reset", "--hard", "conv"])?;
    assert_eq!(fs::read(main.join("stamp.id"))?, oracle[1]);
    probe.assert_sharing(&linked.join("stamp.id"), &main.join("stamp.id"), false);
    assert_eq!(fs::read(linked.join("stamp.id"))?, dirty);
    clean(&main)?;
    Ok(())
}

fn wait_for(path: &Path) -> Result {
    let start = Instant::now();
    while !path.exists() {
        if start.elapsed() > Duration::from_secs(60) {
            return Err(format!("timed out waiting for {}", path.display()).into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
fn a_donor_modified_mid_clone_never_reaches_the_checkout() -> Result {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let probe = Probe::new(&root);
    let main = repository(&root, "sha256", "files")?;
    let expected = fs::read(main.join("big.bin"))?;
    let ready = root.join("ready");
    let release = root.join("release");
    let linked = root.join("linked");
    let mut child = rgit_command(&main)
        .env("RGIT_FAILPOINT", "cow.before-clone:pause")
        .env("RGIT_FAILPOINT_READY", &ready)
        .env("RGIT_FAILPOINT_RELEASE", &release)
        .args([
            "worktree",
            "add",
            "--detach",
            linked.to_str().ok_or("path")?,
            "main",
        ])
        .spawn()?;
    wait_for(&ready)?;
    // The donor is open; change it in place with the same length.
    let mut tampered = expected.clone();
    tampered[1000] ^= 0xff;
    fs::OpenOptions::new()
        .write(true)
        .open(main.join("big.bin"))
        .and_then(|mut file| std::io::Write::write_all(&mut file, &tampered))?;
    fs::write(&release, b"")?;
    assert!(child.wait()?.success());
    let checked_out = fs::read(linked.join("big.bin"))?;
    // Paths after the first may legitimately clone; the paused one must be
    // the blob, never the tampered donor.
    assert_eq!(checked_out, expected);
    probe.assert_sharing(&main.join("big.bin"), &linked.join("big.bin"), false);
    clean(&linked)?;
    Ok(())
}

fn inode(path: &Path) -> Result<u64> {
    Ok(fs::symlink_metadata(path)?.ino())
}

fn reshare_lines(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Rewrite a file with the same bytes and permissions into fresh extents.
/// (A Git build may itself reflink identical blobs on checkout.)
pub(super) fn unshare(path: &Path) -> Result {
    let bytes = fs::read(path)?;
    let permissions = fs::metadata(path)?.permissions();
    fs::remove_file(path)?;
    fs::write(path, bytes)?;
    fs::set_permissions(path, permissions)?;
    Ok(())
}

/// Main and linked worktrees whose identical files do not share extents.
fn duplicated(root: &Path, hash: &str, refs: &str) -> Result<(PathBuf, PathBuf)> {
    let main = repository(root, hash, refs)?;
    git(&main, &["branch", "twin", "main"])?;
    let linked = root.join("linked");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            linked.to_str().ok_or("path")?,
            "twin",
        ],
    )?;
    for path in ["big.bin", "tool.sh", "small.txt", "lib/deep/nested.bin"] {
        unshare(&linked.join(path))?;
    }
    clean(&linked)?;
    Ok((main, linked))
}

#[test]
fn reshare_dry_run_reports_then_live_run_shares_and_protects_files() -> Result {
    for (hash, refs) in MATRIX {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let probe = Probe::new(&root);
        let (main, linked) = duplicated(&root, hash, refs)?;
        // Dirty, untracked and hard-linked files are never touched.
        fs::write(linked.join("lib/deep/nested.bin"), payload(55, 96 * 1024))?;
        fs::write(main.join("untracked.bin"), payload(1, 256 * 1024))?;
        fs::write(linked.join("untracked.bin"), payload(1, 256 * 1024))?;
        fs::hard_link(linked.join("small.txt"), root.join("outside-link"))?;
        fs::set_permissions(linked.join("big.bin"), fs::Permissions::from_mode(0o600))?;
        let protected = [
            (
                linked.join("lib/deep/nested.bin"),
                inode(&linked.join("lib/deep/nested.bin"))?,
            ),
            (
                linked.join("untracked.bin"),
                inode(&linked.join("untracked.bin"))?,
            ),
            (linked.join("small.txt"), inode(&linked.join("small.txt"))?),
        ];
        let big_inode = inode(&linked.join("big.bin"))?;
        let big_mtime = fs::metadata(linked.join("big.bin"))?.modified()?;

        let dry = rgit(&main, &["worktree", "reshare", "--dry-run", "--verbose"])?;
        let text = reshare_lines(&dry);
        // big.bin and tool.sh are clean duplicates; nested.bin is dirty and
        // small.txt is hard-linked.
        assert!(text.contains("would reshare 2 files, "), "{text}");
        assert!(text.contains("hard-linked"), "{text}");
        assert!(!text.contains("untracked.bin"), "{text}");
        assert_eq!(inode(&linked.join("big.bin"))?, big_inode);
        probe.assert_sharing(&main.join("big.bin"), &linked.join("big.bin"), false);

        let live = rgit_command(&main)
            .args(["worktree", "reshare", "--verbose"])
            .output()?;
        if !probe.cow {
            assert!(!live.status.success(), "{}", reshare_lines(&live));
            assert!(String::from_utf8_lossy(&live.stderr).contains("copy-on-write"));
            assert_eq!(inode(&linked.join("big.bin"))?, big_inode);
            continue;
        }
        assert!(
            live.status.success(),
            "{}",
            String::from_utf8_lossy(&live.stderr)
        );
        let text = reshare_lines(&live);
        let expected = 256 * 1024 + 70000 + 10;
        assert!(
            text.contains(&format!("reshared 2 files, {expected} bytes")),
            "{text}"
        );
        assert_ne!(inode(&linked.join("big.bin"))?, big_inode);
        probe.assert_sharing(&main.join("big.bin"), &linked.join("big.bin"), true);
        probe.assert_sharing(&main.join("tool.sh"), &linked.join("tool.sh"), true);
        // The replacement keeps the target's permissions and mtime.
        let meta = fs::metadata(linked.join("big.bin"))?;
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(meta.modified()?, big_mtime);
        assert_eq!(fs::metadata(linked.join("tool.sh"))?.mode() & 0o111, 0o111);
        for (path, before) in &protected {
            assert_eq!(inode(path)?, *before, "{}", path.display());
        }
        assert_eq!(
            fs::read(linked.join("big.bin"))?,
            blob(&main, "main:big.bin")?
        );
        clean(&main)?;
        let status = git(&linked, &["status", "--porcelain", "--untracked-files=no"])?;
        assert_eq!(status.stdout, b" M lib/deep/nested.bin\n");

        // Already shared: nothing more to do.
        let again = rgit(&main, &["worktree", "reshare", "--dry-run"])?;
        assert!(reshare_lines(&again).contains("would reshare 0 files, 0 bytes"));

        // Isolation after resharing.
        let donor = fs::read(main.join("big.bin"))?;
        fs::write(linked.join("big.bin"), payload(66, 256 * 1024))?;
        assert_eq!(fs::read(main.join("big.bin"))?, donor);
        let after = rgit(&main, &["worktree", "reshare", "--dry-run"])?;
        assert!(
            reshare_lines(&after).contains("would reshare 0 files, "),
            "{}",
            reshare_lines(&after)
        );
        fs::write(linked.join("big.bin"), blob(&main, "main:big.bin")?)?;
        let after = rgit(&main, &["worktree", "reshare", "--dry-run"])?;
        assert!(
            reshare_lines(&after).contains("would reshare 1 file, "),
            "{}",
            reshare_lines(&after)
        );
    }
    Ok(())
}

fn private_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    Ok(fs::read_dir(dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".rgit-reshare-"))
        })
        .collect())
}

#[test]
fn reshare_crashes_never_lose_bytes_and_recover_on_the_next_run() -> Result {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let probe = Probe::new(&root);
    if !probe.cow {
        return Ok(());
    }
    let (main, linked) = duplicated(&root, "sha1", "files")?;
    let expected = fs::read(linked.join("big.bin"))?;
    for point in [
        "worktree.reshare.before-clone",
        "worktree.reshare.before-exchange",
        "worktree.reshare.after-exchange",
        "worktree.reshare.before-ledger",
    ] {
        let crashed = rgit_failpoint(&main, point, &["worktree", "reshare"])?;
        assert!(!crashed.status.success(), "{point}");
        // Every tracked file still holds its bytes.
        assert_eq!(fs::read(linked.join("big.bin"))?, expected, "{point}");
        assert_eq!(fs::read(main.join("big.bin"))?, expected, "{point}");
        clean(&linked)?;
        // The crashed writer's ledger lock stays; only the operator removes it.
        let lock = main.join(".git/rgit-cow-ledger.lock");
        assert!(lock.exists(), "{point}");
        let blocked = rgit_failing(&main, &["worktree", "reshare"])?;
        assert!(!blocked.stderr.is_empty());
        fs::remove_file(&lock)?;
        let recovered = rgit(&main, &["worktree", "reshare", "--verbose"])?;
        assert!(
            private_entries(&linked)?.is_empty(),
            "{point}: {}",
            reshare_lines(&recovered)
        );
        assert_eq!(fs::read(linked.join("big.bin"))?, expected);
        probe.assert_sharing(&main.join("big.bin"), &linked.join("big.bin"), true);
        // Break the sharing again for the next failpoint.
        unshare(&linked.join("big.bin"))?;
        clean(&linked)?;
    }

    // An injected error leaves at most a provably redundant private entry.
    let failed = rgit_failpoint(
        &main,
        "worktree.reshare.before-exchange:error",
        &["worktree", "reshare"],
    )?;
    assert!(!failed.status.success());
    assert_eq!(fs::read(linked.join("big.bin"))?, expected);
    let dry = rgit(&main, &["worktree", "reshare", "--dry-run", "--verbose"])?;
    let leftovers = private_entries(&linked)?;
    assert_eq!(leftovers.len(), 1, "{}", reshare_lines(&dry));
    assert!(reshare_lines(&dry).contains("would recover"));
    rgit(&main, &["worktree", "reshare"])?;
    assert!(private_entries(&linked)?.is_empty());

    // A private entry whose bytes no longer match its digest is kept.
    let hex = String::from_utf8(git(&main, &["hash-object", "big.bin"])?.stdout)?;
    let stray = linked.join(format!(".rgit-reshare-1-2-{}", hex.trim()));
    fs::write(&stray, b"edited after the crash")?;
    let kept = rgit(&main, &["worktree", "reshare"])?;
    assert!(
        reshare_lines(&kept).contains("retained"),
        "{}",
        reshare_lines(&kept)
    );
    assert_eq!(fs::read(&stray)?, b"edited after the crash");
    Ok(())
}

#[test]
fn reshare_refuses_concurrent_runs_and_skips_unopenable_worktrees() -> Result {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let (main, linked) = duplicated(&root, "sha256", "reftable")?;
    let lock = main.join(".git/rgit-cow-ledger.lock");
    fs::write(&lock, b"")?;
    rgit_failing(&main, &["worktree", "reshare"])?;
    // A dry run takes no lock and writes nothing.
    rgit(&main, &["worktree", "reshare", "--dry-run"])?;
    assert_eq!(fs::read(&lock)?, b"");
    fs::remove_file(&lock)?;
    // A conflicted path is never a reshare candidate.
    let oid = String::from_utf8(git(&linked, &["rev-parse", ":big.bin"])?.stdout)?;
    let oid = oid.trim();
    let zero = "0".repeat(oid.len());
    let mut child = git_command(&linked)
        .args(["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    std::io::Write::write_all(
        child.stdin.as_mut().ok_or("stdin")?,
        format!("0 {zero}\tbig.bin\n100644 {oid} 1\tbig.bin\n100644 {oid} 2\tbig.bin\n").as_bytes(),
    )?;
    assert!(child.wait()?.success());
    let dry = rgit(&main, &["worktree", "reshare", "--dry-run", "--verbose"])?;
    let text = reshare_lines(&dry);
    assert!(!text.contains("linked/big.bin from"), "{text}");
    Ok(())
}

/// Native APFS `MAP_SHARED` gate for the reshare write workflow (PWR-174).
/// `support/reshare_mmap.py` edits a clean duplicate through a mapping whose
/// file descriptor is already closed, without msync or fsync, and requires a
/// dry run and a live reshare to skip it. This test then checks the final
/// state with C Git and the independent extent probe.
#[cfg(target_os = "macos")]
fn native_apfs_reshare_gate(phase: &str) -> Result {
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let probe = Probe::new(&root);
        if !probe.cow {
            eprintln!("SKIP: native APFS reshare {phase} gate needs a cloning volume");
            return Ok(());
        }
        let (main, linked) = duplicated(&root, hash, refs)?;
        let original = fs::read(main.join("big.bin"))?;
        let mut helper = Command::new("python3")
            .arg("-I")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/reshare_mmap.py"))
            .arg(env!("CARGO_BIN_EXE_rgit"))
            .arg(&main)
            .arg(&linked)
            .arg(phase)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", main.join("no-global-config"))
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("RGIT_FAILPOINT")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let start = Instant::now();
        while helper.try_wait()?.is_none() {
            if start.elapsed() > Duration::from_secs(120) {
                helper.kill()?;
                return Err(format!("reshare {phase} gate timed out").into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = helper.wait_with_output()?;
        assert!(
            output.status.success(),
            "{hash}/{refs} {phase}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let evidence = String::from_utf8(output.stdout)?;
        eprintln!("{hash}/{refs}: {evidence}");
        if evidence.starts_with("SKIP:") {
            return Ok(());
        }
        assert!(evidence.starts_with("PASS: APFS reshare"), "{evidence}");
        let mut expected = original.clone();
        expected[..4096].iter_mut().for_each(|byte| *byte ^= 0xff);
        if phase == "live" {
            expected[4096..8192]
                .iter_mut()
                .for_each(|byte| *byte ^= 0x0f);
        }
        // The edit survives every process exiting and the last unmap.
        assert_eq!(fs::read(linked.join("big.bin"))?, expected, "{hash}/{refs}");
        assert_eq!(fs::read(main.join("big.bin"))?, original);
        let status = git(&linked, &["status", "--porcelain", "--untracked-files=no"])?;
        assert_eq!(status.stdout, b" M big.bin\n", "{hash}/{refs}");
        clean(&main)?;
        probe.assert_sharing(&main.join("big.bin"), &linked.join("big.bin"), false);
        probe.assert_sharing(&main.join("tool.sh"), &linked.join("tool.sh"), true);
        // A later run still leaves the edited copy alone.
        let again = rgit(&main, &["worktree", "reshare", "--dry-run", "--verbose"])?;
        assert!(
            reshare_lines(&again).contains("big.bin: modified"),
            "{}",
            reshare_lines(&again)
        );
    }
    Ok(())
}

/// Live writable mapping, then final unmap, each with a closed mapper fd.
#[test]
fn native_apfs_live_and_final_unmap_reshare_gates() -> Result {
    #[cfg(target_os = "macos")]
    for phase in ["live", "final-unmap"] {
        native_apfs_reshare_gate(phase)?;
    }
    #[cfg(not(target_os = "macos"))]
    eprintln!("SKIP: native APFS live and final-unmap reshare gates require macOS");
    Ok(())
}
