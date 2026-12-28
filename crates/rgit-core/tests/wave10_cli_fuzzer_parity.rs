//! Dots can name a directory, separate range endpoints or belong to a path.
use crate::common::{Result, git};
use rgit_core::{Repository, rev_list::is_range};

#[test]
fn range_syntax_and_worktree_directories() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        git(&root, &["init", "-qb", "main", "--object-format", hash])?;
        git(&root, &["commit", "--allow-empty", "-qm", "a..b"])?;
        let repo = Repository::discover_history(&root)?;
        for name in [b".".as_slice(), b".."] {
            assert!(repo.revision_path_exists(&root, name)?);
            assert!(repo.range_set(name)?.is_none());
        }
        assert!(!repo.revision_path_exists(&root, b"")?);
        assert!(!repo.revision_path_exists(&root, b"../outside")?);
        for name in [b"HEAD:a..b".as_slice(), b"HEAD^{/a..b}", b":/a..b", b""] {
            assert!(!is_range(name));
            assert!(repo.range_set(name)?.is_none());
        }
        for name in [b"HEAD..HEAD".as_slice(), b"..HEAD", b"HEAD..", b"..."] {
            assert!(is_range(name));
            let terms = repo.range_set(name)?.ok_or("missing revision range")?;
            assert!(terms.iter().any(|term| term.exclude));
            assert!(terms.iter().any(|term| !term.exclude));
        }
    }
    Ok(())
}
