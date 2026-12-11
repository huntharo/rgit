//! Differential parity for the shared reference format engine
//! (`for-each-ref`, `branch --format`, `tag --format`), the extended
//! `rev-list` walks, and `cat-file` batch modes. C Git builds every fixture
//! and is the comparison implementation; rgit never invokes it at runtime.
//!
//! Every fixture runs under SHA-1 and SHA-256 with files and reftable refs.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

fn isolate(command: &mut Command, root: &Path) {
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
}

fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(root);
    isolate(&mut command, root);
    command
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "@1767225600 +0100")
        .env("GIT_COMMITTER_DATE", "@1767225600 -0230");
    command
}

fn git(root: &Path, args: &[&str]) -> Result<Output> {
    let output = git_command(root).args(args).output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn rgit_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.arg("-C").arg(root);
    isolate(&mut command, root);
    command
}

fn run_with_input(mut command: Command, input: &[u8]) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing stdin")?;
    // A command that fails on an early request may exit before reading the
    // rest of its input; its exit status and output are still compared.
    match stdin.write_all(input) {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
        result => result?,
    }
    drop(stdin);
    Ok(child.wait_with_output()?)
}

/// Compare stdout and exit status; a success must also be silent on stderr.
fn same_with_input(root: &Path, args: &[&str], input: Option<&[u8]>) -> Result {
    let (expected, actual) = match input {
        Some(input) => {
            let mut git = git_command(root);
            git.args(args);
            let mut rgit = rgit_command(root);
            rgit.args(args);
            (run_with_input(git, input)?, run_with_input(rgit, input)?)
        }
        None => (
            git_command(root).args(args).output()?,
            rgit_command(root).args(args).output()?,
        ),
    };
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?} in {}: rgit stderr {} / git stderr {}",
        root.display(),
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
    if expected.status.success() {
        assert_eq!(
            String::from_utf8_lossy(&actual.stdout),
            String::from_utf8_lossy(&expected.stdout),
            "{args:?} in {}",
            root.display()
        );
        assert_eq!(actual.stdout, expected.stdout, "{args:?}");
        assert!(
            actual.stderr.is_empty(),
            "{args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
    }
    Ok(())
}

fn same(root: &Path, args: &[&str]) -> Result {
    same_with_input(root, args, None)
}

/// Commit the working tree with explicit, distinct author and committer
/// times so committer-date and author-date orders differ.
fn commit_at(root: &Path, message: &str, author: i64, committer: i64) -> Result {
    git(root, &["add", "-A"])?;
    let output = git_command(root)
        .env("GIT_AUTHOR_DATE", format!("@{author} +0100"))
        .env("GIT_COMMITTER_DATE", format!("@{committer} -0230"))
        .args(["commit", "-q", "--allow-empty", "-m", message])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn write(root: &Path, path: &str, contents: &str) -> Result {
    let path = root.join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, contents)?;
    Ok(())
}

const T: i64 = 1_767_225_600;

/// Divergent history with a cherry-pick, a merge, annotated, nested,
/// lightweight and blob tags, a symbolic branch, remote-tracking refs and
/// every upstream state (equal, ahead/behind, gone, local).
fn fixture(root: &Path, hash: &str, refs: &str) -> Result {
    git(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={refs}"),
        ],
    )?;
    write(root, "f", "base\n")?;
    write(root, "dir/sub/deep", "deep\n")?;
    commit_at(root, "base", T, T + 7)?;
    git(root, &["branch", "b"])?;
    write(root, "a1", "a1\n")?;
    commit_at(root, "a1", T + 100, T + 107)?;
    git(root, &["checkout", "-q", "b"])?;
    write(root, "b1", "b1\n")?;
    // Authored earliest on the right side: author-date order differs.
    commit_at(root, "b1", T - 500, T + 207)?;
    git(root, &["checkout", "-q", "main"])?;
    write(root, "p", "pick\n")?;
    commit_at(
        root,
        "pick\n\nSigned-off-by: X <x@example.invalid>",
        T + 300,
        T + 307,
    )?;
    git(root, &["checkout", "-q", "b"])?;
    write(root, "p", "pick\n")?;
    commit_at(
        root,
        "pick\n\nSigned-off-by: X <x@example.invalid>",
        T + 400,
        T + 407,
    )?;
    git(root, &["checkout", "-q", "main"])?;
    write(root, "a2", "a2 with a longer body to vary blob sizes\n")?;
    write(root, "dir/top", "top\n")?;
    commit_at(root, "a2", T + 500, T + 507)?;
    git(root, &["checkout", "-q", "b"])?;
    write(root, "b2", "b2\n")?;
    commit_at(root, "b2", T - 400, T + 607)?;
    git(root, &["checkout", "-q", "main"])?;
    let merge = git_command(root)
        .env("GIT_AUTHOR_DATE", format!("@{} +0100", T + 700))
        .env("GIT_COMMITTER_DATE", format!("@{} -0230", T + 707))
        .args(["merge", "-q", "--no-ff", "--no-edit", "-m", "merge b", "b"])
        .output()?;
    assert!(merge.status.success(), "{merge:?}");
    write(root, "a3", "a3\n")?;
    commit_at(
        root,
        "a3 multi line\nsubject continues\n\nbody para\nsecond line\n\nKey: value\n  folded more\nCo-authored-by: Y <y@example.invalid>\nSigned-off-by: Z <z@example.invalid>",
        T + 800,
        T + 807,
    )?;
    git(root, &["checkout", "-q", "-b", "c", "main~2"])?;
    write(root, "c1", "c1\n")?;
    commit_at(root, "c1", T + 900, T + 907)?;
    git(root, &["checkout", "-q", "main"])?;

    let tag = |args: &[&str], time: i64| -> Result {
        let output = git_command(root)
            .env("GIT_COMMITTER_DATE", format!("@{time} +0530"))
            .arg("tag")
            .args(args)
            .output()?;
        assert!(output.status.success(), "{output:?}");
        Ok(())
    };
    tag(
        &["-a", "v1.10", "-m", "tag subject\n\ntag body\n", "main~1"],
        T + 1000,
    )?;
    tag(&["-a", "v1.9", "-m", "nine", "main~2"], T + 1100)?;
    tag(&["-a", "nested", "-m", "nested tag", "v1.10"], T + 1200)?;
    tag(&["light", "main"], T + 1300)?;
    tag(&["-a", "blobtag", "-m", "blob tag", "main:f"], T + 1400)?;

    git(
        root,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    )?;
    git(root, &["branch", "Zeta", "main~3"])?;
    git(root, &["branch", "apple", "c"])?;
    git(root, &["branch", "gone", "main"])?;
    git(root, &["branch", "dot", "main~1"])?;
    for (key, value) in [
        ("remote.origin.url", "../upstream.git"),
        ("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"),
        ("branch.main.remote", "origin"),
        ("branch.main.merge", "refs/heads/main"),
        ("branch.b.remote", "origin"),
        ("branch.b.merge", "refs/heads/b"),
        ("branch.c.remote", "origin"),
        ("branch.c.merge", "refs/heads/c"),
        ("branch.gone.remote", "origin"),
        ("branch.gone.merge", "refs/heads/nothere"),
        ("branch.dot.remote", "."),
        ("branch.dot.merge", "refs/heads/main"),
    ] {
        git(root, &["config", key, value])?;
    }
    git(root, &["update-ref", "refs/remotes/origin/main", "main~1"])?;
    git(root, &["update-ref", "refs/remotes/origin/b", "main"])?;
    git(root, &["update-ref", "refs/remotes/origin/c", "c"])?;
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    )?;
    Ok(())
}

fn each_fixture(test: impl Fn(&Path) -> Result) -> Result {
    for (hash, refs) in MATRIX {
        let root = tempfile::tempdir()?;
        fixture(root.path(), hash, refs)?;
        test(root.path())?;
    }
    Ok(())
}

const ATOM_FORMATS: &[&str] = &[
    "%(HEAD)|%(refname)|%(refname:short)|%(symref)|%(symref:short)",
    "%(refname:lstrip=1)|%(refname:lstrip=-1)|%(refname:rstrip=1)|%(refname:rstrip=-2)|%(refname:strip=2)|%(refname:lstrip=9)|%(refname:rstrip=-9)",
    "%(objectname)|%(objectname:short)|%(objectname:short=10)|%(objectname:short=2)|%(objecttype)|%(objectsize)",
    "%(*objectname)|%(*objecttype)|%(*refname)|%(*subject)|%(*objectname:short)",
    "%(tree)|%(tree:short)|%(parent)|%(parent:short)|%(numparent)|%(object)|%(type)|%(tag)",
    "%(upstream)|%(upstream:short)|%(upstream:remotename)|%(upstream:remoteref)|%(upstream:track)|%(upstream:trackshort)|%(upstream:track,nobracket)",
    "%(push)|%(push:short)|%(push:remotename)|%(push:remoteref)|%(push:track)|%(push:trackshort)",
    "S=%(subject)|B=%(body)|C=%(contents)|CS=%(contents:subject)|CB=%(contents:body)|L0=%(contents:lines=0)|L1=%(contents:lines=1)|L3=%(contents:lines=3)|L9=%(contents:lines=9)|SZ=%(contents:size)|SIG=%(contents:signature)",
    "T=%(trailers)|U=%(trailers:unfold)|O=%(trailers:only)|OU=%(trailers:only,unfold)|N=%(trailers:only=no)",
    "K=%(trailers:key=signed-off-by)|KV=%(trailers:key=Key,valueonly)|KO=%(trailers:keyonly,only)|SEP=%(trailers:separator=%x2C )|KVS=%(trailers:only,key_value_separator=%x3D)",
    "%(author)|%(authorname)|%(authoremail)|%(authoremail:trim)|%(authoremail:localpart)|%(committer)|%(committername)|%(committeremail)",
    "%(tagger)|%(taggername)|%(taggeremail)|%(creator)",
    "%(authordate)|%(authordate:iso)|%(authordate:iso-strict)|%(authordate:short)|%(authordate:unix)|%(authordate:raw)|%(authordate:rfc)",
    "%(committerdate)|%(committerdate:format:%Y/%m/%d %H:%M)|%(taggerdate)|%(taggerdate:iso)|%(creatordate)|%(creatordate:unix)",
    "%(if)%(symref)%(then)SYM %(symref:short)%(else)REF%(end) %(refname)",
    "%(if:equals=main)%(refname:short)%(then)IS-MAIN%(else)not%(end)|%(if:notequals=tag)%(objecttype)%(then)N%(end)|%(if)%(HEAD)%(then)H%(end)|",
    "%(if)%(upstream)%(then)%(if)%(upstream:track)%(then)T%(upstream:track)%(else)even%(end)%(else)none%(end)",
    "%(if)  %(then)ws%(else)empty%(end)|%(if)%(*objectname)%(then)peeled%(end)",
    "[%(align:12)%(refname:short)%(end)]|[%(align:width=9,position=right)%(objecttype)%(end)]|[%(align:8,middle)ab%(end)]",
    "%%|%x41%(objectsize:disk)%xZZ|%(color:red)%(refname:short)%(color:reset)",
    "%(raw:size)",
];

#[test]
fn for_each_ref_atoms_match_git() -> Result {
    each_fixture(|root| {
        for format in ATOM_FORMATS {
            same(root, &["for-each-ref", &format!("--format={format}")])?;
        }
        same(root, &["for-each-ref"])?;
        same(root, &["for-each-ref", "--format=%(raw)", "refs/tags/v1.9"])?;
        // Strict and lenient ambiguity checks for refname:short.
        git(root, &["update-ref", "refs/remotes/c", "main"])?;
        git(root, &["update-ref", "refs/tags/b", "main"])?;
        same(root, &["for-each-ref", "--format=%(refname:short)"])?;
        same(
            root,
            &[
                "-c",
                "core.warnAmbiguousRefs=false",
                "for-each-ref",
                "--format=%(refname:short)",
            ],
        )?;
        for push_default in ["current", "upstream", "simple", "nothing", "matching"] {
            same(
                root,
                &[
                    "-c",
                    &format!("push.default={push_default}"),
                    "for-each-ref",
                    "--format=%(refname:short)|%(push)|%(push:remoteref)|%(push:track)",
                    "refs/heads",
                ],
            )?;
        }
        same(
            root,
            &[
                "-c",
                "remote.pushDefault=elsewhere",
                "for-each-ref",
                "--format=%(push)|%(push:remotename)",
                "refs/heads",
            ],
        )?;
        Ok(())
    })
}

#[test]
fn for_each_ref_rejects_malformed_formats_like_git() -> Result {
    let root = tempfile::tempdir()?;
    fixture(root.path(), "sha1", "files")?;
    for format in [
        "%(if)x%(then)a",
        "%(then)a",
        "%(if)x%(else)b%(end)",
        "%(end)",
        "%(if)x%(then)a%(else)b%(else)c%(end)",
        "%(bogus)",
        "%(contents:lines=x)",
        "%(objectname:short=0)",
        "%(trailers:foo)",
    ] {
        same(
            root.path(),
            &[
                "for-each-ref",
                &format!("--format={format}"),
                "refs/heads/main",
            ],
        )?;
    }
    Ok(())
}

#[test]
fn for_each_ref_filters_sorting_and_case_match_git() -> Result {
    each_fixture(|root| {
        let cases: &[&[&str]] = &[
            &["--merged=b"],
            &["--merged"],
            &["--no-merged", "b"],
            &["--no-merged=c"],
            &["--merged=main", "--merged=c"],
            &["--merged=main", "--no-merged=b"],
            &["--no-merged=b", "--no-merged=c"],
            &["--contains=main~2"],
            &["--contains=b~1", "--contains=c"],
            &["--no-contains=main~1"],
            &["--contains=main~3", "--no-contains=b", "--no-contains=c"],
            &["--points-at=main"],
            &["--points-at=main~1"],
            &["--points-at=v1.10"],
            &["--points-at=main", "--points-at=c"],
            &["--points-at=main", "--merged=c"],
            &["--sort=-refname"],
            &["--sort=objectname"],
            &["--sort=objecttype", "--sort=-refname"],
            &["--sort=-creatordate"],
            &["--sort=committerdate"],
            &["--sort=authordate"],
            &["--sort=objectsize"],
            &["--sort=version:refname"],
            &["--sort=-v:refname"],
            &["--sort=upstream"],
            &["--sort=subject"],
            &["--sort=numparent"],
            &["--sort=*objecttype"],
            &["--count=3"],
            &["--count=2", "--sort=-refname"],
            &["--ignore-case"],
            &["--ignore-case", "--sort=-refname"],
            &["--ignore-case", "refs/heads/z*"],
            &["refs/heads/z*"],
            &["refs/heads", "refs/tags/v*"],
            &["refs/remotes/"],
            &["refs/heads/m"],
            &["refs/heads/main"],
        ];
        for case in cases {
            let mut args = vec!["for-each-ref", "--format=%(refname) %(objectname:short)"];
            args.extend_from_slice(case);
            same(root, &args)?;
        }
        Ok(())
    })
}

#[test]
fn branch_and_tag_formats_match_git() -> Result {
    each_fixture(|root| {
        let branch: &[&[&str]] = &[
            &["--format=%(HEAD) %(refname) %(refname:short)"],
            &[
                "--format=%(refname:short)|%(upstream:short)|%(upstream:track)",
                "-a",
            ],
            &["--format=%(refname:short)|%(symref)", "-r"],
            &["--list", "--format=%(refname:short)", "a*"],
            &["--format=%(refname:short)", "--sort=-committerdate"],
            &["--format=%(refname:short)", "--merged=b"],
            &["--format=%(refname:short)", "--no-merged"],
            &["--format=%(refname:short)", "--contains=main~2"],
            &["--format=%(refname:short)", "--no-contains=c"],
            &["--format=%(refname:short)", "--points-at=main"],
            &["-i", "--format=%(refname:short)"],
            &["-i", "--list", "z*"],
            &["--sort=-refname"],
            &["--points-at=main"],
            &["--no-contains=b"],
            &["-a", "--sort=objectname"],
            &["-r", "--sort=-refname"],
        ];
        for case in branch {
            let mut args = vec!["branch"];
            args.extend_from_slice(case);
            same(root, &args)?;
        }
        let tag: &[&[&str]] = &[
            &[
                "-l",
                "--format=%(refname:short) %(objecttype) %(*objecttype) %(*objectname:short) %(subject)",
            ],
            &["--format=%(refname:strip=2)|%(taggerdate:iso)|%(contents:subject)"],
            &["-l", "--sort=version:refname"],
            &["-l", "--sort=-v:refname", "v*"],
            &["-l", "--sort=-taggerdate", "--format=%(refname:short)"],
            &["--contains=main~2"],
            &["--no-contains=main~1"],
            &["--merged=main~1"],
            &["--no-merged=main~1"],
            &["--points-at=main~1"],
            &["--points-at=main"],
            &["-l", "-i", "V*"],
            &[
                "-l",
                "--format=%(contents:lines=2)|%(trailers:only)",
                "v1.10",
            ],
        ];
        for case in tag {
            let mut args = vec!["tag"];
            args.extend_from_slice(case);
            same(root, &args)?;
        }
        // A detached HEAD leads branch listings with its label.
        git(root, &["checkout", "-q", "--detach", "main~1"])?;
        same(
            root,
            &[
                "branch",
                "--format=%(HEAD)|%(refname)|%(refname:short)|%(objectname:short)|%(upstream)",
            ],
        )?;
        same(root, &["branch", "--sort=-refname"])?;
        same(root, &["branch", "-a", "--format=%(refname:lstrip=1)"])?;
        Ok(())
    })
}

#[test]
fn rev_list_orders_and_markings_match_git() -> Result {
    each_fixture(|root| {
        let cases: &[&[&str]] = &[
            &["main"],
            &["--topo-order", "main"],
            &["--date-order", "main"],
            &["--author-date-order", "main"],
            &["--topo-order", "main", "c"],
            &["--topo-order", "c", "main"],
            &["--date-order", "c", "main"],
            &["--author-date-order", "--all"],
            &["--topo-order", "--reverse", "main", "c"],
            &["--topo-order", "-n", "3", "main"],
            &["--topo-order", "--skip=2", "main"],
            &["--date-order", "--topo-order", "main"],
            &["--topo-order", "--first-parent", "main"],
            &["--topo-order", "--no-merges", "main"],
            &["--topo-order", "--merges", "--all"],
            &["--left-right", "main~2...b"],
            &["--left-right", "--cherry-mark", "main~2...b"],
            &["--cherry-mark", "main~2...b"],
            &["--cherry-pick", "main~2...b"],
            &["--cherry-pick", "--left-right", "main~2...b"],
            &["--cherry", "main~2...b"],
            &["--cherry", "b...main~2"],
            &["--left-only", "main~2...b"],
            &["--right-only", "main~2...b"],
            &["--left-only", "--cherry-pick", "main~2...b"],
            &[
                "--right-only",
                "--cherry-mark",
                "--left-right",
                "main~2...b",
            ],
            &["--left-right", "--topo-order", "c...b"],
            &["--left-right", "--count", "main~2...b"],
            &["--left-only", "--count", "main~2...b"],
            &["--cherry-mark", "--count", "main~2...b"],
            &["--boundary", "main~3..main"],
            &["--boundary", "--topo-order", "c..main"],
            &["--boundary", "--left-right", "main~2...b"],
            &["--boundary", "b..c"],
            &["--ancestry-path", "b~1..main"],
            &["--ancestry-path", "main~2..main"],
            &["--ancestry-path", "--topo-order", "b~2..main"],
            &["--ancestry-path", "main~3..c"],
        ];
        for case in cases {
            let mut args = vec!["rev-list"];
            args.extend_from_slice(case);
            if case.contains(&"--boundary") {
                same_boundary(root, &args)?;
            } else {
                same(root, &args)?;
            }
        }
        Ok(())
    })
}

/// C Git's order among several boundary commits depends on its object
/// table, not on the graph (PWR-503), so `-` rows compare as a set while
/// every listed commit keeps its exact position.
fn same_boundary(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit_command(root).args(args).output()?;
    assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
    let split = |output: &Output| {
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let (mut boundary, listed): (Vec<String>, Vec<String>) = text
            .lines()
            .map(str::to_owned)
            .partition(|line| line.starts_with('-'));
        boundary.sort();
        (listed, boundary)
    };
    assert_eq!(split(&actual), split(&expected), "{args:?}");
    Ok(())
}

#[test]
fn rev_list_object_walks_filters_and_disk_usage_match_git() -> Result {
    each_fixture(|root| {
        let cases: &[&[&str]] = &[
            &["--objects", "main~1..main"],
            &["--objects-edge", "main~1..main"],
            &["--objects-edge", "main", "^b~1"],
            &["--objects-edge", "--max-count=1", "main~1..main"],
            &["--objects", "--filter=blob:none", "main"],
            &["--objects", "--filter=blob:none", "main~1..main"],
            &["--objects", "--filter=blob:limit=4", "main"],
            &["--objects", "--filter=blob:limit=1k", "main"],
            &["--objects", "--filter=tree:0", "main"],
            &["--objects", "--filter=tree:1", "main"],
            &["--objects", "--filter=tree:2", "main"],
            &["--objects", "--filter=tree:3", "--all"],
            &["--objects", "--filter=blob:none", "main:dir"],
            &["--filter=blob:none", "main"],
            &["--objects", "--filter=bogus", "main"],
            &["--disk-usage", "main"],
            &["--disk-usage", "--objects", "main"],
            &["--disk-usage=human", "--objects", "--all"],
            &["--disk-usage=human", "main~1..main"],
            &["--disk-usage", "--objects", "--filter=blob:none", "main"],
            &["--disk-usage=bogus", "main"],
        ];
        let check = |root: &Path| -> Result {
            for case in cases {
                let mut args = vec!["rev-list"];
                args.extend_from_slice(case);
                same(root, &args)?;
            }
            Ok(())
        };
        check(root)?;
        // Packed records report their compressed record length.
        git(root, &["repack", "-adq"])?;
        check(root)?;
        Ok(())
    })
}

#[test]
fn rev_list_missing_objects_match_git() -> Result {
    for (hash, refs) in MATRIX {
        let root = tempfile::tempdir()?;
        let root = root.path();
        fixture(root, hash, refs)?;
        let object = |name: &str| -> Result<String> {
            Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
                .trim()
                .to_owned())
        };
        let blob = object("main:a3")?;
        let tree = object("main~1:")?;
        for id in [&blob, &tree] {
            fs::remove_file(root.join(".git/objects").join(&id[..2]).join(&id[2..]))?;
        }
        for case in [
            &["--objects", "--missing=print", "main~1..main"][..],
            &["--objects", "--missing=allow-any", "main~1..main"],
            &["--objects", "--missing=print", "main~2..main"],
            &[
                "--objects",
                "--missing=print",
                "--filter=blob:none",
                "main~2..main",
            ],
            &["--missing=print", "main~1..main"],
            &["--objects", "--missing=bogus", "main"],
        ] {
            let mut args = vec!["rev-list"];
            args.extend_from_slice(case);
            same(root, &args)?;
        }
        // Without a policy the walk fails as Git does (exit 128).
        let actual = rgit_command(root)
            .args(["rev-list", "--objects", "main~1..main"])
            .output()?;
        assert_eq!(actual.status.code(), Some(128));
    }
    Ok(())
}

#[test]
fn cat_file_batch_modes_match_git() -> Result {
    each_fixture(|root| {
        let stdin: &[(&[&str], &[u8])] = &[
            (
                &["--batch-command"],
                b"info main\ncontents main:f\ninfo nope\ncontents nope\ninfo v1.10\n",
            ),
            (
                &["--batch-command", "--buffer"],
                b"info main\nflush\ninfo main:a1\n",
            ),
            (&["--batch-command"], b"info main\nflush\n"),
            (&["--batch-command"], b"bogus main\n"),
            (&["--batch-command"], b"info\n"),
            (
                &["--batch-command=%(objectname) %(rest)"],
                b"info main:f extra words\n",
            ),
            (&["--batch", "-Z"], b"main\0main:f\0nope\0"),
            (&["--batch-check", "-Z"], b"main\0nope\0"),
            (&["--batch-command", "-Z"], b"info main\0contents main:f\0"),
            (
                &["--batch-command", "-Z", "--buffer"],
                b"info main\0flush\0contents c\0",
            ),
            (&["--batch-check", "--buffer"], b"main\nmain:a1\n"),
            (
                &[
                    "--batch-check=%(objectname) %(objecttype) %(objectsize) %(objectsize:disk) [%(rest)]",
                ],
                b"main:f\nmain:a1 extra words\nnope\n",
            ),
            (&["--batch-check"], b"main:f extra words\n"),
            (&["--batch=%(objecttype)"], b"main:f\n"),
            (&["--batch-check=%(bogus)"], b"main\n"),
            (&["--batch-check"], b"main\nlast-without-newline"),
        ];
        let check = |root: &Path| -> Result {
            for (args, input) in stdin {
                let mut full = vec!["cat-file"];
                full.extend_from_slice(args);
                same_with_input(root, &full, Some(input))?;
            }
            for args in [
                &["cat-file", "--batch-all-objects", "--batch-check"][..],
                &[
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname) %(objectsize:disk)",
                ],
                &["cat-file", "--batch-all-objects", "--batch", "-Z"],
                &[
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check",
                    "--buffer",
                ],
            ] {
                same(root, args)?;
            }
            // Unordered enumeration lists the same set as ordered output.
            let unordered = rgit_command(root)
                .args([
                    "cat-file",
                    "--batch-all-objects",
                    "--unordered",
                    "--batch-check",
                ])
                .output()?;
            let ordered = git(root, &["cat-file", "--batch-all-objects", "--batch-check"])?;
            let set = |bytes: &[u8]| -> BTreeSet<Vec<u8>> {
                bytes.split(|&b| b == b'\n').map(<[u8]>::to_vec).collect()
            };
            assert_eq!(set(&unordered.stdout), set(&ordered.stdout));
            Ok(())
        };
        check(root)?;
        git(root, &["repack", "-adq"])?;
        check(root)
    })
}

/// A seeded model of symmetric differences. Two branches grow from a
/// shared base; each commit adds a uniquely named file, and some right-side
/// commits replay a left-side change exactly (a cherry-pick by content).
/// The model predicts `--left-right --cherry-mark` from set arithmetic and
/// the replay record alone; rgit must match both the model and C Git.
#[test]
fn left_right_cherry_mark_matches_a_set_model() -> Result {
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, bound: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % bound
        }
    }
    for seed in 1..=6u64 {
        let mut rng = Lcg(seed);
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "left"])?;
        write(root, "base", "base\n")?;
        commit_at(root, "base", T, T)?;
        git(root, &["branch", "right"])?;
        let mut time = T;
        // Each change is (path, content); a replay reuses a left change.
        let mut left_changes = Vec::new();
        let mut expected = BTreeMap::new();
        let left_count = 2 + rng.next(4);
        for index in 0..left_count {
            time += 10;
            let change = (format!("L{index}"), format!("left {index}\n"));
            write(root, &change.0, &change.1)?;
            commit_at(root, &format!("left {index}"), time, time)?;
            let id = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_owned();
            expected.insert(id, ('<', change.clone()));
            left_changes.push(change);
        }
        git(root, &["checkout", "-q", "right"])?;
        let right_count = 2 + rng.next(4);
        let mut replayed = BTreeSet::new();
        for index in 0..right_count {
            time += 10;
            let change = if rng.next(2) == 0 {
                let pick = &left_changes[rng.next(left_changes.len() as u64) as usize];
                if replayed.insert(pick.clone()) {
                    pick.clone()
                } else {
                    (format!("R{index}"), format!("right {index}\n"))
                }
            } else {
                (format!("R{index}"), format!("right {index}\n"))
            };
            write(root, &change.0, &change.1)?;
            commit_at(root, &format!("right {index}"), time, time)?;
            let id = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_owned();
            expected.insert(id, ('>', change));
        }
        // Model: a commit is equivalent when the other side has its change.
        let mut model = BTreeMap::new();
        for (id, (side, change)) in &expected {
            let equivalent = expected
                .values()
                .any(|(other, theirs)| other != side && theirs == change);
            model.insert(id.clone(), if equivalent { '=' } else { *side });
        }
        let actual = rgit_command(root)
            .args(["rev-list", "--left-right", "--cherry-mark", "left...right"])
            .output()?;
        assert!(actual.status.success(), "{actual:?}");
        let listed: BTreeMap<String, char> = String::from_utf8(actual.stdout)?
            .lines()
            .map(|line| (line[1..].to_owned(), line.chars().next().unwrap_or(' ')))
            .collect();
        assert_eq!(listed, model, "seed {seed}");
        for args in [
            &["rev-list", "--left-right", "--cherry-mark", "left...right"][..],
            &["rev-list", "--cherry", "left...right"],
            &["rev-list", "--left-only", "--cherry-pick", "left...right"],
            &[
                "rev-list",
                "--left-right",
                "--count",
                "--cherry-mark",
                "left...right",
            ],
            &["rev-list", "--topo-order", "--left-right", "left...right"],
        ] {
            same(root, args)?;
        }
    }
    Ok(())
}
