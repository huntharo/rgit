//! PWR-509: object alternates, `clone --reference`/`--dissociate`,
//! `repack -l`, `push --atomic`, extended shallow fetch, and adversarial
//! receive/upload-pack input. C Git is an independent fixture generator and
//! oracle only; rgit never invokes it at runtime.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use support::{Result, git, git_command};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");
const CASES: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

/// An rgit command with the same isolated environment as `git_command`.
fn rgit_command(root: &Path) -> Command {
    let reference = git_command(root);
    let mut command = Command::new(RGIT);
    for (key, value) in reference.get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    command
        .current_dir(root)
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("RGIT_FAILPOINT")
        .env_remove("GIT_SSH")
        .env_remove("GIT_SSH_COMMAND")
        .env_remove("RGIT_SSH");
    command
}

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let output = rgit_command(root).args(args).output()?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn stdout(output: Output) -> Result<String> {
    Ok(String::from_utf8(output.stdout)?)
}

fn init(root: &Path, name: &str, hash: &str, backend: &str, bare: bool) -> Result<PathBuf> {
    let mut command = git_command(root);
    command.args([
        "init",
        "-q",
        "-b",
        "main",
        &format!("--object-format={hash}"),
    ]);
    command.arg(format!("--ref-format={backend}"));
    if bare {
        command.arg("--bare");
    }
    let output = command.arg(name).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    git(&root.join(name), &["config", "maintenance.auto", "false"])?;
    git(&root.join(name), &["config", "gc.auto", "0"])?;
    Ok(root.join(name))
}

fn commit_at(repo: &Path, file: &str, body: &str, time: u64) -> Result<String> {
    fs::write(repo.join(file), body)?;
    git(repo, &["add", file])?;
    let date = format!("{time} +0000");
    let output = git_command(repo)
        .args(["commit", "-q", "-m", body])
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(stdout(git(repo, &["rev-parse", "HEAD"])?)?
        .trim()
        .to_owned())
}

fn null(hash: &str) -> String {
    "0".repeat(if hash == "sha1" { 40 } else { 64 })
}

fn refs(repo: &Path) -> Result<String> {
    stdout(git(
        repo,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    )?)
}

fn objects_path(repo: &Path) -> Result<String> {
    let git_dir = stdout(git(repo, &["rev-parse", "--absolute-git-dir"])?)?;
    Ok(Path::new(git_dir.trim())
        .join("objects")
        .canonicalize()?
        .to_str()
        .ok_or("non-UTF-8 fixture path")?
        .to_owned())
}

fn count_objects(repo: &Path) -> Result<BTreeMap<String, String>> {
    Ok(stdout(git(repo, &["count-objects", "-v"])?)?
        .lines()
        .filter_map(|line| line.split_once(": "))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect())
}

fn local_objects(repo: &Path) -> Result<u64> {
    let counts = count_objects(repo)?;
    Ok(counts["count"].parse::<u64>()? + counts["in-pack"].parse::<u64>()?)
}

fn remove_locks(dir: &Path) -> Result {
    // Operator recovery after an abort: the crashed writer is known to be gone.
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            remove_locks(&path)?;
        } else if path.extension().is_some_and(|ext| ext == "lock") {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn quarantines(dir: &Path) -> Result<usize> {
    Ok(fs::read_dir(dir.join("objects"))?
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rgit-quarantine-")
        })
        .count())
}

/// Each store in a chain of eight holds one commit; only the last holds the
/// probe blob. Exercise nesting, cycles, comments, quoting and relative paths
/// against C Git's observable object lookup.
#[test]
fn alternates_chain_nesting_cycles_and_syntax_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let stores: Vec<_> = (0..8)
            .map(|index| init(root, &format!("r{index}"), hash, "files", false))
            .collect::<Result<_>>()?;
        let last = &stores[7];
        commit_at(last, "probe", "probe\n", 1_700_000_000)?;
        let blob = stdout(git(last, &["rev-parse", "HEAD:probe"])?)?
            .trim()
            .to_owned();
        let write_alternates = |store: &Path, body: &[u8]| -> Result {
            fs::write(store.join(".git/objects/info/alternates"), body)?;
            Ok(())
        };
        for pair in stores.windows(2) {
            write_alternates(
                &pair[0],
                format!("{}\n", objects_path(&pair[1])?).as_bytes(),
            )?;
        }
        let agree = |store: &Path, label: &str| -> Result<bool> {
            let expected = git_command(store)
                .args(["cat-file", "-t", &blob])
                .output()?;
            let actual = rgit_command(store)
                .args(["cat-file", "-t", &blob])
                .output()?;
            assert_eq!(
                actual.status.success(),
                expected.status.success(),
                "{hash} {label}: {}",
                String::from_utf8_lossy(&actual.stderr)
            );
            if expected.status.success() {
                assert_eq!(actual.stdout, expected.stdout, "{hash} {label}");
            }
            Ok(expected.status.success())
        };
        // C Git ignores the alternates of stores nested more than five deep.
        let visible: Vec<_> = stores[..7]
            .iter()
            .enumerate()
            .map(|(index, store)| agree(store, &format!("chain r{index}")))
            .collect::<Result<_>>()?;
        assert_eq!(visible, [false, true, true, true, true, true, true]);

        // A cycle back to the first store is ignored, not followed forever.
        write_alternates(last, format!("{}\n", objects_path(&stores[0])?).as_bytes())?;
        for (index, store) in stores.iter().enumerate() {
            agree(store, &format!("cycle r{index}"))?;
        }
        fs::remove_file(last.join(".git/objects/info/alternates"))?;

        // Comments, blank lines, missing stores, relative and quoted paths.
        let probe = &stores[0];
        for (label, body) in [
            (
                "comment-and-relative",
                b"# borrowed objects\n\n../../../r7/.git/objects\n".to_vec(),
            ),
            (
                "missing-then-present",
                format!("/nonexistent/objects\n{}\n", objects_path(last)?).into_bytes(),
            ),
            (
                "quoted-octal",
                format!(
                    "\"{}\"\n",
                    objects_path(last)?.replace("/r7/.git", "/r\\067/.git")
                )
                .into_bytes(),
            ),
            (
                "trailing-slash-no-newline",
                format!("{}/", objects_path(last)?).into_bytes(),
            ),
            (
                "commented-out",
                format!("#{}\n", objects_path(last)?).into_bytes(),
            ),
            (
                "leading-space-is-path",
                format!("  {}\n", objects_path(last)?).into_bytes(),
            ),
        ] {
            write_alternates(probe, &body)?;
            agree(probe, label)?;
        }

        // Abbreviated IDs, history and fsck see borrowed objects.
        write_alternates(probe, format!("{}\n", objects_path(last)?).as_bytes())?;
        let short = &blob[..12];
        assert_eq!(
            stdout(run(probe, &["rev-parse", short])?)?,
            stdout(git(probe, &["rev-parse", short])?)?
        );
        let tip = stdout(git(last, &["rev-parse", "HEAD"])?)?;
        git(probe, &["update-ref", "refs/heads/borrowed", tip.trim()])?;
        assert_eq!(
            stdout(run(probe, &["log", "--format=%H %s", "borrowed"])?)?,
            stdout(git(probe, &["log", "--format=%H %s", "borrowed"])?)?
        );
        run(probe, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// The total number of reachable alternate stores is bounded and refused
/// explicitly instead of being opened without limit.
#[test]
fn alternates_fanout_is_bounded() -> Result {
    let temp = tempfile::tempdir()?;
    let repo = init(temp.path(), "repo", "sha1", "files", false)?;
    commit_at(&repo, "file", "body\n", 1_700_000_000)?;
    let mut listing = String::new();
    for index in 0..300 {
        let store = temp.path().join(format!("store-{index}"));
        fs::create_dir(&store)?;
        listing.push_str(store.to_str().ok_or("path")?);
        listing.push('\n');
    }
    fs::write(repo.join(".git/objects/info/alternates"), &listing)?;
    let output = rgit_command(&repo).args(["log", "--oneline"]).output()?;
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("object alternates"));
    // Within the bound the same layout reads normally.
    let bounded: String = listing
        .lines()
        .take(200)
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(repo.join(".git/objects/info/alternates"), bounded)?;
    run(&repo, &["log", "--oneline"])?;
    Ok(())
}

#[test]
fn clone_reference_borrows_objects_and_dissociate_copies_them() -> Result {
    for (hash, backend) in CASES {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let source = init(root, "source", hash, backend, false)?;
        for (index, time) in [1_700_000_000u64, 1_700_000_100, 1_700_000_200]
            .into_iter()
            .enumerate()
        {
            commit_at(
                &source,
                &format!("f{index}"),
                &format!("body {index}\n"),
                time,
            )?;
        }
        git(root, &["clone", "-q", "--bare", "source", "reference.git"])?;
        commit_at(&source, "f3", "after reference\n", 1_700_000_300)?;
        let reference = root.join("reference.git");
        let reference_objects = objects_path(&reference)?;

        let borrowed = root.join("borrowed");
        run(
            root,
            &[
                "clone",
                "--ref-format",
                backend,
                "--reference",
                "reference.git",
                "source",
                "borrowed",
            ],
        )?;
        assert_eq!(
            fs::read_to_string(borrowed.join(".git/objects/info/alternates"))?,
            format!("{reference_objects}\n"),
            "{hash}/{backend}"
        );
        let oracle = root.join("oracle");
        git(
            root,
            &[
                "clone",
                "-q",
                "--no-local",
                "--reference",
                "reference.git",
                "source",
                "oracle",
            ],
        )?;
        // Only the commit missing from the reference and its tree and blob
        // are stored locally, as with C Git's negotiated transfer.
        assert_eq!(local_objects(&borrowed)?, 3, "{hash}/{backend}");
        assert!(local_objects(&oracle)? < 12, "{hash}/{backend} oracle");
        for args in [
            ["rev-list", "--objects", "--all"].as_slice(),
            &["log", "--format=%H %s"],
        ] {
            assert_eq!(
                stdout(run(&borrowed, args)?)?,
                stdout(git(&oracle, args)?)?,
                "{hash}/{backend} {args:?}"
            );
        }
        git(&borrowed, &["fsck", "--strict"])?;

        // Over the wire the reference tips are offered as haves, so C Git's
        // upload-pack also omits what the reference already holds.
        let shim = ssh_shim(root)?;
        let wire = rgit_command(root)
            .args([
                "clone",
                "--ref-format",
                backend,
                "--reference",
                "reference.git",
            ])
            .arg(format!("ssh://localhost{}", source.display()))
            .arg("wire")
            .env("RGIT_SSH", &shim)
            .env("SHIM_SERVER", "git")
            .output()?;
        assert!(wire.status.success(), "{hash}/{backend}: {wire:?}");
        let wire = root.join("wire");
        assert!(local_objects(&wire)? < 12, "{hash}/{backend} wire");
        git(&wire, &["fsck", "--strict"])?;
        assert_eq!(
            stdout(run(&borrowed, &["status", "--porcelain"])?)?,
            "",
            "{hash}/{backend}"
        );

        let dissociated = root.join("dissociated");
        run(
            root,
            &[
                "clone",
                "--ref-format",
                backend,
                "--reference",
                "reference.git",
                "--dissociate",
                "source",
                "dissociated",
            ],
        )?;
        assert!(!dissociated.join(".git/objects/info/alternates").exists());
        let self_contained = local_objects(&dissociated)?;
        assert_eq!(self_contained, 12, "{hash}/{backend}");

        // --reference-if-able skips an unusable repository; --reference
        // refuses it before publishing anything.
        run(
            root,
            &[
                "clone",
                "--reference-if-able",
                "missing.git",
                "source",
                "if-able",
            ],
        )?;
        assert!(!root.join("if-able/.git/objects/info/alternates").exists());
        let refused = rgit_command(root)
            .args(["clone", "--reference", "missing.git", "source", "refused"])
            .output()?;
        assert_eq!(refused.status.code(), Some(128), "{refused:?}");
        assert!(String::from_utf8_lossy(&refused.stderr).contains("missing.git"));
        assert!(!root.join("refused").exists());
        assert!(!fs::read_dir(root)?.flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rgit-clone-")
        }));

        // A reference of a different object format is refused.
        let other_hash = if hash == "sha1" { "sha256" } else { "sha1" };
        init(root, "foreign", other_hash, "files", true)?;
        let mismatch = rgit_command(root)
            .args(["clone", "--reference", "foreign", "source", "mismatch"])
            .output()?;
        assert!(!mismatch.status.success());
        assert!(!root.join("mismatch").exists());

        // The dissociated clone keeps working without its reference.
        fs::remove_dir_all(&reference)?;
        git(&dissociated, &["fsck", "--strict"])?;
        run(&dissociated, &["log", "--oneline"])?;
        let broken = rgit_command(&borrowed)
            .args(["log", "--oneline"])
            .output()?;
        assert!(!broken.status.success(), "{hash}/{backend}");
    }
    Ok(())
}

/// Interrupting `--dissociate` before the alternates file is removed leaves
/// only the private clone directory; the destination never appears.
#[test]
fn dissociate_failpoints_keep_the_destination_private() -> Result {
    for (hash, backend) in [("sha1", "reftable"), ("sha256", "files")] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let source = init(root, "source", hash, backend, false)?;
        commit_at(&source, "file", "one\n", 1_700_000_000)?;
        git(root, &["clone", "-q", "--bare", "source", "reference.git"])?;
        for (point, action) in [
            ("transport.clone-dissociate-before-unlink", "error"),
            ("transport.clone-dissociate-before-unlink", "abort"),
            ("transport.clone-before-publish", "abort"),
        ] {
            let output = rgit_command(root)
                .args([
                    "clone",
                    "--reference",
                    "reference.git",
                    "--dissociate",
                    "source",
                    "target",
                ])
                .env("RGIT_FAILPOINT", format!("{point}:{action}"))
                .output()?;
            assert!(!output.status.success(), "{point}:{action}");
            assert!(!root.join("target").exists(), "{point}:{action}");
        }
        run(
            root,
            &[
                "clone",
                "--reference",
                "reference.git",
                "--dissociate",
                "source",
                "target",
            ],
        )?;
        fs::remove_dir_all(root.join("reference.git"))?;
        git(&root.join("target"), &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn repack_local_flag_and_gc_match_git_with_alternates() -> Result {
    for (hash, backend) in CASES {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let source = init(root, "source", hash, backend, false)?;
        for index in 0..3u64 {
            commit_at(
                &source,
                &format!("f{index}"),
                &format!("{index}\n"),
                1_700_000_000 + index,
            )?;
        }
        git(root, &["clone", "-q", "--bare", "source", "reference.git"])?;
        commit_at(&source, "f3", "3\n", 1_700_000_010)?;
        run(
            root,
            &["clone", "--reference", "reference.git", "source", "seed"],
        )?;
        let seed = root.join("seed");
        let copy = |name: &str| -> Result<PathBuf> {
            let status = Command::new("cp")
                .arg("-R")
                .arg(&seed)
                .arg(root.join(name))
                .status()?;
            assert!(status.success());
            Ok(root.join(name))
        };
        for (flags, label) in [
            (&["-a", "-d", "-l"][..], "local"),
            (&["-a", "-d"][..], "all"),
        ] {
            let ours = copy(&format!("rgit-{label}"))?;
            let theirs = copy(&format!("git-{label}"))?;
            run(&ours, &[&["repack"][..], flags].concat())?;
            git(&theirs, &[&["repack", "-q"][..], flags].concat())?;
            assert_eq!(
                local_objects(&ours)?,
                local_objects(&theirs)?,
                "{hash}/{backend} {label}"
            );
            git(&ours, &["fsck", "--strict"])?;
            let alternates = ours.join(".git/objects/info/alternates");
            let saved = fs::read(&alternates)?;
            fs::remove_file(&alternates)?;
            let standalone = git_command(&ours)
                .args(["fsck", "--connectivity-only"])
                .output()?;
            assert_eq!(
                standalone.status.success(),
                label == "all",
                "{hash}/{backend} {label}"
            );
            fs::write(&alternates, saved)?;
        }
        // gc keeps borrowed objects external, like C Git's `repack -l`.
        let ours = copy("rgit-gc")?;
        run(&ours, &["gc", "--quiet"])?;
        assert_eq!(local_objects(&ours)?, 3, "{hash}/{backend} gc");
        git(&ours, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// A shim standing in for ssh: run the requested service with C Git or rgit.
fn ssh_shim(root: &Path) -> Result<PathBuf> {
    let path = root.join("ssh");
    fs::write(
        &path,
        r#"#!/bin/sh
for last do :; done
case "$last" in
    'git-upload-pack '*|'git-receive-pack '*)
        service=${last%% *}
        suffix=${last#* }
        eval "set -- $suffix"
        if [ "$SHIM_SERVER" = git ]; then
            exec git "${service#git-}" "$@"
        fi
        exec "$SHIM_SERVER" "${service#git-}" "$@";;
    *) exit 97;;
esac
"#,
    )?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    Ok(path)
}

struct AtomicFixture {
    _temp: tempfile::TempDir,
    client: PathBuf,
    server: PathBuf,
    url: String,
    shim: PathBuf,
    chain: Vec<String>,
}

impl AtomicFixture {
    fn new(hash: &str, backend: &str, wire: Option<&str>) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().to_path_buf();
        let client = init(&root, "client", hash, "files", false)?;
        let chain = (0..4u64)
            .map(|index| {
                commit_at(
                    &client,
                    &format!("f{index}"),
                    &format!("step {index}\n"),
                    1_700_000_000 + index,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let server = init(&root, "server", hash, backend, true)?;
        let shim = ssh_shim(&root)?;
        let url = match wire {
            Some(_) => format!("ssh://localhost{}", server.display()),
            None => server.to_str().ok_or("path")?.to_owned(),
        };
        Ok(Self {
            _temp: temp,
            client,
            server,
            url,
            shim,
            chain,
        })
    }

    fn push(&self, wire: Option<&str>, extra: &[&str], specs: &[String]) -> Command {
        let mut command = rgit_command(&self.client);
        command.arg("push").args(extra).arg(&self.url).args(specs);
        if let Some(server) = wire {
            command
                .env("RGIT_SSH", &self.shim)
                .env("SHIM_SERVER", server);
        }
        command
    }
}

#[test]
fn push_atomic_is_all_or_nothing_against_every_receiver() -> Result {
    for (hash, backend) in CASES {
        for wire in [None, Some("git"), Some(RGIT)] {
            let label = format!("{hash}/{backend}/{}", wire.unwrap_or("local"));
            let fixture = AtomicFixture::new(hash, backend, wire)?;
            let chain = &fixture.chain;
            let spec = |commit: &str, name: &str| format!("{commit}:refs/heads/{name}");
            let push = |extra: &[&str], specs: &[String]| fixture.push(wire, extra, specs).output();
            let seeded = push(
                &["--atomic"],
                &[spec(&chain[2], "main"), spec(&chain[1], "topic")],
            )?;
            assert!(seeded.status.success(), "{label}: {seeded:?}");
            let before = refs(&fixture.server)?;
            assert!(before.contains(&chain[2]) && before.contains(&chain[1]));

            // A rewind of main is rejected locally; the fast-forward of topic
            // must then be withheld and nothing is sent.
            let rejected = push(
                &["--atomic"],
                &[spec(&chain[0], "main"), spec(&chain[3], "topic")],
            )?;
            assert_eq!(rejected.status.code(), Some(1), "{label}: {rejected:?}");
            let report = String::from_utf8_lossy(&rejected.stdout);
            assert!(
                report.contains("rejected refs/heads/main: non-fast-forward")
                    && report.contains("rejected refs/heads/topic: atomic push failed"),
                "{label}: {report}"
            );
            assert_eq!(refs(&fixture.server)?, before, "{label}");

            // Without --atomic the same push updates only topic.
            let partial = push(&[], &[spec(&chain[0], "main"), spec(&chain[3], "topic")])?;
            assert_eq!(partial.status.code(), Some(1), "{label}");
            assert_eq!(
                stdout(git(&fixture.server, &["rev-parse", "refs/heads/topic"])?)?.trim(),
                chain[3],
                "{label}"
            );

            // Out-of-order names and a new ref publish together.
            let accepted = push(
                &["--atomic", "--force"],
                &[
                    spec(&chain[0], "zeta"),
                    spec(&chain[1], "main"),
                    spec(&chain[2], "alpha"),
                ],
            )?;
            assert!(accepted.status.success(), "{label}: {accepted:?}");
            for (name, commit) in [("zeta", 0), ("main", 1), ("alpha", 2)] {
                assert_eq!(
                    stdout(git(
                        &fixture.server,
                        &["rev-parse", &format!("refs/heads/{name}")]
                    )?)?
                    .trim(),
                    chain[commit],
                    "{label} {name}"
                );
            }
            git(&fixture.server, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn push_atomic_requires_the_receiver_capability() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let fixture = AtomicFixture::new(hash, backend, Some("git"))?;
        git(
            &fixture.server,
            &["config", "receive.advertiseAtomic", "false"],
        )?;
        let before = refs(&fixture.server)?;
        let output = fixture
            .push(
                Some("git"),
                &["--atomic"],
                &[format!("{}:refs/heads/main", fixture.chain[0])],
            )
            .output()?;
        assert_eq!(output.status.code(), Some(128), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("does not support --atomic"),
            "{output:?}"
        );
        assert_eq!(refs(&fixture.server)?, before);
        // A plain push still works against the same receiver.
        let plain = fixture
            .push(
                Some("git"),
                &[],
                &[format!("{}:refs/heads/main", fixture.chain[0])],
            )
            .output()?;
        assert!(plain.status.success(), "{plain:?}");
    }
    Ok(())
}

/// Deterministic simulation of atomic multi-ref local pushes with injected
/// handled errors and crashes. The oracle requires each step to leave the
/// receiver wholly old or wholly new, and exactly new when nothing is
/// injected and every ref is a permitted update.
#[test]
fn seeded_atomic_push_simulation_never_publishes_a_partial_batch() -> Result {
    const POINTS: [&str; 5] = [
        "transport.pack-validated",
        "transport.pack-before-index",
        "transport.refs-locked",
        "transport.atomic-packed-prepared",
        "transport.push-before-refs",
    ];
    let names = ["main", "alpha", "beta", "gamma"];
    for (case, (hash, backend)) in CASES.into_iter().enumerate() {
        let fixture = AtomicFixture::new(hash, backend, None)?;
        let chain = &fixture.chain;
        let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ case as u64;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        let mut model: BTreeMap<&str, usize> = BTreeMap::new();
        let mut crashed = 0;
        for step in 0..14 {
            let width = 1 + next(3);
            let mut batch = BTreeMap::new();
            while batch.len() < width {
                batch.insert(names[next(names.len())], next(chain.len()));
            }
            let force = next(4) == 0;
            let injected = (next(3) == 0).then(|| {
                let action = if next(2) == 0 { "error" } else { "abort" };
                format!("{}:{action}", POINTS[next(POINTS.len())])
            });
            let mut ordered: Vec<_> = batch.iter().collect();
            if next(2) == 0 {
                ordered.reverse();
            }
            let specs: Vec<_> = ordered
                .iter()
                .map(|(name, commit)| format!("{}:refs/heads/{name}", chain[**commit]))
                .collect();
            let extra: &[&str] = if force {
                &["--atomic", "--force"]
            } else {
                &["--atomic"]
            };
            let mut command = fixture.push(None, extra, &specs);
            if let Some(point) = &injected {
                command.env("RGIT_FAILPOINT", point);
            }
            let output = command.output()?;
            let permitted = batch
                .iter()
                .all(|(name, &commit)| force || model.get(name).is_none_or(|&old| commit >= old));
            let mut expected_new = model.clone();
            expected_new.extend(batch.iter().map(|(name, commit)| (*name, *commit)));
            let render = |state: &BTreeMap<&str, usize>| {
                state
                    .iter()
                    .map(|(name, commit)| format!("refs/heads/{name} {}\n", chain[*commit]))
                    .collect::<String>()
            };
            if injected
                .as_deref()
                .is_some_and(|point| point.ends_with(":abort"))
            {
                remove_locks(&fixture.server)?;
            }
            let observed = refs(&fixture.server)?;
            let context = format!(
                "{hash}/{backend} step {step} {specs:?} force={force} {injected:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if injected.is_none() {
                assert_eq!(output.status.success(), permitted, "{context}");
                let expected = if permitted { &expected_new } else { &model };
                assert_eq!(observed, render(expected), "{context}");
            } else {
                assert!(
                    observed == render(&model) || (permitted && observed == render(&expected_new)),
                    "{context}: partial or unexpected state\n{observed}"
                );
            }
            if observed == render(&expected_new) {
                model = expected_new;
            }
            // Handled outcomes clean up their private pack staging.
            let residue = quarantines(&fixture.server)?;
            if injected
                .as_deref()
                .is_none_or(|point| point.ends_with(":error"))
            {
                assert!(residue <= crashed, "{context}: quarantine left behind");
            }
            crashed = residue;
        }
        git(&fixture.server, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// Commit history with distinct dates and an exclusion tag.
fn shallow_source(root: &Path, hash: &str, backend: &str) -> Result<PathBuf> {
    let source = init(root, "source", hash, backend, false)?;
    for (index, time) in [
        1_700_000_000u64,
        1_710_000_000,
        1_720_000_000,
        1_730_000_000,
        1_740_000_000,
    ]
    .into_iter()
    .enumerate()
    {
        commit_at(&source, "story", &format!("chapter {index}\n"), time)?;
    }
    git(&source, &["tag", "cut", "HEAD~3"])?;
    git(&source, &["config", "uploadpack.allowFilter", "true"])?;
    Ok(source)
}

#[test]
fn extended_shallow_fetch_matches_git_over_the_wire() -> Result {
    for (hash, backend) in CASES {
        for server in ["git", RGIT] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let source = shallow_source(root, hash, backend)?;
            let shim = ssh_shim(root)?;
            let url = format!("ssh://localhost{}", source.display());
            let label = format!("{hash}/{backend}/{server}");
            let ours = |cwd: &Path, args: &[&str]| -> Result<Output> {
                let output = rgit_command(cwd)
                    .args(args)
                    .env("RGIT_SSH", &shim)
                    .env("SHIM_SERVER", server)
                    .output()?;
                assert!(
                    output.status.success(),
                    "{label} rgit {args:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(output)
            };
            let theirs = |cwd: &Path, args: &[&str]| -> Result<Output> {
                let output = git_command(cwd)
                    .args(["-c", "protocol.version=2"])
                    .args(args)
                    .env("GIT_SSH_COMMAND", &shim)
                    .env("SHIM_SERVER", server)
                    .output()?;
                assert!(
                    output.status.success(),
                    "{label} git {args:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(output)
            };
            let compare = |actual: &Path, oracle: &Path, step: &str| -> Result {
                assert_eq!(
                    fs::read(actual.join(".git/shallow")).ok(),
                    fs::read(oracle.join(".git/shallow")).ok(),
                    "{label} {step}"
                );
                let args = ["rev-list", "refs/remotes/origin/main"];
                assert_eq!(
                    stdout(git(actual, &args)?)?,
                    stdout(git(oracle, &args)?)?,
                    "{label} {step}"
                );
                git(actual, &["fsck", "--strict", "--connectivity-only"])?;
                Ok(())
            };
            for (option, name) in [
                ("--depth=1", "depth"),
                ("--shallow-since=2024-01-01T00:00:00Z", "since"),
                ("--shallow-exclude=cut", "exclude"),
            ] {
                let actual = root.join(format!("rgit-{name}"));
                let oracle = root.join(format!("git-{name}"));
                ours(
                    root,
                    &[
                        "clone",
                        option,
                        "--ref-format",
                        backend,
                        &url,
                        &format!("rgit-{name}"),
                    ],
                )?;
                theirs(root, &["clone", "-q", option, &url, &format!("git-{name}")])?;
                compare(&actual, &oracle, &format!("clone {option}"))?;
            }
            let actual = root.join("rgit-depth");
            let oracle = root.join("git-depth");
            for step in [
                "--deepen=1",
                "--deepen=2",
                "--shallow-since=2023-06-01T00:00:00Z",
                "--shallow-exclude=cut",
            ] {
                ours(&actual, &["fetch", step, "origin"])?;
                theirs(&oracle, &["fetch", "-q", step, "origin"])?;
                compare(&actual, &oracle, step)?;
            }
            ours(&actual, &["fetch", "--unshallow", "origin"])?;
            theirs(&oracle, &["fetch", "-q", "--unshallow", "origin"])?;
            compare(&actual, &oracle, "unshallow")?;
        }
    }
    Ok(())
}

fn pkt(line: &[u8]) -> Vec<u8> {
    let mut out = format!("{:04x}", line.len() + 4).into_bytes();
    out.extend_from_slice(line);
    out
}

fn serve(service: &str, repo: &Path, input: &[u8], v2: bool) -> Result<Output> {
    let mut command = rgit_command(repo);
    command
        .args([service, "--stateless-rpc"])
        .arg(repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if v2 {
        command.env("GIT_PROTOCOL", "version=2");
    }
    let mut child = command.spawn()?;
    // The server may stop reading early; a closed pipe is part of the test.
    let _ = child.stdin.take().ok_or("missing stdin")?.write_all(input);
    Ok(child.wait_with_output()?)
}

/// Malformed framing and hostile atomic command batches end with explicit
/// errors or per-ref rejections, never a panic, partial publication or a
/// leftover quarantine.
#[test]
fn adversarial_service_input_is_refused_without_side_effects() -> Result {
    for (hash, backend) in CASES {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let source = init(root, "source", hash, "files", false)?;
        let a = commit_at(&source, "a", "a\n", 1_700_000_000)?;
        let b = commit_at(&source, "b", "b\n", 1_700_000_100)?;
        let server = init(root, "server", hash, backend, true)?;
        git(
            &source,
            &["push", "-q", server.to_str().ok_or("path")?, "main"],
        )?;
        let c = commit_at(&source, "c", "c\n", 1_700_000_200)?;
        let empty = {
            let mut command = git_command(&source);
            command.args(["pack-objects", "-q", "--stdout"]);
            let output = command.stdin(Stdio::null()).output()?;
            assert!(output.status.success());
            output.stdout
        };
        let pack_c = {
            let mut child = git_command(&source)
                .args(["pack-objects", "-q", "--stdout", "--revs"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            child
                .stdin
                .take()
                .ok_or("stdin")?
                .write_all(format!("{c}\n^{b}\n").as_bytes())?;
            let output = child.wait_with_output()?;
            assert!(output.status.success());
            output.stdout
        };
        let zero = null(hash);
        let format = if hash == "sha1" {
            ""
        } else {
            " object-format=sha256"
        };
        let commands = |lines: &[String], pack: &[u8]| {
            let mut input = Vec::new();
            for (index, line) in lines.iter().enumerate() {
                let mut line = line.clone().into_bytes();
                if index == 0 {
                    line.extend_from_slice(format!("\0report-status atomic{format}").as_bytes());
                }
                line.push(b'\n');
                input.extend(pkt(&line));
            }
            input.extend_from_slice(b"0000");
            input.extend_from_slice(pack);
            input
        };
        let before = refs(&server)?;
        let label = format!("{hash}/{backend}");
        let unchanged = |case: &str, output: &Output| -> Result {
            assert_ne!(
                output.status.code(),
                Some(101),
                "{label} {case}: panic {output:?}"
            );
            assert_eq!(refs(&server)?, before, "{label} {case}");
            assert_eq!(quarantines(&server)?, 0, "{label} {case}");
            assert!(
                !fs::read_dir(&server)?
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().ends_with(".lock")),
                "{label} {case}"
            );
            Ok(())
        };
        let rejected = |case: &str, output: &Output| -> Result {
            unchanged(case, output)?;
            let report = String::from_utf8_lossy(&output.stdout);
            assert!(
                (output.status.success() && report.contains("ng ")) || !output.status.success(),
                "{label} {case}: {report}"
            );
            assert!(!report.contains("ok refs/"), "{label} {case}: {report}");
            Ok(())
        };

        // Framing: truncated length, invalid hex, oversized and reserved lengths.
        for (case, input) in [
            ("truncated", b"0032command=ls-refs\n".to_vec()),
            ("invalid-hex", b"zzzz".to_vec()),
            ("oversized", b"ffff".to_vec()),
            ("reserved", b"0003".to_vec()),
            ("empty", Vec::new()),
        ] {
            for (service, v2) in [
                ("upload-pack", true),
                ("upload-pack", false),
                ("receive-pack", false),
            ] {
                let output = serve(service, &server, &input, v2)?;
                unchanged(&format!("{service} {case}"), &output)?;
                if case != "empty" || service == "receive-pack" {
                    assert!(
                        !output.status.success() || output.stdout.is_empty(),
                        "{label} {service} {case}: {output:?}"
                    );
                }
            }
        }

        // An oversized capability value is refused before any effect.
        let agent = format!("{zero} {a} refs/heads/agent");
        let mut line = agent.into_bytes();
        line.extend_from_slice(b"\0report-status agent=");
        line.extend(std::iter::repeat_n(b'x', 8192));
        line.push(b'\n');
        let mut input = pkt(&line);
        input.extend_from_slice(b"0000");
        input.extend_from_slice(&empty);
        unchanged(
            "oversized capability",
            &serve("receive-pack", &server, &input, false)?,
        )?;

        // Colliding duplicate destinations are a protocol error.
        let duplicate = commands(
            &[
                format!("{zero} {a} refs/heads/dup"),
                format!("{zero} {b} refs/heads/dup"),
            ],
            &empty,
        );
        let output = serve("receive-pack", &server, &duplicate, false)?;
        assert!(!output.status.success(), "{label} duplicate");
        unchanged("duplicate", &output)?;

        // A stale expected value fails the whole atomic batch.
        let stale = commands(
            &[
                format!("{zero} {a} refs/heads/fresh"),
                format!("{a} {b} refs/heads/main"),
            ],
            &empty,
        );
        rejected("stale", &serve("receive-pack", &server, &stale, false)?)?;

        // A directory/file collision inside one atomic batch publishes nothing.
        let collision = commands(
            &[
                format!("{zero} {a} refs/heads/dir"),
                format!("{zero} {a} refs/heads/dir/leaf"),
            ],
            &empty,
        );
        rejected(
            "collision",
            &serve("receive-pack", &server, &collision, false)?,
        )?;

        // A pack truncated mid-stream leaves no quarantine and no refs.
        let truncated = commands(
            &[
                format!("{b} {c} refs/heads/main"),
                format!("{zero} {c} refs/heads/next"),
            ],
            &pack_c[..pack_c.len() / 2],
        );
        let output = serve("receive-pack", &server, &truncated, false)?;
        rejected("truncated pack", &output)?;

        // Crashes mid-quarantine leave the previous refs; stale private
        // files are the only residue and the retried batch succeeds.
        for point in ["transport.pack-validated", "transport.pack-before-index"] {
            let complete = commands(
                &[
                    format!("{b} {c} refs/heads/main"),
                    format!("{zero} {c} refs/heads/next"),
                ],
                &pack_c,
            );
            let mut command = rgit_command(&server);
            command
                .args(["receive-pack", "--stateless-rpc"])
                .arg(&server)
                .env("RGIT_FAILPOINT", format!("{point}:abort"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = command.spawn()?;
            let _ = child.stdin.take().ok_or("stdin")?.write_all(&complete);
            let output = child.wait_with_output()?;
            assert!(!output.status.success(), "{label} {point}");
            assert_eq!(refs(&server)?, before, "{label} {point}");
            git(&server, &["fsck", "--connectivity-only"])?;
        }
        // Operator recovery: the crashed writers are gone, so their locks
        // and private quarantine directories can be removed by hand.
        remove_locks(&server)?;
        for entry in fs::read_dir(server.join("objects"))?.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rgit-quarantine-")
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        // Out-of-order names in one atomic batch both publish.
        let ordered = commands(
            &[
                format!("{zero} {c} refs/heads/zz"),
                format!("{b} {c} refs/heads/main"),
                format!("{zero} {a} refs/heads/aa"),
            ],
            &pack_c,
        );
        let output = serve("receive-pack", &server, &ordered, false)?;
        assert!(output.status.success(), "{label}: {output:?}");
        let report = String::from_utf8_lossy(&output.stdout);
        for name in ["zz", "main", "aa"] {
            assert!(
                report.contains(&format!("ok refs/heads/{name}")),
                "{label}: {report}"
            );
        }
        git(&server, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// Atomic publication replaces `packed-refs` by rename. A reader mapping the
/// old file keeps its bytes (live) and an unmapped reader sees the new file
/// (final-unmap); the mapped file is never rewritten in place.
#[cfg(target_os = "macos")]
#[test]
fn native_apfs_atomic_push_replaces_mapped_packed_refs() -> Result {
    let probe = tempfile::tempdir()?;
    let volume = Command::new("df").arg("-P").arg(probe.path()).output()?;
    let volume = String::from_utf8(volume.stdout)?;
    let device = volume
        .lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().next())
        .ok_or("missing fixture volume")?;
    let disk = Command::new("/usr/sbin/diskutil")
        .args(["info", "-plist", device])
        .output()?;
    if !disk.status.success() || !String::from_utf8(disk.stdout)?.contains("<string>apfs</string>")
    {
        eprintln!("SKIP: atomic push fixture is on a non-APFS volume");
        return Ok(());
    }
    const SCRIPT: &str = r#"
import mmap, pathlib, subprocess, sys
server, phase, rgit, client, url, *specs = sys.argv[1:]
path = pathlib.Path(server, 'packed-refs')
old = path.read_bytes()
with path.open('rb') as file:
    mapped = mmap.mmap(file.fileno(), 0, prot=mmap.PROT_READ)
if phase == 'final-unmap':
    mapped.close()
result = subprocess.run([rgit, '-C', client, 'push', '--atomic', '--force', url, *specs],
                        capture_output=True, timeout=60)
assert result.returncode == 0, result
if not mapped.closed:
    assert mapped[:] == old, 'mapped packed-refs changed in place'
    mapped.close()
new = path.read_bytes()
assert new != old, 'packed-refs was not replaced'
"#;
    for (hash, phase) in [
        ("sha1", "live"),
        ("sha1", "final-unmap"),
        ("sha256", "live"),
        ("sha256", "final-unmap"),
    ] {
        let fixture = AtomicFixture::new(hash, "files", None)?;
        let chain = &fixture.chain;
        let seed = fixture
            .push(
                None,
                &["--atomic"],
                &[
                    format!("{}:refs/heads/main", chain[1]),
                    format!("{}:refs/heads/topic", chain[1]),
                ],
            )
            .output()?;
        assert!(seed.status.success(), "{seed:?}");
        git(&fixture.server, &["pack-refs", "--all"])?;
        let output = Command::new("python3")
            .args(["-c", SCRIPT])
            .arg(&fixture.server)
            .args([phase, RGIT])
            .arg(&fixture.client)
            .arg(&fixture.url)
            .arg(format!("{}:refs/heads/main", chain[3]))
            .arg(format!("{}:refs/heads/topic", chain[0]))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", fixture.client.join("no-global-config"))
            .env_remove("RGIT_FAILPOINT")
            .output()?;
        assert!(output.status.success(), "{hash}/{phase}: {output:?}");
        assert_eq!(
            stdout(git(&fixture.server, &["rev-parse", "main", "topic"])?)?,
            format!("{}\n{}\n", chain[3], chain[0])
        );
        git(&fixture.server, &["fsck", "--strict"])?;
        eprintln!("PASS APFS atomic push {hash}/{phase}");
    }
    Ok(())
}
