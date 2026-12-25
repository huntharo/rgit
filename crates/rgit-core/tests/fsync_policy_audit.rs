//! Deterministic fsync-counter matrix, seeded config-precedence MBT,
//! n/2n/4n scaling audit, and failpoint crash-recovery DST for PWR-987
//! (`core.fsync`, `core.fsyncMethod`, and deprecated `core.fsyncObjectFiles`).

use crate::common;

use std::fs;
use std::path::Path;

use common::{Result, fsck, git};
use rgit_core::maintenance::RepackOptions;
use rgit_core::store::config::Entry;
use rgit_core::write::{
    AddOptions, CommitRequest, LocalRepository, MergePolicy, Signature, SwitchTarget,
};
use rgit_core::{
    BStr, FsyncComponent, FsyncComponents, FsyncMethod, FsyncPolicy, Repository, measure_fsync,
    with_config_overrides, with_external_fsync_config, with_fsync_policy,
};
use std::ffi::OsString;
use tempfile::tempdir;

fn test_signature() -> Signature {
    Signature {
        name: b"Test User".to_vec(),
        email: b"test@example.invalid".to_vec(),
        seconds: 1_767_225_600,
        offset_minutes: 0,
    }
}

fn commit_request(message: &[u8]) -> CommitRequest {
    CommitRequest {
        author: test_signature(),
        committer: test_signature(),
        message: message.to_vec(),
        allow_empty: false,
    }
}

fn make_diverged_repo(root: &Path, files: usize) -> Result {
    git(root, &["init", "-qb", "main"])?;
    for i in 0..files {
        let dir = root.join(format!("d{}", i % 4));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(format!("f{i}.txt")), format!("base-{i}\n"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["checkout", "-qb", "side"])?;
    fs::write(root.join("side.txt"), "side branch change\n")?;
    git(root, &["add", "side.txt"])?;
    git(root, &["commit", "-qm", "side commit"])?;
    git(root, &["checkout", "-q", "main"])?;
    Ok(())
}

/// Serialize counter-measuring tests that exercise process-wide batch
/// `UNFLUSHED` state so concurrent `Batch` tests in `core_suite` never steal
/// each other's settle barriers.
static FSYNC_COUNTER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Deterministic fsync-counter matrix across `none`, default
/// (`committed,-loose-object`), `all` (all 4 methods), and single-component
/// isolation on real `add`, `commit`, `switch`, `merge`, `repack`, and
/// `commit-graph write`.
#[test]
fn fsync_policy_counters_match_component_and_method_matrix() -> Result {
    let _guard = FSYNC_COUNTER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // 1. core.fsync=none issues ZERO file syncs, ZERO dir syncs, ZERO full barriers
    //    across every single write & maintenance command.
    {
        let dir = tempdir()?;
        make_diverged_repo(dir.path(), 6)?;
        git(dir.path(), &["config", "core.fsync", "none"])?;
        fs::write(dir.path().join("d0/f0.txt"), "none-edit\n")?;

        let (res, fsync_counts) = measure_fsync(|| -> Result {
            let repo = Repository::discover(dir.path())?;
            assert_eq!(repo.fsync_policy()?, FsyncPolicy::none());
            repo.add_with_options(&[BStr::new(b"d0/f0.txt")], AddOptions::default())?;
            repo.commit(&commit_request(b"none commit"))?;
            let local = LocalRepository::discover(dir.path())?;
            local.switch(SwitchTarget::Existing(b"side"))?;
            local.switch(SwitchTarget::Existing(b"main"))?;
            let repo = Repository::discover(dir.path())?;
            repo.merge(
                b"side",
                MergePolicy::NoFastForward,
                &commit_request(b"merge"),
            )?;
            repo.repack(RepackOptions {
                all: true,
                delete: true,
                ..RepackOptions::default()
            })?;
            repo.write_commit_graph()?;
            Ok(())
        });
        res?;
        assert_eq!(
            fsync_counts.total_syncs(),
            0,
            "core.fsync=none must issue 0 syncs: {fsync_counts:?}"
        );
        fsck(dir.path())?;
    }

    // 2. Default core.fsync (unset -> committed,-loose-object, method=fsync):
    //    - 0 syncs on add, commit, switch, merge
    //    - >0 Pack + PackMetadata syncs on repack (with 0 full barriers)
    //    - >0 CommitGraph syncs on commit-graph write (with 0 full barriers)
    {
        let dir = tempdir()?;
        make_diverged_repo(dir.path(), 6)?;
        fs::write(dir.path().join("d0/f0.txt"), "default-edit\n")?;

        let (daily_res, daily_counts) = measure_fsync(|| -> Result {
            let repo = Repository::discover(dir.path())?;
            assert_eq!(repo.fsync_policy()?, FsyncPolicy::default());
            repo.add_with_options(&[BStr::new(b"d0/f0.txt")], AddOptions::default())?;
            repo.commit(&commit_request(b"default commit"))?;
            let local = LocalRepository::discover(dir.path())?;
            local.switch(SwitchTarget::Existing(b"side"))?;
            local.switch(SwitchTarget::Existing(b"main"))?;
            let repo = Repository::discover(dir.path())?;
            repo.merge(
                b"side",
                MergePolicy::NoFastForward,
                &commit_request(b"default merge"),
            )?;
            Ok(())
        });
        daily_res?;
        assert_eq!(
            daily_counts.total_syncs(),
            0,
            "default core.fsync must issue 0 syncs on add/commit/switch/merge: {daily_counts:?}"
        );

        let (repack_res, repack_counts) = measure_fsync(|| -> Result {
            let repo = Repository::discover(dir.path())?;
            repo.repack(RepackOptions {
                all: true,
                delete: true,
                ..RepackOptions::default()
            })?;
            Ok(())
        });
        repack_res?;
        assert!(
            repack_counts.file_syncs_for(FsyncComponent::Pack) > 0,
            "default core.fsync must sync packfiles on repack: {repack_counts:?}"
        );
        assert!(
            repack_counts.file_syncs_for(FsyncComponent::PackMetadata) > 0,
            "default core.fsync must sync pack metadata on repack: {repack_counts:?}"
        );
        assert_eq!(
            repack_counts.full_barriers, 0,
            "default core.fsyncMethod=fsync must not issue F_FULLFSYNC barriers: {repack_counts:?}"
        );

        let (cg_res, cg_counts) = measure_fsync(|| -> Result {
            let repo = Repository::discover(dir.path())?;
            repo.write_commit_graph()?;
            Ok(())
        });
        cg_res?;
        assert!(
            cg_counts.file_syncs_for(FsyncComponent::CommitGraph) > 0,
            "default core.fsync must sync commit-graph: {cg_counts:?}"
        );
        assert_eq!(cg_counts.full_barriers, 0, "{cg_counts:?}");
        fsck(dir.path())?;
    }

    // 3. core.fsync=all across all 4 core.fsyncMethod variants:
    //    every component & parent dir (on Unix) is synced, and full_barriers
    //    is 0 under fsync/writeout-only and >0 under batch/full on macOS.
    let mut batch_barriers = 0usize;
    let mut full_barriers = 0usize;
    for (method_name, method) in [
        ("fsync", FsyncMethod::Fsync),
        ("writeout-only", FsyncMethod::WriteoutOnly),
        ("batch", FsyncMethod::Batch),
        ("full", FsyncMethod::Full),
    ] {
        let dir = tempdir()?;
        make_diverged_repo(dir.path(), 8)?;
        git(dir.path(), &["config", "core.fsync", "all"])?;
        git(dir.path(), &["config", "core.fsyncMethod", method_name])?;
        for i in 0..8 {
            fs::write(
                dir.path().join(format!("d{}/f{i}.txt", i % 4)),
                format!("all-{method_name}-{i}\n"),
            )?;
        }

        let (res, counts) = measure_fsync(|| -> Result {
            let repo = Repository::discover(dir.path())?;
            assert_eq!(
                repo.fsync_policy()?,
                FsyncPolicy {
                    components: FsyncComponents::ALL,
                    method,
                }
            );
            repo.add_with_options(
                &[],
                AddOptions {
                    update: true,
                    ..AddOptions::default()
                },
            )?;
            repo.commit(&commit_request(b"all commit"))?;
            let local = LocalRepository::discover(dir.path())?;
            local.switch(SwitchTarget::Existing(b"side"))?;
            let repo = Repository::discover(dir.path())?;
            repo.repack(RepackOptions {
                all: true,
                delete: true,
                ..RepackOptions::default()
            })?;
            repo.write_commit_graph()?;
            Ok(())
        });
        res?;
        for comp in [
            FsyncComponent::LooseObject,
            FsyncComponent::Index,
            FsyncComponent::Reference,
            FsyncComponent::Worktree,
            FsyncComponent::Pack,
            FsyncComponent::PackMetadata,
            FsyncComponent::CommitGraph,
        ] {
            assert!(
                counts.file_syncs_for(comp) > 0,
                "core.fsync=all method={method_name} must sync {comp:?}: {counts:?}"
            );
            if cfg!(unix) {
                assert!(
                    counts.dir_syncs_for(comp) > 0,
                    "core.fsync=all method={method_name} must dir-sync {comp:?} on Unix: {counts:?}"
                );
            }
        }
        assert_eq!(
            counts.total_syncs(),
            counts.file_syncs + counts.dir_syncs + counts.settle_barriers,
            "total_syncs must not double-count inline full barriers: {counts:?}"
        );
        match method {
            FsyncMethod::Fsync | FsyncMethod::WriteoutOnly => {
                assert_eq!(
                    counts.settle_barriers, 0,
                    "method={method_name} must not run settle barriers: {counts:?}"
                );
                assert_eq!(
                    counts.full_barriers, 0,
                    "method={method_name} must not issue F_FULLFSYNC barriers: {counts:?}"
                );
            }
            FsyncMethod::Batch => {
                batch_barriers = counts.full_barriers;
                if cfg!(unix) {
                    assert!(
                        counts.settle_barriers > 0,
                        "method=batch must settle at least one barrier: {counts:?}"
                    );
                }
                if cfg!(target_os = "macos") {
                    assert_eq!(
                        counts.full_barriers, counts.settle_barriers,
                        "method=batch full_barriers must match settle_barriers on macOS: {counts:?}"
                    );
                }
            }
            FsyncMethod::Full => {
                full_barriers = counts.full_barriers;
                assert_eq!(
                    counts.settle_barriers, 0,
                    "method=full must not queue batch settle barriers: {counts:?}"
                );
                if cfg!(target_os = "macos") {
                    assert_eq!(
                        counts.full_barriers,
                        counts.file_syncs + counts.dir_syncs,
                        "method=full on macOS must count every file+dir sync as a full barrier without double-counting total_syncs: {counts:?}"
                    );
                } else {
                    assert_eq!(counts.full_barriers, 0, "{counts:?}");
                }
            }
        }
        fsck(dir.path())?;
    }
    if cfg!(target_os = "macos") {
        assert!(
            batch_barriers < full_barriers,
            "batch ({batch_barriers}) should coalesce drive barriers vs full ({full_barriers})"
        );
    }

    // 4. Component isolation: enabling only loose-object or only index syncs
    //    strictly that component and leaves all other components at 0.
    {
        let dir = tempdir()?;
        make_diverged_repo(dir.path(), 4)?;
        fs::write(dir.path().join("d0/f0.txt"), "iso-loose\n")?;
        let (res, counts) = measure_fsync(|| {
            with_fsync_policy(
                FsyncPolicy {
                    components: FsyncComponents::LOOSE_OBJECT,
                    method: FsyncMethod::Fsync,
                },
                || -> Result {
                    let repo = Repository::discover(dir.path())?;
                    repo.add_with_options(&[BStr::new(b"d0/f0.txt")], AddOptions::default())?;
                    repo.commit(&commit_request(b"iso loose"))?;
                    Ok(())
                },
            )
        });
        res?;
        assert!(counts.file_syncs_for(FsyncComponent::LooseObject) > 0);
        assert_eq!(counts.file_syncs_for(FsyncComponent::Index), 0);
        assert_eq!(counts.file_syncs_for(FsyncComponent::Reference), 0);
        assert_eq!(counts.dir_syncs_for(FsyncComponent::Index), 0);
        assert_eq!(counts.dir_syncs_for(FsyncComponent::Reference), 0);

        fs::write(dir.path().join("d1/f1.txt"), "iso-index\n")?;
        let (res, counts) = measure_fsync(|| {
            with_fsync_policy(
                FsyncPolicy {
                    components: FsyncComponents::INDEX,
                    method: FsyncMethod::Fsync,
                },
                || -> Result {
                    let repo = Repository::discover(dir.path())?;
                    repo.add_with_options(&[BStr::new(b"d1/f1.txt")], AddOptions::default())?;
                    Ok(())
                },
            )
        });
        res?;
        assert_eq!(counts.file_syncs_for(FsyncComponent::LooseObject), 0);
        assert!(counts.file_syncs_for(FsyncComponent::Index) > 0);
        fsck(dir.path())?;
    }

    Ok(())
}

// --- Seeded MBT: independent specification oracle for config parsing & precedence ---

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

/// Independent bitmask oracle derived directly from public `git-config(1)`
/// rules and PWR-987 extensions (never calling `FsyncPolicy` internals).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OracleState {
    loose_object: bool,
    pack: bool,
    pack_metadata: bool,
    commit_graph: bool,
    index: bool,
    reference: bool,
    worktree: bool,
    derived_metadata: bool,
    method: FsyncMethod,
}

impl OracleState {
    fn default_components() -> Self {
        Self {
            loose_object: false,
            pack: true,
            pack_metadata: true,
            commit_graph: true,
            index: false,
            reference: false,
            worktree: false,
            derived_metadata: true,
            method: FsyncMethod::Fsync,
        }
    }

    fn clear(&mut self) {
        self.loose_object = false;
        self.pack = false;
        self.pack_metadata = false;
        self.commit_graph = false;
        self.index = false;
        self.reference = false;
        self.worktree = false;
        self.derived_metadata = false;
    }

    fn set_all(&mut self, value: bool) {
        self.loose_object = value;
        self.pack = value;
        self.pack_metadata = value;
        self.commit_graph = value;
        self.index = value;
        self.reference = value;
        self.worktree = value;
        self.derived_metadata = value;
    }

    fn apply_fsync(&mut self, raw: &str) {
        if raw.is_empty() {
            let method = self.method;
            *self = Self::default_components();
            self.method = method;
            return;
        }
        for tok in raw.split(',') {
            if tok.is_empty() {
                continue;
            }
            let (neg, name) = match tok.strip_prefix('-') {
                Some(rest) => (true, rest.to_ascii_lowercase()),
                None => (false, tok.to_ascii_lowercase()),
            };
            let v = !neg;
            match name.as_str() {
                "none" => self.clear(),
                "default" => {
                    let method = self.method;
                    *self = Self::default_components();
                    self.method = method;
                }
                "all" => self.set_all(v),
                "loose-object" => self.loose_object = v,
                "pack" => self.pack = v,
                "pack-metadata" | "multi-pack-index" | "bitmap" => self.pack_metadata = v,
                "commit-graph" => self.commit_graph = v,
                "index" => self.index = v,
                "reference" => self.reference = v,
                "worktree" => self.worktree = v,
                "objects" => {
                    self.loose_object = v;
                    self.pack = v;
                }
                "derived-metadata" => {
                    self.pack_metadata = v;
                    self.commit_graph = v;
                    self.derived_metadata = v;
                }
                "committed" => {
                    self.loose_object = v;
                    self.pack = v;
                    self.pack_metadata = v;
                    self.commit_graph = v;
                    self.derived_metadata = v;
                }
                "added" => {
                    self.loose_object = v;
                    self.pack = v;
                    self.pack_metadata = v;
                    self.commit_graph = v;
                    self.derived_metadata = v;
                    self.index = v;
                }
                other => panic!("unexpected oracle token {other}"),
            }
        }
    }

    fn matches(&self, policy: FsyncPolicy) -> bool {
        policy.method == self.method
            && policy.should_sync(FsyncComponent::LooseObject) == self.loose_object
            && policy.should_sync(FsyncComponent::Pack) == self.pack
            && policy.should_sync(FsyncComponent::PackMetadata) == self.pack_metadata
            && policy.should_sync(FsyncComponent::CommitGraph) == self.commit_graph
            && policy.should_sync(FsyncComponent::Index) == self.index
            && policy.should_sync(FsyncComponent::Reference) == self.reference
            && policy.should_sync(FsyncComponent::Worktree) == self.worktree
            && policy.should_sync(FsyncComponent::DerivedMetadata) == self.derived_metadata
    }
}

fn randomize_case(rng: &mut SplitMix64, s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphabetic() && rng.bool() {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect()
}

fn make_entry(name: &str, value: Option<&str>) -> Entry {
    Entry {
        section: b"core".to_vec().into(),
        subsection: None,
        name: name.as_bytes().to_vec(),
        value: value.map(|v| v.as_bytes().to_vec()),
    }
}

#[test]
fn fsync_config_precedence_mbt_matches_spec_oracle() -> Result {
    let runs: usize = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);

    const TOKENS: &[&str] = &[
        "none",
        "default",
        "all",
        "-all",
        "committed",
        "-committed",
        "added",
        "-added",
        "objects",
        "-objects",
        "derived-metadata",
        "-derived-metadata",
        "loose-object",
        "-loose-object",
        "pack",
        "-pack",
        "pack-metadata",
        "-pack-metadata",
        "multi-pack-index",
        "-multi-pack-index",
        "bitmap",
        "-bitmap",
        "commit-graph",
        "-commit-graph",
        "index",
        "-index",
        "reference",
        "-reference",
        "worktree",
        "-worktree",
    ];
    const METHODS: &[(&str, FsyncMethod)] = &[
        ("fsync", FsyncMethod::Fsync),
        ("writeout-only", FsyncMethod::WriteoutOnly),
        ("batch", FsyncMethod::Batch),
        ("full", FsyncMethod::Full),
    ];
    const OBJ_FILES: &[Option<&str>] = &[
        Some("true"),
        Some("yes"),
        Some("1"),
        Some("false"),
        Some("no"),
        Some("0"),
        Some("batch"),
        None,
    ];

    let dir = tempdir()?;
    git(dir.path(), &["init", "-qb", "main"])?;
    git(dir.path(), &["config", "extensions.worktreeConfig", "true"])?;

    for seed in 0..runs {
        let mut rng = SplitMix64(0x987_0001_u64.wrapping_add(seed as u64));
        let mut oracle = OracleState::default_components();
        let mut saw_fsync = false;
        let mut explicit_method: Option<FsyncMethod> = None;
        let mut obj_setting: Option<&str> = None;

        // 5 precedence layers: pre_repo -> local -> worktree -> env_command -> cli
        let mut layers: [Vec<(String, Option<String>)>; 5] = Default::default();
        for layer in &mut layers {
            let count = rng.range(4);
            for _ in 0..count {
                match rng.range(3) {
                    0 => {
                        // core.fsync
                        let val = if rng.range(6) == 0 {
                            String::new()
                        } else {
                            let n = 1 + rng.range(4);
                            (0..n)
                                .map(|_| {
                                    let tok = TOKENS[rng.range(TOKENS.len())];
                                    randomize_case(&mut rng, tok)
                                })
                                .collect::<Vec<_>>()
                                .join(",")
                        };
                        oracle.apply_fsync(&val);
                        saw_fsync = true;
                        layer.push(("fsync".into(), Some(val)));
                    }
                    1 => {
                        // core.fsyncMethod
                        let (m_str, m_val) = METHODS[rng.range(METHODS.len())];
                        explicit_method = Some(m_val);
                        oracle.method = m_val;
                        layer.push(("fsyncMethod".into(), Some(randomize_case(&mut rng, m_str))));
                    }
                    _ => {
                        // core.fsyncObjectFiles
                        let raw = OBJ_FILES[rng.range(OBJ_FILES.len())];
                        obj_setting = raw.or(Some("true"));
                        layer.push((
                            "fsyncObjectFiles".into(),
                            raw.map(|s| randomize_case(&mut rng, s)),
                        ));
                    }
                }
            }
        }
        if !saw_fsync {
            match obj_setting {
                Some("true" | "yes" | "1") => oracle.loose_object = true,
                Some("batch") => {
                    oracle.loose_object = true;
                    if explicit_method.is_none() {
                        oracle.method = FsyncMethod::Batch;
                    }
                }
                Some("false" | "no" | "0") => oracle.loose_object = false,
                _ => {}
            }
        }

        // Verify pure entry resolution on every seed.
        let all_entries: Vec<Entry> = layers
            .iter()
            .flatten()
            .map(|(k, v)| make_entry(k, v.as_deref()))
            .collect();
        let resolved = FsyncPolicy::resolve_entries(&all_entries)?;
        assert!(
            oracle.matches(resolved),
            "seed={seed}: resolve_entries={resolved:?} oracle={oracle:?} layers={layers:?}"
        );

        // On every 10th seed, exercise full end-to-end Repository::fsync_policy()
        // across real .git/config, .git/config.worktree, external config, and -c overrides!
        if seed % 10 == 0 {
            let format_cfg = |items: &[(String, Option<String>)]| -> String {
                let mut out = String::from("[core]\n");
                for (k, v) in items {
                    match v {
                        Some(val) => out.push_str(&format!("\t{k} = {val}\n")),
                        None => out.push_str(&format!("\t{k}\n")),
                    }
                }
                out
            };
            let base_cfg = format!(
                "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tbare = false\n[extensions]\n\tworktreeConfig = true\n{}",
                format_cfg(&layers[1])
            );
            fs::write(dir.path().join(".git/config"), base_cfg)?;
            fs::write(
                dir.path().join(".git/config.worktree"),
                format_cfg(&layers[2]),
            )?;

            let pre_repo: Vec<Entry> = layers[0]
                .iter()
                .map(|(k, v)| make_entry(k, v.as_deref()))
                .collect();
            let env_cmd: Vec<Entry> = layers[3]
                .iter()
                .map(|(k, v)| make_entry(k, v.as_deref()))
                .collect();
            let cli_args: Vec<OsString> = layers[4]
                .iter()
                .map(|(k, v)| match v {
                    Some(val) => OsString::from(format!("core.{k}={val}")),
                    None => OsString::from(format!("core.{k}")),
                })
                .collect();
            let base_policy = FsyncPolicy::resolve_entries(pre_repo.iter().chain(env_cmd.iter()))?;
            let actual = with_external_fsync_config(pre_repo, env_cmd, base_policy, || {
                with_config_overrides(&cli_args, || -> Result<FsyncPolicy> {
                    let repo = Repository::discover(dir.path())?;
                    Ok(repo.fsync_policy()?)
                })
            })??;
            assert!(
                oracle.matches(actual),
                "seed={seed}: repo.fsync_policy()={actual:?} oracle={oracle:?} layers={layers:?}"
            );
        }
    }

    // Pinned edge cases: malformed config always fails closed on Repository::discover.
    for bad_line in [
        "\tfsync = invalid-token\n",
        "\tfsync = -none\n",
        "\tfsync\n",
        "\tfsyncMethod = bogus\n",
        "\tfsyncMethod\n",
        "\tfsyncObjectFiles = maybe\n",
    ] {
        let cfg = format!(
            "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n{bad_line}"
        );
        fs::write(dir.path().join(".git/config"), cfg)?;
        let _ = fs::remove_file(dir.path().join(".git/config.worktree"));
        assert!(
            Repository::discover(dir.path()).is_err(),
            "expected Repository::discover to reject {bad_line:?}"
        );
    }

    Ok(())
}

/// Scaling audit (`rgit-scaling-audit`): controlled `n`, `2n`, `4n` growth
/// probe over deterministic fsync counts across default, `all+batch`, and
/// `all+fsync` policies.
#[test]
fn fsync_count_scaling_across_n_2n_4n() -> Result {
    let _guard = FSYNC_COUNTER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let run_scale = |n: usize, policy: FsyncPolicy| -> Result<rgit_core::FsyncCounts> {
        let dir = tempdir()?;
        git(dir.path(), &["init", "-qb", "main"])?;
        for i in 0..n {
            let sub = dir.path().join(format!("d{}", i % 8));
            fs::create_dir_all(&sub)?;
            fs::write(sub.join(format!("f{i}.txt")), format!("v0-{i}\n"))?;
        }
        git(dir.path(), &["add", "."])?;
        git(dir.path(), &["commit", "-qm", "base"])?;
        for i in 0..n {
            fs::write(
                dir.path().join(format!("d{}/f{i}.txt", i % 8)),
                format!("v1-{n}-{i}\n"),
            )?;
        }
        let (res, counts) = measure_fsync(|| {
            with_fsync_policy(policy, || -> Result {
                let repo = Repository::discover(dir.path())?;
                repo.add_with_options(
                    &[],
                    AddOptions {
                        update: true,
                        ..AddOptions::default()
                    },
                )?;
                repo.commit(&commit_request(b"scale edit"))?;
                Ok(())
            })
        });
        res?;
        fsck(dir.path())?;
        Ok(counts)
    };

    // 1. Default policy: strictly 0 syncs at n=16, 2n=32, 4n=64.
    for n in [16, 32, 64] {
        let counts = run_scale(n, FsyncPolicy::default())?;
        assert_eq!(
            counts.total_syncs(),
            0,
            "default policy must keep 0 syncs at n={n}: {counts:?}"
        );
    }

    // 2. core.fsync=all + batch: linear file syncs (no O(n^2)), bounded O(1)
    //    drive barriers per batch window.
    let batch_policy = FsyncPolicy {
        components: FsyncComponents::ALL,
        method: FsyncMethod::Batch,
    };
    let b16 = run_scale(16, batch_policy)?;
    let b32 = run_scale(32, batch_policy)?;
    let b64 = run_scale(64, batch_policy)?;
    assert!(
        b16.file_syncs > 0 && b32.file_syncs > b16.file_syncs && b64.file_syncs > b32.file_syncs
    );
    assert!(
        b64.file_syncs <= b16.file_syncs * 5,
        "batch file_syncs must scale linearly, not quadratically: n16={b16:?} n32={b32:?} n64={b64:?}"
    );
    if cfg!(unix) {
        assert!(
            b64.settle_barriers <= b16.settle_barriers + 3,
            "batch settle_barriers must stay O(1)/batched across 4x growth: n16={b16:?} n64={b64:?}"
        );
    }

    // 3. core.fsync=all + fsync: 0 F_FULLFSYNC barriers and linear file syncs.
    let fsync_policy = FsyncPolicy {
        components: FsyncComponents::ALL,
        method: FsyncMethod::Fsync,
    };
    let f16 = run_scale(16, fsync_policy)?;
    let f64 = run_scale(64, fsync_policy)?;
    assert_eq!(f16.full_barriers, 0);
    assert_eq!(f64.full_barriers, 0);
    assert!(
        f64.file_syncs <= f16.file_syncs * 5,
        "fsync file_syncs must scale linearly: n16={f16:?} n64={f64:?}"
    );

    Ok(())
}

/// Regression: a thread running `core.fsync=none` (or any non-`batch` method)
/// must never drain another thread's process-wide `FsyncMethod::Batch`
/// `UNFLUSHED` queue or emit a settle barrier.
#[test]
fn fsync_none_never_drains_concurrent_batch_settle_barrier() -> Result {
    let _guard = FSYNC_COUNTER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let batch_dir = tempdir()?;
    make_diverged_repo(batch_dir.path(), 8)?;
    git(batch_dir.path(), &["config", "core.fsync", "all"])?;
    git(batch_dir.path(), &["config", "core.fsyncMethod", "batch"])?;

    let none_dir = tempdir()?;
    make_diverged_repo(none_dir.path(), 4)?;
    git(none_dir.path(), &["config", "core.fsync", "none"])?;

    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| -> Result {
        let batch_path = batch_dir.path();
        let stop_ref = &stop;
        let batch_handle = scope.spawn(move || -> std::result::Result<(), String> {
            for iter in 0..8 {
                if stop_ref.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                for i in 0..8 {
                    fs::write(
                        batch_path.join(format!("d{}/f{i}.txt", i % 4)),
                        format!("batch-{iter}-{i}\n"),
                    )
                    .map_err(|e| e.to_string())?;
                }
                let repo = Repository::discover(batch_path).map_err(|e| e.to_string())?;
                repo.add_with_options(
                    &[],
                    AddOptions {
                        update: true,
                        ..AddOptions::default()
                    },
                )
                .map_err(|e| e.to_string())?;
                repo.commit(&commit_request(b"batch iter"))
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        });

        for iter in 0..8 {
            fs::write(none_dir.path().join("d0/f0.txt"), format!("none-{iter}\n"))?;
            let (res, counts) = measure_fsync(|| -> Result {
                let repo = Repository::discover(none_dir.path())?;
                repo.add_with_options(&[BStr::new(b"d0/f0.txt")], AddOptions::default())?;
                repo.commit(&commit_request(b"none iter"))?;
                Ok(())
            });
            res?;
            assert_eq!(
                counts.total_syncs(),
                0,
                "core.fsync=none emitted syncs while another thread ran batch (iter {iter}): {counts:?}"
            );
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        batch_handle
            .join()
            .map_err(|_| "batch worker thread panicked")??;
        Ok(())
    })?;

    fsck(batch_dir.path())?;
    fsck(none_dir.path())?;
    Ok(())
}

/// Deterministic crash-recovery DST (`--features failpoints`): verifies every
/// ADR-0003 write boundary under BOTH default `core.fsync` and `core.fsync=all`
/// (`fsync`, `batch`, `full`) preserves process-crash ordering, lock cleanup,
/// and `git fsck --strict`.
#[test]
fn fsync_failpoint_crash_recovery_dst_child() -> Result {
    let (Some(mode), Some(path)) = (
        std::env::var_os("RGIT_FSYNC_DST_MODE"),
        std::env::var_os("RGIT_FSYNC_DST_PATH"),
    ) else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(path);
    let mode = mode.to_string_lossy();
    let repo = Repository::discover(&path)?;
    let outcome = match mode.as_ref() {
        "add" => repo
            .add_with_options(&[BStr::new(b"a.txt")], AddOptions::default())
            .map(drop),
        "commit" => repo.commit(&commit_request(b"dst commit")).map(drop),
        _ => return Err(format!("unknown dst mode {mode}").into()),
    };
    match outcome {
        Ok(()) => println!("DST_OUTCOME ok"),
        Err(error) => println!("DST_OUTCOME err:{error}"),
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn fsync_failpoint_crash_recovery_dst() -> Result {
    let configs: &[(&str, Option<&str>, Option<&str>)] = &[
        ("default", None, None),
        ("all-fsync", Some("all"), Some("fsync")),
        ("all-batch", Some("all"), Some("batch")),
        ("all-full", Some("all"), Some("full")),
    ];
    let add_points = [
        "object.before-fanout",
        "object.before-publish",
        "add.objects-written",
        "add.index-locked",
        "lock.before-rename",
        "lock.after-rename",
    ];
    let commit_points = [
        "commit.objects-written",
        "commit.ref-locked",
        "ref.logged",
        "lock.before-rename",
        "lock.after-rename",
    ];

    for &(label, fsync_val, method_val) in configs {
        for point in add_points {
            let dir = tempdir()?;
            git(dir.path(), &["init", "-qb", "main"])?;
            fs::write(dir.path().join("base.txt"), "base\n")?;
            git(dir.path(), &["add", "base.txt"])?;
            git(dir.path(), &["commit", "-qm", "init"])?;
            if let Some(v) = fsync_val {
                git(dir.path(), &["config", "core.fsync", v])?;
            }
            if let Some(m) = method_val {
                git(dir.path(), &["config", "core.fsyncMethod", m])?;
            }
            fs::write(
                dir.path().join("a.txt"),
                format!("payload-{label}-{point}\n"),
            )?;

            let out = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "fsync_policy_audit::fsync_failpoint_crash_recovery_dst_child",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("RGIT_FAILPOINT", format!("{point}:error"))
                .env("RGIT_FSYNC_DST_MODE", "add")
                .env("RGIT_FSYNC_DST_PATH", dir.path())
                .output()?;
            assert!(
                out.status.success(),
                "{label}/{point}: child harness failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("DST_OUTCOME err:"),
                "{label}/{point}: failpoint must trigger cleanly: {stdout}"
            );
            // Non-post-rename failures must not leave an owned index.lock behind.
            assert!(
                !dir.path().join(".git/index.lock").exists(),
                "{label}/{point}: index.lock leaked"
            );
            fsck(dir.path())?;
            // Subsequent clean add + commit must recover and succeed.
            let repo = Repository::discover(dir.path())?;
            repo.add_with_options(&[BStr::new(b"a.txt")], AddOptions::default())?;
            repo.commit(&commit_request(b"recovered"))?;
            fsck(dir.path())?;
        }

        for point in commit_points {
            let dir = tempdir()?;
            git(dir.path(), &["init", "-qb", "main"])?;
            fs::write(dir.path().join("base.txt"), "base\n")?;
            git(dir.path(), &["add", "base.txt"])?;
            git(dir.path(), &["commit", "-qm", "init"])?;
            if let Some(v) = fsync_val {
                git(dir.path(), &["config", "core.fsync", v])?;
            }
            if let Some(m) = method_val {
                git(dir.path(), &["config", "core.fsyncMethod", m])?;
            }
            fs::write(
                dir.path().join("c.txt"),
                format!("commit-{label}-{point}\n"),
            )?;
            git(dir.path(), &["add", "c.txt"])?;
            let before_head = String::from_utf8(git(dir.path(), &["rev-parse", "HEAD"])?.stdout)?;

            let out = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "fsync_policy_audit::fsync_failpoint_crash_recovery_dst_child",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("RGIT_FAILPOINT", format!("{point}:error"))
                .env("RGIT_FSYNC_DST_MODE", "commit")
                .env("RGIT_FSYNC_DST_PATH", dir.path())
                .output()?;
            assert!(
                out.status.success(),
                "{label}/{point}: child harness failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("DST_OUTCOME err:"),
                "{label}/{point}: failpoint must trigger cleanly: {stdout}"
            );
            assert!(!dir.path().join(".git/HEAD.lock").exists());
            assert!(!dir.path().join(".git/refs/heads/main.lock").exists());
            let after_head = String::from_utf8(git(dir.path(), &["rev-parse", "HEAD"])?.stdout)?;
            if point == "lock.after-rename" {
                assert_ne!(
                    before_head, after_head,
                    "{label}/{point}: post-rename cut must observe published commit"
                );
            } else {
                assert_eq!(
                    before_head, after_head,
                    "{label}/{point}: pre-rename cut must preserve prior HEAD"
                );
            }
            fsck(dir.path())?;
        }
    }
    Ok(())
}
