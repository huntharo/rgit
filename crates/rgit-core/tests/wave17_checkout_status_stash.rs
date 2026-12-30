//! Operation budgets for checkout recovery images and ignored-directory walks.
use crate::common::{Result, git};
use rgit_core::diff_plumbing::measure_worktree_io;
use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
use rgit_core::write::{LocalRepository, SwitchTarget};
use rgit_core::{Repository, UntrackedMode};
use std::fs;

#[test]
fn packed_lf_checkout_reuses_verified_targets_in_the_journal() -> Result {
    let mut work = Vec::new();
    for n in [256, 512, 1024] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-qb", "main"])?;
        git(root, &["config", "core.autocrlf", "false"])?;
        git(root, &["config", "core.eol", "lf"])?;
        fs::write(
            root.join(".gitattributes"),
            b"* text=auto\n*.cmd eol=crlf\n**/*.json linguist-language=jsonc\n",
        )?;
        fs::write(root.join("run.cmd"), b"echo ok\n")?;
        let dir = root.join("src/vs/workbench/services");
        fs::create_dir_all(&dir)?;
        for i in 0..n {
            fs::write(
                dir.join(format!("{i}.ts")),
                format!("export default {i};\n"),
            )?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["gc", "-q"])?;
        fs::remove_dir_all(root.join("src"))?;
        for name in [".gitattributes", "run.cmd", ".git/index"] {
            fs::remove_file(root.join(name))?;
        }
        let repo = LocalRepository::discover(root)?;
        reset_hotpath_counters();
        let (result, io) =
            measure_worktree_io(|| repo.checkout(SwitchTarget::Existing(b"main"), true));
        result?;
        let counts = hotpath_counters();
        eprintln!(
            "n={n} catalogs={} reads={} {io:?}",
            counts.pack_catalog_opens, counts.odb_blob_reads
        );
        assert!(
            counts.odb_blob_reads < 32 && counts.pack_catalog_opens < 32,
            "{counts:?}"
        );
        work.push(io.lstats + io.dir_opens + io.file_opens + counts.pack_record_reads);
        assert_eq!(fs::read(root.join("run.cmd"))?, b"echo ok\r\n");
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
        assert_eq!(fs::read_dir(dir)?.count(), n);
    }
    assert!(work[0] > 0 && work[2] <= 5 * work[0], "{work:?}");
    Ok(())
}

#[test]
fn ignored_tree_size_does_not_affect_status_opens() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join(".gitignore"), b"/target/\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    let repo = Repository::discover(root)?;
    let mut previous = 0;
    let mut opens = Vec::new();
    for n in [64, 128, 256] {
        for i in previous..n {
            let dir = root.join(format!("target/{i}"));
            fs::create_dir_all(&dir)?;
            for j in 0..40 {
                fs::write(dir.join(j.to_string()), [])?;
            }
        }
        previous = n;
        let (rows, io) = measure_worktree_io(|| repo.status(UntrackedMode::Normal));
        assert!(rows?.is_empty());
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
        eprintln!("ignored files={} {io:?}", n * 40);
        opens.push(io.dir_opens);
    }
    assert!(opens[0] < 32 && opens[2] <= opens[0] + 1, "{opens:?}");
    Ok(())
}
