//! Black-box history parity and the query/verification boundary.
use crate::support::{Result, git, rgit, same};
use crate::w50_read_hotspot_audit::{import, init};
use std::{fs, io::Write, path::Path};

fn fixture(root: &Path) -> Result {
    let mut stream = Vec::new();
    // x and y merge the same parents in opposite order. Several dates
    // run backwards, including the tip of the octopus.
    for (index, (name, time, parents, file)) in [
        ("root", 5, &[][..], "init/main.c"),
        ("a", 70, &[1], "init/main.c"),
        ("b", 30, &[1], "other"),
        ("x", 17, &[2, 3], "other"),
        ("y", 55, &[3, 2], "init/main.c"),
        ("z", 90, &[1], "other"),
        ("main", 40, &[4, 5, 6], "other"),
        ("main", 65, &[7], "init/main.c"),
        ("island", 75, &[], "other"),
    ]
    .into_iter()
    .enumerate()
    {
        let mark = index + 1;
        writeln!(
            stream,
            "commit refs/heads/{name}\nmark :{mark}\nauthor A <a@a> {} +0000\ncommitter A <a@a> {} +0000\ndata 1\n{mark}",
            1700010000 - mark,
            1700000000 + time
        )?;
        for (nth, parent) in parents.iter().enumerate() {
            let edge = if nth == 0 { "from" } else { "merge" };
            writeln!(stream, "{edge} :{parent}")?;
        }
        writeln!(stream, "M 100644 inline {file}\ndata 1\n{mark}\n")?;
    }
    import(root, &stream)?;
    Ok(())
}

fn compare(root: &Path) -> Result {
    for query in [
        "merge-base x y",
        "merge-base --all x y",
        "merge-base --independent a x b y z x",
        "rev-list --left-right --count x...y",
        "rev-list --left-right x...z",
        "rev-list --left-right --count x...island",
        "rev-list --left-right main...a",
        "rev-list --left-right --count main...main",
        "rev-list --topo-order -n 6 HEAD",
        "rev-list --date-order -n 5 --skip=1 HEAD",
        "rev-list --author-date-order -n 6 HEAD",
        "log --date-order --oneline -n 5",
        "log --oneline -n 3 -- init/main.c",
        "log --oneline -n 3 -- init/*.c",
        "log --oneline -n 3 -- init",
        "log --oneline -n 3 -- init/main.c other",
        "log -S 2 -n 2 -- init/main.c",
    ] {
        same(root, &query.split_ascii_whitespace().collect::<Vec<_>>())?;
    }
    Ok(())
}

#[test]
fn criss_cross_skew_octopus_and_object_fallback() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fixture(root)?;
        compare(root)?;
        for version in ["1", "2"] {
            git(root, &["config", "commitGraph.generationVersion", version])?;
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;
            compare(root)?;
            fs::remove_file(root.join(".git/objects/info/commit-graph"))?;
        }
    }
    Ok(())
}

fn chunk(data: &[u8], name: &[u8]) -> Result<usize> {
    let row = data[8..]
        .as_chunks::<12>()
        .0
        .iter()
        .take(data[6] as usize)
        .find(|r| &r[..4] == name)
        .ok_or("chunk missing")?;
    Ok(u64::from_be_bytes(row[4..].try_into()?) as usize)
}

#[test]
fn unused_damage_is_for_verification_and_visited_damage_is_rejected() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fixture(root)?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        let file = root.join(".git/objects/info/commit-graph");
        let bytes = fs::read(&file)?;
        let width = if hash == "sha1" { 20 } else { 32 };
        let ids = chunk(&bytes, b"OIDL")?;
        let data = chunk(&bytes, b"CDAT")?;
        let row = |name: &str| -> Result<usize> {
            let out = git(root, &["rev-parse", name])?;
            let id = rgit_core::ObjectId::from_hex(out.stdout.trim_ascii())?;
            Ok(bytes[ids..data]
                .chunks_exact(width)
                .position(|b| b == id.as_slice())
                .ok_or("missing row")?)
        };
        let head = row("HEAD")?;
        let interior = row("HEAD~1")?;
        let island = row("island")?;
        let query = ["rev-list", "--topo-order", "-n", "2", "HEAD"];
        let expected = git(root, &query)?.stdout;
        let line_query = ["log", "-n", "2", "-L", "1,1:init/main.c"];
        let clean = rgit(root, &line_query)?;
        assert!(
            clean.status.success() && !clean.stdout.is_empty(),
            "{clean:?}"
        );
        fs::rename(&file, file.with_extension("orig"))?;
        let parent = |pos: usize| data + pos * (width + 16) + width;
        for at in [bytes.len() - 1, parent(island)] {
            let mut bad = bytes.clone();
            bad[at] ^= 0xff;
            fs::write(&file, bad)?;
            let page = rgit(root, &query)?;
            assert!(page.status.success() && page.stderr.is_empty(), "{page:?}");
            assert_eq!(page.stdout, expected);
            assert_eq!(
                rgit(root, &["commit-graph", "verify"])?.status.code(),
                Some(1)
            );
            assert_eq!(rgit(root, &["fsck"])?.status.code(), Some(16));
        }
        for at in [0, chunk(&bytes, b"OIDF")?, parent(head), parent(interior)] {
            let mut bad = bytes.clone();
            bad[at..at + 4].fill(0xff);
            fs::write(&file, bad)?;
            let page = rgit(root, &query)?;
            assert!(
                page.status.success() && !page.stderr.is_empty(),
                "{hash} byte {at} {page:?}"
            );
            assert_eq!(page.stdout, expected);
            let log = rgit(root, &["log", "--date-order", "-n", "3", "--format=%H"])?;
            assert!(
                !log.status.success() && log.stdout.is_empty(),
                "{hash} byte {at} {log:?}"
            );
        }
        // The last corruption above is the interior row reached by -L.
        let line = rgit(root, &line_query)?;
        assert!(
            !line.status.success() && line.stdout.is_empty(),
            "{hash} {line:?}"
        );
        let mut bad = bytes.clone();
        let offset = chunk(&bytes, b"BIDX")? + 4 * head;
        bad[offset..offset + 4].fill(0xff);
        fs::write(&file, bad)?;
        let log = rgit(root, &["log", "-1", "--", "init/main.c"])?;
        assert!(!log.status.success() && log.stdout.is_empty(), "{log:?}");
    }
    Ok(())
}

#[test]
fn packed_tag_ties_and_embedded_names() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fixture(root)?;
        git(root, &["tag", "-am", "old", "old", "a"])?;
        git(root, &["tag", "-am", "alias", "alias", "a"])?;
        git(root, &["tag", "-am", "recent", "recent", "HEAD~1"])?;
        git(root, &["pack-refs", "--all"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        for tip in ["HEAD", "y", "a", "island"] {
            same(root, &["describe", "--tags", "--always", tip])?;
        }
    }
    Ok(())
}

#[test]
fn seeded_order_and_symmetric_ranges() -> Result {
    use crate::w50_read_hotspot_audit::SplitMix64;
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let mut rng = SplitMix64(0x1114_1115);
        let mut input = Vec::new();
        for i in 1..=72 {
            writeln!(
                input,
                "commit refs/heads/n{i}\nmark :{i}\nauthor A <a@a> {} +0000\ncommitter A <a@a> {} +0000\ndata 2\n{i:02}",
                1700000000 + rng.below(10),
                1700000000 + rng.below(50)
            )?;
            if i > 1 {
                let mut parents = vec![i - 1 - rng.below((i - 1).min(4))];
                for _ in 0..rng.below(3) {
                    let parent = 1 + rng.below(i - 1);
                    if !parents.contains(&parent) {
                        parents.push(parent);
                    }
                }
                for (j, parent) in parents.iter().enumerate() {
                    let edge = if j == 0 { "from" } else { "merge" };
                    writeln!(input, "{edge} :{parent}")?;
                }
            }
            writeln!(input)?;
        }
        import(root, &input)?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        for i in [60, 65, 69, 72] {
            for order in ["--topo-order", "--date-order", "--author-date-order"] {
                same(root, &["rev-list", order, "-n", "20", &format!("n{i}")])?;
            }
            for j in [53, 57, 70] {
                let range = format!("n{i}...n{j}");
                same(root, &["rev-list", "--left-right", "--count", &range])?;
                same(root, &["rev-list", "--left-right", &range])?;
            }
        }
    }
    Ok(())
}

fn skewed_graph(root: &Path, rows: &[(u32, &[usize])]) -> Result {
    let mut input = Vec::new();
    for (index, (date, parents)) in rows.iter().enumerate() {
        let i = index + 1;
        writeln!(
            input,
            "commit refs/heads/n{i}\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 2\n{i:02}",
            1700000000 + date
        )?;
        for (nth, parent) in parents.iter().enumerate() {
            let edge = if nth == 0 { "from" } else { "merge" };
            writeln!(input, "{edge} :{parent}")?;
        }
        writeln!(input)?;
    }
    import(root, &input)?;
    Ok(())
}

#[test]
fn single_base_prefers_generation_while_all_sorts_by_date() -> Result {
    // Reduced from the criss-cross sweep (0x1114_0020). The root's
    // clock runs ahead of both bases, so n4 has the higher rank in
    // both generation formats despite its earlier committer date.
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        skewed_graph(
            root,
            &[
                (90, &[]),
                (65, &[1]),
                (40, &[1]),
                (30, &[3]),
                (55, &[2, 4]),
                (55, &[4, 2]),
            ],
        )?;
        for version in ["1", "2"] {
            git(root, &["config", "commitGraph.generationVersion", version])?;
            git(root, &["commit-graph", "write", "--reachable"])?;
            // Pin the single answer observed with Git 2.56. Older Git
            // releases can select the first entry of --all instead.
            assert_eq!(
                rgit(root, &["merge-base", "n5", "n6"])?.stdout,
                git(root, &["rev-parse", "n4"])?.stdout
            );
            same(root, &["merge-base", "--all", "n5", "n6"])?;
            fs::remove_file(root.join(".git/objects/info/commit-graph"))?;
        }
    }
    Ok(())
}

#[test]
fn symmetric_count_excludes_common_tail_despite_clock_skew() -> Result {
    // Seed 0x1114_0065. Both tips contain n10 and thus both roots.
    // Only n12 and n2 are unique to the left and only n11 to the right.
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        skewed_graph(
            root,
            &[
                (64, &[]),
                (18, &[1]),
                (42, &[]),
                (55, &[3, 1]),
                (27, &[4, 3]),
                (8, &[5, 3]),
                (50, &[6]),
                (49, &[7]),
                (61, &[8]),
                (2, &[9]),
                (37, &[10, 3]),
                (59, &[10, 3, 2]),
            ],
        )?;
        git(root, &["config", "commitGraph.generationVersion", "1"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let result = rgit(root, &["rev-list", "--left-right", "--count", "n12...n11"])?;
        assert!(result.status.success(), "{result:?}");
        assert_eq!(result.stdout, b"2\t1\n");
    }
    Ok(())
}

#[test]
fn symmetric_pages_require_both_tip_objects() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        git(root, &["commit", "--allow-empty", "-qm", "old"])?;
        git(root, &["branch", "cold"])?;
        git(root, &["commit", "--allow-empty", "-qm", "new"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let cold = String::from_utf8(git(root, &["rev-parse", "cold"])?.stdout)?;
        let (sub, name) = cold.trim().split_at(2);
        fs::remove_file(root.join(".git/objects").join(sub).join(name))?;
        for args in [
            &["rev-list", "--left-right", "--count", "cold...cold"][..],
            &["rev-list", "--left-right", "-n", "1", "HEAD...cold"],
        ] {
            let result = rgit(root, args)?;
            assert!(
                !result.status.success() && result.stdout.is_empty(),
                "{hash} {args:?}: {result:?}"
            );
        }
    }
    Ok(())
}
