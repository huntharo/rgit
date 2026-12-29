//! Independent Git fixtures for graph-backed history and fallback.
use crate::lifecycle_support::sha;
use crate::support::{Result, fixture, git, git_command, rgit, same};
use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
use std::{collections::BTreeMap, fmt::Write as _, fs, io::Write as _, path::Path, process::Stdio};

fn commit(root: &Path, label: &str, day: u8) -> Result {
    let date = format!("2026-01-{day:02}T00:00:00Z");
    let out = git_command(root)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["commit", "--allow-empty", "-qm", label])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(())
}

fn history(hash: &str, split: bool) -> Result<tempfile::TempDir> {
    let dir = fixture(hash)?;
    let root = dir.path();
    git(root, &["config", "gc.auto", "0"])?;
    commit(root, "left", 2)?;
    git(root, &["branch", "left"])?;
    git(root, &["checkout", "-q", "other"])?;
    commit(root, "right", 3)?;
    if split {
        git(
            root,
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
        )?;
    }
    git(root, &["checkout", "-q", "main"])?;
    let out = git_command(root)
        .env("GIT_COMMITTER_DATE", "2026-01-04T00:00:00Z")
        .args(["merge", "-qm", "joined", "other"])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    commit(root, "tip", 5)?;
    git(root, &["repack", "-ad"])?;
    git(root, &["multi-pack-index", "write"])?;
    if split {
        git(
            root,
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
        )?;
        let chain = root.join(".git/objects/info/commit-graphs/commit-graph-chain");
        assert_eq!(fs::read_to_string(chain)?.lines().count(), 2);
    } else {
        git(root, &["commit-graph", "write", "--reachable"])?;
        assert!(root.join(".git/objects/info/commit-graph").is_file());
    }
    git(root, &["commit-graph", "verify"])?;
    Ok(dir)
}

fn parity(root: &Path) -> Result {
    for args in [
        &["HEAD"][..],
        &["--count", "HEAD"],
        &["--first-parent", "HEAD"],
        &["--merges", "HEAD"],
        &["--no-merges", "HEAD"],
        &["--topo-order", "HEAD"],
        &["--date-order", "HEAD"],
        &["--author-date-order", "HEAD"],
        &["--bisect", "HEAD", "^left"],
        &["--boundary", "left..HEAD"],
        &["--objects", "--count", "HEAD"],
        &["--skip=1", "--max-count=2", "HEAD"],
        &["--min-parents=1", "--max-parents=1", "HEAD"],
        &["left..HEAD"],
        &["left...other"],
        &["--left-right", "--count", "left...other"],
        &["--ancestry-path", "left..HEAD"],
        &["--since=2026-01-02T12:00:00Z", "HEAD"],
        &["--until=2026-01-03T12:00:00Z", "HEAD"],
        &["--grep=joined", "HEAD"],
        &["--author=Test", "HEAD"],
        &["--committer=Test", "HEAD"],
        &["HEAD", "--", "file.txt"],
    ] {
        same(root, &[&["rev-list"], args].concat())?;
    }
    Ok(())
}

#[test]
fn single_graph_history_matches_git() -> Result {
    for hash in ["sha1", "sha256"] {
        parity(history(hash, false)?.path())?;
    }
    Ok(())
}

#[test]
fn split_graph_history_matches_git() -> Result {
    for hash in ["sha1", "sha256"] {
        parity(history(hash, true)?.path())?;
    }
    Ok(())
}

#[test]
fn new_commits_cross_into_existing_graph() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash, true)?;
        commit(dir.path(), "above", 6)?;
        commit(dir.path(), "new tip", 7)?;
        parity(dir.path())?;
    }
    Ok(())
}

fn overwrite(path: &Path, bytes: &[u8]) -> Result {
    fs::rename(path, path.with_extension("old"))?;
    fs::write(path, bytes)?;
    fs::remove_file(path.with_extension("old"))?;
    Ok(())
}

#[test]
fn broken_graph_files_fall_back() -> Result {
    for hash in ["sha1", "sha256"] {
        for split in [false, true] {
            let dir = history(hash, split)?;
            let root = dir.path();
            let info = root.join(".git/objects/info");
            let path = if split {
                let chain = fs::read_to_string(info.join("commit-graphs/commit-graph-chain"))?;
                info.join(format!(
                    "commit-graphs/graph-{}.graph",
                    chain.lines().next().ok_or("base")?
                ))
            } else {
                info.join("commit-graph")
            };
            let expected = git(root, &["rev-list", "HEAD"])?.stdout;
            let mut bad = fs::read(&path)?;
            *bad.last_mut().ok_or("empty graph")? ^= 1;
            // An empty file is one more truncation, not an I/O failure.
            for bytes in [bad.as_slice(), &bad[..13], &[]] {
                overwrite(&path, bytes)?;
                let out = rgit(root, &["rev-list", "HEAD"])?;
                assert!(out.status.success(), "{out:?}");
                assert_eq!(out.stdout, expected);
                for args in [
                    &["rev-list", "--count", "HEAD"][..],
                    &["merge-base", "HEAD", "HEAD~1"],
                ] {
                    let theirs = git_command(root).args(args).output()?;
                    let ours = rgit(root, args)?;
                    assert_eq!(
                        ours.status.code(),
                        theirs.status.code(),
                        "{args:?}: {ours:?}"
                    );
                    assert_eq!(ours.stdout, theirs.stdout, "{args:?}");
                }
                // Only a split trailer is part of the chain identity.
                if !split && bytes.len() == bad.len() {
                    same(root, &["log", "--oneline", "-n", "3"])?;
                    continue;
                }
                // Truncation and broken chain links still stop log.
                let out = rgit(root, &["log", "--oneline", "-n", "3"])?;
                assert_eq!(out.status.code(), Some(128), "{out:?}");
                assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{out:?}");
            }
            fs::remove_file(path)?;
            assert_eq!(rgit(root, &["rev-list", "HEAD"])?.stdout, expected);
        }
    }
    Ok(())
}

fn chunk(raw: &[u8], name: &[u8; 4]) -> Result<usize> {
    let entry = raw[8..]
        .as_chunks::<12>()
        .0
        .iter()
        .take(raw[6] as usize)
        .find(|entry| &entry[..4] == name)
        .ok_or("missing graph chunk")?;
    Ok(u64::from_be_bytes(entry[4..].try_into()?) as usize)
}

#[test]
fn verified_but_wrong_tip_parents_are_ignored() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash, false)?;
        let root = dir.path();
        let path = root.join(".git/objects/info/commit-graph");
        let original = fs::read(&path)?;
        let width = if hash == "sha1" { 20 } else { 32 };
        let ids = chunk(&original, b"OIDL")?;
        let data = chunk(&original, b"CDAT")?;
        let row = |name: &str| -> Result<usize> {
            let hex = git(root, &["rev-parse", name])?.stdout;
            let id = rgit_core::ObjectId::from_hex(hex.trim_ascii())?;
            Ok(original[ids..data]
                .chunks_exact(width)
                .position(|bytes| bytes == id.as_slice())
                .ok_or("row")?)
        };
        git(root, &["branch", "joined", "HEAD^"])?;
        git(root, &["tag", "-am", "first parent", "v-left", "left"])?;
        // Swap equal-level parents of the merge. Generations, corrected
        // dates, bounds and the recomputed checksum all remain valid.
        let at = data + row("HEAD^")? * (width + 16) + width;
        for parent in [row("other")? as u32, u32::MAX] {
            let mut bad = original.clone();
            bad[at..at + 4].copy_from_slice(&parent.to_be_bytes());
            bad[at + 4..at + 8].copy_from_slice(&(row("left")? as u32).to_be_bytes());
            let end = bad.len() - width;
            let digest = if width == 20 {
                sha::sha1(&bad[..end]).to_vec()
            } else {
                sha::sha256(&bad[..end]).to_vec()
            };
            bad[end..].copy_from_slice(&digest);
            overwrite(&path, &bad)?;
            let count = rgit(
                root,
                &["rev-list", "--count", "--first-parent", "v-left..joined"],
            )?;
            assert_eq!(count.stdout, b"1\n", "{hash} {count:?}");
            let expected = git(
                root,
                &[
                    "-c",
                    "core.commitGraph=false",
                    "rev-list",
                    "--first-parent",
                    "HEAD^",
                ],
            )?
            .stdout;
            assert_eq!(
                rgit(root, &["rev-list", "--first-parent", "HEAD^"])?.stdout,
                expected
            );
        }
    }
    Ok(())
}

#[test]
fn shallow_and_replaced_history_ignore_graph_edges() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash, false)?;
        let root = dir.path();
        let parent = git(root, &["rev-parse", "HEAD^"])?.stdout;
        fs::write(root.join(".git/shallow"), &parent)?;
        same(root, &["rev-list", "--count", "HEAD"])?;
        fs::remove_file(root.join(".git/shallow"))?;
        git(root, &["replace", "HEAD^", "left"])?;
        same(root, &["rev-list", "HEAD"])?;
        same(root, &["rev-list", "--count", "HEAD"])?;
    }
    Ok(())
}

#[test]
fn graph_cannot_hide_a_missing_parent() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        let id = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        commit(root, "parent", 2)?;
        commit(root, "tip", 3)?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let path = root
            .join(".git/objects")
            .join(&id[..2])
            .join(&id.trim()[2..]);
        fs::remove_file(path)?;
        for args in [
            &["rev-list", "--count", "HEAD"][..],
            &["-c", "core.commitGraph=false", "rev-list", "HEAD"],
        ] {
            let out = rgit(root, args)?;
            assert_eq!(out.status.code(), Some(128), "{out:?}");
            assert!(out.stdout.is_empty());
        }
    }
    Ok(())
}

/// Extend `main` with a linear run of empty commits.
fn grow(root: &Path, from: usize, count: usize) -> Result {
    use std::{io::Write, process::Stdio};
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let mut pipe =
            std::io::BufWriter::new(child.stdin.take().ok_or("missing fast-import stdin")?);
        for i in from..from + count {
            let label = format!("c{i}");
            writeln!(
                pipe,
                "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\ndata {}\n{label}",
                1_767_300_000 + i * 60,
                label.len()
            )?;
            if i == from {
                writeln!(pipe, "from refs/heads/main^0")?;
            }
            writeln!(pipe)?;
        }
        pipe.flush()?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn concurrent_count_verification_gates_the_answer() -> Result {
    // A graph this large is counted while another thread verifies its
    // checksums and generations. The count must wait for that verdict.
    for hash in ["sha1", "sha256"] {
        for split in [false, true] {
            let dir = fixture(hash)?;
            let root = dir.path();
            git(root, &["config", "gc.auto", "0"])?;
            grow(root, 0, 4200)?;
            let info = root.join(".git/objects/info");
            if split {
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--split=no-merge"],
                )?;
            }
            grow(root, 4200, 300)?;
            let path = if split {
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--split=no-merge"],
                )?;
                let chain = fs::read_to_string(info.join("commit-graphs/commit-graph-chain"))?;
                assert_eq!(chain.lines().count(), 2);
                info.join(format!(
                    "commit-graphs/graph-{}.graph",
                    chain.lines().next().ok_or("base")?
                ))
            } else {
                git(root, &["commit-graph", "write", "--reachable"])?;
                info.join("commit-graph")
            };
            git(root, &["commit-graph", "verify"])?;
            let count = ["rev-list", "--count", "HEAD"];
            let expected = git(
                root,
                &[&["-c", "core.commitGraph=false"][..], &count].concat(),
            )?;
            assert_eq!(expected.stdout, b"4501\n");
            same(root, &count)?;

            let original = fs::read(&path)?;
            let width = if hash == "sha1" { 20 } else { 32 };
            let ids = chunk(&original, b"OIDL")?;
            let data = chunk(&original, b"CDAT")?;
            let row = |name: &str| -> Result<usize> {
                let hex = git(root, &["rev-parse", name])?.stdout;
                let id = rgit_core::ObjectId::from_hex(hex.trim_ascii())?;
                Ok(original[ids..data]
                    .chunks_exact(width)
                    .position(|bytes| bytes == id.as_slice())
                    .ok_or("row")?)
            };
            // Point an interior commit of the base layer at the root. An
            // unverified walk would stop 3,499 commits short.
            let at = data + row("HEAD~1000")? * (width + 16) + width;
            let mut bad = original.clone();
            bad[at..at + 4].copy_from_slice(&(row("HEAD~4500")? as u32).to_be_bytes());
            overwrite(&path, &bad)?;
            let out = rgit(root, &count)?;
            assert!(out.status.success(), "{out:?}");
            assert_eq!(out.stdout, expected.stdout, "stale checksum, split={split}");
            if !split {
                // With a matching checksum, only generation validation can
                // reject the edge.
                let end = bad.len() - width;
                let digest = if width == 20 {
                    sha::sha1(&bad[..end]).to_vec()
                } else {
                    sha::sha256(&bad[..end]).to_vec()
                };
                bad[end..].copy_from_slice(&digest);
                overwrite(&path, &bad)?;
                let out = rgit(root, &count)?;
                assert!(out.status.success(), "{out:?}");
                assert_eq!(out.stdout, expected.stdout, "generation mismatch");
            }
            overwrite(&path, &original)?;
            same(root, &count)?;

            // The fixture's root commit is still loose. A valid graph must
            // not count past its missing object.
            let id = String::from_utf8(git(root, &["rev-parse", "HEAD~4500"])?.stdout)?;
            fs::remove_file(
                root.join(".git/objects")
                    .join(&id[..2])
                    .join(&id.trim()[2..]),
            )?;
            let out = rgit(root, &count)?;
            assert_eq!(out.status.code(), Some(128), "{out:?}");
            assert!(out.stdout.is_empty());
        }
    }
    Ok(())
}

const CHANGED_PATHS: &[&str] = &["commit-graph", "write", "--reachable", "--changed-paths"];

struct SplitMix64(u64);

impl SplitMix64 {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((value ^ (value >> 31)) % limit as u64) as usize
    }
}

fn import(root: &Path, stream: &str) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet", "--done"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or("fast-import stdin")?;
    input.write_all(stream.as_bytes())?;
    input.write_all(b"done\n")?;
    drop(input);
    assert!(child.wait()?.success());
    Ok(())
}

/// Generate commits whose first-parent changes cover merges, renames, deep
/// directories, modes, and files and directories trading places.
fn random_history(root: &Path, hash: &str, seed: u64) -> Result {
    const NAMES: &[&str] = &["a", "a.txt", "a-b", "a0", "ab", "b", "\u{e9}"];
    let mut random = SplitMix64(seed);
    let mut stream = String::new();
    for i in 1..=4 {
        writeln!(stream, "blob\nmark :{i}\ndata 1\n{i}")?;
    }
    let link = "1".repeat(if hash == "sha1" { 40 } else { 64 });
    let mut commits = Vec::<BTreeMap<String, (&str, usize)>>::new();
    let count = 20 + random.below(40);
    for i in 0..count {
        let first = (i > 0).then(|| match random.below(4) {
            0 => random.below(i),
            _ => i - 1,
        });
        let mut files = first.map_or_else(BTreeMap::new, |at| commits[at].clone());
        let before = files.clone();
        for _ in 0..random.below(4) {
            let depth = 1 + random.below(6);
            let path = (0..depth)
                .map(|_| NAMES[random.below(NAMES.len())])
                .collect::<Vec<_>>()
                .join("/");
            let under = format!("{path}/");
            match random.below(8) {
                0 => files.retain(|name, _| *name != path && !name.starts_with(&under)),
                1 => {
                    // Rename a whole directory, or the file of that name.
                    let from = files.keys().next().cloned().unwrap_or_default();
                    let from = from.split('/').next().unwrap_or_default().to_owned();
                    let moved = files
                        .iter()
                        .filter(|(name, _)| name.split('/').next() == Some(&from))
                        .map(|(name, file)| (format!("z{i}{}", &name[from.len()..]), *file))
                        .collect::<Vec<_>>();
                    files.retain(|name, _| name.split('/').next() != Some(&from));
                    files.extend(moved);
                }
                2 if i % 5 == 0 => {
                    // Around the limit, below a directory which counts too.
                    for j in 0..509 + random.below(5) {
                        files.insert(format!("wide{i}/f{j:03}"), ("100644", 1));
                    }
                }
                _ => {
                    let parents = path.match_indices('/').map(|(at, _)| &path[..at]);
                    for parent in parents {
                        files.remove(parent);
                    }
                    files.retain(|name, _| !name.starts_with(&under));
                    let mode = ["100644", "100755", "120000", "160000"][random.below(4)];
                    files.insert(path, (mode, 1 + random.below(4)));
                }
            }
        }
        // Commit dates need not follow the history.
        let date = 1_700_000_000 + i * 60 - random.below(3) * 1000;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{}\ncommitter T <t@example.invalid> {date} +0000\ndata 1\nx",
            100 + i
        )?;
        if let Some(first) = first {
            writeln!(stream, "from :{}", 100 + first)?;
            let second = random.below(i);
            if second != first && random.below(4) == 0 {
                writeln!(stream, "merge :{}", 100 + second)?;
            }
        }
        for path in before.keys().filter(|path| !files.contains_key(*path)) {
            writeln!(stream, "D {path}")?;
        }
        for (path, file) in &files {
            if before.get(path) != Some(file) {
                match file.0 {
                    "160000" => writeln!(stream, "M 160000 {link} {path}")?,
                    mode => writeln!(stream, "M {mode} :{} {path}", file.1)?,
                }
            }
        }
        writeln!(stream)?;
        if i == count / 2 {
            writeln!(stream, "reset refs/heads/half\nfrom :{}\n", 100 + i)?;
        }
        commits.push(files);
    }
    import(root, &stream)
}

fn graph_bytes(root: &Path) -> Result<Vec<u8>> {
    Ok(fs::read(root.join(".git/objects/info/commit-graph"))?)
}

/// Let Git write the same graph from nothing, and compare every byte.
fn graph_matches_git(root: &Path, label: &str) -> Result {
    let actual = graph_bytes(root)?;
    git(root, &["commit-graph", "verify"])?;
    let path = root.join(".git/objects/info/commit-graph");
    fs::rename(&path, path.with_extension("rgit"))?;
    git(root, CHANGED_PATHS)?;
    let expected = graph_bytes(root)?;
    let data = expected[8..]
        .as_chunks::<12>()
        .0
        .iter()
        .take(expected[6].into())
        .find(|row| &row[..4] == b"BDAT")
        .ok_or("missing filters")?;
    let data = u64::from_be_bytes(data[4..].try_into()?) as usize;
    if expected[data..data + 4] == 2u32.to_be_bytes() {
        assert!(actual == expected, "{label}: graphs differ");
    } else {
        eprintln!("SKIP {label} filter bytes: Git wrote v1 filters");
        assert!(actual[..data] == expected[..data], "{label}: chunks differ");
    }
    // Git's file is read-only, which Windows does not rename over.
    fs::remove_file(&path)?;
    fs::rename(path.with_extension("rgit"), path)?;
    Ok(())
}

fn graph_repository(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    git(
        dir.path(),
        &["init", "-qb", "main", "--object-format", hash],
    )?;
    git(dir.path(), &["config", "gc.auto", "0"])?;
    git(
        dir.path(),
        &["config", "commitGraph.changedPathsVersion", "2"],
    )?;
    Ok(dir)
}

#[test]
fn written_changed_paths_match_git_over_random_histories() -> Result {
    let runs = std::env::var("RGIT_MBT_RUNS").map_or(Ok(6), |n| n.parse())?;
    for seed in 0..runs {
        for hash in ["sha1", "sha256"] {
            let dir = graph_repository(hash)?;
            let root = dir.path();
            random_history(root, hash, seed)?;
            if seed % 2 == 1 {
                git(root, &["repack", "-adq"])?;
            }
            // Reuse the filters of an older graph, then start again.
            let label = format!("{hash} seed {seed}");
            let tip = git(root, &["rev-parse", "main"])?.stdout;
            let tip = std::str::from_utf8(&tip)?.trim();
            git(root, &["update-ref", "refs/heads/main", "half"])?;
            let out = rgit(root, CHANGED_PATHS)?;
            assert!(out.status.success(), "{label}: {out:?}");
            graph_matches_git(root, &format!("{label} half"))?;
            git(root, &["update-ref", "refs/heads/main", tip])?;
            for reuse in [true, false] {
                if !reuse {
                    fs::remove_file(root.join(".git/objects/info/commit-graph"))?;
                }
                let out = rgit(root, CHANGED_PATHS)?;
                assert!(out.status.success(), "{label}: {out:?}");
                graph_matches_git(root, &format!("{label} reuse {reuse}"))?;
            }
        }
    }
    Ok(())
}

#[test]
fn layered_changed_paths_match_a_single_graph() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = graph_repository(hash)?;
        let root = dir.path();
        random_history(root, hash, 91)?;
        git(root, &["reset", "-q"])?;
        let split = [CHANGED_PATHS, &["--split=no-merge"]].concat();
        let out = rgit(root, &split)?;
        assert!(out.status.success(), "{out:?}");
        for path in ["wide", "new/deep/file", "new/deep/other"] {
            let file = root.join(path);
            fs::create_dir_all(file.parent().ok_or("parent")?)?;
            fs::write(&file, hash)?;
            git(root, &["update-index", "--add", path])?;
            git(root, &["commit", "-qm", path])?;
        }
        let out = rgit(root, &split)?;
        assert!(out.status.success(), "{out:?}");
        let chain = root.join(".git/objects/info/commit-graphs/commit-graph-chain");
        assert_eq!(fs::read_to_string(chain)?.lines().count(), 2);
        git(root, &["commit-graph", "verify"])?;
        for path in ["a", "a.txt", "b", "wide", "new", "new/deep/file", "missing"] {
            let args = ["log", "--format=%H", "main", "--", path];
            let expected = git(
                root,
                &[&["-c", "core.commitGraph=false"], &args[..]].concat(),
            )?;
            assert_eq!(git(root, &args)?.stdout, expected.stdout, "{hash} {path}");
            assert_eq!(rgit(root, &args)?.stdout, expected.stdout, "{hash} {path}");
        }
    }
    Ok(())
}

/// Old trees record group-writable files. Such a row is not itself a change.
#[test]
fn equal_rows_with_other_permission_bits_are_not_changes() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = graph_repository(hash)?;
        let root = dir.path();
        let write = |kind: &str, bytes: &[u8]| -> Result<String> {
            let mut child = git_command(root)
                .args(["hash-object", "-w", "--literally", "-t", kind, "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            child.stdin.take().ok_or("stdin")?.write_all(bytes)?;
            let out = child.wait_with_output()?;
            assert!(out.status.success());
            Ok(String::from_utf8(out.stdout)?.trim().into())
        };
        let raw = |id: &str| -> Result<Vec<u8>> {
            (0..id.len() / 2)
                .map(|i| Ok(u8::from_str_radix(&id[2 * i..2 * i + 2], 16)?))
                .collect()
        };
        let (one, two) = (raw(&write("blob", b"1")?)?, raw(&write("blob", b"2")?)?);
        let mut parent = None::<String>;
        for (mode, other) in [
            ("100644", &one),
            ("100664", &one),
            ("100664", &two),
            ("100644", &one),
        ] {
            let mut tree = format!("{mode} legacy\0").into_bytes();
            tree.extend(&one);
            tree.extend(b"100644 other\0");
            tree.extend(other);
            let tree = write("tree", &tree)?;
            let mut args = vec!["commit-tree", "-m", "x", &tree];
            if let Some(parent) = &parent {
                args.extend(["-p", parent]);
            }
            let out = git(root, &args)?;
            parent = Some(String::from_utf8(out.stdout)?.trim().to_owned());
        }
        let tip = parent.ok_or("no commits")?;
        git(root, &["update-ref", "refs/heads/main", &tip])?;
        let out = rgit(root, CHANGED_PATHS)?;
        assert!(out.status.success(), "{out:?}");
        graph_matches_git(root, hash)?;
    }
    Ok(())
}

/// Directories above a file count toward the limit of 512 paths.
#[test]
fn filters_at_the_path_limit_match_git() -> Result {
    let dir = graph_repository("sha1")?;
    let root = dir.path();
    let mut stream = String::from("blob\nmark :1\ndata 1\n1\n");
    for files in 508..=512 {
        writeln!(
            stream,
            "commit refs/heads/main\ncommitter T <t@example.invalid> {} +0000\ndata 1\nx",
            1_700_000_000 + files
        )?;
        for i in 0..files {
            writeln!(stream, "M 100644 :1 wide{files}/sub/f{i:03}")?;
        }
        writeln!(stream)?;
    }
    import(root, &stream)?;
    let out = rgit(root, CHANGED_PATHS)?;
    assert!(out.status.success(), "{out:?}");
    graph_matches_git(root, "path limit")
}

/// Each version of each directory is read once, whatever the number of commits.
#[test]
fn changed_path_tree_reads_grow_linearly() -> Result {
    let measure = |n: usize| -> Result<usize> {
        let dir = graph_repository("sha1")?;
        let root = dir.path();
        let mut stream = String::from("blob\nmark :1\ndata 1\n1\nblob\nmark :2\ndata 1\n2\n");
        for i in 0..n {
            writeln!(
                stream,
                "commit refs/heads/main\ncommitter T <t@example.invalid> {} +0000\ndata 1\nx",
                1_700_000_000 + i
            )?;
            if i == 0 {
                for j in 0..200 {
                    writeln!(stream, "M 100644 :1 side{j:03}/file")?;
                }
            }
            writeln!(stream, "M 100644 :1 a/b/c/new{i}\n")?;
        }
        import(root, &stream)?;
        git(root, &["repack", "-adq"])?;
        reset_hotpath_counters();
        let out = rgit(root, CHANGED_PATHS)?;
        assert!(out.status.success(), "{out:?}");
        let work = hotpath_counters();
        assert_eq!(work.bloom_diffs, n);
        graph_matches_git(root, &format!("{n} commits"))?;
        Ok(work.pack_record_reads)
    };
    for n in [50, 100, 200, 400] {
        // Each commit adds itself and four trees. Allow a few further bases.
        let records = measure(n)?;
        assert!(
            (5 * n..=6 * n).contains(&records),
            "{n} commits read {records} pack records"
        );
    }
    Ok(())
}

/// Damaged filters must not survive into a new graph.
#[test]
fn damaged_prior_filters_are_not_reused() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = graph_repository(hash)?;
        let root = dir.path();
        random_history(root, hash, 3)?;
        let out = rgit(root, CHANGED_PATHS)?;
        assert!(out.status.success(), "{out:?}");
        let path = root.join(".git/objects/info/commit-graph");
        let good = graph_bytes(root)?;
        let mut random = SplitMix64(5);
        for _ in 0..24 {
            let mut bad = good.clone();
            match random.below(4) {
                0 => bad.truncate(random.below(good.len())),
                _ => {
                    let at = random.below(good.len());
                    bad[at] ^= 1 << random.below(8);
                }
            }
            overwrite(&path, &bad)?;
            let out = rgit(root, CHANGED_PATHS)?;
            // Refusing leaves the damage for an operator to see.
            if out.status.success() {
                assert!(graph_bytes(root)? == good, "{hash}: damage was kept");
            } else {
                assert_eq!(out.status.code(), Some(128), "{out:?}");
                assert!(graph_bytes(root)? == bad, "{hash}: refusal wrote");
            }
        }
    }
    Ok(())
}

#[test]
fn interrupted_changed_path_writes_leave_a_valid_graph() -> Result {
    use crate::lifecycle_support::crash::{expect_abort, with_failpoint};
    let single = CHANGED_PATHS.to_vec();
    let split = [CHANGED_PATHS, &["--split"]].concat();
    let mut fired = false;
    for hash in ["sha1", "sha256"] {
        for (point, args) in [
            ("maintenance.graph-before-publish", &single),
            ("maintenance.graph-before-expire", &single),
            ("maintenance.graph-before-publish", &split),
            ("maintenance.graph-before-chain", &split),
            ("maintenance.graph-before-expire", &split),
        ] {
            let dir = graph_repository(hash)?;
            let root = dir.path();
            random_history(root, hash, 17)?;
            let tip = git(root, &["rev-parse", "main"])?.stdout;
            let tip = std::str::from_utf8(&tip)?.trim();
            git(root, &["update-ref", "refs/heads/main", "half"])?;
            // A single graph then has this chain to expire.
            assert!(rgit(root, &split)?.status.success());
            git(root, &["update-ref", "refs/heads/main", tip])?;
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
            command.arg("-C").arg(root).args(args);
            with_failpoint(&mut command, &format!("{point}:abort"));
            let out = command.output()?;
            if out.status.success() && !fired {
                eprintln!("SKIP: build without active failpoints");
                return Ok(());
            }
            expect_abort(&out, point)?;
            fired = true;
            // A fresh reader observes the old graph or the new one.
            git(root, &["commit-graph", "verify"])?;
            for path in ["a", "b", "missing"] {
                let log = ["log", "--format=%H", "main", "--", path];
                let expected = git(
                    root,
                    &[&["-c", "core.commitGraph=false"], &log[..]].concat(),
                )?;
                assert_eq!(rgit(root, &log)?.stdout, expected.stdout);
                assert_eq!(git(root, &log)?.stdout, expected.stdout);
            }
            let info = root.join(".git/objects/info");
            for parent in [info.clone(), info.join("commit-graphs")] {
                for entry in fs::read_dir(parent).into_iter().flatten() {
                    let path = entry?.path();
                    if path.extension().is_some_and(|ext| ext == "lock") {
                        fs::remove_file(path)?;
                    }
                }
            }
            let out = rgit(root, args)?;
            assert!(out.status.success(), "{hash} {point}: {out:?}");
            git(root, &["commit-graph", "verify"])?;
        }
    }
    Ok(())
}

#[test]
fn final_painted_base_must_match_object_parents() -> Result {
    use crate::w50_read_hotspot_audit::{import, init};
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let mut stream = Vec::new();
        for (i, (name, parents)) in [
            ("o", &[][..]),
            ("t", &[1]),
            ("b", &[2]),
            ("m", &[3]),
            ("x", &[]),
            ("left", &[3, 4, 5]),
            ("right", &[3, 4]),
        ]
        .into_iter()
        .enumerate()
        {
            writeln!(
                stream,
                "commit refs/heads/{name}\nmark :{}\ncommitter A <a@a> {} +0000\ndata 1\nx",
                i + 1,
                1700000000 + i
            )?;
            for (j, parent) in parents.iter().enumerate() {
                writeln!(
                    stream,
                    "{} :{parent}",
                    if j == 0 { "from" } else { "merge" }
                )?;
            }
            writeln!(stream)?;
        }
        import(root, &stream)?;
        git(root, &["config", "commitGraph.generationVersion", "1"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let path = root.join(".git/objects/info/commit-graph");
        let mut bytes = fs::read(&path)?;
        let width = if hash == "sha1" { 20 } else { 32 };
        let ids = chunk(&bytes, b"OIDL")?;
        let data = chunk(&bytes, b"CDAT")?;
        let row = |name: &str| -> Result<usize> {
            let hex = git(root, &["rev-parse", name])?.stdout;
            let id = rgit_core::ObjectId::from_hex(hex.trim_ascii())?;
            bytes[ids..data]
                .chunks_exact(width)
                .position(|b| b == id.as_slice())
                .ok_or_else(|| "missing graph row".into())
        };
        let root_pos = row("o")? as u32;
        let offset = |n| data + n * (width + 16) + width;
        let m = offset(row("m")?);
        let left = offset(row("left")?);
        let right = offset(row("right")?);
        // M actually descends from B. Make it appear to be a sibling of T,
        // with internally consistent v1 generations and a correct trailer.
        bytes[m..m + 4].copy_from_slice(&root_pos.to_be_bytes());
        for (at, level) in [(m, 2_u32), (left, 4), (right, 4)] {
            bytes[at + 8..at + 12].copy_from_slice(&(level << 2).to_be_bytes());
        }
        let end = bytes.len() - width;
        let digest = if width == 20 {
            sha::sha1(&bytes[..end]).to_vec()
        } else {
            sha::sha256(&bytes[..end]).to_vec()
        };
        bytes[end..].copy_from_slice(&digest);
        overwrite(&path, &bytes)?;
        let expected = git(
            root,
            &[
                "-c",
                "core.commitGraph=false",
                "merge-base",
                "--all",
                "left",
                "right",
            ],
        )?;
        assert_eq!(expected.stdout, git(root, &["rev-parse", "m"])?.stdout);
        let got = rgit(root, &["merge-base", "--all", "left", "right"])?;
        assert_eq!(got.stdout, expected.stdout, "{got:?}");
    }
    Ok(())
}
