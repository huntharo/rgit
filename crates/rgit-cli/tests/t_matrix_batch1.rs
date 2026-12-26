//! PWR-580: clean-room degenerate audit of the upstream `t0000`-`t9999`
//! priority matrix, Batch 1 (cases 1-50). Each test is an independent
//! black-box comparison of rgit with the installed C Git on fresh fixtures,
//! tagged with the upstream suite it mirrors (`upstream=tXXXX`). The ledger in
//! `docs/upstream-test-matrix.md` classifies every case. Fixtures are built
//! only from public Git behavior; no upstream test source was read.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use support::{Result, git, git_command};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Git,
    Rgit,
}

const TOOLS: [Tool; 2] = [Tool::Git, Tool::Rgit];
const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn command(tool: Tool, root: &Path) -> Command {
    match tool {
        Tool::Git => git_command(root),
        Tool::Rgit => {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
            command
                .arg("-C")
                .arg(root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_PARAMETERS")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE");
            command
        }
    }
}

fn run(tool: Tool, root: &Path, args: &[&str]) -> Result<Output> {
    Ok(command(tool, root).args(args).output()?)
}

fn run_input(tool: Tool, root: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = command(tool, root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(input)?;
    Ok(child.wait_with_output()?)
}

fn text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn git_out(root: &Path, args: &[&str]) -> Result<String> {
    Ok(stdout(&git(root, args)?))
}

fn init(root: &Path, hash: &str, refs: &str) -> Result {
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
            &format!("--ref-format={refs}"),
        ],
    )?;
    // rgit reads its identity from the repository, not the test env.
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    Ok(())
}

fn commit_file(root: &Path, name: &str, contents: &str, subject: &str) -> Result {
    let path = root.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, contents)?;
    git(root, &["add", "--", name])?;
    git(root, &["commit", "-q", "-m", subject])?;
    Ok(())
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(git_out(root, &["rev-parse", name])?.trim_end().to_owned())
}

/// One fixture per tool, built identically; fixed dates make the object IDs
/// identical across the two.
fn twins(build: impl Fn(&Path) -> Result) -> Result<(tempfile::TempDir, tempfile::TempDir)> {
    let expected = tempfile::tempdir()?;
    let actual = tempfile::tempdir()?;
    build(expected.path())?;
    build(actual.path())?;
    Ok((expected, actual))
}

fn refs_listing(root: &Path) -> Result<String> {
    git_out(root, &["for-each-ref", "--format=%(refname) %(objectname)"])
}

fn tree_bytes(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = path.strip_prefix(root)?.to_string_lossy().into_owned();
            if name == ".git" || name.starts_with(".git/") {
                continue;
            }
            let kind = fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_symlink() {
                files.push((
                    name,
                    fs::read_link(&path)?.into_os_string().into_encoded_bytes(),
                ));
            } else {
                files.push((name, fs::read(&path)?));
            }
        }
    }
    files.sort();
    Ok(files)
}

// ---------------------------------------------------------------------------
// Independent encoders for hand-made index, pack and idx fixtures.
// ---------------------------------------------------------------------------

/// SHA-1 (FIPS 180-4), for pack and idx trailers of hand-made fixtures.
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut out = [0; 20];
    for (chunk, word) in out.chunks_mut(4).zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Result<Vec<u8>> {
    (0..text.len())
        .step_by(2)
        .map(|i| Ok(u8::from_str_radix(&text[i..i + 2], 16)?))
        .collect()
}

/// A zlib stream of stored (uncompressed) deflate blocks.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[]]
    } else {
        data.chunks(65535).collect()
    };
    for (i, chunk) in chunks.iter().enumerate() {
        out.push(u8::from(i + 1 == chunks.len()));
        let len = chunk.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

fn pack_header(kind: u8, mut size: usize) -> Vec<u8> {
    let mut byte = (kind << 4) | (size & 15) as u8;
    size >>= 4;
    let mut out = Vec::new();
    while size != 0 {
        out.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    out.push(byte);
    out
}

/// A SHA-1 pack of REF_DELTA objects `(base, result)`, each an insert-only
/// delta from a 2-byte base.
fn ref_delta_pack(deltas: &[([u8; 20], &[u8])]) -> Vec<u8> {
    let mut pack = b"PACK".to_vec();
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&(deltas.len() as u32).to_be_bytes());
    for (base, result) in deltas {
        let mut delta = vec![2, result.len() as u8, result.len() as u8];
        delta.extend_from_slice(result);
        pack.extend(pack_header(7, delta.len()));
        pack.extend_from_slice(base);
        pack.extend(zlib_stored(&delta));
    }
    let trailer = sha1(&pack);
    pack.extend_from_slice(&trailer);
    pack
}

fn blob_id(data: &[u8]) -> [u8; 20] {
    let mut object = format!("blob {}\0", data.len()).into_bytes();
    object.extend_from_slice(data);
    sha1(&object)
}

/// A minimal index v2 with zeroed stat data and an all-zero trailer, which
/// Git accepts in place of the checksum.
fn index_v2(entries: &[(&[u8], u32, &str)], hash_len: usize) -> Result<Vec<u8>> {
    let mut data = b"DIRC\0\0\0\x02".to_vec();
    data.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (path, mode, id) in entries {
        let start = data.len();
        data.extend_from_slice(&[0; 24]);
        data.extend_from_slice(&mode.to_be_bytes());
        data.extend_from_slice(&[0; 12]);
        data.extend_from_slice(&unhex(id)?);
        data.extend_from_slice(&(path.len() as u16).to_be_bytes());
        data.extend_from_slice(path);
        data.push(0);
        while !(data.len() - start).is_multiple_of(8) {
            data.push(0);
        }
    }
    data.resize(data.len() + hash_len, 0);
    Ok(data)
}

// ---------------------------------------------------------------------------
// Section 1: discovery, configuration and input normalization
// ---------------------------------------------------------------------------

// upstream=t0001
/// A separate Git directory is found through the worktree's gitfile pointer
/// exactly as C Git reports it, and rgit refuses to reinitialize through the
/// pointer without changing it or the storage.
#[test]
fn separate_git_dir_pointer_resolves_and_reinit_is_refused_unchanged() -> Result {
    for hash in HASHES {
        let fixture = tempfile::tempdir()?;
        let base = fixture.path();
        git(
            base,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--object-format",
                hash,
                "--separate-git-dir",
                "store.git",
                "wt",
            ],
        )?;
        let wt = base.join("wt");
        git(&wt, &["config", "user.name", "Test"])?;
        git(&wt, &["config", "user.email", "test@example.invalid"])?;
        commit_file(&wt, "a", "a\n", "a")?;
        for args in [
            &["rev-parse", "--git-dir"][..],
            &["rev-parse", "--git-common-dir"],
            &["rev-parse", "--show-toplevel"],
            &["rev-parse", "--is-bare-repository"],
            &["log", "--format=%H %s"],
            &["status", "--porcelain"],
        ] {
            let expected = run(Tool::Git, &wt, args)?;
            let actual = run(Tool::Rgit, &wt, args)?;
            assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
            assert_eq!(stdout(&actual), stdout(&expected), "{args:?} {hash}");
        }
        let pointer = fs::read(wt.join(".git"))?;
        let config = fs::read(base.join("store.git/config"))?;
        let head = fs::read(base.join("store.git/HEAD"))?;
        let refused = run(Tool::Rgit, &wt, &["init"])?;
        assert_eq!(refused.status.code(), Some(128), "{}", text(&refused));
        assert_eq!(fs::read(wt.join(".git"))?, pointer);
        assert_eq!(fs::read(base.join("store.git/config"))?, config);
        assert_eq!(fs::read(base.join("store.git/HEAD"))?, head);
        // C Git reinitializes through the same pointer and keeps it.
        git(&wt, &["init", "-q"])?;
        assert_eq!(fs::read(wt.join(".git"))?, pointer);
        assert_eq!(
            rev(&wt, "HEAD")?,
            stdout(&run(Tool::Rgit, &wt, &["rev-parse", "HEAD"])?).trim()
        );
    }
    Ok(())
}

// upstream=t0002
/// A malformed or unusable gitfile is refused by discovery; neither tool
/// walks past it to the enclosing repository.
#[test]
fn malformed_gitfile_pointers_are_refused_before_discovery_continues() -> Result {
    let fixture = tempfile::tempdir()?;
    let outer = fixture.path().join("outer");
    init(&outer, "sha1", "files")?;
    commit_file(&outer, "o", "o\n", "o")?;
    let inner = outer.join("inner");
    fs::create_dir(&inner)?;
    let target = outer.join("o").display().to_string();
    for contents in [
        "garbage\n".to_owned(),
        "\n".to_owned(),
        "gitdir:\n".to_owned(),
        "gitdir: /nonexistent/rgit-pwr-580\n".to_owned(),
        format!("gitdir: {target}\n"),
    ] {
        fs::write(inner.join(".git"), &contents)?;
        for args in [&["rev-parse", "--git-dir"][..], &["status", "--porcelain"]] {
            for tool in TOOLS {
                let output = run(tool, &inner, args)?;
                assert_eq!(
                    output.status.code(),
                    Some(128),
                    "{tool:?} {contents:?} {args:?}: {}",
                    text(&output)
                );
                assert!(output.stdout.is_empty(), "{tool:?} {contents:?}");
            }
        }
        assert_eq!(fs::read_to_string(inner.join(".git"))?, contents);
    }
    Ok(())
}

// upstream=t0035
/// Protected `safe.bareRepository=explicit` refuses an implicitly found bare
/// repository, exactly where C Git does; `.git` directories, linked worktree
/// administrative directories and repository-local settings are admitted.
#[test]
fn safe_bare_repository_explicit_admission_matches_c_git() -> Result {
    let fixture = tempfile::tempdir()?;
    let base = fixture.path();
    git(base, &["init", "-q", "--bare", "bare.git"])?;
    git(base, &["init", "-q", "--bare", "named/.git"])?;
    init(&base.join("wt"), "sha1", "files")?;
    commit_file(&base.join("wt"), "a", "a\n", "a")?;
    git(&base.join("wt"), &["worktree", "add", "-q", "../linked"])?;
    let explicit = base.join("explicit.gitconfig");
    fs::write(&explicit, "[safe]\n\tbareRepository = explicit\n")?;
    let empty = base.join("empty.gitconfig");
    fs::write(&empty, "")?;
    let cases: [(&str, &Path, &[&str]); 9] = [
        ("bare.git", &explicit, &[]),
        ("bare.git/refs", &explicit, &[]),
        ("wt/.git", &explicit, &[]),
        ("wt/.git/refs", &explicit, &[]),
        ("wt/.git/worktrees/linked", &explicit, &[]),
        ("named/.git", &explicit, &[]),
        ("bare.git", &explicit, &["-c", "safe.bareRepository=all"]),
        ("bare.git", &empty, &["-c", "safe.bareRepository=explicit"]),
        ("bare.git", &empty, &[]),
    ];
    for (dir, global, options) in cases {
        let dir_path = base.join(dir);
        let mut results = Vec::new();
        for tool in TOOLS {
            let mut command = match tool {
                Tool::Git => {
                    let mut command = git_command(&dir_path);
                    command.args(options);
                    command
                }
                Tool::Rgit => {
                    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
                    command
                        .args(options)
                        .arg("-C")
                        .arg(&dir_path)
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .env_remove("GIT_CONFIG_COUNT")
                        .env_remove("GIT_CONFIG_PARAMETERS");
                    command
                }
            };
            let output = command
                .env("GIT_CONFIG_GLOBAL", global)
                .args(["rev-parse", "--is-bare-repository"])
                .output()?;
            results.push(output);
        }
        let (expected, actual) = (&results[0], &results[1]);
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{dir} {options:?}\nrgit: {}\ngit: {}",
            text(actual),
            text(expected)
        );
        assert_eq!(stdout(actual), stdout(expected), "{dir}");
        if expected.status.code() == Some(128) {
            assert!(stderr(actual).contains("safe.bareRepository is 'explicit'"));
        }
    }
    // Repository-local configuration cannot opt a repository out of, or into,
    // protection.
    git(
        &base.join("bare.git"),
        &["config", "safe.bareRepository", "explicit"],
    )?;
    let local = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(base.join("bare.git"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &empty)
        .args(["rev-parse", "--is-bare-repository"])
        .output()?;
    assert_eq!(local.status.code(), Some(0), "{}", text(&local));
    Ok(())
}

// upstream=t1305
/// Nested includes with colliding keys resolve relative paths against each
/// including file and yield C Git's read order and last value.
#[test]
fn nested_includes_resolve_relative_paths_in_read_order() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init(root, "sha1", "files")?;
    fs::create_dir_all(root.join(".git/inc/sub"))?;
    let mut config = fs::read_to_string(root.join(".git/config"))?;
    config.push_str("[k]\n\tv = 1\n[include]\n\tpath = inc/a.inc\n[k]\n\tv = 4\n");
    fs::write(root.join(".git/config"), config)?;
    fs::write(
        root.join(".git/inc/a.inc"),
        "[k]\n\tv = 2\n[include]\n\tpath = sub/b.inc\n[K]\n\tV = 2.5\n",
    )?;
    fs::write(
        root.join(".git/inc/sub/b.inc"),
        "[k]\n\tv = 3\n[include]\n\tpath = ../c.inc\n",
    )?;
    fs::write(root.join(".git/inc/c.inc"), "[k]\n\tv = 3.5\n")?;
    for args in [
        &["config", "--get-all", "k.v"][..],
        &["config", "--get", "k.v"],
        &["config", "--get", "K.V"],
        &["config", "--show-origin", "--get-all", "k.v"],
        &["config", "--no-includes", "--get-all", "k.v"],
    ] {
        let expected = run(Tool::Git, root, args)?;
        let actual = run(Tool::Rgit, root, args)?;
        assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
        assert_eq!(stdout(&actual), stdout(&expected), "{args:?}");
    }
    Ok(())
}

// upstream=t0025
/// `add --renormalize` restages tracked CRLF text through a new text
/// attribute that plain `add -u` leaves alone, never touches worktree bytes
/// or untracked files, and needs a pathspec unless combined with `-u`.
#[test]
fn add_renormalize_restages_tracked_text_like_c_git() -> Result {
    for hash in HASHES {
        let (expected, actual) = twins(|root| {
            init(root, hash, "files")?;
            git(root, &["config", "core.autocrlf", "false"])?;
            fs::write(root.join("crlf.txt"), "a\r\nb\r\n")?;
            fs::write(root.join("other.txt"), "x\r\n")?;
            fs::write(root.join("data.bin"), b"bin\r\n\0")?;
            fs::write(root.join("lf.txt"), "lf\n")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-q", "-m", "crlf"])?;
            fs::write(root.join(".gitattributes"), "* text=auto\n")?;
            git(root, &["add", ".gitattributes"])?;
            fs::write(root.join("untracked.txt"), "new\r\n")?;
            Ok(())
        })?;
        for step in [
            &["add", "-u"][..],
            &["add", "--renormalize"],
            &["add", "--renormalize", "crlf.txt"],
            &["add", "--renormalize", "."],
            &["add", "-u", "--renormalize"],
        ] {
            let a = run(Tool::Git, expected.path(), step)?;
            let b = run(Tool::Rgit, actual.path(), step)?;
            assert_eq!(b.status.code(), a.status.code(), "{step:?}: {}", text(&b));
            for root in [expected.path(), actual.path()] {
                assert_eq!(fs::read(root.join("crlf.txt"))?, b"a\r\nb\r\n");
            }
            assert_eq!(
                git_out(actual.path(), &["ls-files", "-s"])?,
                git_out(expected.path(), &["ls-files", "-s"])?,
                "{hash} {step:?}"
            );
            assert_eq!(
                git_out(actual.path(), &["status", "--porcelain"])?,
                git_out(expected.path(), &["status", "--porcelain"])?,
                "{hash} {step:?}"
            );
        }
    }
    Ok(())
}

// upstream=t0028
/// `working-tree-encoding` stages the canonical UTF-8 blob, restores the
/// declared encoding on checkout, and accepts or refuses byte-order marks as
/// C Git does (`UTF-16` needs one; `UTF-16LE` forbids one).
#[test]
fn working_tree_encoding_bom_acceptance_matches_c_git() -> Result {
    fn utf16(text: &str, big: bool, bom: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if bom {
            out.extend_from_slice(if big { &[0xfe, 0xff] } else { &[0xff, 0xfe] });
        }
        for unit in text.encode_utf16() {
            out.extend_from_slice(&if big {
                unit.to_be_bytes()
            } else {
                unit.to_le_bytes()
            });
        }
        out
    }
    let files: [(&str, Vec<u8>); 6] = [
        ("le.txt", utf16("hi\n", false, false)),
        ("be.txt", utf16("hi\n", true, false)),
        ("bom.txt", utf16("hi\n", true, true)),
        ("bomle.txt", utf16("hi\n", false, true)),
        ("lebom.txt", utf16("hi\n", false, true)),
        ("nobom.txt", utf16("hi\n", false, false)),
    ];
    let (expected, actual) = twins(|root| {
        init(root, "sha1", "files")?;
        fs::write(
            root.join(".gitattributes"),
            "le.txt text working-tree-encoding=UTF-16LE\n\
             be.txt text working-tree-encoding=UTF-16BE\n\
             bom.txt text working-tree-encoding=UTF-16\n\
             bomle.txt text working-tree-encoding=UTF-16\n\
             lebom.txt text working-tree-encoding=UTF-16LE\n\
             nobom.txt text working-tree-encoding=UTF-16\n",
        )?;
        git(root, &["add", ".gitattributes"])?;
        git(root, &["commit", "-q", "-m", "attributes"])?;
        for (name, bytes) in &files {
            fs::write(root.join(name), bytes)?;
        }
        Ok(())
    })?;
    for (name, _) in &files {
        let a = run(Tool::Git, expected.path(), &["add", name])?;
        let b = run(Tool::Rgit, actual.path(), &["add", name])?;
        assert_eq!(b.status.code(), a.status.code(), "{name}: {}", text(&b));
        assert_eq!(
            git_out(actual.path(), &["ls-files", "-s", name])?,
            git_out(expected.path(), &["ls-files", "-s", name])?,
            "{name}"
        );
    }
    for root in [expected.path(), actual.path()] {
        git(root, &["commit", "-q", "-m", "encoded"])?;
        for name in ["le.txt", "be.txt", "bom.txt", "bomle.txt"] {
            fs::remove_file(root.join(name))?;
        }
    }
    let restore = ["checkout", "--", "le.txt", "be.txt", "bom.txt", "bomle.txt"];
    assert!(run(Tool::Git, expected.path(), &restore)?.status.success());
    let restored = run(Tool::Rgit, actual.path(), &restore)?;
    assert!(restored.status.success(), "{}", text(&restored));
    assert_eq!(tree_bytes(actual.path())?, tree_bytes(expected.path())?);
    Ok(())
}

/// Names that exercise C-quoting and NUL framing. NTFS forbids `"` and
/// control bytes in file names, so Windows covers quoting with spaces and
/// octal-escaped UTF-8 only.
#[cfg(not(windows))]
const SPECIAL_NAMES: [&str; 3] = ["q\"x", "n\nl", "\"lit\""];
#[cfg(windows)]
const SPECIAL_NAMES: [&str; 0] = [];

/// Line-framed specs: plain, a quoted space, quoted octal UTF-8 and, where
/// the filesystem allows them, a quoted `"` and a quoted line break.
#[cfg(not(windows))]
const LINES: &[u8] = b"a\n\"c d\"\n\"caf\\303\\251\"\n\"q\\\"x\"\n\"n\\nl\"\n";
#[cfg(windows)]
const LINES: &[u8] = b"a\n\"c d\"\n\"caf\\303\\251\"\n";

/// NUL-framed names are taken verbatim, including quotes and line breaks.
#[cfg(not(windows))]
const NUL_FRAMED: &[u8] = b"a\0n\nl\0\"lit\"\0caf\xc3\xa9\0";
#[cfg(windows)]
const NUL_FRAMED: &[u8] = b"a\0c d\0caf\xc3\xa9\0";

#[cfg(not(windows))]
const NUL_STDIN: &[u8] = b"n\nl\0b\0";
#[cfg(windows)]
const NUL_STDIN: &[u8] = b"c d\0b\0";

fn pathspec_file_fixture(root: &Path) -> Result {
    init(root, "sha1", "files")?;
    fs::create_dir(root.join("sub"))?;
    for name in ["a", "b", "c d", "caf\u{e9}", "sub/s", "g.x"]
        .into_iter()
        .chain(SPECIAL_NAMES)
    {
        fs::write(root.join(name), "x\n")?;
    }
    if cfg!(windows) {
        eprintln!(
            "SKIP pathspec files named with '\"' or a line break: Windows NTFS forbids those bytes in file names"
        );
    }
    for (name, bytes) in [
        ("lines", LINES),
        ("crlf", b"a\r\nb\r\n"),
        ("nul-framed", NUL_FRAMED),
        ("lit", b"\"lit\"\n"),
        ("empty", b""),
        ("blank", b"a\n\nb\n"),
        ("noeol", b"a"),
        ("magic", b"*.x\n:(literal)b\n"),
        ("nomatch", b"nomatch\n"),
        ("bad", b"\"unterminated\n"),
        ("rel", b"s\n"),
    ] {
        fs::write(root.join(".git").join(name), bytes)?;
    }
    Ok(())
}

/// `add` runs from `dir` (relative to each root) with `args`, and both tools
/// must agree on the exit status and on the exact staged set.
fn compare_pathspec_file_add(
    expected: &Path,
    actual: &Path,
    dir: &str,
    args: &[&str],
    input: &[u8],
) -> Result {
    let mut outputs = Vec::new();
    for (tool, root) in [(Tool::Git, expected), (Tool::Rgit, actual)] {
        let _ = fs::remove_file(root.join(".git/index"));
        let mut full = vec!["add"];
        full.extend_from_slice(args);
        outputs.push(run_input(tool, &root.join(dir), &full, input)?);
    }
    assert_eq!(
        outputs[1].status.code(),
        outputs[0].status.code(),
        "{args:?}\nrgit: {}\ngit: {}",
        text(&outputs[1]),
        text(&outputs[0])
    );
    assert_eq!(
        git_out(actual, &["ls-files", "-z"])?,
        git_out(expected, &["ls-files", "-z"])?,
        "{args:?}"
    );
    Ok(())
}

// upstream=t0067
/// `--pathspec-from-file` frames records by line, decoding C-quoted lines
/// (spaces, octal UTF-8 and, off Windows, quotes and line breaks) and
/// dropping CR before LF; `--pathspec-file-nul` frames by NUL and takes
/// names verbatim. Misuse is refused as
/// in C Git.
#[test]
fn pathspec_from_file_line_and_nul_framing_match_c_git() -> Result {
    let (expected, actual) = twins(pathspec_file_fixture)?;
    for args in [
        &["--pathspec-from-file=.git/lines"][..],
        &["--pathspec-from-file=.git/crlf"],
        &[
            "--pathspec-from-file=.git/nul-framed",
            "--pathspec-file-nul",
        ],
        &["--pathspec-from-file=.git/lit"],
        &["--pathspec-from-file=.git/empty"],
        &["--pathspec-from-file=.git/blank"],
        &["--pathspec-from-file=.git/noeol"],
        &["--pathspec-from-file=.git/bad"],
        &["--pathspec-from-file=.git/missing-file"],
        &["--pathspec-file-nul", "a"],
        &["--pathspec-from-file=.git/lines", "b"],
        &["-p", "--pathspec-from-file=.git/lines"],
    ] {
        compare_pathspec_file_add(expected.path(), actual.path(), "", args, b"")?;
    }
    compare_pathspec_file_add(
        expected.path(),
        actual.path(),
        "",
        &["--pathspec-from-file=-"],
        b"a\n\"c d\"\n",
    )?;
    compare_pathspec_file_add(
        expected.path(),
        actual.path(),
        "",
        &["--pathspec-from-file=-", "--pathspec-file-nul"],
        NUL_STDIN,
    )?;
    Ok(())
}

// upstream=t3704
/// `add --pathspec-from-file` stages exactly the named set: names relative
/// to the current directory, pathspec magic in the file, `-u` restricted to
/// tracked paths, and unmatched names refused.
#[test]
fn add_pathspec_from_file_stages_the_exact_set() -> Result {
    let (expected, actual) = twins(pathspec_file_fixture)?;
    compare_pathspec_file_add(
        expected.path(),
        actual.path(),
        "sub",
        &["--pathspec-from-file=../.git/rel"],
        b"",
    )?;
    for args in [
        &["--pathspec-from-file=.git/magic"][..],
        &["--pathspec-from-file=.git/nomatch"],
        &["-u", "--pathspec-from-file=.git/lines"],
    ] {
        compare_pathspec_file_add(expected.path(), actual.path(), "", args, b"")?;
    }
    // Tracked paths: `-u` restages only the listed tracked names.
    for root in [expected.path(), actual.path()] {
        git(root, &["add", "a", "b"])?;
        git(root, &["commit", "-q", "-m", "ab"])?;
        fs::write(root.join("a"), "changed\n")?;
        fs::write(root.join("b"), "changed\n")?;
        fs::write(root.join(".git/only-a"), "a\n")?;
    }
    for (tool, root) in [(Tool::Git, expected.path()), (Tool::Rgit, actual.path())] {
        let output = run(
            tool,
            root,
            &["add", "-u", "--pathspec-from-file=.git/only-a"],
        )?;
        assert!(output.status.success(), "{tool:?}: {}", text(&output));
    }
    assert_eq!(
        git_out(actual.path(), &["status", "--porcelain"])?,
        git_out(expected.path(), &["status", "--porcelain"])?
    );
    Ok(())
}

// upstream=t0055
/// A path whose leading component is a symlink is refused by `add` ("beyond
/// a symbolic link"), and the protected target outside ordinary traversal is
/// neither staged nor changed.
#[cfg(unix)]
#[test]
fn add_through_a_symlinked_leading_component_is_refused() -> Result {
    let (expected, actual) = twins(|root| {
        init(root, "sha1", "files")?;
        commit_file(root, "real/f", "r\n", "real")?;
        std::os::unix::fs::symlink("real", root.join("alias"))?;
        fs::write(root.join("real/g"), "new\n")?;
        Ok(())
    })?;
    for args in [
        &["add", "alias/g"][..],
        &["add", "alias/f"],
        &["add", "alias/../real/g"],
    ] {
        let a = run(Tool::Git, expected.path(), args)?;
        let b = run(Tool::Rgit, actual.path(), args)?;
        assert_eq!(b.status.code(), a.status.code(), "{args:?}: {}", text(&b));
        if !a.status.success() {
            assert_eq!(b.status.code(), Some(128), "{args:?}");
        }
        assert_eq!(
            git_out(actual.path(), &["ls-files", "-s"])?,
            git_out(expected.path(), &["ls-files", "-s"])?,
            "{args:?}"
        );
    }
    let first = run(Tool::Rgit, actual.path(), &["add", "alias/g"])?;
    assert!(
        stderr(&first).contains("beyond a symbolic link"),
        "{}",
        text(&first)
    );
    assert_eq!(fs::read(actual.path().join("real/g"))?, b"new\n");
    Ok(())
}

// ---------------------------------------------------------------------------
// Section 2: refs, reflogs and locking
// ---------------------------------------------------------------------------

// upstream=t0031
/// A held `refs/heads/main.lock` refuses `update-ref` and `commit` with a
/// lock diagnostic, and the holder's lock and the ref survive.
#[test]
fn held_ref_lock_refuses_competing_writers_and_survives() -> Result {
    for refs in ["files"] {
        let (expected, actual) = twins(|root| {
            init(root, "sha1", refs)?;
            commit_file(root, "a", "a\n", "a")?;
            fs::write(root.join(".git/refs/heads/main.lock"), "held\n")?;
            fs::write(root.join("a"), "b\n")?;
            Ok(())
        })?;
        let head = rev(expected.path(), "HEAD")?;
        for args in [
            &["update-ref", "refs/heads/main", "HEAD"][..],
            &["commit", "-q", "-a", "-m", "b"],
        ] {
            let a = run(Tool::Git, expected.path(), args)?;
            let b = run(Tool::Rgit, actual.path(), args)?;
            assert_eq!(b.status.code(), a.status.code(), "{args:?}: {}", text(&b));
            assert!(stderr(&b).contains("main.lock"), "{}", text(&b));
            for root in [expected.path(), actual.path()] {
                assert_eq!(fs::read(root.join(".git/refs/heads/main.lock"))?, b"held\n");
                assert_eq!(rev(root, "refs/heads/main")?, head);
            }
        }
    }
    Ok(())
}

// upstream=t0602
/// fsck classifies a loose ref with unreadable content (refs and pointer
/// bits), a missing target and an invalid loose name like C Git, and one bad
/// ref never hides the commits other refs keep reachable.
#[test]
fn fsck_classifies_inconsistent_loose_refs_without_losing_roots() -> Result {
    let cases: [(&str, &str, &[u8]); 4] = [
        ("bad content", "refs/heads/bad", b"not-an-oid\n"),
        ("missing target", "refs/heads/missing", b""),
        ("invalid name", "refs/heads/.bad", b""),
        (
            "invalid name below a dot directory",
            "refs/heads/.dir/x",
            b"",
        ),
    ];
    for hash in HASHES {
        for (label, name, contents) in cases {
            let (expected, actual) = twins(|root| {
                init(root, hash, "files")?;
                commit_file(root, "a", "a\n", "a")?;
                commit_file(root, "a", "b\n", "b")?;
                // `side` alone keeps the second commit reachable.
                let tip = rev(root, "HEAD")?;
                git(root, &["update-ref", "refs/heads/side", &tip])?;
                git(root, &["reset", "-q", "--hard", "HEAD~1"])?;
                git(root, &["reflog", "expire", "--expire=now", "--all"])?;
                let path = root.join(".git").join(name);
                fs::create_dir_all(path.parent().ok_or("parent")?)?;
                let bytes = match label {
                    "missing target" => format!("{}1\n", "0".repeat(tip.len() - 1)).into_bytes(),
                    "bad content" => contents.to_vec(),
                    _ => format!("{tip}\n").into_bytes(),
                };
                fs::write(path, bytes)?;
                Ok(())
            })?;
            let a = run(Tool::Git, expected.path(), &["fsck", "--no-reflogs"])?;
            let b = run(Tool::Rgit, actual.path(), &["fsck", "--no-reflogs"])?;
            assert_eq!(
                b.status.code(),
                a.status.code(),
                "{hash} {label}\nrgit: {}\ngit: {}",
                text(&b),
                text(&a)
            );
            assert_eq!(stdout(&b), stdout(&a), "{hash} {label}");
            if label.starts_with("invalid name") {
                assert!(stderr(&b).contains("badRefName"), "{}", text(&b));
            }
            if label == "bad content" {
                assert!(stderr(&b).contains("refs/heads/bad: badRefContent"));
            }
        }
    }
    Ok(())
}

// upstream=t0614
/// A reftable whose newest table is damaged is a refs corruption for fsck,
/// and rgit refuses to read references from it rather than guessing.
#[test]
fn damaged_reftable_is_a_refs_corruption() -> Result {
    for hash in HASHES {
        let (expected, actual) = twins(|root| {
            init(root, hash, "reftable")?;
            commit_file(root, "a", "a\n", "a")?;
            git(root, &["branch", "x"])?;
            let list = fs::read_to_string(root.join(".git/reftable/tables.list"))?;
            let newest = list.lines().last().ok_or("no tables")?;
            let path = root.join(".git/reftable").join(newest);
            let mut bytes = fs::read(&path)?;
            bytes[..4].copy_from_slice(b"XXXX");
            let mut permissions = fs::metadata(&path)?.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(&path, permissions)?;
            fs::write(&path, bytes)?;
            Ok(())
        })?;
        let a = run(Tool::Git, expected.path(), &["fsck"])?;
        let b = run(Tool::Rgit, actual.path(), &["fsck"])?;
        // C Git's ref checker may crash on this table; its fsck still fails
        // with the refs bit.
        assert_ne!(a.status.code(), Some(0), "{}", text(&a));
        assert_eq!(b.status.code(), Some(8), "{}", text(&b));
        assert!(stderr(&b).contains("reftable"), "{}", text(&b));
        let listing = run(Tool::Rgit, actual.path(), &["show-ref"])?;
        assert_eq!(listing.status.code(), Some(128), "{}", text(&listing));
        assert!(listing.stdout.is_empty());
    }
    Ok(())
}

// upstream=t1400
/// A ref moves with its expected old ID; a stale expected ID then refuses
/// both update (128) and single deletion (1), and the replacement survives.
#[test]
fn stale_expected_old_ids_refuse_update_and_delete() -> Result {
    for hash in HASHES {
        for refs in BACKENDS {
            let (expected, actual) = twins(|root| {
                init(root, hash, refs)?;
                commit_file(root, "a", "a\n", "a")?;
                commit_file(root, "a", "b\n", "b")?;
                let first = rev(root, "HEAD~1")?;
                git(root, &["update-ref", "refs/x", &first])?;
                Ok(())
            })?;
            let first = rev(expected.path(), "HEAD~1")?;
            let second = rev(expected.path(), "HEAD")?;
            let stdin = format!("update refs/x {second} {first}\n");
            let steps: [(&[&str], &[u8]); 5] = [
                (&["update-ref", "refs/x", &second, &first], b""),
                (&["update-ref", "-d", "refs/x", &first], b""),
                (&["update-ref", "refs/x", &first, &first], b""),
                (&["update-ref", "--stdin"], stdin.as_bytes()),
                (&["update-ref", "-d", "refs/missing", &first], b""),
            ];
            for (args, input) in steps {
                let a = run_input(Tool::Git, expected.path(), args, input)?;
                let b = run_input(Tool::Rgit, actual.path(), args, input)?;
                assert_eq!(
                    b.status.code(),
                    a.status.code(),
                    "{hash} {refs} {args:?}\nrgit: {}\ngit: {}",
                    text(&b),
                    text(&a)
                );
                assert_eq!(refs_listing(actual.path())?, refs_listing(expected.path())?);
            }
            assert_eq!(rev(actual.path(), "refs/x")?, second);
        }
    }
    Ok(())
}

// upstream=t1404
/// One `update-ref --stdin` transaction that would nest a name as file and
/// directory (create a child and delete its parent, in both orders, with a
/// loose or packed parent; or two nested names) is refused whole on both
/// backends, as is a branch created under an existing one.
#[test]
fn update_ref_transactions_refuse_file_directory_overlaps() -> Result {
    let scenarios: [(&[&str], &str, bool); 11] = [
        (&["a"], "create A/b H\ndelete A H\n", false),
        (&["a"], "delete A H\ncreate A/b H\n", false),
        (&["a/b"], "delete A/b H\ncreate A H\n", false),
        (&[], "create A H\ncreate A/b H\n", false),
        (&[], "delete A\ncreate A/b H\n", false),
        (&["a"], "delete A/b\n", false),
        (&["a/b"], "delete A\n", false),
        (&["a/b", "c"], "create C/d H\ncreate A/b/c/d H\n", false),
        (&["a"], "verify A H\ncreate A/b H\n", false),
        (&["a/b"], "update A/b H\ncreate A H\n", false),
        (&["a"], "delete A H\ncreate B H\n", true),
    ];
    for refs in BACKENDS {
        for packed in [false, true] {
            if packed && refs == "reftable" {
                continue;
            }
            for (existing, script, succeeds) in scenarios {
                let (expected, actual) = twins(|root| {
                    init(root, "sha1", refs)?;
                    commit_file(root, "a", "a\n", "a")?;
                    let head = rev(root, "HEAD")?;
                    for name in existing {
                        git(root, &["update-ref", &format!("refs/x/{name}"), &head])?;
                    }
                    if packed {
                        git(root, &["pack-refs", "--all"])?;
                    }
                    Ok(())
                })?;
                let head = rev(expected.path(), "HEAD")?;
                let script = script
                    .replace('A', "refs/x/a")
                    .replace('B', "refs/x/b")
                    .replace('C', "refs/x/c")
                    .replace('H', &head);
                let label = format!("{refs} packed={packed} {existing:?} {script:?}");
                let a = run_input(
                    Tool::Git,
                    expected.path(),
                    &["update-ref", "--stdin"],
                    script.as_bytes(),
                )?;
                let b = run_input(
                    Tool::Rgit,
                    actual.path(),
                    &["update-ref", "--stdin"],
                    script.as_bytes(),
                )?;
                assert_eq!(a.status.success(), succeeds, "{label}: {}", text(&a));
                assert_eq!(
                    b.status.code(),
                    a.status.code(),
                    "{label}\nrgit: {}\ngit: {}",
                    text(&b),
                    text(&a)
                );
                assert_eq!(
                    refs_listing(actual.path())?,
                    refs_listing(expected.path())?,
                    "{label}"
                );
                for marker in ["at the same time", "exists; cannot create"] {
                    if stderr(&a).contains(marker) {
                        assert!(stderr(&b).contains(marker), "{label}: {}", text(&b));
                    }
                }
            }
        }
        // Single-ref writers check the same name space.
        let (expected, actual) = twins(|root| {
            init(root, "sha1", refs)?;
            commit_file(root, "a", "a\n", "a")?;
            git(root, &["branch", "x"])?;
            git(root, &["branch", "y/z"])?;
            Ok(())
        })?;
        for args in [
            &["branch", "x/y"][..],
            &["branch", "y"],
            &["update-ref", "refs/heads/x/q", "HEAD"],
            &["update-ref", "-d", "refs/heads/x/q"],
            &["branch", "-m", "y/z", "x/q"],
        ] {
            let a = run(Tool::Git, expected.path(), args)?;
            let b = run(Tool::Rgit, actual.path(), args)?;
            assert_eq!(
                b.status.code(),
                a.status.code(),
                "{refs} {args:?}: {}",
                text(&b)
            );
            assert_eq!(
                refs_listing(actual.path())?,
                refs_listing(expected.path())?,
                "{args:?}"
            );
        }
        for args in [
            ["branch", "-m", "x", "x/sub"],
            ["branch", "-m", "x/sub", "x"],
        ] {
            let renamed = run(Tool::Rgit, actual.path(), &args)?;
            let reference = run(Tool::Git, expected.path(), &args)?;
            assert!(reference.status.success(), "{}", text(&reference));
            assert!(renamed.status.success(), "{}", text(&renamed));
            assert_eq!(refs_listing(actual.path())?, refs_listing(expected.path())?);
        }
    }
    Ok(())
}

// upstream=t1415
/// Worktree-private refs (`refs/worktree/`, `refs/bisect/`) resolve per
/// worktree while ordinary refs are shared, from both worktrees.
#[test]
fn per_worktree_and_shared_ref_namespaces_match_c_git() -> Result {
    for hash in HASHES {
        let fixture = tempfile::tempdir()?;
        let main = fixture.path().join("main");
        init(&main, hash, "files")?;
        commit_file(&main, "a", "a\n", "a")?;
        commit_file(&main, "a", "b\n", "b")?;
        let (first, second) = (rev(&main, "HEAD~1")?, rev(&main, "HEAD")?);
        git(&main, &["worktree", "add", "-q", "../wt", "-b", "wtb"])?;
        let wt = fixture.path().join("wt");
        git(&main, &["update-ref", "refs/worktree/x", &first])?;
        git(&main, &["update-ref", "refs/bisect/bad", &first])?;
        git(&wt, &["update-ref", "refs/worktree/x", &second])?;
        git(&wt, &["update-ref", "refs/bisect/bad", &second])?;
        git(&wt, &["update-ref", "refs/heads/shared", &second])?;
        for dir in [&main, &wt] {
            for args in [
                &["for-each-ref", "--format=%(refname) %(objectname)"][..],
                &[
                    "rev-parse",
                    "refs/worktree/x",
                    "refs/bisect/bad",
                    "refs/heads/shared",
                ],
                &["show-ref"],
                &["rev-parse", "--symbolic-full-name", "HEAD"],
            ] {
                let a = run(Tool::Git, dir, args)?;
                let b = run(Tool::Rgit, dir, args)?;
                assert_eq!(b.status.code(), a.status.code(), "{args:?}: {}", text(&b));
                assert_eq!(stdout(&b), stdout(&a), "{} {args:?}", dir.display());
            }
        }
    }
    Ok(())
}

// upstream=t1416
/// Out of scope: rgit never runs a `reference-transaction` hook for local
/// ref writes (docs/compatibility.md lists the hooks the CLI runs). C Git
/// lets the hook abort in the prepared phase; rgit publishes without ever
/// executing the hook.
#[cfg(unix)]
#[test]
fn reference_transaction_hook_is_never_executed_locally() -> Result {
    let (expected, actual) = twins(|root| {
        init(root, "sha1", "files")?;
        commit_file(root, "a", "a\n", "a")?;
        let marker = root.join(".git/hook-ran");
        support::write_executable(
            &root.join(".git/hooks/reference-transaction"),
            format!(
                "#!/bin/sh\necho \"$1\" >> '{}'\n[ \"$1\" = prepared ] && exit 1\nexit 0\n",
                marker.display()
            ),
        )?;
        Ok(())
    })?;
    let a = run(
        Tool::Git,
        expected.path(),
        &["update-ref", "refs/heads/x", "HEAD"],
    )?;
    assert_eq!(a.status.code(), Some(128), "{}", text(&a));
    assert!(expected.path().join(".git/hook-ran").exists());
    assert!(
        run(
            Tool::Git,
            expected.path(),
            &["rev-parse", "--verify", "-q", "refs/heads/x"]
        )?
        .stdout
        .is_empty()
    );
    let b = run(
        Tool::Rgit,
        actual.path(),
        &["update-ref", "refs/heads/x", "HEAD"],
    )?;
    assert_eq!(b.status.code(), Some(0), "{}", text(&b));
    assert!(!actual.path().join(".git/hook-ran").exists());
    assert_eq!(
        rev(actual.path(), "refs/heads/x")?,
        rev(actual.path(), "HEAD")?
    );
    Ok(())
}

// upstream=t1422
/// `show-ref --exists` exits 0 for a stored ref whose target is dangling or
/// whose object is missing, and 2 for an absent, unqualified or directory
/// name.
#[test]
fn show_ref_exists_distinguishes_stored_refs_from_names() -> Result {
    for hash in HASHES {
        for refs in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, refs)?;
            commit_file(root, "a", "a\n", "a")?;
            git(
                root,
                &["symbolic-ref", "refs/heads/dangle", "refs/heads/nope"],
            )?;
            let mut names = vec![
                "refs/heads/main",
                "refs/heads/dangle",
                "refs/heads/nope",
                "main",
                "refs/heads",
                "refs",
                "HEAD",
            ];
            if refs == "files" {
                let width = rev(root, "HEAD")?.len();
                fs::write(
                    root.join(".git/refs/heads/missobj"),
                    format!("{}\n", "1".repeat(width)),
                )?;
                names.push("refs/heads/missobj");
            }
            for name in names {
                let args = ["show-ref", "--exists", name];
                let a = run(Tool::Git, root, &args)?;
                let b = run(Tool::Rgit, root, &args)?;
                assert_eq!(
                    b.status.code(),
                    a.status.code(),
                    "{hash} {refs} {name}: {}",
                    text(&b)
                );
                assert_eq!(stdout(&b), stdout(&a));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Section 3: index, pathspec, checkout and worktrees
// ---------------------------------------------------------------------------

// upstream=t0093
/// `write-tree` refuses a hand-made index holding a gitlink `a` and a child
/// `a/b`, whether adjacent or separated by a sorting neighbor (`a+`, `a-`,
/// `a.c`), and writes the tree of a consistent index identically.
#[test]
fn write_tree_refuses_nonadjacent_gitlink_child_conflicts() -> Result {
    for hash in HASHES {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files")?;
        let blob = stdout(&run_input(
            Tool::Git,
            root,
            &["hash-object", "-w", "--stdin"],
            b"x\n",
        )?)
        .trim()
        .to_owned();
        let empty = git_out(root, &["mktree"])?.trim().to_owned();
        let commit = git_out(root, &["commit-tree", &empty, "-m", "c"])?
            .trim()
            .to_owned();
        let hash_len = blob.len() / 2;
        for neighbor in [None, Some(&b"a+"[..]), Some(b"a-"), Some(b"a.c")] {
            let mut entries: Vec<(&[u8], u32, &str)> = vec![(b"a", 0o160000, &commit)];
            if let Some(neighbor) = neighbor {
                entries.push((neighbor, 0o100644, &blob));
            }
            entries.push((b"a/b", 0o100644, &blob));
            fs::write(root.join(".git/index"), index_v2(&entries, hash_len)?)?;
            for tool in TOOLS {
                let output = run(tool, root, &["write-tree"])?;
                assert_eq!(
                    output.status.code(),
                    Some(128),
                    "{tool:?} {neighbor:?}: {}",
                    text(&output)
                );
                assert!(output.stdout.is_empty());
            }
        }
        // Control: the same entries without the child are a valid tree.
        let entries: Vec<(&[u8], u32, &str)> =
            vec![(b"a", 0o160000, &commit), (b"a-", 0o100644, &blob)];
        fs::write(root.join(".git/index"), index_v2(&entries, hash_len)?)?;
        let a = run(Tool::Git, root, &["write-tree"])?;
        let b = run(Tool::Rgit, root, &["write-tree"])?;
        assert!(a.status.success() && b.status.success(), "{}", text(&b));
        assert_eq!(stdout(&b), stdout(&a));
    }
    Ok(())
}

fn set_mtime(path: &Path, seconds: u64) -> Result {
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(time)?;
    Ok(())
}

// upstream=t1701
/// With a split index, a racily clean entry rewritten with the same size and
/// timestamp is still reported modified, before and after the shared index
/// is replaced.
#[test]
fn split_index_racily_clean_rewrite_is_detected() -> Result {
    const STAMP: u64 = 1_767_225_600;
    for hash in HASHES {
        let (expected, actual) = twins(|root| {
            init(root, hash, "files")?;
            git(root, &["config", "core.splitIndex", "true"])?;
            git(root, &["config", "splitIndex.maxPercentChange", "100"])?;
            git(root, &["config", "core.trustctime", "false"])?;
            fs::write(root.join("f"), "one\n")?;
            fs::write(root.join("g"), "x\n")?;
            git(root, &["add", "f", "g"])?;
            git(root, &["commit", "-q", "-m", "a"])?;
            git(root, &["update-index", "--split-index"])?;
            set_mtime(&root.join("f"), STAMP)?;
            git(root, &["update-index", "--refresh"])?;
            fs::write(root.join("f"), "two\n")?;
            set_mtime(&root.join("f"), STAMP)?;
            set_mtime(&root.join(".git/index"), STAMP)?;
            Ok(())
        })?;
        for transition in [false, true] {
            if transition {
                for root in [expected.path(), actual.path()] {
                    git(root, &["update-index", "--split-index"])?;
                    set_mtime(&root.join(".git/index"), STAMP)?;
                }
            }
            for args in [&["status", "--porcelain"][..], &["diff", "--name-only"]] {
                let a = run(Tool::Git, expected.path(), args)?;
                let b = run(Tool::Rgit, actual.path(), args)?;
                assert_eq!(b.status.code(), a.status.code(), "{args:?}");
                assert_eq!(
                    stdout(&b),
                    stdout(&a),
                    "{hash} transition={transition} {args:?}"
                );
                assert!(stdout(&a).contains('f'), "{}", text(&a));
            }
        }
    }
    Ok(())
}

// upstream=t2081
/// Out of scope (no parallel checkout): on a case-insensitive filesystem C
/// Git checks out case-colliding index entries with one survivor, while rgit
/// refuses the colliding spellings before writing (docs/compatibility.md).
#[test]
fn case_colliding_checkout_is_refused_before_writing() -> Result {
    let probe = tempfile::tempdir()?;
    fs::write(probe.path().join("Probe"), "")?;
    if !probe.path().join("probe").exists() {
        eprintln!("SKIP: case-sensitive filesystem has no colliding spellings");
        return Ok(());
    }
    let (expected, actual) = twins(|root| {
        init(root, "sha1", "files")?;
        commit_file(root, "base", "base\n", "base")?;
        git(root, &["checkout", "-q", "-b", "col"])?;
        let upper = stdout(&run_input(
            Tool::Git,
            root,
            &["hash-object", "-w", "--stdin"],
            b"upper\n",
        )?);
        let lower = stdout(&run_input(
            Tool::Git,
            root,
            &["hash-object", "-w", "--stdin"],
            b"lower\n",
        )?);
        let info = format!(
            "100644 blob {}\tFile\n100644 blob {}\tfile\n",
            upper.trim(),
            lower.trim()
        );
        run_input(
            Tool::Git,
            root,
            &["update-index", "--index-info"],
            info.as_bytes(),
        )?;
        git(root, &["commit", "-q", "-m", "collide"])?;
        git(root, &["checkout", "-q", "-f", "main"])?;
        git(root, &["clean", "-fdq"])?;
        Ok(())
    })?;
    let a = run(Tool::Git, expected.path(), &["switch", "col"])?;
    assert!(a.status.success(), "{}", text(&a));
    let before = tree_bytes(actual.path())?;
    let b = run(Tool::Rgit, actual.path(), &["switch", "col"])?;
    assert_eq!(b.status.code(), Some(128), "{}", text(&b));
    assert_eq!(tree_bytes(actual.path())?, before);
    assert_eq!(
        git_out(actual.path(), &["symbolic-ref", "HEAD"])?,
        "refs/heads/main\n"
    );
    Ok(())
}

// upstream=t6137
/// Names containing `*`, `?` and `[` match as globs by default, literally
/// with `:(literal)` or GIT_LITERAL_PATHSPECS, and C Git's exact-name-first
/// rule picks `a[x]b` for the spec `a[x]b`, in `add` and `ls-files`.
#[cfg(unix)]
#[test]
fn wildcard_and_literal_pathspecs_select_the_same_paths() -> Result {
    let names = ["a*b", "aXb", "a?b", "a[x]b", "ax", "q"];
    let specs = [
        "a*b",
        ":(literal)a*b",
        "a?b",
        ":(literal)a?b",
        "a[x]b",
        ":(literal)a[x]b",
        ":(glob)a?b",
        ":(glob)a*",
    ];
    let (expected, actual) = twins(|root| {
        init(root, "sha1", "files")?;
        for name in names {
            fs::write(root.join(name), format!("{name}\n"))?;
        }
        Ok(())
    })?;
    for spec in specs {
        for (tool, root) in [(Tool::Git, expected.path()), (Tool::Rgit, actual.path())] {
            let _ = fs::remove_file(root.join(".git/index"));
            let output = run(tool, root, &["add", "--", spec])?;
            assert!(
                output.status.success(),
                "{tool:?} {spec}: {}",
                text(&output)
            );
        }
        assert_eq!(
            git_out(actual.path(), &["ls-files"])?,
            git_out(expected.path(), &["ls-files"])?,
            "add {spec}"
        );
    }
    git(expected.path(), &["add", "-A"])?;
    for spec in specs {
        for literal in [false, true] {
            let mut command = command(Tool::Rgit, expected.path());
            let mut reference = git_command(expected.path());
            if literal {
                command.env("GIT_LITERAL_PATHSPECS", "1");
                reference.env("GIT_LITERAL_PATHSPECS", "1");
            }
            let b = command.args(["ls-files", "--", spec]).output()?;
            let a = reference.args(["ls-files", "--", spec]).output()?;
            assert_eq!(b.status.code(), a.status.code(), "{spec} {literal}");
            assert_eq!(stdout(&b), stdout(&a), "ls-files {spec} literal={literal}");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Section 4: history rewriting and patch application
// ---------------------------------------------------------------------------

// upstream=t3404
/// An interactive rebase whose todo names an unknown command is refused by
/// rgit before any write (C Git instead stops for `--edit-todo`), and an
/// `edit` stop amended then continued yields C Git's commit order.
#[cfg(unix)]
#[test]
fn interactive_rebase_invalid_todo_and_edit_stop() -> Result {
    let fixture = tempfile::tempdir()?;
    let bogus = fixture.path().join("bogus.sh");
    support::write_executable(
        &bogus,
        "#!/bin/sh\nsed -e '2s/^pick/bogus/' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
    )?;
    let edit = fixture.path().join("edit.sh");
    support::write_executable(
        &edit,
        "#!/bin/sh\nsed -e '1s/^pick/edit/' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
    )?;
    let (expected, actual) = twins(|root| {
        init(root, "sha1", "files")?;
        for i in 1..=3 {
            commit_file(root, &format!("f{i}"), &format!("{i}\n"), &format!("c{i}"))?;
        }
        Ok(())
    })?;
    let head = rev(actual.path(), "HEAD")?;
    let index = fs::read(actual.path().join(".git/index"))?;
    let a = command(Tool::Git, expected.path())
        .env("GIT_SEQUENCE_EDITOR", &bogus)
        .args(["rebase", "-i", "HEAD~2"])
        .output()?;
    assert_eq!(a.status.code(), Some(1), "{}", text(&a));
    assert!(expected.path().join(".git/rebase-merge").exists());
    git(expected.path(), &["rebase", "--abort"])?;
    let b = command(Tool::Rgit, actual.path())
        .env("GIT_SEQUENCE_EDITOR", &bogus)
        .args(["rebase", "-i", "HEAD~2"])
        .output()?;
    assert_eq!(b.status.code(), Some(128), "{}", text(&b));
    assert_eq!(rev(actual.path(), "HEAD")?, head);
    assert_eq!(
        git_out(actual.path(), &["symbolic-ref", "HEAD"])?,
        "refs/heads/main\n"
    );
    assert_eq!(fs::read(actual.path().join(".git/index"))?, index);
    assert!(!actual.path().join(".git/rebase-merge").exists());
    for (tool, root) in [(Tool::Git, expected.path()), (Tool::Rgit, actual.path())] {
        let stop = command(tool, root)
            .env("GIT_SEQUENCE_EDITOR", &edit)
            .args(["rebase", "-i", "HEAD~2"])
            .output()?;
        assert!(stop.status.success(), "{tool:?}: {}", text(&stop));
        fs::write(root.join("f2"), "2\nextra\n")?;
        git(root, &["add", "f2"])?;
        let amend = run(tool, root, &["commit", "-q", "--amend", "-m", "c2-amended"])?;
        assert!(amend.status.success(), "{tool:?}: {}", text(&amend));
        let resume = run(tool, root, &["rebase", "--continue"])?;
        assert!(resume.status.success(), "{tool:?}: {}", text(&resume));
    }
    assert_eq!(
        git_out(actual.path(), &["log", "--format=%H %s"])?,
        git_out(expected.path(), &["log", "--format=%H %s"])?
    );
    Ok(())
}

// upstream=t3505
/// Cherry-picking a change already in `HEAD`: `--empty=drop` keeps the tip
/// and leaves no state, `--empty=keep` records an empty commit and
/// `--empty=stop` stops, as in C Git. A bad value is a usage error and
/// `revert` has no `--empty`. The default stops like `--empty=stop`.
#[test]
fn cherry_pick_empty_modes_match_or_refuse_before_writing() -> Result {
    let build = |root: &Path| -> Result {
        init(root, "sha1", "files")?;
        commit_file(root, "f", "base\n", "base")?;
        git(root, &["checkout", "-q", "-b", "side"])?;
        commit_file(root, "f", "change\n", "change")?;
        git(root, &["checkout", "-q", "main"])?;
        commit_file(root, "f", "change\n", "same change")?;
        Ok(())
    };
    let state = |root: &Path| -> Result<(String, String, String, bool)> {
        Ok((
            rev(root, "HEAD")?,
            git_out(root, &["ls-files", "-s"])?,
            git_out(root, &["status", "--porcelain"])?,
            root.join(".git/CHERRY_PICK_HEAD").exists(),
        ))
    };
    let (expected, actual) = twins(build)?;
    let pick = rev(expected.path(), "side")?;
    let before = state(actual.path())?;
    let a = run(
        Tool::Git,
        expected.path(),
        &["cherry-pick", "--empty=drop", &pick],
    )?;
    let b = run(
        Tool::Rgit,
        actual.path(),
        &["cherry-pick", "--empty=drop", &pick],
    )?;
    assert_eq!(b.status.code(), a.status.code(), "{}", text(&b));
    assert_eq!(state(actual.path())?, state(expected.path())?);
    assert_eq!(state(actual.path())?, before);
    for (args, code) in [
        (&["cherry-pick", "--empty=keep", &pick][..], 0),
        (&["cherry-pick", "--empty=stop", &pick], 1),
    ] {
        let a = run(Tool::Git, expected.path(), args)?;
        let b = run(Tool::Rgit, actual.path(), args)?;
        assert_eq!(a.status.code(), Some(code), "{args:?}: {}", text(&a));
        assert_eq!(b.status.code(), Some(code), "{args:?}: {}", text(&b));
        assert_eq!(
            git_out(actual.path(), &["log", "--format=%T %s"])?,
            git_out(expected.path(), &["log", "--format=%T %s"])?,
            "{args:?}"
        );
        assert_eq!(state(actual.path())?.1, state(expected.path())?.1);
        assert_eq!(state(actual.path())?.3, state(expected.path())?.3);
        for (tool, root) in [(Tool::Git, expected.path()), (Tool::Rgit, actual.path())] {
            if code == 1 {
                let abort = run(tool, root, &["cherry-pick", "--abort"])?;
                assert!(abort.status.success(), "{tool:?}: {}", text(&abort));
            } else {
                git(root, &["reset", "-q", "--hard", "HEAD~1"])?;
            }
        }
        assert_eq!(state(actual.path())?, before, "{args:?}");
    }
    for args in [
        &["cherry-pick", "--empty=bogus", &pick][..],
        &["revert", "--empty=drop", &pick],
    ] {
        let a = run(Tool::Git, expected.path(), args)?;
        let b = run(Tool::Rgit, actual.path(), args)?;
        assert_eq!(b.status.code(), a.status.code(), "{args:?}: {}", text(&b));
        assert_eq!(state(actual.path())?, before, "{args:?}");
    }
    let args = ["cherry-pick", &pick];
    let oracle = run(Tool::Git, expected.path(), &args)?;
    let default = run(Tool::Rgit, actual.path(), &args)?;
    assert_eq!(oracle.status.code(), Some(1));
    assert_eq!(
        default.status.code(),
        oracle.status.code(),
        "{}",
        text(&default)
    );
    assert_eq!(state(actual.path())?, state(expected.path())?);
    assert!(state(actual.path())?.3);
    Ok(())
}

// upstream=t3507
/// A conflicting cherry-pick leaves the unmerged stages and
/// CHERRY_PICK_HEAD; `--continue` and a new pick are refused while conflicts
/// remain, and resolving then continuing matches C Git's history.
#[test]
fn conflicted_cherry_pick_refuses_until_resolved() -> Result {
    for refs in BACKENDS {
        let (expected, actual) = twins(|root| {
            init(root, "sha1", refs)?;
            commit_file(root, "f", "base\n", "base")?;
            git(root, &["checkout", "-q", "-b", "side"])?;
            commit_file(root, "f", "theirs\n", "theirs")?;
            git(root, &["checkout", "-q", "main"])?;
            commit_file(root, "f", "ours\n", "ours")?;
            Ok(())
        })?;
        let pick = rev(expected.path(), "side")?;
        let head = rev(expected.path(), "HEAD")?;
        for args in [
            &["cherry-pick", &pick][..],
            &["cherry-pick", "--continue"],
            &["cherry-pick", &pick],
        ] {
            let a = run(Tool::Git, expected.path(), args)?;
            let b = run(Tool::Rgit, actual.path(), args)?;
            assert_eq!(
                b.status.code(),
                a.status.code(),
                "{refs} {args:?}: {}",
                text(&b)
            );
            assert_eq!(rev(actual.path(), "HEAD")?, head);
            assert_eq!(
                git_out(actual.path(), &["ls-files", "-u"])?,
                git_out(expected.path(), &["ls-files", "-u"])?
            );
        }
        if refs == "files" {
            assert!(actual.path().join(".git/CHERRY_PICK_HEAD").exists());
        }
        for (tool, root) in [(Tool::Git, expected.path()), (Tool::Rgit, actual.path())] {
            fs::write(root.join("f"), "resolved\n")?;
            git(root, &["add", "f"])?;
            let resume = command(tool, root)
                .env("GIT_EDITOR", "true")
                .args(["cherry-pick", "--continue"])
                .output()?;
            assert!(resume.status.success(), "{tool:?}: {}", text(&resume));
        }
        assert_eq!(
            git_out(actual.path(), &["log", "--format=%H %s"])?,
            git_out(expected.path(), &["log", "--format=%H %s"])?
        );
        assert!(!actual.path().join(".git/CHERRY_PICK_HEAD").exists());
    }
    Ok(())
}

// upstream=t3906
/// Out of scope: rgit's stash refuses an index holding a gitlink
/// ("special index entries") before writing anything, where C Git stashes
/// the superproject and leaves the nested repository alone.
#[test]
fn stash_with_submodule_changes_is_refused_before_writing() -> Result {
    let fixture = tempfile::tempdir()?;
    let sub = fixture.path().join("sub");
    init(&sub, "sha1", "files")?;
    commit_file(&sub, "s", "s\n", "s1")?;
    commit_file(&sub, "s", "s2\n", "s2")?;
    let (expected, actual) = twins(|root| {
        init(root, "sha1", "files")?;
        commit_file(root, "a", "a\n", "a")?;
        git(
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                sub.to_str().ok_or("path")?,
                "sm",
            ],
        )?;
        git(root, &["commit", "-q", "-m", "sm"])?;
        git(&root.join("sm"), &["checkout", "-q", "HEAD~1"])?;
        fs::write(root.join("a"), "a\nb\n")?;
        Ok(())
    })?;
    let a = run(Tool::Git, expected.path(), &["stash", "push"])?;
    assert!(a.status.success(), "{}", text(&a));
    assert_eq!(
        git_out(expected.path(), &["status", "--porcelain"])?,
        " M sm\n"
    );
    let index = fs::read(actual.path().join(".git/index"))?;
    let sm_head = rev(&actual.path().join("sm"), "HEAD")?;
    let b = run(Tool::Rgit, actual.path(), &["stash", "push"])?;
    assert_eq!(b.status.code(), Some(128), "{}", text(&b));
    assert_eq!(fs::read(actual.path().join(".git/index"))?, index);
    assert_eq!(fs::read(actual.path().join("a"))?, b"a\nb\n");
    assert_eq!(rev(&actual.path().join("sm"), "HEAD")?, sm_head);
    assert!(git_out(actual.path(), &["stash", "list"])?.is_empty());
    Ok(())
}

// upstream=t4122
/// A patch whose path crosses a symlink (untracked to the outside, or
/// tracked inside the repository) is refused without writing through the
/// link. C Git exits 1 where rgit exits 128 (documented). Under `--index`
/// C Git writes through an untracked symlink to the outside; rgit refuses.
/// `--cached` touches only the index in both tools.
#[cfg(unix)]
#[test]
fn apply_refuses_paths_beyond_a_symbolic_link() -> Result {
    let modify_outside =
        b"diff --git a/s/f b/s/f\n--- a/s/f\n+++ b/s/f\n@@ -1 +1 @@\n-secret\n+pwned\n";
    let create_outside =
        b"diff --git a/s/new b/s/new\nnew file mode 100644\n--- /dev/null\n+++ b/s/new\n@@ -0,0 +1 @@\n+x\n";
    let modify_inside =
        b"diff --git a/ind/f b/ind/f\n--- a/ind/f\n+++ b/ind/f\n@@ -1 +1 @@\n-orig\n+pwned\n";
    let cases: [(&str, &[&str], &[u8]); 5] = [
        ("modify outside", &["apply"], modify_outside),
        ("create outside", &["apply"], create_outside),
        ("modify inside", &["apply"], modify_inside),
        ("index create", &["apply", "--index"], create_outside),
        ("cached create", &["apply", "--cached"], create_outside),
    ];
    for (label, args, patch) in cases {
        let mut results = Vec::new();
        for tool in TOOLS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path().join("repo");
            let outside = fixture.path().join("outside");
            fs::create_dir(&outside)?;
            fs::write(outside.join("f"), "secret\n")?;
            init(&root, "sha1", "files")?;
            commit_file(&root, "d/f", "orig\n", "d")?;
            std::os::unix::fs::symlink("d", root.join("ind"))?;
            git(&root, &["add", "ind"])?;
            git(&root, &["commit", "-q", "-m", "ind"])?;
            std::os::unix::fs::symlink(&outside, root.join("s"))?;
            let index = git_out(&root, &["ls-files", "-s"])?;
            let output = run_input(tool, &root, args, patch)?;
            assert_eq!(
                fs::read(outside.join("f"))?,
                b"secret\n",
                "{tool:?} {label}"
            );
            assert_eq!(fs::read(root.join("d/f"))?, b"orig\n", "{tool:?} {label}");
            let wrote_outside = outside.join("new").exists();
            let index_changed = git_out(&root, &["ls-files", "-s"])? != index;
            results.push((
                output.status.code(),
                wrote_outside,
                index_changed,
                git_out(&root, &["ls-files", "-s"])?,
            ));
            if tool == Tool::Rgit && label != "cached create" {
                assert_eq!(
                    output.status.code(),
                    Some(128),
                    "{label}: {}",
                    text(&output)
                );
                assert!(!wrote_outside && !index_changed, "{label}");
            }
        }
        match label {
            "index create" => {
                // C Git follows the untracked link; rgit refuses (above).
                assert_eq!(results[0].0, Some(0));
                assert!(results[0].1);
            }
            "cached create" => {
                assert_eq!(results[1].0, results[0].0);
                assert_eq!(results[1].3, results[0].3);
                assert!(!results[0].1 && !results[1].1);
            }
            _ => {
                assert_eq!(results[0].0, Some(1), "{label}");
                assert!(!results[0].1 && !results[0].2, "{label}");
            }
        }
    }
    Ok(())
}

// upstream=t4135
/// Patches naming quoted paths (tab, octal UTF-8, quote, backslash) and an
/// unquoted path with a space apply to the decoded targets; differing
/// old/new headers select the new name as in C Git.
#[cfg(unix)]
#[test]
fn apply_decodes_quoted_and_unusual_path_bytes() -> Result {
    let names: [&[u8]; 5] = [
        b"tab\tname",
        b"sp ace",
        b"oct\xc3\xa9",
        b"quo\"te",
        b"back\\slash",
    ];
    let (expected, actual) = twins(|root| {
        init(root, "sha1", "files")?;
        for name in names {
            fs::write(root.join(raw_name(name)), "old\n")?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-q", "-m", "base"])?;
        Ok(())
    })?;
    for name in names {
        fs::write(expected.path().join(raw_name(name)), "new\n")?;
    }
    let patch = git(expected.path(), &["diff"])?.stdout;
    assert!(String::from_utf8_lossy(&patch).contains("tab\\tname"));
    git(expected.path(), &["reset", "-q", "--hard"])?;
    let renamed = b"diff --git \"a/tab\\tname\" \"b/tab\\tname\"\n--- \"a/tab\\tname\"\n+++ \"b/other\"\n@@ -1 +1 @@\n-old\n+new\n";
    for (args, input) in [
        (&["apply", "--index"][..], patch.as_slice()),
        (&["apply"], &renamed[..]),
    ] {
        for root in [expected.path(), actual.path()] {
            git(root, &["reset", "-q", "--hard"])?;
            let _ = fs::remove_file(root.join("other"));
        }
        let a = run_input(Tool::Git, expected.path(), args, input)?;
        let b = run_input(Tool::Rgit, actual.path(), args, input)?;
        assert_eq!(b.status.code(), a.status.code(), "{args:?}: {}", text(&b));
        assert_eq!(
            tree_bytes(actual.path())?,
            tree_bytes(expected.path())?,
            "{args:?}"
        );
        assert_eq!(
            git_out(actual.path(), &["ls-files", "-s", "-z"])?,
            git_out(expected.path(), &["ls-files", "-s", "-z"])?,
            "{args:?}"
        );
    }
    Ok(())
}

#[cfg(unix)]
fn raw_name(bytes: &[u8]) -> &std::ffi::OsStr {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(bytes)
}

// ---------------------------------------------------------------------------
// Section 5: object storage, packs and graph integrity
// ---------------------------------------------------------------------------

// upstream=t0410
/// A filtered clone can report or omit promised blobs without fetching them.
/// Both rev-list and fsck accept the gaps recorded by the promisor pack.
#[test]
fn filtered_clone_missing_objects_match_c_git() -> Result {
    let fixture = tempfile::tempdir()?;
    let source = fixture.path().join("src");
    init(&source, "sha1", "files")?;
    git(&source, &["config", "uploadpack.allowFilter", "true"])?;
    git(
        &source,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    )?;
    commit_file(&source, "f1", "1\n", "c1")?;
    commit_file(&source, "f2", "2\n", "c2")?;
    let url = format!("file://{}", source.display());
    git(
        fixture.path(),
        &[
            "clone",
            "-q",
            "--no-local",
            "--filter=blob:none",
            "--no-checkout",
            &url,
            "clone",
        ],
    )?;
    let clone = fixture.path().join("clone");
    for args in [
        &["rev-list", "--objects", "--missing=print", "HEAD"][..],
        &["rev-list", "--objects", "--missing=allow-any", "HEAD"],
        &["rev-list", "--objects", "--missing=allow-promisor", "HEAD"],
        &["fsck"],
    ] {
        let a = run(Tool::Git, &clone, args)?;
        assert!(a.status.success(), "{args:?}: {}", text(&a));
        let b = run(Tool::Rgit, &clone, args)?;
        assert_eq!(b.status.code(), a.status.code(), "{args:?}: {}", text(&b));
        assert_eq!(stdout(&b), stdout(&a), "{args:?}");
    }
    Ok(())
}

// upstream=t1450
/// fsck reports a missing object only when it is reachable: a broken parent
/// of a referenced commit is an error, while unreachable commits and trees
/// naming absent objects are only dangling, as in C Git.
#[test]
fn fsck_distinguishes_missing_dependencies_from_dangling_objects() -> Result {
    for hash in HASHES {
        for reachable in [false, true] {
            let (expected, actual) = twins(|root| {
                init(root, hash, "files")?;
                commit_file(root, "a", "a\n", "a")?;
                let tree = rev(root, "HEAD^{tree}")?;
                let absent = format!("{}1", "0".repeat(tree.len() - 1));
                let commit = format!(
                    "tree {tree}\nparent {absent}\nauthor A <a@b> 1 +0000\ncommitter A <a@b> 1 +0000\n\nmissing parent\n"
                );
                let id = stdout(&run_input(
                    Tool::Git,
                    root,
                    &[
                        "hash-object",
                        "-t",
                        "commit",
                        "-w",
                        "--stdin",
                        "--literally",
                    ],
                    commit.as_bytes(),
                )?);
                let mut entry = b"100644 x\0".to_vec();
                entry.extend(unhex(&format!("{}2", "0".repeat(tree.len() - 1)))?);
                run_input(
                    Tool::Git,
                    root,
                    &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"],
                    &entry,
                )?;
                if reachable {
                    git(root, &["update-ref", "refs/heads/broken", id.trim()])?;
                }
                Ok(())
            })?;
            for args in [
                &["fsck"][..],
                &["fsck", "--no-dangling"],
                &["fsck", "--connectivity-only"],
            ] {
                let a = run(Tool::Git, expected.path(), args)?;
                let b = run(Tool::Rgit, actual.path(), args)?;
                assert_eq!(
                    b.status.code(),
                    a.status.code(),
                    "{hash} reachable={reachable} {args:?}\nrgit: {}\ngit: {}",
                    text(&b),
                    text(&a)
                );
                assert_eq!(
                    stdout(&b),
                    stdout(&a),
                    "{hash} reachable={reachable} {args:?}"
                );
            }
        }
    }
    Ok(())
}

fn packed_fixture(root: &Path, hash: &str) -> Result {
    init(root, hash, "files")?;
    for i in 1..=3 {
        let lines: String = (1..=i * 100).map(|n| format!("{n}\n")).collect();
        commit_file(root, "f", &lines, &format!("c{i}"))?;
    }
    git(root, &["repack", "-adq"])?;
    Ok(())
}

fn only_pack(root: &Path) -> Result<std::path::PathBuf> {
    let pack = root.join(".git/objects/pack");
    let mut found = Vec::new();
    for entry in fs::read_dir(&pack)? {
        let path = entry?.path();
        if path.extension() == Some(std::ffi::OsStr::new("pack")) {
            found.push(path);
        }
    }
    assert_eq!(found.len(), 1, "{found:?}");
    Ok(found.remove(0))
}

fn make_writable(path: &Path) -> Result {
    let mut permissions = fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

// upstream=t5303
/// Damaged pack data fails `verify-pack` (1), object reads (128) and fsck in
/// both tools, and a redundant loose copy does not mask the damage.
#[test]
fn damaged_pack_data_fails_verification_and_reads() -> Result {
    for hash in HASHES {
        let (expected, actual) = twins(|root| packed_fixture(root, hash))?;
        let blob = rev(expected.path(), "HEAD:f")?;
        for root in [expected.path(), actual.path()] {
            let pack = only_pack(root)?;
            let idx = pack.with_extension("idx");
            let listing = stdout(&run_input(
                Tool::Git,
                root,
                &["show-index", "--object-format", hash],
                &fs::read(&idx)?,
            )?);
            let offset: usize = listing
                .lines()
                .find(|line| line.contains(&blob))
                .and_then(|line| line.split(' ').next())
                .ok_or("offset")?
                .parse()?;
            make_writable(&pack)?;
            let mut bytes = fs::read(&pack)?;
            for byte in &mut bytes[offset + 4..offset + 7] {
                *byte = 0xff;
            }
            fs::write(&pack, bytes)?;
        }
        let pack = only_pack(expected.path())?;
        let pack_name = format!(
            ".git/objects/pack/{}",
            pack.file_name().ok_or("name")?.to_string_lossy()
        );
        for args in [&["verify-pack", &pack_name][..], &["cat-file", "-p", &blob]] {
            let a = run(Tool::Git, expected.path(), args)?;
            let b = run(Tool::Rgit, actual.path(), args)?;
            assert_eq!(
                b.status.code(),
                a.status.code(),
                "{hash} {args:?}: {}",
                text(&b)
            );
        }
        let a = run(Tool::Git, expected.path(), &["fsck"])?;
        let b = run(Tool::Rgit, actual.path(), &["fsck"])?;
        assert_ne!(a.status.code(), Some(0));
        assert_ne!(b.status.code(), Some(0), "{}", text(&b));
        // A redundant loose copy does not rescue the read in either tool:
        // both consult the damaged pack and fail closed.
        let lines: String = (1..=300).map(|n| format!("{n}\n")).collect();
        for root in [expected.path(), actual.path()] {
            run_input(
                Tool::Git,
                root,
                &["hash-object", "-w", "--stdin"],
                lines.as_bytes(),
            )?;
        }
        let a = run(Tool::Git, expected.path(), &["cat-file", "-p", &blob])?;
        let b = run(Tool::Rgit, actual.path(), &["cat-file", "-p", &blob])?;
        assert_eq!(b.status.code(), a.status.code(), "{}", text(&b));
        assert_eq!(b.status.code(), Some(128));
        assert!(b.stdout.is_empty());
    }
    Ok(())
}

// upstream=t5309
/// Pack ingestion refuses REF_DELTA cycles (two objects based on each other,
/// or one based on its own result) with a bounded failure and publishes no
/// pack index and no loose object.
#[test]
fn cyclic_delta_packs_are_refused_without_publication() -> Result {
    let a = blob_id(b"a\n");
    let b = blob_id(b"b\n");
    let packs = [
        ("cycle", ref_delta_pack(&[(b, b"a\n"), (a, b"b\n")])),
        ("self", ref_delta_pack(&[(a, b"a\n")])),
    ];
    for (label, pack) in &packs {
        for tool in TOOLS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path().join("repo");
            init(&root, "sha1", "files")?;
            let file = fixture.path().join("in.pack");
            fs::write(&file, pack)?;
            let file_arg = file.to_str().ok_or("path")?;
            for (args, input) in [
                (&["index-pack", "--stdin"][..], pack.as_slice()),
                (&["index-pack", file_arg], &[][..]),
                (&["unpack-objects"], pack.as_slice()),
            ] {
                let output = run_input(tool, &root, args, input)?;
                assert_eq!(
                    output.status.code(),
                    Some(128),
                    "{tool:?} {label} {args:?}: {}",
                    text(&output)
                );
                let published: Vec<_> = fs::read_dir(root.join(".git/objects/pack"))?
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| {
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        name.ends_with(".idx") || name.ends_with(".pack")
                    })
                    .collect();
                assert!(published.is_empty(), "{tool:?} {label} {args:?}");
                assert!(!fixture.path().join("in.idx").exists());
                assert!(!root.join(".git/objects").join(&hex(&a)[..2]).exists());
                assert!(!root.join(".git/objects").join(&hex(&b)[..2]).exists());
            }
        }
    }
    Ok(())
}

// upstream=t5313
/// An index whose 32-bit offset points past the pack, names a missing
/// 64-bit offset entry, or points at the header is rejected (re-signed so
/// only the bounds check can catch it): object reads exit 128 and
/// `verify-pack` 1 in both tools, and fsck fails.
#[test]
fn out_of_range_pack_index_offsets_are_rejected() -> Result {
    for (label, value) in [
        ("past end", 0x7fff_ff00u32),
        ("large index", 0x8000_0005),
        ("header", 0),
    ] {
        let (expected, actual) = twins(|root| {
            init(root, "sha1", "files")?;
            commit_file(root, "f1", "1\n", "c1")?;
            commit_file(root, "f2", "2\n", "c2")?;
            git(root, &["repack", "-adq"])?;
            let idx = only_pack(root)?.with_extension("idx");
            let listing = stdout(&run_input(
                Tool::Git,
                root,
                &["show-index"],
                &fs::read(&idx)?,
            )?);
            let first = listing
                .lines()
                .next()
                .and_then(|line| line.split(' ').nth(1))
                .ok_or("id")?;
            fs::write(root.join(".git/first-oid"), first)?;
            make_writable(&idx)?;
            let mut bytes = fs::read(&idx)?;
            assert_eq!(&bytes[..4], b"\xfftOc");
            let count = u32::from_be_bytes(bytes[8 + 255 * 4..8 + 256 * 4].try_into()?) as usize;
            let offsets = 8 + 256 * 4 + count * 20 + count * 4;
            bytes[offsets..offsets + 4].copy_from_slice(&value.to_be_bytes());
            let end = bytes.len() - 20;
            let trailer = sha1(&bytes[..end]);
            bytes[end..].copy_from_slice(&trailer);
            fs::write(&idx, bytes)?;
            Ok(())
        })?;
        let first = fs::read_to_string(expected.path().join(".git/first-oid"))?;
        let pack = only_pack(expected.path())?;
        let pack_name = format!(
            ".git/objects/pack/{}",
            pack.file_name().ok_or("name")?.to_string_lossy()
        );
        for args in [
            &["cat-file", "-t", &first][..],
            &["verify-pack", &pack_name],
        ] {
            let a = run(Tool::Git, expected.path(), args)?;
            let b = run(Tool::Rgit, actual.path(), args)?;
            assert_eq!(
                b.status.code(),
                a.status.code(),
                "{label} {args:?}: {}",
                text(&b)
            );
            assert!(b.stdout.is_empty() || args[0] == "verify-pack", "{label}");
        }
        assert_ne!(
            run(Tool::Git, expected.path(), &["fsck"])?.status.code(),
            Some(0)
        );
        let b = run(Tool::Rgit, actual.path(), &["fsck"])?;
        assert_ne!(b.status.code(), Some(0), "{label}: {}", text(&b));
        assert!(!stderr(&b).contains("panicked"));
    }
    Ok(())
}

// upstream=t5319
/// A multi-pack index over overlapping packs verifies and lists the same
/// objects as C Git. After one indexed pack disappears both tools fail
/// verification; for every object rgit returns C Git's bytes or fails
/// closed (C Git may fall back to a surviving duplicate where rgit refuses).
#[test]
fn midx_over_overlapping_packs_and_a_removed_pack() -> Result {
    for hash in HASHES {
        let (expected, actual) = twins(|root| {
            init(root, hash, "files")?;
            for i in 1..=3 {
                commit_file(root, &format!("f{i}"), &format!("{i}\n"), &format!("c{i}"))?;
            }
            let older = stdout(&git(root, &["rev-list", "--objects", "HEAD~1"])?);
            let newer = stdout(&git(root, &["rev-list", "--objects", "HEAD"])?);
            let first = stdout(&run_input(
                Tool::Git,
                root,
                &["pack-objects", "-q", ".git/objects/pack/pack"],
                older.as_bytes(),
            )?);
            fs::write(root.join(".git/first-pack"), first.trim())?;
            run_input(
                Tool::Git,
                root,
                &["pack-objects", "-q", ".git/objects/pack/pack"],
                newer.as_bytes(),
            )?;
            git(root, &["prune-packed"])?;
            git(root, &["multi-pack-index", "write"])?;
            Ok(())
        })?;
        for args in [
            &["multi-pack-index", "verify"][..],
            &["cat-file", "--batch-check", "--batch-all-objects"],
            &["count-objects", "-v"],
        ] {
            let a = run(Tool::Git, expected.path(), args)?;
            let b = run(Tool::Rgit, actual.path(), args)?;
            assert_eq!(b.status.code(), a.status.code(), "{args:?}: {}", text(&b));
            assert_eq!(stdout(&b), stdout(&a), "{hash} {args:?}");
        }
        let ids = git_out(
            expected.path(),
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
            ],
        )?;
        for root in [expected.path(), actual.path()] {
            let first = fs::read_to_string(root.join(".git/first-pack"))?;
            for extension in ["pack", "idx", "rev"] {
                let _ = fs::remove_file(
                    root.join(format!(".git/objects/pack/pack-{first}.{extension}")),
                );
            }
        }
        let a = run(Tool::Git, expected.path(), &["multi-pack-index", "verify"])?;
        let b = run(Tool::Rgit, actual.path(), &["multi-pack-index", "verify"])?;
        assert_ne!(a.status.code(), Some(0));
        assert_ne!(b.status.code(), Some(0), "{}", text(&b));
        for id in ids.lines() {
            let a = run(Tool::Git, expected.path(), &["cat-file", "-p", id])?;
            let b = run(Tool::Rgit, actual.path(), &["cat-file", "-p", id])?;
            assert!(a.status.success(), "{id}: {}", text(&a));
            if b.status.success() {
                assert_eq!(b.stdout, a.stdout, "{id}");
            } else {
                assert_eq!(b.status.code(), Some(128), "{id}: {}", text(&b));
                assert!(b.stdout.is_empty(), "{id}");
            }
        }
    }
    Ok(())
}

// upstream=t5324
/// A split commit-graph chain verifies like C Git; without one of its layer
/// files `commit-graph verify` fails in both tools while history reads still
/// give the right answer.
#[test]
fn split_commit_graph_with_a_missing_layer_fails_verification() -> Result {
    for hash in HASHES {
        let (expected, actual) = twins(|root| {
            init(root, hash, "files")?;
            for i in 1..=3 {
                commit_file(root, "f", &format!("{i}\n"), &format!("c{i}"))?;
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--split=no-merge"],
                )?;
            }
            let graphs = root.join(".git/objects/info/commit-graphs");
            let chain = fs::read_to_string(graphs.join("commit-graph-chain"))?;
            assert_eq!(chain.lines().count(), 3);
            Ok(())
        })?;
        let a = run(Tool::Git, expected.path(), &["commit-graph", "verify"])?;
        let b = run(Tool::Rgit, actual.path(), &["commit-graph", "verify"])?;
        assert!(a.status.success() && b.status.success(), "{}", text(&b));
        for root in [expected.path(), actual.path()] {
            let graphs = root.join(".git/objects/info/commit-graphs");
            let chain = fs::read_to_string(graphs.join("commit-graph-chain"))?;
            let middle = chain.lines().nth(1).ok_or("layer")?;
            fs::remove_file(graphs.join(format!("graph-{middle}.graph")))?;
        }
        for args in [&["commit-graph", "verify"][..], &["log", "--format=%H %s"]] {
            let a = run(Tool::Git, expected.path(), args)?;
            let b = run(Tool::Rgit, actual.path(), args)?;
            assert_eq!(
                b.status.code(),
                a.status.code(),
                "{hash} {args:?}: {}",
                text(&b)
            );
            if args[0] == "log" {
                assert_eq!(stdout(&b), stdout(&a));
            }
        }
    }
    Ok(())
}

fn maintenance_ok(root: &Path, args: &[&str]) -> Result<Output> {
    let output = run(Tool::Rgit, root, args)?;
    assert!(output.status.success(), "{args:?} {}", text(&output));
    Ok(output)
}

#[test]
fn maintenance_config_and_signing() -> Result {
    for refs in BACKENDS {
        let d = tempfile::tempdir()?;
        let root = d.path();
        init(root, "sha1", refs)?;
        for (scope, file) in [
            (&["--local"][..], ".git/config"),
            (&["--file", "settings"], "settings"),
            (&["--global"], "no-global-config"),
        ] {
            let path = root.join(file);
            let mut bytes = fs::read(&path).unwrap_or_default();
            bytes.extend_from_slice(b"# keep\n[TeSt \"Foo.bar\"]\nx = 1\n; middle\n[test \"foo.bar\"]\ny = 2\n[test \"Foo.bar\"]\nz = 3\n");
            fs::write(&path, &bytes)?;
            let args = [
                &["config"][..],
                scope,
                &["--remove-section", "TEST.Foo.bar"],
            ]
            .concat();
            let cut = command(Tool::Rgit, root)
                .env("RGIT_FAILPOINT", "config.before-publish:error")
                .args(&args)
                .output()?;
            assert!(!cut.status.success());
            assert_eq!(fs::read(&path)?, bytes);
            maintenance_ok(root, &args)?;
            let left = fs::read_to_string(&path)?;
            assert!(
                left.contains("# keep")
                    && left.contains("; middle")
                    && left.contains("foo.bar")
                    && !left.contains("Foo.bar"),
                "{left}"
            );
            assert_eq!(run(Tool::Rgit, root, &args)?.status.code(), Some(128));
        }
        for (key, val) in [
            ("commit.gpgsign", "true"),
            ("gpg.format", "ssh"),
            ("user.signingkey", "ssh-rsa AAA"),
            ("gpg.ssh.program", "op-ssh-sign"),
        ] {
            git(root, &["config", key, val])?;
        }
        let out = run(
            Tool::Rgit,
            root,
            &["commit", "--allow-empty", "-m", "signed"],
        )?;
        assert!(
            !out.status.success() && stderr(&out).contains("external SSH signing"),
            "{}",
            text(&out)
        );
    }
    Ok(())
}

#[test]
fn maintenance_branch_lifecycle() -> Result {
    for refs in BACKENDS {
        for hash in HASHES {
            let d = tempfile::tempdir()?;
            let root = d.path();
            init(root, hash, refs)?;
            commit_file(root, "f", "one", "one")?;
            maintenance_ok(root, &["branch", "-f", "feature"])?;
            commit_file(root, "f", "two", "two")?;
            let failed = command(Tool::Rgit, root)
                .env("RGIT_FAILPOINT", "branch.before-publish:error")
                .args(["branch", "-f", "feature"])
                .output()?;
            assert!(!failed.status.success());
            assert_eq!(rev(root, "feature")?, rev(root, "HEAD^")?);
            maintenance_ok(root, &["branch", "--force", "feature", "HEAD"])?;
            assert_eq!(rev(root, "feature@{1}")?, rev(root, "HEAD^")?);
            assert!(
                !run(Tool::Rgit, root, &["branch", "-f", "main", "HEAD^"])?
                    .status
                    .success()
            );
            git(root, &["switch", "feature"])?;
            git(root, &["config", "branch.feature.description", "retain"])?;
            let tip = rev(root, "HEAD")?;
            let lock = root.join(".git/config.lock");
            fs::write(&lock, b"other writer")?;
            assert!(
                !run(Tool::Rgit, root, &["branch", "-m", "feature/sub"])?
                    .status
                    .success()
            );
            assert_eq!(fs::read(&lock)?, b"other writer");
            fs::remove_file(lock)?;
            assert_eq!(rev(root, "feature")?, tip);
            if refs == "files" {
                for point in ["branch.nested-packed:error", "branch.nested-logged:error"] {
                    let cut = command(Tool::Rgit, root)
                        .env("RGIT_FAILPOINT", point)
                        .args(["branch", "-m", "feature/sub"])
                        .output()?;
                    assert!(!cut.status.success());
                    assert_eq!(rev(root, "feature")?, tip);
                }
            }
            for name in ["feature/sub", "feature", "feature/deep/sub", "feature"] {
                maintenance_ok(root, &["branch", "-m", name])?;
                assert_eq!(git_out(root, &["branch", "--show-current"])?.trim(), name);
                assert_eq!(rev(root, "HEAD")?, tip);
                assert_eq!(rev(root, &format!("{name}@{{1}}"))?, tip);
                assert_eq!(
                    git_out(root, &["config", &format!("branch.{name}.description")])?.trim(),
                    "retain"
                );
            }
            commit_file(root, "f", "three", "three")?;
            git(root, &["switch", "main"])?;
            assert!(
                !run(Tool::Rgit, root, &["branch", "-d", "feature"])?
                    .status
                    .success()
            );
            git(root, &["branch", "tracked", "feature"])?;
            git(root, &["branch", "-u", "tracked", "feature"])?;
            maintenance_ok(root, &["branch", "-d", "feature"])?;
            git(root, &["remote", "add", "origin", "../origin"])?;
            git(
                root,
                &["update-ref", "refs/remotes/origin/topic", "tracked"],
            )?;
            git(root, &["branch", "-u", "origin/topic", "tracked"])?;
            maintenance_ok(root, &["branch", "-d", "tracked"])?;
        }
    }
    Ok(())
}

#[test]
fn maintenance_dangling_push() -> Result {
    for refs in BACKENDS {
        let d = tempfile::tempdir()?;
        let root = d.path();
        init(root, "sha1", refs)?;
        commit_file(root, "f", "one", "one")?;
        git(root, &["init", "--bare", "origin.git"])?;
        git(root, &["remote", "add", "origin", "./origin.git"])?;
        git(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/gone",
            ],
        )?;
        maintenance_ok(root, &["push", "-u", "origin", "main"])?;
        assert_eq!(rev(root, "origin/main")?, rev(root, "HEAD")?);
    }
    Ok(())
}

#[test]
fn maintenance_reflink() -> Result {
    for refs in BACKENDS {
        let d = tempfile::tempdir()?;
        let root = d.path();
        init(root, "sha1", refs)?;
        commit_file(root, "f", "one", "one")?;
        let help = stdout(&maintenance_ok(root, &["worktree", "-h"])?);
        assert!(
            help.contains("usage:")
                && help.contains("[--[no-]reflink]")
                && help.contains("git worktree reflink"),
            "{help}"
        );
        maintenance_ok(
            root,
            &[
                "-c",
                "checkout.reflink=true",
                "worktree",
                "add",
                "--no-reflink",
                "-b",
                "linked",
                "wt",
            ],
        )?;
        assert!(
            !run(Tool::Rgit, root, &["branch", "-f", "linked"])?
                .status
                .success()
        );
        maintenance_ok(
            root,
            &[
                "-c",
                "checkout.reflink=false",
                "worktree",
                "add",
                "--reflink",
                "-b",
                "other",
                "wt2",
            ],
        )?;
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            let receipt = maintenance_ok(
                &root.join("wt"),
                &["worktree", "reflink", "--dry-run", "--porcelain", "-z"],
            )?;
            let fields = String::from_utf8(receipt.stdout)?;
            assert!(
                fields.starts_with("reflink 1\0backend clone-replace\0")
                    && fields.contains("\0\0path f\0status eligible\0")
                    && fields.contains("\0\0summary\0")
                    && fields.ends_with("\0\0"),
                "{fields:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn maintenance_fetch_is_limited_to_reviewed_destination() -> Result {
    for backend in BACKENDS {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let source = root.join("source");
        init(root, "sha1", backend)?;
        init(&source, "sha1", backend)?;
        commit_file(&source, "f", "one", "one")?;
        let oid = rev(&source, "HEAD")?;
        let inspect = [
            "rev-parse",
            "--git-path",
            "MERGE_HEAD",
            "--revs-only",
            "HEAD",
            "--symbolic-full-name",
            "HEAD",
            "--",
        ];
        assert_eq!(
            maintenance_ok(&source, &inspect)?.stdout,
            git(&source, &inspect)?.stdout
        );
        git(root, &["remote", "add", "origin", "./source"])?;
        let args = [
            "fetch",
            "--atomic",
            "--no-prune",
            "--no-prune-tags",
            "--no-write-fetch-head",
            "--no-tags",
            "--refmap=",
            "--stdin",
            "--progress",
            "origin",
        ];
        let two = run_input(
            Tool::Rgit,
            root,
            &args,
            b"+refs/heads/main:refs/remotes/origin/a\n+refs/heads/main:refs/remotes/origin/b\n",
        )?;
        assert!(!two.status.success());
        for (src, dst) in [("refs/heads/main", "one"), (oid.as_str(), "two")] {
            let out = run_input(
                Tool::Rgit,
                root,
                &args,
                format!("+{src}:refs/remotes/origin/{dst}\n").as_bytes(),
            )?;
            assert!(out.status.success(), "{}", text(&out));
            assert_eq!(rev(root, &format!("origin/{dst}"))?, oid);
        }
        assert_eq!(
            git_out(root, &["for-each-ref", "--format=%(refname)"])?.trim(),
            "refs/remotes/origin/one\nrefs/remotes/origin/two"
        );
        assert!(!root.join(".git/FETCH_HEAD").exists());
    }
    Ok(())
}
