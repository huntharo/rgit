//! Observe the effect boundary independently of the approval table.
#![forbid(unsafe_code)]

use crate::support::Result;
use std::{fs, io::ErrorKind, net::TcpListener, path::Path, process::Command};

fn refused(root: &Path, args: &[&str], reason: &str, listener: &TcpListener) -> Result {
    let output = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("empty"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_ALLOW_PROTOCOL")
        .env("RGIT_TEST_COUNT_IO", "1")
        .args(args)
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains(reason),
        "{args:?}: {stderr}"
    );
    assert!(!stderr.contains("rgit-test-io create_new"), "{stderr}");
    assert!(matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock));
    Ok(())
}

#[test]
fn push_checks_later_urls_before_contacting_first_peer() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let repo = rgit_core::write::init(root, &Default::default())?;
    let path = repo.git_dir().join("config");
    let config = format!(
        "[remote \"origin\"]\n pushurl = http://{}/first\n pushurl = https://\n",
        listener.local_addr()?
    );
    fs::write(&path, &config)?;
    refused(
        root,
        &["push", "origin", ":refs/heads/topic"],
        "InvalidUrl",
        &listener,
    )?;
    assert_eq!(fs::read(&path)?, config.as_bytes());
    assert!(!repo.git_dir().join("config.lock").exists());
    Ok(())
}

#[test]
fn clone_refuses_execution_and_protocol_grants_before_creation() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let url = format!("http://{}/r", listener.local_addr()?);
    for (key, reason) in [
        ("core.askPass=prompt", "AskPass"),
        ("protocol.file.allow=always", "NetworkOverride"),
    ] {
        refused(root, &["clone", "-c", key, &url, "new"], reason, &listener)?;
        assert_eq!(fs::read_dir(root)?.count(), 0);
    }
    Ok(())
}
