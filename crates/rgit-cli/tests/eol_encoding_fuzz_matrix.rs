//! Independent repositories, native C Git as the oracle. Batch paths to keep
//! the number of process launches independent of payload and seed counts.
use crate::support::{Result, git, git_command, in_process};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

struct Pair {
    oracle: TempDir,
    actual: TempDir,
}

fn equal(label: &str, actual: &[u8], expected: &[u8]) {
    if actual != expected {
        let i = actual
            .iter()
            .zip(expected)
            .take_while(|(a, b)| a == b)
            .count();
        let context = |bytes: &[u8]| {
            String::from_utf8_lossy(&bytes[i.saturating_sub(90)..bytes.len().min(i + 110)])
                .into_owned()
        };
        panic!(
            "{label} differs at byte {i}: rgit {:?}, git {:?}",
            context(actual),
            context(expected)
        );
    }
}

fn git_input(root: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut file = tempfile::tempfile()?;
    file.write_all(input)?;
    std::io::Seek::rewind(&mut file)?;
    let output = git_command(root)
        .args(args)
        .stdin(Stdio::from(file))
        .output()?;
    assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
    Ok(output.stdout)
}

impl Pair {
    fn new(auto: &str, eol: &str) -> Result<Self> {
        let pair = Self {
            oracle: tempdir()?,
            actual: tempdir()?,
        };
        for root in pair.roots() {
            git(root, &["init", "-q", "-b", "main", "--object-format=sha1"])?;
            let mut config = fs::OpenOptions::new()
                .append(true)
                .open(root.join(".git/config"))?;
            writeln!(
                config,
                "[core]\n\tautocrlf = {auto}\n\teol = {eol}\n[user]\n\tname = Test\n\temail = test@example.invalid"
            )?;
        }
        Ok(pair)
    }

    fn roots(&self) -> [&Path; 2] {
        [self.oracle.path(), self.actual.path()]
    }

    fn write(&self, path: &str, data: impl AsRef<[u8]>) -> Result {
        for root in self.roots() {
            fs::write(root.join(path), &data)?;
        }
        Ok(())
    }

    fn bytes(&self, path: &str) -> Result {
        equal(
            path,
            &fs::read(self.actual.path().join(path))?,
            &fs::read(self.oracle.path().join(path))?,
        );
        Ok(())
    }

    fn run(&self, args: &[&str], code: i32) -> Result<(Output, Output)> {
        let [left, right] = self.roots();
        let expected = git_command(left).args(args).output()?;
        let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
        command.current_dir(right).args(args);
        for (key, value) in git_command(right).get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        let actual = in_process(&command, &[])?;
        assert_eq!(
            expected.status.code(),
            Some(code),
            "git {args:?}: {}",
            String::from_utf8_lossy(&expected.stderr)
        );
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "rgit {args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        Ok((actual, expected))
    }

    fn step(&self, args: &[&str]) -> Result {
        self.run(args, 0)?;
        Ok(())
    }

    fn query(&self, args: &[&str]) -> Result {
        let (actual, expected) = self.run(args, 0)?;
        equal(&args.join(" "), &actual.stdout, &expected.stdout);
        Ok(())
    }

    // Read both indexes and their actual objects with an independent reader.
    fn index(&self) -> Result {
        let [left, right] = self.roots();
        let staged = |root| git(root, &["ls-files", "--stage"]).map(|out| out.stdout);
        let expected = staged(left)?;
        equal("index", &staged(right)?, &expected);
        let mut input = Vec::new();
        for line in expected.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            input.extend_from_slice(
                line.split(|&b| b == b' ')
                    .nth(1)
                    .ok_or("missing OID in git ls-files --stage")?,
            );
            input.push(b'\n');
        }
        let blobs = |root| git_input(root, &["cat-file", "--batch"], &input);
        equal("indexed blobs", &blobs(right)?, &blobs(left)?);
        Ok(())
    }

    fn observe(&self) -> Result {
        self.query(&["status", "--porcelain"])?;
        self.query(&["diff"])?;
        self.query(&["ls-files", "--eol"])?;
        self.index()
    }

    fn checkout(&self, path: &str) -> Result {
        for root in self.roots() {
            fs::remove_file(root.join(path))?;
        }
        self.step(&["checkout", "--", path])?;
        self.bytes(path)
    }
}

#[test]
fn utf_bom_and_empty_blobs() -> Result {
    let pair = Pair::new("input", "crlf")?;
    let cases: &[(&str, &str, &[u8])] = &[
        ("raw16le", "UTF-16LE", b"X\0\n\0"),
        ("raw16be", "UTF-16BE", b"\0X\0\n"),
        ("empty16", "UTF-16", b""),
        ("marker16", "UTF-16", b"\xff\xfe"),
        ("utf8", "UTF-8", b"\xef\xbb\xbfhi\r\n"),
        ("opaque", "UTF-8", b"\xff\r\n"),
        ("le", "UTF-16", b"\xff\xfeX\0\r\0\n\0"),
        ("be", "UTF-16", b"\xfe\xff\0X\0\r\0\n"),
        ("empty32", "UTF-32", b""),
        ("marker32", "UTF-32", b"\0\0\xfe\xff"),
        (
            "le32",
            "UTF-32",
            b"\xff\xfe\0\0\x80\xf6\x01\0\r\0\0\0\n\0\0\0",
        ),
        (
            "be32",
            "UTF-32",
            b"\0\0\xfe\xff\0\x01\xf6\x80\0\0\0\r\0\0\0\n",
        ),
        ("rawle", "UTF-32LE", b"\xbb\x03\0\0\n\0\0\0"),
        ("rawbe", "UTF-32BE", b"\0\0\x03\xbb\0\0\0\n"),
    ];
    let mut rules = String::new();
    for &(path, encoding, data) in cases {
        rules.push_str(&format!(
            "{path} text eol=crlf working-tree-encoding={encoding}\r\n"
        ));
        pair.write(path, data)?;
    }
    pair.write(".gitattributes", rules)?;
    for root in pair.roots() {
        backdate(&root.join(".gitattributes"))?;
    }
    pair.step(&["add", "."])?;
    pair.index()?;
    for root in pair.roots() {
        for &(path, _, _) in cases {
            fs::remove_file(root.join(path))?;
        }
    }
    pair.step(&["checkout", "--", "."])?;
    for &(path, _, _) in cases {
        pair.bytes(path)?;
    }
    pair.query(&["ls-files", "--eol"])
}

#[test]
fn invalid_wide_inputs_leave_index_intact() -> Result {
    let pair = Pair::new("true", "lf")?;
    for (encoding, data) in [
        ("UTF-16", b"a\0".as_slice()),
        ("UTF-16LE", b"\xff\xfea\0"),
        ("UTF-32", b"a\0\0\0"),
        ("UTF-32LE", b"\xff\xfe\0\0a\0\0\0"),
        ("UTF-32BE", b"\0\0\xfe\xff\0\0\0a"),
        ("UTF-32BE", b"\0\0\xd8\0"),
        ("UTF-32LE", b"a\0\0"),
    ] {
        pair.write(
            ".gitattributes",
            format!("bad working-tree-encoding={encoding}\n"),
        )?;
        pair.write("bad", data)?;
        pair.run(&["add", "bad"], 128)?;
    }
    for root in pair.roots() {
        assert!(!root.join(".git/index").exists());
    }
    Ok(())
}

#[test]
fn foreign_ident_and_unknown_eol() -> Result {
    let pair = Pair::new("false", "unknown")?;
    pair.write(
        "id",
        b"$Id: one two $\n$Id: one $\n$Id: foo\tbar $\n$Id:foo bar$\n$Id$\n",
    )?;
    pair.step(&["add", "id"])?;
    pair.write(".gitattributes", b"id text ident\r\n")?;
    pair.checkout("id")?;
    pair.step(&["add", "--renormalize", "id"])?;
    pair.index()?;
    pair.checkout("id")
}

#[test]
fn safecrlf_and_explicit_renormalization() -> Result {
    for (auto, eol) in [("true", "lf"), ("input", "crlf")] {
        let pair = Pair::new(auto, eol)?;
        pair.write("a", b"lf\ncrlf\r\n")?;
        pair.run(&["-c", "core.safecrlf=true", "add", "a"], 128)?;
        for value in ["warn", "false"] {
            pair.write(value, b"lf\ncrlf\r\n")?;
            let (r, g) = pair.run(&["-c", &format!("core.safecrlf={value}"), "add", value], 0)?;
            equal(value, &r.stderr, &g.stderr);
        }
        pair.write(".gitattributes", b"a -text\n")?;
        pair.step(&["add", "a"])?;
        pair.write(".gitattributes", b"a text=auto\n")?;
        pair.step(&["-c", "core.safecrlf=true", "add", "--renormalize", "a"])?;
        pair.index()?;
    }
    Ok(())
}

#[test]
fn binary_index_does_not_protect_crlf() -> Result {
    let pair = Pair::new("true", "native")?;
    for (name, data) in [
        ("nul", b"x\0\r\n".as_slice()),
        ("lone", b"\r\r\n"),
        ("control", b"\x7f\r\n"),
        ("text", b"old\r\n"),
    ] {
        pair.write(name, data)?;
    }
    pair.write(".gitattributes", b"* -text\n")?;
    pair.step(&["add", "."])?;
    pair.write(".gitattributes", b"* text=auto\n")?;
    for name in ["nul", "lone", "control", "text"] {
        pair.write(name, b"edited\r\n")?;
    }
    pair.query(&["diff"])?;
    pair.step(&["add", "-u"])?;
    pair.index()
}

fn payloads() -> Vec<(&'static str, Vec<u8>)> {
    let mut cases = vec![
        ("empty", vec![]),
        ("partial", b"abc".to_vec()),
        ("lf", b"a\nb\n".to_vec()),
        ("crlf", b"a\r\nb\r\n".to_vec()),
        ("mixed", b"a\r\nb\n".to_vec()),
        ("cr", b"a\rb\r\n".to_vec()),
        ("ctrlz", b"a\r\n\x1a".to_vec()),
        ("bom", b"\xef\xbb\xbfa\r\n".to_vec()),
        ("le", b"\xff\xfea\0\r\0\n\0".to_vec()),
        ("be", b"\xfe\xff\0a\0\r\0\n".to_vec()),
        ("esc", b"\x08\t\x0c\x1b\r\n".to_vec()),
        ("double", b"a\r\r\n".to_vec()),
    ];
    for (name, n, byte) in [
        ("nul7999", 7999, 0),
        ("nul8000", 8000, 0),
        ("nul8191", 8191, 0),
        ("nul8193", 8193, 0),
        ("del127", 127, 127),
        ("del128", 128, 127),
        ("ctrl127", 127, 1),
        ("ctrl128", 128, 1),
    ] {
        let mut data = vec![b'x'; n];
        data.extend_from_slice(&[byte, b'\r', b'\n']);
        cases.push((name, data));
    }
    cases
}

// Each of the 200 paths runs with a fresh index, then with each of three
// raw, pre-existing blobs. Reuse files but reset the stat fields with
// --index-info so every add must read the worktree.
fn lattice_cell(auto: &str, eol: &str) -> Result {
    let pair = Pair::new(auto, eol)?;
    let rules = b"[attr]lines text=auto eol=crlf\r\n\
        *.force text\r\n*.raw -text\r\n*.auto text=auto\r\n\
        *.lf eol=lf\r\n*.crlf eol=crlf\r\n*.bin binary\r\n*.macro lines\r\n\
        *.nested -text\r\n*.info -text\r\n.gitattributes -text\r\n";
    for root in pair.roots() {
        fs::create_dir(root.join("data"))?;
        fs::create_dir_all(root.join(".git/info"))?;
    }
    pair.write(".gitattributes", rules)?;
    pair.write(
        "data/.gitattributes",
        b"*.nested text eol=lf\r\n*.info text eol=lf\r\n",
    )?;
    pair.write(".git/info/attributes", b"*.info text eol=crlf\r\n")?;
    let mut paths = Vec::new();
    for (name, data) in payloads() {
        for suffix in [
            "default", "force", "raw", "auto", "lf", "crlf", "bin", "macro", "nested", "info",
        ] {
            let path = format!("data/{name}.{suffix}");
            pair.write(&path, &data)?;
            paths.push(path);
        }
    }
    assert_eq!(paths.len(), 200);
    pair.step(&["add", "."])?;
    pair.query(&["ls-files", "--stage", "--eol"])?;
    for prior in [b"old\n".as_slice(), b"old\r\n", b"old\nmore\r\n"] {
        for root in pair.roots() {
            let oid =
                String::from_utf8(git_input(root, &["hash-object", "-w", "--stdin"], prior)?)?;
            let mut entries = Vec::new();
            for path in &paths {
                writeln!(entries, "100644 {}\t{path}", oid.trim())?;
            }
            git_input(root, &["update-index", "--index-info"], &entries)?;
        }
        pair.step(&["add", "-u", "data"])?;
        pair.query(&["ls-files", "--stage", "--eol"])?;
    }
    // Renormalize past the mixed index before projecting the entire lattice.
    pair.step(&["add", "--renormalize", "data"])?;
    pair.index()?;
    for root in pair.roots() {
        for path in &paths {
            fs::remove_file(root.join(path))?;
        }
    }
    pair.step(&["checkout", "--", "data"])?;
    for path in paths {
        pair.bytes(&path)?;
    }
    pair.query(&["ls-files", "--eol"])
}

fn lattice(auto: &str) -> Result {
    for eol in ["lf", "crlf", "native"] {
        eprintln!("autocrlf={auto} eol={eol}");
        lattice_cell(auto, eol)?;
    }
    Ok(())
}

#[test]
fn lattice_false() -> Result {
    lattice("false")
}

#[test]
fn lattice_true() -> Result {
    lattice("true")
}

#[test]
fn lattice_input() -> Result {
    lattice("input")
}

#[test]
fn diff_nul_window_and_control_boundaries() -> Result {
    let pair = Pair::new("input", "native")?;
    pair.write(".gitattributes", b"forced binary\ninverse diff\n")?;
    pair.write("forced", b"before\n")?;
    pair.write("inverse", b"before\n")?;
    let cases = payloads();
    for (name, _) in &cases {
        pair.write(name, b"before\n")?;
    }
    pair.step(&["add", "."])?;
    pair.write("forced", b"text with no NUL\n")?;
    pair.write("inverse", b"with\0NUL\n")?;
    for (name, data) in &cases {
        pair.write(name, data)?;
    }
    pair.observe()
}

#[test]
fn diff_deleted_directory_uses_indexed_attributes() -> Result {
    let pair = Pair::new("input", "native")?;
    for root in pair.roots() {
        fs::create_dir_all(root.join("gone/deep"))?;
    }
    pair.write(".gitattributes", b"*.bin binary\n")?;
    pair.write("gone/deep/.gitattributes", b"*.dat binary\n")?;
    for path in [
        "gone/deep/root.bin",
        "gone/deep/local.dat",
        "gone/deep/plain",
    ] {
        pair.write(path, b"plain text\n")?;
    }
    pair.step(&["add", "."])?;
    pair.step(&["commit", "-qm", "baseline"])?;
    for root in pair.roots() {
        fs::remove_dir_all(root.join("gone"))?;
    }
    pair.query(&["diff"])?;
    pair.query(&["diff", "HEAD"])
}

fn workflow(auto: &str, eol: &str) -> Result {
    let pair = Pair::new(auto, eol)?;
    pair.write(
        ".gitattributes",
        b".gitattributes -text\r\n*.txt text\r\n\
          wide ident text eol=crlf working-tree-encoding=UTF-16LE\r\n",
    )?;
    pair.write("plain", b"plain\r\n")?;
    pair.write("tracked.txt", b"base\r\n")?;
    pair.write(
        "wide",
        "$Id$\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )?;
    pair.step(&["add", "."])?;
    pair.step(&["commit", "-m", "base"])?;
    pair.checkout("plain")?;
    pair.checkout("wide")?;
    pair.write("tracked.txt", b"changed\r\nagain\n")?;
    pair.observe()?;
    pair.step(&["restore", "tracked.txt"])?;
    pair.bytes("tracked.txt")?;
    pair.write("tracked.txt", b"stash me\r\n")?;
    pair.step(&["stash", "push", "-m", "saved"])?;
    pair.bytes("tracked.txt")?;
    pair.query(&["rev-parse", "refs/stash^{tree}"])?;
    pair.step(&["stash", "apply"])?;
    pair.bytes("tracked.txt")?;
    pair.step(&["reset", "--hard", "HEAD"])?;
    pair.bytes("tracked.txt")?;
    pair.write(
        ".git/edit.patch",
        b"diff --git a/tracked.txt b/tracked.txt\n--- a/tracked.txt\n+++ b/tracked.txt\n\
          @@ -1 +1 @@\n-base\n+applied\n",
    )?;
    pair.step(&["apply", ".git/edit.patch"])?;
    pair.bytes("tracked.txt")?;
    pair.step(&["add", "-u"])?;
    pair.step(&["commit", "-m", "apply"])?;
    pair.step(&["switch", "-c", "topic"])?;
    pair.write("branch.txt", b"topic\r\n")?;
    pair.step(&["add", "branch.txt"])?;
    pair.step(&["commit", "-m", "topic"])?;
    pair.step(&["switch", "main"])?;
    pair.write("tracked.txt", b"main\r\n")?;
    pair.step(&["add", "--renormalize", "."])?;
    pair.step(&["commit", "-m", "main"])?;
    pair.step(&["switch", "topic"])?;
    pair.bytes("tracked.txt")?;
    pair.step(&["rebase", "main"])?;
    pair.bytes("tracked.txt")?;
    pair.bytes("branch.txt")?;
    pair.step(&["switch", "main"])?;
    pair.step(&["cherry-pick", "topic"])?;
    pair.bytes("branch.txt")?;
    pair.step(&["reset", "--hard", "HEAD~1"])?;
    pair.step(&["merge", "--ff-only", "topic"])?;
    pair.bytes("branch.txt")?;
    pair.observe()?;
    pair.step(&["worktree", "add", "--detach", "linked", "HEAD"])?;
    for name in [
        "tracked.txt",
        "branch.txt",
        "plain",
        "wide",
        ".gitattributes",
    ] {
        pair.bytes(&format!("linked/{name}"))?;
    }
    Ok(())
}

#[test]
fn workflow_false() -> Result {
    workflow("false", "crlf")
}
#[test]
fn workflow_input() -> Result {
    workflow("input", "crlf")
}
#[test]
fn workflow_true() -> Result {
    workflow("true", "lf")
}

fn backdate(path: &Path) -> Result {
    fs::File::options().write(true).open(path)?.set_modified(
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000),
    )?;
    Ok(())
}

#[test]
fn same_mtime_attribute_flip() -> Result {
    for auto in ["false", "true", "input"] {
        let pair = Pair::new(auto, "native")?;
        pair.write(".gitattributes", b"item -text\n")?;
        pair.write("item", b"original\r\n")?;
        for root in pair.roots() {
            for name in [".gitattributes", "item"] {
                backdate(&root.join(name))?;
            }
        }
        pair.step(&["add", "."])?;
        pair.step(&["commit", "-m", "base"])?;
        for root in pair.roots() {
            let path = root.join(".gitattributes");
            let time = fs::metadata(&path)?.modified()?;
            fs::write(&path, b"item text eol=lf\n")?;
            fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(time)?;
        }
        pair.query(&["status", "--porcelain"])?;
        pair.query(&["diff"])?;
        pair.step(&["add", "-u"])?;
        pair.index()?;
        pair.step(&["add", "--renormalize", "."])?;
        pair.index()?;
        pair.checkout("item")?;
    }
    Ok(())
}

// SplitMix64. Give each path its own stream so a failure can be reproduced
// by seed without depending on test order, process timing or host RNG.
struct Stream(u64);
impl Stream {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    }
    fn pick<'a, T>(&mut self, choices: &'a [T]) -> &'a T {
        &choices[self.next() as usize % choices.len()]
    }
    fn data(&mut self) -> Vec<u8> {
        let pieces: &[&[u8]] = &[
            b"\0",
            b"\x1a",
            b"\r",
            b"\n",
            b"\r\n",
            b"\r\n",
            b"\n",
            b"\x01",
            b"\x7f",
            b"\xef\xbb\xbf",
            b"$Id$",
            b"$Id: old $",
            b"word",
        ];
        // Start with a nonblank byte to avoid ambiguous leading blank-line
        // alignments. The fixed corpus separately covers empty input.
        let mut data =
            vec![b'a' + (self.next() % 26) as u8; *self.pick(&[1, 2, 7, 8, 127, 128, 7999, 8192])];
        for _ in 0..(self.next() % 8 + 1) {
            data.extend_from_slice(self.pick(pieces));
        }
        data
    }
}

fn fuzz(auto: &str, eol: &str, first: u64) -> Result {
    let pair = Pair::new(auto, eol)?;
    let mut streams = (first..first + 24)
        .map(|seed| (format!("s{seed:02}"), Stream(seed)))
        .collect::<Vec<_>>();
    for round in 0..3 {
        eprintln!(
            "autocrlf={auto} eol={eol} seeds={first}..{} round={round}",
            first + 24
        );
        let mut attrs = String::from(".gitattributes -text\r\n");
        let mut restage = Vec::new();
        for (path, stream) in &mut streams {
            let rule = stream.pick(&[
                "text",
                "-text",
                "text=auto",
                "eol=crlf",
                "eol=lf",
                "text=auto eol=crlf",
                "ident text",
                "binary",
                "!text",
            ]);
            attrs.push_str(&format!("{path} {rule}\r\n"));
            pair.write(path, stream.data())?;
            if stream.next() & 1 == 1 {
                restage.push(path.clone());
            }
        }
        pair.write(".gitattributes", attrs)?;
        if round == 0 {
            pair.step(&["add", "."])?;
            pair.step(&["commit", "-m", "initial"])?;
        } else {
            pair.observe()?;
            let mut args = if round == 1 {
                vec!["add", "-u", "--"]
            } else {
                vec!["add", "--renormalize", "--"]
            };
            assert!(!restage.is_empty());
            args.extend(restage.iter().map(String::as_str));
            pair.step(&args)?;
        }
        pair.observe()?;
        for (path, _) in &streams {
            pair.bytes(path)?;
        }
    }
    for root in pair.roots() {
        for (path, _) in &streams {
            fs::remove_file(root.join(path))?;
        }
    }
    pair.step(&["restore", "--", "s*"])?;
    for (path, _) in &streams {
        pair.bytes(path)?;
        // A restored blob may clean differently under the new attributes.
        // Force both clients to read it even if only one restore crossed
        // a whole-second boundary between writing the file and the index.
        for root in pair.roots() {
            backdate(&root.join(path))?;
        }
    }
    pair.observe()
}

#[test]
fn seeded_false() -> Result {
    fuzz("false", "crlf", 0)
}
#[test]
fn seeded_input() -> Result {
    fuzz("input", "native", 24)
}
#[test]
fn seeded_true() -> Result {
    fuzz("true", "lf", 48)
}
