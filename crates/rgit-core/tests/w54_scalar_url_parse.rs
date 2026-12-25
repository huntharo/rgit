//! Seeded MBT and deterministic scaling probes for `url_parse` and `scalar` (PWR-996).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rgit_core::url_parse::{UrlComponent, parse_git_url};
use rgit_core::write::scalar::{
    MaintenanceMode, delete_enlistment, list_enlistments, reconfigure_all, reconfigure_one,
    register_enlistment, unregister_enlistment,
};
use rgit_core::write::{InitOptions, init};
use tempfile::tempdir;

use crate::common::{Result, fsck, git};

/// Tiny deterministic PRNG (SplitMix64) for zero-bloat reproducible MBT.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.range(items.len())]
    }
}

fn generate_candidate_url(rng: &mut SplitMix64) -> String {
    let schemes = [
        "http",
        "https",
        "HTTP",
        "HTTPS",
        "ssh",
        "git",
        "file",
        "ftp",
        "git+ssh",
        "ssh+git",
        "a+b-c.d",
        "1bad",
        "bad_scheme",
        "",
    ];
    let users = [
        "", "user", "USER", "u%20s", "u%40s", "u%2520s", "u%2540s", "u%3a1", "u%ZZ",
    ];
    let passwords = ["", "pass", "p%3Ass", "p%20w", "p%2520w", "p%40x"];
    let hosts = [
        "example.com",
        "EXAMPLE.COM",
        "ex_ample.com",
        "ex-ample.com",
        "[::1]",
        "[2001:DB8::1]",
        "[unclosed",
        "bad host",
        "ex$host",
        "",
    ];
    let ports = [
        "", "80", "443", "0443", "8080", "0", "65535", "65536", "abc", "+80",
    ];
    let paths = [
        "",
        "/",
        "/a/b.git",
        "/a/b/../c",
        "/a/b/..",
        "/a/b/../",
        "/a/b/./",
        "/a//../b",
        "/..",
        "/~user/repo",
        "/~user/../repo",
        "/a%20b/c%2520d",
        "/a%2541b",
        "/a%252fb",
        "/a%ZZb",
        "/a b/c?q=1#frag",
    ];

    match rng.range(10) {
        // Explicit scheme:// URL
        0..=5 => {
            let scheme = *rng.pick(&schemes);
            let mut s = format!("{scheme}://");
            if rng.range(3) == 0 {
                let u = *rng.pick(&users);
                s.push_str(u);
                if rng.range(2) == 0 {
                    s.push(':');
                    s.push_str(rng.pick(&passwords));
                }
                s.push('@');
            }
            s.push_str(rng.pick(&hosts));
            if rng.range(3) == 0 {
                s.push(':');
                s.push_str(rng.pick(&ports));
            }
            s.push_str(rng.pick(&paths));
            s
        }
        // SCP-like syntax
        6..=7 => {
            let scp_hosts = ["github.com", "HOST.COM", "[::1]", "[2001:DB8::1]", "c", ""];
            let scp_paths = [
                "org/repo.git",
                "/abs/repo.git",
                "~alice/repo",
                "~/repo",
                "a/../b",
                "",
                ":bar",
                "a%20b",
                "a%ZZ",
            ];
            let mut s = String::new();
            if rng.range(2) == 0 {
                s.push_str(rng.pick(&["git", "USER", "u:p"]));
                s.push('@');
            }
            s.push_str(rng.pick(&scp_hosts));
            s.push(':');
            s.push_str(rng.pick(&scp_paths));
            s
        }
        // Non-URL / local path candidates
        _ => (*rng.pick(&[
            "/tmp/repo",
            "/a:b",
            "./a:b",
            "rel/path",
            "a/b:c",
            "not a url",
            "",
            "user@host",
        ]))
        .to_owned(),
    }
}

fn cgit_supports_url_parse() -> bool {
    Command::new("git")
        .args(["url-parse", "-c", "host", "https://example.com/a"])
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn url_parse_seeded_mbt_matches_black_box_cgit() -> Result {
    if !cgit_supports_url_parse() {
        return Ok(());
    }
    let runs: usize = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let mut rng = SplitMix64(0x54_9960_0001);
    let components = [
        ("scheme", UrlComponent::Scheme),
        ("user", UrlComponent::User),
        ("password", UrlComponent::Password),
        ("host", UrlComponent::Host),
        ("port", UrlComponent::Port),
        ("path", UrlComponent::Path),
    ];

    // Also include pinned edge cases alongside randomized generation.
    let mut inputs: Vec<String> = vec![
        "https://user:pass@example.com:8443/a/b.git?x=1#frag".into(),
        "http://[::1]:80/a/../b/".into(),
        "https://example.com:00443/a//../b".into(),
        "https://example.com/x%2541y".into(),
        "https://example.com/x%252fy".into(),
        "https://example.com/x%25y".into(),
        "https://user%40name:p%3Ass@example.com/a".into(),
        "ssh://host/~user/a/../b".into(),
        "git@github.com:org/repo.git".into(),
        "host:~user/repo".into(),
        "file:///tmp/repo".into(),
        "file://".into(),
        ":a%ZZ".into(),
        "http://%2f/a%ZZ".into(),
        "u:p@c:org/repo.git".into(),
        "host:a@b".into(),
        "/abs/path".into(),
        "a/b:c".into(),
    ];
    for _ in 0..runs {
        inputs.push(generate_candidate_url(&mut rng));
    }

    for (idx, url) in inputs.iter().enumerate() {
        let native = parse_git_url(url.as_bytes());
        let (comp_name, comp) = components[idx % components.len()];
        let oracle = Command::new("git")
            .args(["url-parse", "-c", comp_name, "--", url])
            .output()?;
        match (&native, oracle.status.success()) {
            (Ok(parsed), true) => {
                let mut expected = parsed.component(comp).to_vec();
                expected.push(b'\n');
                assert_eq!(
                    expected,
                    oracle.stdout,
                    "seed case {idx} url={url:?} component={comp_name}: stdout mismatch\nnative={:?}\ncgit={:?}",
                    String::from_utf8_lossy(&expected),
                    String::from_utf8_lossy(&oracle.stdout)
                );
            }
            (Err(err), false) => {
                assert_eq!(
                    oracle.status.code(),
                    Some(128),
                    "seed case {idx} url={url:?}: unexpected cgit exit code"
                );
                let expected_err = format!("fatal: {err}\n");
                let actual_err = String::from_utf8_lossy(&oracle.stderr);
                assert_eq!(
                    expected_err, actual_err,
                    "seed case {idx} url={url:?}: stderr mismatch"
                );
            }
            (Ok(parsed), false) => {
                panic!(
                    "seed case {idx} url={url:?}: rgit accepted ({parsed:?}) but cgit rejected: {}",
                    String::from_utf8_lossy(&oracle.stderr)
                );
            }
            (Err(err), true) => {
                panic!(
                    "seed case {idx} url={url:?}: rgit rejected ({err}) but cgit accepted with {:?}",
                    String::from_utf8_lossy(&oracle.stdout)
                );
            }
        }
    }
    Ok(())
}

fn with_isolated_global<T>(global_path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    rgit_core::environment::with_overrides(
        vec![
            (
                OsString::from("GIT_CONFIG_NOSYSTEM"),
                Some(OsString::from("1")),
            ),
            (
                OsString::from("GIT_CONFIG_GLOBAL"),
                Some(global_path.as_os_str().to_os_string()),
            ),
            (OsString::from("GIT_CONFIG_COUNT"), None),
        ],
        f,
    )
}

#[test]
fn scalar_state_machine_mbt_matches_independent_model() -> Result {
    let tmp = tempdir()?;
    let root = fs::canonicalize(tmp.path())?;
    let global_cfg = root.join("home").join(".gitconfig");
    let mut rng = SplitMix64(0x54_9960_0002);

    // Independent model: set of currently registered worktree paths and live enlistments.
    let mut model_registered: BTreeSet<PathBuf> = BTreeSet::new();
    let mut live_enlistments: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut next_id = 0usize;

    with_isolated_global(&global_cfg, || {
        for step in 0..32 {
            let op = if live_enlistments.is_empty() {
                0
            } else {
                rng.range(6)
            };
            match op {
                // Create & register a new enlistment (half with src/, half without)
                0 => {
                    let enlist = root.join(format!("enlist_{next_id}"));
                    let with_src = next_id.is_multiple_of(2);
                    next_id += 1;
                    let wt = if with_src {
                        enlist.join("src")
                    } else {
                        enlist.clone()
                    };
                    init(&wt, &InitOptions::default())?;
                    let wt_canon = fs::canonicalize(&wt)?;
                    let paths = register_enlistment(&root, &enlist, MaintenanceMode::Disable)?;
                    assert_eq!(paths.worktree_root, wt_canon, "step {step}");
                    model_registered.insert(wt_canon.clone());
                    live_enlistments.push((fs::canonicalize(&enlist)?, wt_canon));
                }
                // Re-register existing (must deduplicate!)
                1 => {
                    let idx = rng.range(live_enlistments.len());
                    let (enlist, wt) = live_enlistments[idx].clone();
                    let paths = register_enlistment(&root, &enlist, MaintenanceMode::Keep)?;
                    assert_eq!(paths.worktree_root, wt, "step {step}");
                    model_registered.insert(wt);
                }
                // Unregister an existing enlistment
                2 => {
                    let idx = rng.range(live_enlistments.len());
                    let (enlist, wt) = live_enlistments[idx].clone();
                    unregister_enlistment(&root, &enlist)?;
                    model_registered.remove(&wt);
                }
                // Reconfigure one
                3 => {
                    let idx = rng.range(live_enlistments.len());
                    let (enlist, wt) = live_enlistments[idx].clone();
                    let paths = reconfigure_one(&root, &enlist, MaintenanceMode::Keep)?;
                    assert_eq!(paths.worktree_root, wt, "step {step}");
                }
                // Simulate an out-of-band directory deletion then reconfigure --all (stale pruning)
                4 => {
                    let idx = rng.range(live_enlistments.len());
                    let (enlist, wt) = live_enlistments.remove(idx);
                    fs::remove_dir_all(&enlist)?;
                    let was_registered = model_registered.remove(&wt);
                    let (report, _) = reconfigure_all(&root, &[], MaintenanceMode::Keep)?;
                    assert_eq!(
                        report.pruned_stale.contains(&wt),
                        was_registered,
                        "step {step}: stale pruning mismatch for {}",
                        wt.display()
                    );
                    assert!(report.failed.is_empty(), "step {step}: {:?}", report.failed);
                }
                // Safe delete_enlistment
                _ => {
                    let idx = rng.range(live_enlistments.len());
                    let (enlist, wt) = live_enlistments.remove(idx);
                    delete_enlistment(&root, &root, &enlist)?;
                    assert!(!enlist.exists(), "step {step}: enlistment still exists");
                    model_registered.remove(&wt);
                }
            }

            // Snapshot invariant check after EVERY step:
            let (listed, _) = list_enlistments(&root, &[])?;
            let listed_set: BTreeSet<PathBuf> = listed
                .iter()
                .map(|b| PathBuf::from(String::from_utf8_lossy(b).into_owned()))
                .collect();
            assert_eq!(
                listed.len(),
                listed_set.len(),
                "step {step}: duplicate entries in scalar list"
            );
            assert_eq!(
                listed_set, model_registered,
                "step {step}: scalar.repo diverged from independent model"
            );
        }

        // Verify every surviving repository passes strict C Git fsck.
        for (_, wt) in &live_enlistments {
            fsck(wt)?;
            let many = git(wt, &["config", "--local", "--get", "feature.manyFiles"])?;
            assert_eq!(many.stdout, b"true\n");
        }
        Ok(())
    })
}

#[test]
fn scalar_list_and_reconfigure_all_scale_linearly() -> Result {
    let tmp = tempdir()?;
    let root = fs::canonicalize(tmp.path())?;
    let mut list_scans = Vec::new();
    let mut reconf_writes = Vec::new();

    for n in [8usize, 16, 32] {
        let case_dir = root.join(format!("n_{n}"));
        fs::create_dir_all(&case_dir)?;
        let global_cfg = case_dir.join(".gitconfig");

        // Build global config with n/2 live repos and n/2 stale missing paths.
        let mut cfg_text = String::from("[scalar]\n");
        for i in 0..n {
            let dir = case_dir.join(format!("repo_{i}"));
            if i.is_multiple_of(2) {
                init(&dir, &InitOptions::default())?;
            }
            cfg_text.push_str(&format!("\trepo = {}\n", dir.display()));
        }
        fs::write(&global_cfg, cfg_text)?;

        let (list_c, reconf_c) = with_isolated_global(&global_cfg, || {
            let (entries, list_c) = list_enlistments(&case_dir, &[])?;
            assert_eq!(entries.len(), n);
            assert_eq!(list_c.config_reads, 1);

            let (report, reconf_c) = reconfigure_all(&case_dir, &[], MaintenanceMode::Keep)?;
            assert_eq!(report.reconfigured.len(), n / 2);
            assert_eq!(report.pruned_stale.len(), n / 2);
            assert!(report.failed.is_empty());
            // Strictly 1 global config read + (n/2 local config writes + 1 batched stale prune).
            assert_eq!(reconf_c.config_reads, 1);
            assert_eq!(reconf_c.config_writes, n / 2 + 1);
            Ok((list_c, reconf_c))
        })?;
        list_scans.push(list_c.entries_scanned);
        reconf_writes.push(reconf_c.config_writes);
    }

    // Verify 4n/n scaling ratio stays strictly linear (<= 4.5x, never quadratic 16x).
    assert!(
        list_scans[2] <= list_scans[0] * 5,
        "list_enlistments scan count grew superlinearly: {list_scans:?}"
    );
    assert!(
        reconf_writes[2] <= reconf_writes[0] * 5,
        "reconfigure_all write count grew superlinearly: {reconf_writes:?}"
    );
    Ok(())
}
