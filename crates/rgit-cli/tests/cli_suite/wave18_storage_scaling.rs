//! A header query must not allocate the advertised blob size.
use crate::support::{Result, git, git_command};
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn packed_batch_check_memory_stays_below_one_blob() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "--bare", "-b", "main"])?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet", "--depth=0"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut pipe = child.stdin.take().ok_or("no import pipe")?;
    writeln!(
        pipe,
        "commit refs/heads/main\ncommitter A <a@a> 1712345678 +0000\ndata 1\nx"
    )?;
    let mib = 1024 * 1024;
    writeln!(pipe, "M 100644 inline large\ndata {}", 96 * mib)?;
    let block = vec![b'x'; mib];
    for _ in 0..96 {
        pipe.write_all(&block)?;
    }
    writeln!(pipe, "\n\ndone")?;
    drop(pipe);
    assert!(child.wait()?.success());
    // Git can unpack a small object count even when one blob is large.
    git(root, &["repack", "-adq"])?;
    git(root, &["multi-pack-index", "write"])?;
    let id = git(root, &["rev-parse", "HEAD:large"])?.stdout;
    let id = std::str::from_utf8(&id)?.trim();
    // Measure only the fresh rgit process, independently of the test runner
    // and Git fixture generator. Check the result before accepting the sample.
    let sample = Command::new("python3")
        .current_dir(root)
        .args([
            "-c",
            r#"import resource, subprocess, sys
oid = sys.argv[2].encode()
out = subprocess.check_output([sys.argv[1], 'cat-file', '--batch-check'], input=(oid + b'\n') * 16)
assert out == (oid + b' blob 100663296\n') * 16, out
print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss // (1024 if sys.platform == 'darwin' else 1))"#,
            env!("CARGO_BIN_EXE_rgit"),
            id,
        ])
        .output()?;
    assert!(
        sample.status.success(),
        "{}",
        String::from_utf8_lossy(&sample.stderr)
    );
    let kib: u64 = std::str::from_utf8(&sample.stdout)?.trim().parse()?;
    eprintln!("cat-file --batch-check peak {kib} KiB");
    assert!((1..64 * 1024).contains(&kib), "{kib} KiB");
    Ok(())
}
