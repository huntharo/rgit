//! PWR-1073. Independent fixtures compared with the installed Git.
use crate::support::{Result, git, same};
use std::fs;

fn repository(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    git(
        dir.path(),
        &["init", "-qb", "main", &format!("--object-format={hash}")],
    )?;
    Ok(dir)
}

#[test]
fn function_headers_context_and_separators() -> Result {
    let dir = repository("sha1")?;
    let root = dir.path();
    let text = b"// lead\n\n// doc\none() {\n  a\n  hit1\n  b\n  c\n  hit2\n}\n\n// doc\ntwo() {\n  a\n  hit3\n}\n \t\n\nthree() {\n  hit4\n}\n\n";
    fs::write(root.join("a"), text)?;
    fs::write(root.join("b"), &text[..text.len() - 2])?;
    git(root, &["add", "."])?;
    for args in [
        &["grep", "-pn", "hit"][..],
        &["grep", "--show-function", "-n", "-C1", "hit"],
        &["grep", "-p", "-A5", "-B3", "hit"],
        &["grep", "-p", "-n", "two()"],
        &["grep", "-p", "--heading", "--break", "hit"],
        &["grep", "-W", "hit"],
        &[
            "grep",
            "--function-context",
            "-n",
            "-e",
            "hit1",
            "-e",
            "hit4",
        ],
        &["grep", "-Wp", "-n", "two()"],
        &["grep", "-W", "-A3", "-B4", "--column", "hit"],
        &["grep", "-W", "-n", "--heading", "--break", "hit"],
        &["grep", "-W", "-c", "hit"],
        &["grep", "-W", "-n", "lead"],
        &["grep", "-W", "-n", "absent"],
    ] {
        same(root, args)?;
    }
    Ok(())
}

#[test]
fn grep_uses_configured_and_builtin_headings_across_sources() -> Result {
    let dir = repository("sha256")?;
    let root = dir.path();
    fs::write(
        root.join(".gitattributes"),
        "*.py diff=python\n*.rs diff=rust\n*.c diff=cpp\n*.custom diff=wave\n",
    )?;
    fs::write(
        root.join("a.py"),
        "class A:\n    def run(self):\n        hit()\n\n    def stop(self):\n        pass\n",
    )?;
    fs::write(
        root.join("a.rs"),
        "impl A {\n    fn run() {\n        hit();\n    }\n}\n",
    )?;
    fs::write(
        root.join("a.c"),
        "// doc\nint run(void)\n{\n  hit();\n}\n\nint other(void);\n",
    )?;
    fs::write(
        root.join("a.custom"),
        "% section\n% skip\ntext\nhit\n\n% next\n",
    )?;
    git(root, &["config", "diff.wave.xfuncname", "!^% skip\n^%"])?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "drivers"])?;
    for args in [
        &["grep", "-p", "-n", "hit"][..],
        &["grep", "-W", "--cached", "hit"],
        &["grep", "-W", "-p", "hit", "HEAD"],
        &["grep", "-p", "hit", "HEAD^{tree}"],
        &[
            "-c",
            "diff.wave.xfuncname=^text",
            "grep",
            "-p",
            "hit",
            "--",
            "a.custom",
        ],
    ] {
        same(root, args)?;
    }
    fs::remove_file(root.join(".gitattributes"))?;
    same(root, &["grep", "-p", "--cached", "hit"])?;
    fs::write(root.join(".gitattributes"), "")?;
    same(root, &["grep", "-W", "hit", "HEAD"])?;
    same(root, &["--attr-source=HEAD", "grep", "-W", "hit"])?;
    Ok(())
}
