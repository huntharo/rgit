//! Independent Git oracles for local transport and offset-delta packs.
#![forbid(unsafe_code)]

#[cfg(debug_assertions)]
#[allow(unused_imports)]
use crate::lifecycle_support;
#[allow(unused_imports)]
use crate::support;
#[allow(unused_imports)]
use crate::wave6_support;

use std::{fs, path::Path, process::Output};

use support::{Result, git, git_command};
use wave6_support::{Driver, run, success};

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }
}

fn file_url(path: &Path) -> Result<String> {
    use std::fmt::Write;
    let path = path
        .to_str()
        .ok_or("fixture path encoding")?
        .replace('\\', "/");
    let mut url = String::from(if path.starts_with('/') {
        "file://"
    } else {
        "file:///"
    });
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.:".contains(&byte) {
            url.push(char::from(byte));
        } else {
            write!(url, "%{byte:02X}")?;
        }
    }
    Ok(url)
}

fn init(path: &Path, hash: &str, backend: &str, bare: bool) -> Result {
    fs::create_dir_all(path)?;
    let mut args = vec![
        "init",
        "-q",
        "-b",
        "main",
        "--object-format",
        hash,
        "--ref-format",
        backend,
    ];
    if bare {
        args.push("--bare");
    }
    git(path, &args)?;
    Ok(())
}

fn git_dir(repo: &Path) -> std::path::PathBuf {
    if repo.join(".git").is_dir() {
        repo.join(".git")
    } else {
        repo.to_path_buf()
    }
}

fn ref_id(repo: &Path, reference: &str) -> Result<Option<String>> {
    let result = git_command(repo)
        .args(["rev-parse", "--verify", "--quiet", reference])
        .output()?;
    match result.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8(result.stdout)?.trim_end().to_owned(),
        )),
        Some(1) => Ok(None),
        _ => Err(format!("{reference}: {result:?}").into()),
    }
}

fn commit(repo: &Path, label: &str) -> Result<String> {
    git(repo, &["commit", "--allow-empty", "-qm", label])?;
    ref_id(repo, "HEAD")?.ok_or_else(|| "fixture commit missing".into())
}

fn shallow(repo: &Path) -> Result<Vec<String>> {
    let file = git_dir(repo).join("shallow");
    if !file.exists() {
        return Ok(Vec::new());
    }
    let mut ids: Vec<_> = fs::read_to_string(file)?
        .lines()
        .map(str::to_owned)
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

fn refs(repo: &Path) -> Result<Vec<u8>> {
    Ok(git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(symref)",
        ],
    )?
    .stdout)
}

fn compare_state(actual: &Path, oracle: &Path, context: &str) -> Result {
    assert_eq!(
        String::from_utf8(refs(actual)?)?,
        String::from_utf8(refs(oracle)?)?,
        "{context} refs"
    );
    assert_eq!(shallow(actual)?, shallow(oracle)?, "{context} shallow");
    assert_eq!(
        ref_id(actual, "HEAD")?,
        ref_id(oracle, "HEAD")?,
        "{context} HEAD"
    );
    for repo in [actual, oracle] {
        git(repo, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn seeded_file_transport_transitions_match_c_git() -> Result {
    let runs = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .map(|value| value.parse())
        .transpose()?
        .unwrap_or(1);
    for (hash, backend) in MATRIX {
        for seed in 0..runs {
            transport_sequence(hash, backend, seed)?;
        }
    }
    Ok(())
}

fn transport_sequence(hash: &str, backend: &str, seed: u64) -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let history = root.join("history");
    init(&history, hash, backend, false)?;
    for step in 0..5 {
        commit(&history, &format!("{seed} base {step}"))?;
    }
    let mut rng = SplitMix64(seed);
    let depth = format!("--depth={}", rng.next() % 3 + 1);
    let repos = [
        (Driver::Rgit, root.join("answer.git"), root.join("actual")),
        (Driver::Git, root.join("oracle.git"), root.join("oracle")),
    ];
    for (driver, remote, local) in &repos {
        init(remote, hash, backend, true)?;
        git(&history, &["push", &file_url(remote)?, "main"])?;
        let name = local
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("fixture directory name")?;
        success(
            *driver,
            root,
            &["clone", &depth, &file_url(remote)?, name],
            b"",
        )?;
        if backend == "reftable" {
            git(local, &["refs", "migrate", "--ref-format=reftable"])?;
        }
    }
    let [(_, actual_remote, actual), (_, oracle_remote, oracle)] = &repos;
    compare_state(
        actual,
        oracle,
        &format!("{hash}/{backend}/{seed} clone {depth}"),
    )?;
    assert_eq!(shallow(actual)?.len(), 1, "fixture starts shallow");

    let mut pruned_topic = 0;
    for step in 0..14 {
        let operation = if step < 7 { step } else { 1 + rng.next() % 6 };
        let topic = if step == 5 {
            1 - pruned_topic
        } else {
            rng.next() % 2
        };
        if step == 4 {
            pruned_topic = topic;
        }
        let branch = format!("topic-{topic}");
        let mapping = format!("HEAD:refs/heads/{branch}");
        let full = format!("refs/heads/{branch}");
        let tag = format!("tag-{step}");
        for (driver, remote, local) in &repos {
            match operation {
                0 => {
                    success(*driver, local, &["fetch", "--unshallow"], b"")?;
                    assert!(shallow(local)?.is_empty());
                    git(
                        local,
                        &[
                            "config",
                            "remote.origin.fetch",
                            "+refs/heads/*:refs/remotes/origin/*",
                        ],
                    )?;
                }
                1 => {
                    commit(local, &format!("seed {seed} step {step}"))?;
                    success(*driver, local, &["push", "origin", "main"], b"")?;
                }
                2 => {
                    let other = format!("HEAD:refs/heads/topic-{}", 1 - topic);
                    success(*driver, local, &["push", "origin", &mapping, &other], b"")?;
                }
                3 => {
                    git(local, &["tag", "-am", &tag, &tag])?;
                    success(*driver, local, &["push", "--tags", "origin"], b"")?;
                }
                4 => {
                    git(remote, &["update-ref", "-d", &full])?;
                    success(*driver, local, &["fetch", "--prune", "--tags"], b"")?;
                }
                5 => {
                    if ref_id(remote, &full)?.is_some() {
                        success(*driver, local, &["push", "--delete", "origin", &full], b"")?;
                    }
                }
                6 => {
                    let advertised = format!("refs/tags/incoming-{step}");
                    git(remote, &["update-ref", &advertised, "HEAD"])?;
                    success(*driver, local, &["fetch", "--tags"], b"")?;
                }
                _ => unreachable!(),
            }
        }
        let context = format!("{hash}/{backend}/{seed}, step {step}, operation {operation}");
        compare_state(actual, oracle, &context)?;
        compare_state(actual_remote, oracle_remote, &context)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum Lease {
    None,
    Tracking,
    NamedTracking,
    Absent,
    Older,
    Newer,
}

fn describe_difference(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn push_lease_matrix_matches_c_git() -> Result {
    for (hash, backend) in MATRIX {
        let temp = tempfile::tempdir()?;
        let mut pairs = Vec::new();
        for (driver, label) in [(Driver::Git, "git"), (Driver::Rgit, "rgit")] {
            let client = temp.path().join(label);
            let remote = temp.path().join(format!("{label}.git"));
            init(&client, hash, backend, false)?;
            init(&remote, hash, backend, true)?;
            let older = commit(&client, "older")?;
            let newer = commit(&client, "newer")?;
            git(&client, &["remote", "add", "origin", &file_url(&remote)?])?;
            git(&client, &["push", "origin", "main"])?;
            pairs.push((driver, client, remote, older, newer));
        }
        for remote_state in [0, 1, 2] {
            for target in [0, 1, 2] {
                for (lease, tracking) in [
                    (Lease::None, 0),
                    (Lease::Tracking, 0),
                    (Lease::Tracking, 1),
                    (Lease::Tracking, 2),
                    (Lease::NamedTracking, 1),
                    (Lease::Absent, 0),
                    (Lease::Older, 0),
                    (Lease::Newer, 0),
                ] {
                    let context = format!(
                        "{hash}/{backend} remote={remote_state} target={target} lease={lease:?} tracking={tracking}"
                    );
                    let mut results = Vec::new();
                    for (driver, local, remote, older, newer) in &pairs {
                        const DEST: &str = "refs/heads/topic";
                        const TRACK: &str = "refs/remotes/origin/topic";
                        let values = ["", older.as_str(), newer.as_str()];
                        for (repo, reference, value) in
                            [(remote, DEST, remote_state), (local, TRACK, tracking)]
                        {
                            if value == 0 {
                                git(repo, &["update-ref", "-d", reference])?;
                            } else {
                                git(repo, &["update-ref", reference, values[value]])?;
                            }
                        }
                        let mut args = vec!["push"];
                        let option = match lease {
                            Lease::None => String::new(),
                            Lease::Tracking => "--force-with-lease".to_owned(),
                            Lease::NamedTracking => format!("--force-with-lease={DEST}"),
                            Lease::Absent => format!("--force-with-lease={DEST}:"),
                            Lease::Older => format!("--force-with-lease={DEST}:{older}"),
                            Lease::Newer => format!("--force-with-lease={DEST}:{newer}"),
                        };
                        if !option.is_empty() {
                            args.push(&option);
                        }
                        let mapping = format!("{}:{DEST}", values[target]);
                        args.extend(["origin", &mapping]);
                        let output = run(*driver, local, &args, b"")?;
                        results.push((output, ref_id(remote, DEST)?, ref_id(local, TRACK)?));
                    }
                    let [
                        (expected, git_ref, git_tracking),
                        (actual, rgit_ref, rgit_tracking),
                    ] = results.as_slice()
                    else {
                        unreachable!()
                    };
                    assert_eq!(
                        actual.status.success(),
                        expected.status.success(),
                        "{context}\nGit: {}\nrgit: {}",
                        describe_difference(expected),
                        describe_difference(actual)
                    );
                    assert_eq!(rgit_ref, git_ref, "{context}");
                    assert_eq!(rgit_tracking, git_tracking, "{context} tracking");
                }
            }
        }
        for (_, local, remote, _, _) in &pairs {
            git(local, &["fsck", "--strict"])?;
            git(remote, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
fn has_object(repo: &Path, id: &str) -> Result<bool> {
    Ok(git_command(repo)
        .args(["cat-file", "-e", id])
        .output()?
        .status
        .success())
}

#[cfg(debug_assertions)]
fn locks(path: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![path.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            } else if entry.path().extension().is_some_and(|ext| ext == "lock") {
                found.push(entry.path());
            }
        }
    }
    found.sort_unstable();
    Ok(found)
}

#[cfg(debug_assertions)]
fn crash(root: &Path, args: &[&str], point: &str) -> Result {
    // Returning an injected error can run destructors, whereas aborting leaves
    // exactly the files visible to an independent observer after interruption.
    use lifecycle_support::crash::{expect_abort, with_failpoint};
    let mut command = wave6_support::command(Driver::Rgit, root);
    command.args(args);
    with_failpoint(&mut command, point);
    expect_abort(&command.output()?, point)
}

#[cfg(debug_assertions)]
#[test]
fn local_transfer_crash_cuts_preserve_refs_and_foreign_locks() -> Result {
    for (hash, backend) in MATRIX {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let source = root.join("source");
        init(&source, hash, backend, false)?;
        commit(&source, "first")?;
        commit(&source, "second")?;
        let url = file_url(&source)?;
        for (step, (point, index_visible, cut_visible)) in [
            ("transport.pack-validated", false, false),
            ("transport.refs-locked", false, false),
            ("transport.pack-before-index", false, false),
            ("transport.shallow-before-publish", false, false),
            ("transport.shallow-after-additions", false, true),
            ("transport.shallow-after-index", true, true),
            ("transport.fetch-before-refs", true, true),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("fetch-{step}");
            let local = root.join(&name);
            success(
                Driver::Rgit,
                root,
                &["clone", "--depth=1", &url, &name],
                b"",
            )?;
            if backend == "reftable" {
                git(&local, &["refs", "migrate", "--ref-format=reftable"])?;
            }
            let old_refs = refs(&local)?;
            let old_cut = shallow(&local)?;
            assert_eq!(old_cut.len(), 1);
            let incoming = commit(&source, &name)?;
            let gitdir = git_dir(&local);
            let relevant = gitdir.join("shallow.lock");
            let foreign = gitdir.join("config.lock");
            fs::write(&relevant, b"shallow held by another writer")?;
            fs::write(&foreign, b"config held by another writer")?;
            let before = run(Driver::Rgit, &local, &["fetch", "--depth=1"], b"")?;
            assert!(!before.status.success());
            assert_eq!(fs::read(&relevant)?, b"shallow held by another writer");
            assert_eq!(refs(&local)?, old_refs);
            assert_eq!(shallow(&local)?, old_cut);
            assert!(!has_object(&local, &incoming)?);
            fs::remove_file(relevant)?;

            crash(&local, &["fetch", "--depth=1"], point)?;
            assert_eq!(refs(&local)?, old_refs, "{hash}/{backend}/{point}");
            assert!(shallow(&local)?.contains(&old_cut[0]));
            assert_eq!(shallow(&local)?.contains(&incoming), cut_visible, "{point}");
            assert_eq!(has_object(&local, &incoming)?, index_visible, "{point}");
            git(&local, &["fsck", "--strict"])?;
            assert_eq!(fs::read(&foreign)?, b"config held by another writer");
            for lock in locks(&gitdir)? {
                if lock != foreign {
                    fs::remove_file(lock)?;
                }
            }
            success(Driver::Rgit, &local, &["fetch", "--depth=1"], b"")?;
            assert_eq!(
                ref_id(&local, "origin/main")?.as_deref(),
                Some(incoming.as_str())
            );
            assert!(shallow(&local)?.contains(&incoming));
            git(&local, &["fsck", "--strict"])?;
            assert_eq!(fs::read(&foreign)?, b"config held by another writer");
        }

        let local = root.join("depth-cut");
        success(
            Driver::Rgit,
            root,
            &["clone", "--depth=1", &url, "depth-cut"],
            b"",
        )?;
        if backend == "reftable" {
            git(&local, &["refs", "migrate", "--ref-format=reftable"])?;
        }
        let old_refs = refs(&local)?;
        let old_cut = shallow(&local)?;
        crash(
            &local,
            &["fetch", "--unshallow"],
            "transport.shallow-before-publish",
        )?;
        assert_eq!(refs(&local)?, old_refs);
        assert_eq!(shallow(&local)?, old_cut);
        git(&local, &["fsck", "--strict"])?;
        for lock in locks(&git_dir(&local))? {
            fs::remove_file(lock)?;
        }
        success(Driver::Rgit, &local, &["fetch", "--unshallow"], b"")?;
        assert!(shallow(&local)?.is_empty());
        git(&local, &["fsck", "--strict"])?;

        for (index, (point, pack_visible)) in [
            ("transport.pack-validated", false),
            ("transport.pack-before-index", false),
            ("transport.push-before-refs", true),
        ]
        .into_iter()
        .enumerate()
        {
            let remote = root.join(format!("push-{index}.git"));
            init(&remote, hash, backend, true)?;
            let url = file_url(&remote)?;
            git(&source, &["push", &url, "main"])?;
            let incoming = commit(&source, point)?;
            let old_refs = refs(&remote)?;
            let foreign = remote.join("config.lock");
            fs::write(&foreign, b"foreign push lock")?;
            crash(&source, &["push", &url, "main"], point)?;
            assert_eq!(refs(&remote)?, old_refs, "{hash}/{backend}/{point}");
            assert_eq!(has_object(&remote, &incoming)?, pack_visible, "{point}");
            git(&remote, &["fsck", "--strict"])?;
            assert_eq!(fs::read(&foreign)?, b"foreign push lock");
            for lock in locks(&remote)? {
                if lock != foreign {
                    fs::remove_file(lock)?;
                }
            }
            success(Driver::Rgit, &source, &["push", &url, "main"], b"")?;
            assert_eq!(ref_id(&remote, "main")?.as_deref(), Some(incoming.as_str()));
            assert_eq!(fs::read(&foreign)?, b"foreign push lock");
            git(&remote, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn offset_delta_packs_pass_c_git_strict_readers_at_each_scale() -> Result {
    for hash in ["sha1", "sha256"] {
        for count in [10u32, 100, 1000] {
            let temp = tempfile::tempdir()?;
            let repo = temp.path().join("sample");
            init(&repo, hash, "files", false)?;
            // This fixture needs a loose inventory for rgit to repack.
            git(&repo, &["config", "maintenance.auto", "false"])?;
            git(&repo, &["config", "gc.auto", "0"])?;
            let mut rng = SplitMix64(913);
            let mut bytes: Vec<_> = (0..512).flat_map(|_| rng.next().to_le_bytes()).collect();
            for version in 0..count {
                bytes[1900..1904].copy_from_slice(&version.to_le_bytes());
                fs::write(repo.join(format!("data-{version:04}")), &bytes)?;
            }
            git(&repo, &["add", "."])?;
            git(&repo, &["commit", "-qm", "pack sample"])?;
            success(Driver::Rgit, &repo, &["repack", "-a", "-d"], b"")?;
            let pack_dir = repo.join(".git/objects/pack");
            let files: Vec<_> = fs::read_dir(&pack_dir)?.collect::<std::io::Result<_>>()?;
            let packs: Vec<_> = files
                .into_iter()
                .map(|file| file.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "pack"))
                .collect();
            assert_eq!(packs.len(), 1);
            let pack = &packs[0];
            let idx = pack.with_extension("idx");
            let verification = git(
                &repo,
                &["verify-pack", "-v", idx.to_str().ok_or("idx filename")?],
            )?;
            let verification = String::from_utf8(verification.stdout)?;
            let deltas = verification
                .lines()
                .filter(|line| {
                    let fields: Vec<_> = line.split_ascii_whitespace().collect();
                    fields.len() == 7 && fields[1] == "blob"
                })
                .count();
            assert!(
                deltas >= count as usize * 9 / 10,
                "{hash}/{count}: {deltas} blob deltas"
            );
            let bytes = fs::metadata(pack)?.len();
            assert!(
                bytes * 4 < u64::from(count) * 4096,
                "{hash}/{count}: {bytes} packed bytes"
            );
            let isolated = temp.path().join("strict.pack");
            fs::copy(pack, &isolated)?;
            git(
                &repo,
                &[
                    "index-pack",
                    "--strict",
                    isolated.to_str().ok_or("pack filename")?,
                ],
            )?;
            git(&repo, &["fsck", "--strict"])?;
            eprintln!("{hash}/{count}: {bytes} packed bytes, {deltas} blob deltas");
        }
    }
    Ok(())
}
