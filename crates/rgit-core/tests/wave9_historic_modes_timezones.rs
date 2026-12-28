//! Object readers must keep validating framing, paths and types on the historic mode path.
use crate::common::{Result, git};
use rgit_core::{BStr, Error, Repository};
use rgit_kernel::KernelError;
use std::fs;

#[test]
fn historic_modes_are_bounded_by_type_and_path_validation() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-q", "--object-format", hash])?;
        let repo = Repository::discover(root)?;
        let entry = |prefix: &[u8]| {
            let mut row = prefix.to_vec();
            row.push(0);
            row.extend_from_slice(&[1; 32][..repo.object_hash().byte_len()]);
            row
        };
        let tree = |raw: &[u8]| -> Result<String> {
            fs::write(root.join("raw"), raw)?;
            let id = git(
                root,
                &["hash-object", "-w", "--literally", "-t", "tree", "raw"],
            )?;
            Ok(String::from_utf8(id.stdout)?.trim().to_owned())
        };
        let mut rows = Vec::new();
        for prefix in ["0100655 a", "0100750 b", "0120000 c", "0160000 d"] {
            rows.extend(entry(prefix.as_bytes()));
        }
        let entries = repo.tree_entries(BStr::new(&tree(&rows)?))?;
        assert_eq!(
            entries.iter().map(|e| e.mode).collect::<Vec<_>>(),
            [0o100644, 0o100755, 0o120000, 0o160000]
        );

        for mode in [
            "",
            "0",
            "010644",
            "20600",
            "60644",
            "140000",
            "100888",
            "10x664",
            "+100644",
            "2100644",
            "777777777777777777777",
        ] {
            let id = tree(&entry(format!("{mode} path").as_bytes()))?;
            assert!(
                matches!(
                    repo.tree_entries(BStr::new(&id)),
                    Err(Error::Kernel(KernelError::InvalidTreeMode))
                ),
                "{mode}"
            );
        }
        for raw in [
            entry(b"0100644 .."),
            entry(b"0100644 .git"),
            entry(b"0100644 a/b"),
            [entry(b"0100644 b"), entry(b"0100644 a")].concat(),
            [entry(b"0100644 a"), entry(b"040000 a")].concat(),
            b"0100644 a\0short".to_vec(),
        ] {
            assert!(
                repo.tree_entries(BStr::new(&tree(&raw)?)).is_err(),
                "{raw:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn malformed_commit_zones_do_not_change_seconds_or_raw_identities() -> Result {
    use rgit_core::{
        log_show::{Commit, Person},
        store::HashKind,
    };
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let tree = "ab".repeat(hash.byte_len());
        for zone in [
            " +051800",
            " +05300",
            " -00000",
            " +9999",
            " -053",
            " +01:30",
            " +",
            " UTC",
            "",
            " +1234567890123456789",
        ] {
            let author = format!("Old <a@b.c> 1312735823{zone}");
            let committer = format!("New <c@d.e> 1312735824{zone}");
            let raw = format!("tree {tree}\nauthor {author}\ncommitter {committer}\n\nbody\n");
            let commit = Commit::parse(raw.as_bytes(), hash)?;
            assert_eq!(commit.author.raw, author.as_bytes());
            assert_eq!(commit.committer.raw, committer.as_bytes());
            assert_eq!(commit.author.seconds, 1312735823);
            assert_eq!(commit.committer.seconds, 1312735824);
            assert_eq!(commit.message, b"body\n");
            assert_eq!(Person::parse(author.as_bytes()).is_ok(), zone == " +9999");
        }
        for bad in ["missing email 42 +0000", "Bad <a@b.c> broken +0000"] {
            let raw = format!("tree {tree}\nauthor {bad}\ncommitter B <b@b.c> 35 +0000\n\nbody\n");
            assert!(Commit::parse(raw.as_bytes(), hash).is_err());
        }
    }
    Ok(())
}
