#[allow(unused_imports)]
use crate::support;

use std::fs;

use support::{Result, git, rgit};

#[test]
fn offset_delta_packs_are_smaller_and_pass_c_git_verify_and_index_pack() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        let source = root.join("source");
        git(
            root,
            &["init", "-b", "main", "--object-format", hash, "source"],
        )?;
        let mut seed = 1u64;
        let base = (0..8192)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                format!("{seed:016x}\n")
            })
            .collect::<String>()
            .into_bytes();
        for revision in 0..16u8 {
            let mut data = base.clone();
            data[512..516].copy_from_slice(format!("{revision:04x}").as_bytes());
            fs::write(source.join("history"), &data)?;
            git(&source, &["add", "history"])?;
            git(&source, &["commit", "-m", &format!("revision {revision}")])?;
        }
        let plain = root.join("full");
        let id = String::from_utf8(
            git(
                &source,
                &[
                    "pack-objects",
                    "--window=0",
                    plain.to_str().ok_or("plain path")?,
                    "--all",
                ],
            )?
            .stdout,
        )?;
        let baseline = fs::metadata(root.join(format!("full-{}.pack", id.trim())))?.len();
        let output = rgit(&source, &["repack", "-a", "-d", "--write-midx"])?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let dir = source.join(".git/objects/pack");
        let index = fs::read_dir(&dir)?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .find(|path| path.extension().is_some_and(|ext| ext == "idx"))
            .ok_or("repack index")?;
        let packed = index.with_extension("pack");
        let compressed = fs::metadata(&packed)?.len();
        eprintln!("{hash}: raw-object pack {baseline} bytes, OFS_DELTA pack {compressed} bytes");
        assert!(compressed * 3 < baseline);
        let verify = git(
            &source,
            &["verify-pack", "-v", index.to_str().ok_or("index path")?],
        )?;
        assert!(String::from_utf8(verify.stdout)?.contains("chain length"));
        let copy = root.join("strict.pack");
        fs::copy(&packed, &copy)?;
        git(
            &source,
            &["index-pack", "--strict", copy.to_str().ok_or("copy path")?],
        )?;
        git(&source, &["fsck", "--strict"])?;
        let output = rgit(&source, &["bundle", "create", "history.bundle", "--all"])?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        git(&source, &["bundle", "verify", "history.bundle"])?;
        git(root, &["clone", "source/history.bundle", "from-bundle"])?;
        git(&root.join("from-bundle"), &["fsck", "--strict"])?;
    }
    Ok(())
}
