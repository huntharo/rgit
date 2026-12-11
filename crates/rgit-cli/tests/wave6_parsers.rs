//! Differential tests for the scripting and patch-mail parsers.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;
use crate::wave6_support;

use support::{Result, git};
use wave6_support::{Driver, init, run, success};

#[test]
fn ref_format_requires_two_unsigned_hex_digits() -> Result {
    let repo = tempfile::tempdir()?;
    let root = repo.path();
    init(root, "sha1", "files")?;
    let mut format = String::from("--format=");
    for first in ['0', '9', 'a', 'A', 'f', 'F', 'g', '+', '-', '%'] {
        for second in ['0', '9', 'a', 'A', 'f', 'F', 'g', '+', '-', '%'] {
            format.push_str(&format!("%{first}{second}|"));
        }
    }
    format.push('%');
    let args = ["for-each-ref", &format];
    assert_eq!(
        success(Driver::Rgit, root, &args, b"")?,
        success(Driver::Git, root, &args, b"")?
    );
    Ok(())
}

#[test]
fn nul_ref_update_with_an_empty_new_oid_deletes_the_ref() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let repo = tempfile::tempdir()?;
            let root = repo.path();
            if !init(root, hash, backend)? {
                continue;
            }
            for driver in [Driver::Git, Driver::Rgit] {
                git(root, &["branch", "delete-me"])?;
                success(
                    driver,
                    root,
                    &["update-ref", "--stdin", "-z"],
                    b"update refs/heads/delete-me\0\0\0",
                )?;
                assert!(
                    git(root, &["for-each-ref", "refs/heads/delete-me"])?
                        .stdout
                        .is_empty()
                );
            }
        }
    }
    Ok(())
}

#[test]
fn ref_transaction_directive_and_termination_matrix() -> Result {
    let repo = tempfile::tempdir()?;
    let root = repo.path();
    init(root, "sha1", "files")?;
    for nul in [false, true] {
        let args = if nul {
            &["update-ref", "--stdin", "-z"][..]
        } else {
            &["update-ref", "--stdin"][..]
        };
        let delimiter = if nul { "\0" } else { "\n" };
        let create = if nul {
            "create refs/heads/created\0HEAD\0"
        } else {
            "create refs/heads/created HEAD\n"
        };
        for prepare in [false, true] {
            for end in [None, Some("commit"), Some("abort"), Some("malformed")] {
                let mut input = format!("start{delimiter}{create}");
                if prepare {
                    input.push_str(&format!("prepare{delimiter}"));
                }
                if let Some(end) = end {
                    input.push_str(&format!("{end}{delimiter}"));
                }
                let expected_refs = usize::from(end == Some("commit"));
                let mut outputs = Vec::new();
                for driver in [Driver::Git, Driver::Rgit] {
                    let result = run(driver, root, args, input.as_bytes())?;
                    assert_eq!(
                        result.status.success(),
                        end != Some("malformed"),
                        "{driver:?} {input:?}"
                    );
                    let refs = git(root, &["for-each-ref", "refs/heads/created"])?.stdout;
                    assert_eq!(
                        refs.split_inclusive(|&b| b == b'\n').count(),
                        expected_refs,
                        "{driver:?} {input:?}"
                    );
                    if expected_refs != 0 {
                        git(root, &["branch", "-D", "created"])?;
                    }
                    outputs.push(result.stdout);
                }
                assert_eq!(outputs[0], outputs[1], "{input:?}");
            }
        }
        for input in [if nul {
            "create refs/heads/created\0"
        } else {
            "create refs/heads/created\n"
        }] {
            for driver in [Driver::Git, Driver::Rgit] {
                assert!(
                    !run(driver, root, args, input.as_bytes())?.status.success(),
                    "{driver:?} {input:?}"
                );
                assert!(
                    git(root, &["for-each-ref", "refs/heads/created"])?
                        .stdout
                        .is_empty()
                );
            }
        }
    }
    Ok(())
}

#[test]
fn format_patch_encodes_literal_encoded_word_prefixes() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = tempfile::tempdir()?;
        let root = source.path();
        init(root, hash, "files")?;
        let subject = "Check left =? right";
        std::fs::write(root.join("tracked"), b"after\n")?;
        git(root, &["commit", "-qam", subject])?;
        let expected = git(root, &["rev-parse", "HEAD^{tree}"])?.stdout;
        let patch = success(
            Driver::Rgit,
            root,
            &["format-patch", "-n", "1", "--stdout"],
            b"",
        )?;
        for driver in [Driver::Git, Driver::Rgit] {
            let repo = tempfile::tempdir()?;
            init(repo.path(), hash, "files")?;
            success(driver, repo.path(), &["am"], &patch)?;
            assert_eq!(
                git(repo.path(), &["show", "-s", "--format=%s"])?.stdout,
                format!("{subject}\n").as_bytes()
            );
            assert_eq!(
                git(repo.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
                expected
            );
        }
    }
    Ok(())
}

#[test]
fn ref_format_atoms_are_validated_before_filtering_or_printing() -> Result {
    let repo = tempfile::tempdir()?;
    let root = repo.path();
    init(root, "sha1", "files")?;
    git(root, &["tag", "-am", "tag subject", "mark"])?;
    git(root, &["branch", "mark"])?;
    let format = "--format=%(refname:short)%00%(objectname)%00%(objecttype)%00%(objectsize)%00%(subject)%00%(authorname)%00%(authoremail)%00%(committername)%00%(committeremail)%00%(authordate:unix)%00%(committerdate:unix)";
    for sort in ["--sort=-objectsize", "--sort=refname"] {
        support::same(root, &["for-each-ref", sort, format])?;
    }
    for key in ["%(bogus)", "%(objectsize:bad)", "%(refname", "%()"] {
        let format = format!("--format=literal{key}");
        for driver in [Driver::Git, Driver::Rgit] {
            let result = run(driver, root, &["for-each-ref", &format, "refs/absent"], b"")?;
            assert!(!result.status.success(), "{driver:?} {key:?}");
            assert!(result.stdout.is_empty(), "{driver:?} {key:?}");
        }
    }
    Ok(())
}

#[test]
fn ref_transactions_reject_null_oids_of_the_other_hash_width() -> Result {
    for (hash, wrong_width) in [("sha1", 64), ("sha256", 40)] {
        let repo = tempfile::tempdir()?;
        let root = repo.path();
        init(root, hash, "files")?;
        git(root, &["branch", "keep"])?;
        let before = git(root, &["show-ref"])?.stdout;
        let wrong = "0".repeat(wrong_width);
        for nul in [false, true] {
            let mut args = vec!["update-ref", "--stdin"];
            let records = if nul {
                args.push("-z");
                [
                    format!("update refs/heads/keep\0{wrong}\0\0"),
                    format!("verify refs/heads/absent\0{wrong}\0"),
                ]
            } else {
                [
                    format!("update refs/heads/keep {wrong}\n"),
                    format!("verify refs/heads/absent {wrong}\n"),
                ]
            };
            for record in records {
                for driver in [Driver::Git, Driver::Rgit] {
                    let result = run(driver, root, &args, record.as_bytes())?;
                    assert!(
                        !result.status.success(),
                        "{hash}/{driver:?} accepted {record:?}"
                    );
                    assert_eq!(
                        git(root, &["show-ref"])?.stdout,
                        before,
                        "{hash}/{driver:?} {record:?}"
                    );
                }
            }
        }
    }
    Ok(())
}
