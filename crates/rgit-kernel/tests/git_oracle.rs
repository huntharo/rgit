//! C Git serves only as a command-line fixture generator and independent oracle.

use rgit_kernel::index::{self, Version};
use rgit_kernel::oid::{HashKind, Oid};
use rgit_kernel::refname::validate_refname;
use rgit_kernel::tree::{self, TreeMode};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new(format: &str) -> Result<Self, String> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "rgit-kernel-oracle-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&path).map_err(|e| e.to_string())?;
        let fixture = Self(path);
        fixture.git(&["init", "--quiet", "--object-format", format], b"")?;
        Ok(fixture)
    }

    fn git(&self, args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
        successful(run_git(&self.0, args, input)?)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_git(dir: &Path, args: &[&str], input: &[u8]) -> Result<Output, String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git {args:?}: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(input)
        .map_err(|e| e.to_string())?;
    child.wait_with_output().map_err(|e| e.to_string())
}

fn successful(output: Output) -> Result<Vec<u8>, String> {
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

fn checked<T>(result: Result<T, rgit_kernel::KernelError>) -> Result<T, String> {
    result.map_err(|e| format!("{e:?}"))
}

#[test]
fn ref_validation_matches_check_ref_format() -> Result<(), String> {
    let fixture = Fixture::new("sha1")?;
    for name in [
        "refs/heads/main",
        "foo/bar",
        "a/name.locked",
        "a/x./b",
        "a/name.LOCK",
        "a/café",
        "a/x@y",
        "a/x{y",
        "a/bracket]",
        "",
        "HEAD",
        "@",
        "a//b",
        "/a/b",
        "a/b/",
        "a/.x",
        "a/x.lock/y",
        "a/x.",
        "a/x..y",
        "a/x@{y",
        "a/x y",
        "a/x~y",
        "a/x^y",
        "a/x:y",
        "a/x?y",
        "a/x*y",
        "a/x[y",
        "a/x\\y",
        "a/x\t",
        "a/x\u{7f}",
    ] {
        let output = run_git(&fixture.0, &["check-ref-format", name], b"")?;
        assert!(matches!(output.status.code(), Some(0 | 1)), "{output:?}");
        assert_eq!(
            validate_refname(name.as_bytes()).is_ok(),
            output.status.success(),
            "{name:?}"
        );
    }
    Ok(())
}

#[test]
fn tree_and_index_bytes_match_git_in_both_object_formats() -> Result<(), String> {
    for (format, kind) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let fixture = Fixture::new(format)?;
        let blob = fixture.git(&["hash-object", "-w", "--stdin"], b"contents\0\xff")?;
        let blob = String::from_utf8_lossy(&blob);
        let blob = blob.trim_end();
        let empty = fixture.git(&["mktree"], b"")?;
        let empty = String::from_utf8_lossy(&empty);
        let empty = empty.trim_end();
        let mut listing =
            format!("100755 blob {blob}\ta0\040000 tree {empty}\ta\0100644 blob {blob}\ta.txt\0")
                .into_bytes();
        listing.extend_from_slice(format!("100644 blob {blob}\t").as_bytes());
        listing.extend_from_slice(b"\xff\0");
        let tree_id = fixture.git(&["mktree", "-z"], &listing)?;
        let tree_id = String::from_utf8_lossy(&tree_id);
        let raw_tree = fixture.git(&["cat-file", "tree", tree_id.trim_end()], b"")?;
        let entries = checked(tree::decode(&raw_tree, kind))?;
        assert_eq!(
            entries.iter().map(|entry| entry.name).collect::<Vec<_>>(),
            [b"a.txt".as_slice(), b"a", b"a0", b"\xff"]
        );
        assert_eq!(entries[1].mode, TreeMode::Tree);
        assert_eq!(checked(tree::encode(&entries, kind))?, raw_tree);
        assert_eq!(entries[0].oid, checked(Oid::from_hex(blob.as_bytes()))?);

        let stage_info = format!(
            "100644 {blob} 0\ttracked\000100644 {blob} 1\tunmerged\000100755 {blob} 3\tunmerged\0"
        );
        fixture.git(
            &["update-index", "-z", "--index-info"],
            stage_info.as_bytes(),
        )?;
        for (version, arg) in [
            (Version::V2, "--index-version=2"),
            (Version::V3, "--index-version=3"),
        ] {
            if version == Version::V3 {
                fixture.git(&["update-index", "--skip-worktree", "tracked"], b"")?;
            }
            fixture.git(&["update-index", arg], b"")?;
            let raw_index =
                std::fs::read(fixture.0.join(".git/index")).map_err(|e| e.to_string())?;
            let (body, _) = checked(index::split_checksum(&raw_index, kind))?;
            let index = checked(index::decode(&raw_index, kind))?;
            assert_eq!(index.version, version);
            assert_eq!(index.entries.len(), 3);
            assert_eq!(index.entries[0].skip_worktree, version == Version::V3);
            assert_eq!(index.entries[1].stage, 1);
            assert_eq!(index.entries[2].stage, 3);
            let encoded = checked(index::encode_body(&index.entries, version, kind))?;
            assert_eq!(encoded, &body[..body.len() - index.extensions.len()]);
        }
    }
    Ok(())
}
