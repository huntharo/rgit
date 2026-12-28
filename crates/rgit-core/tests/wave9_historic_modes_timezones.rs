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
