//! Read-only differential tests over skewed histories (PWR-1036).
use super::support::{Result, git, git_command, rgit, same};
use std::{fs, io::Write, path::Path, process::Stdio};

fn history(root: &Path, hash: &str, backend: &str) -> Result<Vec<u64>> {
    git(
        root,
        &[
            "init",
            "-qb",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ],
    )?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or("stdin")?;
    // Independent transitive closure from the generated parent lists.
    // 0..3 diamond, 3/4 criss-cross, 5 disjoint root, 6 octopus.
    let mut edges = vec![
        vec![],
        vec![0],
        vec![0],
        vec![1, 2],
        vec![2, 1],
        vec![],
        vec![3, 4, 5],
    ];
    let mut seed = 1036u32;
    for i in edges.len()..48 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let mut parents = vec![i - 1, seed as usize % i];
        parents.dedup();
        edges.push(parents);
    }
    let mut closure = Vec::new();
    for (i, parents) in edges.iter().enumerate() {
        let time = 1700000000 + i * 17 % 7;
        let author = if i % 3 == 0 {
            "A <a@a>".to_owned()
        } else {
            format!("Author{i} <u{i}@a>")
        };
        let msg = format!(
            "subject {i}\n\nSigned-off-by: A <a@a>\nSigned-off-by: A <a@a>\nSigned-off-by: B <b@b>\n"
        );
        writeln!(
            input,
            "commit refs/heads/b{i:02}\nmark :{}\nauthor {author} {time} +0000\ncommitter C <c@c> {time} +0000\ndata {}\n{msg}",
            i + 1,
            msg.len()
        )?;
        let mut mask = 1u64 << i;
        for (j, &parent) in parents.iter().enumerate() {
            writeln!(
                input,
                "{} :{}",
                if j == 0 { "from" } else { "merge" },
                parent + 1
            )?;
            mask |= closure[parent];
        }
        closure.push(mask);
        writeln!(input)?;
    }
    writeln!(input, "reset refs/heads/main\nfrom :48\n")?;
    drop(input);
    assert!(child.wait()?.success());
    fs::write(root.join(".mailmap"), b"Canonical <new@a> A <a@a>\n")?;
    git(root, &["tag", "-a", "diamond", "-m", "tag", "b03"])?;
    Ok(closure)
}

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git(root, args)?;
    let actual = rgit(root, args)?;
    assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

#[test]
fn skewed_dags_and_ref_atoms() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let closure = history(root, hash, backend)?;
        for indexed in [false, true] {
            if indexed {
                git(root, &["commit-graph", "write", "--reachable"])?;
                git(root, &["pack-refs", "--all"])?;
            }
            let args = [
                "for-each-ref",
                "--format=%(ahead-behind:b03) %(ahead-behind:HEAD)",
                "refs/heads/b*",
            ];
            let actual = rgit(root, &args)?;
            let mut model = String::new();
            for &tip in &closure {
                let pair = |base: u64| {
                    format!(
                        "{} {}",
                        (tip & !base).count_ones(),
                        (base & !tip).count_ones()
                    )
                };
                model += &format!("{} {}\n", pair(closure[3]), pair(closure[47]));
            }
            assert_eq!(String::from_utf8(actual.stdout)?, model, "{hash} {indexed}");
            compare(root, &args)?;
            compare(
                root,
                &[
                    "for-each-ref",
                    "--sort=-ahead-behind:b03",
                    "--count=12",
                    "--format=%(refname:short) %(ahead-behind:b03)",
                ],
            )?;
            compare(
                root,
                &[
                    "for-each-ref",
                    "--format=%(refname) %(ahead-behind:diamond)",
                    "refs/tags",
                    "refs/heads/b05",
                ],
            )?;
            for args in [
                &[
                    "shortlog",
                    "--summary",
                    "--numbered",
                    "--email",
                    "--group=author",
                    "b01..b06",
                ][..],
                &["shortlog", "-sn", "--group=committer", "b03...b04"],
                &[
                    "shortlog",
                    "-sne",
                    "--group=trailer:Signed-off-by",
                    "--group=author",
                    "b05..b06",
                ],
                &["shortlog", "-sne", "--group=trailer:Signed-off-by", "HEAD"],
                &["shortlog", "--max-count=4", "b00..HEAD"],
                &[
                    "shortlog",
                    "-sne",
                    "--max-count=4",
                    "--group=author",
                    "--group=trailer:Signed-off-by",
                    "b00..HEAD",
                ],
                &["shortlog", "-sn", "--max-count=3", "b00..HEAD"],
                &["shortlog", "-sn", "--max-count=2", "HEAD"],
                &["shortlog", "b00..b06"],
            ] {
                same(root, args)?;
            }
        }
        git(root, &["config", "branch.main.remote", "."])?;
        git(root, &["config", "branch.main.merge", "refs/heads/b03"])?;
        git(root, &["config", "push.default", "upstream"])?;
        compare(
            root,
            &[
                "for-each-ref",
                "--format=%(refname) %(upstream:track) %(upstream:trackshort) %(push:track)",
                "refs/heads/main",
            ],
        )?;
        git(
            root,
            &["commit", "--allow-empty", "-qm", "outside the graph"],
        )?;
        compare(
            root,
            &["for-each-ref", "--format=%(refname) %(ahead-behind:HEAD)"],
        )?;
        fs::write(
            root.join(".git/shallow"),
            git(root, &["rev-parse", "b06"])?.stdout,
        )?;
        compare(
            root,
            &["for-each-ref", "--format=%(refname) %(ahead-behind:HEAD)"],
        )?;
        same(root, &["shortlog", "-sne", "b00..HEAD"])?;
    }
    Ok(())
}

#[test]
fn non_commits_are_diagnosed_even_beyond_count() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    history(root, "sha1", "files")?;
    git(root, &["tag", "tree", "HEAD^{tree}"])?;
    git(root, &["tag", "-am", "tree", "tree-tag", "HEAD^{tree}"])?;
    let blob = git(root, &["hash-object", "-w", ".mailmap"])?;
    git(
        root,
        &["tag", "blob", std::str::from_utf8(&blob.stdout)?.trim()],
    )?;
    for count in ["--count=1", "--count=0"] {
        compare(
            root,
            &[
                "for-each-ref",
                count,
                "--format=%(refname) %(ahead-behind:HEAD)",
                "refs/tags",
            ],
        )?;
    }
    Ok(())
}

#[test]
fn damaged_optional_graph_falls_back_to_objects() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    history(root, "sha1", "files")?;
    git(root, &["config", "branch.main.remote", "."])?;
    git(root, &["config", "branch.main.merge", "refs/heads/b03"])?;
    let args = [
        "for-each-ref",
        "--format=%(refname) %(ahead-behind:b03) %(upstream:track)",
        "refs/heads/main",
    ];
    let expected = git(root, &args)?;
    assert!(expected.status.success());
    git(root, &["commit-graph", "write", "--reachable"])?;
    let path = root.join(".git/objects/info/commit-graph");
    let mut bytes = fs::read(&path)?;
    // The writer may have made the graph file read-only.
    fs::rename(&path, path.with_extension("saved"))?;
    *bytes.last_mut().ok_or("empty graph")? ^= 1;
    for damaged in [&bytes[..], &bytes[..7]] {
        fs::write(&path, damaged)?;
        let actual = rgit(root, &args)?;
        assert!(
            actual.status.success(),
            "{}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(actual.stdout, expected.stdout);
    }
    Ok(())
}

#[test]
fn tracking_in_an_unselected_arm_does_not_walk_a_non_commit() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    history(root, "sha1", "files")?;
    let blob = git(root, &["hash-object", "-w", ".mailmap"])?;
    git(
        root,
        &[
            "update-ref",
            "refs/remotes/origin/broken",
            std::str::from_utf8(&blob.stdout)?.trim(),
        ],
    )?;
    git(root, &["config", "branch.main.remote", "."])?;
    git(root, &["config", "branch.main.merge", "refs/heads/b03"])?;
    let args = [
        "for-each-ref",
        "--format=%(refname) %(if)%(HEAD)%(then)%(upstream:track)%(end)",
        "refs/heads",
    ];
    // Git may diagnose the invalid upstream even in the unused arm.
    // Capture its normal rendered output before injecting the bad config.
    let expected = git(root, &args)?;
    git(root, &["config", "branch.b01.remote", "."])?;
    git(
        root,
        &["config", "branch.b01.merge", "refs/remotes/origin/broken"],
    )?;
    let actual = rgit(root, &args)?;
    assert!(actual.status.success());
    assert!(actual.stderr.is_empty());
    assert_eq!(actual.stdout, expected.stdout);
    Ok(())
}
