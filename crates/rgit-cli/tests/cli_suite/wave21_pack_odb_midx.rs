use crate::support::{Result, git, rgit};
use std::{fs, path::Path};

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git(root, args)?;
    let actual = rgit(root, args)?;
    assert!(
        actual.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

fn check_pack(root: &Path, omit_blobs: bool) -> Result {
    let mut args = vec!["pack-objects", "--stdout", "--revs", "--all", "-q"];
    let mut list = vec!["rev-list", "--objects", "--all", "--no-object-names"];
    if omit_blobs {
        args.push("--filter=blob:none");
        list.push("--filter=blob:none");
    } else {
        args.push("--use-bitmap-index");
    }
    let actual = rgit(root, &args)?;
    assert!(
        actual.status.success(),
        "{}",
        String::from_utf8_lossy(&actual.stderr)
    );
    fs::write(root.join("out.pack"), actual.stdout)?;
    git(root, &["index-pack", "--strict", "out.pack"])?;
    let report = git(root, &["verify-pack", "-v", "out.idx"])?;
    let expected = git(root, &list)?;
    let mut names = expected
        .stdout
        .split(|&b| b == b'\n')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    let mut packed = report
        .stdout
        .split(|&b| b == b'\n')
        .filter_map(|line| line.split(|&b| b == b' ').next())
        .filter(|name| name.len() == names[0].len() && name.iter().all(u8::is_ascii_hexdigit))
        .collect::<Vec<_>>();
    names.sort_unstable();
    packed.sort_unstable();
    assert_eq!(names, packed);
    fs::remove_file(root.join("out.pack"))?;
    fs::remove_file(root.join("out.idx"))?;
    Ok(())
}

fn reject_damaged_pack(root: &Path, pack: &Path) -> Result {
    let mut bytes = fs::read(pack)?;
    let at = bytes.len() / 2;
    bytes[at] ^= 1;
    // Git makes packfiles read-only. Replace the fixture path without
    // changing permissions or modifying a potentially shared inode.
    fs::rename(pack, root.join("original.pack"))?;
    fs::write(pack, bytes)?;
    let failed = rgit(
        root,
        &[
            "pack-objects",
            "--stdout",
            "--revs",
            "--all",
            "--use-bitmap-index",
            "-q",
        ],
    )?;
    assert!(!failed.status.success());
    assert!(failed.stdout.is_empty(), "unverified bytes escaped");
    Ok(())
}

#[test]
fn listings_match_git_with_loose_and_packed_objects() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        let gpu = root.join("drivers/gpu/nested");
        fs::create_dir_all(&gpu)?;
        for n in 0..64 {
            fs::write(
                gpu.join(format!("file {n}")),
                format!("{}{n}", "row\n".repeat(1024)),
            )?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "files"])?;
        git(root, &["repack", "-adqb"])?;
        check_pack(root, false)?;
        check_pack(root, true)?;
        fs::write(root.join("loose"), b"extra")?;
        git(root, &["hash-object", "-w", "loose"])?;
        for args in [
            &["ls-tree", "-r", "HEAD", "--", "drivers/gpu"][..],
            &[
                "ls-tree",
                "-r",
                "-l",
                "--abbrev",
                "HEAD",
                "--",
                "drivers/gpu",
            ],
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
            ],
            &["cat-file", "--batch-all-objects", "--batch-check"],
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check",
                "--unordered",
            ],
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objecttype) %(objectsize:disk) %(objectname)",
                "-Z",
            ],
        ] {
            compare(root, args)?;
        }
        let pack = fs::read_dir(root.join(".git/objects/pack"))?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .ok_or("fixture pack")?;
        reject_damaged_pack(root, &pack)?;
    }
    Ok(())
}

// Linux filesystems that report directory entry types should require no
// per-pack newfstatat. Keep the authenticated open and trailer read.
#[cfg(target_os = "linux")]
#[test]
fn midx_count_does_not_stat_each_directory_entry() -> Result {
    use std::process::Command;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "--bare", "-q", "-b", "main"])?;
    let trace = root.join("trace");
    let tracing = Command::new("strace")
        .args(["-qq", "-e", "newfstatat", "-o"])
        .arg(&trace)
        .arg("true")
        .status()
        .is_ok_and(|s| s.success());
    if !tracing {
        eprintln!("skipping syscall budget (strace unavailable), checking bitmap parity");
    }
    let args = [
        "rev-list",
        "--use-bitmap-index",
        "--count",
        "--objects",
        "--all",
    ];
    let mut fixed_cost = None;
    for i in 1..=20 {
        use crate::support::git_command;
        use std::{io::Write, process::Stdio};
        let mut child = git_command(root)
            .args(["-c", "fastimport.unpackLimit=0", "fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut pipe = child.stdin.take().ok_or("fast-import")?;
        writeln!(
            pipe,
            "commit refs/heads/main\ncommitter A <a@a> 1700000000 +0000\ndata 1\nx"
        )?;
        if i > 1 {
            writeln!(pipe, "from refs/heads/main^0")?;
        }
        for n in 0..64 {
            writeln!(pipe, "M 100644 inline f{n}\ndata 4\n{i:02}{n:02}")?;
        }
        writeln!(pipe, "\ndone")?;
        drop(pipe);
        assert!(child.wait()?.success());
        git(root, &["repack", "-dq"])?;
        if i != 2 && i != 20 {
            continue;
        }
        let packs =
            fs::read_dir(root.join("objects/pack"))?.collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(
            packs
                .iter()
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "pack"))
                .count(),
            i
        );
        git(root, &["multi-pack-index", "write", "--bitmap"])?;
        compare(root, &args)?;
        if tracing {
            let output = Command::new("strace")
                .args(["-qq", "-e", "newfstatat", "-o"])
                .arg(&trace)
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()?;
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, git(root, &args)?.stdout);
            let calls = fs::read_to_string(&trace)?;
            let count = calls
                .lines()
                .filter(|line| line.contains("newfstatat(") && line.contains("\"pack-"))
                .count();
            assert_eq!(count, 0, "{calls}");
            let total = calls.matches("newfstatat(").count();
            assert_eq!(total, *fixed_cost.get_or_insert(total), "{calls}");
        }
        if i == 20 {
            check_pack(root, false)?;
            let source = packs
                .iter()
                .map(|e| e.path())
                .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
                .ok_or("fixture pack")?;
            reject_damaged_pack(root, &source)?;
        }
    }
    Ok(())
}
