//! Independent P1 fixtures. Git is an oracle only for the supported surfaces.
use crate::support::{Result, git, git_command, rgit, same};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

fn init(hash: &str, backend: &str) -> Result<TempDir> {
    let tmp = tempdir()?;
    git(
        tmp.path(),
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            &format!("--ref-format={backend}"),
        ],
    )?;
    Ok(tmp)
}

fn isolated(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_ATTR_SOURCE")
        .env_remove("GIT_EXEC_PATH")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("PATH", root.join("no-extensions"));
    command
}

fn pipe(mut command: Command, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(input)?;
    Ok(child.wait_with_output()?)
}

fn success(output: Output) -> Result<Vec<u8>> {
    assert!(output.status.success(), "{output:?}");
    Ok(output.stdout)
}

fn refused(output: Output, message: &str) {
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(message),
        "{output:?}"
    );
}

fn tree(root: &Path) -> Result {
    fs::create_dir_all(root.join("dir/sub"))?;
    for file in ["a", "dir/plain", "dir/sub/first file", "dir/sub/café"] {
        fs::write(root.join(file), file.as_bytes())?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    let id = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000",
            id.trim(),
            "link",
        ],
    )?;
    git(root, &["commit", "-qm", "gitlink"])?;
    Ok(())
}

// upstream=t3102
#[test]
fn literal_selectors_and_directory_contents() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    tree(root)?;
    for arg in [
        "dir",
        "dir/",
        "dir/.",
        "link/",
        "link/absent",
        "dir/sub/",
        "dir/sub/first file",
        "dir/*.txt",
        "d*",
        ":(literal)dir/",
        ":/dir/sub",
    ] {
        same(root, &["ls-tree", "--name-only", "HEAD", "--", arg])?;
    }
    for magic in [":!a", ":(glob)d*", ":(exclude)dir"] {
        same(root, &["ls-tree", "-r", "HEAD", magic])?;
    }
    same(
        root,
        &["ls-tree", "-d", "HEAD", "dir", "dir/sub/first file"],
    )?;
    same(&root.join("dir/sub"), &["ls-tree", "-t", "HEAD", ".."])?;
    for arg in [".", "../a", ":/dir/sub", "sub/"] {
        same(&root.join("dir"), &["ls-tree", "-t", "HEAD", arg])?;
    }
    Ok(())
}

// upstream=t3103
#[test]
fn incompatible_tree_output_modes_and_missing_blobs() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    tree(root)?;
    let flags = [
        "--long",
        "--name-only",
        "--name-status",
        "--object-only",
        "--format=%(path)",
    ];
    for (i, a) in flags.iter().enumerate() {
        for b in &flags[..i] {
            same(root, &["ls-tree", a, b, "HEAD"])?;
        }
    }
    for atom in ["%(stage)", "%(invalid)", "%q", "%(path"] {
        same(root, &["ls-tree", &format!("--format={atom}"), "HEAD"])?;
    }
    let missing = format!("100644 blob {}\tmissing\n", "1".repeat(40));
    let args = ["mktree", "--missing"];
    let oid = success(pipe(git_command(root), &args, missing.as_bytes())?)?;
    assert_eq!(
        success(pipe(isolated(root), &args, missing.as_bytes())?)?,
        oid
    );
    let name = std::str::from_utf8(&oid)?.trim();
    same(root, &["ls-tree", "-l", name])?;
    same(root, &["ls-tree", "--abbrev=9", "--object-only", name])?;
    same(root, &["ls-tree", "--abbrev=invalid", name])?;
    for value in ["3", "10", "no", "auto"] {
        same(
            root,
            &[
                "-c",
                &format!("core.abbrev={value}"),
                "ls-tree",
                "--abbrev",
                "--object-only",
                "HEAD",
            ],
        )?;
    }
    same(root, &["ls-tree", "--format=%(objectsize)", name])?;
    Ok(())
}

// upstream=t3104
#[test]
fn tree_formats_and_round_trips() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let tmp = init(hash, backend)?;
        let root = tmp.path();
        tree(root)?;
        let tree_id = git(root, &["rev-parse", "HEAD^{tree}"])?.stdout;
        assert_eq!(success(rgit(root, &["write-tree"])?)?, tree_id);
        for nul in [false, true] {
            let records = git(
                root,
                if nul {
                    &["ls-tree", "-z", "HEAD"]
                } else {
                    &["ls-tree", "HEAD"]
                },
            )?;
            let args: &[&str] = if nul { &["mktree", "-z"] } else { &["mktree"] };
            assert_eq!(
                success(pipe(isolated(root), args, &records.stdout)?)?,
                tree_id
            );
        }
        git(root, &["repack", "-ad"])?;
        for cwd in [root.to_owned(), root.join("dir")] {
            for flags in [
                &["-rt", "--object-only", "--abbrev=9"][..],
                &["-d", "-r", "--name-status"],
                &[
                    "-rtz",
                    "--full-name",
                    "--abbrev",
                    "--format=%(objectname)%x00%(path)",
                ],
                &["-rtl", "--full-tree"],
                &[
                    "-t",
                    "--format=%(objectmode) %(objecttype) %(objectname) %(objectsize:padded)%x09%(path)",
                ],
                &["-rt", "--format=%% %(path) %(objectsize)"],
                &["-r", "--format=%(path)", "--full-tree"],
            ] {
                let mut args = vec!["ls-tree"];
                args.extend_from_slice(flags);
                args.push("HEAD");
                same(&cwd, &args)?;
            }
        }
    }
    Ok(())
}

// upstream=t6700
#[test]
fn tree_depth_applies_only_on_descent() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    tree(root)?;
    git(root, &["config", "core.maxTreeDepth", "1"])?;
    same(root, &["ls-tree", "HEAD"])?;
    same(root, &["ls-tree", "-rt", "HEAD"])?;
    same(root, &["ls-tree", "-r", "HEAD", "dir/plain"])?;
    for depth in ["0", "1", "2", "invalid"] {
        same(
            root,
            &[
                "-c",
                &format!("core.maxTreeDepth={depth}"),
                "ls-tree",
                "-r",
                "HEAD",
            ],
        )?;
    }
    Ok(())
}

// upstream=t0003
#[test]
fn attribute_sources_precedence_macros_and_stdin() -> Result {
    let tmp = init("sha256", "files")?;
    let root = tmp.path();
    fs::create_dir(root.join("sub"))?;
    fs::write(
        root.join("defaults"),
        b"[attr]data binary kind=base\n*.bin data format=base\n",
    )?;
    git(root, &["config", "core.attributesFile", "defaults"])?;
    fs::write(
        root.join(".gitattributes"),
        b"[attr]group data filter=driver\n*.bin group text format=tree\n",
    )?;
    fs::write(root.join("sub/.gitattributes"), b"*.bin format=nested\n")?;
    fs::write(
        root.join(".git/info/attributes"),
        b"*.bin !kind diff=custom\n",
    )?;
    git(root, &["add", ".gitattributes", "sub/.gitattributes"])?;
    git(root, &["commit", "-qm", "rules"])?;
    fs::write(root.join("sub/.gitattributes"), b"*.bin format=index\n")?;
    git(root, &["add", "sub/.gitattributes"])?;
    fs::write(
        root.join("sub/.gitattributes"),
        b"*.bin format=worktree -filter\n",
    )?;
    for flags in [
        &[][..],
        &["--cached"],
        &["--source=HEAD"],
        &["--source", "HEAD", "--cached"],
    ] {
        let mut args = vec!["check-attr"];
        args.extend_from_slice(flags);
        args.extend([
            "format",
            "text",
            "binary",
            "diff",
            "merge",
            "kind",
            "filter",
            "--",
            "sub/b.bin",
            "a.bin",
        ]);
        same(root, &args)?;
    }
    same(
        root,
        &["--attr-source=HEAD", "check-attr", "-a", "sub/b.bin"],
    )?;
    same(
        root,
        &["-c", "attr.tree=HEAD", "check-attr", "-a", "sub/b.bin"],
    )?;
    same(root, &["check-attr", "--source=missing", "-a", "sub/b.bin"])?;
    for fold in ["true", "false"] {
        same(
            root,
            &[
                "-c",
                &format!("core.ignorecase={fold}"),
                "check-attr",
                "format",
                "sub/b.BIN",
            ],
        )?;
    }
    same(
        root,
        &["check-attr", "builtin_objectmode", "--", "sub", "defaults"],
    )?;
    same(
        root,
        &[
            "check-attr",
            "--cached",
            "builtin_objectmode",
            "--",
            "sub",
            ".gitattributes",
        ],
    )?;
    let args = ["check-attr", "--stdin", "-az"];
    let input = b"a.bin\0sub/a b.bin\0";
    assert_eq!(
        success(pipe(isolated(root), &args, input)?)?,
        success(pipe(git_command(root), &args, input)?)?
    );
    fs::remove_file(root.join("sub/.gitattributes"))?;
    same(root, &["check-attr", "format", "sub/b.bin"])?;
    git(root, &["config", "--unset", "core.attributesFile"])?;
    let global = root.join("global");
    git(
        root,
        &[
            "config",
            "--file",
            "global",
            "core.attributesFile",
            root.join("defaults").to_str().ok_or("fixture path")?,
        ],
    )?;
    let args = ["check-attr", "binary", "format", "--", "a.bin"];
    let expected = git_command(root)
        .env("GIT_CONFIG_GLOBAL", &global)
        .args(args)
        .output()?;
    let actual = isolated(root)
        .env("GIT_CONFIG_GLOBAL", &global)
        .args(args)
        .output()?;
    assert_eq!(success(actual)?, success(expected)?);
    git(root, &["config", "core.attributesFile", "../outside"])?;
    assert!(!rgit(root, &["check-attr", "-a", "a.bin"])?.status.success());
    Ok(())
}

// upstream=t0021
#[test]
fn optional_and_required_filter_attributes() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    fs::write(
        root.join(".gitattributes"),
        b"*.txt filter=absent text eol=lf\n",
    )?;
    fs::write(root.join("test.txt"), b"hello\r\n")?;
    same(
        root,
        &["check-attr", "filter", "text", "eol", "--", "test.txt"],
    )?;
    success(rgit(root, &["add", "test.txt"])?)?;
    assert_eq!(git(root, &["show", ":test.txt"])?.stdout, b"hello\n");
    let before = git(root, &["ls-files", "-s"])?.stdout;
    git(root, &["config", "filter.absent.required", "true"])?;
    fs::write(root.join("test.txt"), b"changed\r\n")?;
    assert!(
        !git_command(root)
            .args(["add", "test.txt"])
            .output()?
            .status
            .success()
    );
    assert!(!rgit(root, &["add", "test.txt"])?.status.success());
    assert_eq!(git(root, &["ls-files", "-s"])?.stdout, before);
    Ok(())
}

// upstream=t0026
// upstream=t0027
#[test]
fn eol_projection_and_attributes_match_git() -> Result {
    for (auto, eol) in [
        ("false", "lf"),
        ("false", "crlf"),
        ("true", "lf"),
        ("input", "crlf"),
    ] {
        let tmp = init("sha1", "files")?;
        let root = tmp.path();
        git(root, &["config", "core.eol", eol])?;
        git(root, &["config", "core.autocrlf", auto])?;
        fs::write(root.join(".gitattributes"), b"forced text\nold crlf=input\nlegacy -crlf\nboth -text eol=lf\nauto text=auto eol=crlf\nunknown text=other eol=invalid\nlower text=auto eol=LF\n")?;
        let files = [
            "forced", "old", "legacy", "both", "auto", "unknown", "lower", "plain", "nul-byte",
            "ctrl", "last",
        ];
        for name in files {
            let bytes: &[u8] = match name {
                "nul-byte" => b"a\0b\r\n",
                "ctrl" => b"a\x1ab\r\n",
                "last" => b"a\r\n\x1a",
                _ => b"a\r\nb\n",
            };
            fs::write(root.join(name), bytes)?;
        }
        let options = ["-c", &format!("core.autocrlf={auto}"), "add", "."];
        git(root, &options)?;
        let expected = git(root, &["ls-files", "--stage", "-z"])?.stdout;
        git(root, &["read-tree", "--empty"])?;
        git(root, &["config", "core.autocrlf", "false"])?;
        success(rgit(root, &options)?)?;
        assert_eq!(
            git(root, &["ls-files", "--stage", "-z"])?.stdout,
            expected,
            "{auto}/{eol}"
        );
        git(root, &["config", "core.autocrlf", auto])?;
        same(root, &["ls-files", "--eol"])?;
        for name in files {
            fs::remove_file(root.join(name))?;
        }
        let mut checkout = vec!["checkout-index", "--"];
        checkout.extend(files);
        git(root, &checkout)?;
        let expected = files
            .iter()
            .map(|name| fs::read(root.join(name)))
            .collect::<std::io::Result<Vec<_>>>()?;
        for name in files {
            fs::remove_file(root.join(name))?;
        }
        success(rgit(root, &checkout)?)?;
        for (name, bytes) in files.iter().zip(expected) {
            assert_eq!(fs::read(root.join(name))?, bytes, "{name} {auto}/{eol}");
        }
    }
    Ok(())
}

// upstream=t0020
#[test]
fn safecrlf_and_utf16_conversion() -> Result {
    let tmp = init("sha256", "files")?;
    let root = tmp.path();
    fs::write(
        root.join(".gitattributes"),
        b"plain text eol=lf\nwide text working-tree-encoding=UTF-16LE eol=crlf\n",
    )?;
    fs::write(root.join("plain"), b"text\r\n")?;
    let args = ["-c", "core.safecrlf=true", "add", "plain"];
    assert!(!git_command(root).args(args).output()?.status.success());
    assert!(!rgit(root, &args)?.status.success());
    assert!(git(root, &["ls-files"])?.stdout.is_empty());
    let warning = rgit(root, &["-c", "core.safecrlf=warn", "add", "plain"])?;
    assert!(String::from_utf8_lossy(&warning.stderr).contains("CRLF will be replaced by LF"));
    success(warning)?;
    let bytes: Vec<u8> = "café\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    fs::write(root.join("wide"), &bytes)?;
    success(rgit(root, &["add", "wide"])?)?;
    assert_eq!(git(root, &["show", ":wide"])?.stdout, "café\n".as_bytes());
    fs::remove_file(root.join("wide"))?;
    success(rgit(root, &["checkout-index", "wide"])?)?;
    assert_eq!(fs::read(root.join("wide"))?, bytes);
    Ok(())
}

// upstream=t3920
#[test]
fn crlf_message_subjects_and_log_encoding() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    tree(root)?;
    git(root, &["config", "i18n.commitEncoding", "ISO-8859-1"])?;
    let id = success(pipe(
        git_command(root),
        &["commit-tree", "HEAD^{tree}", "-F", "-"],
        b"caf\xe9\r\nsecond\r\n\r\nbody\r\n",
    )?)?;
    let rev = std::str::from_utf8(&id)?.trim();
    for encoding in ["UTF-8", "ISO-8859-1"] {
        git(root, &["config", "i18n.logOutputEncoding", encoding])?;
        same(root, &["log", "-1", "--oneline", rev])?;
        same(root, &["log", "-1", "--format=%s|%b", rev])?;
    }
    Ok(())
}

// upstream=t1800
#[test]
fn hook_command_needs_an_extension() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    git(root, &["config", "hook.sample.event", "pre-commit"])?;
    same(root, &["config", "--get", "hook.sample.event"])?;
    refused(
        isolated(root)
            .args(["hook", "run", "pre-commit"])
            .output()?,
        "unknown Git command 'hook'",
    );
    Ok(())
}

// upstream=t5407
// upstream=t7503
// upstream=t7504
#[test]
fn configured_hook_locations_are_inspectable_without_execution() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    git(root, &["config", "core.hooksPath", "local hooks"])?;
    for hook in [
        "post-rewrite",
        "pre-commit",
        "pre-merge-commit",
        "commit-msg",
    ] {
        let path = format!("hooks/{hook}");
        same(root, &["rev-parse", "--git-path", &path])?;
        same(
            root,
            &[
                "-c",
                "core.hooksPath=alternate",
                "rev-parse",
                "--git-path",
                &path,
            ],
        )?;
    }
    assert!(!root.join("local hooks").exists());
    Ok(())
}

// upstream=t5411
// upstream=t5412
#[test]
fn proc_receive_is_rejected_before_advertising_or_reporting() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    git(root, &["config", "receive.procReceiveRefs", "refs/for/"])?;
    same(root, &["config", "--get-all", "receive.procReceiveRefs"])?;
    for mode in ["--advertise-refs", "--stateless-rpc"] {
        refused(
            pipe(isolated(root), &["receive-pack", mode, "."], b"0000")?,
            "unsupported receive-pack configuration",
        );
    }
    assert!(git(root, &["for-each-ref"])?.stdout.is_empty());
    Ok(())
}

const REQUEST: &[u8] = b"protocol=https\nhost=example.invalid\npath=project\n\n";
const SYNTHETIC: &[u8] =
    b"protocol=https\nhost=example.invalid\npath=project\nusername=fixture\npassword=sample\n\n";

// upstream=t0300
#[test]
fn helper_reset_and_http_path() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    git(
        root,
        &["config", "credential.helper", "store --file=unused"],
    )?;
    for enabled in ["true", "false"] {
        let option = format!("credential.useHttpPath={enabled}");
        let args = [
            "-c",
            "credential.helper=",
            "-c",
            &option,
            "credential",
            "fill",
        ];
        let reply = success(pipe(isolated(root), &args, SYNTHETIC)?)?;
        assert_eq!(reply, success(pipe(git_command(root), &args, SYNTHETIC)?)?);
    }
    refused(
        pipe(
            isolated(root),
            &["-c", "credential.helper=", "credential", "fill"],
            REQUEST,
        )?,
        "helper chain returned no credentials",
    );
    assert!(!root.join("unused").exists());
    Ok(())
}

// upstream=t0301
#[test]
fn credential_cache_miss_does_not_start_a_daemon() -> Result {
    let tmp = tempdir()?;
    let root = tmp.path();
    for action in ["get", "erase", "exit"] {
        let result = pipe(
            isolated(root),
            &["credential-cache", "--socket=unused", action],
            if action == "exit" { b"" } else { REQUEST },
        )?;
        if cfg!(unix) {
            assert!(success(result)?.is_empty());
        } else {
            refused(result, "credential-cache requires Unix domain sockets");
        }
    }
    assert!(!root.join("unused").exists());
    Ok(())
}

// upstream=t0302
// upstream=t0303
#[test]
fn credential_approve_and_reject_stay_in_the_selected_store() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    let args = |action| {
        [
            "-c",
            "credential.helper=store --file=fixture-store",
            "-c",
            "credential.useHttpPath=true",
            "credential",
            action,
        ]
    };
    let get = ["credential-store", "--file=fixture-store", "get"];
    assert!(success(pipe(isolated(root), &args("approve"), SYNTHETIC)?)?.is_empty());
    let expected = success(pipe(git_command(root), &get, REQUEST)?)?;
    assert_eq!(expected, b"username=fixture\npassword=sample\n");
    assert_eq!(success(pipe(isolated(root), &get, REQUEST)?)?, expected);
    assert!(
        success(pipe(
            isolated(root),
            &get,
            b"protocol=https\nhost=example.invalid\npath=other\n\n"
        )?)?
        .is_empty()
    );
    assert!(success(pipe(isolated(root), &args("reject"), SYNTHETIC)?)?.is_empty());
    assert!(success(pipe(isolated(root), &get, REQUEST)?)?.is_empty());
    assert!(!root.join(".git-credentials").exists());
    Ok(())
}

// upstream=t9210
// upstream=t9211
#[test]
fn scalar_is_builtin() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    git(root, &["config", "maintenance.repo", "sample"])?;
    same(root, &["config", "--get-all", "maintenance.repo"])?;
    assert!(
        success(isolated(root).args(["scalar", "list"]).output()?)?.is_empty(),
        "isolated global config starts with no registered scalar enlistments"
    );
    let _ = success(
        isolated(root)
            .args(["scalar", "register", "--no-maintenance"])
            .output()?,
    )?;
    let listed = String::from_utf8(success(isolated(root).args(["scalar", "list"]).output()?)?)?;
    let name = root
        .file_name()
        .ok_or("missing root name")?
        .to_string_lossy();
    assert!(
        listed.contains(name.as_ref()),
        "scalar list should report registered repository: {listed}"
    );
    Ok(())
}

// upstream=t9902
// upstream=t9903
#[test]
fn shell_integration_is_limited_to_query_inputs() -> Result {
    let tmp = init("sha1", "files")?;
    let root = tmp.path();
    tree(root)?;
    git(root, &["config", "completion.commands", "custom -hidden"])?;
    same(root, &["config", "--get", "completion.commands"])?;
    same(root, &["symbolic-ref", "--short", "HEAD"])?;
    for name in ["completion", "prompt"] {
        refused(
            isolated(root).args([name, "bash"]).output()?,
            &format!("unknown Git command '{name}'"),
        );
    }
    Ok(())
}
