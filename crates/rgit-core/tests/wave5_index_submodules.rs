//! Index-to-tree projection and publication boundaries.
use crate::common::{Result, fsck, git};
use rgit_core::{
    BStr, Error, Repository,
    write::{CommitRequest, LocalRepository, Signature, SwitchTarget},
};
use std::{fs, path::Path};

const FORMATS: [&str; 2] = ["sha1", "sha256"];

#[test]
fn unsafe_prefixes_fail_before_index_refresh() -> Result {
    for format in FORMATS {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", format],
        )?;
        fs::write(root.join("file"), b"content")?;
        git(root, &["add", "file"])?;
        let before = fs::read(root.join(".git/index"))?;
        let repo = Repository::discover(root)?;
        for prefix in [b".".as_slice(), b"..", b".git", b"sub/../x", b"x\0y"] {
            assert!(matches!(
                repo.write_tree(false, Some(prefix)),
                Err(Error::InvalidPath(_))
            ));
        }
        assert_eq!(fs::read(root.join(".git/index"))?, before);
    }
    Ok(())
}

fn request(allow_empty: bool) -> CommitRequest {
    let identity = Signature {
        name: b"Test".to_vec(),
        email: b"test@example.invalid".to_vec(),
        seconds: 1_767_225_600,
        offset_minutes: 0,
    };
    CommitRequest {
        message: b"snapshot\n".to_vec(),
        author: identity.clone(),
        committer: identity,
        allow_empty,
    }
}

fn staged(root: &Path, format: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", format])?;
    fs::create_dir_all(root.join("pending/deep"))?;
    for path in ["assume", "skip", "ordinary", "pending/deep/ita"] {
        fs::write(root.join(path), path)?;
    }
    git(root, &["add", "assume", "skip", "ordinary"])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["update-index", "--assume-unchanged", "assume"])?;
    git(root, &["update-index", "--skip-worktree", "skip"])?;
    git(root, &["add", "-N", "pending/deep/ita"])?;
    Ok(())
}

fn pin(root: &Path, format: &str) -> Result {
    // No such object in this repository. A gitlink must not be opened as a blob.
    let oid = "1".repeat(if format == "sha1" { 40 } else { 64 });
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{oid},deps/sub"),
        ],
    )?;
    Ok(())
}

#[test]
fn index_model_preserves_flags_and_projects_only_staged_leaves() -> Result {
    for format in FORMATS {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        staged(root, format)?;
        git(root, &["update-index", "--index-version=4"])?;
        let repo = Repository::discover(root)?;
        let local = LocalRepository::discover(root)?;
        let mut model = repo.index_entries()?;
        assert!(matches!(
            repo.commit(&request(false)),
            Err(Error::NothingToCommit)
        ));
        let base = git(root, &["rev-parse", "HEAD^{tree}"])?.stdout;
        let snapshot = repo.commit(&request(true))?;
        assert_eq!(format!("{}\n", snapshot.tree).as_bytes(), base);
        assert_eq!(repo.index_entries()?, model);
        let image = fs::read(root.join(".git/index"))?;
        assert!(image.windows(9).any(|s| s == b"pending\0-"));
        for (from, to) in [
            ("assume", "assumed"),
            ("skip", "skipped"),
            ("ordinary", "renamed"),
            ("pending/deep/ita", "pending/deep/later"),
        ] {
            local.move_path(from.as_bytes(), to.as_bytes(), false)?;
            model
                .iter_mut()
                .find(|row| row.path == from.as_bytes())
                .ok_or("model path")?
                .path = to.as_bytes().to_vec();
            model.sort_by(|a, b| a.path.cmp(&b.path));
            assert_eq!(repo.index_entries()?, model, "{from} -> {to}");
        }
        local.remove_paths(&[b"renamed".to_vec()], true, false, false)?;
        model.retain(|row| row.path != b"renamed");
        local.switch(SwitchTarget::New {
            name: b"next",
            start: b"HEAD",
        })?;
        assert_eq!(repo.index_entries()?, model);
        pin(root, format)?;
        let mixed = repo.index_entries()?;
        let outcome = repo.commit(&request(false))?;
        assert_eq!(repo.index_entries()?, mixed);
        let rows = repo.tree_entries(BStr::new(b"HEAD"))?;
        assert_eq!(rows.len(), mixed.len() - 1);
        for (leaf, row) in rows.iter().zip(mixed.iter().filter(|e| !e.intent_to_add)) {
            assert_eq!(
                (&leaf.path, leaf.mode, leaf.id),
                (&row.path, row.mode, row.id)
            );
        }
        assert_eq!(
            git(root, &["write-tree"])?.stdout,
            format!("{}\n", outcome.tree).as_bytes()
        );
        fsck(root)?;
        // An invalid parent may retain valid children. Replacing the intent
        // row must change the root and keep the sibling gitlink intact.
        git(root, &["add", "pending/deep/later"])?;
        let next = repo.commit(&request(false))?;
        assert_ne!(next.tree, outcome.tree);
        assert_eq!(
            git(root, &["show", "HEAD:pending/deep/later"])?.stdout,
            b"pending/deep/ita"
        );
        assert_eq!(
            git(root, &["rev-parse", "HEAD:deps/sub"])?.stdout,
            git(root, &["rev-parse", "HEAD^:deps/sub"])?.stdout
        );
        fsck(root)?;
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn prepublication_failures_preserve_special_rows_and_refs() -> Result {
    const DIR: &str = "RGIT_WAVE5_INDEX_DIR";
    if let Some(dir) = std::env::var_os(DIR) {
        let root = Path::new(&dir);
        let local = LocalRepository::discover(root)?;
        let spec = std::env::var("RGIT_FAILPOINT")?;
        let (cut, _) = spec.split_once(':').ok_or("missing cut")?;
        let result = match cut {
            "mv.before-worktree" => local.move_path(b"ordinary", b"moved", false),
            "rm.before-worktree" => local
                .remove_paths(&[b"ordinary".to_vec()], false, false, false)
                .map(drop),
            "switch.before-worktree" => local.switch(SwitchTarget::New {
                name: b"other",
                start: b"HEAD",
            }),
            "commit.objects-written" => Repository::discover(root)?
                .commit(&request(false))
                .map(drop),
            _ => return Err("unexpected cut".into()),
        };
        assert!(
            matches!(result, Err(Error::Injected(point)) if point == cut),
            "{result:?}"
        );
        fs::write(root.join("reached"), cut)?;
        return Ok(());
    }
    for format in FORMATS {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        staged(root, format)?;
        pin(root, format)?;
        let index = fs::read(root.join(".git/index"))?;
        let head = git(root, &["rev-parse", "HEAD"])?.stdout;
        for cut in [
            "mv.before-worktree",
            "rm.before-worktree",
            "switch.before-worktree",
            "commit.objects-written",
        ] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "wave5_index_submodules::prepublication_failures_preserve_special_rows_and_refs"])
                .env(DIR, root)
                .env("RGIT_FAILPOINT", format!("{cut}:error"))
                .output()?;
            assert!(output.status.success(), "{cut}: {output:?}");
            assert_eq!(fs::read_to_string(root.join("reached"))?, cut);
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, head);
            assert_eq!(fs::read(root.join("ordinary"))?, b"ordinary");
            assert!(!root.join(".git/index.lock").exists());
            assert!(!root.join(".git/refs/heads/other").exists());
            fsck(root)?;
        }
        Repository::discover(root)?.commit(&request(false))?;
        fsck(root)?;
    }
    Ok(())
}

#[test]
fn submodule_preflight_checks_final_protocol_before_creating_directories() -> Result {
    use rgit_core::{transport::Options, write::SubmoduleAdd};
    for format in FORMATS {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        staged(root, format)?;
        git(root, &["config", "protocol.file.allow", "always"])?;
        let repo = Repository::discover(root)?;
        let index = fs::read(root.join(".git/index"))?;
        let config = fs::read(root.join(".git/config"))?;
        for (remote, setting) in [
            ("file:///C:/unused", "protocol.file.allow=user"),
            ("file:///C:/unused", "protocol.file.allow=never"),
            ("file://remote.example/repo", "protocol.file.allow=always"),
            ("file:///C:/bad%00path", "protocol.file.allow=always"),
            (
                "https://example.invalid/path",
                "url.file:///C:/unused.insteadOf=https://example.invalid/",
            ),
        ] {
            let transport = Options {
                directory: Some(root.to_owned()),
                config_overrides: Some(vec![setting.into()]),
                ..Default::default()
            };
            let result = repo.submodule_add(
                remote.as_bytes(),
                b"deps/sub",
                SubmoduleAdd::default(),
                &transport,
            );
            assert!(result.is_err(), "{remote}, {setting}");
            for path in ["deps", ".git/modules", ".gitmodules", ".git/index.lock"] {
                assert!(!root.join(path).exists(), "{path}");
            }
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert_eq!(fs::read(root.join(".git/config"))?, config);
        }
    }
    Ok(())
}

#[test]
fn null_gitlink_is_refused_before_writing_even_with_missing_ok() -> Result {
    for format in FORMATS {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", format])?;
        pin(root, format)?;
        let repo = Repository::discover(root)?;
        let index = root.join(".git/index");
        let mut bytes = fs::read(&index)?;
        // Replace only the first row's ID and use the omitted-checksum marker.
        let width = repo.object_hash().byte_len();
        let end = bytes.len() - width;
        let id = &mut bytes[12 + 40..12 + 40 + width];
        assert!(id.iter().all(|&b| b == 0x11));
        id.fill(0);
        bytes[end..].fill(0);
        fs::write(&index, &bytes)?;
        let before = git(root, &["count-objects"])?.stdout;
        for missing_ok in [false, true] {
            let error = repo
                .write_tree(missing_ok, None)
                .err()
                .ok_or("accepted null gitlink")?;
            assert!(error.to_string().contains("null gitlink"));
        }
        let error = repo
            .commit(&request(true))
            .err()
            .ok_or("accepted null gitlink")?;
        assert!(error.to_string().contains("null gitlink"));
        assert_eq!(git(root, &["count-objects"])?.stdout, before);
        assert_eq!(fs::read(index)?, bytes);
        assert!(!root.join(".git/refs/heads/main").exists());
    }
    Ok(())
}

#[test]
fn intent_ancestors_never_invalidate_cached_gitlink_siblings() -> Result {
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
    for n in [16, 32, 64] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        staged(root, "sha256")?;
        for j in 0..n {
            let cold = root.join(format!("cold/d{j}"));
            fs::create_dir_all(&cold)?;
            fs::write(cold.join("leaf"), j.to_string())?;
            fs::write(root.join(format!("pending/deep/f{j}")), "pending")?;
        }
        git(root, &["add", "cold"])?;
        git(root, &["add", "-N", "pending"])?;
        pin(root, "sha256")?;
        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let commit = repo.commit(&request(false))?;
        let cold = hotpath_counters();
        assert!((n..=n + 4).contains(&cold.tree_hashes), "{n} {cold:?}");
        for _ in 0..2 {
            reset_hotpath_counters();
            assert_eq!(repo.write_tree_from_index()?, commit.tree);
            let work = hotpath_counters();
            // Only the root contains staged leaves and an invalid child.
            // The all-intent subtree has no object to hash.
            assert_eq!(work.tree_hashes, 1, "{n} {work:?}");
            assert_eq!(work.tree_writes, 0, "{n} {work:?}");
        }
        git(root, &["add", "pending/deep/f0"])?;
        reset_hotpath_counters();
        let changed = repo.write_tree_from_index()?;
        let work = hotpath_counters();
        assert_ne!(changed, commit.tree);
        assert_eq!(work.tree_hashes, 3, "{n} {work:?}");
        assert_eq!(
            git(root, &["write-tree"])?.stdout,
            format!("{changed}\n").as_bytes()
        );
        fsck(root)?;
    }
    Ok(())
}
