//! PWR-810. Compare interchange records independently of pack compression
//! and tar padding, and compare CLI streams for describe and bundle readers.
use crate::support::{Result, fixture, git, git_command, rgit, same};
use std::{fs, path::Path};

fn matrix(check: impl Fn(&Path) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        check(dir.path())?;
    }
    Ok(())
}

fn compare(root: &Path, args: &[&str], code: i32) -> Result {
    let expected = git_command(root).env("LC_ALL", "C").args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(expected.status.code(), Some(code), "{args:?} {expected:?}");
    assert_eq!(actual.status.code(), Some(code), "{args:?} {actual:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    Ok(())
}

fn archive(root: &Path, flags: &[&str]) -> Result {
    type Member<'a> = (&'a [u8], u8, &'a [u8]);
    fn records(mut bytes: &[u8]) -> Result<Vec<Member<'_>>> {
        let mut entries = Vec::new();
        while let Some((header, body)) = bytes.split_at_checked(512) {
            if header[0] == 0 {
                break;
            }
            let size = usize::from_str_radix(
                std::str::from_utf8(&header[124..136])?.trim_matches(['\0', ' ']),
                8,
            )?;
            let name = header[..100].split(|&b| b == 0).next().ok_or("name")?;
            entries.push((name, header[156], body.get(..size).ok_or("body")?));
            bytes = body.get(size.div_ceil(512) * 512..).ok_or("padding")?;
        }
        Ok(entries)
    }
    let args = [&["archive"][..], flags, &["HEAD"]].concat();
    let expected = git(root, &args)?;
    let actual = rgit(root, &args)?;
    assert_eq!(actual.status.code(), Some(0), "{:?}", actual.stderr);
    assert_eq!(
        records(&actual.stdout)?,
        records(&expected.stdout)?,
        "{args:?}"
    );
    Ok(())
}

fn add_link(root: &Path) -> Result {
    let id = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000",
            id.trim(),
            "module",
        ],
    )?;
    git(root, &["commit", "-m", "link"])?;
    Ok(())
}

#[test]
fn gitlink_directory() -> Result {
    matrix(|root| {
        add_link(root)?;
        archive(root, &["--prefix=src/"])
    })
}

#[test]
fn literal_prefix() -> Result {
    matrix(|root| {
        for flag in ["--prefix=release-", "--prefix=./", "--prefix=./dist-"] {
            archive(root, &[flag])?;
        }
        let refused = rgit(root, &["archive", "--prefix=./../", "HEAD"])?;
        assert_eq!(refused.status.code(), Some(128));
        assert!(refused.stdout.is_empty());
        Ok(())
    })
}

#[test]
fn worktree_attributes() -> Result {
    matrix(|root| {
        add_link(root)?;
        fs::write(root.join(".gitattributes"), b"module/ export-ignore\n")?;
        archive(root, &["--worktree-attributes", "--prefix=out/"])?;
        archive(root, &[])
    })
}

#[test]
fn substitution() -> Result {
    matrix(|root| {
        fs::write(root.join(".gitattributes"), "version export-subst\n")?;
        fs::write(
            root.join("version"),
            "$Format:%H %h %T %t %P %p %an %ae %ad %cn %ce %cd %s %D %d %(describe)$ $Format:%(describe)$\n",
        )?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "release"])?;
        archive(root, &[])
    })
}

#[test]
fn describe_conflicts() -> Result {
    matrix(|root| {
        for args in [
            ["--long", "--abbrev=0"],
            ["--dirty", "HEAD"],
            ["--broken", "HEAD"],
        ] {
            compare(root, &["describe", args[0], args[1]], 128)?;
        }
        compare(
            root,
            &["describe", "--match=missing", "--dirty", "HEAD"],
            128,
        )?;
        compare(root, &["describe", "--match=missing", "--broken"], 128)?;
        compare(
            root,
            &["describe", "--contains", "--long", "--abbrev=0"],
            128,
        )
    })
}

#[test]
fn describe_marks() -> Result {
    matrix(|root| {
        compare(root, &["describe", "--broken"], 0)?;
        fs::write(root.join("file.txt"), "modified")?;
        compare(root, &["describe", "--broken"], 0)?;
        compare(root, &["describe", "--dirty=+", "--broken=bad"], 0)
    })
}

fn bundles(root: &Path, revisions: &[&str]) -> Result {
    let args = [
        &["bundle", "create", "--version=3", "sample"][..],
        revisions,
    ]
    .concat();
    git(root, &args)?;
    let expected = fs::read(root.join("sample"))?;
    fs::remove_file(root.join("sample"))?;
    let made = rgit(root, &args)?;
    assert!(made.status.success(), "{args:?} {made:?}");
    let actual = fs::read(root.join("sample"))?;
    let header = |data: &[u8]| {
        data.windows(2)
            .position(|w| w == b"\n\n")
            .map(|n| data[..n].to_vec())
    };
    assert_eq!(header(&actual), header(&expected), "{args:?}");
    compare(root, &["bundle", "verify", "sample"], 0)?;
    same(root, &["bundle", "list-heads", "sample"])?;
    same(root, &["bundle", "unbundle", "sample", "refs/heads/main"])?;
    fs::remove_file(root.join("sample"))?;
    Ok(())
}

#[test]
fn bundle_selectors() -> Result {
    matrix(|root| {
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        bundles(root, &["--exclude=other", "--branches"])?;
        bundles(root, &["--exclude=refs/tags/*", "--all"])?;
        for selector in ["--branches=m*", "--tags=v*", "--remotes", "--glob=heads/*"] {
            bundles(root, &[selector])?;
        }
        Ok(())
    })
}

#[test]
fn bundle_exclusions() -> Result {
    matrix(|root| {
        git(root, &["commit", "--allow-empty", "-m", "next"])?;
        bundles(root, &["main", "--not", "other"])?;
        bundles(root, &["--max-count=1", "main"])?;
        bundles(root, &["-1", "HEAD"])?;
        bundles(root, &["-n", "1", "main"])?;
        bundles(root, &["--branches", "--not", "--tags"])?;
        bundles(root, &["--all", "^other"])?;
        bundles(root, &["--all", "^v1"])?;
        git(root, &["checkout", "other"])?;
        git(root, &["commit", "--allow-empty", "-m", "diverged"])?;
        bundles(root, &["main", "^other"])
    })
}

#[test]
fn bundle_heads() -> Result {
    matrix(|root| {
        bundles(root, &["--all"])?;
        bundles(root, &["main", "other", "v1"])
    })
}

#[test]
fn bundle_capabilities() -> Result {
    matrix(|root| {
        for capability in ["object-format=sha9", "future=1"] {
            fs::write(
                root.join("bad"),
                format!("# v3 git bundle\n@{capability}\n\n"),
            )?;
            for action in ["verify", "list-heads", "unbundle"] {
                compare(root, &["bundle", action, "bad"], 1)?;
            }
        }
        Ok(())
    })
}
