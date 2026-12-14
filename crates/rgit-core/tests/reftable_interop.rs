//! Generate repositories and object IDs with Git's public CLI.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use rgit_core::reftable::{
    Change, Hash, LogChange, LogUpdate, Record, RefValue, Stack, Table, split_log_key,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    // Keep the fixture independent of the developer's Git configuration.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("empty-config"))
        .env("GIT_AUTHOR_DATE", "2025-01-02T03:04:05+0230")
        .env("GIT_COMMITTER_DATE", "2025-01-02T03:04:05+0230")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=Git Fixture",
            "-c",
            "user.email=git@example.test",
            "-c",
            "core.logAllRefUpdates=true",
            "-c",
            "reftable.blockSize=256",
        ]);
    command
}

fn checked(args: &[&str], output: Output) -> io::Result<String> {
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

fn run(root: &Path, args: &[&str]) -> io::Result<String> {
    checked(args, git(root).args(args).output()?)
}

fn batch(root: &Path, input: &str) -> io::Result<()> {
    let args = ["update-ref", "--stdin"];
    let mut child = git(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("Git stdin missing"))?
        .write_all(input.as_bytes())?;
    checked(&args, child.wait_with_output()?)?;
    Ok(())
}

fn oid(hex: &str) -> Result<Vec<u8>, std::num::ParseIntError> {
    hex.trim()
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let text = String::from_utf8_lossy(pair);
            u8::from_str_radix(&text, 16)
        })
        .collect()
}

fn refs(table: &Table) -> BTreeMap<&[u8], &RefValue> {
    table
        .refs
        .iter()
        .filter_map(|entry| match &entry.record {
            Record::Ref { value, .. } => Some((entry.key.as_slice(), value)),
            _ => None,
        })
        .collect()
}

fn native_log(hash: Hash, id: &[u8], name: &[u8], message: Vec<u8>) -> LogChange {
    LogChange {
        name: name.to_vec(),
        value: Some(LogUpdate {
            old: vec![0; hash.width()],
            new: id.to_vec(),
            name: b"Rgit Fixture".to_vec(),
            email: b"rgit@example.test".to_vec(),
            seconds: 1_735_786_800,
            offset_hhmm: -800,
            message,
        }),
    }
}

#[test]
fn git_and_rgit_append_compact_and_reopen_both_hashes() -> TestResult {
    for (format, hash) in [("sha1", Hash::Sha1), ("sha256", Hash::Sha256)] {
        let root = tempfile::tempdir()?;
        let root = root.path();
        let args = [
            "init",
            "--quiet",
            "--initial-branch=main",
            "--ref-format=reftable",
            &format!("--object-format={format}"),
        ];
        let output = git(root).args(args).output()?;
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        if !output.status.success()
            && diagnostic.contains("unknown option")
            && diagnostic.contains("ref-format")
        {
            eprintln!("SKIP: Git does not support reftable for {format}: {diagnostic}");
            continue;
        }
        checked(&args, output)?;
        run(root, &["commit", "--allow-empty", "-qm", "fixture one"])?;
        let first = run(root, &["rev-parse", "HEAD"])?.trim().to_owned();
        run(root, &["commit", "--allow-empty", "-qm", "fixture two"])?;
        let second = run(root, &["rev-parse", "HEAD"])?.trim().to_owned();
        let id = oid(&second)?;
        run(
            root,
            &["symbolic-ref", "refs/heads/git-alias", "refs/heads/main"],
        )?;
        run(root, &["tag", "-a", "git-tag", "-m", "annotated Git tag"])?;
        let tag = oid(&run(root, &["rev-parse", "refs/tags/git-tag"])?)?;
        run(root, &["update-ref", "refs/heads/git-deleted", &first])?;
        run(
            root,
            &["update-ref", "-d", "refs/heads/git-deleted", &first],
        )?;
        let mut input = String::new();
        for i in 0..180 {
            let target = if i % 2 == 0 { &first } else { &second };
            input.push_str(&format!(
                "create refs/heads/git-multiblock-{i:03} {target}\n"
            ));
        }
        batch(root, &input)?;

        let git_dir = root.join(".git");
        let table_dir = git_dir.join("reftable");
        let stack = Stack::open(&git_dir, hash)?;
        let before = stack.snapshot()?.ok_or("missing Git stack")?;
        let values = refs(&before);
        assert_eq!(
            values.get(&b"HEAD"[..]),
            Some(&&RefValue::Symbolic(b"refs/heads/main".to_vec()))
        );
        assert_eq!(
            values.get(&b"refs/heads/git-alias"[..]),
            Some(&&RefValue::Symbolic(b"refs/heads/main".to_vec()))
        );
        assert_eq!(
            values.get(&b"refs/tags/git-tag"[..]),
            Some(&&RefValue::Peeled(tag.clone(), id.clone()))
        );
        assert!(matches!(
            values.get(&b"refs/heads/git-deleted"[..]),
            None | Some(RefValue::Deletion)
        ));
        let first_id = oid(&first)?;
        for i in 0..180 {
            let name = format!("refs/heads/git-multiblock-{i:03}");
            let target = if i % 2 == 0 { &first_id } else { &id };
            assert_eq!(
                values.get(name.as_bytes()),
                Some(&&RefValue::Direct(target.clone()))
            );
        }
        let logged = before.logs.iter().find(|entry| {
            matches!(split_log_key(&entry.key), Ok((name, _)) if name == b"refs/heads/main")
            && matches!(&entry.record, Record::Log(Some(log)) if log.message == b"commit: fixture two\n" && log.old == first_id && log.new == id && log.offset_hhmm == 230)
        });
        assert!(logged.is_some(), "logs: {:?}", before.logs.iter().filter(|entry| matches!(split_log_key(&entry.key), Ok((name, _)) if name == b"refs/heads/main")).collect::<Vec<_>>());

        let mut changes = vec![
            Change {
                name: b"refs/heads/rgit-tip".to_vec(),
                expected: None,
                value: RefValue::Direct(id.clone()),
            },
            Change {
                name: b"refs/heads/rgit-alias".to_vec(),
                expected: None,
                value: RefValue::Symbolic(b"refs/heads/rgit-tip".to_vec()),
            },
            Change {
                name: b"refs/tags/rgit-tag".to_vec(),
                expected: None,
                value: RefValue::Peeled(tag.clone(), id.clone()),
            },
            Change {
                name: b"refs/heads/git-multiblock-000".to_vec(),
                expected: Some(RefValue::Direct(first_id)),
                value: RefValue::Deletion,
            },
        ];
        let mut logs = vec![native_log(
            hash,
            &id,
            b"refs/heads/rgit-tip",
            b"native append\n".to_vec(),
        )];
        for i in 0..120 {
            let name = format!("refs/heads/rgit-multiblock-{i:03}").into_bytes();
            logs.push(native_log(
                hash,
                &id,
                &name,
                format!("native {i} {}", "a".repeat(220)).into_bytes(),
            ));
            changes.push(Change {
                name,
                expected: None,
                value: RefValue::Direct(id.clone()),
            });
        }

        // Simulate an independent Git compactor holding input locks so this
        // transaction exercises both append and explicit compaction.
        let list = fs::read_to_string(table_dir.join("tables.list"))?;
        let input_locks: Vec<_> = list
            .lines()
            .map(|name| table_dir.join(format!("{name}.lock")))
            .collect();
        for lock in &input_locks {
            fs::write(lock, b"independent compactor")?;
        }
        let update = stack.update(&changes, &logs)?;
        assert!(update > before.header.max);
        for lock in input_locks {
            assert_eq!(fs::read(&lock)?, b"independent compactor");
            fs::remove_file(lock)?;
        }
        let appended = fs::read_to_string(table_dir.join("tables.list"))?;
        let name = appended.lines().last().ok_or("no appended table")?;
        assert_eq!(name.len(), 38);
        assert_eq!(
            run(root, &["rev-parse", "refs/heads/rgit-alias"])?.trim(),
            second
        );
        assert!(stack.compact()?);
        assert!(stack.prune()? > 0);
        assert_eq!(
            fs::read_to_string(table_dir.join("tables.list"))?
                .lines()
                .count(),
            1
        );
        let show = run(root, &["show-ref", "--dereference"])?;
        assert!(
            show.lines()
                .any(|line| line == format!("{second} refs/heads/rgit-tip"))
        );
        assert!(
            show.lines()
                .any(|line| line == format!("{second} refs/tags/rgit-tag^{{}}"))
        );
        assert!(
            !show
                .lines()
                .any(|line| line.ends_with("refs/heads/git-multiblock-000"))
        );
        assert_eq!(
            run(root, &["symbolic-ref", "refs/heads/rgit-alias"])?.trim(),
            "refs/heads/rgit-tip"
        );
        assert_eq!(
            run(root, &["rev-parse", "refs/tags/rgit-tag^{}"])?.trim(),
            second
        );
        assert_eq!(
            run(
                root,
                &["reflog", "show", "--format=%gs", "refs/heads/rgit-tip"]
            )?
            .trim(),
            "native append"
        );
        run(root, &["fsck", "--strict"])?;

        let compacted = fs::read_to_string(table_dir.join("tables.list"))?;
        let guard = table_dir.join(format!("{}.lock", compacted.trim()));
        fs::write(&guard, b"keep the log-only table separate")?;
        stack.update(
            &[],
            &[native_log(
                hash,
                &id,
                b"refs/heads/rgit-tip",
                b"log-only append".to_vec(),
            )],
        )?;
        fs::remove_file(guard)?;
        let tables = fs::read_to_string(table_dir.join("tables.list"))?;
        let log_table =
            fs::read(table_dir.join(tables.lines().last().ok_or("no log-only table")?))?;
        let (header, sections, _) = rgit_kernel::reftable::Sections::decode(&log_table)?;
        assert_eq!(sections.logs, 0);
        assert_eq!(log_table[header.version.header_size()], b'g');
        let log = run(
            root,
            &["reflog", "show", "--format=%gs", "refs/heads/rgit-tip"],
        )?;
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            ["log-only append", "native append"]
        );

        // Git can append again after both native publications.
        run(root, &["update-ref", "refs/heads/git-after-rgit", &second])?;
        let after = stack.snapshot()?.ok_or("missing final stack")?;
        assert_eq!(
            refs(&after).get(&b"refs/heads/git-after-rgit"[..]),
            Some(&&RefValue::Direct(id))
        );
        run(root, &["fsck", "--strict"])?;
        #[cfg(all(feature = "failpoints", debug_assertions))]
        git_observes_native_recovery(root, &stack, format, &second)?;
        eprintln!(
            "PASS: bidirectional Git reftable {format} with refs, peeled tags, logs, compaction and fsck"
        );
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn differential_crash_child() -> TestResult {
    if let Some(root) = std::env::var_os("RGIT_REFTABLE_INTEROP_CRASH") {
        let hash = match std::env::var("RGIT_REFTABLE_INTEROP_HASH")?.as_str() {
            "sha1" => Hash::Sha1,
            "sha256" => Hash::Sha256,
            _ => return Err("unsupported hash fixture".into()),
        };
        let id = oid(&std::env::var("RGIT_REFTABLE_INTEROP_ID")?)?;
        let stack = Stack::open(&Path::new(&root).join(".git"), hash)?;
        let name = b"refs/heads/rgit-crash-candidate".to_vec();
        stack.update(
            &[Change {
                name: name.clone(),
                expected: None,
                value: RefValue::Direct(id.clone()),
            }],
            &[native_log(hash, &id, &name, b"crash transaction".to_vec())],
        )?;
        return Err("configured crash did not occur".into());
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
fn git_observes_native_recovery(root: &Path, stack: &Stack, format: &str, id: &str) -> TestResult {
    for (point, published) in [("lock.before-rename", false), ("lock.after-rename", true)] {
        let child = Command::new(std::env::current_exe()?)
            .args(["--exact", "reftable_interop::differential_crash_child"])
            .env("RGIT_REFTABLE_INTEROP_CRASH", root)
            .env("RGIT_REFTABLE_INTEROP_HASH", format)
            .env("RGIT_REFTABLE_INTEROP_ID", id)
            .env("RGIT_FAILPOINT", point)
            .output()?;
        assert!(
            !child.status.success() && child.status.code() != Some(101),
            "{child:?}"
        );
        let name = "refs/heads/rgit-crash-candidate";
        let output = git(root)
            .args(["show-ref", "--verify", "--quiet", name])
            .output()?;
        assert!(if published {
            output.status.success()
        } else {
            output.status.code() == Some(1)
        });
        if published {
            assert_eq!(run(root, &["rev-parse", name])?.trim(), id);
            assert_eq!(
                run(root, &["reflog", "show", "--format=%gs", name])?.trim(),
                "crash transaction"
            );
        } else {
            // The crashed process is gone and this fixture owns its stale lock.
            fs::remove_file(root.join(".git/reftable/tables.list.lock"))?;
            // A compaction interrupted before publication can also leave
            // its own input locks. Git could read throughout the interruption.
            let dir = root.join(".git/reftable");
            for table in fs::read_to_string(dir.join("tables.list"))?.lines() {
                let lock = dir.join(format!("{table}.lock"));
                if lock.exists() {
                    fs::remove_file(lock)?;
                }
            }
        }
        run(root, &["fsck", "--strict"])?;
    }
    let compacted = stack.snapshot()?.ok_or("missing recovered stack")?;
    assert_eq!(
        refs(&compacted).get(&b"refs/heads/rgit-crash-candidate"[..]),
        Some(&&RefValue::Direct(oid(id)?))
    );
    eprintln!("PASS: Git verified {format} refs and reflogs around native crash recovery");
    Ok(())
}
