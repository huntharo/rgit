//! Differential tests against C Git on independent repositories.
use crate::support::{Result, fixture, git, git_command, rgit, same};
use std::fs;

fn tar_modes(mut bytes: &[u8]) -> Result<Vec<(u8, [u8; 8])>> {
    let mut result = Vec::new();
    while bytes[0] != 0 {
        let size = usize::from_str_radix(std::str::from_utf8(&bytes[124..135])?, 8)?;
        result.push((bytes[156], bytes[100..108].try_into()?));
        bytes = &bytes[512 + size.next_multiple_of(512)..];
    }
    Ok(result)
}

#[test]
fn archive_tar_header_modes() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    fs::create_dir(root.join("sub"))?;
    fs::write(root.join("sub/tool"), b"executable")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("tool", root.join("sub/link"))?;
    git(root, &["add", "sub"])?;
    git(root, &["update-index", "--chmod=+x", "sub/tool"])?;
    git(root, &["commit", "-m", "add executable"])?;
    for mask in [
        "", "0002", "0022", "0077", "0000", "0777", "22", "user", "invalid",
    ] {
        if mask == "user" && !cfg!(unix) {
            continue;
        }
        let setting = format!("tar.umask={mask}");
        let mut args = if mask.is_empty() {
            vec![]
        } else {
            vec!["-c", &setting]
        };
        args.extend(["archive", "--format=tar", "--prefix=src/", "HEAD"]);
        let expected = git_command(root).args(&args).output()?;
        // Isolate POSIX umask sampling from other tests creating files.
        let actual = if mask == "user" {
            crate::support::rgit_subprocess(root, &args)?
        } else {
            rgit(root, &args)?
        };
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{mask}: {actual:?}"
        );
        if expected.status.success() {
            assert_eq!(
                tar_modes(&actual.stdout)?,
                tar_modes(&expected.stdout)?,
                "{mask}"
            );
        }
    }
    Ok(())
}

#[test]
fn tag_annotations_and_usage() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        let message = "first line\nsecond line\n\nbody";
        git(root, &["commit", "--allow-empty", "-m", message])?;
        git(root, &["tag", "light"])?;
        git(root, &["tag", "-a", "very-long-tag-name", "-m", message])?;
        git(root, &["tag", "blob", "HEAD:file.txt"])?;
        for arg in ["-n", "-n0", "-n1", "-n3", "-n9", "-n-1", "-n0x2"] {
            same(root, &["tag", "-l", arg, "*"])?;
            same(root, &["tag", arg, "l*"])?;
        }
        same(root, &["tag", "-ln", "-l", "-n2", "*"])?;
        for cluster in ["-in", "-iln", "-lin", "-in2"] {
            same(root, &["tag", cluster, "L*"])?;
            same(root, &["tag", cluster])?;
        }
        for args in [
            &["tag", "--unknown"][..],
            &["tag", "-nX"],
            &["tag", "-n2147483648"],
            &["stash", "--unknown"],
            &["stash", "push", "--unknown"],
        ] {
            let expected = git_command(root).args(args).output()?;
            assert_eq!(expected.status.code(), Some(129));
            assert_eq!(rgit(root, args)?.status.code(), expected.status.code());
        }
    }
    Ok(())
}

// Repair thin packs in the disposable fixture, then compare only original
// entries by their pack offsets. Git appends the external bases at the end.
fn object_ids(root: &std::path::Path, pack: &[u8]) -> Result<Vec<String>> {
    use std::{io::Write, process::Stdio};
    let count = u32::from_be_bytes(pack[8..12].try_into()?) as usize;
    let mut child = git_command(root)
        .args(["index-pack", "--stdin", "--fix-thin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(pack)?;
    let result = child.wait_with_output()?;
    assert!(result.status.success());
    let name = std::str::from_utf8(&result.stdout)?
        .split_whitespace()
        .last()
        .ok_or("pack id")?;
    let index = format!(".git/objects/pack/pack-{name}.idx");
    let rows = git(root, &["verify-pack", "-v", &index])?.stdout;
    let mut by_offset = vec![];
    for row in std::str::from_utf8(&rows)?.lines() {
        let mut fields = row.split_whitespace();
        if let Some(id) = fields.next().filter(|id| id.len() == name.len()) {
            by_offset.push((
                fields.nth(3).ok_or("offset")?.parse::<u64>()?,
                id.to_owned(),
            ));
        }
    }
    by_offset.sort();
    assert!(by_offset.len() >= count);
    let mut ids: Vec<_> = by_offset
        .into_iter()
        .take(count)
        .map(|(_, id)| id)
        .collect();
    ids.sort();
    Ok(ids)
}

#[test]
fn bundle_range_advertisements_and_pack_objects() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        git(root, &["switch", "other"])?;
        fs::write(root.join("side"), "side")?;
        git(root, &["add", "side"])?;
        git(root, &["commit", "-m", "divergent"])?;
        let side = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        git(root, &["switch", "main"])?;
        for msg in ["second", "third"] {
            fs::write(root.join("file.txt"), msg)?;
            git(root, &["commit", "-am", msg])?;
        }
        git(root, &["tag", "tip"])?;
        let anonymous = format!("HEAD~2..{}", side.trim());
        for specs in [
            &["HEAD~2..HEAD", "HEAD"][..],
            &["HEAD~2..HEAD~1", "HEAD"],
            &["HEAD~2..@"],
            &[&anonymous, "HEAD"],
            &["^HEAD~1", "main", "HEAD"],
            &["v1..main", "tip"],
            &["--all"],
            &["--branches", "--tags"],
            &["--all", "^v1"],
        ] {
            git(root, &[&["bundle", "create", "oracle"][..], specs].concat())?;
            let actual = rgit(root, &[&["bundle", "create", "native"][..], specs].concat())?;
            assert!(actual.status.success(), "{hash} {specs:?}: {actual:?}");
            let split = |name| -> Result<_> {
                let bytes = fs::read(root.join(name))?;
                let pos = bytes
                    .windows(2)
                    .position(|w| w == b"\n\n")
                    .ok_or("header end")?;
                Ok((bytes[..pos].to_vec(), object_ids(root, &bytes[pos + 2..])?))
            };
            assert_eq!(split("native")?, split("oracle")?, "{hash} {specs:?}");
            for file in ["oracle", "native"] {
                let args = ["bundle", "verify", file];
                let expected = git(root, &args)?;
                let actual = rgit(root, &args)?;
                assert_eq!(actual.status.code(), Some(0), "{actual:?}");
                assert_eq!(actual.stdout, expected.stdout);
                assert_eq!(actual.stderr, expected.stderr);
                fs::remove_file(root.join(file))?;
            }
        }
    }
    Ok(())
}

fn stage(root: &std::path::Path) -> Result {
    fs::write(root.join("file.txt"), b"staged\n")?;
    fs::write(root.join("added"), "addition")?;
    git(root, &["add", "file.txt", "added"])?;
    fs::write(root.join("loose"), "untracked")?;
    fs::write(root.join("dirty"), "unstaged")?;
    Ok(())
}

fn stash_fixture(hash: &str) -> Result<tempfile::TempDir> {
    let dir = fixture(hash)?;
    let root = dir.path();
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    fs::write(root.join("dirty"), "base")?;
    git(root, &["add", "dirty"])?;
    git(root, &["commit", "-m", "base"])?;
    Ok(dir)
}

#[test]
fn staged_push_pop_and_empty_index() -> Result {
    for (hash, flag) in [("sha1", "--staged"), ("sha256", "-S")] {
        let ours = stash_fixture(hash)?;
        let oracle = stash_fixture(hash)?;
        let (root, other) = (ours.path(), oracle.path());
        let args = ["stash", "push", flag, "-m", "st"];
        for dirty in [false, true] {
            if dirty {
                for path in [root, other] {
                    fs::write(path.join("dirty"), "unstaged")?;
                }
            }
            let expected = git_command(other).args(args).output()?;
            let actual = rgit(root, &args)?;
            assert_eq!(actual.status.code(), expected.status.code());
            assert_eq!(actual.stdout, expected.stdout);
            assert_eq!(actual.stderr, expected.stderr);
        }
        for path in [root, other] {
            stage(path)?;
        }
        let actual = rgit(root, &args)?;
        assert!(actual.status.success(), "{actual:?}");
        assert_eq!(actual.stdout, git(other, &args)?.stdout);
        for cmd in [
            &["rev-parse", "stash^{tree}", "stash^2^{tree}"][..],
            &["status", "--porcelain"],
            &["ls-files", "-s"],
        ] {
            assert_eq!(git(root, cmd)?.stdout, git(other, cmd)?.stdout);
        }
        let pop = ["stash", "pop", "--index"];
        git(other, &pop)?;
        let result = rgit(root, &pop)?;
        assert!(result.status.success(), "{result:?}");
        for cmd in [
            &["stash", "list"][..],
            &["status", "--porcelain"],
            &["ls-files", "-s"],
        ] {
            assert_eq!(git(root, cmd)?.stdout, git(other, cmd)?.stdout);
        }
        for name in ["added", "dirty", "file.txt", "loose"] {
            assert_eq!(fs::read(root.join(name))?, fs::read(other.join(name))?);
        }
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn staged_same_file_hunks_and_overlapping_recovery() -> Result {
    for overlap in [false, true] {
        let ours = stash_fixture("sha1")?;
        let oracle = stash_fixture("sha1")?;
        let (root, other) = (ours.path(), oracle.path());
        for path in [root, other] {
            let file = path.join("file.txt");
            let base = "first\n2\n3\n4\n5\n6\n7\n8\nlast\n";
            fs::write(&file, base)?;
            git(path, &["commit", "-am", "text"])?;
            let staged = base.replace("first", "staged");
            fs::write(&file, &staged)?;
            git(path, &["add", "file.txt"])?;
            fs::write(
                file,
                staged.replace(if overlap { "staged" } else { "last" }, "unstaged"),
            )?;
        }
        let args = ["stash", "push", "-S", "-m", "hunk"];
        let expected = git_command(other).args(args).output()?;
        let actual = rgit(root, &args)?;
        assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
        assert_eq!(actual.stdout, expected.stdout);
        for cmd in [
            &["rev-parse", "stash^{tree}", "stash^2^{tree}"][..],
            &["ls-files", "-s"],
        ] {
            assert_eq!(git(root, cmd)?.stdout, git(other, cmd)?.stdout);
        }
        assert_eq!(
            fs::read(root.join("file.txt"))?,
            fs::read(other.join("file.txt"))?
        );
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn staged_save_recovery_matches_git_trees_at_each_cut() -> Result {
    use crate::lifecycle_support::proc::{DEADLINE, identity, isolate, run_within};
    let args = ["stash", "push", "--staged", "-m", "cut"];
    let trees = ["rev-parse", "stash^{tree}", "stash^2^{tree}"];
    for hash in ["sha1", "sha256"] {
        let oracle = stash_fixture(hash)?;
        stage(oracle.path())?;
        git(oracle.path(), &args)?;
        let expected = git(oracle.path(), &trees)?.stdout;
        for (point, saved, cleaned) in [
            ("stash.before-save", false, false),
            ("stash.after-save", true, false),
            ("stash.after-worktree", true, true),
        ] {
            let dir = stash_fixture(hash)?;
            let root = dir.path();
            stage(root)?;
            let index = fs::read(root.join(".git/index"))?;
            let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
            isolate(&mut cmd, root);
            identity(&mut cmd, 1_767_225_600);
            cmd.current_dir(root)
                .args(args)
                .env("RGIT_FAILPOINT", format!("{point}:error"));
            let result = run_within(&mut cmd, DEADLINE)?;
            assert_eq!(result.status.code(), Some(128), "{result:?}");
            assert!(
                String::from_utf8_lossy(&result.stderr).contains(point),
                "{result:?}"
            );
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            for lock in [
                "HEAD.lock",
                "index.lock",
                "refs/stash.lock",
                "logs/refs/stash.lock",
            ] {
                assert!(!root.join(".git").join(lock).exists());
            }
            assert_eq!(!git(root, &["stash", "list"])?.stdout.is_empty(), saved);
            if saved {
                assert_eq!(git(root, &trees)?.stdout, expected);
            }
            assert_eq!(fs::read(root.join("dirty"))?, b"unstaged");
            assert_eq!(fs::read(root.join("loose"))?, b"untracked");
            assert_eq!(root.join("added").exists(), !cleaned);
            assert_eq!(
                fs::read(root.join("file.txt"))?,
                if cleaned {
                    git(root, &["show", "HEAD:file.txt"])?.stdout
                } else {
                    b"staged\n".to_vec()
                }
            );
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn staged_stash_preserves_live_and_final_unmap_edits() -> Result {
    use crate::lifecycle_support::proc::{DEADLINE, identity, isolate, run_within};
    let gate = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        let dir = fixture("sha1")?;
        let root = dir.path();
        fs::write(root.join("mapped"), b"original\n")?;
        git(root, &["add", "mapped"])?;
        git(root, &["commit", "-m", "original"])?;
        fs::write(root.join("mapped"), b"prepared\n")?;
        git(root, &["add", "mapped"])?;
        let mut cmd = std::process::Command::new("python3");
        isolate(&mut cmd, root);
        identity(&mut cmd, 1_767_225_600);
        cmd.arg(&gate)
            .arg(root)
            .args([phase, "::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
            .arg(root)
            .args(["stash", "push", "--staged"]);
        let result = run_within(&mut cmd, DEADLINE)?;
        let report = String::from_utf8_lossy(&result.stdout);
        if report.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
            eprintln!("{report}");
            continue;
        }
        assert!(
            result.status.success()
                && report.contains("STATUS PASS APFS")
                && report.contains("RESULT 128 "),
            "{result:?}"
        );
        assert_eq!(git(root, &["show", "stash:mapped"])?.stdout, b"prepared\n");
        assert_eq!(git(root, &["show", ":mapped"])?.stdout, b"prepared\n");
        assert_eq!(fs::read(root.join("mapped"))?, b"prepared\n".map(|b| b ^ 1));
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn staged_apply_and_conflicting_pop_retain_the_entry() -> Result {
    for conflict in [false, true] {
        let ours = stash_fixture("sha1")?;
        let oracle = stash_fixture("sha1")?;
        let (root, other) = (ours.path(), oracle.path());
        for path in [root, other] {
            fs::write(path.join("dirty"), b"saved\n")?;
            git(path, &["add", "dirty"])?;
        }
        let push = ["stash", "push", "-S", "-m", "recover"];
        git(other, &push)?;
        let saved = rgit(root, &push)?;
        assert!(saved.status.success(), "{saved:?}");
        if conflict {
            for path in [root, other] {
                fs::write(path.join("dirty"), b"upstream\n")?;
                git(path, &["commit", "-am", "update"])?;
            }
        }
        let args = ["stash", if conflict { "pop" } else { "apply" }];
        let expected = git_command(other).args(args).output()?;
        let actual = rgit(root, &args)?;
        assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
        for cmd in [
            &["stash", "list"][..],
            &["ls-files", "--stage"],
            &["status", "--porcelain"],
        ] {
            assert_eq!(git(root, cmd)?.stdout, git(other, cmd)?.stdout);
        }
        assert_eq!(
            fs::read(root.join("dirty"))?,
            fs::read(other.join("dirty"))?
        );
    }
    Ok(())
}

#[test]
fn excluded_disjoint_tag_target_is_installable_in_an_empty_repository() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let root = source.path();
        git(root, &["checkout", "--orphan", "island"])?;
        git(root, &["commit", "-qm", "unrelated root"])?;
        git(root, &["tag", "-am", "island", "tagged"])?;
        git(root, &["switch", "main"])?;
        let bundle = root.join("out.bundle");
        let file = bundle.to_str().ok_or("bundle pathname")?;
        let created = rgit(
            root,
            &["bundle", "create", file, "main", "tagged", "^island"],
        )?;
        assert!(created.status.success(), "{created:?}");
        let receiver = tempfile::tempdir()?;
        let dest = receiver.path();
        git(dest, &["init", "-q", "--object-format", hash])?;
        for action in ["verify", "unbundle"] {
            let actual = rgit(dest, &["bundle", action, file])?;
            assert!(actual.status.success(), "{action} {actual:?}");
            assert!(String::from_utf8(actual.stdout)?.contains("refs/tags/tagged"));
        }
        for rev in ["tagged", "tagged^{}", "tagged^{tree}", "main"] {
            let id = String::from_utf8(git(root, &["rev-parse", rev])?.stdout)?;
            git(dest, &["cat-file", "-e", id.trim()])?;
        }
        git(dest, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn partial_staged_cleanup_never_reverses_an_unselected_file() -> Result {
    for (selected, overlap) in [(false, false), (true, false), (true, true)] {
        let dir = stash_fixture("sha1")?;
        let root = dir.path();
        fs::write(root.join("dirty"), "staged")?;
        git(root, &["add", "dirty"])?;
        if overlap {
            fs::write(root.join("dirty"), "unstaged")?;
        }
        if selected {
            fs::write(root.join("file.txt"), "chosen")?;
            git(root, &["add", "file.txt"])?;
        }
        let saved = git(root, &["write-tree"])?.stdout;
        let original = fs::read(root.join("dirty"))?;
        let out = rgit(root, &["stash", "push", "-S", "--", "file.txt"])?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(fs::read(root.join("dirty"))?, original);
        assert_eq!(git(root, &["show", ":dirty"])?.stdout, b"staged");
        let base = git(root, &["show", "HEAD:file.txt"])?.stdout;
        assert_eq!(fs::read(root.join("file.txt"))?, base);
        assert_eq!(git(root, &["show", ":file.txt"])?.stdout, base);
        if selected {
            assert_eq!(git(root, &["rev-parse", "stash^{tree}"])?.stdout, saved);
        } else {
            assert_eq!(out.stdout, b"No local changes to save\n");
            assert!(git(root, &["stash", "list"])?.stdout.is_empty());
        }
    }
    Ok(())
}

#[test]
fn staged_keep_index_reverses_the_worktree_patch_like_git() -> Result {
    let ours = stash_fixture("sha256")?;
    let oracle = stash_fixture("sha256")?;
    for root in [ours.path(), oracle.path()] {
        stage(root)?;
    }
    let args = ["stash", "push", "-S", "--keep-index", "-m", "stage"];
    let expected = git(oracle.path(), &args)?;
    let actual = rgit(ours.path(), &args)?;
    assert!(actual.status.success(), "{actual:?}");
    assert_eq!(actual.stdout, expected.stdout);
    for args in [
        &["status", "--porcelain"][..],
        &["ls-files", "-s"],
        &["rev-parse", "stash^{tree}", "stash^2^{tree}"],
    ] {
        assert_eq!(
            git(ours.path(), args)?.stdout,
            git(oracle.path(), args)?.stdout
        );
    }
    for root in [ours.path(), oracle.path()] {
        assert!(!root.join("added").exists());
        git(root, &["ls-files", "--error-unmatch", "added"])?;
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn moving_a_resolved_tip_keeps_its_original_advertisement() -> Result {
    use crate::lifecycle_support::crash::Paused;
    for backend in ["files", "reftable"] {
        let dir = fixture("sha1")?;
        let root = dir.path();
        git(root, &["commit", "--allow-empty", "-qm", "second"])?;
        if backend == "reftable" {
            git(root, &["refs", "migrate", "--ref-format=reftable"])?;
        } else {
            git(root, &["pack-refs", "--all"])?;
        }
        let before = git(root, &["show-ref", "--heads"])?;
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
        command
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .args(["bundle", "create", "out.bundle", "other", "main"]);
        let paused = Paused::spawn(&mut command, "bundle.tip-resolved")?;
        git(root, &["update-ref", "refs/heads/other", "main"])?;
        let output = paused.release()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = git(root, &["bundle", "list-heads", "out.bundle"])?;
        let mut lines = String::from_utf8(actual.stdout)?
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        lines.sort_by(|a, b| {
            a.split_once(' ')
                .map(|p| p.1)
                .cmp(&b.split_once(' ').map(|p| p.1))
        });
        assert_eq!(
            lines,
            String::from_utf8(before.stdout)?
                .lines()
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}
