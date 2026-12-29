//! Deterministic model and crash simulation of object retirement.
//!
//! Loose unlinks, pack unlinks and their directory syncs report to a journal.
//! A power cut may keep or lose any unlink that has not been synced, so the
//! journal is enough to rebuild every state a crash can leave behind. C Git
//! judges each state. `RGIT_MBT_RUNS` widens the search and `RGIT_MBT_SEED`
//! replays from one seed.
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use super::{PruneOptions, RepackOptions, test_git as git};
use crate::{Error, Repository, store::bitmap::LINK_BUDGET};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
type Ids = BTreeSet<String>;

/// A directory change, with paths relative to the objects directory.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum DirOp {
    /// Already visible, but not yet durable.
    Unlink(Vec<u8>),
    /// About to make every earlier unlink in the directory durable.
    Sync(Vec<u8>),
}

std::thread_local! {
    static JOURNAL: RefCell<Vec<DirOp>> = const { RefCell::new(Vec::new()) };
    /// Fail the operation with this position in the journal.
    static FAIL_AT: Cell<Option<usize>> = const { Cell::new(None) };
}

pub(super) fn observe(op: DirOp) -> std::result::Result<(), Error> {
    let position = JOURNAL.with_borrow_mut(|journal| {
        journal.push(op);
        journal.len() - 1
    });
    if FAIL_AT.get() == Some(position) {
        return Err(Error::Injected("simulated directory failure"));
    }
    Ok(())
}

pub(super) mod journal {
    use super::*;

    pub(in crate::maintenance) fn take() -> Vec<DirOp> {
        JOURNAL.take()
    }

    pub(in crate::maintenance) fn fanout_syncs() -> usize {
        JOURNAL.with_borrow(|journal| {
            let sync = |op: &&DirOp| matches!(op, DirOp::Sync(dir) if dir != b"pack");
            journal.iter().filter(sync).count()
        })
    }
}

/// Unlinks a crash right after `journal` could still undo.
fn pending(journal: &[DirOp]) -> BTreeMap<&[u8], Vec<&[u8]>> {
    let mut pending = BTreeMap::<&[u8], Vec<&[u8]>>::new();
    for op in journal {
        match op {
            DirOp::Unlink(path) => {
                let dir = path.split(|&b| b == b'/').next().unwrap_or_default();
                pending.entry(dir).or_default().push(path);
            }
            DirOp::Sync(dir) => {
                pending.remove(&dir[..]);
            }
        }
    }
    pending
}

/// ADR-0003 ordering: loose removals in one shard at a time, each durable
/// before the next shard or any pack is touched, and no sync without work.
fn check_order(journal: &[DirOp]) {
    for (at, op) in journal.iter().enumerate() {
        let before = pending(&journal[..at]);
        let shards = || before.keys().filter(|dir| **dir != b"pack");
        match op {
            DirOp::Unlink(path) => assert!(
                shards().all(|dir| path.starts_with(dir)),
                "{op:?} at {at} with unsynced {before:?}"
            ),
            DirOp::Sync(dir) if dir != b"pack" => {
                assert!(before.contains_key(&dir[..]), "idle {op:?} at {at}");
            }
            DirOp::Sync(_) => {}
        }
    }
}

/// SplitMix64, so a seed is a complete reproduction.
struct Rng(u64);

impl Rng {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % limit as u64) as usize
    }

    fn flip(&mut self) -> bool {
        self.below(2) == 0
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

fn seeds(default: u64) -> Result<std::ops::Range<u64>> {
    let read = |name, default| std::env::var(name).map_or(Ok(default), |value| value.parse());
    let first = read("RGIT_MBT_SEED", 0)?;
    Ok(first..first + read("RGIT_MBT_RUNS", default)?)
}

fn lines(out: String) -> Ids {
    out.lines().map(str::to_owned).collect()
}

/// A bare repository and what C Git should still find in it.
struct Model {
    root: PathBuf,
    sha256: bool,
    clock: usize,
    branches: Ids,
    /// An unreachable packed object may have lost a loose child to prune.
    holes: bool,
}

impl Model {
    fn new(root: &Path, sha256: bool) -> Result<Self> {
        let format = if sha256 { "sha256" } else { "sha1" };
        let object_format = format!("--object-format={format}");
        git(root, &["init", "-q", "--bare", &object_format], "")?;
        for (key, value) in [("gc.writeCommitGraph", "false"), ("core.fsync", "none")] {
            git(root, &["config", key, value], "")?;
        }
        Ok(Self {
            root: root.into(),
            sha256,
            clock: 0,
            branches: Ids::new(),
            holes: false,
        })
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        git(&self.root, args, "")
    }

    fn ids(&self) -> Result<Ids> {
        let format = "--batch-check=%(objectname)";
        Ok(lines(self.git(&[
            "cat-file",
            "--batch-all-objects",
            format,
        ])?))
    }

    fn reachable(&self) -> Result<Ids> {
        let args = ["rev-list", "--objects", "--no-object-names", "--all"];
        Ok(lines(self.git(&args)?))
    }

    fn loose(&self) -> Result<Ids> {
        let mut ids = Ids::new();
        for shard in fs::read_dir(self.root.join("objects"))? {
            let shard = shard?;
            let name = shard.file_name().to_string_lossy().into_owned();
            if name.len() == 2 {
                for file in fs::read_dir(shard.path())? {
                    ids.insert(format!("{name}{}", file?.file_name().to_string_lossy()));
                }
            }
        }
        Ok(ids)
    }

    /// Files in `objects/pack` with this suffix.
    fn packs(&self, suffix: &str) -> Result<Ids> {
        let mut names = Ids::new();
        for file in fs::read_dir(self.root.join("objects/pack"))? {
            let name = file?.file_name().to_string_lossy().into_owned();
            if name.ends_with(suffix) {
                names.insert(name);
            }
        }
        Ok(names)
    }

    /// Histories with merges, tags, submodules, repeated children and tree
    /// widths on both sides of the old sixteen-child cache cutoff.
    fn commits(&mut self, rng: &mut Rng, count: usize, loose: bool) -> Result {
        let mut stream = String::new();
        // fast-import reads `^0` from disk and a bare name from the stream.
        let mut fresh = Ids::new();
        let tip = |branch: &str, fresh: &Ids| match fresh.contains(branch) {
            true => branch.to_owned(),
            false => format!("{branch}^0"),
        };
        for _ in 0..count {
            self.clock += 1;
            let now = self.clock;
            let time = 1_700_000_000 + now;
            let branch = format!("refs/heads/b{}", rng.below(4));
            let others: Vec<_> = self.branches.iter().filter(|b| **b != branch).collect();
            stream +=
                &format!("commit {branch}\ncommitter T <t@example.org> {time} +0000\ndata 1\nx\n");
            if self.branches.contains(&branch) {
                if !fresh.contains(&branch) {
                    stream += &format!("from {branch}^0\n");
                }
                if !others.is_empty() && rng.below(3) == 0 {
                    let other = others[rng.below(others.len())];
                    stream += &format!("merge {}\n", tip(other, &fresh));
                }
            }
            if rng.below(6) == 0 {
                stream += "deleteall\n";
            } else {
                let dir = rng.pick(&["", "d/", "d/e/", "f/"]);
                let width = rng.pick(&[1, 2, 15, 16, 17, 40]);
                for file in 0..width {
                    // Few distinct bodies, so siblings often share a blob.
                    let body = format!("{}{}\n", "line\n".repeat(20), rng.below(3 * now));
                    let len = body.len();
                    stream += &format!("M 100644 inline {dir}{file:02}\ndata {len}\n{body}\n");
                }
                if rng.below(4) == 0 {
                    let id = "1".repeat(if self.sha256 { 64 } else { 40 });
                    stream += &format!("M 160000 {id} {dir}module\n");
                }
            }
            stream.push('\n');
            if rng.below(4) == 0 {
                stream += &format!(
                    "tag t{now}\nfrom {branch}\ntagger T <t@example.org> {time} +0000\ndata 1\nx\n"
                );
            }
            fresh.insert(branch.clone());
            self.branches.insert(branch);
        }
        let limit = if loose { 100_000 } else { 1 };
        let limit = format!("fastimport.unpackLimit={limit}");
        git(
            &self.root,
            &["-c", &limit, "fast-import", "--quiet"],
            &stream,
        )?;
        Ok(())
    }

    fn orphans(&mut self, rng: &mut Rng) -> Result {
        for _ in 0..=rng.below(3) {
            self.clock += 1;
            let body = format!("orphan {}\n", self.clock);
            git(&self.root, &["hash-object", "-w", "--stdin"], &body)?;
        }
        Ok(())
    }

    /// Another pack holding some of the objects a second time.
    fn duplicate(&self, rng: &mut Rng) -> Result {
        let some: String = self
            .ids()?
            .iter()
            .filter(|_| rng.below(3) == 0)
            .map(|id| format!("{id}\n"))
            .collect();
        if !some.is_empty() {
            let args = ["pack-objects", "-q", "objects/pack/pack"];
            git(&self.root, &args, &some)?;
        }
        Ok(())
    }

    /// Everything true of any healthy repository.
    fn check(&self, expected: &Ids, reachable: &Ids) -> Result {
        let ids = self.ids()?;
        if ids != *expected {
            let lost: Vec<_> = expected.difference(&ids).collect();
            let gained: Vec<_> = ids.difference(expected).collect();
            return Err(format!("lost {lost:?}, gained {gained:?}").into());
        }
        // This walk fails if any reachable object is missing or damaged.
        if self.reachable()? != *reachable {
            return Err("reachable objects changed".into());
        }
        if !self.holes {
            self.git(&["fsck", "--strict", "--full"])?;
        }
        if self.root.join("objects/pack/multi-pack-index").exists() {
            self.git(&["multi-pack-index", "verify"])?;
        }
        if !reachable.is_empty() {
            let args = ["rev-list", "--objects", "--count", "--all"];
            let plain = self.git(&args)?;
            let mapped = self.git(&[&args[..], &["--use-bitmap-index"]].concat())?;
            if plain != mapped {
                return Err(format!("bitmap count {mapped} is not {plain}").into());
            }
        }
        Ok(())
    }

    /// A finished command leaves neither locks nor temporary files.
    fn check_clean(&self) -> Result {
        let mut dirs = vec![self.root.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".lock") || name.starts_with(".rgit") || name.starts_with("tmp_")
                {
                    return Err(format!("left {}", entry.path().display()).into());
                }
                if entry.file_type()?.is_dir() {
                    dirs.push(entry.path());
                }
            }
        }
        Ok(())
    }

    fn prune_packable(&self) -> Result<usize> {
        let out = self.git(&["count-objects", "-v"])?;
        let line = out.lines().find_map(|l| l.strip_prefix("prune-packable: "));
        Ok(line.ok_or("count-objects")?.parse()?)
    }
}

#[derive(Clone, Copy, Debug)]
enum Command {
    Repack(RepackOptions),
    Geometric(RepackOptions),
    Cruft(RepackOptions, Option<&'static str>),
    Gc,
    PrunePacked,
    Prune,
}

impl Command {
    fn random(rng: &mut Rng) -> Self {
        let options = RepackOptions {
            all: rng.below(4) != 0,
            delete: rng.below(4) != 0,
            write_midx: rng.flip(),
            write_bitmap: rng.flip(),
            ..Default::default()
        };
        let geometric = RepackOptions {
            all: false,
            write_midx: true,
            ..options
        };
        match rng.below(10) {
            0..=3 => Self::Repack(options),
            4 | 5 => Self::Geometric(geometric),
            6 => Self::Cruft(options, None),
            7 => Self::Cruft(options, Some("now")),
            8 => rng.pick(&[Self::Gc, Self::PrunePacked]),
            _ => Self::Prune,
        }
    }

    fn run(self, root: &Path) -> std::result::Result<(), Error> {
        let repo = Repository::discover(root)?;
        match self {
            Self::Repack(options) => repo.repack(options),
            Self::Geometric(options) => repo.repack_geometric(options, 2),
            Self::Cruft(options, expire) => repo.repack_cruft(options, expire),
            Self::Gc => repo.gc(),
            Self::PrunePacked => repo.prune_packed(false).map(drop),
            Self::Prune => repo.prune(PruneOptions::default()).map(drop),
        }
    }

    /// The command removes every loose object that a pack also holds.
    fn drops_redundant(self) -> bool {
        match self {
            Self::Repack(options) => options.delete && (options.all || options.write_bitmap),
            Self::Cruft(options, None) => options.delete,
            Self::PrunePacked => true,
            _ => false,
        }
    }
}

/// Run one command, then compare the store with the model and C Git.
fn step(model: &mut Model, command: Command) -> Result<bool> {
    let (before, reachable, loose) = (model.ids()?, model.reachable()?, model.loose()?);
    let kept = model.packs(".keep")?;
    let packed = before.len() - loose.len() + model.prune_packable()?;
    journal::take();
    let result = command.run(&model.root);
    let journal = journal::take();
    check_order(&journal);
    if !pending(&journal).is_empty() {
        return Err(format!("unsynced at exit: {:?}", pending(&journal)).into());
    }
    let refused = match result {
        Ok(()) => false,
        Err(Error::UnsupportedCapability(_)) if journal.is_empty() => true,
        Err(error) => return Err(error.into()),
    };
    let after = model.ids()?;
    let expected = match command {
        // Only unreachable objects may go, and prune takes only loose ones.
        Command::Prune if !refused => {
            model.holes |= packed > 0;
            let doomed: Ids = loose.difference(&reachable).cloned().collect();
            if !model.loose()?.is_disjoint(&doomed) {
                return Err("prune left an unreachable loose object".into());
            }
            before
                .iter()
                .filter(|id| after.contains(*id) || !doomed.contains(*id))
                .cloned()
                .collect()
        }
        Command::Cruft(_, Some(_)) if !refused => {
            model.holes = true;
            before
                .iter()
                .filter(|id| after.contains(*id) || reachable.contains(*id))
                .cloned()
                .collect()
        }
        _ => before,
    };
    model.check(&expected, &reachable)?;
    model.check_clean()?;
    if !refused && command.drops_redundant() && model.prune_packable()? != 0 {
        return Err("redundant loose objects remain".into());
    }
    for keep in kept {
        let stem = keep.trim_end_matches("keep");
        for ext in ["pack", "idx"] {
            if !model
                .root
                .join(format!("objects/pack/{stem}{ext}"))
                .exists()
            {
                return Err(format!("retired kept {stem}{ext}").into());
            }
        }
    }
    Ok(!refused)
}

#[test]
fn maintenance_sequences_match_the_model_and_c_git() -> Result {
    let mut completed = 0;
    for seed in seeds(4)? {
        let mut rng = Rng(seed);
        let temp = tempfile::tempdir()?;
        let mut model = Model::new(temp.path(), rng.below(3) == 0)?;
        let mut trace = Vec::new();
        model.commits(&mut rng, 6, true)?;
        for _ in 0..8 {
            let result = match rng.below(12) {
                0..=2 => {
                    let (count, loose) = (1 + rng.below(8), rng.flip());
                    trace.push(format!("commits {count} loose={loose}"));
                    model.commits(&mut rng, count, loose)
                }
                3 => {
                    trace.push("orphans".into());
                    model.orphans(&mut rng)
                }
                4 => {
                    trace.push("duplicate pack".into());
                    model.duplicate(&mut rng)
                }
                5 => {
                    let packs: Vec<_> = model.packs(".pack")?.into_iter().collect();
                    trace.push("keep".into());
                    if !packs.is_empty() {
                        let name = &packs[rng.below(packs.len())];
                        let keep = name.replace(".pack", ".keep");
                        fs::write(temp.path().join("objects/pack").join(keep), "")?;
                    }
                    Ok(())
                }
                6 => {
                    if let Some(branch) = model.branches.pop_last() {
                        trace.push(format!("delete {branch}"));
                        model.git(&["update-ref", "-d", &branch])?;
                    }
                    Ok(())
                }
                7 if !model.holes => {
                    let args = rng.pick(&[
                        &["repack", "-dq"][..],
                        &["repack", "-aq"],
                        &["repack", "-adkq", "--write-midx", "--write-bitmap-index"],
                    ]);
                    trace.push(format!("git {args:?}"));
                    model.git(args).map(drop)
                }
                _ => {
                    let command = Command::random(&mut rng);
                    let budget = rng.pick(&[0, 1, 40, 400, usize::MAX]);
                    trace.push(format!("{command:?} link budget {budget}"));
                    let usual = LINK_BUDGET.replace(budget);
                    let result = step(&mut model, command);
                    LINK_BUDGET.set(usual);
                    result.map(|done| completed += usize::from(done))
                }
            };
            result.map_err(|error| format!("seed {seed}: {error}\n{}", trace.join("\n")))?;
        }
    }
    assert!(completed > 0, "every command was refused");
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> Result {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            if target.exists() {
                fs::remove_file(&target)?;
            }
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Packs, loose copies of packed objects, loose-only and unreachable objects.
fn crash_fixture(rng: &mut Rng, root: &Path) -> Result<Model> {
    let mut model = Model::new(root, rng.below(3) == 0)?;
    model.commits(rng, 3, false)?;
    model.commits(rng, 2, true)?;
    model.git(&["repack", "-q"])?;
    model.commits(rng, 1, true)?;
    model.orphans(rng)?;
    Ok(model)
}

#[test]
fn every_power_cut_and_directory_failure_during_retirement_recovers() -> Result {
    let full = RepackOptions {
        all: true,
        delete: true,
        write_midx: true,
        write_bitmap: true,
        ..Default::default()
    };
    let commands = [
        Command::Repack(full),
        Command::Geometric(RepackOptions { all: false, ..full }),
        Command::Cruft(full, None),
        Command::Gc,
        Command::PrunePacked,
        Command::Prune,
    ];
    let runs = seeds(1)?;
    let cuts = if runs.end - runs.start > 1 { 12 } else { 1 };
    for seed in runs {
        for command in commands {
            let mut rng = Rng(seed);
            let temp = tempfile::tempdir()?;
            let start = temp.path().join("start");
            let done = temp.path().join("done");
            fs::create_dir(&start)?;
            let mut model = crash_fixture(&mut rng, &start)?;
            let reachable = model.reachable()?;
            let before = model.ids()?;
            copy_dir(&start, &done)?;
            journal::take();
            command.run(&done)?;
            let journal = journal::take();
            check_order(&journal);
            assert!(pending(&journal).is_empty(), "{command:?}");
            assert!(!journal.is_empty(), "{command:?} retired nothing");
            model.root = done.clone();
            let finished = model.ids()?;
            model.holes = matches!(command, Command::Prune);

            for round in 0..2 * cuts {
                let at = rng.below(journal.len());
                let root = temp.path().join(format!("cut-{round}"));
                copy_dir(&start, &root)?;
                let context = if round % 2 == 0 {
                    // Publication is synced before the first unlink, so both
                    // generations exist, less what this crash made permanent.
                    copy_dir(&done.join("objects"), &root.join("objects"))?;
                    let undecided = pending(&journal[..=at]);
                    let mut survived = Vec::new();
                    for op in &journal[..=at] {
                        let DirOp::Unlink(path) = op else { continue };
                        let open = undecided.values().flatten().any(|other| other == path);
                        let path = std::str::from_utf8(path)?;
                        if open && rng.flip() {
                            survived.push(path);
                        } else {
                            fs::remove_file(root.join("objects").join(path))?;
                        }
                    }
                    format!("power cut after {at}, still present {survived:?}")
                } else {
                    FAIL_AT.set(Some(at));
                    let result = command.run(&root);
                    FAIL_AT.set(None);
                    let seen = journal::take();
                    check_order(&seen);
                    assert!(
                        matches!(result, Err(Error::Injected(_))),
                        "{command:?} ignored {:?}",
                        journal[at]
                    );
                    if matches!(&journal[at], DirOp::Unlink(path) if !path.starts_with(b"pack/")) {
                        assert!(pending(&seen).is_empty(), "{command:?} left {seen:?}");
                    }
                    format!("failure at {at}")
                };
                let context = format!("seed {seed}, {command:?}, {context}: {:?}", journal[at]);
                model.root = root.clone();
                let surviving = model.ids()?;
                assert!(surviving.is_superset(&finished), "{context}");
                assert!(surviving.is_subset(&before), "{context}");
                model
                    .check(&surviving, &reachable)
                    .map_err(|error| format!("{context}: {error}"))?;
                command
                    .run(&root)
                    .map_err(|error| format!("{context}, rerun: {error}"))?;
                journal::take();
                model
                    .check(&finished, &reachable)
                    .and_then(|()| model.check_clean())
                    .map_err(|error| format!("{context}, rerun: {error}"))?;
                if command.drops_redundant() {
                    assert_eq!(model.prune_packable()?, 0, "{context}");
                }
                fs::remove_dir_all(&root)?;
            }
        }
    }
    Ok(())
}

/// Exercise both durability choices at every pack-directory journal cut.
/// Keep the captured marker time when restoring a not-yet-synced unlink.
#[cfg(unix)]
#[test]
fn stale_keep_journal_cuts_preserve_every_object_and_order() -> Result {
    use std::time::UNIX_EPOCH;
    for sha256 in [false, true] {
        let temp = tempfile::tempdir()?;
        let start = temp.path().join("start");
        fs::create_dir(&start)?;
        let mut model = Model::new(&start, sha256)?;
        let mut rng = Rng(123);
        model.commits(&mut rng, 3, false)?;
        let idx = model.packs(".idx")?.pop_first().ok_or("initial pack")?;
        let stem = idx.strip_suffix(".idx").ok_or("name")?;
        model.commits(&mut rng, 2, true)?;
        let before = model.ids()?;
        let reachable = model.reachable()?;
        let note = format!(
            "fetch-pack {} on {}\n",
            i32::MAX,
            rustix::system::uname().nodename().to_str()?
        );
        let keep = format!("pack/{stem}.keep");
        let old_index = format!("pack/{idx}");
        let data = format!("pack/{stem}.pack");
        let install = |root: &Path| -> Result {
            let path = root.join("objects").join(&keep);
            fs::write(&path, &note)?;
            fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(UNIX_EPOCH)?;
            Ok(())
        };
        let run = |root: &Path| -> Result<Vec<DirOp>> {
            copy_dir(&start, root)?;
            install(root)?;
            journal::take();
            Command::Gc.run(root)?;
            Ok(journal::take())
        };
        let done = temp.path().join("done");
        let events = run(&done)?;
        check_order(&events);
        let position = |name: &str| {
            events
                .iter()
                .position(|op| op == &DirOp::Unlink(name.as_bytes().to_vec()))
                .ok_or("missing unlink")
        };
        let marker = position(&keep)?;
        let index = position(&old_index)?;
        let pack = position(&data)?;
        assert!(marker < index && index < pack);
        for at in [marker, index] {
            assert_eq!(events[at + 1], DirOp::Sync(b"pack".to_vec()));
        }
        model.root = done;
        model.check(&before, &reachable)?;
        for at in marker..events.len() {
            let cut = temp.path().join(format!("cut-{at}"));
            FAIL_AT.set(Some(at));
            let result = run(&cut);
            FAIL_AT.set(None);
            assert!(
                matches!(
                    result.as_deref().map_err(|e| e.downcast_ref::<Error>()),
                    Err(Some(Error::Injected(_)))
                ),
                "{result:?}"
            );
            let seen = journal::take();
            assert_eq!(seen, events[..=at]);
            model.root = cut.clone();
            model.check(&before, &reachable)?;
            // A failed marker sync may resurrect the marker. The original
            // index and pack must still be intact in either outcome.
            if at < index {
                assert!(cut.join("objects").join(&old_index).exists());
                assert!(cut.join("objects").join(&data).exists());
                install(&cut)?;
                model.check(&before, &reachable)?;
            }
            Command::Gc.run(&cut)?;
            assert!(!cut.join("objects").join(&keep).exists());
            model.check(&before, &reachable)?;
            model.check_clean()?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn stale_pin(root: &Path, index: &str) -> Result {
    let host = rustix::system::uname();
    let note = format!("fetch-pack {} on {}\n", i32::MAX, host.nodename().to_str()?);
    let path = root.join("objects/pack").join(index).with_extension("keep");
    fs::write(&path, note)?;
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(std::time::UNIX_EPOCH)?;
    Ok(())
}

/// Vary stale and permanent pack counts independently. Each stale pack's
/// two blobs have exactly one survivor, the new output. Adding unrelated
/// permanent pins should therefore cost the same at either stale count.
#[cfg(unix)]
#[test]
fn stale_pin_retirement_has_no_cross_product() -> Result {
    let probe = |stale: usize, permanent: usize, objects: usize| -> Result<(usize, usize)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let model = Model::new(root, false)?;
        let mut stream = String::new();
        for i in 0..stale + permanent {
            for object in 0..objects {
                stream += &format!("blob\ndata 8\np{i:03}b{object:03}\n");
            }
            stream += "checkpoint\n";
        }
        git(
            root,
            &["-c", "fastimport.unpackLimit=1", "fast-import", "--quiet"],
            &stream,
        )?;
        let indices = model.packs(".idx")?;
        assert_eq!(indices.len(), stale + permanent);
        for (i, name) in indices.iter().enumerate() {
            if i < stale {
                stale_pin(root, name)?;
            } else {
                fs::write(
                    root.join("objects/pack").join(name).with_extension("keep"),
                    b"pin",
                )?;
            }
        }
        let repo = Repository::discover(root)?;
        crate::store::reset_hotpath_counters();
        let (run, counts) = crate::fsx::measure_io(|| {
            repo.repack(RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            })
        });
        run?;
        assert_eq!(model.packs(".keep")?.len(), permanent);
        assert_eq!(model.packs(".idx")?.len(), permanent + 1);
        Ok((
            counts.lstats,
            crate::store::hotpath_counters().pack_record_reads,
        ))
    };
    let (n, reads) = probe(4, 4, 2)?;
    let twice = probe(8, 8, 2)?.0;
    let four = probe(16, 16, 2)?.0;
    let extra_low = probe(4, 16, 2)?.0.saturating_sub(n);
    let extra_high = four.saturating_sub(probe(16, 4, 2)?.0);
    for scale in [2, 4] {
        let separate = probe(4, 4, 2 * scale)?;
        let combined = probe(4 * scale, 4 * scale, 2 * scale)?;
        eprintln!(
            "objects {scale}x, reads {reads}/{} / combined {}",
            separate.1, combined.1
        );
        assert!(separate.0 <= n + 32);
        assert!(separate.1 <= reads * scale && combined.1 <= reads * scale * scale);
    }
    let trace = format!("lstats {n}/{twice}/{four}, extra permanent pins {extra_low}/{extra_high}");
    eprintln!("{trace}");
    assert!(extra_high <= extra_low * 2 && four <= 5 * n, "{trace}");
    Ok(())
}

#[test]
fn gc_reflog_rules_match_ordered_retention_model() -> Result {
    // One abandoned tip, then a move to an unrelated commit. Both log
    // entries touch the abandoned tip. A third entry creates a fresh ref.
    for seed in seeds(4)?.chain([6]) {
        let mut rng = Rng(seed);
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let model = Model::new(root, rng.flip())?;
        let stream = ["lost", "live"].map(|name| {
            format!("commit refs/heads/{name}\ncommitter T <t@example.org> 1700000000 +0000\ndata 4\n{name}\n\n")
        }).concat();
        git(root, &["fast-import", "--quiet"], &stream)?;
        let topic = "refs/remotes/origin/topic";
        let fresh = "refs/remotes/origin/fresh";
        for (name, tip) in [(topic, "lost"), (topic, "live"), (fresh, "live")] {
            model.git(&["update-ref", "--create-reflog", name, tip])?;
        }
        model.git(&["update-ref", "-d", "refs/heads/lost"])?;
        let logs = |name| -> Result<usize> {
            Ok(model
                .git(&["reflog", "show", "--format=%H", name])?
                .lines()
                .count())
        };
        assert_eq!((logs(topic)?, logs(fresh)?), (2, 1));
        let mut rules = ["refs/*", "refs/remotes/*", "refs/remotes/origin/*"];
        for i in (1..rules.len()).rev() {
            rules.swap(i, rng.below(i + 1));
        }
        let mut args = Vec::new();
        let mut expected = (false, false);
        let repeats = std::array::from_fn::<_, 5, _>(|_| rng.pick(&rules));
        for pattern in rules.into_iter().chain(repeats) {
            let expire = rng.flip();
            let unreachable = rng.flip();
            if pattern == rules[0] {
                expected = (expire, unreachable);
            }
            let time = |drop| if drop { "all" } else { "never" };
            args.push(format!("gc.{pattern}.reflogExpire={}", time(expire)).into());
            args.push(format!("gc.{pattern}.reflogExpireUnreachable={}", time(unreachable)).into());
        }
        let repo = Repository::discover(root)?;
        Repository::with_config_overrides(&args, || repo.gc())??;
        let (expire, unreachable) = expected;
        assert_eq!(
            (logs(topic)?, logs(fresh)?),
            (
                if expire || unreachable { 0 } else { 2 },
                usize::from(!expire)
            ),
            "seed {seed}, rules {args:?}"
        );
    }
    Ok(())
}

#[test]
fn gc_preflights_commit_graph_parent_limit_before_repack() -> Result {
    use super::commit_graph::EDGE_LIMIT;
    for packed in [false, true] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let model = Model::new(root, false)?;
        model.git(&["config", "gc.writeCommitGraph", "true"])?;
        model.git(&["config", "gc.reflogExpire", "all"])?;
        let tree = model.git(&["mktree"])?;
        let commit = |label: &str, parents: &[String]| {
            let mut args = vec![
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.org",
                "commit-tree",
                tree.trim(),
                "-m",
                label,
            ];
            for id in parents {
                args.extend(["-p", id.trim()]);
            }
            model.git(&args)
        };
        let parents = (0..4)
            .map(|n| commit(&n.to_string(), &[]))
            .collect::<Result<Vec<_>>>()?;
        let tip = commit("merge", &parents)?;
        model.git(&[
            "update-ref",
            "--create-reflog",
            "refs/heads/topic",
            tip.trim(),
        ])?;
        if packed {
            model.git(&["repack", "-ad"])?;
        }
        let loose = model.loose()?;
        let packs = model.packs("")?;
        let log = root.join("logs/refs/heads/topic");
        let before = fs::read(&log)?;
        let repo = Repository::discover(root)?;
        let gc = |limit| {
            let old = EDGE_LIMIT.replace(limit);
            let result = repo.gc();
            EDGE_LIMIT.set(old);
            result
        };
        // One distinct ref tip plus four parent links. Reflog roots and
        // commit-to-tree edges do not count toward the graph writer's budget.
        for limit in [3, 4] {
            let error = gc(limit).err().ok_or("accepted oversized commit graph")?;
            assert!(error.to_string().contains("commit-graph size"), "{error}");
            assert_eq!(model.loose()?, loose, "packed={packed}, limit={limit}");
            assert_eq!(model.packs("")?, packs);
            assert_eq!(fs::read(&log)?, before);
        }
        gc(5)?;
        model.git(&["commit-graph", "verify"])?;
        assert!(root.join("objects/info/commit-graph").is_file());
    }
    Ok(())
}

#[test]
fn repeated_creation_tips_read_each_loose_commit_once_per_planner() -> Result {
    use crate::write::reflog_expire::{ExpireOptions, Expiry, Retention};
    let mut samples = Vec::new();
    for refs in [8, 16, 32] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let model = Model::new(root, false)?;
        let tree = model.git(&["mktree"])?;
        let message = "large commit\n".repeat(8192);
        let commit = |suffix: &str| {
            git(
                root,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.org",
                    "commit-tree",
                    tree.trim(),
                ],
                &format!("{message}{suffix}"),
            )
        };
        let a = commit("a")?;
        let b = commit("b")?;
        let mut updates = String::new();
        for i in 0..refs {
            let id = if i % 2 == 0 { a.trim() } else { b.trim() };
            updates += &format!("create refs/remotes/origin/r{i:02} {id}\n");
        }
        git(
            root,
            &["update-ref", "--create-reflog", "--stdin"],
            &updates,
        )?;
        let repo = Repository::discover(root)?;
        let options = ExpireOptions {
            all: true,
            verbose: true,
            dry_run: true,
            expiry: Retention {
                expire: Some(Expiry::Never),
                unreachable: Some(Expiry::All),
            },
            ..Default::default()
        };
        crate::store::reset_hotpath_counters();
        let decisions = repo.expire_reflogs(&[], &options)?;
        let reads = crate::store::hotpath_counters().odb_commit_reads;
        assert_eq!(decisions.len(), refs);
        assert!(decisions.iter().all(|entry| entry.keep));
        samples.push((refs, reads));
    }
    eprintln!("(refs, loose commit reads) {samples:?}");
    assert!(
        samples.iter().all(|&(_, reads)| (2..=4).contains(&reads)),
        "{samples:?}"
    );
    Ok(())
}

#[test]
fn gc_remote_creation_logs_do_not_rewalk_shared_history() -> Result {
    use crate::rev_list::REACHABILITY_WORK;
    let mut samples = Vec::new();
    for (depth, refs) in [(16, 8), (32, 8), (64, 8), (64, 16), (32, 16), (64, 32)] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let model = Model::new(root, false)?;
        let mut stream = String::new();
        for n in 0..depth {
            stream += &format!(
                "commit refs/heads/main\ncommitter T <t@example.org> {} +0000\ndata 1\nx\n\n",
                1_700_000_000 + n
            );
        }
        git(root, &["fast-import", "--quiet"], &stream)?;
        let history = model.git(&["rev-list", "main"])?;
        assert_eq!(history.lines().count(), depth);
        let mut updates = String::new();
        for (i, id) in history.lines().take(refs).enumerate() {
            updates += &format!("create refs/remotes/origin/topic{i} {id}\n");
        }
        git(
            root,
            &["update-ref", "--create-reflog", "--stdin"],
            &updates,
        )?;
        model.git(&["config", "gc.reflogExpire", "never"])?;
        model.git(&["config", "gc.reflogExpireUnreachable", "all"])?;
        let logs = || model.git(&["reflog", "show", "--all", "--format=%H %gD"]);
        let before = logs()?;
        assert_eq!(before.lines().count(), refs);
        let repo = Repository::discover(root)?;
        for pass in 0..2 {
            REACHABILITY_WORK.set(0);
            repo.gc()?;
            let visits = REACHABILITY_WORK.get();
            assert_eq!(logs()?, before);
            samples.push((depth, refs, pass, visits));
        }
        // Moving a tip back one commit makes the original entry unreachable.
        // This also witnesses that the counter sees a required walk.
        let name = "refs/remotes/origin/topic0";
        model.git(&["update-ref", name, "main~1"])?;
        REACHABILITY_WORK.set(0);
        repo.gc()?;
        assert!(REACHABILITY_WORK.get() >= depth - 1);
        assert!(model.git(&["reflog", "show", name])?.is_empty());
        assert_eq!(logs()?.lines().count(), refs - 1);
    }
    eprintln!("(history, refs, pass, ancestry visits) {samples:?}");
    for (depth, refs, pass, visits) in samples {
        assert!(
            visits <= depth + 2 * refs,
            "{depth}/{refs} pass {pass}: {visits}"
        );
    }
    Ok(())
}

/// Model a tree chain outside all refs. A surviving tree protects every
/// descendant, even when an intermediate node occurs in a different pin.
#[cfg(unix)]
fn replay_cruft_pins(seed: u64) -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let model = Model::new(root, seed & 1 != 0)?;
    let mut rng = Rng(seed);
    let blob = git(root, &["hash-object", "-w", "--stdin"], "payload")?;
    let child = git(
        root,
        &["mktree"],
        &format!("100644 blob {}\tfile\n", blob.trim()),
    )?;
    let mut trees = vec![child.clone()];
    let depth = if seed < 4 { 1 } else { 1 + rng.below(5) };
    for _ in 0..depth {
        let leaf = trees.last().ok_or("tree")?;
        let mut entries = format!("040000 tree {}\tsub\n", leaf.trim());
        for entry in 0..if seed < 4 { 0 } else { rng.below(4) } {
            entries += &format!("100644 blob {}\tfile{entry}\n", blob.trim());
        }
        trees.push(git(root, &["mktree"], &entries)?);
    }
    let parent = trees.last().ok_or("parent")?;
    let extra = git(root, &["hash-object", "-w", "--stdin"], "extra")?;
    let args = ["pack-objects", "-q", "objects/pack/pack"];
    let pack = git(root, &args, parent)?;
    let idx = format!("pack-{}.idx", pack.trim());
    stale_pin(root, &idx)?;
    let other = if seed < 4 {
        if rng.flip() { parent } else { &child }
    } else {
        &trees[rng.below(trees.len())]
    };
    let retained = git(root, &args, &format!("{other}{extra}"))?;
    let pin = root.join(format!("objects/pack/pack-{}.keep", retained.trim()));
    fs::write(&pin, b"admin")?;
    // Age every expiry candidate explicitly. A subsecond boundary during
    // fixture generation must never decide whether a guard is exercised.
    for id in model.loose()? {
        let path = root.join("objects").join(&id[..2]).join(&id[2..]);
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(std::time::UNIX_EPOCH)?;
    }
    for name in model.packs(".pack")? {
        let path = root.join("objects/pack").join(name);
        // Git installs packs read-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(std::time::UNIX_EPOCH)?;
    }
    let before = model.ids()?;
    assert_eq!(before.len(), trees.len() + 2);
    let repo = Repository::discover(root)?;
    if rng.flip() {
        repo.gc_with_options(super::GcOptions {
            cruft: Some(true),
            prune: super::Prune::Date(b"now"),
            ..Default::default()
        })?;
    } else {
        repo.repack_cruft(
            RepackOptions {
                delete: true,
                ..Default::default()
            },
            Some("now"),
        )?;
    }
    assert_eq!(fs::read(pin)?, b"admin");
    assert!(
        !root
            .join("objects/pack")
            .join(idx)
            .with_extension("keep")
            .exists()
    );
    model
        .check(&before, &Ids::new())
        .map_err(|e| format!("seed {seed}, pinned {}: {e}", other.trim()).into())
}

#[cfg(unix)]
#[test]
fn cruft_pins_preserve_transitive_dependencies() -> Result {
    for seed in seeds(4)? {
        replay_cruft_pins(seed)?;
    }
    Ok(())
}
