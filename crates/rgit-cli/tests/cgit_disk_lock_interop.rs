//! Independent disk readers and competing processes for PWR-647.
#![forbid(unsafe_code)]

use crate::{
    lifecycle_support::{model::Hash, proc},
    support::{Result, git, git_command},
    transport_local::file_url,
};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn command(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root).args(args);
    proc::isolate(&mut cmd, &proc::home_for(root));
    proc::identity(&mut cmd, 1767225600);
    cmd.env_remove("GIT_CONFIG_COUNT");
    cmd
}

fn rust(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = command(root, args).output()?;
    assert!(
        out.status.success(),
        "rgit {args:?} in {root:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn c(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    Ok(git(root, args)?.stdout)
}

fn compare(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let actual = rust(root, args)?;
    let expected = c(root, args)?;
    assert_eq!(
        String::from_utf8_lossy(&actual),
        String::from_utf8_lossy(&expected),
        "{args:?} in {root:?}"
    );
    assert_eq!(actual, expected);
    Ok(actual)
}

type Client = fn(&Path, &[&str]) -> Result<Vec<u8>>;

fn layouts(test: impl Fn(&Path, Hash, &str) -> Result) -> Result {
    for hash in Hash::ALL {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            if backend == "reftable"
                && !git_command(dir.path())
                    .args(["init", "--ref-format=reftable", "probe"])
                    .output()?
                    .status
                    .success()
            {
                eprintln!("SKIP {hash:?}/{backend}: installed Git lacks reftable");
                continue;
            }
            let root = dir.path().join("source");
            fs::create_dir(&root)?;
            eprintln!("{hash:?}/{backend}");
            test(&root, hash, backend)?;
        }
    }
    Ok(())
}

fn commit(client: Client, root: &Path, file: &str) -> Result {
    fs::write(root.join(file), format!("contents of {file}\n"))?;
    client(root, &["add", file])?;
    client(root, &["commit", "-qm", file])?;
    Ok(())
}

fn init(client: Client, root: &Path, hash: Hash, backend: &str) -> Result {
    let mut args = vec!["init", "-b", "main", "--object-format", hash.name()];
    if backend == "reftable" {
        args.extend(["--ref-format", backend]);
    }
    client(root, &args)?;
    commit(client, root, "base")?;
    let id = hash.object_hex("blob", b"contents of base\n");
    assert!(
        root.join(".git/objects")
            .join(&id[..2])
            .join(&id[2..])
            .is_file()
    );
    assert_eq!(
        c(root, &["rev-parse", "HEAD:base"])?,
        format!("{id}\n").as_bytes()
    );
    Ok(())
}

fn check_refs(dir: &Path, hash: Hash, backend: &str) -> Result {
    assert_eq!(
        c(dir, &["rev-parse", "--show-object-format"])?,
        format!("{}\n", hash.name()).as_bytes()
    );
    assert_eq!(c(dir, &["symbolic-ref", "HEAD"])?, b"refs/heads/main\n");
    if backend == "reftable" {
        assert_eq!(fs::read(dir.join("HEAD"))?, b"ref: refs/heads/.invalid\n");
        assert_eq!(c(dir, &["config", "extensions.refStorage"])?, b"reftable\n");
        let tables = dir.join("reftable");
        let list = fs::read_to_string(tables.join("tables.list"))?;
        assert!(!list.is_empty());
        for name in list.lines() {
            assert!(name.ends_with(".ref"));
            let bytes = fs::read(tables.join(name))?;
            assert_eq!(&bytes[..4], b"REFT");
            assert_eq!(bytes[4], if hash == Hash::Sha1 { 1 } else { 2 });
        }
    } else {
        assert_eq!(fs::read(dir.join("HEAD"))?, b"ref: refs/heads/main\n");
        let tip = c(dir, &["rev-parse", "HEAD"])?;
        if dir.join("refs/heads/main").exists() {
            assert_eq!(fs::read(dir.join("refs/heads/main"))?, tip);
        } else {
            let entry = format!("{} refs/heads/main", String::from_utf8(tip)?.trim());
            assert!(
                fs::read_to_string(dir.join("packed-refs"))?
                    .lines()
                    .any(|line| line == entry)
            );
        }
    }
    Ok(())
}

fn checked(path: &Path, magic: &[u8], hash: Hash) -> Result<Vec<u8>> {
    let bytes = fs::read(path)?;
    assert!(bytes.starts_with(magic), "{path:?}");
    let (data, trailer) = bytes.split_at(bytes.len() - hash.digest(&[]).len());
    assert_eq!(hash.digest(data), trailer, "{path:?}");
    Ok(bytes)
}

fn worktree(root: &Path) -> Result<Vec<u8>> {
    compare(root, &["status", "--porcelain=v1", "-z"])?;
    compare(root, &["diff"])?;
    compare(root, &["write-tree"])
}

fn fsck(root: &Path) -> Result {
    c(root, &["fsck", "--full", "--strict"])?;
    rust(root, &["fsck"])?;
    Ok(())
}

#[test]
fn index_versions_cross_writers() -> Result {
    layouts(|source, hash, backend| {
        init(c, source, hash, backend)?;
        commit(c, source, "second")?;
        rust(
            source,
            &["clone", "--ref-format", backend, ".", "../checkout"],
        )?;
        let repo = source.parent().ok_or("fixture parent")?.join("checkout");
        let root = repo.as_path();
        check_refs(&root.join(".git"), hash, backend)?;
        for version in [2u32, 3, 4] {
            if version == 3 {
                c(root, &["update-index", "--skip-worktree", "second"])?;
            }
            c(
                root,
                &["update-index", &format!("--index-version={version}")],
            )?;
            let index = root.join(".git/index");
            let bytes = checked(&index, b"DIRC", hash)?;
            assert_eq!(bytes[4..8], version.to_be_bytes());
            fs::write(root.join("base"), format!("changed for {version}\n"))?;
            worktree(root)?;
            rust(root, &["add", "base"])?;
            checked(&index, b"DIRC", hash)?;
            compare(root, &["ls-files", "--stage"])?;
            compare(root, &["diff", "--cached"])?;
            worktree(root)?;
            c(root, &["commit", "-qm", "next"])?;
        }
        fsck(root)
    })
}

const REFS: &[&str] = &[
    "for-each-ref",
    "--format=%(refname) %(objectname) %(symref)",
];
const REVS: &[&str] = &["rev-list", "--all"];

#[test]
fn clone_modes_match_git_and_accept_both_writers() -> Result {
    layouts(|source, hash, backend| {
        init(c, source, hash, backend)?;
        c(source, &["branch", "side"])?;
        c(source, &["update-ref", "refs/archive/saved", "HEAD"])?;
        commit(c, source, "tip")?;
        c(source, &["tag", "latest"])?;
        let url = file_url(source)?;
        let parent = source.parent().ok_or("parent")?;
        for (mode, remote) in [
            ("", "source"),
            ("", url.as_str()),
            ("--bare", "source"),
            ("--mirror", "source"),
            ("--depth=1", url.as_str()),
        ] {
            let bare = matches!(mode, "--bare" | "--mirror");
            let mut args = vec!["clone"];
            if backend == "reftable" {
                args.extend(["--ref-format", backend]);
            }
            if !mode.is_empty() {
                args.push(mode);
            }
            args.push(remote);
            let mut snapshots = Vec::new();
            for (client, dest) in [(rust as Client, "native"), (c as Client, "control")] {
                args.push(dest);
                client(parent, &args)?;
                args.pop();
                let repo = parent.join(dest);
                let root = repo.as_path();
                fsck(root)?;
                check_refs(
                    &if bare {
                        repo.clone()
                    } else {
                        repo.join(".git")
                    },
                    hash,
                    backend,
                )?;
                if mode == "--mirror" {
                    assert_eq!(c(root, &["config", "remote.origin.mirror"])?, b"true\n");
                    assert_eq!(
                        c(root, &["config", "remote.origin.fetch"])?,
                        b"+refs/*:refs/*\n"
                    );
                    assert_eq!(c(root, REFS)?, c(source, REFS)?);
                }
                if mode == "--depth=1" {
                    assert_eq!(
                        fs::read(root.join(".git/shallow"))?,
                        c(source, &["rev-parse", "HEAD"])?
                    );
                }
                let mut snapshot = vec![compare(root, REFS)?, compare(root, REVS)?];
                if !bare {
                    snapshot.push(worktree(root)?);
                    commit(c, root, "c-added")?;
                    commit(rust, root, "rust-added")?;
                } else {
                    // Bare clones have no checkout. Populate the index from the
                    // actual tip so write-tree cannot agree on an empty index.
                    c(root, &["read-tree", "HEAD"])?;
                    snapshot.push(compare(root, &["write-tree"])?);
                    c(root, &["branch", "c-added"])?;
                    rust(root, &["tag", "rust-added", "c-added"])?;
                }
                snapshot.push(compare(root, REFS)?);
                fsck(root)?;
                snapshots.push(snapshot);
                fs::remove_dir_all(root)?;
            }
            assert_eq!(snapshots[0], snapshots[1], "{args:?}");
        }
        Ok(())
    })
}

const REPACK: &[&str] = &["repack", "-ad", "--write-midx", "--write-bitmap-index"];
const GRAPH: &[&str] = &["commit-graph", "write", "--reachable", "--changed-paths"];

fn history(root: &Path) -> Result {
    fsck(root)?;
    worktree(root)?;
    compare(root, &["log", "--format=%H %P %s"])?;
    compare(root, REVS)?;
    Ok(())
}

fn verify_storage(root: &Path, hash: Hash, reverse_index: bool) -> Result {
    let objects = root.join(".git/objects");
    let pack = objects.join("pack");
    let midx = checked(&pack.join("multi-pack-index"), b"MIDX", hash)?;
    let format = if hash == Hash::Sha1 { 1 } else { 2 };
    assert_eq!(midx[5], format);
    let graph = checked(&objects.join("info/commit-graph"), b"CGPH", hash)?;
    assert_eq!(graph[5], format);
    for chunk in [b"BIDX", b"BDAT"] {
        assert!(!graph_chunk(&graph, chunk)?.is_empty());
    }
    let mut packs = 0;
    let mut bitmaps = 0;
    for entry in fs::read_dir(&pack)? {
        let path = entry?.path();
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("pack") => {
                packs += 1;
                let idx = path.with_extension("idx");
                checked(&path, b"PACK\0\0\0\x02", hash)?;
                checked(&idx, b"\xfftOc\0\0\0\x02", hash)?;
                if reverse_index {
                    checked(&path.with_extension("rev"), b"RIDX", hash)?;
                }
                c(root, &["verify-pack", idx.to_str().ok_or("index path")?])?;
            }
            Some("bitmap") => {
                bitmaps += 1;
                let bitmap = checked(&path, b"BITM\0\x01", hash)?;
                let width = hash.digest(&[]).len();
                assert_eq!(&bitmap[12..12 + width], &midx[midx.len() - width..]);
            }
            _ => {}
        }
    }
    assert!(packs > 0);
    assert_eq!(bitmaps, 1);
    c(root, &["multi-pack-index", "verify"])?;
    c(root, &["commit-graph", "verify"])?;
    c(root, &["rev-list", "--test-bitmap", "HEAD"])?;
    let count = compare(
        root,
        &[
            "rev-list",
            "--use-bitmap-index",
            "--objects",
            "--count",
            "--all",
        ],
    )?;
    assert_eq!(
        count,
        rust(
            root,
            &[
                "rev-list",
                "--no-use-bitmap-index",
                "--objects",
                "--count",
                "--all"
            ]
        )?
    );
    history(root)
}

#[test]
fn porcelain_and_repack_ping_pong() -> Result {
    layouts(|root, hash, backend| {
        init(rust, root, hash, backend)?;
        check_refs(&root.join(".git"), hash, backend)?;
        rust(root, &["branch", "topic"])?;
        rust(root, &["tag", "start"])?;
        let linked = root.with_file_name("linked");
        let dest = linked.to_str().ok_or("worktree path")?;
        rust(root, &["worktree", "add", dest, "topic"])?;
        commit(c, &linked, "topic-change")?;
        rust(root, &["worktree", "remove", dest])?;
        commit(rust, root, "main-change")?;
        rust(root, &["switch", "topic"])?;
        rust(root, &["rebase", "main"])?;
        rust(root, &["switch", "main"])?;
        rust(root, &["merge", "--ff-only", "topic"])?;
        fs::write(root.join("base"), b"stashed\n")?;
        rust(root, &["stash", "push", "-m", "interop"])?;
        assert_eq!(c(root, &["show", "refs/stash:base"])?, b"stashed\n");
        rust(root, &["stash", "pop"])?;
        c(root, &["commit", "-am", "restored"])?;
        c(root, &["switch", "topic"])?;
        commit(c, root, "other")?;
        c(root, &["switch", "main"])?;
        c(root, &["merge", "-m", "join", "topic"])?;
        c(root, &["repack", "-ad"])?;
        commit(rust, root, "after-pack")?;
        rust(root, REPACK)?;
        rust(root, GRAPH)?;
        verify_storage(root, hash, false)?;
        commit(c, root, "after-graph")?;
        c(root, &["config", "pack.writeReverseIndex", "true"])?;
        c(root, REPACK)?;
        c(root, GRAPH)?;
        verify_storage(root, hash, true)?;
        c(root, &["gc"])?;
        check_refs(&root.join(".git"), hash, backend)?;
        history(root)?;
        commit(rust, root, "after-gc")?;
        rust(root, &["gc"])?;
        history(root)
    })
}

fn graph_chunk<'a>(graph: &'a [u8], id: &[u8; 4]) -> Result<&'a [u8]> {
    let offset = |word: &[u8]| -> Result<usize> {
        Ok(usize::try_from(u64::from_be_bytes(word.try_into()?))?)
    };
    for i in 0..usize::from(graph[6]) {
        let row = &graph[8 + i * 12..];
        if &row[..4] == id {
            return Ok(&graph[offset(&row[4..12])?..offset(&row[16..24])?]);
        }
    }
    Err(format!("missing {id:?}").into())
}

#[test]
fn changed_path_filters_match_git() -> Result {
    layouts(|root, hash, backend| {
        init(c, root, hash, backend)?;
        fs::create_dir_all(root.join("nested/sub"))?;
        for name in ["nested/sub/one", "nested/sub/two", "nested/écho", "file"] {
            commit(c, root, name)?;
        }
        c(root, &["rm", "nested/sub/one"])?;
        c(root, &["commit", "-qm", "deleted"])?;
        c(root, &["commit", "--allow-empty", "-qm", "empty"])?;
        let path = root.join(".git/objects/info/commit-graph");
        rust(root, GRAPH)?;
        let native = checked(&path, b"CGPH", hash)?;
        c(root, &["commit-graph", "verify"])?;
        let history = c(
            root,
            &[
                "-c",
                "core.commitGraph=false",
                "log",
                "--format=%H",
                "--",
                "nested",
            ],
        )?;
        assert_eq!(history, c(root, &["log", "--format=%H", "--", "nested"])?);
        // Force an independent encode, never let Git reuse rgit's filters.
        fs::remove_file(&path)?;
        c(root, GRAPH)?;
        let control = checked(&path, b"CGPH", hash)?;
        assert_eq!(
            graph_chunk(&native, b"BIDX")?,
            graph_chunk(&control, b"BIDX")?
        );
        assert_eq!(
            graph_chunk(&native, b"BDAT")?,
            graph_chunk(&control, b"BDAT")?
        );
        // Also check explicit v2 parity when commitGraph.changedPathsVersion=2.
        c(root, &["config", "commitGraph.changedPathsVersion", "2"])?;
        fs::remove_file(&path)?;
        rust(root, GRAPH)?;
        let native_v2 = checked(&path, b"CGPH", hash)?;
        c(root, &["commit-graph", "verify"])?;
        fs::remove_file(&path)?;
        c(root, GRAPH)?;
        let control_v2 = checked(&path, b"CGPH", hash)?;
        assert_eq!(
            graph_chunk(&native_v2, b"BIDX")?,
            graph_chunk(&control_v2, b"BIDX")?
        );
        let expected = graph_chunk(&control_v2, b"BDAT")?;
        if expected[..4] == 2u32.to_be_bytes() {
            assert_eq!(graph_chunk(&native_v2, b"BDAT")?, expected);
        } else {
            eprintln!("SKIP BDAT byte comparison: Git wrote v1 filters");
        }
        Ok(())
    })
}

#[test]
fn prepared_git_transaction_blocks_rgit() -> Result {
    use std::io::{BufRead, BufReader};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    init(c, root, Hash::Sha1, "files")?;
    commit(c, root, "tip")?;
    let before = c(root, &["rev-parse", "HEAD"])?;
    let mut git = git_command(root)
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = git.stdin.take().ok_or("Git stdin")?;
    writeln!(input, "start\nupdate refs/heads/main HEAD~1\nprepare")?;
    let mut ack = String::new();
    let mut output = BufReader::new(git.stdout.as_mut().ok_or("Git stdout")?);
    output.read_line(&mut ack)?;
    output.read_line(&mut ack)?;
    assert_eq!(ack.replace("\r\n", "\n"), "start: ok\nprepare: ok\n");
    let args = ["update-ref", "refs/heads/main", "HEAD~1"];
    refused(
        &root.join(".git/refs/heads/main.lock"),
        &mut command(root, &args),
    )?;
    assert_eq!(c(root, &["rev-parse", "HEAD"])?, before);
    writeln!(input, "abort")?;
    drop(input);
    let result = proc::finish(git, Duration::from_secs(10))?;
    assert!(result.status.success(), "{result:?}");
    rust(root, &args)?;
    assert_ne!(c(root, &["rev-parse", "HEAD"])?, before);
    Ok(())
}

const MAIN: &str = "refs/heads/main.lock";
const PACKED: &str = "packed-refs.lock";
const TABLE: &str = "reftable/tables.list.lock";

fn lock_cases(test: impl Fn(&Path, &str, &[&str], &str) -> Result) -> Result {
    for (name, writer, point) in [
        ("index.lock", &["add", "base"][..], "add.index-locked"),
        (
            "HEAD.lock",
            &["symbolic-ref", "HEAD", "refs/heads/side"],
            "lock.acquired",
        ),
        (
            MAIN,
            &["update-ref", "refs/heads/main", "HEAD~1"],
            "update-ref.prepared",
        ),
        (
            PACKED,
            &["maintenance", "run", "--task=pack-refs"],
            "maintenance.refs-before-publish",
        ),
        (
            "config.lock",
            &["config", "interop.writer", "native"],
            "config.before-publish",
        ),
        (
            TABLE,
            &["update-ref", "refs/heads/main", "HEAD~1"],
            "update-ref.prepared",
        ),
    ] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let backend = if name == TABLE { "reftable" } else { "files" };
        if name == TABLE
            && !git_command(root)
                .args(["init", "--ref-format=reftable", "probe"])
                .output()?
                .status
                .success()
        {
            eprintln!("SKIP {TABLE}: Git lacks reftable");
            continue;
        }
        init(c, root, Hash::Sha1, backend)?;
        commit(c, root, "tip")?;
        c(root, &["branch", "side", "HEAD~1"])?;
        for key in [
            "core.filesRefLockTimeout",
            "core.packedRefsTimeout",
            "reftable.lockTimeout",
        ] {
            c(root, &["config", key, "0"])?;
        }
        fs::write(root.join("base"), b"working\n")?;
        eprintln!("contending for {name}");
        test(root, name, writer, point)?;
        assert!(!root.join(".git").join(name).exists());
        fsck(root)?;
    }
    Ok(())
}

fn refused(lock: &Path, contender: &mut Command) -> Result {
    let before = fs::read(lock)?;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    let inode = fs::metadata(lock)?.ino();
    contender.env("LC_ALL", "C");
    let output = proc::run_within(contender, Duration::from_secs(10))?;
    assert!(
        matches!(output.status.code(), Some(1..=255)),
        "{contender:?}: {output:?}"
    );
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(
        message.contains("lock") && !message.contains("panicked"),
        "{contender:?}: {message}"
    );
    assert_eq!(fs::read(lock)?, before);
    #[cfg(unix)]
    assert_eq!(fs::metadata(lock)?.ino(), inode);
    Ok(())
}

// Run a real process with an exclusive lock handle until the parent closes stdin.
// This also covers locks (config, index) with no C Git prepare/abort interface.
fn foreign_lock_holder(path: std::ffi::OsString) -> Result {
    let mut lock = fs::File::create_new(&path)?;
    lock.write_all(b"live foreign writer\n")?;
    fs::write("ready", b"ready")?;
    std::io::stdin().read_to_end(&mut Vec::new())?;
    drop(lock);
    fs::remove_file(path)?;
    Ok(())
}

struct Holder(Child);

impl Holder {
    fn start(root: &Path, name: &str) -> Result<Self> {
        let mut child = Self(
            Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "cgit_disk_lock_interop::rgit_preserves_live_foreign_locks",
                ])
                .current_dir(root)
                .env("RGIT_INTEROP_LOCK", root.join(".git").join(name))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()?,
        );
        let start = Instant::now();
        while !root.join("ready").exists() {
            assert!(
                child.0.try_wait()?.is_none() && start.elapsed() < Duration::from_secs(15),
                "holder never acquired {name}"
            );
            thread::sleep(Duration::from_millis(5));
        }
        fs::remove_file(root.join("ready"))?;
        Ok(child)
    }

    fn release(mut self) -> Result {
        assert!(self.0.try_wait()?.is_none());
        drop(self.0.stdin.take());
        assert!(self.0.wait()?.success());
        Ok(())
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn rgit_preserves_live_foreign_locks() -> Result {
    if let Some(path) = std::env::var_os("RGIT_INTEROP_LOCK") {
        return foreign_lock_holder(path);
    }
    lock_cases(|root, name, writer, _| {
        let holder = Holder::start(root, name)?;
        let lock = root.join(".git").join(name);
        let refs = c(root, REFS)?;
        let index = fs::read(root.join(".git/index"))?;
        let head = fs::read(root.join(".git/HEAD"))?;
        let config = fs::read(root.join(".git/config"))?;
        refused(&lock, &mut command(root, writer))?;
        assert_eq!(c(root, REFS)?, refs);
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(fs::read(root.join(".git/HEAD"))?, head);
        assert_eq!(fs::read(root.join(".git/config"))?, config);
        holder.release()?;
        rust(root, writer)?;
        Ok(())
    })
}

#[cfg(debug_assertions)]
#[test]
fn git_preserves_paused_rgit_locks() -> Result {
    use crate::lifecycle_support::crash::Paused;
    lock_cases(|root, name, writer, point| {
        let paused = Paused::spawn(&mut command(root, writer), point)?;
        let lock = root.join(".git").join(name);
        let git_args = match name {
            PACKED => &["pack-refs", "--all"][..],
            MAIN | TABLE => &["update-ref", "refs/heads/main", "side"],
            "config.lock" => &["config", "interop.writer", "git"],
            "HEAD.lock" => &["symbolic-ref", "HEAD", "refs/heads/main"],
            _ => writer,
        };
        refused(&lock, git_command(root).args(git_args))?;
        let output = paused.release()?;
        assert!(output.status.success(), "{output:?}");
        assert!(!lock.exists());
        c(root, git_args)?;
        Ok(())
    })
}

#[test]
fn symbolic_ref_observes_reftable_timeout() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    if !git_command(root)
        .args(["init", "-q", "--ref-format=reftable"])
        .output()?
        .status
        .success()
    {
        eprintln!("SKIP: Git lacks reftable");
        return Ok(());
    }
    c(root, &["config", "reftable.lockTimeout", "1400"])?;
    let holder = Holder::start(root, TABLE)?;
    let start = Instant::now();
    refused(
        &root.join(".git").join(TABLE),
        &mut command(root, &["symbolic-ref", "HEAD", "refs/heads/topic"]),
    )?;
    assert!(start.elapsed() >= Duration::from_millis(1400));
    holder.release()?;
    rust(root, &["symbolic-ref", "HEAD", "refs/heads/topic"])?;
    assert_eq!(c(root, &["symbolic-ref", "HEAD"])?, b"refs/heads/topic\n");
    Ok(())
}

#[test]
fn files_and_packed_ref_timeouts() -> Result {
    for (name, key) in [
        (MAIN, "core.filesRefLockTimeout"),
        (PACKED, "core.packedRefsTimeout"),
    ] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init(c, root, Hash::Sha1, "files")?;
        commit(c, root, "tip")?;
        let target = c(root, &["rev-parse", "HEAD~1"])?;
        let args = ["update-ref", "refs/heads/main", "HEAD~1"];
        let git_dir = root.join(".git");
        c(root, &["config", key, "240"])?;
        let holder = Holder::start(root, name)?;
        let start = Instant::now();
        refused(&git_dir.join(name), &mut command(root, &args))?;
        assert!(
            start.elapsed() >= Duration::from_millis(240),
            "{key} failed early"
        );
        // Synchronize on the earlier HEAD guard, so a slow process launch
        // cannot make a fail-fast implementation pass this test.
        c(root, &["config", key, "3000"])?;
        let mut child = proc::spawn_piped(&mut command(root, &args))?;
        let start = Instant::now();
        while !git_dir.join("HEAD.lock").exists() {
            assert!(
                child.try_wait()?.is_none() && start.elapsed() < Duration::from_secs(10),
                "writer exited before waiting on {name}"
            );
            thread::sleep(Duration::from_millis(5));
        }
        // Wait beyond the default for each family. A writer ignoring the
        // configured 3 s budget would already have exited.
        thread::sleep(Duration::from_millis(if name == PACKED {
            1200
        } else {
            200
        }));
        assert!(child.try_wait()?.is_none());
        holder.release()?;
        let out = proc::finish(child, Duration::from_secs(5))?;
        assert!(out.status.success(), "{key}: {out:?}");
        assert_eq!(c(root, &["rev-parse", "HEAD"])?, target);
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn no_prune_finishes_when_next_writer_takes_packed_lock() -> Result {
    use crate::lifecycle_support::crash::Paused;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    init(c, root, Hash::Sha1, "files")?;
    c(root, &["config", "core.packedRefsTimeout", "0"])?;
    let args = ["pack-refs", "--all", "--no-prune"];
    let paused = Paused::spawn(&mut command(root, &args), "maintenance.refs-after-publish")?;
    let holder = Holder::start(root, PACKED)?;
    let published = fs::read(root.join(".git/packed-refs"))?;
    let foreign = fs::read(root.join(".git").join(PACKED))?;
    let output = paused.release()?;
    assert!(output.status.success(), "{output:?}");
    // Repeating the completed operation has no publication or prune work.
    rust(root, &args)?;
    // The same image still requires a locked comparison before pruning.
    refused(
        &root.join(".git").join(PACKED),
        &mut command(root, &["pack-refs", "--all"]),
    )?;
    assert_eq!(fs::read(root.join(".git/packed-refs"))?, published);
    assert_eq!(fs::read(root.join(".git").join(PACKED))?, foreign);
    assert!(root.join(".git/refs/heads/main").is_file());
    holder.release()?;
    c(root, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn worktree_removal_excludes_live_guards_but_accepts_abandoned_ones() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    init(c, root, Hash::Sha1, "files")?;
    c(root, &["worktree", "add", "--detach", "linked"])?;
    let guard = root.join(".git/worktrees/linked/.guard-checkout-operation.rgit");
    let owner = fs::File::create_new(&guard)?;
    owner.try_lock()?;
    let args = ["worktree", "remove", "--force", "linked"];
    assert!(!command(root, &args).output()?.status.success());
    assert!(guard.exists() && root.join("linked/base").exists());
    owner.unlock()?;
    drop(owner);
    rust(root, &args)?;
    assert!(!guard.exists() && !root.join("linked").exists());
    Ok(())
}

#[test]
fn worktree_head_contention_discards_tracked_lockfile_stage() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    init(c, root, Hash::Sha1, "files")?;
    fs::write(root.join("Cargo.lock"), b"tracked")?;
    c(root, &["add", "Cargo.lock"])?;
    c(root, &["commit", "-qm", "track lockfile"])?;
    let holder = Holder::start(root, "HEAD.lock")?;
    refused(
        &root.join(".git/HEAD.lock"),
        &mut command(root, &["worktree", "add", "--detach", "linked"]),
    )?;
    for parent in [root.to_path_buf(), root.join(".git")] {
        for entry in fs::read_dir(parent)? {
            assert!(
                !entry?
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".rgit-wt-")
            );
        }
    }
    assert!(!root.join("linked").exists());
    holder.release()
}
