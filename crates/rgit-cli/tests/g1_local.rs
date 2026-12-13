//! Independent, on-disk Git oracle for the G1 local workflows.
#![allow(clippy::expect_used)]
#![allow(dead_code)] // Other integration binaries use the remaining fixture helpers.

use crate::support;

use std::{fs, path::Path, process::Output};

use support::{Result, git, git_command, rgit};

const BASE: &[u8] = b"base content\n";
const NEXT: &[u8] = b"next content\n";

fn ok(root: &Path, args: &[&str]) -> Result<Output> {
    let output = rgit(root, args)?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn refused(root: &Path, args: &[&str]) -> Result {
    let output = rgit(root, args)?;
    assert_eq!(
        output.status.code(),
        Some(128),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn setup(root: &Path, hash: &str) -> Result {
    fs::create_dir(root)?;
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    fs::write(root.join("mapped"), BASE)?;
    fs::write(root.join("unaffected"), b"unaffected\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "base"])?;
    git(root, &["branch", "base"])?;
    fs::write(root.join("mapped"), NEXT)?;
    fs::create_dir(root.join("dir"))?;
    fs::write(root.join("dir/new"), b"new file\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "next"])?;
    Ok(())
}

fn git_snapshot(root: &Path) -> Result<Vec<Vec<u8>>> {
    let mut snapshot = vec![
        fs::read(root.join(".git/index"))?,
        fs::read(root.join("mapped"))?,
        fs::read(root.join(".git/HEAD"))?,
        fs::read(root.join(".git/logs/HEAD"))?,
    ];
    for args in [&["show-ref"][..], &["worktree", "list", "--porcelain"]] {
        snapshot.push(git(root, args)?.stdout);
    }
    Ok(snapshot)
}

#[test]
fn local_workflows_match_independent_git_state() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("main");
        setup(&root, hash)?;
        let tip = git(&root, &["rev-parse", "HEAD"])?.stdout;
        let base = git(&root, &["rev-parse", "base"])?.stdout;
        git(&root, &["pack-refs", "--all", "--prune"])?;
        ok(&root, &["branch", "topic", "HEAD~1"])?;
        assert_eq!(git(&root, &["rev-parse", "topic"])?.stdout, base);
        assert_eq!(
            ok(&root, &["branch"])?.stdout,
            git(&root, &["branch"])?.stdout
        );
        assert_eq!(
            rgit(&root, &["branch", "-D", "main"])?.status.code(),
            Some(1)
        );
        ok(&root, &["branch", "-d", "base"])?;
        assert!(
            !git_command(&root)
                .args(["show-ref", "--verify", "refs/heads/base"])
                .status()?
                .success()
        );
        assert!(
            !String::from_utf8_lossy(&fs::read(root.join(".git/packed-refs"))?)
                .contains("refs/heads/base")
        );
        ok(&root, &["switch", "topic"])?;
        assert_eq!(fs::read(root.join("mapped"))?, BASE);
        assert!(!root.join("dir/new").exists());
        assert_eq!(
            rgit(&root, &["branch", "-d", "main"])?.status.code(),
            Some(1)
        );
        ok(&root, &["branch", "-m", "renamed"])?;
        assert_eq!(
            git(&root, &["symbolic-ref", "HEAD"])?.stdout,
            b"refs/heads/renamed\n"
        );
        let history = fs::read(root.join(".git/logs/refs/heads/renamed"))?;
        assert!(
            history
                .windows(b"branch: created".len())
                .any(|part| part == b"branch: created")
        );
        assert!(history.ends_with(b"Branch: renamed refs/heads/topic to refs/heads/renamed\n"));

        fs::write(root.join("mapped"), b"worktree edit")?;
        let before = git_snapshot(&root)?;
        refused(&root, &["switch", "main"])?;
        assert_eq!(git_snapshot(&root)?, before);
        git(&root, &["add", "mapped"])?;
        fs::write(root.join("mapped"), BASE)?;
        let before = git_snapshot(&root)?;
        refused(&root, &["switch", "-c", "never", "main"])?;
        assert_eq!(git_snapshot(&root)?, before);
        ok(&root, &["reset", "--hard", "HEAD"])?;
        fs::write(root.join("unaffected"), b"staged locally\n")?;
        git(&root, &["add", "unaffected"])?;
        let staged = git(&root, &["ls-files", "--stage", "unaffected"])?.stdout;
        ok(&root, &["switch", "-c", "new", "main"])?;
        assert_eq!(
            git(&root, &["ls-files", "--stage", "unaffected"])?.stdout,
            staged
        );
        assert_eq!(
            git(&root, &["status", "--porcelain"])?.stdout,
            b"M  unaffected\n"
        );
        assert_eq!(git(&root, &["rev-parse", "HEAD"])?.stdout, tip);

        let index = fs::read(root.join(".git/index"))?;
        ok(&root, &["reset", "--soft", "renamed"])?;
        assert_eq!(git(&root, &["rev-parse", "HEAD"])?.stdout, base);
        assert_eq!(git(&root, &["rev-parse", "ORIG_HEAD"])?.stdout, tip);
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(fs::read(root.join("mapped"))?, NEXT);

        ok(&root, &["reset", "HEAD"])?;
        assert_eq!(
            git(&root, &["diff", "--cached", "--name-only"])?.stdout,
            b""
        );
        assert_eq!(fs::read(root.join("mapped"))?, NEXT);
        assert!(root.join("dir/new").exists());
        ok(&root, &["switch", "--detach", "HEAD"])?;
        ok(&root, &["reset", "--hard", "main"])?;
        ok(&root, &["reset", "--hard", "HEAD^"])?;
        assert_eq!(fs::read(root.join("mapped"))?, BASE);
        assert!(!root.join("dir/new").exists());
        assert_eq!(git(&root, &["status", "--porcelain", "-uno"])?.stdout, b"");
        assert!(
            !git_command(&root)
                .args(["symbolic-ref", "-q", "HEAD"])
                .status()?
                .success()
        );

        ok(
            &root,
            &["worktree", "add", "-b", "linked", "../linked", "main"],
        )?;
        let linked = tmp.path().join("linked");
        assert_eq!(fs::read(linked.join("mapped"))?, NEXT);
        assert_eq!(fs::read(root.join("mapped"))?, BASE);
        assert_eq!(git(&linked, &["status", "--porcelain"])?.stdout, b"");
        assert_eq!(
            ok(&root, &["worktree", "list", "--porcelain"])?.stdout,
            git(&root, &["worktree", "list", "--porcelain"])?.stdout
        );
        assert_eq!(
            ok(&linked, &["worktree", "list", "--porcelain", "-z"])?.stdout,
            git(&linked, &["worktree", "list", "--porcelain", "-z"])?.stdout
        );
        refused(&root, &["worktree", "add", "../duplicate", "linked"])?;
        refused(&root, &["switch", "linked"])?;
        assert_eq!(
            rgit(&root, &["branch", "-D", "linked"])?.status.code(),
            Some(1)
        );
        refused(&root, &["worktree", "remove", "--force", "."])?;

        ok(&linked, &["reset", "--hard", "renamed"])?;
        assert_eq!(fs::read(linked.join("mapped"))?, BASE);
        assert_eq!(git(&root, &["rev-parse", "HEAD"])?.stdout, base);
        git(&root, &["worktree", "lock", "../linked"])?;
        refused(&root, &["worktree", "remove", "--force", "../linked"])?;
        git(&root, &["worktree", "unlock", "../linked"])?;
        fs::write(linked.join("mapped"), b"dirty")?;
        refused(&root, &["worktree", "remove", "../linked"])?;
        fs::write(root.join(".git/worktrees/linked/index.lock"), b"foreign")?;
        refused(&root, &["worktree", "remove", "--force", "../linked"])?;
        assert_eq!(
            fs::read(root.join(".git/worktrees/linked/index.lock"))?,
            b"foreign"
        );
        fs::remove_file(root.join(".git/worktrees/linked/index.lock"))?;
        ok(&root, &["worktree", "remove", "--force", "../linked"])?;
        assert!(!linked.exists());
        assert_eq!(
            ok(&root, &["worktree", "list", "--porcelain"])?.stdout,
            git(&root, &["worktree", "list", "--porcelain"])?.stdout
        );
        ok(&root, &["branch", "-D", "linked"])?;
        ok(&root, &["branch", "reuse", "main"])?;
        fs::create_dir(tmp.path().join("reuse"))?;
        ok(&root, &["worktree", "add", "../reuse"])?;
        let reused = tmp.path().join("reuse");
        assert_eq!(
            git(&reused, &["symbolic-ref", "HEAD"])?.stdout,
            b"refs/heads/reuse\n"
        );
        assert_eq!(fs::read(reused.join("mapped"))?, NEXT);
        ok(&root, &["worktree", "remove", "../reuse"])?;
        git(&root, &["fsck", "--strict"])?;
        eprintln!(
            "PASS G1 {hash}: independent git index, status, branch, reflog, worktree list and strict fsck"
        );
    }
    Ok(())
}

#[test]
fn switch_plans_file_directory_transitions_before_writing() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("repo");
    setup(&root, "sha1")?;
    git(&root, &["switch", "base"])?;
    fs::write(root.join("dir"), b"tracked file")?;
    git(&root, &["add", "dir"])?;
    git(&root, &["commit", "-m", "replace directory with file"])?;
    ok(&root, &["switch", "main"])?;
    assert_eq!(fs::read(root.join("dir/new"))?, b"new file\n");
    fs::write(root.join("dir/extra"), b"untracked")?;
    let before = git_snapshot(&root)?;
    refused(&root, &["switch", "base"])?;
    assert_eq!(git_snapshot(&root)?, before);
    assert_eq!(fs::read(root.join("dir/extra"))?, b"untracked");
    fs::remove_file(root.join("dir/extra"))?;
    ok(&root, &["switch", "base"])?;
    assert_eq!(fs::read(root.join("dir"))?, b"tracked file");
    git(&root, &["fsck", "--strict"])?;
    Ok(())
}

#[cfg(debug_assertions)]
mod recovery {
    use super::*;
    use std::{
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    fn at(root: &Path, args: &[&str], point: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
        command
            .arg("-C")
            .arg(root)
            .args(args)
            .env("RGIT_FAILPOINT", point);
        command
    }

    fn crash(root: &Path, args: &[&str], point: &str, stale: &[&str]) -> Result {
        let output = at(root, args, point).output()?;
        assert!(!output.status.success());
        for name in stale {
            let path = root.join(".git").join(name);
            assert!(
                path.is_file(),
                "did not reach {point}, missing {name}: {:?}",
                output
            );
        }
        git(root, &["fsck", "--strict"])?;
        // The process is dead. Clear exactly the locks predicted at this cut.
        for name in stale {
            fs::remove_file(root.join(".git").join(name))?;
        }
        Ok(())
    }

    #[test]
    fn interrupted_g1_publication_reopens_and_recovers() -> Result {
        for hash in ["sha1", "sha256"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path().join("main");
            setup(&root, hash)?;
            let tip = git(&root, &["rev-parse", "main"])?.stdout;
            let base = git(&root, &["rev-parse", "base"])?.stdout;
            fs::write(root.join(".git/refs/heads/foreign.lock"), b"foreign")?;
            crash(
                &root,
                &["branch", "-m", "renamed"],
                "branch.after-new-ref",
                &[
                    "HEAD.lock",
                    "refs/heads/main.lock",
                    "logs/refs/heads/main.lock",
                    "packed-refs.lock",
                    "worktrees.rgit.lock",
                ],
            )?;
            assert_eq!(git(&root, &["rev-parse", "main"])?.stdout, tip);
            assert_eq!(git(&root, &["rev-parse", "renamed"])?.stdout, tip);
            assert_eq!(
                git(&root, &["symbolic-ref", "HEAD"])?.stdout,
                b"refs/heads/main\n"
            );

            crash(
                &root,
                &["switch", "base"],
                "switch.after-worktree",
                &[
                    "HEAD.lock",
                    "index.lock",
                    "refs/heads/base.lock",
                    "refs/heads/main.lock",
                    "packed-refs.lock",
                    "worktrees.rgit.lock",
                ],
            )?;
            assert_eq!(git(&root, &["rev-parse", "HEAD"])?.stdout, tip);
            assert_eq!(fs::read(root.join("mapped"))?, BASE);
            assert!(
                git(&root, &["diff", "--cached", "--name-only"])?
                    .stdout
                    .is_empty()
            );
            ok(&root, &["reset", "--hard", "main"])?;
            assert_eq!(fs::read(root.join("mapped"))?, NEXT);

            crash(
                &root,
                &["reset", "--hard", "base"],
                "reset.after-index",
                &[
                    "HEAD.lock",
                    "ORIG_HEAD.lock",
                    "refs/heads/main.lock",
                    "packed-refs.lock",
                    "worktrees.rgit.lock",
                ],
            )?;
            assert_eq!(git(&root, &["rev-parse", "HEAD"])?.stdout, tip);
            assert_eq!(fs::read(root.join("mapped"))?, BASE);
            assert!(
                !git(&root, &["diff", "--cached", "--name-only"])?
                    .stdout
                    .is_empty()
            );
            ok(&root, &["reset", "--hard", "base"])?;
            assert_eq!(git(&root, &["rev-parse", "HEAD"])?.stdout, base);
            assert!(git(&root, &["status", "--porcelain"])?.stdout.is_empty());

            crash(
                &root,
                &["worktree", "add", "--detach", "../linked"],
                "worktree.after-admin",
                &["HEAD.lock", "packed-refs.lock", "worktrees.rgit.lock"],
            )?;
            assert!(!tmp.path().join("linked").exists());
            assert!(
                String::from_utf8_lossy(&ok(&root, &["worktree", "list", "--porcelain"])?.stdout)
                    .contains("prunable")
            );
            ok(&root, &["worktree", "remove", "--force", "../linked"])?;
            ok(&root, &["worktree", "add", "--detach", "../linked"])?;
            ok(&root, &["worktree", "remove", "../linked"])?;
            assert_eq!(
                fs::read(root.join(".git/refs/heads/foreign.lock"))?,
                b"foreign"
            );
            git(&root, &["fsck", "--strict"])?;
            eprintln!(
                "PASS G1 {hash}: reopened branch, switch, reset and worktree crash cuts; preserved foreign lock"
            );
        }
        Ok(())
    }

    struct Pause {
        child: Child,
        release: std::path::PathBuf,
    }

    impl Pause {
        fn new(root: &Path, side: &Path, args: &[&str], point: &str) -> Result<Self> {
            let ready = side.join("ready");
            let release = side.join("release");
            let child = at(root, args, &format!("{point}:pause"))
                .env("RGIT_FAILPOINT_READY", &ready)
                .env("RGIT_FAILPOINT_RELEASE", &release)
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()?;
            let mut pause = Self { child, release };
            let start = Instant::now();
            while !ready.exists() {
                assert!(pause.child.try_wait()?.is_none(), "exited before {point}");
                assert!(
                    start.elapsed() < Duration::from_secs(20),
                    "did not reach {point}"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Ok(pause)
        }

        fn refuse(mut self) -> Result {
            fs::write(&self.release, b"release")?;
            let start = Instant::now();
            loop {
                if let Some(status) = self.child.try_wait()? {
                    assert_eq!(status.code(), Some(128));
                    return Ok(());
                }
                assert!(
                    start.elapsed() < Duration::from_secs(20),
                    "writer did not finish"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for Pause {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[cfg(unix)]
    fn redirect(target: &Path, junction: &Path) -> Result {
        Ok(std::os::unix::fs::symlink(target, junction)?)
    }

    #[cfg(windows)]
    fn redirect(target: &Path, junction: &Path) -> Result {
        let output = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(junction)
            .arg(target)
            .output()?;
        assert!(output.status.success(), "mklink /J: {:?}", output);
        Ok(())
    }

    #[test]
    fn parent_swap_refuses_switch_reset_and_worktree_publication() -> Result {
        for (args, point) in [
            (&["switch", "base"][..], "switch.before-worktree"),
            (&["reset", "--hard", "base"][..], "reset.before-worktree"),
            (
                &["worktree", "add", "--detach", "../dir/linked"][..],
                "worktree.before-materialize",
            ),
        ] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path().join("repo");
            let outside = tmp.path().join("outside");
            let control = tmp.path().join("control");
            setup(&root, "sha1")?;
            fs::create_dir(&outside)?;
            fs::create_dir(&control)?;
            fs::write(outside.join("new"), b"outside sentinel")?;
            let before = git_snapshot(&root)?;
            let parent = if args[0] == "worktree" {
                let dir = tmp.path().join("dir");
                fs::create_dir(&dir)?;
                dir
            } else {
                root.join("dir")
            };
            let pause = Pause::new(&root, &control, args, point)?;
            let saved = tmp.path().join("saved");
            fs::rename(&parent, &saved)?;
            redirect(&outside, &parent)?;
            pause.refuse()?;
            assert_eq!(fs::read(outside.join("new"))?, b"outside sentinel");
            assert!(!outside.join("linked").exists());
            #[cfg(unix)]
            fs::remove_file(&parent)?;
            #[cfg(windows)]
            fs::remove_dir(&parent)?;
            fs::rename(saved, parent)?;
            assert_eq!(git_snapshot(&root)?, before);
        }
        Ok(())
    }
}

#[test]
#[cfg(target_os = "macos")]
fn native_apfs_live_and_final_unmap_local_workflows() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path().join("repo");
            setup(&root, hash)?;
            git(&root, &["rm", "dir/new"])?;
            git(
                &root,
                &["commit", "-m", "mapped gate only changes a tracked leaf"],
            )?;
            let mut command = std::process::Command::new("python3");
            command.arg(&helper).arg(&root).arg(phase);
            for args in [
                &["branch", "mapped-branch"][..],
                &["branch", "-m", "mapped-branch", "mapped-renamed"],
                &["branch", "-d", "mapped-renamed"],
                &["switch", "base"],
                &[
                    "worktree",
                    "add",
                    "--cow",
                    "--detach",
                    "../mapped-linked",
                    "base",
                ],
                &["worktree", "remove", "../mapped-linked"],
                &["reset", "--soft", "base"],
                &["reset", "--mixed", "base"],
                &["reset", "--hard", "base"],
            ] {
                command
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(&root)
                    .args(args);
            }
            let result = command.output()?;
            assert!(result.status.success(), "{result:?}");
            let stdout = std::str::from_utf8(&result.stdout)?;
            // A macOS CI job is the required native APFS gate. An explicit
            // capability skip is allowed only on a non-CI local filesystem.
            if stdout.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{stdout}");
                continue;
            }
            assert!(stdout.contains("STATUS PASS APFS"), "{stdout}");
            let lines: Vec<_> = stdout
                .lines()
                .filter(|line| line.starts_with("RESULT "))
                .collect();
            assert_eq!(lines.len(), 9, "{stdout}");
            for (i, line) in lines.iter().enumerate() {
                let code = if i == 3 { "RESULT 128 " } else { "RESULT 0 " };
                assert!(line.starts_with(code), "{i} {line}: {stdout}");
            }
            let refusal = lines[3]
                .strip_prefix("RESULT 128 ")
                .expect("switch refusal");
            let expected = b"local changes or an obstruction at mapped"
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            assert!(refusal.contains(&expected), "{stdout}");
            assert_eq!(fs::read(root.join("mapped"))?, BASE);
            assert!(git(&root, &["status", "--porcelain"])?.stdout.is_empty());
            assert_eq!(
                git(&root, &["rev-parse", "main"])?.stdout,
                git(&root, &["rev-parse", "base"])?.stdout
            );
            git(&root, &["fsck", "--strict"])?;
            eprintln!("PASS native APFS {hash} {phase}: {stdout}");
        }
    }
    Ok(())
}

#[test]
#[cfg(not(target_os = "macos"))]
fn native_apfs_live_and_final_unmap_local_workflows() {
    eprintln!("SKIP native APFS G1 live and final-unmap gate requires macOS");
}

#[test]
#[cfg(target_os = "macos")]
fn native_apfs_worktree_clones_share_extents_then_diverge() -> Result {
    // Darwin's F_LOG2PHYS maps a logical file position to a device offset.
    // The ordinary copy is a negative control for the extent comparison.
    let script = r#"
import ctypes, fcntl, os, runpy, shutil, struct, sys
src, dst, copied, helper = sys.argv[1:]
StatFS = runpy.run_path(helper)['StatFS']
libc = ctypes.CDLL('/usr/lib/libSystem.B.dylib', use_errno=True)
# Intel exports the matching 64-bit layout under a versioned symbol.
statfs = getattr(libc, "statfs$INODE64", libc.statfs)
statfs.argtypes = [ctypes.c_char_p, ctypes.POINTER(StatFS)]
statfs.restype = ctypes.c_int
info = StatFS()
assert statfs(os.fsencode(src), ctypes.byref(info)) == 0
if bytes(info.fstypename) != b'apfs':
    print(f'SKIP physical CoW on {bytes(info.fstypename)!r}')
    sys.exit(0)
shutil.copyfile(src, copied)
page = 16384
def physical(path, offset):
    with open(path, 'rb') as file:
        os.lseek(file.fileno(), offset, os.SEEK_SET)
        return struct.unpack('=Iqq', fcntl.fcntl(file.fileno(), 49, bytes(20)))[2]
with open(src, 'rb') as file:
    original = file.read()
assert os.path.samefile(src, dst) is False
for offset in (0, page, 4 * page, 8 * page):
    source = physical(src, offset)
    assert source > 0 and source == physical(dst, offset), (offset, source, physical(dst, offset))
    assert source != physical(copied, offset), (offset, source, physical(copied, offset))
with open(dst, 'r+b') as file:
    file.write(bytes(b ^ 1 for b in original[:page]))
    file.flush()
    os.fsync(file.fileno())
assert physical(src, 0) != physical(dst, 0)
assert physical(src, 8 * page) == physical(dst, 8 * page)
with open(src, 'rb') as file:
    assert file.read() == original
print('shared physical extents, independent inode, changed extent split, untouched extent still shared')
"#;
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("repo");
        setup(&root, hash)?;
        let source = root.join("payload");
        // Deterministic non-sparse bytes across multiple filesystem blocks.
        let mut state = 0xa4f2_28c4u32;
        let bytes: Vec<_> = (0..1024 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state.to_le_bytes()[0]
            })
            .collect();
        {
            use std::io::Write;
            let mut file = fs::File::create(&source)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        git(&root, &["add", "payload"])?;
        git(&root, &["commit", "-m", "clone source"])?;
        ok(
            &root,
            &["worktree", "add", "--cow", "--detach", "../linked"],
        )?;
        let output = std::process::Command::new("python3")
            .args(["-B", "-c", script])
            .arg(&source)
            .arg(tmp.path().join("linked/payload"))
            .arg(tmp.path().join("copied"))
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/lifecycle_support/apfs_write_gate.py"),
            )
            .output()?;
        assert!(output.status.success(), "{output:?}");
        let result = String::from_utf8_lossy(&output.stdout);
        if result.starts_with("SKIP") && std::env::var_os("CI").is_none() {
            eprintln!("{result}");
            continue;
        }
        assert!(result.starts_with("shared physical extents"), "{result}");
        eprintln!("PASS APFS CoW {hash}: {result}");
    }
    Ok(())
}
