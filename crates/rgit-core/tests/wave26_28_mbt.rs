//! PWR-616. A replayable stream drives actual repositories. Compare against
//! a map of accepted edits and independent reads from C Git.
use crate::common::{Result, fsck, git};
use rgit_core::{
    ObjectId, Repository,
    write::{RefAction, RefEdit, RefExpectation, RefLog, Signature},
};
use std::{collections::BTreeMap, fs, path::Path};

struct Seed(u64);
impl Seed {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
}

fn runs(min: usize) -> usize {
    std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(min)
        .max(min)
}

fn init(root: &Path, hash: &str, backend: &str) -> Result {
    git(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            backend,
        ],
    )?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(())
}

fn commit(root: &Path, label: &str) -> Result<ObjectId> {
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", label])?;
    Ok(ObjectId::from_hex(
        git(root, &["rev-parse", "HEAD"])?.stdout.trim_ascii(),
    )?)
}

#[test]
fn seeded_ref_transactions_follow_only_committed_cas_edits() -> Result {
    let log = RefLog {
        committer: Signature {
            name: b"Test".to_vec(),
            email: b"test@example.invalid".to_vec(),
            seconds: 1767225600,
            offset_minutes: 0,
        },
        message: b"audit".to_vec(),
    };
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            init(root, hash, backend)?;
            fs::write(root.join("tracked"), b"first\n")?;
            let a = commit(root, "first")?;
            fs::write(root.join("tracked"), b"second\n")?;
            let b = commit(root, "second")?;
            let mut model = BTreeMap::new();
            for step in 0..runs(16) {
                let seed = 616000 + step as u64;
                let mut rng = Seed(seed);
                let name = format!("refs/heads/test-{}", rng.next() % 4);
                let old = model.get(&name).copied();
                let new = if old == Some(a) { b } else { a };
                let stale = rng.next().is_multiple_of(4);
                let accept = !rng.next().is_multiple_of(4);
                let delete = old.is_some() && rng.next().is_multiple_of(3);
                let edit = RefEdit {
                    name: name.as_bytes().to_vec(),
                    action: if delete {
                        RefAction::Delete
                    } else {
                        RefAction::Set(new)
                    },
                    expected: if stale {
                        RefExpectation::MustEqual(new)
                    } else {
                        old.map_or(RefExpectation::MustNotExist, RefExpectation::MustEqual)
                    },
                };
                let repo = Repository::discover_history(root)?;
                let result = repo.edit_refs(&[edit], &log, || Ok(accept));
                let label = format!("{hash}/{backend} seed={seed} step={step}");
                if stale {
                    assert!(result.is_err(), "{label}");
                } else {
                    assert_eq!(result?, accept, "{label}");
                    if accept {
                        if delete {
                            model.remove(&name);
                        } else {
                            model.insert(name, new);
                        }
                    }
                }
                assert!(
                    Repository::discover_history(root)?.verify_refs(false)?.0,
                    "{label}"
                );
                let expected = model
                    .iter()
                    .map(|(name, id)| format!("{name} {id}\n"))
                    .collect::<String>();
                let actual = git(
                    root,
                    &[
                        "for-each-ref",
                        "--format=%(refname) %(objectname)",
                        "refs/heads/test-*",
                    ],
                )?;
                assert_eq!(String::from_utf8(actual.stdout)?, expected, "{label}");
            }
            fsck(root)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use rgit_core::UntrackedMode;
    use std::{
        fs::{File, FileTimes},
        os::{fd::AsFd, unix::fs::PermissionsExt},
        time::{Duration, UNIX_EPOCH},
    };

    fn edit(root: &Path, bytes: &[u8]) -> Result {
        let path = root.join("tracked");
        fs::write(&path, bytes)?;
        File::options().write(true).open(path)?.set_times(
            FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1500000000)),
        )?;
        Ok(())
    }

    fn inspect(root: &Path, dirty: bool, seed: u64) -> Result {
        let rows = Repository::discover_history(root)?.status(UntrackedMode::None)?;
        let model = if dirty {
            vec![rgit_core::StatusEntry {
                path: b"tracked".to_vec(),
                index: b' ',
                worktree: b'M',
            }]
        } else {
            vec![]
        };
        assert_eq!(rows, model, "seed={seed}");
        Ok(())
    }

    #[test]
    fn seeded_generation_corruption_never_hides_or_caches_an_edit() -> Result {
        for hash in ["sha1", "sha256"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            if !rgit_fs_macos::is_apfs(File::open(root)?.as_fd())? {
                eprintln!("SKIP generation oracle requires APFS");
                return Ok(());
            }
            init(root, hash, "files")?;
            let clean = b"baseline";
            edit(root, clean)?;
            commit(root, "baseline")?;
            let index = fs::read(root.join(".git/index"))?;
            let cache = root.join(".git/rgit-apfs-gen");
            // A clean stat match needs no baseline. Change ctime on both
            // copies so the first inspection verifies the indexed bytes.
            edit(root, clean)?;
            inspect(root, false, 0)?;
            let original = fs::read(&cache)?;
            let other = tempfile::tempdir()?;
            init(other.path(), hash, "files")?;
            edit(other.path(), clean)?;
            commit(other.path(), "other")?;
            edit(other.path(), clean)?;
            inspect(other.path(), false, 0)?;
            let foreign = fs::read(other.path().join(".git/rgit-apfs-gen"))?;
            assert_ne!(original, foreign);
            for step in 0..runs(32) {
                let seed = 0x6160 + step as u64;
                let mut rng = Seed(seed);
                let mut bad = fs::read(&cache)?;
                let pos = rng.next() as usize % bad.len();
                match step % 8 {
                    0 => bad[pos] ^= 1 << (rng.next() % 8),
                    1 => bad.truncate(pos),
                    2 => bad.extend_from_slice(&rng.next().to_le_bytes()),
                    3 => bad[0] ^= 0xff,
                    4 => bad[4] = 0,
                    5 => bad[5] ^= 52,
                    6 => bad.clone_from(&foreign),
                    _ => bad.clone_from(&original),
                }
                fs::write(&cache, &bad)?;
                edit(root, &rng.next().to_le_bytes())?;
                inspect(root, true, seed)?;
                inspect(root, true, seed)?;
                assert_eq!(fs::read(&cache)?, bad, "dirty baseline seeded at {seed}");
                edit(root, clean)?;
                inspect(root, false, seed)?;
                assert_ne!(
                    fs::read(&cache)?,
                    bad,
                    "baseline was not repaired at {seed}"
                );
            }
            // Readers racing to reseed the same missing image must converge.
            fs::remove_file(&cache)?;
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        start.wait();
                        assert!(inspect(root, false, 1).is_ok());
                    });
                }
            });
            let winner = fs::read(&cache)?;
            fs::remove_file(&cache)?;
            inspect(root, false, 2)?;
            assert_eq!(fs::read(&cache)?, winner);
            fs::remove_file(&cache)?;
            let dir = root.join(".git");
            let saved = fs::metadata(&dir)?.permissions();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o555))?;
            let writable = File::create(dir.join("probe")).is_ok();
            let result = (|| -> Result {
                inspect(root, false, 3)?;
                edit(root, b"modified")?;
                inspect(root, true, 4)
            })();
            fs::set_permissions(&dir, saved)?;
            result?;
            if writable {
                eprintln!("SKIP privileged writer bypassed mode 0555");
            } else {
                assert!(!cache.exists());
            }
            assert_eq!(fs::read(root.join(".git/index"))?, index);
        }
        Ok(())
    }
}
