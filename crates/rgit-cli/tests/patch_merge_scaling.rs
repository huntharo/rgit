//! `apply` and `merge` at repository scale (PWR-1001).
//!
//! C Git is the oracle for every result. Work is counted, never timed.
use crate::support::{Result, git, git_command, rgit_subprocess};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

type Files = BTreeMap<String, (&'static str, Vec<u8>)>;

const GITLESS: [&str; 2] = ["GIT_CONFIG_NOSYSTEM", "GIT_ATTR_NOSYSTEM"];

/// Run `program` with the environment of the C Git fixtures.
fn run(program: &str, root: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut command = Command::new(program);
    command.current_dir(root).args(args);
    for (key, value) in git_command(root).get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    for key in GITLESS {
        command.env(key, "1");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing stdin")?;
    let input = input.to_vec();
    // The child may refuse before it reads everything.
    let writer = std::thread::spawn(move || drop(stdin.write_all(&input)));
    let output = child.wait_with_output()?;
    writer.join().map_err(|_| "stdin writer panicked")?;
    Ok(output)
}

fn text(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?
        .trim_end()
        .to_owned())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");

/// Every file below `root` outside `.git`, with its type, mode and bytes.
/// Directories are left out: C Git also removes the ones that become empty.
fn listing(root: &Path) -> Result<BTreeMap<String, (String, Vec<u8>)>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let name = path
                .strip_prefix(root)?
                .to_str()
                .ok_or("path encoding")?
                .replace('\\', "/");
            if name == ".git" {
                continue;
            }
            let meta = fs::symlink_metadata(&path)?;
            let (kind, data) = if meta.is_symlink() {
                let target = fs::read_link(&path)?;
                (
                    "link".to_owned(),
                    target.to_str().ok_or("link encoding")?.into(),
                )
            } else if meta.is_dir() {
                pending.push(path);
                continue;
            } else {
                (permissions(&meta), fs::read(&path)?)
            };
            found.insert(name, (kind, data));
        }
    }
    Ok(found)
}

#[cfg(unix)]
fn permissions(meta: &fs::Metadata) -> String {
    use std::os::unix::fs::PermissionsExt;
    format!("{:o}", meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn permissions(_: &fs::Metadata) -> String {
    "file".to_owned()
}

/// Loose object names, to show that a command wrote none.
fn loose(root: &Path) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for shard in fs::read_dir(root.join(".git/objects"))? {
        let shard = shard?;
        let prefix = shard.file_name().into_string().map_err(|_| "shard name")?;
        if prefix.len() == 2 {
            for entry in fs::read_dir(shard.path())? {
                let name = entry?.file_name().into_string();
                names.insert(prefix.clone() + &name.map_err(|_| "object name")?);
            }
        }
    }
    Ok(names)
}

fn no_leftovers(root: &Path) -> Result {
    for entry in fs::read_dir(root.join(".git"))? {
        let name = entry?.file_name().into_string().map_err(|_| "name")?;
        assert!(
            !name.starts_with("rgit-apply")
                && !name.contains(".guard-")
                && !name.ends_with(".lock"),
            "left {name}"
        );
    }
    for path in listing(root)?.keys() {
        assert!(!path.contains(".rgit-checkout-"), "left {path}");
    }
    Ok(())
}

/// A repository with one commit per entry of `trees`, all on top of the
/// first, on branches `b0`, `b1`, …
fn forks(hash: &str, trees: &[&Files]) -> Result<tempfile::TempDir> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "b0", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    let mut stream = Vec::new();
    for (i, files) in trees.iter().enumerate() {
        write!(
            stream,
            "commit refs/heads/b{i}\nmark :{}\ncommitter Test <test@example.invalid> {} +0000\ndata 2\nb{i}\n",
            i + 1,
            1_700_000_000 + i
        )?;
        if i > 0 {
            writeln!(stream, "from :1")?;
        }
        writeln!(stream, "deleteall")?;
        for (path, (mode, data)) in *files {
            write!(stream, "M {mode} inline {path}\ndata {}\n", data.len())?;
            stream.extend_from_slice(data);
            stream.push(b'\n');
        }
    }
    let import = run("git", root, &["fast-import", "--quiet"], &stream)?;
    assert!(import.status.success(), "{import:?}");
    git(root, &["checkout", "-qf", "b0"])?;
    Ok(temp)
}

fn file(data: impl Into<Vec<u8>>) -> (&'static str, Vec<u8>) {
    ("100644", data.into())
}

#[test]
fn switch_caches_reused_directories_and_their_descendants() -> Result {
    let base: Files = [
        ("kept/nested/file".into(), file("same\n")),
        ("sibling".into(), file("before\n")),
    ]
    .into();
    let mut next = base.clone();
    next.insert("sibling".into(), file("after\n"));
    for hash in ["sha1", "sha256"] {
        let temp = forks(hash, &[&base, &next, &next])?;
        let root = temp.path();
        // First reuse just kept/, then the entire root. Inspect the index
        // before Git's write-tree can fill in any missing cache entries.
        for branch in ["b1", "b2"] {
            let out = rgit_subprocess(root, &["switch", branch])?;
            assert!(out.status.success(), "{branch}: {out:?}");
            let index = hex(&fs::read(root.join(".git/index"))?);
            for tree in ["b1^{tree}", "b1:kept", "b1:kept/nested"] {
                let id = text(root, &["rev-parse", tree])?;
                assert!(index.contains(&id), "{hash} {branch} missing {tree}");
            }
            assert_eq!(
                text(root, &["write-tree"])?,
                text(root, &["rev-parse", "b1^{tree}"])?
            );
        }
    }
    Ok(())
}

/// The counted I/O of one command: directory scans, opens and stats.
#[cfg(debug_assertions)]
fn io_work(root: &Path, args: &[&str], input: &[u8]) -> Result<[usize; 3]> {
    let mut command = Command::new(RGIT);
    command
        .current_dir(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("RGIT_TEST_COUNT_IO", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(input)?;
    let output = child.wait_with_output()?;
    assert!(output.status.success(), "{output:?}");
    let mut counts = [0; 3];
    for line in String::from_utf8(output.stderr)?.lines() {
        if let Some((op, weight)) = line
            .strip_prefix("rgit-test-io ")
            .and_then(|record| record.split_once(' '))
        {
            let slot = match op {
                "scan" => 0,
                "open_read" => 1,
                "lstat" => 2,
                _ => continue,
            };
            counts[slot] += weight.parse::<usize>()?;
        }
    }
    Ok(counts)
}

/// A patch costs what it touches, however many files are tracked.
#[cfg(debug_assertions)]
#[test]
fn apply_work_follows_the_patch_not_the_repository() -> Result {
    let measure = |tracked: usize, touched: usize| -> Result<[usize; 3]> {
        let mut base = Files::new();
        for i in 0..tracked {
            let name = format!("d{:02}/f{i:05}", i % 16);
            base.insert(name, file(format!("line {i}\nmiddle\nend\n")));
        }
        let mut next = base.clone();
        for i in 0..touched {
            let name = format!("d{:02}/f{i:05}", i % 16);
            next.insert(name, file(format!("line {i}\nchanged\nend\n")));
        }
        let temp = forks("sha1", &[&base, &next])?;
        let root = temp.path();
        let patch = git(root, &["diff", "--binary", "--full-index", "b0", "b1"])?.stdout;
        let work = io_work(root, &["apply"], &patch)?;
        assert!(git(root, &["diff", "--stat", "b1"])?.stdout.is_empty());
        no_leftovers(root)?;
        Ok(work)
    };
    // Enough objects to stay above fast-import's small-pack threshold.
    let sizes = [128, 512, 2048];
    let mut per_patch = Vec::new();
    for touched in [1, 32] {
        let work = sizes
            .into_iter()
            .map(|tracked| measure(tracked, touched))
            .collect::<Result<Vec<_>>>()?;
        eprintln!("apply {touched} files [scans, opens, stats] {work:?}");
        assert!(work.iter().all(|counts| *counts == work[0]), "{work:?}");
        per_patch.push(work[0]);
    }
    let [small, large] = per_patch[..] else {
        return Err("missing sample".into());
    };
    for (small, large) in small.into_iter().zip(large) {
        // A constant number of operations for each additional file.
        assert!(large <= small + 31 * 24, "{small} -> {large}");
    }
    Ok(())
}

/// C Git never opens the index to patch the worktree. Neither its state nor
/// its damage may matter, and it has to stay byte for byte the same.
#[test]
fn worktree_apply_ignores_the_index() -> Result {
    type Prepare = fn(&Path) -> Result;
    let states: [(&str, Prepare); 7] = [
        ("clean", |_| Ok(())),
        ("missing", |root| {
            Ok(fs::remove_file(root.join(".git/index"))?)
        }),
        ("damaged", |root| {
            Ok(fs::write(root.join(".git/index"), b"DIRC not an index")?)
        }),
        ("staged elsewhere", |root| {
            fs::write(root.join("a/one"), "staged\n")?;
            git(root, &["add", "a/one"])?;
            git(root, &["show", "b0:a/one"])
                .and_then(|old| Ok(fs::write(root.join("a/one"), old.stdout)?))
        }),
        ("unmerged", |root| {
            let id = String::from_utf8(git(root, &["rev-parse", "b0:a/one"])?.stdout)?;
            let id = id.trim();
            let rows = format!(
                "0 {} 0\ta/one\n100644 {id} 1\ta/one\n100644 {id} 2\ta/one\n",
                "0".repeat(id.len())
            );
            let out = run(
                "git",
                root,
                &["update-index", "--index-info"],
                rows.as_bytes(),
            )?;
            assert!(out.status.success());
            Ok(())
        }),
        ("hidden", |root| {
            git(root, &["update-index", "--assume-unchanged", "a/one"])?;
            git(root, &["update-index", "--skip-worktree", "a/two"]).map(drop)
        }),
        ("attributes", |root| {
            // Attributes that exist only in the index do not apply.
            fs::write(root.join(".gitattributes"), "* text eol=crlf\n")?;
            git(root, &["add", ".gitattributes"])?;
            Ok(fs::remove_file(root.join(".gitattributes"))?)
        }),
    ];
    let body = |name: &str| -> String { (0..12).map(|i| format!("{name} {i}\n")).collect() };
    let mut base = Files::new();
    for name in ["a/one", "a/two", "a/gone", "b/three"] {
        base.insert(name.into(), file(body(name)));
    }
    let mut next = base.clone();
    next.remove("a/gone");
    next.insert(
        "a/one".into(),
        file(body("a/one").replace("one 5", "one V")),
    );
    next.insert("a/two".into(), ("100755", body("a/two").into()));
    next.insert("c/new".into(), file("new\n"));
    let three = next.remove("b/three").ok_or("missing file")?;
    next.insert("b/moved".into(), three);
    for hash in ["sha1", "sha256"] {
        for (state, prepare) in states {
            let mut results = Vec::new();
            for program in ["git", RGIT] {
                let temp = forks(hash, &[&base, &next])?;
                let root = temp.path();
                let patch = git(root, &["diff", "-M", "--binary", "b0", "b1"])?.stdout;
                prepare(root)?;
                let index = fs::read(root.join(".git/index")).ok();
                let objects = loose(root)?;
                let mut seen = Vec::new();
                for args in [
                    &["apply", "--check"][..],
                    &["apply"],
                    &["apply", "-R", "--check"],
                    &["apply", "-R"],
                ] {
                    let out = run(program, root, args, &patch)?;
                    assert!(out.status.success(), "{program} {state} {args:?} {out:?}");
                    seen.push(listing(root)?);
                }
                assert_eq!(fs::read(root.join(".git/index")).ok(), index, "{state}");
                assert_eq!(loose(root)?, objects, "{program} {state} wrote objects");
                no_leftovers(root)?;
                results.push(seen);
            }
            assert_eq!(results[0], results[1], "{hash} {state}");
        }
    }
    Ok(())
}

#[test]
fn apply_with_untrusted_executable_bits_matches_git() -> Result {
    let base: Files = [
        ("tool".into(), ("100755", b"before\n".to_vec())),
        ("other".into(), file("old\n")),
    ]
    .into();
    let next: Files = [
        ("tool".into(), file("after\n")),
        ("other".into(), ("100755", b"new\n".to_vec())),
    ]
    .into();
    for options in [&[][..], &["--index"], &["--cached"]] {
        let mut results = Vec::new();
        for program in ["git", RGIT] {
            let temp = forks("sha1", &[&base, &next])?;
            let root = temp.path();
            git(root, &["config", "core.fileMode", "false"])?;
            // A plain worktree file with an executable entry in the index,
            // even on a filesystem that can store the executable bit.
            fs::remove_file(root.join("tool"))?;
            fs::write(root.join("tool"), "before\n")?;
            git(root, &["update-index", "--refresh"])?;
            let patch = git(root, &["diff", "b0", "b1"])?.stdout;
            let mut seen = Vec::new();
            for flags in [&["--check"][..], &[], &["-R", "--check"], &["-R"]] {
                let args = [&["apply"][..], options, flags].concat();
                let out = run(program, root, &args, &patch)?;
                assert!(out.status.success(), "{program} {args:?} {out:?}");
                seen.push((listing(root)?, git(root, &["ls-files", "-s"])?.stdout));
            }
            no_leftovers(root)?;
            results.push(seen);
        }
        assert_eq!(results[0], results[1], "{options:?}");
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn an_executable_patch_recovers_before_index_publication() -> Result {
    let base: Files = [("tool".into(), file("before\n"))].into();
    let next: Files = [("tool".into(), ("100755", b"after\n".to_vec()))].into();
    let temp = forks("sha1", &[&base, &next])?;
    let root = temp.path();
    git(root, &["config", "core.fileMode", "false"])?;
    let patch = git(root, &["diff", "b0", "b1"])?.stdout;
    fs::write(root.join(".git/patch"), patch)?;
    let index = fs::read(root.join(".git/index"))?;
    let stopped = Command::new(RGIT)
        .current_dir(root)
        .env("RGIT_FAILPOINT", "apply.worktree-published:error")
        .args(["apply", "--index", ".git/patch"])
        .output()?;
    assert_eq!(stopped.status.code(), Some(128), "{stopped:?}");
    assert!(root.join(".git/rgit-apply").is_file());
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(fs::read(root.join("tool"))?, b"after\n");
    let recovered = run(RGIT, root, &["apply"], b"")?;
    assert!(recovered.status.success(), "{recovered:?}");
    assert_eq!(
        text(root, &["write-tree"])?,
        text(root, &["rev-parse", "b1^{tree}"])?
    );
    no_leftovers(root)
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_apply_recovers_a_streamed_private_image() -> Result {
    // Above the direct-write threshold but below the buffer flush threshold.
    let large = "line\n".repeat(30 * 1024);
    let base: Files = [
        ("a".into(), file("original\n")),
        ("b".into(), file("old\n")),
    ]
    .into();
    let next: Files = [
        ("a".into(), file(large.as_bytes())),
        ("b".into(), file("new\n")),
    ]
    .into();
    let temp = forks("sha1", &[&base, &next])?;
    let root = temp.path();
    fs::write(
        root.join(".git/patch"),
        git(root, &["diff", "b0", "b1"])?.stdout,
    )?;
    let stopped = Command::new(RGIT)
        .current_dir(root)
        .env("RGIT_FAILPOINT", "apply.journal-published:error")
        .args(["apply", ".git/patch"])
        .output()?;
    assert_eq!(stopped.status.code(), Some(128), "{stopped:?}");
    assert!(root.join(".git/rgit-apply").is_file());
    assert_eq!(fs::read(root.join("a"))?, b"original\n");
    let recovered = run(RGIT, root, &["apply"], b"")?;
    assert!(recovered.status.success(), "{recovered:?}");
    assert_eq!(fs::read(root.join("a"))?, large.as_bytes());
    assert_eq!(fs::read(root.join("b"))?, b"new\n");
    no_leftovers(root)
}

#[test]
fn apply_rechecks_redirects_after_discovery() -> Result {
    let base: Files = [("a".into(), file("old\n"))].into();
    let next: Files = [("a".into(), file("new\n"))].into();
    for common in [true, false] {
        let temp = forks("sha1", &[&base, &next])?;
        let root = temp.path();
        let other = forks("sha1", &[&base])?;
        let repo = rgit_core::Repository::discover(root)?;
        let patch = git(root, &["diff", "b0", "b1"])?.stdout;
        let patches = rgit_core::patch_exchange::parse(&patch, 1, false)?;
        let target = rgit_core::write::ApplyTarget::Worktree;
        repo.apply_patches(&patches, target, true)?;
        if common {
            fs::write(
                root.join(".git/commondir"),
                format!("{}\n", other.path().join(".git").display()),
            )?;
        } else {
            git(
                root,
                &[
                    "config",
                    "core.worktree",
                    other.path().to_str().ok_or("path")?,
                ],
            )?;
        }
        assert!(
            repo.apply_patches(&patches, target, false).is_err(),
            "commondir={common}"
        );
        for dir in [root, other.path()] {
            assert_eq!(fs::read(dir.join("a"))?, b"old\n");
            no_leftovers(dir)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn bulk_apply_bounds_open_directories() -> Result {
    let next: Files = (0..100)
        .flat_map(|d| (0..16).map(move |i| (format!("d{d}/f{i}"), file("x\n"))))
        .collect();
    for interrupted in [false, true] {
        if interrupted && !cfg!(debug_assertions) {
            continue;
        }
        let temp = forks("sha1", &[&Files::new(), &next])?;
        let root = temp.path();
        fs::write(
            root.join(".git/patch"),
            git(root, &["diff", "b0", "b1"])?.stdout,
        )?;
        if interrupted {
            let stopped = Command::new(RGIT)
                .current_dir(root)
                .env("RGIT_FAILPOINT", "apply.journal-published:error")
                .args(["apply", ".git/patch"])
                .output()?;
            assert_eq!(stopped.status.code(), Some(128), "{stopped:?}");
            assert!(root.join(".git/rgit-apply").is_file());
        }
        // Only the child gets the low limit. A handle per directory would exhaust it.
        let out = Command::new("sh")
            .current_dir(root)
            .args(["-c", r#"ulimit -n 80 && exec "$@""#, "apply", RGIT, "apply"])
            .args((!interrupted).then_some(".git/patch"))
            .output()?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(listing(root)?.len(), next.len());
        git(root, &["add", "-A"])?;
        assert_eq!(
            text(root, &["write-tree"])?,
            text(root, &["rev-parse", "b1^{tree}"])?
        );
        no_leftovers(root)?;
    }
    Ok(())
}

/// Many files at once take the parallel parser, the parallel creation and the
/// private directories. The result must be what one file at a time gives.
#[test]
fn bulk_creation_matches_git() -> Result {
    let mut base = Files::new();
    base.insert("kept/old".into(), file("old\n"));
    base.insert("kept/edited".into(), file("a\nb\nc\n"));
    base.insert("gone/file".into(), file("gone\n"));
    let mut next = base.clone();
    next.remove("gone/file");
    next.insert("kept/edited".into(), file("a\nB\nc\n"));
    // One source file is about 30 KiB, so this is more than 1 MiB of patch.
    for i in 0..64_usize {
        let lines: String = (0..700)
            .map(|line| {
                format!(
                    "\tstatement({i}, {line}); /* {} */\n",
                    "x".repeat(line % 40)
                )
            })
            .collect();
        next.insert(format!("tree/{}/{}/f{i}.c", i % 3, i % 5), file(lines));
    }
    for i in 0..20 {
        next.insert(format!("kept/new{i:02}"), file(format!("new {i}\n")));
        next.insert(
            format!("tools/{i:02}.sh"),
            ("100755", b"#!/bin/sh\n".into()),
        );
        next.insert(format!("text/{i:02}.txt"), file("one\ntwo\n"));
    }
    next.insert("tree/empty".into(), file(""));
    next.insert("tree/partial".into(), file("no newline at the end"));
    next.insert("tree/blank".into(), file("\n\n  \n\t\n"));
    next.insert("tree/data".into(), file((0..=255).collect::<Vec<u8>>()));
    if cfg!(unix) {
        next.insert("tree/link".into(), ("120000", b"0/0/f0.c".into()));
        next.insert("linked".into(), ("120000", b"missing".into()));
    }
    for hash in ["sha1", "sha256"] {
        for attributes in ["", "*.txt text eol=crlf\n*.c -text\n"] {
            let mut results = Vec::new();
            for program in ["git", RGIT] {
                let temp = forks(hash, &[&base, &next])?;
                let root = temp.path();
                let patch = git(root, &["diff", "--binary", "b0", "b1"])?.stdout;
                assert!(patch.len() > 1024 * 1024);
                if !attributes.is_empty() {
                    fs::create_dir_all(root.join(".git/info"))?;
                    fs::write(root.join(".git/info/attributes"), attributes)?;
                }
                let objects = loose(root)?;
                let out = run(program, root, &["apply", "--whitespace=nowarn"], &patch)?;
                assert!(out.status.success(), "{program} {out:?}");
                let applied = listing(root)?;
                assert_eq!(loose(root)?, objects, "{program} wrote objects");
                let out = run(
                    program,
                    root,
                    &["apply", "-R", "--whitespace=nowarn"],
                    &patch,
                )?;
                assert!(out.status.success(), "{program} {out:?}");
                no_leftovers(root)?;
                results.push((applied, listing(root)?));
            }
            assert_eq!(results[0], results[1], "{hash} {attributes:?}");
        }
    }
    Ok(())
}

/// A patch that cannot apply leaves every file alone, also when its
/// directories would have been built aside.
#[test]
fn a_refused_bulk_patch_changes_nothing() -> Result {
    let mut base = Files::new();
    base.insert("last".into(), file("a\nb\nc\n"));
    let mut next = base.clone();
    for i in 0..40 {
        next.insert(format!("dir/f{i:02}"), file(format!("{i}\n")));
    }
    next.insert("last".into(), file("a\nB\nc\n"));
    let temp = forks("sha1", &[&base, &next])?;
    let root = temp.path();
    let patch = git(root, &["diff", "--binary", "b0", "b1"])?.stdout;
    for obstacle in ["last", "dir/f39", "dir"] {
        git(root, &["checkout", "-qf", "b0"])?;
        git(root, &["clean", "-fdxq"])?;
        let path = root.join(obstacle);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, "in the way\n")?;
        let before = listing(root)?;
        let out = run(RGIT, root, &["apply"], &patch)?;
        assert!(!out.status.success(), "{obstacle}");
        assert_eq!(listing(root)?, before, "{obstacle}");
        let out = run("git", root, &["apply"], &patch)?;
        if cfg!(windows) && obstacle == "dir" {
            // Git for Windows 2.56.1.windows.2 reports success and edits
            // last even though the file named dir blocks all 40 creations.
            assert!(out.status.success(), "{obstacle}: {out:?}");
            assert_eq!(fs::read(&path)?, b"in the way\n");
            assert_eq!(fs::read(root.join("last"))?, b"a\nB\nc\n");
        } else {
            assert!(!out.status.success(), "{obstacle}: {out:?}");
        }
        no_leftovers(root)?;
    }
    Ok(())
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % limit
    }

    fn body(&mut self) -> Vec<u8> {
        let lines = 8 + self.below(12);
        (0..lines)
            .flat_map(|i| format!("line {i} {:08x}\n", self.below(1 << 30)).into_bytes())
            .collect()
    }

    /// Replace about one line in `rate`, or none for a rate of zero.
    fn edited(&mut self, body: &[u8], rate: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for line in body.split_inclusive(|&byte| byte == b'\n') {
            if rate > 0 && self.below(rate) == 0 {
                out.extend(format!("edit {:08x}\n", self.below(1 << 30)).into_bytes());
            } else {
                out.extend_from_slice(line);
            }
        }
        out
    }

    fn pick(&mut self, files: &Files) -> Option<String> {
        let at = self.below(files.len().max(1));
        files.keys().nth(at).cloned()
    }

    fn side(&mut self, base: &Files) -> Files {
        let mut files = base.clone();
        if self.below(2) == 0
            && let Some(path) = self.pick(&files)
            && let Some((dir, _)) = path.rsplit_once('/')
        {
            // Move a whole directory, sometimes with edits.
            let (from, to) = (format!("{dir}/"), format!("moved{}/", self.below(3)));
            let rate = [0, 0, 9][self.below(3)];
            let names: Vec<_> = files
                .keys()
                .filter(|p| p.starts_with(&from))
                .cloned()
                .collect();
            for name in names {
                if let Some((mode, body)) = files.remove(&name) {
                    let to = name.replacen(&from, &to, 1);
                    files.insert(to, (mode, self.edited(&body, rate)));
                }
            }
        }
        for _ in 0..1 + self.below(5) {
            let Some(path) = self.pick(&files) else { break };
            match self.below(5) {
                0 | 1 => {
                    if let Some(entry) = files.get(&path).cloned() {
                        files.insert(path, (entry.0, self.edited(&entry.1, 6)));
                    }
                }
                2 => {
                    let to = format!("{}/r{}", ["a", "b", "x"][self.below(3)], self.below(6));
                    let rate = [0, 9, 5][self.below(3)];
                    if !files.contains_key(&to)
                        && let Some((mode, body)) = files.remove(&path)
                    {
                        files.insert(to, (mode, self.edited(&body, rate)));
                    }
                }
                3 => drop(files.remove(&path)),
                _ => {
                    let to = format!("{}/n{}", ["a", "b", "q"][self.below(3)], self.below(6));
                    let body = self.body();
                    files.insert(to, file(body));
                }
            }
        }
        files
    }
}

/// Renames whose source the other side left alone are not looked for. That
/// may never change a merge: compare exit status, index and worktree.
#[test]
fn merges_with_renames_match_git() -> Result {
    let mut kinds = [0; 2];
    for seed in 1..=48_u64 {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut base = Files::new();
        for i in 0..4 + random.below(10) {
            let dir = ["a", "a/deep", "b", "c/d"][random.below(4)];
            let body = random.body();
            base.insert(format!("{dir}/f{i}"), file(body));
        }
        let (left, right) = (random.side(&base), random.side(&base));
        let hash = if seed % 4 == 0 { "sha256" } else { "sha1" };
        let mut results = Vec::new();
        for program in ["git", RGIT] {
            let temp = forks(hash, &[&base, &left, &right])?;
            let root = temp.path();
            git(root, &["config", "merge.directoryRenames", "false"])?;
            git(root, &["checkout", "-qf", "b1"])?;
            let out = run(
                program,
                root,
                &["merge", "--no-ff", "--no-commit", "b2"],
                b"",
            )?;
            let index = git(root, &["ls-files", "-s"])?.stdout;
            results.push((out.status.code(), String::from_utf8(index)?, listing(root)?));
        }
        kinds[usize::from(results[0].0 != Some(0))] += 1;
        assert_eq!(results[0], results[1], "seed {seed}");
    }
    eprintln!("merges [clean, conflicted] {kinds:?}");
    assert!(kinds.iter().all(|&count| count >= 8), "{kinds:?}");
    Ok(())
}

// Reduced from virtual merge-base seeds 57 and 70. The content conflicts,
// but only the incoming side changed the executable bit.
#[test]
fn binary_conflict_keeps_our_bytes_and_the_merged_mode() -> Result {
    for (old, new) in [("100644", "100755"), ("100755", "100644")] {
        let tree = |mode, byte| -> Files { [("bin".into(), (mode, vec![0, byte]))].into() };
        let base = tree(old, b'O');
        let ours = tree(old, b'L');
        let theirs = tree(new, b'R');
        let mut results = Vec::new();
        for program in ["git", RGIT] {
            let temp = forks("sha1", &[&base, &ours, &theirs])?;
            let root = temp.path();
            git(root, &["checkout", "-qf", "b1"])?;
            let mt = run(
                program,
                root,
                &["merge-tree", "--write-tree", "--no-messages", "b1", "b2"],
                b"",
            )?;
            assert_eq!(mt.status.code(), Some(1), "{program} {mt:?}");
            let out = run(program, root, &["merge", "--no-commit", "b2"], b"")?;
            assert_eq!(out.status.code(), Some(1), "{program} {out:?}");
            results.push((
                listing(root)?,
                git(root, &["ls-files", "-u"])?.stdout,
                String::from_utf8(mt.stdout)?,
            ));
        }
        assert_eq!(results[0], results[1], "{old} -> {new}");
    }
    Ok(())
}

/// A failpoint that never fires keeps every step in one thread. Its result
/// has to be the parallel one, down to conflict files and modes.
#[test]
fn parallel_and_sequential_merges_agree() -> Result {
    let body = |i: usize, tag: &str| -> Vec<u8> {
        (0..30)
            .map(|line| {
                if line == 11 {
                    format!("{tag} {i}\n")
                } else {
                    format!("{i} {line}\n")
                }
            })
            .collect::<String>()
            .into_bytes()
    };
    let mut base = Files::new();
    for i in 0..5000 {
        base.insert(
            format!("s{:02}/t{}/f{i:04}", i % 40, i % 3),
            file(body(i, "base")),
        );
    }
    base.insert("crlf.txt".into(), file("one\ntwo\n"));
    base.insert(".gitattributes".into(), file("*.txt text eol=crlf\n"));
    let (mut left, mut right) = (base.clone(), base.clone());
    for i in 0..700 {
        let name = format!("s{:02}/t{}/f{i:04}", i % 40, i % 3);
        match i % 7 {
            0 => drop(right.remove(&name)),
            1 => drop(right.insert(name, ("100755", body(i, "base")))),
            2 if i % 5 == 0 => {
                left.insert(name.clone(), file(body(i, "left")));
                right.insert(name, file(body(i, "right")));
            }
            3 => drop(left.insert(name, file(body(i, "left")))),
            _ => drop(right.insert(name, file(body(i, "right")))),
        }
    }
    for i in 0..60 {
        right.insert(format!("fresh/{}/n{i}", i % 4), file(body(i, "new")));
    }
    right.insert("crlf.txt".into(), file("one\n2\n"));
    if cfg!(unix) {
        right.insert("fresh/link".into(), ("120000", b"../crlf.txt".into()));
    }
    let run_merge = |program: &str, sequential: bool| -> Result<_> {
        let temp = forks("sha1", &[&base, &left, &right])?;
        let root = temp.path();
        git(root, &["checkout", "-qf", "b1"])?;
        git(root, &["repack", "-adq"])?;
        let args = ["merge", "--no-ff", "--no-commit", "b2"];
        let out = if sequential {
            let mut command = Command::new(program);
            command.current_dir(root).args(args);
            for (key, value) in git_command(root).get_envs() {
                if let Some(value) = value {
                    command.env(key, value);
                }
            }
            command.env("RGIT_FAILPOINT", "never.fires").output()?
        } else {
            run(program, root, &args, b"")?
        };
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        // The refreshed index has to be usable as it is.
        let refreshed = git(root, &["diff-files", "--name-only", "--diff-filter=M"])?.stdout;
        let index = git(root, &["ls-files", "-s"])?.stdout;
        Ok((refreshed, index, listing(root)?))
    };
    let parallel = run_merge(RGIT, false)?;
    assert!(
        parallel == run_merge(RGIT, true)?,
        "sequential merge differs"
    );
    assert!(parallel == run_merge("git", false)?, "C Git merge differs");
    Ok(())
}

fn word(data: &[u8], at: usize) -> Result<usize> {
    Ok(u32::from_be_bytes(data[at..at + 4].try_into()?) as usize)
}

/// The position of a commit in a SHA-1 commit-graph and the offset of its
/// row: tree, two parents, then the generation above two bits of the date.
fn graph_row(root: &Path, graph: &[u8], revision: &str) -> Result<(usize, usize)> {
    let chunk = |id: &[u8]| -> Result<usize> {
        let at = (8..graph.len())
            .step_by(12)
            .find(|&at| &graph[at..at + 4] == id)
            .ok_or("missing chunk")?;
        word(graph, at + 8)
    };
    let (fanout, names, rows) = (chunk(b"OIDF")?, chunk(b"OIDL")?, chunk(b"CDAT")?);
    let id = match revision.len() {
        40 => revision.to_owned(),
        _ => text(root, &["rev-parse", revision])?,
    };
    let position = (0..word(graph, fanout + 255 * 4)?)
        .find(|i| hex(&graph[names + i * 20..][..20]) == id)
        .ok_or("missing commit")?;
    Ok((position, rows + position * 36))
}

/// Renew the checksum of an edited commit-graph.
fn seal(graph: &mut [u8]) {
    let end = graph.len() - 20;
    let sum = crate::t_matrix_batch1::sha1(&graph[..end]);
    graph[end..].copy_from_slice(&sum);
}

/// A walk over generations that do not descend can reach a commit again after
/// it was done with it. Such a graph is left alone, whatever its checksum.
#[test]
fn merge_base_survives_generations_out_of_order() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "left"])?;
    git(root, &["config", "commitGraph.generationVersion", "1"])?;
    // Both sides of the base (4) and both of its children (5, 6) are merges
    // with its parents (2, 3). Long branches keep the graph in use.
    let mut stream = Vec::new();
    for i in 1..=306_usize {
        let (branch, parents) = match i {
            1 => ("left", vec![]),
            2 | 3 => ("left", vec![1]),
            4 => ("left", vec![2, 3]),
            5 => ("left", vec![4, 2]),
            6 => ("right", vec![4, 3]),
            7 => ("left", vec![5]),
            157 => ("right", vec![6]),
            8..=156 => ("left", vec![i - 1]),
            _ => ("right", vec![i - 1]),
        };
        write!(
            stream,
            "commit refs/heads/{branch}\nmark :{i}\ncommitter T <t@example.invalid> {} +0000\ndata 0\n",
            1_700_000_000 + i
        )?;
        for (n, parent) in parents.iter().enumerate() {
            let verb = if n == 0 { "from" } else { "merge" };
            writeln!(stream, "{verb} :{parent}")?;
        }
        write!(stream, "M 100644 inline f\ndata 1\n{}\n", i % 10)?;
    }
    writeln!(stream, "reset refs/tags/base\nfrom :4\n")?;
    let import = run("git", root, &["fast-import", "--quiet"], &stream)?;
    assert!(import.status.success(), "{import:?}");
    git(root, &["repack", "-adq"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    let expected = git(root, &["rev-parse", "base"])?.stdout;
    let path = root.join(".git/objects/info/commit-graph");
    let mut graph = fs::read(&path)?;
    let mut permissions = fs::metadata(&path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&path, permissions)?;
    for parent in ["base^1", "base^2"] {
        let (_, row) = graph_row(root, &graph, parent)?;
        graph[row + 28..row + 32].copy_from_slice(&(10_u32 << 2).to_be_bytes());
    }
    for sealed in [false, true] {
        if sealed {
            seal(&mut graph);
        }
        fs::write(&path, &graph)?;
        let out = rgit_subprocess(root, &["merge-base", "left", "right"])?;
        assert!(out.status.success(), "sealed {sealed}: {out:?}");
        assert_eq!(out.stdout, expected, "sealed {sealed}");
    }
    Ok(())
}

/// A merge names directories that it never reads. It has to find each of
/// them before it moves a branch to a commit that needs them.
#[test]
fn a_merge_refuses_a_missing_directory() -> Result {
    let tree = |b: &str, top: &str| -> Files {
        [
            ("a/deep/x", "x\n"),
            ("a/w", "w\n"),
            ("b/y", b),
            ("top", top),
        ]
        .map(|(name, data)| (name.to_owned(), file(data)))
        .into()
    };
    let trees = [tree("1\n", "1\n"), tree("2\n", "1\n"), tree("1\n", "2\n")];
    for (into, from, option) in [("b0", "b1", "--ff-only"), ("b1", "b2", "--no-edit")] {
        for missing in [":a", ":a/deep", ":"] {
            let temp = forks("sha1", &[&trees[0], &trees[1], &trees[2]])?;
            let root = temp.path();
            git(root, &["checkout", "-qf", into])?;
            let id = text(root, &["rev-parse", &format!("HEAD{missing}")])?;
            let object = root.join(".git/objects").join(&id[..2]).join(&id[2..]);
            fs::rename(object, root.join(".git/moved-away"))?;
            let head = text(root, &["rev-parse", "HEAD"])?;
            let index = fs::read(root.join(".git/index"))?;
            let out = rgit_subprocess(root, &["merge", option, from])?;
            let context = format!("{option} without {missing}: {out:?}");
            assert!(!out.status.success(), "{context}");
            assert_eq!(text(root, &["rev-parse", "HEAD"])?, head, "{context}");
            assert_eq!(fs::read(root.join(".git/index"))?, index, "{context}");
            assert_eq!(fs::read(root.join("top"))?, b"1\n", "{context}");
            // Nothing else stood in the way.
            fs::create_dir_all(root.join(".git/objects").join(&id[..2]))?;
            fs::rename(
                root.join(".git/moved-away"),
                root.join(".git/objects").join(&id[..2]).join(&id[2..]),
            )?;
            let out = rgit_subprocess(root, &["merge", option, from])?;
            assert!(out.status.success(), "{context}, then {out:?}");
        }
    }
    Ok(())
}

fn packed_branches(positional: bool) -> Result<tempfile::TempDir> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    let mut stream = Vec::new();
    if positional {
        // A SHA-1 pack index needs over 37,400 entries to exceed 1 MiB.
        for i in 0..38_000 {
            writeln!(stream, "blob\ndata 5\n{i:05}")?;
        }
    }
    // Two long branches from commit 40, so that no nearby base is found.
    for i in 1..=400_usize {
        let (branch, parent) = match i {
            1 => ("main", None),
            2..=200 => ("main", Some(i - 1)),
            201 => ("side", Some(40)),
            _ => ("side", Some(i - 1)),
        };
        write!(
            stream,
            "commit refs/heads/{branch}\nmark :{i}\ncommitter T <t@example.invalid> {} +0000\ndata 0\n",
            1_700_000_000 + i
        )?;
        if let Some(parent) = parent {
            writeln!(stream, "from :{parent}")?;
        }
        write!(stream, "M 100644 inline f\ndata 1\n{}\n", i % 10)?;
    }
    assert!(
        run("git", root, &["fast-import", "--quiet"], &stream)?
            .status
            .success()
    );
    if positional {
        assert!(
            fs::read_dir(root.join(".git/objects/pack"))?
                .flatten()
                .any(|e| e.path().extension().is_some_and(|s| s == "idx")
                    && e.metadata().is_ok_and(|m| m.len() >= 1024 * 1024))
        );
    } else {
        git(root, &["repack", "-adq"])?;
    }
    git(root, &["commit-graph", "write", "--reachable"])?;
    Ok(temp)
}

/// A broken loose commit hides its packed copy. A walk reads the tips and
/// the base it names, and notices it there. Between them the graph row
/// stands for the commit, as in C Git, and only verification reads it.
#[test]
fn packed_walk_checks_loose_interior_commits() -> Result {
    let temp = packed_branches(true)?;
    let root = temp.path();
    let args = ["merge-base", "main", "side"];
    let clean = rgit_subprocess(root, &args)?;
    assert!(clean.status.success(), "{clean:?}");
    let expected = git(root, &args)?.stdout;
    assert_eq!(clean.stdout, expected);
    let hide = |revision: &str| -> Result<std::path::PathBuf> {
        let id = text(root, &["rev-parse", revision])?;
        let dir = root.join(".git/objects").join(&id[..2]);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(&id[2..]), b"broken loose commit")?;
        Ok(dir.join(&id[2..]))
    };
    let between = hide("main~80")?;
    assert_eq!(git(root, &args)?.stdout, expected);
    let out = rgit_subprocess(root, &args)?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, expected);
    let out = rgit_subprocess(root, &["commit-graph", "verify"])?;
    assert!(!out.status.success(), "{out:?}");
    fs::remove_file(between)?;
    for revision in ["main", "side", "main~160"] {
        let hidden = hide(revision)?;
        let out = rgit_subprocess(root, &args)?;
        assert!(!out.status.success(), "{revision}: {out:?}");
        fs::remove_file(hidden)?;
    }
    Ok(())
}

/// The commit graph is checked while it is already in use. An answer from a
/// damaged file, or from an untrue row where the walk enters the file, must
/// not get out.
#[test]
fn merge_base_checks_expanded_edges_against_objects() -> Result {
    let temp = packed_branches(false)?;
    let root = temp.path();
    let expected = git(root, &["rev-parse", "main~160"])?.stdout;
    let path = root.join(".git/objects/info/commit-graph");
    let intact = fs::read(&path)?;
    let mut permissions = fs::metadata(&path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&path, permissions)?;
    // Every part of the file, including rows the walk never reads.
    let step = intact.len() / 97;
    for at in (0..intact.len()).step_by(step.max(1)) {
        let mut damaged = intact.clone();
        damaged[at] ^= 0x15;
        fs::write(&path, &damaged)?;
        let out = rgit_subprocess(root, &["merge-base", "main", "side"])?;
        assert!(out.status.success(), "byte {at}: {out:?}");
        assert_eq!(out.stdout, expected, "byte {at}");
    }
    // A well-formed file whose rows name other parents than the commits do.
    // The side branch would seem to fork ten commits earlier. Lower its
    // generations with it, so that nothing in the file contradicts itself.
    let mut untrue = intact.clone();
    let side = text(root, &["rev-list", "side", "^main"])?;
    let fork = side.lines().last().ok_or("no side branch")?;
    let (_, row) = graph_row(root, &intact, fork)?;
    let (parent, _) = graph_row(root, &intact, "main~170")?;
    untrue[row + 20..row + 24].copy_from_slice(&u32::try_from(parent)?.to_be_bytes());
    for id in side.lines() {
        let (_, row) = graph_row(root, &intact, id)?;
        let level = u32::try_from(word(&untrue, row + 28)?)? - (10 << 2);
        untrue[row + 28..row + 32].copy_from_slice(&level.to_be_bytes());
    }
    seal(&mut untrue);
    fs::write(&path, &untrue)?;
    let believed = ["-c", "core.commitGraph=true", "merge-base", "main", "side"];
    let seen = git(root, &believed)?;
    assert_ne!(seen.stdout, expected, "C Git should believe this graph");
    // The untrue row lies between the tips and the answer. A walk passes
    // over such rows as C Git does (ADR-0002), and names the same commit.
    let out = rgit_subprocess(root, &["merge-base", "main", "side"])?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, seen.stdout, "{out:?}");
    // The exhaustive check still compares every row with its commit.
    let out = rgit_subprocess(root, &["commit-graph", "verify"])?;
    assert!(!out.status.success(), "{out:?}");

    // The same untruth in the row of a tip, where the walk enters the file.
    let mut untrue = intact.clone();
    let (_, tip) = graph_row(root, &intact, "side")?;
    let (parent, below) = graph_row(root, &intact, "main~170")?;
    untrue[tip + 20..tip + 24].copy_from_slice(&u32::try_from(parent)?.to_be_bytes());
    let level = (word(&intact, below + 28)? >> 2) + 1;
    let word = u32::try_from(level << 2 | word(&intact, tip + 28)? & 3)?;
    untrue[tip + 28..tip + 32].copy_from_slice(&word.to_be_bytes());
    seal(&mut untrue);
    fs::write(&path, &untrue)?;
    let seen = git(root, &believed)?;
    assert_ne!(seen.stdout, expected, "C Git should believe this graph");
    let out = rgit_subprocess(root, &["merge-base", "main", "side"])?;
    assert_eq!(out.stdout, expected, "{out:?}");
    Ok(())
}

/// Files that were edited as they moved can only be paired by content. They
/// still have to take what the other side added to the directory with them,
/// although the other side changed none of them.
#[test]
fn an_edited_directory_takes_new_files_along() -> Result {
    let body = |i: usize, edited: bool| -> Vec<u8> {
        (0..40)
            .map(|line| match line {
                7 if edited => format!("edited {i}\n"),
                _ => format!("{i} {line}\n"),
            })
            .collect::<String>()
            .into_bytes()
    };
    let mut base = Files::new();
    let (mut ours, mut theirs) = (Files::new(), Files::new());
    for i in 0..5 {
        base.insert(format!("old/sub/f{i}"), file(body(i, false)));
        ours.insert(format!("new/sub/f{i}"), file(body(i, true)));
        theirs.insert(format!("old/sub/f{i}"), file(body(i, false)));
    }
    for files in [&mut base, &mut ours, &mut theirs] {
        files.insert("keep".into(), file("keep\n"));
    }
    theirs.insert("old/sub/added".into(), file("added\n"));
    for policy in ["true", "conflict", "false"] {
        for (from, into) in [("b1", "b2"), ("b2", "b1")] {
            let mut results = Vec::new();
            for program in ["git", RGIT] {
                let temp = forks("sha1", &[&base, &ours, &theirs])?;
                let root = temp.path();
                git(root, &["config", "merge.directoryRenames", policy])?;
                git(root, &["checkout", "-qf", into])?;
                let out = run(program, root, &["merge", "--no-edit", from], b"")?;
                let index = git(root, &["ls-files", "-s"])?.stdout;
                results.push((out.status.code(), index, listing(root)?));
            }
            assert_eq!(results[0], results[1], "{policy} {from} into {into}");
            let moved = results[0].2.contains_key("new/sub/added");
            assert_eq!(moved, policy != "false", "{policy}");
        }
    }
    Ok(())
}

/// A patch can change the attributes of the files next to it. Like C Git,
/// write those under the rules that held before the patch.
#[test]
fn a_patch_is_written_under_the_rules_before_it() -> Result {
    let crlf = "*.txt text eol=crlf\n";
    let lf = "*.txt text eol=lf\n";
    // The attributes before and after, in the root or in a directory.
    for (before, after) in [
        (None, Some(crlf)),
        (Some(crlf), Some(lf)),
        (Some(crlf), None),
    ] {
        for dir in ["", "dir/"] {
            let tree = |rules: Option<&str>, tag: &str, new: bool| -> Files {
                let mut files = Files::new();
                files.insert("other".into(), file("other\n"));
                files.insert(format!("{dir}edit.txt"), file(format!("one\n{tag}\n")));
                if let Some(rules) = rules {
                    files.insert(format!("{dir}.gitattributes"), file(rules));
                }
                if new {
                    files.insert(format!("{dir}new.txt"), file("new\n"));
                }
                files
            };
            let trees = [tree(before, "old", false), tree(after, "new", true)];
            for args in [&["apply"][..], &["apply", "--index"]] {
                let mut results = Vec::new();
                for program in ["git", RGIT] {
                    let temp = forks("sha1", &[&trees[0], &trees[1]])?;
                    let root = temp.path();
                    let patch = git(root, &["diff", "--binary", "b0", "b1"])?.stdout;
                    if args.contains(&"--index") {
                        // Force Git to verify edit.txt's contents while the
                        // old attributes are still present. With a stat hit
                        // Git can first load dir/.gitattributes *after* its
                        // deletion. Which path it takes otherwise depends on
                        // whether checkout crossed an index timestamp tick.
                        let index = fs::File::options()
                            .write(true)
                            .open(root.join(".git/index"))?;
                        index.set_modified(
                            std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800),
                        )?;
                    }
                    let out = run(program, root, args, &patch)?;
                    assert!(out.status.success(), "{program}: {out:?}");
                    let new = if before == Some(crlf) {
                        b"new\r\n".as_slice()
                    } else {
                        b"new\n"
                    };
                    assert_eq!(
                        fs::read(root.join(format!("{dir}new.txt")))?,
                        new,
                        "{program} {before:?} {after:?} {dir} {args:?}"
                    );
                    results.push((git(root, &["ls-files", "-s"])?.stdout, listing(root)?));
                }
                assert_eq!(
                    results[0], results[1],
                    "{before:?} {after:?} {dir} {args:?}"
                );
            }
        }
    }
    Ok(())
}

/// The same for a file that changes while the journal is published, also when
/// the patch replaces the index.
#[cfg(debug_assertions)]
#[test]
fn an_edit_during_the_journal_leaves_none() -> Result {
    let old: Files = [("a", "1\n"), ("b", "1\n")]
        .map(|(name, data)| (name.to_owned(), file(data)))
        .into();
    let new: Files = [("a", "2\n"), ("b", "2\n")]
        .map(|(name, data)| (name.to_owned(), file(data)))
        .into();
    for args in [
        &["apply", ".git/patch"][..],
        &["apply", "--index", ".git/patch"],
    ] {
        let temp = forks("sha1", &[&old, &new])?;
        let root = temp.path();
        let patch = git(root, &["diff", "b0", "b1"])?.stdout;
        fs::write(root.join(".git/patch"), patch)?;
        let index = fs::read(root.join(".git/index"))?;
        let (ready, release) = (root.join(".git/ready"), root.join(".git/release"));
        let mut command = Command::new(RGIT);
        command.current_dir(root).args(args);
        for (key, value) in git_command(root).get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            }
        }
        let mut child = command
            .env("RGIT_FAILPOINT", "apply.journal-published:pause")
            .env("RGIT_FAILPOINT_READY", &ready)
            .env("RGIT_FAILPOINT_RELEASE", &release)
            .stderr(Stdio::null())
            .spawn()?;
        let start = std::time::Instant::now();
        while !ready.exists() {
            assert!(child.try_wait()?.is_none(), "{args:?} ended early");
            assert!(start.elapsed().as_secs() < 60, "{args:?} never paused");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(root.join(".git/rgit-apply").exists());
        fs::write(root.join("b"), "user\n")?;
        fs::write(&release, "")?;
        assert!(!child.wait()?.success(), "{args:?}");
        assert_eq!(fs::read(root.join("a"))?, b"1\n", "{args:?}");
        assert_eq!(fs::read(root.join("b"))?, b"user\n", "{args:?}");
        assert_eq!(fs::read(root.join(".git/index"))?, index, "{args:?}");
        no_leftovers(root)?;
        fs::write(root.join("b"), "1\n")?;
        let out = run(RGIT, root, args, b"")?;
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert_eq!(fs::read(root.join("b"))?, b"2\n", "{args:?}");
    }
    Ok(())
}

/// A file that changes between planning and publication stops the patch
/// before anything is written, and leaves no journal to complete.
#[cfg(unix)]
#[test]
fn a_late_edit_refuses_the_whole_patch() -> Result {
    use std::os::unix::fs::PermissionsExt;
    let old: Files = [("a", "1\n"), ("b", "1\n"), ("c", "1\n")]
        .map(|(name, data)| (name.to_owned(), file(data)))
        .into();
    let new: Files = [("a", "2\n"), ("b", "2\n"), ("c", "2\n")]
        .map(|(name, data)| (name.to_owned(), file(data)))
        .into();
    let temp = forks("sha1", &[&old, &new])?;
    let root = temp.path();
    let patch = git(root, &["diff", "b0", "b1"])?.stdout;
    // The filter for `a` runs once every preimage has been read.
    let filter = root.join(".git/late-edit");
    let edited = root.join("c");
    fs::write(
        &filter,
        format!("#!/bin/sh\ncat\necho user >> '{}'\n", edited.display()),
    )?;
    fs::set_permissions(&filter, fs::Permissions::from_mode(0o755))?;
    let filter = filter.to_str().ok_or("path")?;
    git(root, &["config", "filter.late.smudge", filter])?;
    fs::write(root.join(".git/info/attributes"), "a filter=late\n")?;
    let out = run(RGIT, root, &["apply"], &patch)?;
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(fs::read(root.join("a"))?, b"1\n");
    assert_eq!(fs::read(root.join("b"))?, b"1\n");
    assert_eq!(fs::read(&edited)?, b"1\nuser\n");
    no_leftovers(root)?;
    // Without the edit the same patch still applies.
    fs::write(&edited, "1\n")?;
    git(root, &["config", "--unset", "filter.late.smudge"])?;
    let out = run(RGIT, root, &["apply"], &patch)?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read(&edited)?, b"2\n");
    no_leftovers(root)
}
