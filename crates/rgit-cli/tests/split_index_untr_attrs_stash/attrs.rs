//! `ident`, `export-ignore` and `export-subst` parity against black-box C Git.
//!
//! Each scenario builds identical fixtures, drives C Git and rgit through the
//! same public commands and compares object IDs, worktree bytes and archive
//! members. Both object formats run; ref formats vary where refs matter.

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

const FORMATS: [(&str, &str); 2] = [("sha1", "files"), ("sha256", "reftable")];

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "rgit-attrs-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn isolate(command: &mut Command) -> &mut Command {
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.org")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.org")
        .env("GIT_AUTHOR_DATE", "1700000000 +0100")
        .env("GIT_COMMITTER_DATE", "1700000100 -0230")
}

fn run(mut command: Command, label: &str) -> Result<Vec<u8>> {
    let output = isolate(&mut command).output()?;
    if !output.status.success() {
        return Err(format!(
            "{label} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(output.stdout)
}

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args);
    run(command, &format!("git {args:?}"))
}

fn rgit_output(dir: &Path, args: &[&str]) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.arg("-C").arg(dir).args(args);
    Ok(isolate(&mut command).output()?)
}

fn rgit(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.arg("-C").arg(dir).args(args);
    run(command, &format!("rgit {args:?}"))
}

fn init(dir: &Path, hash: &str, refs: &str) -> Result {
    fs::create_dir_all(dir)?;
    git(
        dir,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={refs}"),
        ],
    )?;
    Ok(())
}

fn write(root: &Path, path: &str, bytes: &[u8]) -> Result {
    let path = root.join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn text(bytes: Vec<u8>) -> Result<String> {
    Ok(String::from_utf8(bytes)?.trim_end().to_owned())
}

fn utf16le(value: &str) -> Vec<u8> {
    value.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

const IDENT_ATTRIBUTES: &[u8] = b"*.id ident
crlf.id text eol=crlf
utf16.id text working-tree-encoding=UTF-16LE
value.id ident=yes
raw.txt -ident
";

const IDENT_FILES: [&str; 6] = [
    "plain.id", "crlf.id", "bin.id", "utf16.id", "value.id", "raw.txt",
];

fn ident_fixture(root: &Path) -> Result {
    write(root, ".gitattributes", IDENT_ATTRIBUTES)?;
    write(
        root,
        "plain.id",
        b"a $Id$ b\n$Id: stale $ and $Id:$\n$Id: multi\nline $\n$Id: open\n",
    )?;
    write(root, "crlf.id", b"x\r\n$Id: q $\r\ny\r\n")?;
    write(root, "bin.id", b"\0$Id: z $\0\n")?;
    write(root, "utf16.id", &utf16le("$Id: wide $\nend\n"))?;
    write(root, "value.id", b"$Id: kept $\n")?;
    write(root, "raw.txt", b"$Id: raw $\n")?;
    Ok(())
}

fn index_stage(root: &Path) -> Result<String> {
    text(git(root, &["ls-files", "-s"])?)
}

fn worktree_bytes(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    IDENT_FILES
        .iter()
        .map(|name| Ok(((*name).to_owned(), fs::read(root.join(name))?)))
        .collect()
}

fn remove_fixture_files(root: &Path) -> Result {
    for name in IDENT_FILES {
        fs::remove_file(root.join(name))?;
    }
    Ok(())
}

fn assert_clean(root: &Path, label: &str) -> Result {
    assert_eq!(
        text(rgit(root, &["status", "--porcelain"])?)?,
        "",
        "rgit status {label}"
    );
    assert_eq!(
        text(git(root, &["status", "--porcelain"])?)?,
        "",
        "git status {label}"
    );
    assert_eq!(
        text(rgit(root, &["diff", "--name-only"])?)?,
        "",
        "rgit diff {label}"
    );
    Ok(())
}

#[test]
fn ident_check_in_and_checkout_match_c_git() -> Result {
    for (hash, refs) in FORMATS {
        let scratch = Scratch::new(&format!("ident-{hash}"))?;
        let (oracle, subject) = (scratch.0.join("git"), scratch.0.join("rgit"));
        for root in [&oracle, &subject] {
            init(root, hash, refs)?;
            ident_fixture(root)?;
        }

        // Check-in collapses single-line keywords for a set `ident` only.
        git(&oracle, &["add", "."])?;
        rgit(&subject, &["add", "."])?;
        assert_eq!(index_stage(&subject)?, index_stage(&oracle)?, "{hash} add");
        assert_eq!(
            git(&subject, &["cat-file", "-p", ":plain.id"])?,
            b"a $Id$ b\n$Id$ and $Id$\n$Id: multi\nline $\n$Id: open\n"
        );
        assert_eq!(
            git(&subject, &["cat-file", "-p", ":value.id"])?,
            b"$Id: kept $\n"
        );
        git(&oracle, &["commit", "-q", "-m", "one"])?;
        rgit(&subject, &["commit", "-m", "one"])?;
        assert_eq!(
            git(&subject, &["rev-parse", "HEAD^{tree}"])?,
            git(&oracle, &["rev-parse", "HEAD^{tree}"])?
        );
        // Unexpanded worktree files still clean to the committed blobs.
        assert_clean(&subject, &format!("{hash} after commit"))?;

        // Checkout expands `$Id$` to the canonical blob ID after line endings
        // and before encoding.
        remove_fixture_files(&oracle)?;
        remove_fixture_files(&subject)?;
        git(&oracle, &["checkout", "--", "."])?;
        rgit(&subject, &["checkout", "--", "."])?;
        assert_eq!(
            worktree_bytes(&subject)?,
            worktree_bytes(&oracle)?,
            "{hash} checkout"
        );
        let blob = text(git(&subject, &["rev-parse", ":plain.id"])?)?;
        assert_eq!(blob.len(), if hash == "sha1" { 40 } else { 64 });
        assert!(
            fs::read_to_string(subject.join("plain.id"))?.starts_with(&format!(
                "a $Id: {blob} $ b\n$Id: {blob} $ and $Id: {blob} $\n"
            ))
        );
        assert_eq!(
            text(rgit(&subject, &["status", "--porcelain"])?)?,
            "",
            "{hash} rgit status after rgit checkout"
        );
        assert_eq!(
            text(rgit(&subject, &["diff", "--name-only"])?)?,
            "",
            "{hash} rgit diff after rgit checkout"
        );
        assert_clean(&oracle, &format!("{hash} git checkout"))?;
        // `checkout -- <paths>` keeps index stat data (a documented gap), so
        // C Git trusts the stale size until a hard reset rewrites the index.
        rgit(&subject, &["reset", "--hard", "HEAD"])?;
        assert_eq!(
            worktree_bytes(&subject)?,
            worktree_bytes(&oracle)?,
            "{hash} reset after checkout"
        );
        assert_clean(&subject, &format!("{hash} rgit checkout and reset"))?;

        // A different expansion of the same keyword is not a change.
        let crlf = fs::read(subject.join("crlf.id"))?;
        let mut stale = Vec::new();
        let mut rest = crlf.as_slice();
        let start = rest
            .windows(5)
            .position(|window| window == b"$Id: ")
            .ok_or("missing expanded keyword")?;
        stale.extend_from_slice(&rest[..start]);
        rest = &rest[start + 5..];
        let end = rest
            .iter()
            .position(|&byte| byte == b'$')
            .ok_or("unterminated keyword")?;
        // Keep the size: C Git trusts a size change as a modification without
        // re-cleaning the content (a documented status difference).
        stale.extend_from_slice(b"$Id: ");
        stale.extend(std::iter::repeat_n(b'0', end));
        stale.push(b'$');
        stale.extend_from_slice(&rest[end + 1..]);
        assert_eq!(stale.len(), crlf.len());
        write(&subject, "crlf.id", &stale)?;
        write(&oracle, "crlf.id", &stale)?;
        assert_eq!(
            text(rgit(&subject, &["status", "--porcelain"])?)?,
            text(git(&oracle, &["status", "--porcelain"])?)?
        );
        assert_eq!(text(rgit(&subject, &["status", "--porcelain"])?)?, "");
        // Hard resets need not rewrite a clean foreign expansion; restore it.
        write(&subject, "crlf.id", &crlf)?;
        write(&oracle, "crlf.id", &crlf)?;

        // Real edits stage through `commit -a` with the same collapsed blobs.
        for root in [&oracle, &subject] {
            let mut plain = fs::read(root.join("plain.id"))?;
            plain.extend_from_slice(b"$Id: edited $\n");
            write(root, "plain.id", &plain)?;
        }
        assert_eq!(
            text(rgit(&subject, &["diff", "--name-only"])?)?,
            text(git(&oracle, &["diff", "--name-only"])?)?
        );
        git(&oracle, &["commit", "-q", "-a", "-m", "two"])?;
        rgit(&subject, &["commit", "-a", "-m", "two"])?;
        assert_eq!(
            git(&subject, &["rev-parse", "HEAD^{tree}"])?,
            git(&oracle, &["rev-parse", "HEAD^{tree}"])?,
            "{hash} commit -a"
        );

        // Switching commits re-expands each blob's own ID.
        git(&oracle, &["checkout", "-q", "--detach", "HEAD~1"])?;
        rgit(&subject, &["checkout", "--detach", "HEAD~1"])?;
        assert_eq!(
            worktree_bytes(&subject)?,
            worktree_bytes(&oracle)?,
            "{hash} detach"
        );
        assert_clean(&subject, &format!("{hash} detached"))?;
        git(&oracle, &["reset", "-q", "--hard", "main"])?;
        rgit(&subject, &["reset", "--hard", "main"])?;
        assert_eq!(
            worktree_bytes(&subject)?,
            worktree_bytes(&oracle)?,
            "{hash} reset --hard"
        );
        assert_clean(&subject, &format!("{hash} reset"))?;
        // rgit inspects the worktree that C Git checked out, too.
        assert_eq!(
            text(rgit(&oracle, &["status", "--porcelain"])?)?,
            "",
            "{hash} rgit status of C Git checkout"
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct Member {
    name: Vec<u8>,
    kind: u8,
    data: Vec<u8>,
}

fn octal(field: &[u8]) -> Result<usize> {
    let digits = std::str::from_utf8(field)?.trim_matches(['\0', ' ']);
    Ok(if digits.is_empty() {
        0
    } else {
        usize::from_str_radix(digits, 8)?
    })
}

/// Tar members in archive order, excluding the global PAX header.
fn tar_members(mut tar: &[u8]) -> Result<Vec<Member>> {
    let mut members = Vec::new();
    let mut long_name = None;
    while let Some((header, body)) = tar.split_at_checked(512) {
        if header.iter().all(|&byte| byte == 0) {
            break;
        }
        let size = octal(&header[124..136])?;
        let data = body.get(..size).ok_or("truncated tar member")?.to_vec();
        tar = body
            .get(size.div_ceil(512) * 512..)
            .ok_or("truncated tar archive")?;
        let kind = header[156];
        match kind {
            b'g' => continue,
            b'x' => {
                for record in data.split(|&byte| byte == b'\n') {
                    if let Some(position) = record.windows(6).position(|w| w == b" path=") {
                        long_name = Some(record[position + 6..].to_vec());
                    }
                }
                continue;
            }
            _ => {}
        }
        let field = |range: std::ops::Range<usize>| {
            let bytes = &header[range];
            bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())].to_vec()
        };
        let name = long_name.take().unwrap_or_else(|| {
            let prefix = field(345..500);
            let name = field(0..100);
            if prefix.is_empty() {
                name
            } else {
                [prefix, b"/".to_vec(), name].concat()
            }
        });
        members.push(Member { name, kind, data });
    }
    Ok(members)
}

fn member_names(members: &[Member]) -> Vec<String> {
    members
        .iter()
        .map(|member| String::from_utf8_lossy(&member.name).into_owned())
        .collect()
}

const SUBST: &str = "H=$Format:%H$ h=$Format:%h$ T=$Format:%T$ t=$Format:%t$
P=$Format:%P$ p=$Format:%p$
an=$Format:%an$ ae=$Format:%ae$ al=$Format:%al$ aN=$Format:%aN$ aE=$Format:%aE$ aL=$Format:%aL$
ad=$Format:%ad$ aD=$Format:%aD$ ai=$Format:%ai$ aI=$Format:%aI$ at=$Format:%at$ as=$Format:%as$
cn=$Format:%cn$ ce=$Format:%ce$ cd=$Format:%cd$ cD=$Format:%cD$ ci=$Format:%ci$ cI=$Format:%cI$ ct=$Format:%ct$
s=$Format:%s$ f=$Format:%f$ e=[$Format:%e$]
b=[$Format:%b$] B=[$Format:%B$]
d=$Format:%d$ D=$Format:%D$
n=$Format:a%nb$ pct=$Format:%%$ x=$Format:%x41$ m=$Format:%m$ C=$Format:%C(red)%Cgreen%h%Creset$
plus=[$Format:%+s$] minus=[$Format:x
%-b$] space=[$Format:% s$] gd=[$Format:%gd$]
literal=$Format:%Z %q %S %N %(bogus)$ empty=[$Format:$]
spans=$Format:%h
%h$ dollar=$Format:%H$$
unterminated $Format:%H
";

const EXPORT_ATTRIBUTES: &[u8] = b"ign export-ignore
dironly/ export-ignore
top export-ignore
star/s* export-ignore
keep/sub/ign2 export-ignore
valued export-ignore=yes
subst export-subst
nosubst -export-subst
valuesubst export-subst=yes
ident.txt export-subst ident eol=crlf
order.txt export-subst eol=crlf
";

fn export_fixture(root: &Path) -> Result {
    write(root, ".gitattributes", EXPORT_ATTRIBUTES)?;
    for (path, bytes) in [
        ("ign/a", b"x\n".as_slice()),
        ("keep/b", b"y\n"),
        ("keep/sub/c", b"z\n"),
        ("keep/sub/ign2", b"q\n"),
        ("top", b"w\n"),
        ("dironly/f", b"v\n"),
        ("star/s1", b"s\n"),
        ("star/t1", b"t\n"),
        ("valued", b"u\n"),
        ("nested/.gitattributes", b"hidden export-ignore\n"),
        ("nested/hidden", b"h\n"),
        ("nested/shown", b"s\n"),
        ("ident.txt", b"$Format:%h$\n$Id$\n"),
        ("order.txt", b"$Format:a%nb$\nz\n"),
        (
            ".mailmap",
            b"Mapped Name <mapped@example.org> <author@example.org>\n",
        ),
    ] {
        write(root, path, bytes)?;
    }
    for path in ["subst", "nosubst", "valuesubst"] {
        write(root, path, SUBST.as_bytes())?;
    }
    git(root, &["add", "."])?;
    git(
        root,
        &["commit", "-q", "-m", "subject line", "-m", "body 1\nbody 2"],
    )?;
    git(root, &["tag", "-a", "-m", "annotated", "v1"])?;
    git(root, &["branch", "side"])?;
    git(
        root,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "Second: the  change...",
        ],
    )?;
    git(root, &["tag", "light"])?;
    Ok(())
}

fn compare_archive(root: &Path, args: &[&str]) -> Result<Vec<Member>> {
    let expected = tar_members(&git(root, &[&["archive"], args].concat())?)?;
    let actual = tar_members(&rgit(root, &[&["archive"], args].concat())?)?;
    assert_eq!(
        member_names(&actual),
        member_names(&expected),
        "archive {args:?} members"
    );
    for (actual, expected) in actual.iter().zip(&expected) {
        assert_eq!(
            String::from_utf8_lossy(&actual.data),
            String::from_utf8_lossy(&expected.data),
            "archive {args:?} {}",
            String::from_utf8_lossy(&actual.name)
        );
        assert_eq!(actual, expected, "archive {args:?}");
    }
    Ok(actual)
}

fn member<'a>(members: &'a [Member], name: &str) -> Result<&'a [u8]> {
    members
        .iter()
        .find(|member| member.name == name.as_bytes())
        .map(|member| member.data.as_slice())
        .ok_or_else(|| format!("missing member {name}").into())
}

#[test]
fn archive_export_attributes_match_c_git() -> Result {
    for (hash, refs) in FORMATS {
        let scratch = Scratch::new(&format!("export-{hash}"))?;
        let root = scratch.0.join("repo");
        init(&root, hash, refs)?;
        export_fixture(&root)?;

        let head = compare_archive(&root, &["HEAD"])?;
        let names = member_names(&head);
        for omitted in [
            "ign/",
            "ign/a",
            "dironly/",
            "top",
            "star/s1",
            "keep/sub/ign2",
            "nested/hidden",
        ] {
            assert!(!names.iter().any(|name| name == omitted), "{omitted}");
        }
        let subst = String::from_utf8(member(&head, "subst")?.to_vec())?;
        let id = text(git(&root, &["rev-parse", "HEAD"])?)?;
        assert!(subst.starts_with(&format!("H={id} ")), "{subst}");
        assert!(subst.contains("aN=Mapped Name"), "{subst}");
        assert!(subst.contains("d= (HEAD -> main, tag: light)"), "{subst}");
        assert_eq!(member(&head, "nosubst")?, SUBST.as_bytes());
        assert_eq!(member(&head, "valuesubst")?, SUBST.as_bytes());
        // Line endings, then ident, then export-subst.
        let blob = text(git(&root, &["rev-parse", "HEAD:ident.txt"])?)?;
        let short = text(git(&root, &["rev-parse", "--short", "HEAD"])?)?;
        assert_eq!(
            member(&head, "ident.txt")?,
            format!("{short}\r\n$Id: {blob} $\r\n").as_bytes()
        );
        assert_eq!(member(&head, "order.txt")?, b"a\nb\r\nz\r\n");

        compare_archive(&root, &["--prefix=p/", "HEAD"])?;
        // An annotated tag substitutes the tagged commit and its decorations.
        let tagged = compare_archive(&root, &["v1"])?;
        assert!(
            String::from_utf8(member(&tagged, "subst")?.to_vec())?.contains("d= (tag: v1, side)")
        );
        compare_archive(&root, &["HEAD~1"])?;
        // Tree archives omit ignored paths but never substitute.
        let tree = compare_archive(&root, &["HEAD^{tree}"])?;
        assert_eq!(member(&tree, "subst")?, SUBST.as_bytes());
        compare_archive(&root, &["HEAD", "keep"])?;
        // Explicit ignored paths match but produce no members.
        assert!(compare_archive(&root, &["HEAD", "ign"])?.is_empty());
        assert!(compare_archive(&root, &["HEAD", "ign/a"])?.is_empty());
        assert!(git(&root, &["archive", "HEAD", "ign/nope"]).is_err());
        assert!(
            !rgit_output(&root, &["archive", "HEAD", "ign/nope"])?
                .status
                .success()
        );

        // A detached HEAD decorates without an arrow.
        git(&root, &["checkout", "-q", "--detach", "HEAD"])?;
        compare_archive(&root, &["HEAD"])?;
        git(&root, &["checkout", "-q", "main"])?;

        // info/attributes applies to tree attributes as well.
        write(&root, ".git/info/attributes", b"keep/b export-ignore\n")?;
        compare_archive(&root, &["HEAD"])?;
        fs::remove_file(root.join(".git/info/attributes"))?;

        // --worktree-attributes replaces the archived tree's attributes.
        write(
            &root,
            ".gitattributes",
            b"keep export-ignore\nsubst -export-subst\n",
        )?;
        write(&root, "nested/.gitattributes", b"shown export-ignore\n")?;
        let worktree = compare_archive(&root, &["--worktree-attributes", "HEAD"])?;
        let names = member_names(&worktree);
        assert!(names.iter().any(|name| name == "ign/a"));
        assert!(names.iter().any(|name| name == "nested/hidden"));
        assert!(!names.iter().any(|name| name.starts_with("keep")));
        assert!(!names.iter().any(|name| name == "nested/shown"));
        assert_eq!(member(&worktree, "subst")?, SUBST.as_bytes());
        // Without worktree files, no tree or index attributes are consulted.
        fs::remove_file(root.join(".gitattributes"))?;
        fs::remove_file(root.join("nested/.gitattributes"))?;
        compare_archive(&root, &["--worktree-attributes", "HEAD"])?;
        // The default still reads the archived tree.
        compare_archive(&root, &["HEAD"])?;
        git(&root, &["checkout", "-q", "--", "."])?;

        // Placeholders that need unsupported machinery are refused.
        write(&root, "relative", b"$Format:%ar$\n")?;
        write(&root, ".gitattributes", b"relative export-subst\n")?;
        git(&root, &["add", "."])?;
        git(&root, &["commit", "-q", "-m", "relative"])?;
        git(&root, &["archive", "HEAD"])?;
        let refused = rgit_output(&root, &["archive", "HEAD"])?;
        assert!(!refused.status.success());
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("export-subst placeholder"),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
        assert!(refused.stdout.is_empty());
    }
    Ok(())
}

#[test]
fn archive_zip_omits_export_ignored_members() -> Result {
    let scratch = Scratch::new("export-zip")?;
    let root = scratch.0.join("repo");
    init(&root, "sha1", "files")?;
    export_fixture(&root)?;
    let output = scratch.0.join("rgit.zip");
    rgit(
        &root,
        &[
            "archive",
            "--format=zip",
            "-o",
            output.to_str().ok_or("non-UTF-8 scratch path")?,
            "HEAD",
        ],
    )?;
    let zip = fs::read(&output)?;
    // Central directory names follow the 46-byte fixed header.
    let mut names = Vec::new();
    let mut offset = 0;
    while let Some(position) = zip[offset..]
        .windows(4)
        .position(|window| window == b"PK\x01\x02")
    {
        let start = offset + position;
        let length = usize::from(u16::from_le_bytes([zip[start + 28], zip[start + 29]]));
        names.push(String::from_utf8_lossy(&zip[start + 46..start + 46 + length]).into_owned());
        offset = start + 46 + length;
    }
    let expected = text(
        git(&root, &["archive", "--format=tar", "HEAD"])
            .and_then(|tar| Ok(member_names(&tar_members(&tar)?).join("\n").into_bytes()))?,
    )?;
    assert_eq!(names.join("\n"), expected);
    Ok(())
}
