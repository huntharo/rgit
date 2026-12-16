#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

use std::{
    error::Error as StdError,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use rgit_core::store::{
    Error, HashKind, ObjectKind, Oid, Repository, attributes::Attribute, config::Config,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

struct Fixture {
    _root: TempDir,
    path: PathBuf,
    hash: HashKind,
}

impl Fixture {
    fn new(hash: HashKind, bare: bool) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("repo");
        fs::create_dir(&path)?;
        let format = match hash {
            HashKind::Sha1 => "--object-format=sha1",
            HashKind::Sha256 => "--object-format=sha256",
        };
        let mut args = vec!["init", "--initial-branch=main", format];
        if bare {
            args.push("--bare");
        }
        git(&path, &args, b"")?;
        Ok(Self {
            _root: root,
            path,
            hash,
        })
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        git(&self.path, args, b"")
    }

    fn commit(&self) -> Result<Oid> {
        fs::write(self.path.join("tracked"), b"independent Git fixture\n")?;
        self.git(&["add", "tracked"])?;
        self.git(&["commit", "-m", "fixture"])?;
        self.id("HEAD")
    }

    fn id(&self, name: &str) -> Result<Oid> {
        oid(&self.git(&["rev-parse", "--verify", name])?)
    }

    fn git_dir(&self) -> PathBuf {
        if self.path.join(".git").is_dir() {
            self.path.join(".git")
        } else {
            self.path.clone()
        }
    }

    fn db(&self) -> Result<rgit_core::store::odb::ObjectDatabase> {
        Ok(Repository::discover(&self.path)?.object_database()?)
    }

    fn hash_blob(&self, data: &[u8]) -> Result<Oid> {
        oid(&git(&self.path, &["hash-object", "-w", "--stdin"], data)?)
    }

    fn loose(&self, id: Oid) -> Result<PathBuf> {
        let hex = hex(id)?;
        Ok(self
            .git_dir()
            .join("objects")
            .join(&hex[..2])
            .join(&hex[2..]))
    }

    fn pack_dir(&self) -> PathBuf {
        self.git_dir().join("objects/pack")
    }
}

fn command(path: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", path.join("absent-global-config"))
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .args(["-c", "core.autocrlf=false", "-c", "user.useConfigOnly=true"])
        .args(args);
    command
}

fn run(path: &Path, args: &[&str], input: &[u8]) -> io::Result<Output> {
    let mut child = command(path, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut pipe) = child.stdin.take() {
        pipe.write_all(input)?;
    }
    child.wait_with_output()
}

fn git(path: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let out = run(path, args, input)?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        ))
        .into());
    }
    Ok(out.stdout)
}

fn oid(bytes: &[u8]) -> Result<Oid> {
    Oid::from_hex(bytes.trim_ascii()).map_err(|err| io::Error::other(format!("{err:?}")).into())
}

fn hex(id: Oid) -> Result<String> {
    Ok(String::from_utf8(
        id.to_hex()
            .map_err(|err| io::Error::other(format!("{err:?}")))?,
    )?)
}

fn git_path(path: &Path, key: &str) -> Result<PathBuf> {
    let out = git(path, &["rev-parse", "--path-format=absolute", key], b"")?;
    Ok(PathBuf::from(String::from_utf8(out.trim_ascii_end().to_vec())?).canonicalize()?)
}

#[test]
fn discovery_config_and_worktree_routing() -> Result {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let repo = Fixture::new(hash, false)?;
        let commit = repo.commit()?;
        let deep = repo.path.join("sub/deep");
        fs::create_dir_all(&deep)?;
        let reader = Repository::discover(&deep)?;
        assert_eq!(reader.format().hash, hash);
        assert_eq!(
            reader.git_dir().canonicalize()?,
            git_path(&deep, "--git-dir")?
        );
        assert_eq!(
            reader.work_dir().map(Path::canonicalize).transpose()?,
            Some(git_path(&deep, "--show-toplevel")?)
        );
        assert!(!reader.settings().bare);

        let linked = repo._root.path().join("linked with space");
        repo.git(&[
            "worktree",
            "add",
            "-b",
            "linked",
            linked.to_str().ok_or(io::Error::other("fixture path"))?,
        ])?;
        let reader = Repository::discover(&linked)?;
        let admin = reader.git_dir().canonicalize()?;
        assert_eq!(admin, git_path(&linked, "--git-dir")?);
        assert_eq!(
            reader.common_dir().canonicalize()?,
            git_path(&linked, "--git-common-dir")?
        );
        assert_eq!(reader.resolve(b"HEAD")?, commit);
        assert_eq!(
            Repository::discover(&admin)?
                .work_dir()
                .map(Path::canonicalize)
                .transpose()?,
            Some(linked.canonicalize()?)
        );

        // Exercise the relative layouts without requiring a Git release
        // new enough to provide git worktree add --relative-paths.
        let admin_name = admin
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(io::Error::other("worktree ID"))?;
        fs::write(
            linked.join(".git"),
            format!("gitdir: ../repo/.git/worktrees/{admin_name}\n"),
        )?;
        fs::write(
            admin.join("gitdir"),
            b"../../../../linked with space/.git\n",
        )?;
        assert_eq!(Repository::discover(&linked)?.resolve(b"HEAD")?, commit);
        assert_eq!(Repository::discover(&admin)?.resolve(b"HEAD")?, commit);
        assert_eq!(git_path(&linked, "--git-dir")?, admin);

        let bare = Fixture::new(hash, true)?;
        let bare_reader = Repository::discover(&bare.path)?;
        assert!(bare_reader.settings().bare);
        assert!(bare_reader.work_dir().is_none());
        let blob = bare.hash_blob(b"test")?;
        assert_eq!(bare_reader.object_database()?.read(blob)?.data, b"test");
    }
    let root = tempfile::tempdir()?;
    let checkout = root.path().join("checkout");
    let admin = root.path().join("separate");
    git(
        root.path(),
        &["init", "--separate-git-dir=separate", "checkout"],
        b"",
    )?;
    let reader = Repository::discover(&checkout)?;
    assert_eq!(reader.git_dir().canonicalize()?, admin.canonicalize()?);
    Ok(())
}

#[test]
fn config_retains_bytes_and_refuses_unsupported_extensions() -> Result {
    let fixture = Fixture::new(HashKind::Sha256, false)?;
    let config_path = fixture.git_dir().join("config");
    let baseline = fs::read(&config_path)?;
    let mut bytes = baseline.clone();
    bytes.extend_from_slice(b"# preserved\r\n[Demo \"Case\\\"Sensitive\"]\r\n\tFlag\r\n\tkey =  \" a # ;\"  \\t \\n \\b \\\\ \\\"  # ignored\r\n\tjoin = foo\\\r\nbar\r\n[Old.Mixed.Case]\n\tfield = legacy\n[core]\n\tignoreCase = yes\n\tsymlinks = off\n\tprecomposeUnicode\n[extensions]\n\trefStorage = files\n");
    fs::write(&config_path, &bytes)?;
    let repo = Repository::discover(&fixture.path)?;
    let cfg = repo.config();
    assert_eq!(cfg.raw(), bytes);
    for (section, subsection, key, compiled) in [
        (
            b"demo".as_slice(),
            b"Case\"Sensitive".as_slice(),
            b"key".as_slice(),
            "demo.Case\"Sensitive.key",
        ),
        (
            b"demo",
            b"Case\"Sensitive",
            b"join",
            "demo.Case\"Sensitive.join",
        ),
        (b"old", b"mixed.case", b"field", "old.mixed.case.field"),
    ] {
        let raw = fixture.git(&["config", "--local", "-z", "--get", compiled])?;
        assert_eq!(
            cfg.get(section, Some(subsection), key)
                .and_then(|entry| entry.value.as_deref()),
            raw.strip_suffix(&[0]),
            "{compiled}"
        );
    }
    let blank = Config::parse(b"[section] key = a \"\" \n".to_vec())?;
    assert_eq!(
        blank
            .get(b"section", None, b"key")
            .and_then(|entry| entry.value.as_deref()),
        Some(b"a ".as_slice())
    );
    assert!(repo.settings().ignore_case);
    assert!(repo.settings().precompose_unicode);
    assert!(!repo.settings().symlinks);
    let bytes = b"[byte \"\xff\"]\nkey = \"\xfe\"\n".to_vec();
    let cfg = Config::parse(bytes.clone())?;
    assert_eq!(cfg.raw(), bytes);
    assert_eq!(
        cfg.entries()[0].subsection.as_deref(),
        Some([0xff].as_slice())
    );
    assert_eq!(cfg.entries()[0].value, Some(vec![0xfe]));
    assert!(matches!(
        Config::parse(b"[s]\na = \\q\n".to_vec()),
        Err(Error::ConfigSyntax(2))
    ));

    for (mut extra, expected) in [
        (
            b"[extensions]\nprivateBackend = true\n".to_vec(),
            b"privatebackend".as_slice(),
        ),
        (
            b"[extensions]\nrefStorage = reftable\n".to_vec(),
            b"refstorage",
        ),
        (
            b"[extensions]\nobjectFormat = md5\n".to_vec(),
            b"objectformat",
        ),
    ] {
        let mut config = baseline.clone();
        config.append(&mut extra);
        fs::write(&config_path, &config)?;
        assert!(
            matches!(Repository::discover(&fixture.path), Err(Error::UnsupportedExtension(name)) if name == expected)
        );
    }
    let mut version = baseline;
    version.extend_from_slice(b"[core]\nrepositoryFormatVersion = 2\n");
    fs::write(config_path, version)?;
    assert!(matches!(
        Repository::discover(&fixture.path),
        Err(Error::UnsupportedFormat(2))
    ));
    Ok(())
}

#[test]
fn git_ignore_and_attribute_oracles() -> Result {
    let fixture = Fixture::new(HashKind::Sha1, false)?;
    let path = &fixture.path;
    fixture.git(&["config", "core.ignorecase", "false"])?;
    fs::create_dir_all(path.join("sub/deeper"))?;
    fs::write(path.join(".gitignore"), b"\xef\xbb\xbf# comment\r\n/root-only\n*.tmp\n!keep.tmp\nignored/\n!ignored/inside\na/**/b\nspace\\ \n\\#literal\n\\!literal\nchoice[!x]?.txt\n[[:digit:]]-test\nsubonly/\n")?;
    fs::write(
        path.join("sub/.gitignore"),
        b"/root-only\n!local.tmp\n/deeper/**/secret\n",
    )?;
    fs::write(path.join(".git/info/exclude"), b"private\nkeep.tmp\n")?;

    let reader = Repository::discover(path)?;
    for (name, dir) in [
        ("root-only", false),
        ("sub/root-only", false),
        ("sub/deeper/root-only", false),
        ("scratch.tmp", false),
        ("keep.tmp", false),
        ("sub/local.tmp", false),
        ("ignored/inside", false),
        ("ignored", false),
        ("ignored/", true),
        ("a/b", false),
        ("a/x/y/b", false),
        ("a/x/bee", false),
        ("a/xb", false),
        ("#literal", false),
        ("!literal", false),
        ("choiceaz.txt", false),
        ("choicexz.txt", false),
        ("7-test", false),
        ("sub/deeper/secret", false),
        ("sub/deeper/x/secret", false),
        ("private", false),
        ("sub/file", false),
    ] {
        let out = run(path, &["check-ignore", "--no-index", "-q", "--", name], b"")?;
        assert!(
            matches!(out.status.code(), Some(0 | 1)),
            "{name}: {:?}",
            out.stderr
        );
        assert_eq!(
            reader.is_ignored(name.as_bytes(), dir)?,
            out.status.success(),
            "{name}"
        );
    }
    #[cfg(unix)]
    {
        let out = run(
            path,
            &["check-ignore", "--no-index", "-q", "--", "space "],
            b"",
        )?;
        assert!(out.status.success());
        assert!(reader.is_ignored(b"space ", false)?);
    }

    fs::write(path.join(".gitattributes"), b"[attr]custom -diff text mode=macro\n*.bin binary\n*.txt custom\n\"quote name.txt\" quoted\n*.typed key=value -other !explicit\nsub/ directory\nsub/** inherited\n!negative negative\n")?;
    fs::write(
        path.join("sub/.gitattributes"),
        b"[attr]ignored another\n*.txt -text mode=nested ignored\n",
    )?;
    fs::write(
        path.join(".git/info/attributes"),
        b"sub/deeper/file.txt !mode priority\n[attr]custom -diff text mode=info\n",
    )?;
    let keys = [
        "diff",
        "merge",
        "text",
        "mode",
        "binary",
        "custom",
        "another",
        "ignored",
        "quoted",
        "key",
        "other",
        "explicit",
        "directory",
        "inherited",
        "priority",
        "negative",
    ];
    for path_name in [
        "file.txt",
        "asset.bin",
        "quote name.txt",
        "other.typed",
        "sub/file.txt",
        "sub/deeper/file.txt",
        "sub/child",
        "sub/",
        "negative",
    ] {
        let mut args = vec!["check-attr", "-z"];
        args.extend(keys);
        args.extend(["--", path_name]);
        let expected = git(path, &args, b"")?;
        let actual = reader.attributes(path_name.as_bytes())?;
        for fields in expected
            .split(|&b| b == 0)
            .collect::<Vec<_>>()
            .as_chunks::<3>()
            .0
        {
            let value = match actual.get(fields[1]) {
                Some(Attribute::Set) => b"set".as_slice(),
                Some(Attribute::Unset) => b"unset",
                Some(Attribute::Value(value)) => value,
                Some(Attribute::Unspecified) | None => b"unspecified",
            };
            assert_eq!(
                value,
                fields[2],
                "{path_name} {:?}",
                fields[1].escape_ascii()
            );
        }
    }
    Ok(())
}

#[test]
fn loose_objects_files_refs_and_peeling() -> Result {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let fixture = Fixture::new(hash, false)?;
        let commit = fixture.commit()?;
        let tree = fixture.id("HEAD^{tree}")?;
        let blob = fixture.id("HEAD:tracked")?;
        fixture.git(&["tag", "-a", "-m", "annotated", "v1"])?;
        let tag = fixture.id("v1")?;
        fixture.git(&["symbolic-ref", "refs/links/current", "refs/heads/main"])?;
        let repo = Repository::discover(&fixture.path)?;
        for (id, kind, name) in [
            (commit, ObjectKind::Commit, "commit"),
            (tree, ObjectKind::Tree, "tree"),
            (blob, ObjectKind::Blob, "blob"),
            (tag, ObjectKind::Tag, "tag"),
        ] {
            let db = repo.object_database()?;
            let object = db.read(id)?;
            assert_eq!(db.read_header(id)?, (kind, object.data.len() as u64));
            assert_eq!(object.kind, kind);
            assert_eq!(object.data, fixture.git(&["cat-file", name, &hex(id)?])?);
        }
        assert!(repo.resolve(b"current").is_err());
        assert_eq!(repo.resolve(b"refs/links/current")?, commit);
        assert_eq!(repo.resolve(b"v1^{tree}")?, tree);
        assert_eq!(repo.resolve(b"HEAD")?, commit);
        assert_eq!(repo.object_database()?.peel_tags(tag)?.0, commit);
        fixture.git(&["pack-refs", "--all"])?;
        fs::create_dir(fixture.git_dir().join("refs/heads/main"))?;
        assert_eq!(repo.resolve(b"HEAD")?, fixture.id("HEAD")?);
        let refs = repo.references()?;
        let names = fixture.git(&["for-each-ref", "--format=%(refname)"])?;
        assert_eq!(
            refs.iter().map(|r| r.name.as_slice()).collect::<Vec<_>>(),
            names
                .trim_ascii_end()
                .split(|&b| b == b'\n')
                .collect::<Vec<_>>()
        );
        assert_eq!(
            refs.iter()
                .find(|r| r.name == b"refs/tags/v1")
                .and_then(|r| r.peeled),
            Some(commit)
        );
        fixture.git(&["fsck", "--strict"])?;

        fs::write(
            fixture.git_dir().join("refs/links/a"),
            b"ref: refs/links/b\n",
        )?;
        fs::write(
            fixture.git_dir().join("refs/links/b"),
            b"ref: refs/links/a\n",
        )?;
        assert!(matches!(
            repo.resolve(b"refs/links/a"),
            Err(Error::RefCycle)
        ));
        assert!(matches!(
            repo.resolve(b"refs/heads/../config"),
            Err(Error::InvalidRef(_))
        ));
        fs::write(
            fixture.git_dir().join("refs/links/absent"),
            format!("{}\n", "1".repeat(hash.byte_len() * 2)),
        )?;
        assert!(matches!(
            repo.resolve(b"refs/links/absent"),
            Err(Error::MissingObject(_))
        ));
    }
    Ok(())
}

fn make_pack(fixture: &Fixture, group: usize, offset_delta: bool) -> Result<(Vec<Oid>, PathBuf)> {
    let mut bytes = Vec::new();
    let mut ids = Vec::new();
    for version in 0..12 {
        let mut data = format!("group {group}, version {version}\n").into_bytes();
        for n in 0..2000 {
            writeln!(
                data,
                "line {n:04} with some shared content {:08x}",
                n * 1021 + group
            )?;
        }
        let id = fixture.hash_blob(&data)?;
        writeln!(bytes, "{} group-{group}", hex(id)?)?;
        ids.push(id);
    }
    let mut args = vec![
        "pack-objects",
        "--threads=1",
        "--window=32",
        "--index-version=2,12",
    ];
    if offset_delta {
        args.push("--delta-base-offset");
    }
    args.push(".git/objects/pack/pack");
    let output = git(&fixture.path, &args, &bytes)?;
    let name = format!("pack-{}", String::from_utf8_lossy(output.trim_ascii_end()));
    let idx = fixture.pack_dir().join(format!("{name}.idx"));
    let pack = fs::read(idx.with_extension("pack"))?;
    let index = fs::read(&idx)?;
    let records = 8 + 1024 + (fixture.hash.byte_len() + 4) * ids.len();
    assert_eq!(
        (0..ids.len())
            .filter(|&i| index[records + i * 4] & 0x80 != 0)
            .count(),
        ids.len() - 1
    );
    let listing = fixture.git(&[
        "verify-pack",
        "-v",
        idx.to_str().ok_or(io::Error::other("index path"))?,
    ])?;
    let mut seen = 0;
    for line in std::str::from_utf8(&listing)?.lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        if let [id, "blob", _, _, offset, _, _] = fields.as_slice()
            && id.len() == fixture.hash.byte_len() * 2
        {
            assert_eq!(
                (pack[offset.parse::<usize>()?] >> 4) & 7,
                if offset_delta { 6 } else { 7 }
            );
            seen += 1;
        }
    }
    assert!(seen > 0, "Git did not generate a delta for group {group}");
    for &id in &ids {
        let path = fixture.loose(id)?;
        make_writable(&path)?;
        fs::remove_file(path)?;
    }
    Ok((ids, idx))
}

#[test]
fn git_gc_and_midx_with_both_delta_kinds_and_large_index_offsets() -> Result {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let repo = Fixture::new(hash, false)?;
        let commit = repo.commit()?;
        let blob = repo.id("HEAD:tracked")?;
        repo.git(&["gc", "--prune=now"])?;
        assert!(!repo.loose(commit)?.exists());
        assert_eq!(
            repo.db()?.read(commit)?.data,
            repo.git(&["cat-file", "commit", "HEAD"])?
        );
        let db = repo.db()?;
        let (mut ids, _) = make_pack(&repo, 1, true)?;
        ids.extend(make_pack(&repo, 2, false)?.0);
        let midx = repo.pack_dir().join("multi-pack-index");
        for version in ["1", "2"] {
            if midx.is_file() {
                make_writable(&midx)?;
                fs::remove_file(&midx)?;
            }
            repo.git(&[
                "-c",
                &format!("midx.version={version}"),
                "multi-pack-index",
                "write",
            ])?;
            repo.git(&["multi-pack-index", "verify"])?;
            assert!(repo.pack_dir().join("multi-pack-index").is_file());
            let mut session = db.open_session();
            for &id in &ids {
                let actual = db.read(id)?;
                assert_eq!(
                    session.read_header(id)?,
                    (actual.kind, actual.data.len() as u64)
                );
                assert_eq!(actual.kind, ObjectKind::Blob);
                assert_eq!(actual.data, repo.git(&["cat-file", "blob", &hex(id)?])?);
            }
        }
        assert_eq!(db.read(blob)?.data, b"independent Git fixture\n");
        repo.git(&["fsck", "--strict"])?;
    }
    Ok(())
}

fn digest(kind: HashKind, data: &[u8]) -> Result<Vec<u8>> {
    Ok(match kind {
        HashKind::Sha1 => sha1dc::digest(data)
            .map_err(|_| io::Error::other("fixture SHA-1 collision"))?
            .as_bytes()
            .to_vec(),
        HashKind::Sha256 => Sha256::digest(data).to_vec(),
    })
}

fn resign(kind: HashKind, data: &mut [u8]) -> Result {
    let split = data.len() - kind.byte_len();
    let (body, trailer) = data.split_at_mut(split);
    trailer.copy_from_slice(&digest(kind, body)?);
    Ok(())
}

#[test]
fn corrupt_loose_pack_and_midx_data_fail_closed() -> Result {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let fixture = Fixture::new(hash, false)?;
        let first = fixture.hash_blob(b"first")?;
        let other = fixture.hash_blob(b"other")?;
        let path = fixture.loose(first)?;
        let raw = fs::read(&path)?;
        make_writable(&path)?;
        fs::copy(fixture.loose(other)?, &path)?;
        make_writable(&path)?;
        let db = fixture.db()?;
        assert!(matches!(db.read(first), Err(Error::HashMismatch(id)) if id == first));
        fs::write(&path, &raw[..raw.len() - 1])?;
        assert!(db.read(first).is_err());
        let mut trailing = raw;
        trailing.push(0);
        fs::write(&path, trailing)?;
        assert!(matches!(
            db.read(first),
            Err(Error::Malformed("trailing zlib data"))
        ));

        let (ids, idx) = make_pack(&fixture, 3, true)?;
        let id = ids[0];
        let pack = idx.with_extension("pack");
        make_writable(&pack)?;
        let original = fs::read(&pack)?;
        let mut bad = original.clone();
        bad[13] ^= 0x20;
        fs::write(&pack, &bad)?;
        assert!(matches!(db.read(id), Err(Error::Checksum("pack"))));
        fs::write(&pack, &original[..original.len() - 1])?;
        assert!(db.read(id).is_err());
        fs::write(&pack, original)?;

        make_writable(&idx)?;
        let original = fs::read(&idx)?;
        let mut bad = original.clone();
        bad[11] = 127; // An incorrect first fanout bucket with a valid checksum.
        resign(hash, &mut bad)?;
        fs::write(&idx, &bad)?;
        assert!(matches!(
            db.read(id),
            Err(Error::Malformed("object index fanout"))
        ));
        bad = original.clone();
        let crc = 8 + 1024 + hash.byte_len() * ids.len();
        for row in 0..ids.len() {
            bad[crc + row * 4] ^= 0x20;
        }
        resign(hash, &mut bad)?;
        fs::write(&idx, &bad)?;
        assert!(matches!(db.read(id), Err(Error::Checksum("pack entry"))));
        // Keep object names ordered and move two offset/CRC pairs. The
        // outer checksums still verify, but the object must hash to its key.
        let mut bad = original.clone();
        for table in [crc, crc + ids.len() * 4] {
            for i in 0..4 {
                bad.swap(table + i, table + i + 4);
            }
        }
        resign(hash, &mut bad)?;
        fs::write(&idx, &bad)?;
        let swapped =
            Oid::from_bytes(hash, &original[8 + 1024..][..hash.byte_len()]).map_err(Error::from)?;
        assert!(matches!(db.read(swapped), Err(Error::HashMismatch(_))));
        fs::write(&idx, original)?;

        fixture.git(&["multi-pack-index", "write"])?;
        let midx = fixture.pack_dir().join("multi-pack-index");
        make_writable(&midx)?;
        let original = fs::read(&midx)?;
        let mut bad = original.clone();
        bad[5] = 42;
        resign(hash, &mut bad)?;
        fs::write(&midx, &bad)?;
        assert!(matches!(
            db.read(id),
            Err(Error::Malformed("multi-pack-index hash type"))
        ));
        bad = original;
        let end = bad.len() - 1;
        bad[end] ^= 0xff;
        fs::write(midx, bad)?;
        assert!(matches!(db.read(id), Err(Error::Checksum("object index"))));
    }
    Ok(())
}

fn make_writable(path: &Path) -> io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(permissions.mode() | 0o200);
    }
    #[cfg(windows)]
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "Windows read-only attribute"
    )]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)
}

#[test]
fn generated_deep_delta_chain_has_a_strict_limit() -> Result {
    // Minimal literal-only deltas over four-byte blobs. The pack framing
    // follows gitformat-pack; Git independently generates the index and
    // confirms that the deepest resulting blob is readable.
    let fixture = Fixture::new(HashKind::Sha1, false)?;
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend_from_slice(&514u32.to_be_bytes());
    let mut previous_end = pack.len();
    for step in 0..514u32 {
        let offset = pack.len();
        let value = step.to_le_bytes();
        if step == 0 {
            pack.push(0x34);
            pack.extend(zlib(&value)?);
        } else {
            pack.push(0x67);
            // Since this fixture's preceding records are short, their
            // backward distances fit one byte.
            let distance = u8::try_from(offset - previous_end)?;
            assert!(distance < 128);
            pack.push(distance);
            let delta = [4, 4, 4, value[0], value[1], value[2], value[3]];
            pack.extend(zlib(&delta)?);
        }
        previous_end = offset;
    }
    pack.extend(digest(fixture.hash, &pack)?);
    git(
        &fixture.path,
        &["index-pack", "--index-version=2", "--stdin"],
        &pack,
    )?;
    let db = fixture.db()?;
    for step in [0u32, 512, 513] {
        let value = step.to_le_bytes();
        let id = oid(&git(&fixture.path, &["hash-object", "--stdin"], &value)?)?;
        assert_eq!(fixture.git(&["cat-file", "blob", &hex(id)?])?, value);
        if step == 513 {
            assert!(matches!(db.read(id), Err(Error::Limit("delta depth"))));
        } else {
            assert_eq!(db.read(id)?.data, value);
        }
    }
    Ok(())
}

fn zlib(input: &[u8]) -> Result<Vec<u8>> {
    let mut stream = zlib_rs::Deflate::new(1, true, 15);
    let mut output = [0; 128];
    let status = stream
        .compress(input, &mut output, zlib_rs::DeflateFlush::Finish)
        .map_err(|err| io::Error::other(err.as_str()))?;
    assert_eq!(status, zlib_rs::Status::StreamEnd);
    Ok(output[..stream.total_out() as usize].to_vec())
}

#[cfg(any(unix, windows))]
#[test]
fn held_roots_refuse_metadata_parent_links() -> Result {
    let fixture = Fixture::new(HashKind::Sha1, false)?;
    let reader = Repository::discover(&fixture.path)?;
    let nested = fixture.path.join("nested");
    fs::create_dir(&nested)?;
    fs::write(nested.join(".gitignore"), b"candidate\n")?;
    fs::write(nested.join(".gitattributes"), b"candidate tagged\n")?;
    assert!(reader.is_ignored(b"nested/candidate", false)?);
    assert_eq!(
        reader
            .attributes(b"nested/candidate")?
            .get(b"tagged".as_slice()),
        Some(&Attribute::Set)
    );

    let external = fixture._root.path().join("external");
    fs::create_dir(&external)?;
    fs::write(external.join(".gitignore"), b"!candidate\n")?;
    fs::write(external.join(".gitattributes"), b"candidate decoy\n")?;
    fs::rename(&nested, fixture.path.join("original"))?;
    directory_link(&external, &nested)?;
    assert!(reader.is_ignored(b"nested/candidate", false).is_err());
    assert!(reader.attributes(b"nested/candidate").is_err());
    #[cfg(windows)]
    fs::remove_dir(nested)?;
    #[cfg(unix)]
    fs::remove_file(nested)?;
    Ok(())
}

#[cfg(unix)]
fn directory_link(target: &Path, link: &Path) -> Result {
    Ok(std::os::unix::fs::symlink(target, link)?)
}

#[cfg(windows)]
fn directory_link(target: &Path, link: &Path) -> Result {
    let output = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(String::from_utf8_lossy(&output.stderr).into_owned()).into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn unix_relative_metadata_paths_preserve_non_utf8_bytes() -> Result {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let fixture = Fixture::new(HashKind::Sha1, false)?;
    let nested = fixture.path.join(OsStr::from_bytes(b"dir-\xff"));
    fs::create_dir(&nested)?;
    fs::write(nested.join(".gitignore"), b"file-\xfe\n")?;
    fs::write(nested.join(".gitattributes"), b"file-\xfe raw\n")?;
    let query = b"dir-\xff/file-\xfe";
    let output = command(&fixture.path, &["check-ignore", "--no-index", "-q", "--"])
        .arg(OsStr::from_bytes(query))
        .output()?;
    assert!(output.status.success());
    let reader = Repository::discover(&fixture.path)?;
    assert!(reader.is_ignored(query, false)?);
    assert_eq!(
        reader.attributes(query)?.get(b"raw".as_slice()),
        Some(&Attribute::Set)
    );
    Ok(())
}

#[test]
fn ref_delta_cycles_are_refused_even_with_valid_trailers() -> Result {
    let fixture = Fixture::new(HashKind::Sha1, false)?;
    let (_, idx) = make_pack(&fixture, 4, false)?;
    let pack = idx.with_extension("pack");
    let info = fixture.git(&[
        "verify-pack",
        "-v",
        idx.to_str().ok_or(io::Error::other("index path"))?,
    ])?;
    let (cycle, offset) = std::str::from_utf8(&info)?
        .lines()
        .find_map(|line| {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            let [id, "blob", _, _, offset, _, _] = fields.as_slice() else {
                return None;
            };
            Some((oid(id.as_bytes()).ok()?, offset.parse::<usize>().ok()?))
        })
        .ok_or(io::Error::other("REF_DELTA fixture"))?;
    let mut pack_bytes = fs::read(&pack)?;
    let mut idx_bytes = fs::read(&idx)?;
    let width = cycle.as_bytes().len();
    let count = 12;
    let start = 8 + 1024;
    let crc = start + count * width;
    let offsets = crc + count * 4;
    let wide_offsets = offsets + count * 4;
    let row = idx_bytes[start..crc]
        .chunks_exact(width)
        .position(|id| id == cycle.as_bytes())
        .ok_or(io::Error::other("missing delta in index"))?;
    let pack_trailer = pack_bytes.len() - width;
    let mut end = pack_trailer;
    for location in idx_bytes[offsets..wide_offsets].as_chunks::<4>().0 {
        let word = u32::from_be_bytes(*location);
        let location = if word & 0x8000_0000 == 0 {
            word as usize
        } else {
            let at = wide_offsets + (word & 0x7fff_ffff) as usize * 8;
            usize::try_from(u64::from_be_bytes(idx_bytes[at..at + 8].try_into()?))?
        };
        if location > offset {
            end = end.min(location);
        }
    }
    let mut base = offset;
    while pack_bytes[base] & 0x80 != 0 {
        base += 1;
    }
    base += 1;
    pack_bytes[base..base + width].copy_from_slice(cycle.as_bytes());
    let record_crc = crc32fast::hash(&pack_bytes[offset..end]).to_be_bytes();
    idx_bytes[crc + row * 4..][..4].copy_from_slice(&record_crc);
    resign(fixture.hash, &mut pack_bytes)?;
    let idx_trailer = idx_bytes.len() - 2 * width;
    idx_bytes[idx_trailer..][..width].copy_from_slice(&pack_bytes[pack_trailer..]);
    resign(fixture.hash, &mut idx_bytes)?;
    make_writable(&pack)?;
    make_writable(&idx)?;
    fs::write(pack, pack_bytes)?;
    fs::write(idx, idx_bytes)?;
    assert!(matches!(fixture.db()?.read(cycle), Err(Error::DeltaCycle)));
    Ok(())
}

/// Every byte at the three config name boundaries (section header, first key
/// byte, later key byte) parses or fails exactly as `git config --list` does.
/// This is the native oracle for the `rgit_kernel::config` Anneal roots.
#[test]
fn config_name_bytes_match_c_git_for_every_byte() -> Result {
    let root = tempfile::tempdir()?;
    let file = root.path().join("config");
    let file_arg = file.to_str().ok_or("non-UTF-8 temporary path")?;
    let mut mismatches = Vec::new();
    for byte in 1..=u8::MAX {
        for (shape, bytes) in [
            (
                "section",
                [b"[s".as_slice(), &[byte], b"x]\n\tk = v\n"].concat(),
            ),
            (
                "key first",
                [b"[s]\n\t".as_slice(), &[byte], b"k = v\n"].concat(),
            ),
            (
                "key later",
                [b"[s]\n\tk".as_slice(), &[byte], b"x = v\n"].concat(),
            ),
        ] {
            fs::write(&file, &bytes)?;
            let git = run(root.path(), &["config", "--file", file_arg, "--list"], b"")?;
            let ours = Config::parse(bytes);
            if git.status.success() != ours.is_ok() {
                mismatches.push(format!(
                    "{shape} byte {byte:#04x}: C Git {}, rgit {:?}",
                    git.status,
                    ours.err()
                ));
            }
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    Ok(())
}
