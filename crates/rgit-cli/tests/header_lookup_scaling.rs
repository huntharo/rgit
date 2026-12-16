//! Metadata work depends on distinct object names, independent of payload size.
use crate::support::{Result, fixture, git, in_process, same};
use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
use std::{fs, process::Command};

#[test]
fn ref_metadata_scales_with_distinct_ids() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = fixture(hash)?;
        let root = temp.path();
        let mut small = 0;
        for n in [10, 100] {
            for i in 0..n {
                fs::write(
                    root.join(format!("blob{i}")),
                    format!("{}-{i}", "a".repeat(4096)),
                )?;
            }
            git(root, &["add", "."])?;
            git(root, &["commit", "-m", "blobs"])?;
            let listing = String::from_utf8(git(root, &["ls-tree", "HEAD"])?.stdout)?;
            let dir = root.join(".git/refs/perf");
            fs::create_dir_all(&dir)?;
            for line in listing.lines().filter(|line| line.contains("\tblob")) {
                let mut fields = line.split_whitespace();
                let id = fields.nth(2).ok_or("object ID")?;
                let name = fields.next().ok_or("name")?;
                for alias in ["a", "b"] {
                    fs::write(dir.join(format!("{alias}{name}")), format!("{id}\n"))?;
                }
            }
            git(root, &["repack", "-ad"])?;
            git(root, &["multi-pack-index", "write"])?;
            git(root, &["pack-refs", "--all"])?;
            reset_hotpath_counters();
            same(
                root,
                &["for-each-ref", "--format=%(objectname)", "refs/perf"],
            )?;
            let w = hotpath_counters();
            assert_eq!((w.header_lookups, w.pack_record_reads), (0, 0));
            reset_hotpath_counters();
            same(
                root,
                &[
                    "for-each-ref",
                    "--sort=objectsize",
                    "--format=%(objecttype) %(objectsize) %(raw:size) %(refname)",
                    "refs/perf",
                ],
            )?;
            let w = hotpath_counters();
            assert_eq!(w.header_lookups, n);
            assert_eq!((w.pack_record_reads, w.loose_header_probes), (0, 0));
            assert_eq!(w.pack_catalog_opens, 1);
            assert!(w.pack_headers >= n && w.pack_headers <= n * 2, "{w:?}");
            assert!(w.delta_header_bytes > 0 && w.delta_header_bytes <= 20 * w.pack_headers);
            if small > 0 {
                assert!(w.pack_headers <= small * 12, "{small} -> {w:?}");
            }
            small = w.pack_headers;
        }
    }
    Ok(())
}

#[test]
fn tag_peels_and_body_fields_read_only_needed_records() -> Result {
    let temp = fixture("sha1")?;
    let root = temp.path();
    git(root, &["repack", "-ad"])?;
    for packed in [false, true] {
        if packed {
            git(root, &["pack-refs", "--all"])?;
        }
        reset_hotpath_counters();
        same(
            root,
            &[
                "for-each-ref",
                "--format=%(objecttype) %(*objectname) %(*objecttype) %(*objectsize)",
            ],
        )?;
        let w = hotpath_counters();
        assert_eq!(w.pack_record_reads, usize::from(!packed), "{w:?}");
        reset_hotpath_counters();
        same(
            root,
            &[
                "for-each-ref",
                "--format=%(subject) %(*subject) %(contents)",
            ],
        )?;
        assert!(hotpath_counters().pack_record_reads >= 2);
    }
    Ok(())
}

#[test]
fn cat_file_metadata_skips_payload_reads() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = fixture(hash)?;
        let root = temp.path();
        let id = String::from_utf8(git(root, &["rev-parse", "HEAD:file.txt"])?.stdout)?;
        for packed in [false, true] {
            if packed {
                git(root, &["repack", "-ad"])?;
            }
            reset_hotpath_counters();
            same(root, &["cat-file", "-s", id.trim()])?;
            same(root, &["cat-file", "-t", "HEAD"])?;
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
            cmd.current_dir(root)
                .args(["cat-file", "--batch-check"])
                .env("GIT_CONFIG_GLOBAL", root.join("no-config"))
                .env("GIT_CONFIG_NOSYSTEM", "1");
            let out = in_process(&cmd, id.as_bytes())?;
            assert!(out.status.success());
            assert_eq!(out.stdout, format!("{} blob 15\n", id.trim()).as_bytes());
            let w = hotpath_counters();
            assert_eq!(w.header_lookups, 3, "{w:?}");
            assert_eq!(w.pack_record_reads, 0, "{w:?}");
            assert_eq!(w.loose_header_probes, if packed { 0 } else { 3 });
        }
    }
    Ok(())
}
