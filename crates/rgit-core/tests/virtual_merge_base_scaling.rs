//! Deterministic scaling and virtual-blob pruning probes for recursive
//! virtual merge bases (PWR-991).
#![forbid(unsafe_code)]

use std::{io::Write, path::Path, process::Stdio};

use rgit_core::{
    BStr, ObjectId, Repository,
    store::{hotpath_counters, reset_hotpath_counters},
};

use crate::common::{Result, fsck, git, git_command};

fn import(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing fast-import stdin")?
        .write_all(stream)?;
    assert!(child.wait()?.success());
    Ok(())
}

fn init() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    git(dir.path(), &["init", "-qb", "main"])?;
    git(dir.path(), &["config", "gc.auto", "0"])?;
    Ok(dir)
}

fn write_blob(root: &Path, data: &[u8]) -> Result<String> {
    let mut child = git_command(root)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("missing stdin")?.write_all(data)?;
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn commit_tree(root: &Path, name: &str, parents: &[&str], tree: &str, t: usize) -> Result<String> {
    let mut cmd = git_command(root);
    cmd.args(["commit-tree", tree, "-m", name])
        .env("GIT_AUTHOR_DATE", format!("{} +0000", 1_800_000_000 + t))
        .env("GIT_COMMITTER_DATE", format!("{} +0000", 1_800_000_000 + t));
    for parent in parents {
        cmd.args(["-p", parent]);
    }
    let out = cmd.output()?;
    assert!(out.status.success(), "{out:?}");
    let oid = String::from_utf8(out.stdout)?.trim().to_owned();
    git(root, &["update-ref", &format!("refs/heads/{name}"), &oid])?;
    Ok(oid)
}

fn make_flat_tree(root: &Path, files: &[(&str, &str)]) -> Result<String> {
    let mut stream = Vec::new();
    for (path, oid) in files {
        writeln!(stream, "100644 blob {oid}\t{path}")?;
    }
    let mut child = git_command(root)
        .args(["mktree"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing mktree stdin")?
        .write_all(&stream)?;
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn build_wide_criss_cross(root: &Path, files: usize) -> Result {
    let mut stream = Vec::new();
    let emit_files = |stream: &mut Vec<u8>, target_content: &str| -> Result {
        for i in 0..files {
            if i == 0 {
                writeln!(
                    stream,
                    "M 100644 inline f{i:04}.txt\ndata {}\n{target_content}",
                    target_content.len()
                )?;
            } else {
                let body = format!("unchanged file {i}\n");
                writeln!(
                    stream,
                    "M 100644 inline f{i:04}.txt\ndata {}\n{body}",
                    body.len()
                )?;
            }
        }
        Ok(())
    };
    writeln!(
        stream,
        "commit refs/heads/origin-base\nmark :1\ncommitter Test <test@example.invalid> 1800000000 +0000\ndata 1\nO"
    )?;
    emit_files(&mut stream, "first\nanchor\nlast\n")?;
    writeln!(
        stream,
        "\ncommit refs/heads/base-a\nmark :2\ncommitter Test <test@example.invalid> 1800000001 +0000\ndata 1\nA\nfrom :1"
    )?;
    writeln!(
        stream,
        "M 100644 inline f0000.txt\ndata 14\nA\nanchor\nlast\n"
    )?;
    writeln!(
        stream,
        "\ncommit refs/heads/base-b\nmark :3\ncommitter Test <test@example.invalid> 1800000002 +0000\ndata 1\nB\nfrom :1"
    )?;
    writeln!(
        stream,
        "M 100644 inline f0000.txt\ndata 15\nfirst\nanchor\nB\n"
    )?;
    writeln!(
        stream,
        "\ncommit refs/heads/left\nmark :4\ncommitter Test <test@example.invalid> 1800000003 +0000\ndata 1\nL\nfrom :2\nmerge :3"
    )?;
    writeln!(stream, "M 100644 inline f0000.txt\ndata 11\nL\nanchor\nB\n")?;
    writeln!(
        stream,
        "\ncommit refs/heads/right\nmark :5\ncommitter Test <test@example.invalid> 1800000004 +0000\ndata 1\nR\nfrom :3\nmerge :2"
    )?;
    writeln!(stream, "M 100644 inline f0000.txt\ndata 11\nA\nanchor\nR\n")?;
    writeln!(stream)?;
    import(root, &stream)?;
    git(root, &["repack", "-adq"])?;
    Ok(())
}

#[test]
fn virtual_merge_base_tree_scaling_is_subquadratic() -> Result {
    let mut reads = Vec::new();
    let mut headers = Vec::new();
    for files in [40usize, 80, 160] {
        let dir = init()?;
        let root = dir.path();
        build_wide_criss_cross(root, files)?;
        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let merged = repo.merge_tree(BStr::new(b"left"), BStr::new(b"right"), None)?;
        let work = hotpath_counters();
        assert!(
            merged.conflicts.is_empty(),
            "{files}: {:?}",
            merged
                .messages
                .iter()
                .map(|m| String::from_utf8_lossy(&m.text).into_owned())
                .collect::<Vec<_>>()
        );
        reads.push(work.object_reads + work.pack_record_reads);
        headers.push(work.header_lookups);
        fsck(root)?;
    }
    // 4x tracked files must keep full blob/tree object reads O(1) (no full
    // decompression of unchanged blobs) and header verification linear.
    assert!(
        reads[2] <= reads[0].saturating_mul(2).max(24),
        "virtual merge-base object reads grew with unchanged file count across 40/80/160 files: {reads:?}"
    );
    assert!(
        headers[2] <= headers[0].saturating_mul(5),
        "virtual merge-base header lookups grew superlinearly across 40/80/160 files: {headers:?}"
    );
    Ok(())
}

#[test]
fn virtual_merge_base_prunes_dead_intermediate_blobs() -> Result {
    let dir = init()?;
    let root = dir.path();
    let b_o = write_blob(root, b"O\n")?;
    let b_a1 = write_blob(root, b"A1\n")?;
    let b_b1 = write_blob(root, b"B1\n")?;
    let b_a2 = write_blob(root, b"A2\n")?;
    let b_b2 = write_blob(root, b"B2\n")?;
    let b_a3 = write_blob(root, b"A3\n")?;
    let b_b3 = write_blob(root, b"B3\n")?;
    let b_l = write_blob(root, b"L\n")?;
    let b_r = write_blob(root, b"R\n")?;
    let b_clean = write_blob(root, b"CLEAN\n")?;

    let t = |oid: &str| make_flat_tree(root, &[("f", oid)]);
    let o = commit_tree(root, "O", &[], &t(&b_o)?, 0)?;
    let a1 = commit_tree(root, "A1", &[&o], &t(&b_a1)?, 1)?;
    let b1 = commit_tree(root, "B1", &[&o], &t(&b_b1)?, 2)?;
    let a2 = commit_tree(root, "A2", &[&a1, &b1], &t(&b_a2)?, 3)?;
    let b2 = commit_tree(root, "B2", &[&b1, &a1], &t(&b_b2)?, 4)?;
    let a3 = commit_tree(root, "A3", &[&a2, &b2], &t(&b_a3)?, 5)?;
    let b3 = commit_tree(root, "B3", &[&b2, &a2], &t(&b_b3)?, 6)?;
    commit_tree(root, "L_conflict", &[&a3, &b3], &t(&b_l)?, 7)?;
    commit_tree(root, "R_conflict", &[&b3, &a3], &t(&b_r)?, 8)?;
    let t_l_clean = make_flat_tree(root, &[("f", &b_clean), ("only_l", &b_l)])?;
    let t_r_clean = make_flat_tree(root, &[("f", &b_clean), ("only_r", &b_r)])?;
    commit_tree(root, "L_clean", &[&a3, &b3], &t_l_clean, 9)?;
    commit_tree(root, "R_clean", &[&b3, &a3], &t_r_clean, 10)?;

    // Compute the exact OIDs of depth-3, depth-2, and depth-1 virtual blobs
    // without writing them to the ODB.
    let hash_only = |bytes: &[u8]| -> Result<String> {
        let mut child = git_command(root)
            .args(["hash-object", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdin.take().ok_or("stdin")?.write_all(bytes)?;
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    let d3_oid = hash_only(
        b"<<<<<<<<<<<<< Temporary merge branch 1\nA1\n=============\nB1\n>>>>>>>>>>>>> Temporary merge branch 2\n",
    )?;
    let d2_oid = hash_only(
        b"<<<<<<<<<<< Temporary merge branch 1\nA2\n===========\nB2\n>>>>>>>>>>> Temporary merge branch 2\n",
    )?;
    let d1_oid = hash_only(
        b"<<<<<<<<< Temporary merge branch 1\nA3\n=========\nB3\n>>>>>>>>> Temporary merge branch 2\n",
    )?;
    let exists = |oid: &str| -> Result<bool> {
        Ok(git_command(root)
            .args(["cat-file", "-e", oid])
            .output()?
            .status
            .success())
    };

    let repo = Repository::discover(root)?;
    // Clean outer merge must write ZERO virtual blobs.
    let clean = repo.merge_tree(BStr::new(b"L_clean"), BStr::new(b"R_clean"), None)?;
    assert!(clean.conflicts.is_empty());
    assert!(!exists(&d3_oid)?, "depth-3 virtual blob leaked");
    assert!(!exists(&d2_oid)?, "depth-2 virtual blob leaked");
    assert!(!exists(&d1_oid)?, "depth-1 virtual blob leaked");

    // Conflicted outer merge writes ONLY the live stage-1 (depth-1) blob,
    // never dead depth-2 or depth-3 intermediate blobs.
    let conflicted = repo.merge_tree(BStr::new(b"L_conflict"), BStr::new(b"R_conflict"), None)?;
    assert!(conflicted.conflicts.contains_key(b"f".as_slice()));
    assert!(exists(&d1_oid)?, "live stage-1 virtual blob missing");
    assert!(!exists(&d2_oid)?, "dead depth-2 virtual blob leaked");
    assert!(!exists(&d3_oid)?, "dead depth-3 virtual blob leaked");
    fsck(root)?;
    Ok(())
}

#[test]
fn remerge_patch_octopus_avoids_quadratic_dag_walks() -> Result {
    let mut commit_reads = Vec::new();
    for heads in [4usize, 8, 16] {
        let dir = init()?;
        let root = dir.path();
        let b0 = write_blob(root, b"seed\n")?;
        let t0 = make_flat_tree(root, &[("seed", &b0)])?;
        let o = commit_tree(root, "O", &[], &t0, 0)?;

        // Build two criss-cross ancestors A and B so every octopus parent
        // shares multiple common ancestors.
        let ba = write_blob(root, b"a\n")?;
        let bb = write_blob(root, b"b\n")?;
        let a = commit_tree(
            root,
            "A",
            &[&o],
            &make_flat_tree(root, &[("seed", &b0), ("a", &ba)])?,
            1,
        )?;
        let b = commit_tree(
            root,
            "B",
            &[&o],
            &make_flat_tree(root, &[("seed", &b0), ("b", &bb)])?,
            2,
        )?;

        let mut parents = Vec::with_capacity(heads);
        let mut merged_entries: Vec<(String, String)> = vec![
            ("a".into(), ba.clone()),
            ("b".into(), bb.clone()),
            ("seed".into(), b0.clone()),
        ];
        for i in 0..heads {
            let name = format!("h{i:02}");
            let fname = format!("p{i:02}");
            let blob = write_blob(root, format!("head {i}\n").as_bytes())?;
            let entries = vec![
                ("a", ba.as_str()),
                ("b", bb.as_str()),
                (fname.as_str(), blob.as_str()),
                ("seed", b0.as_str()),
            ];
            let tree = make_flat_tree(root, &entries)?;
            let ps: [&str; 2] = if i % 2 == 0 { [&a, &b] } else { [&b, &a] };
            let cid = commit_tree(root, &name, &ps, &tree, 10 + i)?;
            parents.push(cid);
            merged_entries.push((fname, blob));
        }
        merged_entries.sort();
        let refs: Vec<(&str, &str)> = merged_entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let merged_tree = make_flat_tree(root, &refs)?;
        let parent_refs: Vec<&str> = parents.iter().map(String::as_str).collect();
        let merge_id = commit_tree(root, "oct", &parent_refs, &merged_tree, 200)?;

        let repo = Repository::discover(root)?;
        let oid = ObjectId::from_hex(merge_id.as_bytes())?;
        reset_hotpath_counters();
        let patch = repo.remerge_patch(oid, &[])?;
        let work = hotpath_counters();
        assert_eq!(
            patch,
            Some(Vec::new()),
            "clean octopus should have empty remerge patch"
        );
        commit_reads.push(work.odb_commit_reads + work.object_reads);
        fsck(root)?;
    }
    // Moving from 4 -> 16 parents (4x) must stay well below 16x quadratic growth.
    assert!(
        commit_reads[2] <= commit_reads[0].saturating_mul(8),
        "octopus remerge_patch commit reads scaled quadratically across 4/8/16 parents: {commit_reads:?}"
    );
    Ok(())
}

#[test]
fn merge_tree_identical_trees_short_circuits_deep_criss_cross() -> Result {
    let dir = init()?;
    let root = dir.path();
    let b_o = write_blob(root, b"O\n")?;
    let b_a = write_blob(root, b"A\n")?;
    let b_b = write_blob(root, b"B\n")?;
    let b_same = write_blob(root, b"SAME\n")?;
    let t_o = make_flat_tree(root, &[("f", &b_o)])?;
    let t_a = make_flat_tree(root, &[("f", &b_a)])?;
    let t_b = make_flat_tree(root, &[("f", &b_b)])?;
    let t_same = make_flat_tree(root, &[("f", &b_same)])?;

    let o = commit_tree(root, "O", &[], &t_o, 0)?;
    let mut prev = vec![o];
    // Depth 10 exceeds MAX_DEPTH (8).
    for i in 0..10 {
        let ps: Vec<&str> = prev.iter().map(String::as_str).collect();
        let a = commit_tree(root, &format!("a{i}"), &ps, &t_a, 2 * i + 1)?;
        let b = commit_tree(root, &format!("b{i}"), &ps, &t_b, 2 * i + 2)?;
        prev = vec![a, b];
    }
    let ps: Vec<&str> = prev.iter().map(String::as_str).collect();
    let rev_ps: Vec<&str> = prev.iter().rev().map(String::as_str).collect();
    commit_tree(root, "L", &ps, &t_same, 100)?;
    commit_tree(root, "R", &rev_ps, &t_same, 101)?;

    let before_objects = git(root, &["count-objects", "-v"])?.stdout;
    let repo = Repository::discover(root)?;
    let result = repo.merge_tree(BStr::new(b"L"), BStr::new(b"R"), None)?;
    assert_eq!(result.id.to_string(), t_same);
    assert!(result.conflicts.is_empty());
    assert!(result.messages.is_empty());
    assert_eq!(
        git(root, &["count-objects", "-v"])?.stdout,
        before_objects,
        "identical-tree merge-tree must not write any objects"
    );
    Ok(())
}
