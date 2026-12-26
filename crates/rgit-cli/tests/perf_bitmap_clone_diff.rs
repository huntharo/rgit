//! Independent Git oracles for pack selection, private clone publication and slab diff.

use std::{
    collections::BTreeSet,
    fs,
    io::{Seek, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use crate::support::{Result, git, git_command, rgit, same};

fn native(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_PROTOCOL");
    command
}

fn success(out: Output) -> Result<Vec<u8>> {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn input(mut command: Command, args: &[&str], data: &[u8]) -> Result<Output> {
    let mut file = tempfile::tempfile()?;
    file.write_all(data)?;
    file.rewind()?;
    Ok(command.args(args).stdin(Stdio::from(file)).output()?)
}

fn oid(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim()
        .into())
}

fn commit(root: &Path, file: &str, contents: &[u8]) -> Result {
    fs::write(root.join(file), contents)?;
    git(root, &["add", file])?;
    git(root, &["commit", "-qm", file])?;
    Ok(())
}

fn history(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "gc.auto", "0"])?;
    commit(root, "text", b"old contents\n")?;
    commit(root, "text", b"replacement\n")?;
    git(root, &["tag", "have"])?;
    git(root, &["repack", "-ad"])?;
    commit(root, "restored", b"old contents\n")?;
    for branch in ["side1", "side2"] {
        git(root, &["checkout", "-qb", branch, "have"])?;
        commit(root, branch, branch.as_bytes())?;
    }
    git(root, &["checkout", "-q", "main"])?;
    git(root, &["merge", "-q", "-m", "octopus", "side1", "side2"])?;
    git(root, &["tag", "-am", "release", "release"])?;
    Ok(())
}

fn pack_dir(root: &Path) -> PathBuf {
    root.join(".git/objects/pack")
}

fn files_with(root: &Path, extension: &str) -> Result<Vec<PathBuf>> {
    Ok(fs::read_dir(root)?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == extension))
        .collect())
}

fn pack_ids(root: &Path, bytes: &[u8], width: usize) -> Result<BTreeSet<Vec<u8>>> {
    let pack = root.join("selection.pack");
    let index = root.join("selection.idx");
    if index.exists() {
        fs::remove_file(index)?;
    }
    fs::write(pack, bytes)?;
    git(root, &["index-pack", "selection.pack"])?;
    let out = git(root, &["verify-pack", "-v", "selection.idx"])?;
    Ok(out
        .stdout
        .split(|&byte| byte == b'\n')
        .filter_map(|line| line.split(|&byte| byte == b' ').next())
        .filter(|field| field.len() == width && field.iter().all(u8::is_ascii_hexdigit))
        .map(<[u8]>::to_vec)
        .collect())
}

fn pack(root: &Path, revisions: &[u8], bitmap: bool) -> Result<Output> {
    let flag = if bitmap {
        "--use-bitmap-index"
    } else {
        "--no-use-bitmap-index"
    };
    input(
        native(root),
        &["pack-objects", "--stdout", "--revs", flag],
        revisions,
    )
}

fn upload(root: &Path, want: &str, have: &str, bitmap: bool) -> Result<Output> {
    git(
        root,
        &[
            "config",
            "pack.useBitmaps",
            if bitmap { "true" } else { "false" },
        ],
    )?;
    let want = format!("want {want} include-tag ofs-delta\n");
    let have = format!("have {have}\n");
    let request = format!(
        "{:04x}{want}0000{:04x}{have}0009done\n",
        want.len() + 4,
        have.len() + 4
    );
    input(
        native(root),
        &["upload-pack", "--strict", "--stateless-rpc", "."],
        request.as_bytes(),
    )
}

fn payload(output: &[u8]) -> Result<&[u8]> {
    let ack = output
        .windows(4)
        .position(|bytes| bytes == b"PACK")
        .ok_or("missing pack")?;
    Ok(&output[ack..])
}

fn stored_ids(root: &Path) -> Result<BTreeSet<Vec<u8>>> {
    Ok(git(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    )?
    .stdout
    .split(|&byte| byte == b'\n')
    .filter(|line| !line.is_empty())
    .map(<[u8]>::to_vec)
    .collect())
}

#[test]
fn bitmap_reachability_matches_walks_and_rejects_corruption() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        history(root, hash)?;
        let width = oid(root, "HEAD")?.len();
        let want = oid(root, "main")?;
        let have = oid(root, "have")?;
        let with_exclusion = format!("main\nrelease\n^{have}\n");
        let all = b"main\nside1\nside2\nrelease\nhave\n";
        let want_walk = pack_ids(
            root,
            &success(pack(root, with_exclusion.as_bytes(), false)?)?,
            width,
        )?;
        let all_walk = pack_ids(root, &success(pack(root, all, false)?)?, width)?;
        let upload_walk = success(upload(root, &want, &have, false)?)?;
        let upload_walk = pack_ids(root, payload(&upload_walk)?, width)?;
        let restored = oid(root, "main:restored")?;
        assert!(want_walk.contains(restored.as_bytes()));
        // Without bitmaps, upload-pack uses a frontier commit walk and boundary
        // tree diff (matching C Git), so a blob only reachable from `have~1`
        // and reintroduced on the wanted side is included in `upload_walk`.
        assert!(upload_walk.contains(restored.as_bytes()));

        // A loose overlay falls back until the new pack and MIDX cover it.
        assert_eq!(
            want_walk,
            pack_ids(
                root,
                &success(pack(root, with_exclusion.as_bytes(), true)?)?,
                width
            )?
        );
        git(root, &["repack", "-d"])?;
        assert!(files_with(&pack_dir(root), "pack")?.len() > 1);
        success(rgit(root, &["multi-pack-index", "write", "--bitmap"])?)?;
        for revisions in [all.as_slice(), with_exclusion.as_bytes()] {
            let expected = if revisions == all {
                &all_walk
            } else {
                &want_walk
            };
            assert_eq!(
                expected,
                &pack_ids(root, &success(pack(root, revisions, true)?)?, width)?
            );
        }
        let served = success(upload(root, &want, &have, true)?)?;
        let served_ids = pack_ids(root, payload(&served)?, width)?;
        // With bitmaps, upload-pack subtracts the full `have` reachability
        // bitmap (matching C Git), omitting the `have~1` restored blob while
        // preserving every other selected object.
        assert!(!served_ids.contains(restored.as_bytes()));
        let mut expected_upload = upload_walk.clone();
        expected_upload.remove(restored.as_bytes());
        assert_eq!(expected_upload, served_ids);
        let loose = String::from_utf8(success(input(
            git_command(root),
            &["hash-object", "-w", "--stdin"],
            b"loose outside the MIDX\n",
        )?)?)?;
        let outside = format!("main\n{loose}");
        let uncovered = pack_ids(
            root,
            &success(pack(root, outside.as_bytes(), false)?)?,
            width,
        )?;
        assert!(uncovered.contains(loose.trim().as_bytes()));
        assert_eq!(
            uncovered,
            pack_ids(
                root,
                &success(pack(root, outside.as_bytes(), true)?)?,
                width
            )?
        );

        // A corrupt active bitmap is an error in both pack producers.
        let bitmap = files_with(&pack_dir(root), "bitmap")?
            .pop()
            .ok_or("bitmap")?;
        let mut data = fs::read(&bitmap)?;
        let last = data.last_mut().ok_or("bitmap checksum")?;
        *last ^= 1;
        let original = fs::read(&bitmap)?;
        fs::remove_file(&bitmap)?;
        fs::write(&bitmap, data)?;
        assert!(!pack(root, all, true)?.status.success());
        assert!(!pack(root, outside.as_bytes(), true)?.status.success());
        assert!(!upload(root, &want, &have, true)?.status.success());
        assert!(pack(root, all, false)?.status.success());
        fs::write(bitmap, original)?;

        let empty = tempfile::tempdir()?;
        git(empty.path(), &["init", "-q", "--object-format", hash])?;
        fs::write(
            root.join(".git/objects/info/alternates"),
            format!("{}\n", empty.path().join(".git/objects").display()),
        )?;
        let before = stored_ids(root)?;
        success(rgit(root, &["repack", "-ad"])?)?;
        assert_eq!(before, stored_ids(root)?);
        git(root, &["fsck", "--full", "--strict"])?;

        // The same query works on a single pack with a pack-local bitmap.
        fs::remove_file(root.join(".git/objects/info/alternates"))?;
        fs::remove_file(pack_dir(root).join("multi-pack-index"))?;
        success(rgit(root, &["repack", "-adb"])?)?;
        assert!(files_with(&pack_dir(root), "bitmap")?.iter().any(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("pack-"))
        }));
        assert_eq!(
            all_walk,
            pack_ids(root, &success(pack(root, all, true)?)?, width)?
        );
    }
    Ok(())
}

#[test]
fn plain_clone_transfers_all_physical_objects_before_publishing() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let parent = fixture.path();
        let root = parent.join("source");
        fs::create_dir(&root)?;
        history(&root, hash)?;
        git(&root, &["repack", "-d"])?;
        commit(&root, "loose", b"loose object overlay\n")?;
        let ids = stored_ids(&root)?;
        for (destination, copy) in [("linked", false), ("copied", true)] {
            let mut args = vec!["clone", "--no-checkout"];
            if copy {
                args.push("--no-hardlinks");
            }
            args.extend(["./source", destination]);
            success(rgit(parent, &args)?)?;
            let clone = parent.join(destination);
            assert_eq!(ids, stored_ids(&clone)?);
            assert_eq!(oid(&root, "HEAD")?, oid(&clone, "HEAD")?);
            git(&clone, &["fsck", "--full", "--strict"])?;
            for source in files_with(&pack_dir(&root), "pack")?
                .into_iter()
                .chain(files_with(&pack_dir(&root), "idx")?)
            {
                let target = pack_dir(&clone).join(source.file_name().ok_or("pack name")?);
                assert_eq!(fs::read(&source)?, fs::read(&target)?);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    assert_eq!(
                        fs::metadata(source)?.ino() == fs::metadata(target)?.ino(),
                        !copy
                    );
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let loose = oid(&root, "HEAD:loose")?;
                let (fan, name) = loose.split_at(2);
                let object = Path::new(".git/objects").join(fan).join(name);
                assert_eq!(
                    fs::metadata(root.join(&object))?.ino()
                        == fs::metadata(clone.join(object))?.ino(),
                    !copy
                );
            }
        }

        #[cfg(unix)]
        {
            let loose = oid(&root, "HEAD:loose")?;
            let (fan, name) = loose.split_at(2);
            let path = root.join(".git/objects").join(fan).join(name);
            let moved = parent.join("outside");
            fs::rename(&path, &moved)?;
            std::os::unix::fs::symlink(&moved, &path)?;
            let out = rgit(parent, &["clone", "--no-checkout", "./source", "symlink"])?;
            assert!(!out.status.success());
            assert!(!parent.join("symlink").exists());
        }
    }
    Ok(())
}

#[test]
#[cfg(debug_assertions)]
fn interrupted_local_clone_retries_without_consuming_a_private_directory() -> Result {
    let fixture = tempfile::tempdir()?;
    let parent = fixture.path();
    let source = parent.join("source");
    fs::create_dir(&source)?;
    history(&source, "sha256")?;
    let original = stored_ids(&source)?;
    for edge in [
        "transport.pack-before-index",
        "transport.pack-validated",
        "transport.fetch-before-refs",
        "transport.clone-before-publish",
    ] {
        let mut command = native(parent);
        command.env("RGIT_FAILPOINT", edge);
        let failed = command
            .args(["clone", "--no-checkout", "./source", "destination"])
            .output()?;
        assert!(!failed.status.success(), "{edge}");
        assert!(!parent.join("destination").exists(), "{edge}");
        assert_eq!(original, stored_ids(&source)?);
    }
    success(rgit(
        parent,
        &["clone", "--no-checkout", "./source", "destination"],
    )?)?;
    assert_eq!(original, stored_ids(&parent.join("destination"))?);
    git(&parent.join("destination"), &["fsck", "--full", "--strict"])?;
    assert_eq!(
        fs::read_dir(parent)?
            .filter_map(std::result::Result::ok)
            .filter(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rgit-clone-"))
            .count(),
        4
    );
    Ok(())
}

#[test]
fn parallel_indexed_clone_preserves_all_pack_records() -> Result {
    let fixture = tempfile::tempdir()?;
    let parent = fixture.path();
    let source = parent.join("source");
    fs::create_dir(&source)?;
    git(&source, &["init", "-qb", "main"])?;
    let prefix = "repeated content to encourage pack deltas\n".repeat(50);
    for row in 0..600 {
        fs::write(
            source.join(format!("row-{row:04}")),
            format!("{prefix}{row}\n"),
        )?;
    }
    git(&source, &["add", "."])?;
    git(&source, &["commit", "-qm", "parallel pack fixture"])?;
    git(&source, &["repack", "-ad"])?;
    success(rgit(
        parent,
        &["clone", "--no-checkout", "./source", "destination"],
    )?)?;
    let destination = parent.join("destination");
    assert_eq!(stored_ids(&source)?, stored_ids(&destination)?);
    git(&destination, &["fsck", "--full", "--strict"])?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_clone_refuses_live_and_final_unmapped_pack_changes() -> Result {
    use std::os::unix::fs::PermissionsExt;

    let gate =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        let fixture = tempfile::tempdir()?;
        let parent = fixture.path();
        let source = parent.join("source");
        fs::create_dir(&source)?;
        history(&source, "sha1")?;
        let pack = files_with(&pack_dir(&source), "pack")?
            .pop()
            .ok_or("source pack")?;
        fs::set_permissions(&pack, fs::Permissions::from_mode(0o644))?;
        fs::hard_link(pack, parent.join("mapped"))?;
        let out = Command::new("python3")
            .arg(&gate)
            .arg(parent)
            .arg(phase)
            .args([
                "::command::",
                env!("CARGO_BIN_EXE_rgit"),
                "clone",
                "--no-checkout",
                "./source",
                "destination",
            ])
            .current_dir(parent)
            .output()?;
        let status = String::from_utf8(success(out)?)?;
        if status.contains("STATUS SKIP") {
            eprintln!("{status}");
            continue;
        }
        assert!(status.contains("STATUS PASS APFS"), "{status}");
        assert!(status.contains("RESULT 128"), "{status}");
        assert!(!parent.join("destination").exists());
    }
    Ok(())
}

#[test]
fn slab_diff_scales_from_a_clean_index_and_preserves_split_index_output() -> Result {
    for count in [2048, 4096, 8192] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        git(root, &["init", "-qb", "main"])?;
        for row in 0..count {
            fs::write(root.join(format!("file-{row:05}")), b"same\n")?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "synthetic index"])?;
        let start = std::time::Instant::now();
        assert!(success(rgit(root, &["diff", "--name-only"])?)?.is_empty());
        let worktree = start.elapsed();
        let start = std::time::Instant::now();
        assert!(success(rgit(root, &["diff", "--cached", "--name-only"])?)?.is_empty());
        eprintln!(
            "{count} rows: worktree {worktree:?}, cached {:?}",
            start.elapsed()
        );

        fs::write(root.join("file-00019"), b"changed \n")?;
        fs::write(root.join("file-00003"), b"staged\n")?;
        git(root, &["add", "file-00003"])?;
        for flags in [
            &["diff", "--raw", "--abbrev=40"][..],
            &["diff", "--cached", "--name-status"][..],
            &["diff", "--word-diff", "--", "file-00019"][..],
            &["diff", "--check"][..],
        ] {
            same(root, flags)?;
        }
        if count == 2048 {
            git(root, &["update-index", "--split-index"])?;
            same(root, &["diff", "--name-status"])?;
            same(root, &["diff", "--cached", "--stat"])?;
        }
    }
    Ok(())
}
