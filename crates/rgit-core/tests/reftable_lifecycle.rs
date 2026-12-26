//! Stack recovery and compaction oracles independent of writer internals.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Barrier;
use std::time::{Duration, Instant};

use rgit_core::reftable::{Change, Error, Hash, Record, RefValue, Stack, Table};
use rgit_kernel::reftable::Error as FormatError;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SHARED: &[u8] = b"refs/heads/shared";

fn direct(byte: u8) -> RefValue {
    RefValue::Direct(vec![byte; 20])
}

fn change(name: &[u8], expected: Option<RefValue>, value: RefValue) -> Change {
    Change {
        name: name.to_vec(),
        expected,
        value,
    }
}

fn fixture(root: &Path) -> TestResult {
    fs::create_dir(root.join("reftable"))?;
    fs::write(root.join("reftable/tables.list"), [])?;
    Ok(())
}

fn value<'a>(table: Option<&'a Table>, name: &[u8]) -> Option<(u64, &'a RefValue)> {
    table?
        .refs
        .iter()
        .find(|entry| entry.key == name)
        .and_then(|entry| {
            if let Record::Ref { update, value } = &entry.record {
                Some((*update, value))
            } else {
                None
            }
        })
}

fn locked(error: &Error) -> bool {
    matches!(error, Error::Filesystem(rgit_core::Error::Locked(_)))
}

#[test]
fn concurrent_compaction_retains_or_supersedes_every_acknowledgment() -> TestResult {
    let root = tempfile::tempdir()?;
    fixture(root.path())?;
    let barrier = Barrier::new(6);
    let acknowledged = std::thread::scope(|scope| {
        let writers: Vec<_> = (0..4)
            .map(|worker| {
                let root = root.path();
                let barrier = &barrier;
                scope.spawn(move || -> Result<Vec<_>, Error> {
                    let stack = Stack::open(root, Hash::Sha1)?;
                    barrier.wait();
                    let mut acknowledgments = Vec::new();
                    for sequence in 0..20 {
                        let name = format!("refs/heads/unique-{worker}-{sequence:02}").into_bytes();
                        let val = if sequence % 4 == 3 {
                            RefValue::Deletion
                        } else {
                            direct(worker * 20 + sequence + 1)
                        };
                        let deadline = Instant::now() + Duration::from_secs(15);
                        loop {
                            let snapshot = stack.snapshot()?;
                            let expected =
                                value(snapshot.as_ref(), SHARED).and_then(|(_, value)| {
                                    (*value != RefValue::Deletion).then(|| value.clone())
                                });
                            let result = stack.update(
                                &[
                                    change(SHARED, expected, val.clone()),
                                    change(&name, None, direct(worker + 1)),
                                ],
                                &[],
                            );
                            match result {
                                Ok(update) => {
                                    acknowledgments.push((SHARED.to_vec(), update, val));
                                    acknowledgments.push((name, update, direct(worker + 1)));
                                    break;
                                }
                                Err(error)
                                    if (locked(&error) || matches!(error, Error::Conflict(_)))
                                        && Instant::now() < deadline =>
                                {
                                    std::thread::sleep(Duration::from_millis(2));
                                }
                                Err(error) => return Err(error),
                            }
                        }
                    }
                    Ok(acknowledgments)
                })
            })
            .collect();
        let compactor = scope.spawn(|| -> Result<(), Error> {
            let stack = Stack::open(root.path(), Hash::Sha1)?;
            barrier.wait();
            for _ in 0..40 {
                match stack.compact() {
                    Ok(_) => match stack.prune() {
                        Ok(_) => {}
                        Err(error) if locked(&error) => {}
                        Err(error) => return Err(error),
                    },
                    Err(error) if locked(&error) => {}
                    Err(error) => return Err(error),
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        });
        let reader = scope.spawn(|| -> Result<(), Error> {
            let stack = Stack::open(root.path(), Hash::Sha1)?;
            barrier.wait();
            let mut previous = 0;
            for _ in 0..80 {
                if let Some(snapshot) = stack.snapshot()? {
                    assert!(snapshot.header.max >= previous);
                    previous = snapshot.header.max;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        });
        compactor.join().map_err(|_| "compactor panicked")??;
        reader.join().map_err(|_| "reader panicked")??;
        let mut acknowledged = Vec::new();
        for writer in writers {
            acknowledged.extend(writer.join().map_err(|_| "writer panicked")??);
        }
        Ok::<_, Box<dyn std::error::Error>>(acknowledged)
    })?;

    let stack = Stack::open(root.path(), Hash::Sha1)?;
    stack.compact()?;
    stack.prune()?;
    let table = stack.snapshot()?.ok_or("missing compacted stack")?;
    assert_eq!(acknowledged.len(), 160);
    assert_eq!(table.refs.len(), 81);
    let mut latest = BTreeMap::new();
    for (key, update, expected) in &acknowledged {
        let (actual_update, actual) = value(Some(&table), key).ok_or("lost acknowledged ref")?;
        assert!(actual_update > *update || (actual_update == *update && actual == expected));
        latest
            .entry(key)
            .and_modify(|entry: &mut (u64, &RefValue)| {
                if *update > entry.0 {
                    *entry = (*update, expected);
                }
            })
            .or_insert((*update, expected));
    }
    for (key, expected) in latest {
        assert_eq!(value(Some(&table), key), Some(expected));
    }
    assert!(table.refs.windows(2).all(|pair| pair[0].key < pair[1].key));
    assert_eq!(table.header.max, 80);
    Ok(())
}

#[test]
fn pruning_detaches_obsolete_table_while_reader_retains_original_bytes() -> TestResult {
    use std::io::Read;

    let root = tempfile::tempdir()?;
    fixture(root.path())?;
    let stack = Stack::open(root.path(), Hash::Sha1)?;
    stack.update(&[change(SHARED, None, direct(1))], &[])?;
    let dir = root.path().join("reftable");
    let first = fs::read_to_string(dir.join("tables.list"))?;
    let old = dir.join(first.trim_end());
    let bytes = fs::read(&old)?;
    let mut reader = fs::File::open(&old)?;
    #[cfg(windows)]
    let deny_delete = {
        use std::os::windows::fs::OpenOptionsExt;

        fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE
            .open(&old)?
    };
    stack.update(&[change(SHARED, Some(direct(1)), direct(2))], &[])?;
    stack.compact()?;
    #[cfg(windows)]
    {
        assert_eq!(stack.prune()?, 0);
        assert!(old.try_exists()?);
        assert_eq!(
            value(stack.snapshot()?.as_ref(), SHARED),
            Some((2, &direct(2)))
        );
        drop(deny_delete);
    }
    assert_eq!(stack.prune()?, 1);
    assert!(!old.try_exists()?);
    let mut observed = Vec::new();
    reader.read_to_end(&mut observed)?;
    assert_eq!(observed, bytes);
    let snapshot = stack.snapshot()?;
    assert_eq!(value(snapshot.as_ref(), SHARED), Some((2, &direct(2))));
    Ok(())
}

#[test]
fn append_compacts_geometrically_and_prunes_obsolete_tables() -> TestResult {
    let root = tempfile::tempdir()?;
    fixture(root.path())?;
    let stack = Stack::open(root.path(), Hash::Sha1)?;
    let dir = root.path().join("reftable");
    let list = dir.join("tables.list");
    let first = b"refs/heads/first";
    let second = b"refs/heads/other";
    assert_eq!(stack.update(&[change(first, None, direct(1))], &[])?, 1);
    let base = fs::read_to_string(&list)?;
    assert_eq!(stack.update(&[change(second, None, direct(2))], &[])?, 2);
    let compacted = fs::read_to_string(&list)?;
    assert_eq!(compacted.lines().count(), 1);
    assert_ne!(compacted, base);
    let table = stack
        .snapshot()?
        .ok_or("missing automatically compacted stack")?;
    assert_eq!((table.header.min, table.header.max), (1, 2));
    assert_eq!(value(Some(&table), first), Some((1, &direct(1))));
    assert_eq!(value(Some(&table), second), Some((2, &direct(2))));
    let obsolete = dir.join(base.trim());
    assert!(obsolete.is_file());
    assert_eq!(stack.prune()?, 1);
    assert!(!obsolete.exists());
    assert!(dir.join(compacted.trim()).is_file());
    Ok(())
}

#[test]
fn corruption_and_foreign_locks_refuse_without_publication() -> TestResult {
    let root = tempfile::tempdir()?;
    fixture(root.path())?;
    let stack = Stack::open(root.path(), Hash::Sha1)?;
    let table_dir = root.path().join("reftable");
    let list = table_dir.join("tables.list");
    let lock = table_dir.join("tables.list.lock");
    let update = change(SHARED, None, direct(1));
    fs::write(&lock, b"foreign")?;
    assert!(
        stack
            .update(std::slice::from_ref(&update), &[])
            .is_err_and(|error| locked(&error))
    );
    assert!(stack.prune().is_err_and(|error| locked(&error)));
    assert_eq!(fs::read(&lock)?, b"foreign");
    assert!(fs::read(&list)?.is_empty());
    fs::remove_file(&lock)?;
    stack.update(&[update], &[])?;
    let saved = fs::read_to_string(&list)?;
    let table = table_dir.join(saved.trim());
    let bytes = fs::read(&table)?;
    let stale = [
        change(b"refs/heads/other", None, direct(4)),
        change(SHARED, Some(direct(2)), direct(3)),
    ];
    assert!(matches!(stack.update(&stale, &[]), Err(Error::Conflict(name)) if name == SHARED));
    assert_eq!(fs::read_to_string(&list)?, saved);
    assert_eq!(fs::read_dir(&table_dir)?.count(), 2);

    let mut damage = bytes.clone();
    damage[0] ^= 1;
    fs::write(&table, &damage)?;
    assert!(matches!(
        stack.snapshot(),
        Err(Error::Format(FormatError::Magic))
    ));
    damage[0] ^= 1;
    damage[4] = 9;
    fs::write(&table, &damage)?;
    assert!(matches!(
        stack.snapshot(),
        Err(Error::Format(FormatError::Version))
    ));
    damage[4] = bytes[4];
    let last = damage.len() - 1;
    damage[last] ^= 1;
    fs::write(&table, &damage)?;
    assert!(matches!(
        stack.snapshot(),
        Err(Error::Format(FormatError::Checksum))
    ));
    damage[last] ^= 1;
    // Keep the valid checksummed footer intact and claim a truncated block.
    damage[25..28].copy_from_slice(&[0, 10, 0]);
    fs::write(&table, &damage)?;
    assert!(matches!(
        stack.snapshot(),
        Err(Error::Format(FormatError::Truncated))
    ));
    fs::write(&table, &bytes)?;
    fs::write(table_dir.join("duplicate.ref"), &bytes)?;
    fs::write(&list, format!("{saved}duplicate.ref\n"))?;
    assert!(matches!(
        stack.snapshot(),
        Err(Error::Format(FormatError::UpdateRange))
    ));
    fs::write(&list, &saved)?;
    fs::remove_file(&table)?;
    let update = change(SHARED, Some(direct(1)), direct(2));
    assert!(matches!(
        stack.update(&[update], &[]),
        Err(Error::MissingTable(_))
    ));
    assert_eq!(fs::read_to_string(&list)?, saved);
    assert!(!lock.exists());
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn crash_child() -> TestResult {
    if let Some(root) = std::env::var_os("RGIT_REFTABLE_CRASH_DIR") {
        let stack = Stack::open(Path::new(&root), Hash::Sha1)?;
        stack.update(&[change(SHARED, Some(direct(1)), direct(2))], &[])?;
        return Err("configured crash did not occur".into());
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn crash_before_and_after_list_rename_recovers_acknowledged_state() -> TestResult {
    use std::process::Command;

    for (point, published) in [("lock.before-rename", false), ("lock.after-rename", true)] {
        let root = tempfile::tempdir()?;
        fixture(root.path())?;
        let stack = Stack::open(root.path(), Hash::Sha1)?;
        stack.update(&[change(SHARED, None, direct(1))], &[])?;
        let table_dir = root.path().join("reftable");
        let list = table_dir.join("tables.list");
        let lock = table_dir.join("tables.list.lock");
        let before = fs::read_to_string(&list)?;
        let input_lock = table_dir.join(format!("{}.lock", before.trim()));
        fs::write(&input_lock, b"another compactor")?;
        let result = Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg("reftable_lifecycle::crash_child")
            .env("RGIT_REFTABLE_CRASH_DIR", root.path())
            .env("RGIT_FAILPOINT", point)
            .output()?;
        assert!(!result.status.success());
        assert_ne!(
            result.status.code(),
            Some(101),
            "child returned a test error instead of aborting"
        );
        let recovered = Stack::open(root.path(), Hash::Sha1)?;
        let (index, visible) = if published {
            (2, direct(2))
        } else {
            (1, direct(1))
        };
        assert_eq!(
            value(recovered.snapshot()?.as_ref(), SHARED),
            Some((index, &visible))
        );
        assert_eq!(fs::read(&input_lock)?, b"another compactor");
        assert_eq!(lock.exists(), !published);
        if !published {
            assert_eq!(fs::read_to_string(&list)?, before);
            let ours = fs::read(&lock)?;
            let batch = [change(SHARED, Some(visible.clone()), direct(3))];
            assert!(
                recovered
                    .update(&batch, &[])
                    .is_err_and(|error| locked(&error))
            );
            assert_eq!(fs::read(&lock)?, ours);
            // The operator has confirmed the child is dead.
            fs::remove_file(&lock)?;
        }
        let next = recovered.update(&[change(SHARED, Some(visible), direct(3))], &[])?;
        assert_eq!(next, index + 1);
        assert_eq!(fs::read(&input_lock)?, b"another compactor");
        fs::remove_file(&input_lock)?;
        recovered.compact()?;
        recovered.prune()?;
        assert_eq!(
            value(recovered.snapshot()?.as_ref(), SHARED),
            Some((next, &direct(3)))
        );
        assert_eq!(fs::read_to_string(&list)?.lines().count(), 1);
        eprintln!("PASS: fresh stack recovered after {point}");
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions, any(unix, windows)))]
#[test]
fn superseded_child() -> TestResult {
    if let Some(root) = std::env::var_os("RGIT_REFTABLE_SUPERSEDED_DIR") {
        let stack = Stack::open(Path::new(&root), Hash::Sha1)?;
        match stack.update(&[change(SHARED, Some(direct(1)), direct(2))], &[]) {
            Ok(update) => println!("RESULT ok {update}"),
            Err(Error::Filesystem(rgit_core::Error::Other(error))) => {
                let uncertain = error
                    .downcast_ref::<rgit_core::write::RenameOutcomeUncertainError>()
                    .ok_or_else(|| format!("unexpected error: {error}"))?;
                assert!(uncertain.target().ends_with("reftable/tables.list"));
                assert_eq!(
                    uncertain.observed_content(),
                    Some(fs::read(Path::new(&root).join("reftable/tables.list"))?.as_slice())
                );
                println!("RESULT uncertain");
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// PWR-504 DST: the exact interleaving behind the
/// `concurrent_compaction_retains_or_supersedes_every_acknowledgment` CI
/// flake. A writer renames `tables.list.lock` over `tables.list` (releasing
/// the list lock) and pauses before it observes the target; a second writer
/// takes the free lock, appends (and compacts) over it, and publishes. The
/// first writer must acknowledge its update. Replacing the list with its
/// preimage at the same cut must instead preserve the uncertain outcome.
#[cfg(all(feature = "failpoints", debug_assertions, any(unix, windows)))]
#[test]
fn writer_superseded_between_list_rename_and_observation_is_acknowledged() -> TestResult {
    replace_paused_writer_list(Replacement::Compact)
}

#[cfg(all(feature = "failpoints", debug_assertions, any(unix, windows)))]
#[test]
fn writer_replaced_by_stale_list_reports_uncertain_outcome() -> TestResult {
    replace_paused_writer_list(Replacement::Stale)
}

#[cfg(all(feature = "failpoints", debug_assertions, any(unix, windows)))]
#[test]
fn writer_retained_in_successor_list_is_acknowledged() -> TestResult {
    replace_paused_writer_list(Replacement::Append)
}

#[cfg(all(feature = "failpoints", debug_assertions, any(unix, windows)))]
enum Replacement {
    Compact,
    Append,
    Stale,
}

#[cfg(all(feature = "failpoints", debug_assertions, any(unix, windows)))]
fn replace_paused_writer_list(replacement: Replacement) -> TestResult {
    use std::process::{Command, Stdio};

    let root = tempfile::tempdir()?;
    let control = tempfile::tempdir()?;
    fixture(root.path())?;
    let stack = Stack::open(root.path(), Hash::Sha1)?;
    stack.update(&[change(SHARED, None, direct(1))], &[])?;
    let dir = root.path().join("reftable");
    let list = dir.join("tables.list");
    let original = fs::read(&list)?;
    let ready = control.path().join("ready");
    let release = control.path().join("release");
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "reftable_lifecycle::superseded_child",
            "--nocapture",
        ])
        .env("RGIT_REFTABLE_SUPERSEDED_DIR", root.path())
        .env("RGIT_FAILPOINT", "lock.renamed-unverified:pause")
        .env("RGIT_FAILPOINT_READY", &ready)
        .env("RGIT_FAILPOINT_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        if Instant::now() > deadline || child.try_wait()?.is_some() {
            let _ = child.kill();
            let output = child.wait_with_output()?;
            return Err(format!(
                "child never paused after the list rename: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // The child's list is published and its lock released.
    assert!(!dir.join("tables.list.lock").exists());
    assert_eq!(
        value(stack.snapshot()?.as_ref(), SHARED),
        Some((2, &direct(2)))
    );
    let published = fs::read(&list)?;
    let stale = matches!(replacement, Replacement::Stale);
    if stale {
        let lock = dir.join("tables.list.lock");
        fs::write(&lock, &original)?;
        fs::rename(&lock, &list)?;
    } else {
        // A foreign input lock forces append without geometric compaction.
        let table = std::str::from_utf8(&published)?.trim_end();
        let input_lock = dir.join(format!("{table}.lock"));
        if matches!(replacement, Replacement::Append) {
            fs::write(&input_lock, b"foreign")?;
        }
        let successor = stack.update(
            &[
                change(SHARED, Some(direct(2)), direct(3)),
                change(b"refs/heads/successor", None, direct(4)),
            ],
            &[],
        )?;
        assert_eq!(successor, 3);
        let replaced = fs::read(&list)?;
        assert_ne!(published, replaced);
        if matches!(replacement, Replacement::Append) {
            assert!(replaced.starts_with(&published));
            assert_eq!(fs::read(&input_lock)?, b"foreign");
            fs::remove_file(input_lock)?;
        } else {
            assert_eq!(replaced.iter().filter(|&&b| b == b'\n').count(), 1);
        }
    }
    fs::write(&release, b"")?;
    let output = child.wait_with_output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected = if stale {
        "RESULT uncertain"
    } else {
        "RESULT ok 2"
    };
    assert!(
        output.status.success() && stdout.contains(expected),
        "expected {expected}: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    if stale {
        assert_eq!(fs::read(&list)?, original);
        return Ok(());
    }
    stack.compact()?;
    let table = stack.snapshot()?.ok_or("missing stack")?;
    assert_eq!(value(Some(&table), SHARED), Some((3, &direct(3))));
    assert_eq!(
        value(Some(&table), b"refs/heads/successor"),
        Some((3, &direct(4)))
    );
    assert_eq!(table.header.max, 3);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn mapped_compaction_child() -> TestResult {
    if let Some(root) = std::env::var_os("RGIT_REFTABLE_APFS_DIR") {
        let stack = Stack::open(Path::new(&root), Hash::Sha1)?;
        assert!(stack.compact()?);
        assert_eq!(
            value(stack.snapshot()?.as_ref(), SHARED),
            Some((1, &direct(7)))
        );
    }
    Ok(())
}

#[test]
fn native_apfs_live_mapping_and_final_unmap_are_compacted() -> TestResult {
    #[cfg(not(target_os = "macos"))]
    eprintln!("SKIP: reftable MAP_SHARED oracle requires native APFS");
    #[cfg(target_os = "macos")]
    for phase in ["live", "final-unmap"] {
        use std::process::Command;

        let root = tempfile::tempdir()?;
        let df = Command::new("df").arg("-P").arg(root.path()).output()?;
        assert!(df.status.success(), "df failed");
        let volumes = String::from_utf8(df.stdout)?;
        let device = volumes
            .lines()
            .nth(1)
            .and_then(|line| line.split_whitespace().next())
            .ok_or("missing fixture volume")?;
        let info = Command::new("/usr/sbin/diskutil")
            .args(["info", "-plist", device])
            .output()?;
        if !info.status.success()
            || !String::from_utf8(info.stdout)?.contains("<string>apfs</string>")
        {
            eprintln!("SKIP: reftable mmap fixture volume {device} is not APFS");
            return Ok(());
        }
        fixture(root.path())?;
        let stack = Stack::open(root.path(), Hash::Sha1)?;
        stack.update(&[change(SHARED, None, direct(1))], &[])?;
        let dir = root.path().join("reftable");
        let list = fs::read_to_string(dir.join("tables.list"))?;
        let base = dir.join(list.trim());
        let input_lock = dir.join(format!("{}.lock", list.trim()));
        fs::write(&input_lock, b"hold this layer for the mmap fixture")?;
        stack.update(&[change(b"refs/heads/other", None, direct(2))], &[])?;
        fs::remove_file(input_lock)?;
        let script = r"
import ctypes, mmap, os, subprocess, sys
path, phase, executable = sys.argv[1:]
libc = ctypes.CDLL('/usr/lib/libSystem.B.dylib', use_errno=True)
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int,
                      ctypes.c_int, ctypes.c_int, ctypes.c_int64]
libc.mmap.restype = ctypes.c_void_p
libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
before = os.stat(path)
fd = os.open(path, os.O_RDWR)
try:
    mapped = libc.mmap(None, before.st_size, mmap.PROT_READ | mmap.PROT_WRITE,
                       mmap.MAP_SHARED, fd, 0)
    assert mapped != ctypes.c_void_p(-1).value, ctypes.get_errno()
finally:
    os.close(fd)
original = ctypes.string_at(mapped, before.st_size)
key = bytes([1]) * 20
offset = original.find(key)
assert offset >= 0 and original.find(key, offset + 1) == -1
ctypes.memmove(mapped + offset, bytes([7]) * 20, 20)
if phase == 'final-unmap':
    assert libc.munmap(mapped, before.st_size) == 0
os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))
assert os.stat(path).st_mtime_ns == before.st_mtime_ns
subprocess.run([executable, '--exact', 'reftable_lifecycle::mapped_compaction_child'], check=True, timeout=30)
if phase == 'live':
    assert libc.munmap(mapped, before.st_size) == 0
";
        let status = Command::new("python3")
            .args(["-I", "-c", script])
            .arg(base)
            .arg(phase)
            .arg(std::env::current_exe()?)
            .env("RGIT_REFTABLE_APFS_DIR", root.path())
            .status()?;
        assert!(status.success(), "APFS {phase}: {status}");
        assert_eq!(
            value(stack.snapshot()?.as_ref(), SHARED),
            Some((1, &direct(7)))
        );
        eprintln!("PASS: APFS reftable compaction with {phase} MAP_SHARED and closed mapper fd");
    }
    Ok(())
}
