//! Black-box C Git pack and native APFS worktree oracles (PWR-614).
use crate::support::{Result, git, git_command, rgit, same};
use std::{
    fs,
    io::{Seek, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

fn native(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_PROTOCOL")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT");
    cmd
}

fn input(mut cmd: Command, args: &[&str], data: &[u8]) -> Result<Vec<u8>> {
    let mut file = tempfile::tempfile()?;
    file.write_all(data)?;
    file.rewind()?;
    success(cmd.args(args).stdin(Stdio::from(file)).output()?)
}

fn success(out: Output) -> Result<Vec<u8>> {
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned().into());
    }
    Ok(out.stdout)
}

fn source(root: &Path, hash: &str, ofs: bool) -> Result<PathBuf> {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(
        root,
        &[
            "config",
            "repack.useDeltaBaseOffset",
            if ofs { "true" } else { "false" },
        ],
    )?;
    // Stored deflate blocks distinguish verbatim reuse from recompression.
    git(root, &["config", "pack.compression", "0"])?;
    let mut bytes: Vec<_> = (0..32768u32)
        .map(|i| i.wrapping_mul(2654435761).to_be_bytes()[0])
        .collect();
    for i in 0..6 {
        bytes[128 + 1024 * i] ^= 1;
        fs::write(root.join("history.bin"), &bytes)?;
        git(root, &["add", "history.bin"])?;
        git(root, &["commit", "-qm", "change"])?;
    }
    git(root, &["repack", "-adbq"])?;
    let pack = fs::read_dir(root.join(".git/objects/pack"))?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
        .ok_or("missing pack")?;
    assert!(pack.with_extension("bitmap").is_file());
    Ok(pack)
}

fn strict(hash: &str, bytes: &[u8]) -> Result {
    let target = tempfile::tempdir()?;
    git(
        target.path(),
        &["init", "-qb", "main", "--object-format", hash],
    )?;
    input(
        git_command(target.path()),
        &["index-pack", "--stdin", "--strict"],
        bytes,
    )?;
    git(target.path(), &["fsck", "--full"])?;
    Ok(())
}

fn delta(root: &Path, pack: &Path) -> Result<(String, String, usize)> {
    let idx = pack.with_extension("idx");
    let listing = String::from_utf8(
        git(
            root,
            &["verify-pack", "-v", idx.to_str().ok_or("index path")?],
        )?
        .stdout,
    )?;
    for row in listing.lines().rev() {
        let fields: Vec<_> = row.split_whitespace().collect();
        if let [id, "blob", _, _, at, "1", base] = fields.as_slice() {
            return Ok((id.to_string(), base.to_string(), at.parse()?));
        }
    }
    Err("fixture must contain a first-level blob delta".into())
}

#[test]
fn verbatim_full_selection_and_upload() -> Result {
    for hash in ["sha1", "sha256"] {
        for ofs in [true, false] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let pack = source(root, hash, ofs)?;
            let original = fs::read(&pack)?;
            let (_, _, offset) = delta(root, &pack)?;
            assert_eq!((original[offset] >> 4) & 7, if ofs { 6 } else { 7 });
            let tip = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
            for bitmap in [true, false] {
                let flag = if bitmap {
                    "--use-bitmap-index"
                } else {
                    "--no-use-bitmap-index"
                };
                let bytes = input(
                    native(root),
                    &[
                        "pack-objects",
                        "--stdout",
                        "--all",
                        "--revs",
                        "--delta-base-offset",
                        flag,
                    ],
                    b"",
                )?;
                assert!(bytes == original, "{hash} {ofs} {flag} changed pack bytes");
                strict(hash, &bytes)?;
                git(
                    root,
                    &[
                        "config",
                        "pack.useBitmaps",
                        if bitmap { "true" } else { "false" },
                    ],
                )?;
                let want = format!("want {} ofs-delta\n", tip.trim());
                let request = format!("{:04x}{want}00000009done\n", want.len() + 4);
                let reply = input(
                    native(root),
                    &["upload-pack", "--stateless-rpc", "."],
                    request.as_bytes(),
                )?;
                assert!(
                    reply.ends_with(&original),
                    "{hash} {ofs} {flag} upload changed pack bytes"
                );
            }
            // Force repack to stage a different pack, bypassing single-pack retention.
            fs::write(root.join("extra"), b"new\n")?;
            git(root, &["add", "extra"])?;
            git(root, &["commit", "-qm", "additional loose objects"])?;
            success(rgit(root, &["repack", "-a", "-d"])?)?;
            let body = &original[12..original.len() - tip.trim().len() / 2];
            let paths = fs::read_dir(root.join(".git/objects/pack"))?
                .collect::<std::io::Result<Vec<_>>>()?;
            let output = paths
                .iter()
                .map(|e| e.path())
                .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
                .ok_or("missing repack")?;
            assert!(fs::read(output)?[12..].starts_with(body));
            git(root, &["fsck", "--full"])?;
        }
    }
    Ok(())
}

#[test]
fn selected_pushes_match_git_and_leave_closed_packs() -> Result {
    for hash in ["sha1", "sha256"] {
        for ofs in [true, false] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            source(root, hash, ofs)?;
            for dst in ["oracle", "receiver"] {
                git(
                    root,
                    &[
                        "init",
                        "--bare",
                        "-qb",
                        "main",
                        "--object-format",
                        hash,
                        dst,
                    ],
                )?;
            }
            // Start inside a packed history, then advance, reject a stale
            // lease, and rewind with the actual advertised tip.
            let rev = |name: &str| -> Result<String> {
                Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
                    .trim()
                    .to_string())
            };
            let stale = rev("HEAD~3")?;
            let current = rev("HEAD")?;
            for (src, lease, accepted) in [
                ("HEAD~3", "", true),
                ("HEAD", stale.as_str(), true),
                ("HEAD~1", stale.as_str(), false),
                ("HEAD~1", current.as_str(), true),
            ] {
                let flag = format!("--force-with-lease=refs/heads/main:{lease}");
                let spec = format!("{src}:refs/heads/main");
                let oracle = git_command(root)
                    .args(["push", &flag, "oracle", &spec])
                    .output()?;
                let actual = rgit(root, &["push", &flag, "receiver", &spec])?;
                assert_eq!(
                    (oracle.status.success(), actual.status.success()),
                    (accepted, accepted),
                    "{hash} ofs={ofs} {src} {flag} {}",
                    String::from_utf8_lossy(&actual.stderr)
                );
                let snapshot = |dst: &str| -> Result<_> {
                    let dir = root.join(dst);
                    git(&dir, &["fsck", "--full", "--strict", "--no-dangling"])?;
                    Ok(git(&dir, &["rev-list", "--objects", "--all"])?.stdout)
                };
                assert_eq!(
                    snapshot("oracle")?,
                    snapshot("receiver")?,
                    "{hash} ofs={ofs} {src} {flag}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn partial_selection_and_reuse_controls() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let pack = source(root, hash, true)?;
        let (id, base, _) = delta(root, &pack)?;
        let pair = format!("{id}\n{base}\n");
        let mut results = Vec::new();
        // The source pack uses pack.compression=0. Compress new records
        // so a copied full blob stays distinguishable from a re-encoded one.
        for flag in [
            "--delta-base-offset",
            "--no-reuse-delta",
            "--no-reuse-object",
        ] {
            let bytes = input(
                native(root),
                &["pack-objects", "--stdout", "--compression=6", flag],
                pair.as_bytes(),
            )?;
            strict(hash, &bytes)?;
            results.push(bytes);
        }
        assert!(results[0].len() < results[1].len());
        assert!(results[2].len() < results[1].len());
        let one = input(
            native(root),
            &["pack-objects", "--stdout", "--delta-base-offset"],
            id.as_bytes(),
        )?;
        assert_eq!((one[12] >> 4) & 7, 3, "unsent base requires a full blob");
        strict(hash, &one)?;
        for flag in ["--use-bitmap-index", "--no-use-bitmap-index"] {
            let bytes = input(
                native(root),
                &["pack-objects", "--stdout", "--all", "--revs", flag],
                b"",
            )?;
            strict(hash, &bytes)?;
            let thin = input(
                native(root),
                &["pack-objects", "--stdout", "--thin", "--revs", flag],
                b"HEAD\n^HEAD~3\n",
            )?;
            input(
                git_command(root),
                &["index-pack", "--strict", "--fix-thin", "--stdin"],
                &thin,
            )?;
            git(root, &["fsck", "--full"])?;
        }
    }
    Ok(())
}

#[test]
fn thin_pack_uses_an_excluded_base_and_round_trips() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        source(root, hash, true)?;
        let path = root.join("history.bin");
        let mut data = fs::read(&path)?;
        data[9000] ^= 1;
        fs::write(path, data)?;
        git(root, &["commit", "-qam", "new loose tip"])?;
        let bytes = input(
            native(root),
            &["pack-objects", "--stdout", "--revs", "--thin"],
            b"HEAD\n^HEAD~1\n",
        )?;
        // A receiver that has just the excluded history must append a base.
        let receiver = tempfile::tempdir()?;
        let target = receiver.path();
        git(target, &["init", "-qb", "main", "--object-format", hash])?;
        let previous = input(
            git_command(root),
            &["pack-objects", "--revs", "--stdout"],
            b"HEAD~1\n",
        )?;
        input(
            git_command(target),
            &["index-pack", "--strict", "--stdin"],
            &previous,
        )?;
        let result = input(
            git_command(target),
            &["index-pack", "--strict", "--stdin", "--fix-thin"],
            &bytes,
        )?;
        let name = std::str::from_utf8(&result)?
            .split_whitespace()
            .last()
            .ok_or("repaired pack name")?;
        let repaired = fs::read(target.join(format!(".git/objects/pack/pack-{name}.pack")))?;
        assert!(repaired[8..12] > bytes[8..12]);
        git(target, &["fsck", "--full"])?;
    }
    Ok(())
}

#[test]
fn corrupt_source_fails_before_output() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let pack = source(root, hash, true)?;
        for path in [pack.with_extension("idx"), pack] {
            let mut bytes = fs::read(&path)?;
            // Windows can mark Git's pack and index files read-only.
            fs::rename(&path, root.join(path.file_name().ok_or("pack name")?))?;
            bytes[1100] ^= 1;
            fs::write(&path, &bytes)?;
            for flag in ["--use-bitmap-index", "--no-use-bitmap-index"] {
                let out = input_error(root, flag)?;
                assert!(
                    !out.status.success() && out.stdout.is_empty(),
                    "{hash} {flag}"
                );
            }
            bytes[1100] ^= 1;
            fs::write(&path, bytes)?;
        }
    }
    Ok(())
}

fn input_error(root: &Path, flag: &str) -> Result<Output> {
    Ok(native(root)
        .args(["pack-objects", "--stdout", "--all", "--revs", flag])
        .stdin(Stdio::null())
        .output()?)
}

const DIFFS: &[&[&str]] = &[
    &["diff", "--name-only", "-z"],
    &["diff"],
    &["diff", "HEAD", "--name-only", "-z"],
    &["diff", "HEAD"],
];

#[test]
fn worktree_diff_matches_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(root, &["config", "core.autocrlf", "false"])?;
        let nested = root.join("nested");
        fs::create_dir(&nested)?;
        fs::write(
            nested.join(".gitattributes"),
            b"lines text eol=crlf\nident ident\n",
        )?;
        for path in ["staged", "changed", "deleted", "kind", "clean"] {
            fs::write(nested.join(path), format!("{path}\n"))?;
        }
        fs::write(nested.join("lines"), b"first\r\nsecond\r\n")?;
        fs::write(nested.join("ident"), b"$Id$\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "baseline"])?;
        for args in DIFFS {
            same(root, args)?;
        }
        fs::write(nested.join("staged"), b"index\n")?;
        git(root, &["add", "nested/staged"])?;
        fs::write(nested.join("changed"), b"modified\n")?;
        fs::remove_file(nested.join("deleted"))?;
        fs::write(nested.join("lines"), b"first\r\nthird\r\n")?;
        fs::write(nested.join("ident"), b"$Id: expanded $\nafter\n")?;
        #[cfg(unix)]
        {
            fs::remove_file(nested.join("kind"))?;
            std::os::unix::fs::symlink("clean", nested.join("kind"))?;
        }
        for args in DIFFS {
            same(root, args)?;
        }
        fs::write(nested.join("staged"), b"staged\n")?;
        for args in DIFFS {
            same(root, args)?;
        }
    }
    Ok(())
}

#[test]
fn clean_filter_diff_matches_git() -> Result {
    let Some(python) = ["python3", "python"].into_iter().find(|program| {
        Command::new(program)
            .args(["-c", "import sys; assert sys.version_info.major == 3"])
            .output()
            .is_ok_and(|out| out.status.success())
    }) else {
        eprintln!("SKIP Python 3 filter fixture unavailable");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    fs::create_dir(root.join("nested"))?;
    fs::write(
        root.join(".git/mock.py"),
        include_bytes!("filter_support/mock.py"),
    )?;
    git(
        root,
        &[
            "config",
            "filter.fixture.clean",
            &format!("{python} .git/mock.py clean .git/filtered.log %f"),
        ],
    )?;
    git(root, &["config", "filter.fixture.required", "true"])?;
    fs::write(
        root.join("nested/.gitattributes"),
        b"*.bin filter=fixture -text\n",
    )?;
    let file = root.join("nested/payload.bin");
    fs::write(&file, b"work:original\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "original"])?;
    assert_eq!(
        git(root, &["show", ":nested/payload.bin"])?.stdout,
        b"repo:original\n"
    );
    for data in [b"work:original\n".as_slice(), b"work:edited\n"] {
        fs::write(&file, data)?;
        for args in DIFFS {
            crate::support::same_subprocess(root, args)?;
        }
    }
    Ok(())
}

#[test]
fn gitlink_diff_matches_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(
            root,
            &["init", "-qb", "main", "--object-format", hash, "child"],
        )?;
        let child = root.join("child");
        fs::write(child.join("tracked"), b"old\n")?;
        git(&child, &["add", "."])?;
        git(&child, &["commit", "-qm", "child"])?;
        fs::write(
            root.join(".gitmodules"),
            b"[submodule \"child\"]\n\tpath = child\n\turl = ../child\n",
        )?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "parent"])?;
        fs::write(child.join("tracked"), b"new bytes\n")?;
        for args in DIFFS {
            same(root, args)?;
        }
        git(&child, &["commit", "-qam", "changed child"])?;
        for args in DIFFS {
            same(root, args)?;
        }
    }
    Ok(())
}

#[test]
#[cfg(target_os = "macos")]
fn native_apfs_diff_live_and_final_unmap() -> Result {
    use std::{
        fs::{File, FileTimes},
        io::Read,
        os::fd::AsFd,
        time::{Duration, SystemTime},
    };
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        if !rgit_fs_macos::is_apfs(File::open(root)?.as_fd())? {
            eprintln!("SKIP native APFS required");
            return Ok(());
        }
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        let parent = root.join("nested/deep/files");
        fs::create_dir_all(&parent)?;
        for number in 0..16 {
            let mut file = File::create(parent.join(format!("f{number}")))?;
            file.write_all(b"old\n")?;
            file.set_times(
                FileTimes::new()
                    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000)),
            )?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "baseline"])?;
        let index = fs::read(root.join(".git/index"))?;
        let path = parent.join("f7");
        crate::apfs_generation_cache::change_ctime(&path)?;
        assert!(success(rgit(root, &["status", "--porcelain", "-uno"])?)?.is_empty());
        let image = fs::read(root.join(".git/rgit-apfs-gen"))?;
        for args in DIFFS {
            let clean = native(root)
                .args(*args)
                .env("RGIT_FAILPOINT", "inspect.before-leaf-open:error")
                .output()?;
            assert!(success(clean)?.is_empty());
        }
        let generation = || rgit_fs_macos::write_generation(File::open(&path)?.as_fd());
        let before = generation()?.ok_or("missing initial generation")?;
        let mut edit = Command::new("python3")
            .args([
                "-c",
                r#"
import ctypes as c, os, sys
lib = c.CDLL(None)
lib.mmap.restype = c.c_void_p
fd = os.open(sys.argv[1], os.O_RDWR)
p = lib.mmap(None, 4, 3, 1, fd, c.c_longlong(0))
assert p != c.c_void_p(-1).value
os.close(fd)
c.memmove(p, b'new', 3)
print('!', flush=True)
sys.stdin.buffer.read(1)
assert lib.munmap(c.c_void_p(p), 4) == 0
"#,
            ])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut ready = [0];
        edit.stdout
            .take()
            .ok_or("mapper stdout")?
            .read_exact(&mut ready)?;
        assert_eq!(generation()?, None);
        let check = || -> Result {
            for args in DIFFS {
                let output = success(rgit(root, args)?)?;
                if args.contains(&"--name-only") {
                    assert_eq!(output, b"nested/deep/files/f7\0");
                } else {
                    let patch = String::from_utf8(output)?;
                    assert!(
                        patch.contains("-old\n+new\n") && patch.contains("nested/deep/files/f7"),
                        "{patch}"
                    );
                }
            }
            Ok(())
        };
        check()?;
        drop(edit.stdin.take());
        assert!(edit.wait()?.success());
        assert_ne!(generation()?.ok_or("missing final generation")?, before);
        check()?;
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(fs::read(root.join(".git/rgit-apfs-gen"))?, image);
        fs::remove_dir_all(parent)?;
        for args in DIFFS {
            same(root, args)?;
        }
    }
    Ok(())
}
