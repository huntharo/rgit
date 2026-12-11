//! Count bytes written by packed-files to reftable migration.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;
#[allow(unused_imports)]
use crate::wave6_support;

use std::fs;

use support::{Result, git};
use wave6_support::{Driver, init, success};

#[test]
fn packed_files_migration_emits_subquadratic_reftable_bytes() -> Result {
    let probe = tempfile::tempdir()?;
    if !init(probe.path(), "sha1", "reftable")? {
        return Ok(());
    }
    for hash in ["sha1", "sha256"] {
        let mut previous = None;
        for count in [10, 100, 1_000] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, "files")?;
            let id = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
            let refs = (0..count)
                .map(|index| format!("{} refs/tags/sample-{index:04}\n", id.trim_end()))
                .collect::<String>();
            fs::write(root.join(".git/packed-refs"), refs)?;
            let expected = git(root, &["show-ref"])?.stdout;
            success(
                Driver::Rgit,
                root,
                &["refs", "migrate", "--ref-format=reftable"],
                b"",
            )?;
            assert_eq!(git(root, &["show-ref"])?.stdout, expected);
            assert_eq!(expected.split_inclusive(|&b| b == b'\n').count(), count + 1);
            let dir = root.join(".git/reftable");
            let mut written = 0;
            for name in fs::read_to_string(dir.join("tables.list"))?.lines() {
                written += fs::metadata(dir.join(name))?.len();
            }
            eprintln!("{hash} {count} packed refs: {written} reftable bytes written");
            if let Some(previous) = previous {
                assert!(
                    written <= previous * 12,
                    "{count}: {previous} -> {written} bytes"
                );
            }
            previous = Some(written);
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}
