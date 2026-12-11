//! Seeded models for Wave 5-C and Wave 6 reference workflows.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;
use crate::wave6_support;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use support::{Result, git};
use wave6_support::{Driver, init, run, success};

struct SplitMix64(u64);

impl SplitMix64 {
    fn choose(&mut self, count: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((value ^ (value >> 31)) % count as u64) as usize
    }
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim_end()
        .to_owned())
}

fn closure(parents: &[Vec<usize>], node: usize) -> BTreeSet<usize> {
    let mut seen = BTreeSet::new();
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        if seen.insert(node) {
            pending.extend(parents[node].iter().copied());
        }
    }
    seen
}

fn bisect_session(root: &Path, base: &str, tree: &str, branching: bool, seed: u64) -> Result {
    let mut random = SplitMix64(seed);
    let mut parents = vec![vec![]];
    let chain = 6 + random.choose(3);
    parents.extend((0..chain).map(|parent| vec![parent]));
    if branching {
        parents[chain - 1] = vec![random.choose(chain - 2)];
        parents[chain].push(chain - 2);
    }
    let mut commits = vec![base.to_owned()];
    for (node, parents) in parents.iter().enumerate().skip(1) {
        let subject = format!("seed {seed:016x} node {node}");
        let mut args = vec!["commit-tree", tree, "-m", &subject];
        for &parent in parents {
            args.extend(["-p", commits[parent].as_str()]);
        }
        commits.push(
            String::from_utf8(git(root, &args)?.stdout)?
                .trim_end()
                .to_owned(),
        );
    }
    git(root, &["reset", "--hard", &commits[chain]])?;
    let trigger = 1 + random.choose(chain - 1);
    let mut good = BTreeSet::from([0]);
    let mut bad = chain;
    let mut skipped = BTreeSet::new();
    let mut output = run(
        Driver::Rgit,
        root,
        &["bisect", "start", &commits[bad], base],
        b"",
    )?;

    for step in 0..=chain {
        let excluded: BTreeSet<_> = good
            .iter()
            .flat_map(|&node| closure(&parents, node))
            .collect();
        let range: BTreeSet<_> = closure(&parents, bad)
            .difference(&excluded)
            .copied()
            .collect();
        // C Git's choice (PWR-553): a merge whose weight halves the range
        // wins, then the oldest halving non-root commit; else the largest
        // min(w, n - w), preferring the older commit on ties.
        let weight = |node: usize| closure(&parents, node).intersection(&range).count();
        let eligible = || range.iter().copied().filter(|node| !skipped.contains(node));
        let halfway = |merges: bool| {
            eligible()
                .filter(|&node| {
                    let inside = parents[node]
                        .iter()
                        .filter(|parent| range.contains(parent))
                        .count();
                    inside > 0
                        && (inside > 1) == merges
                        && (2 * weight(node)).abs_diff(range.len()) <= 1
                })
                .min_by_key(|&node| (weight(node), &commits[node]))
        };
        let candidate = halfway(true).or_else(|| halfway(false)).or_else(|| {
            eligible().min_by_key(|&node| {
                let count = weight(node);
                (
                    std::cmp::Reverse(count.min(range.len() - count)),
                    count,
                    &commits[node],
                )
            })
        });
        let context =
            format!("branching={branching}, seed={seed:#x}, step={step}, output={output:?}");
        let stdout = String::from_utf8(output.stdout.clone())?;
        if range.len() == 1 && candidate == Some(bad) {
            assert!(
                output.status.success()
                    && stdout.starts_with(&format!("{} is the first", commits[bad])),
                "{context}"
            );
            assert_eq!(trigger, bad, "{context}");
            break;
        }
        let Some(candidate) = candidate.filter(|&node| node != bad) else {
            assert_eq!(output.status.code(), Some(2), "{context}");
            let actual: BTreeSet<_> = stdout.lines().skip(1).collect();
            let expected: BTreeSet<_> = range.iter().map(|&node| commits[node].as_str()).collect();
            assert_eq!(actual, expected, "{context}");
            assert!(range.contains(&trigger), "{context}");
            break;
        };
        assert!(output.status.success(), "{context}");
        assert_eq!(rev(root, "HEAD")?, commits[candidate], "{context}");
        let mark = if step == 0 {
            skipped.insert(candidate);
            "skip"
        } else if closure(&parents, candidate).contains(&trigger) {
            bad = candidate;
            "bad"
        } else {
            good.insert(candidate);
            "good"
        };
        output = run(Driver::Rgit, root, &["bisect", mark], b"")?;
        assert!(step < chain, "bisect failed to converge: {context}");
    }
    git(root, &["fsck", "--strict"])?;
    success(Driver::Rgit, root, &["bisect", "reset"], b"")?;
    assert_eq!(rev(root, "HEAD")?, commits[chain]);
    assert_eq!(
        git(root, &["symbolic-ref", "HEAD"])?.stdout,
        b"refs/heads/main\n"
    );
    assert!(
        git(root, &["for-each-ref", "refs/bisect"])?
            .stdout
            .is_empty()
    );
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn seeded_bisect_sessions_match_reachability_on_every_layout() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let repo = tempfile::tempdir()?;
            let root = repo.path();
            if !init(root, hash, backend)? {
                continue;
            }
            let base = rev(root, "HEAD")?;
            let tree = rev(root, "HEAD^{tree}")?;
            for (branching, seed) in [(false, 0x31ae), (true, 0x54ec)] {
                bisect_session(root, &base, &tree, branching, seed)?;
            }
        }
    }
    Ok(())
}

fn check_notes(
    root: &Path,
    model: &BTreeMap<&str, String>,
    driver: Driver,
    namespace: &str,
    context: &str,
) -> Result {
    let output = success(driver, root, &["notes", "--ref", namespace, "list"], b"")?;
    let rows = String::from_utf8(output)?;
    let actual: BTreeMap<_, _> = rows
        .lines()
        .map(|line| {
            line.split_once(' ')
                .map(|(note, target)| (target, note))
                .ok_or("malformed note listing")
        })
        .collect::<std::result::Result<_, _>>()?;
    assert!(
        actual.keys().eq(model.keys()),
        "{context}: {driver:?} {rows}"
    );
    for (&target, text) in model {
        let blob = success(
            Driver::Git,
            root,
            &["hash-object", "--stdin"],
            text.as_bytes(),
        )?;
        assert_eq!(
            actual[target],
            String::from_utf8(blob)?.trim_end(),
            "{context}: {target}"
        );
    }
    Ok(())
}

#[test]
fn seeded_notes_and_ref_batches_match_independent_maps() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let repo = tempfile::tempdir()?;
            let root = repo.path();
            if !init(root, hash, backend)? {
                continue;
            }
            let base = rev(root, "HEAD")?;
            git(root, &["commit", "--allow-empty", "-qm", "second"])?;
            let tip = rev(root, "HEAD")?;
            let targets = [base.as_str(), tip.as_str()];
            let zero = "0".repeat(base.len());
            let mut notes = BTreeMap::<&str, String>::new();
            let mut refs = BTreeMap::<&str, &str>::new();
            let seed = 0x9ea7_d731;
            let mut random = SplitMix64(seed);
            for (step, note_action) in ["add", "append", "add", "remove", "append", "add"]
                .into_iter()
                .enumerate()
            {
                let context = format!("{hash}/{backend}, seed={seed:#x}, step={step}");
                let target = targets[random.choose(targets.len())];
                let message = format!("note {step}");
                let mut args = vec![note_action];
                match note_action {
                    "add" => {
                        notes.insert(target, format!("{message}\n"));
                        args.extend(["-f", "-m", &message]);
                    }
                    "append" => {
                        let value = notes.entry(target).or_default();
                        if !value.is_empty() {
                            value.push('\n');
                        }
                        value.push_str(&format!("{message}\n"));
                        args.extend(["-m", &message]);
                    }
                    "remove" if !notes.contains_key(target) => {
                        args[0] = "add";
                        args.extend(["-m", &message]);
                        notes.insert(target, format!("{message}\n"));
                    }
                    "remove" => {
                        notes.remove(target);
                    }
                    _ => unreachable!(),
                }
                args.push(target);

                let key = ["alpha", "beta", "gamma"][random.choose(3)];
                let old = refs.get(key).copied().unwrap_or(&zero);
                let delete = step == 5;
                let bad_cas = step == 4;
                for (driver, namespace) in [(Driver::Git, "oracle"), (Driver::Rgit, "actual")] {
                    let note_args = [&["notes", "--ref", namespace][..], &args].concat();
                    let note_result = run(driver, root, &note_args, b"")?;
                    assert!(
                        note_result.status.success(),
                        "{context}: {driver:?} {note_result:?}"
                    );
                    if let Some(text) = notes.get(target) {
                        assert_eq!(
                            success(
                                driver,
                                root,
                                &["notes", "--ref", namespace, "show", target],
                                b""
                            )?,
                            text.as_bytes(),
                            "{context}"
                        );
                    }
                    check_notes(root, &notes, driver, namespace, &context)?;
                    let name = format!("refs/heads/{namespace}/{key}");
                    let other = format!("refs/heads/{namespace}/never");
                    let new = if delete { &zero } else { target };
                    let wrong = if old == base { &tip } else { &base };
                    let cas = if bad_cas { wrong } else { old };
                    let prelude = if bad_cas {
                        format!("create {other} {target}\n")
                    } else {
                        format!("verify {other} {zero}\n")
                    };
                    let batch =
                        format!("start\n{prelude}update {name} {new} {cas}\nprepare\ncommit\n");
                    let result = run(driver, root, &["update-ref", "--stdin"], batch.as_bytes())?;
                    assert_eq!(
                        result.status.success(),
                        !bad_cas,
                        "{context} {driver:?} {result:?}"
                    );
                }
                if !bad_cas {
                    if delete {
                        refs.remove(key);
                    } else {
                        refs.insert(key, target);
                    }
                }
                for namespace in ["oracle", "actual"] {
                    let prefix = format!("refs/heads/{namespace}/");
                    let output = git(
                        root,
                        &["for-each-ref", "--format=%(refname) %(objectname)", &prefix],
                    )?
                    .stdout;
                    let expected: String = refs
                        .iter()
                        .map(|(key, id)| format!("{prefix}{key} {id}\n"))
                        .collect();
                    assert_eq!(output, expected.as_bytes(), "{context} {namespace}");
                }
            }
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn seeded_multi_hunk_patch_round_trip_matches_the_model_and_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let repo = tempfile::tempdir()?;
            let root = repo.path();
            if !init(root, hash, backend)? {
                continue;
            }
            let seed = 0x6f4e_12ab;
            let mut random = SplitMix64(seed);
            let mut lines = (0..48)
                .map(|n| format!("line {n:02}\n"))
                .collect::<Vec<_>>();
            let source = lines.concat();
            std::fs::write(root.join("tracked"), &source)?;
            git(root, &["commit", "-qam", "48 lines"])?;
            let base = rev(root, "HEAD")?;
            let base_tree = rev(root, "HEAD^{tree}")?;

            for block in [0, 16, 32] {
                let index = block + random.choose(6);
                lines[index] = format!("replaced {index} seed {seed:#x}\n");
            }
            let target = lines.concat();
            std::fs::write(root.join("tracked"), &target)?;
            git(root, &["commit", "-qam", "three changes"])?;
            let expected_tree = rev(root, "HEAD^{tree}")?;
            let patch = git(root, &["diff", &base, "HEAD"])?.stdout;
            assert_eq!(
                patch
                    .split_inclusive(|&b| b == b'\n')
                    .filter(|row| row.starts_with(b"@@ "))
                    .count(),
                3
            );
            let mail = success(
                Driver::Rgit,
                root,
                &["format-patch", "-n", "1", "--stdout"],
                b"",
            )?;
            git(root, &["reset", "--hard", &base])?;
            let index = std::fs::read(root.join(".git/index"))?;
            success(Driver::Rgit, root, &["apply", "--index", "--check"], &patch)?;
            assert_eq!(std::fs::read(root.join(".git/index"))?, index);
            assert_eq!(std::fs::read(root.join("tracked"))?, source.as_bytes());

            for driver in [Driver::Git, Driver::Rgit] {
                success(driver, root, &["apply", "--index"], &patch)?;
                assert_eq!(
                    String::from_utf8(git(root, &["write-tree"])?.stdout)?.trim_end(),
                    expected_tree,
                    "{hash}/{backend}, {seed:#x}"
                );
                assert_eq!(std::fs::read(root.join("tracked"))?, target.as_bytes());
                success(driver, root, &["apply", "--index", "--reverse"], &patch)?;
                assert_eq!(
                    String::from_utf8(git(root, &["write-tree"])?.stdout)?.trim_end(),
                    base_tree
                );
                assert_eq!(std::fs::read(root.join("tracked"))?, source.as_bytes());
            }
            if backend == "files" {
                for driver in [Driver::Git, Driver::Rgit] {
                    success(driver, root, &["am"], &mail)?;
                    assert_eq!(rev(root, "HEAD^{tree}")?, expected_tree);
                    assert_eq!(rev(root, "HEAD^")?, base);
                    git(root, &["reset", "--hard", &base])?;
                }
            }
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn migration_preserves_raw_reflogs_and_symbolic_targets_across_two_round_trips() -> Result {
    let probe = tempfile::tempdir()?;
    if !init(probe.path(), "sha1", "reftable")? {
        return Ok(());
    }
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files")?;
        git(root, &["commit", "--allow-empty", "-qm", "next"])?;
        git(root, &["tag", "-am", "tag message", "v1"])?;
        git(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        )?;
        let mut random = SplitMix64(0xe990_cad4);
        let mut batch = String::new();
        for n in 0..12 {
            let to = if random.choose(2) == 0 {
                "HEAD"
            } else {
                "HEAD^"
            };
            batch.push_str(&format!("create refs/heads/generated-{n:02} {to}\n"));
        }
        success(
            Driver::Git,
            root,
            &["update-ref", "-m", "seeded fixture", "--stdin"],
            batch.as_bytes(),
        )?;
        git(
            root,
            &[
                "update-ref",
                "--create-reflog",
                "-m",
                "tracking",
                "refs/remotes/origin/main",
                "HEAD",
            ],
        )?;
        git(root, &["pack-refs", "--all"])?;

        for detached in [false, true] {
            if detached {
                git(root, &["switch", "--detach", "-q", "HEAD^"])?;
            }
            let ref_args = ["show-ref", "--head", "--dereference"];
            let log_names = [
                "HEAD",
                "refs/heads/main",
                "refs/heads/generated-04",
                "refs/remotes/origin/main",
            ];
            let refs = git(root, &ref_args)?.stdout;
            let symbolic = git(root, &["symbolic-ref", "refs/remotes/origin/HEAD"])?.stdout;
            let head = std::fs::read(root.join(".git/HEAD"))?;
            let logs = log_names.map(|name| std::fs::read(root.join(".git/logs").join(name)));
            let semantic = log_names.map(|name| {
                git(
                    root,
                    &["reflog", "show", "--format=%H %gD %gN %gE %gs", name],
                )
            });
            for backend in ["reftable", "files"] {
                success(
                    Driver::Rgit,
                    root,
                    &["refs", "migrate", &format!("--ref-format={backend}")],
                    b"",
                )?;
                assert_eq!(
                    git(root, &ref_args)?.stdout,
                    refs,
                    "{hash}/{backend} detached={detached}"
                );
                assert_eq!(
                    git(root, &["symbolic-ref", "refs/remotes/origin/HEAD"])?.stdout,
                    symbolic
                );
                git(root, &["fsck", "--strict"])?;
                for (name, expected) in log_names.iter().zip(&semantic) {
                    let expected = expected.as_ref().map_err(|error| error.to_string())?;
                    assert_eq!(
                        git(
                            root,
                            &["reflog", "show", "--format=%H %gD %gN %gE %gs", name]
                        )?
                        .stdout,
                        expected.stdout
                    );
                }
            }
            assert_eq!(std::fs::read(root.join(".git/HEAD"))?, head);
            for (name, expected) in log_names.iter().zip(logs) {
                assert_eq!(
                    std::fs::read(root.join(".git/logs").join(name))?,
                    expected?,
                    "{hash} {name} detached={detached}"
                );
            }
        }
    }
    Ok(())
}
