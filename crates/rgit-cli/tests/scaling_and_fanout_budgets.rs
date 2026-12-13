use crate::support::{Result, rgit};
use rgit_core::write::{CommitRequest, InitOptions, Signature, init};
use std::{fs, io::Write};

fn tracked(n: usize) -> Result<(tempfile::TempDir, rgit_core::ObjectId)> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let repo = init(root, &InitOptions::default())?;
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(root.join(".git/config"))?,
        "\n[rgit]\napfsGenCache = never"
    )?;
    fs::create_dir(root.join("d"))?;
    let blob = repo.write_blob(b"tracked\n")?;
    let mut rows = Vec::new();
    for i in 0..n {
        fs::write(root.join(format!("d/f{i:04}")), b"tracked\n")?;
        writeln!(rows, "100644 {blob}\td/f{i:04}")?;
    }
    repo.update_index_info(&rows, false)?;
    let identity = Signature {
        name: b"Tester".to_vec(),
        email: b"test@example.invalid".to_vec(),
        seconds: 1_700_000_000,
        offset_minutes: 0,
    };
    let commit = repo.commit(&CommitRequest {
        author: identity.clone(),
        committer: identity,
        message: b"files\n".to_vec(),
        allow_empty: false,
    })?;
    Ok((tmp, commit.id))
}

#[test]
fn graph_damage_is_visible_before_history_output() -> Result {
    let (tmp, _) = tracked(1)?;
    let root = tmp.path();
    let expected = rgit(root, &["rev-list", "HEAD"])?;
    assert!(expected.status.success() && !expected.stdout.is_empty());
    let info = root.join(".git/objects/info");
    fs::create_dir_all(&info)?;
    fs::write(info.join("commit-graph"), [0; 64])?;
    // REQ-DAG-933 preserves rev-list's object walk, with a diagnostic.
    let list = rgit(root, &["rev-list", "HEAD"])?;
    assert!(list.status.success());
    assert_eq!(list.stdout, expected.stdout);
    assert!(String::from_utf8_lossy(&list.stderr).contains("commit-graph checksum"));
    let commands = [
        &["merge-base", "--is-ancestor", "HEAD", "HEAD"][..],
        &["log", "--", "d/f0000"],
    ];
    for args in commands {
        let out = rgit(root, args)?;
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "{args:?} {out:?}"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("commit-graph checksum"),
            "{out:?}"
        );
    }
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(root.join(".git/config"))?,
        "\n[core]\ncommitGraph = false"
    )?;
    for args in commands {
        let out = rgit(root, args)?;
        assert!(out.status.success(), "{out:?}");
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn tracked_status_and_diff_io() -> Result {
    let measure = |n: usize| -> Result<[[usize; 4]; 2]> {
        let (tmp, _) = tracked(n)?;
        let root = tmp.path();
        let mut counts = [[0; 4]; 2];
        for (row, args) in counts
            .iter_mut()
            .zip([["status", "--porcelain"], ["diff", "--name-only"]])
        {
            let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .current_dir(root)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("empty"))
                .env("RGIT_TEST_COUNT_IO", "1")
                .output()?;
            assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
            for line in std::str::from_utf8(&out.stderr)?.lines() {
                if let Some(record) = line.strip_prefix("rgit-test-io ") {
                    let (op, _) = record.split_once(' ').ok_or("missing IO weight")?;
                    let slot = match op {
                        "lstat" => 0,
                        "open_read" => 1,
                        "sub" => 2,
                        "scan" => 3,
                        _ => continue,
                    };
                    row[slot] += 1;
                }
            }
        }
        Ok(counts)
    };
    let small = measure(10)?;
    let large = measure(100)?;
    eprintln!("status/diff [lstat,open,sub,scan] {small:?} -> {large:?}");
    for (a, b) in small.into_iter().zip(large) {
        assert!(a[1] >= 10 && b[1] >= 100);
        // A tracked-only diff can avoid directory scans entirely.
        if a[3] == 0 {
            assert_eq!(b[3], 0);
        }
        for i in 0..if a[3] == 0 { 3 } else { 4 } {
            assert!(a[i] > 0 && b[i] > 0 && b[i] <= 12 * a[i], "{a:?} -> {b:?}");
        }
        assert!(
            b[0] <= 350 && b[1] <= 150 && b[2] <= 50 && b[3] <= 32,
            "{b:?}"
        );
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn tracking_rows_share_packed_refs() -> Result {
    let (tmp, id) = tracked(1)?;
    let root = tmp.path();
    let config = fs::read_to_string(root.join(".git/config"))?;
    let work = |n| -> Result<usize> {
        let mut refs = String::new();
        let mut settings = config.clone();
        for i in 0..n {
            refs.push_str(&format!("{id} refs/heads/b{i:04}\n"));
            settings.push_str(&format!(
                "[branch \"b{i:04}\"]\nremote = .\nmerge = refs/heads/b{i:04}\n"
            ));
        }
        fs::write(root.join(".git/packed-refs"), refs)?;
        fs::write(root.join(".git/config"), settings)?;
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .args([
                "for-each-ref",
                "--format=%(upstream:trackshort)",
                "refs/heads/b*",
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("empty"))
            .env("RGIT_TEST_COUNT_IO", "1")
            .output()?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"=\n".repeat(n));
        Ok(std::str::from_utf8(&out.stderr)?
            .matches("rgit-test-io open_read 1")
            .count())
    };
    let (small, large) = (work(10)?, work(100)?);
    eprintln!("tracking opens {small} -> {large}");
    assert!(
        small > 0 && large > 0 && large <= 2 * small,
        "{small} -> {large}"
    );
    Ok(())
}
