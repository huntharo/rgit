//! Wave 12 hardening (mbt). Seeded differential models of the Wave 12
//! commands against black-box C Git (PWR-1121 to PWR-1130).
//!
//! Every choice derives from the seed, so a failure names the seed, the
//! hash and the commands that built the repository. `RGIT_MBT_RUNS` widens
//! the search, `RGIT_MBT_SEED` replays one seed and `RGIT_MBT_KEEP` keeps
//! the repositories of a failing seed.
use crate::support::{Result, copy_dir_all, git_command};
use crate::w50_read_hotspot_audit::{SplitMix64, runs};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, SystemTime},
};

const HASHES: [&str; 2] = ["sha1", "sha256"];

type Env<'a> = &'a [(&'a str, &'a OsStr)];

fn seeds(base: u64, default: u64) -> Result<Vec<u64>> {
    if let Ok(seed) = std::env::var("RGIT_MBT_SEED") {
        return Ok(vec![seed.parse()?]);
    }
    Ok((0..runs(default)?).map(|run| base + run).collect())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tool {
    Git,
    Rgit,
}

/// One isolated environment for both tools: the same identity and dates and
/// no global or system configuration.
fn tool(tool: Tool, root: &Path, cwd: &Path) -> Command {
    let mut command = match tool {
        Tool::Git => Command::new("git"),
        Tool::Rgit => Command::new(env!("CARGO_BIN_EXE_rgit")),
    };
    for (key, value) in git_command(root).get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    command
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .env_remove("RGIT_FAILPOINT");
    command
}

fn pipe(command: &mut Command, stdin: &[u8]) -> Result<Output> {
    if stdin.is_empty() {
        return Ok(command.stdin(Stdio::null()).output()?);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut writer = child.stdin.take().ok_or("missing input pipe")?;
    std::thread::scope(|scope| {
        let send = scope.spawn(move || writer.write_all(stdin));
        let output = child.wait_with_output()?;
        // A command that refuses early closes its input first.
        drop(send.join().map_err(|_| "stdin writer panicked")?);
        Ok(output)
    })
}

fn lossy(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out: String = text.chars().take(400).collect();
    if text.chars().count() > 400 {
        out.push_str("...");
    }
    out
}

fn shell(program: &str, args: &[&str]) -> String {
    args.iter().fold(program.to_owned(), |mut line, arg| {
        let plain = !arg.is_empty()
            && arg
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_./=:^~@,%+".contains(&byte));
        if plain {
            let _ = write!(line, " {arg}");
        } else {
            let _ = write!(line, " {arg:?}");
        }
        line
    })
}

/// One generated scenario: what built it and where the tools disagreed.
struct Case {
    test: &'static str,
    seed: u64,
    hash: &'static str,
    steps: Vec<String>,
    failures: Vec<String>,
    /// The twin of a repository is built by the same steps, unrecorded.
    muted: bool,
}

impl Case {
    fn new(test: &'static str, seed: u64, hash: &'static str) -> Self {
        Self {
            test,
            seed,
            hash,
            steps: Vec::new(),
            failures: Vec::new(),
            muted: false,
        }
    }

    fn note(&mut self, step: impl Into<String>) {
        if !self.muted {
            self.steps.push(step.into());
        }
    }

    fn fail(&mut self, what: impl Into<String>) {
        self.failures.push(what.into());
    }

    /// A fixture command of C Git, which must succeed.
    fn git(&mut self, root: &Path, args: &[&str]) -> Result<Output> {
        self.git_with(root, args, &[], b"")
    }

    fn git_with(&mut self, root: &Path, args: &[&str], env: Env, stdin: &[u8]) -> Result<Output> {
        let mut command = tool(Tool::Git, root, root);
        command.args(args).envs(env.iter().copied());
        let output = pipe(&mut command, stdin)?;
        let mut step = String::new();
        for (key, value) in env {
            write!(step, "{key}={} ", value.to_string_lossy())?;
        }
        step.push_str(&shell("git", args));
        if !stdin.is_empty() {
            write!(step, " < ({} bytes)", stdin.len())?;
        }
        self.note(step);
        if !output.status.success() {
            return Err(format!(
                "[{} seed={} hash={}] fixture command failed: {}: {}",
                self.test,
                self.seed,
                self.hash,
                shell("git", args),
                lossy(&output.stderr)
            )
            .into());
        }
        Ok(output)
    }

    fn write(&mut self, root: &Path, path: &str, data: &[u8]) -> Result {
        let full = root.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(full, data)?;
        let head: Vec<u8> = data.iter().copied().take(48).collect();
        self.note(format!(
            "write {path} ({} bytes: {:?})",
            data.len(),
            String::from_utf8_lossy(&head)
        ));
        Ok(())
    }

    /// One run of each tool. Returns whether they agree.
    fn compare(
        &mut self,
        what: &str,
        expected: &Output,
        actual: &Output,
        exact_stderr: bool,
    ) -> bool {
        let stderr = if exact_stderr {
            expected.stderr == actual.stderr
        } else {
            expected.stderr.is_empty() == actual.stderr.is_empty()
        };
        if expected.status.code() == actual.status.code()
            && expected.stdout == actual.stdout
            && stderr
        {
            return true;
        }
        let at = expected
            .stdout
            .split(|&byte| byte == b'\n')
            .zip(actual.stdout.split(|&byte| byte == b'\n'))
            .take_while(|(ours, theirs)| ours == theirs)
            .count();
        let line = |bytes: &[u8]| {
            bytes
                .split(|&byte| byte == b'\n')
                .nth(at)
                .map_or_else(|| "<end>".to_owned(), lossy)
        };
        self.fail(format!(
            "{what}\n      git:  exit {:?}, {} stdout bytes, stderr {:?}\n      rgit: exit {:?}, {} stdout bytes, stderr {:?}\n      stdout line {at}: git {:?} | rgit {:?}",
            expected.status.code(),
            expected.stdout.len(),
            lossy(&expected.stderr),
            actual.status.code(),
            actual.stdout.len(),
            lossy(&actual.stderr),
            line(&expected.stdout),
            line(&actual.stdout),
        ));
        false
    }

    /// Both tools must succeed or fail together, and agree on everything
    /// when they succeed. The exit code and the text of a failure are not
    /// compared.
    fn same_outcome(&mut self, what: &str, expected: &Output, actual: &Output) -> bool {
        if expected.status.success() && actual.status.success() {
            return self.compare(what, expected, actual, false);
        }
        let agree = expected.status.success() == actual.status.success();
        if !agree {
            self.fail(format!(
                "{what}\n      git:  exit {:?}, stderr {:?}\n      rgit: exit {:?}, stderr {:?}",
                expected.status.code(),
                lossy(&expected.stderr),
                actual.status.code(),
                lossy(&actual.stderr),
            ));
        }
        agree
    }

    /// The same read-only command of both tools in one repository.
    fn same(
        &mut self,
        root: &Path,
        cwd: &Path,
        args: &[&str],
        stdin: &[u8],
        exact_stderr: bool,
    ) -> Result<bool> {
        let expected = pipe(tool(Tool::Git, root, cwd).args(args), stdin)?;
        let actual = pipe(tool(Tool::Rgit, root, cwd).args(args), stdin)?;
        let place = cwd.strip_prefix(root).unwrap_or(cwd);
        let what = if place.as_os_str().is_empty() {
            shell("<tool>", args)
        } else {
            format!("(cd {} && {})", place.display(), shell("<tool>", args))
        };
        Ok(self.compare(&what, &expected, &actual, exact_stderr))
    }

    fn finish(mut self, dirs: &mut [&mut tempfile::TempDir], report: &mut String) {
        if self.failures.is_empty() {
            return;
        }
        if std::env::var_os("RGIT_MBT_KEEP").is_some() {
            for dir in dirs {
                dir.disable_cleanup(true);
                self.steps.push(format!("kept {}", dir.path().display()));
            }
        }
        let _ = writeln!(
            report,
            "[{} seed={} hash={}] {} divergence(s)\n  replay: RGIT_MBT_SEED={} cargo test -p rgit-cli --test cli_suite wave12_hardening_mbt::{}\n  steps:",
            self.test,
            self.seed,
            self.hash,
            self.failures.len(),
            self.seed,
            self.test
        );
        for step in &self.steps {
            let _ = writeln!(report, "    {step}");
        }
        for failure in &self.failures {
            let _ = writeln!(report, "  DIVERGENCE {failure}");
        }
    }
}

fn init(case: &mut Case, root: &Path) -> Result {
    let hash = case.hash;
    case.git(root, &["init", "-qb", "main", "--object-format", hash])?;
    for (key, value) in [
        ("core.autocrlf", "false"),
        ("gc.auto", "0"),
        ("maintenance.auto", "false"),
        ("user.name", "Test"),
        ("user.email", "test@example.invalid"),
    ] {
        case.git(root, &["config", key, value])?;
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
enum Node {
    Dir,
    File { executable: bool, data: Vec<u8> },
    Link(PathBuf),
}

fn executable(path: &Path) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(fs::metadata(path)?.permissions().mode() & 0o100 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Everything below `root` but its Git directory.
fn snapshot(root: &Path) -> Result<BTreeMap<String, Node>> {
    fn visit(root: &Path, dir: &Path, out: &mut BTreeMap<String, Node>) -> Result {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            if name == ".git" {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                out.insert(name, Node::Link(fs::read_link(&path)?));
            } else if kind.is_dir() {
                out.insert(name, Node::Dir);
                visit(root, &path, out)?;
            } else {
                let node = Node::File {
                    executable: executable(&path)?,
                    data: fs::read(&path)?,
                };
                out.insert(name, node);
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    visit(root, root, &mut out)?;
    Ok(out)
}

fn snapshot_difference(
    expected: &BTreeMap<String, Node>,
    actual: &BTreeMap<String, Node>,
) -> Option<String> {
    let names: BTreeSet<&String> = expected.keys().chain(actual.keys()).collect();
    let mut differences = String::new();
    for name in names {
        let (ours, theirs) = (actual.get(name), expected.get(name));
        if ours == theirs {
            continue;
        }
        let show = |node: Option<&Node>| match node {
            None => "absent".to_owned(),
            Some(Node::Dir) => "directory".to_owned(),
            Some(Node::Link(target)) => format!("link to {}", target.display()),
            Some(Node::File { executable, data }) => {
                format!(
                    "file x={executable} {:?}",
                    lossy(&data[..data.len().min(60)])
                )
            }
        };
        let _ = write!(
            differences,
            "\n      {name}: git {} | rgit {}",
            show(theirs),
            show(ours)
        );
    }
    (!differences.is_empty()).then_some(differences)
}

fn numbered(lines: usize, version: usize, salt: usize) -> String {
    (0..lines)
        .map(|line| {
            format!(
                "file {salt} line {line} revision {}\n",
                version * (line % 7)
            )
        })
        .collect()
}

// ---------------------------------------------------------------------
// PWR-1121: cat-file --batch-all-objects
// ---------------------------------------------------------------------

fn loose_files(root: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root.join(".git/objects"))? {
        let dir = entry?.path();
        let Some(prefix) = dir.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if prefix.len() != 2 || !prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        for file in fs::read_dir(&dir)? {
            let path = file?.path();
            let Some(rest) = path.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if rest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                files.insert(format!("{prefix}{rest}"), path);
            }
        }
    }
    Ok(files)
}

#[cfg_attr(not(unix), allow(dead_code))]
struct Pack {
    path: PathBuf,
    modified: SystemTime,
    /// Object names in offset order.
    ids: Vec<String>,
}

fn packs(root: &Path, hash: &str) -> Result<Vec<Pack>> {
    let mut packs = Vec::new();
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let index = entry?.path();
        if index.extension().is_none_or(|extension| extension != "idx") {
            continue;
        }
        let output = tool(Tool::Git, root, root)
            .args(["show-index", &format!("--object-format={hash}")])
            .stdin(fs::File::open(&index)?)
            .output()?;
        assert!(output.status.success(), "show-index: {output:?}");
        let mut rows = Vec::new();
        for row in String::from_utf8(output.stdout)?.lines() {
            let mut fields = row.split(' ');
            let offset: u64 = fields.next().ok_or("offset")?.parse()?;
            rows.push((offset, fields.next().ok_or("name")?.to_owned()));
        }
        rows.sort();
        let path = index.with_extension("pack");
        packs.push(Pack {
            modified: fs::metadata(&path)?.modified()?,
            path,
            ids: rows.into_iter().map(|row| row.1).collect(),
        });
    }
    packs.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(packs)
}

/// Loose objects, packs that repeat each other, offset and reference
/// deltas, loose copies of packed objects, a multi-pack index, tags of
/// every object type and replace refs.
fn object_store(case: &mut Case, root: &Path, rng: &mut SplitMix64) -> Result {
    init(case, root)?;
    let (mut version, mut tags) = (0, 0);
    for _ in 0..2 + rng.below(4) {
        for _ in 0..1 + rng.below(3) {
            version += 1;
            for _ in 0..1 + rng.below(3) {
                let file = rng.below(5);
                let data = match rng.below(12) {
                    0 => Vec::new(),
                    1 => b"\0binary\xff\n".repeat(1 + rng.below(40)),
                    _ => numbered(5 + rng.below(200), version, file).into_bytes(),
                };
                case.write(root, &format!("d{}/f{file}", file % 2), &data)?;
            }
            case.write(root, "top", format!("{version}\n").as_bytes())?;
            case.git(root, &["add", "-A", "."])?;
            case.git(root, &["commit", "-qm", &format!("c{version}")])?;
        }
        if rng.chance(45) {
            tags += 1;
            let target = match rng.below(4) {
                0 => "HEAD^{tree}".to_owned(),
                1 => "HEAD:top".to_owned(),
                2 if tags > 1 => format!("v{}", tags - 1),
                _ => "HEAD".to_owned(),
            };
            let name = format!("v{tags}");
            case.git(root, &["tag", "-am", "annotated", &name, &target])?;
        }
        if version >= 2 && rng.chance(30) {
            // A listing names the object stored under each name, never
            // its replacement.
            if rng.chance(50) {
                case.git(root, &["replace", "-f", "HEAD", "HEAD~1"])?;
            } else {
                case.git(root, &["replace", "-f", "HEAD:top", "HEAD~1:top"])?;
            }
        }
        let mut saved = Vec::new();
        if rng.chance(35) {
            let loose: Vec<PathBuf> = loose_files(root)?.into_values().collect();
            for _ in 0..loose.len().min(3) {
                let path = &loose[rng.below(loose.len())];
                saved.push((path.clone(), fs::read(path)?));
            }
        }
        let depth = format!("--depth={}", 1 + rng.below(50));
        let window = format!("--window={}", 1 + rng.below(20));
        match rng.below(8) {
            0 | 1 => {}
            2 => drop(case.git(root, &["repack", "-qd"])?),
            3 => drop(case.git(root, &["repack", "-qa"])?),
            4 => drop(case.git(root, &["repack", "-qad"])?),
            5 => drop(case.git(root, &["repack", "-qadf", &depth, &window])?),
            6 => drop(case.git(
                root,
                &["-c", "repack.useDeltaBaseOffset=false", "repack", "-qadf"],
            )?),
            _ => {
                case.git(root, &["repack", "-qd"])?;
                case.git(root, &["multi-pack-index", "write"])?;
            }
        }
        for (path, bytes) in saved {
            if !path.exists() {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, bytes)?;
                case.note(format!(
                    "restore the loose copy {}",
                    path.strip_prefix(root)?.display()
                ));
            }
        }
    }
    Ok(())
}

fn sorted_rows(output: &Output, split: u8) -> Output {
    let mut rows: Vec<&[u8]> = output.stdout.split(|&byte| byte == split).collect();
    rows.sort();
    Output {
        status: output.status,
        stdout: rows.join(&[split][..]),
        stderr: output.stderr.clone(),
    }
}

/// rgit documents its unordered listing: loose objects, then each pack from
/// newest to oldest in offset order, each name once.
#[cfg(unix)]
fn unordered_listing_order(case: &mut Case, root: &Path, rng: &mut SplitMix64) -> Result {
    let hash = case.hash;
    let mut packs = packs(root, hash)?;
    // Give every pack its own second, in an order unrelated to its name.
    let mut ages: Vec<u64> = (1..=packs.len() as u64).collect();
    for at in (1..ages.len()).rev() {
        ages.swap(at, rng.below(at + 1));
    }
    let now = SystemTime::now();
    for (pack, age) in packs.iter_mut().zip(ages) {
        pack.modified = now - Duration::from_secs(60 * age);
        fs::File::open(&pack.path)?.set_modified(pack.modified)?;
        case.note(format!(
            "set the mtime of {} to {age} minutes ago",
            pack.path.strip_prefix(root)?.display()
        ));
    }
    packs.sort_by_key(|pack| std::cmp::Reverse(pack.modified));
    let args = [
        "cat-file",
        "--batch-all-objects",
        "--unordered",
        "--batch-check=%(objectname)",
    ];
    let actual = tool(Tool::Rgit, root, root).args(args).output()?;
    let rows: Vec<String> = String::from_utf8(actual.stdout)?
        .lines()
        .map(str::to_owned)
        .collect();
    let mut seen: BTreeSet<String> = loose_files(root)?.into_keys().collect();
    let loose = seen.len();
    let first: BTreeSet<String> = rows.iter().take(loose).cloned().collect();
    if first != seen {
        case.fail(format!(
            "{}: the first {loose} rows are not the loose objects",
            shell("rgit", &args)
        ));
        return Ok(());
    }
    let mut expected = Vec::new();
    for pack in &packs {
        for id in &pack.ids {
            if seen.insert(id.clone()) {
                expected.push(id.clone());
            }
        }
    }
    if rows[loose..] != expected[..] {
        let at = rows[loose..]
            .iter()
            .zip(&expected)
            .take_while(|(ours, theirs)| ours == theirs)
            .count();
        case.fail(format!(
            "{}: packed row {at} is {:?}, newest pack first in offset order gives {:?}",
            shell("rgit", &args),
            rows.get(loose + at),
            expected.get(at)
        ));
    }
    Ok(())
}

const LISTINGS: &[&[&str]] = &[
    &["--batch-check"],
    &["--batch-check", "--buffer"],
    &["--batch-check", "-Z"],
    &["--batch-check=%(objecttype) %(objectname) %(objectsize)"],
    &["--batch-check=%(objecttype)%(rest)|%(objectsize)"],
    &["--batch-check", "--filter=blob:none"],
    &["--batch-check", "--filter=object:type=tree"],
    &["--batch-check", "--filter=object:type=commit"],
    &["--batch-check", "--filter=object:type=tag"],
    &["--batch-check", "--filter=object:type=blob"],
];

const DISK_LISTING: &[&str] =
    &["--batch-check=%(objectname) %(objecttype) %(objectsize) %(objectsize:disk)"];

fn cat_file_case(case: &mut Case, root: &Path, rng: &mut SplitMix64) -> Result {
    object_store(case, root, rng)?;
    let stored = loose_files(root)?.len()
        + packs(root, case.hash)?
            .iter()
            .map(|pack| pack.ids.len())
            .sum::<usize>();
    let distinct: BTreeSet<String> = loose_files(root)?
        .into_keys()
        .chain(
            packs(root, case.hash)?
                .into_iter()
                .flat_map(|pack| pack.ids),
        )
        .collect();
    let mut formats = LISTINGS.to_vec();
    if stored == distinct.len() {
        // Two copies of one object can differ in stored size.
        formats.push(DISK_LISTING);
    }
    let mut chosen = vec![formats[0]];
    for _ in 0..4 {
        chosen.push(formats[rng.below(formats.len())]);
    }
    for format in chosen {
        let args = [&["cat-file", "--batch-all-objects"], format].concat();
        case.same(root, root, &args, b"", false)?;
        // C Git documents no order here, only that each object appears once.
        let args = [&args[..], &["--unordered"]].concat();
        let split = if format.contains(&"-Z") { 0 } else { b'\n' };
        let expected = tool(Tool::Git, root, root).args(&args).output()?;
        let actual = tool(Tool::Rgit, root, root).args(&args).output()?;
        case.compare(
            &format!("{} | sort", shell("<tool>", &args)),
            &sorted_rows(&expected, split),
            &sorted_rows(&actual, split),
            false,
        );
        if format == ["--batch-check"] {
            let rows = actual.stdout.split(|&byte| byte == b'\n').count() - 1;
            if rows != distinct.len() {
                case.fail(format!(
                    "{}: {rows} rows for {} distinct objects",
                    shell("rgit", &args),
                    distinct.len()
                ));
            }
        }
    }
    #[cfg(unix)]
    unordered_listing_order(case, root, rng)?;
    Ok(())
}

#[test]
fn seeded_object_listings_match_git() -> Result {
    let mut report = String::new();
    for seed in seeds(1_121_000, 3)? {
        for hash in HASHES {
            let mut case = Case::new("seeded_object_listings_match_git", seed, hash);
            let mut dir = tempfile::tempdir()?;
            let mut rng = SplitMix64(seed ^ 0x1121_0c47_f11e_0001);
            cat_file_case(&mut case, dir.path(), &mut rng)?;
            case.finish(&mut [&mut dir], &mut report);
        }
    }
    assert!(report.is_empty(), "{report}");
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1122: pack-objects --revs
// ---------------------------------------------------------------------

fn import(case: &mut Case, root: &Path, stream: &[u8]) -> Result<Vec<String>> {
    let marks = root.join(".git/w12-marks");
    let read = format!("--import-marks-if-exists={}", marks.display());
    let write = format!("--export-marks={}", marks.display());
    case.git_with(
        root,
        // The second import rewinds branches the first one made.
        &["fast-import", "--quiet", "--force", &read, &write],
        &[],
        stream,
    )?;
    let mut ids = Vec::new();
    for line in fs::read_to_string(marks)?.lines() {
        let (mark, id) = line.split_once(' ').ok_or("mark row")?;
        let at: usize = mark.trim_start_matches(':').parse()?;
        if ids.len() < at {
            ids.resize(at, String::new());
        }
        ids[at - 1] = id.to_owned();
    }
    Ok(ids)
}

/// Commits that rewrite a few paths again and again, sometimes back to an
/// earlier version, in two imports with a repack between and after them.
fn versioned_history(case: &mut Case, root: &Path, rng: &mut SplitMix64) -> Result<Vec<String>> {
    init(case, root)?;
    let paths = 3 + rng.below(4);
    let commits = 12 + rng.below(28);
    let first = 4 + rng.below(commits - 6);
    let mut trees: Vec<BTreeMap<usize, usize>> = Vec::new();
    let mut versions = vec![0; paths];
    let mut ids = Vec::new();
    for range in [0..first, first..commits] {
        let mut stream = Vec::new();
        for commit in range {
            let mut parents = Vec::new();
            if commit > 0 {
                parents.push(if rng.chance(80) {
                    commit - 1
                } else {
                    rng.below(commit)
                });
                if rng.chance(15) {
                    let other = rng.below(commit);
                    if !parents.contains(&other) {
                        parents.push(other);
                    }
                }
            }
            let mut tree = parents
                .first()
                .map(|&parent| trees[parent].clone())
                .unwrap_or_default();
            for _ in 0..1 + rng.below(3) {
                let path = rng.below(paths);
                if rng.chance(8) && tree.len() > 1 {
                    tree.remove(&path);
                } else if rng.chance(15) && versions[path] > 1 {
                    // An earlier version returns: the blob is stored already.
                    tree.insert(path, 1 + rng.below(versions[path]));
                } else {
                    versions[path] += 1;
                    tree.insert(path, versions[path]);
                }
            }
            let message = format!("c{commit}");
            writeln!(
                stream,
                "reset refs/heads/work\n\ncommit refs/heads/work\nmark :{}\ncommitter Test <test@example.invalid> {} +0000\ndata {}\n{message}",
                commit + 1,
                1_767_225_600 + 60 * commit,
                message.len()
            )?;
            for (nth, parent) in parents.iter().enumerate() {
                let verb = if nth == 0 { "from" } else { "merge" };
                writeln!(stream, "{verb} :{}", parent + 1)?;
            }
            stream.extend_from_slice(b"deleteall\n");
            for (&path, &version) in &tree {
                let data = numbered(40 + 25 * path, version, path);
                write!(
                    stream,
                    "M 100644 inline d{}/f{path}\ndata {}\n{data}\n",
                    path % 3,
                    data.len()
                )?;
            }
            // A ref for every commit: a repack must not drop a side branch.
            writeln!(
                stream,
                "\nreset refs/keep/c{commit}\nfrom :{}\n",
                commit + 1
            )?;
            trees.push(tree);
        }
        writeln!(stream, "reset refs/heads/main\nfrom :{}\n", trees.len())?;
        ids = import(case, root, &stream)?;
        let depth = format!("--depth={}", 1 + rng.below(50));
        match rng.below(6) {
            0 => {}
            1 => drop(case.git(root, &["repack", "-qd"])?),
            2 => drop(case.git(root, &["repack", "-qa"])?),
            3 => drop(case.git(root, &["repack", "-qad"])?),
            4 => drop(case.git(root, &["repack", "-qadf", &depth, "--window=10"])?),
            _ => drop(case.git(
                root,
                &["-c", "repack.useDeltaBaseOffset=false", "repack", "-qadf"],
            )?),
        }
    }
    Ok(ids)
}

/// The objects of a pack that C Git accepts strictly, or why it does not.
fn pack_contents(
    root: &Path,
    name: &str,
    pack: &[u8],
) -> Result<std::result::Result<Vec<String>, String>> {
    let dir = root.join(".git/w12-packs");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}.pack"));
    fs::write(&path, pack)?;
    let index = path.with_extension("idx");
    let indexed = tool(Tool::Git, root, root)
        .args(["index-pack", "--strict", "-o"])
        .arg(&index)
        .arg(&path)
        .output()?;
    if !indexed.status.success() {
        return Ok(Err(format!(
            "index-pack --strict: {}",
            lossy(&indexed.stderr)
        )));
    }
    let verified = tool(Tool::Git, root, root)
        .args(["verify-pack", "-v"])
        .arg(&index)
        .output()?;
    if !verified.status.success() {
        return Ok(Err(format!("verify-pack: {}", lossy(&verified.stderr))));
    }
    let mut ids: Vec<String> = String::from_utf8(verified.stdout)?
        .lines()
        .map(|row| row.split_ascii_whitespace().collect::<Vec<_>>())
        .filter(|row| matches!(row.get(1), Some(&("commit" | "tree" | "blob" | "tag"))))
        .map(|row| row[0].to_owned())
        .collect();
    ids.sort();
    Ok(Ok(ids))
}

fn pack_objects_case(case: &mut Case, root: &Path, rng: &mut SplitMix64) -> Result {
    let ids = versioned_history(case, root, rng)?;
    let commits = ids.len();
    for query in 0..4 {
        let mut input = String::new();
        let mut newest = 0;
        for _ in 0..1 + usize::from(rng.chance(20)) {
            let commit = if rng.chance(60) {
                commits - 1 - rng.below(commits.min(6))
            } else {
                rng.below(commits)
            };
            newest = newest.max(commit);
            writeln!(input, "{}", ids[commit])?;
        }
        // Few exclusions near the tip select a small part of a pack. None,
        // or unrelated ones, select most of it.
        let exclusions = match rng.below(10) {
            0..2 => 0,
            2..7 => 1,
            _ => 2 + rng.below(2),
        };
        for _ in 0..exclusions {
            let commit = if rng.chance(60) {
                newest.saturating_sub(1 + rng.below(4))
            } else {
                rng.below(commits)
            };
            writeln!(input, "^{}", ids[commit])?;
        }
        let mut args = vec!["pack-objects", "--stdout", "--revs", "-q"];
        if rng.chance(50) {
            args.push("--delta-base-offset");
        }
        if rng.chance(35) {
            args.push("--filter=blob:none");
        }
        if rng.chance(20) {
            args.push(
                [
                    "--no-reuse-delta",
                    "--window=0",
                    "--depth=1",
                    "--no-reuse-object",
                ][rng.below(4)],
            );
        }
        let what = format!(
            "printf {:?} | {}",
            input.replace('\n', "\\n"),
            shell("<tool>", &args)
        );
        let expected = pipe(tool(Tool::Git, root, root).args(&args), input.as_bytes())?;
        let actual = pipe(tool(Tool::Rgit, root, root).args(&args), input.as_bytes())?;
        if !expected.status.success() {
            return Err(format!("git refused {what}: {}", lossy(&expected.stderr)).into());
        }
        if !actual.status.success() {
            case.fail(format!(
                "{what}: rgit exit {:?}: {}",
                actual.status.code(),
                lossy(&actual.stderr)
            ));
            continue;
        }
        let theirs = pack_contents(root, &format!("git-{query}"), &expected.stdout)?
            .map_err(|error| format!("git wrote a pack git rejects: {error}"))?;
        match pack_contents(root, &format!("rgit-{query}"), &actual.stdout)? {
            Err(error) => case.fail(format!("{what}: git rejects rgit's pack: {error}")),
            Ok(ours) if ours != theirs => {
                let (ours, theirs): (BTreeSet<_>, BTreeSet<_>) =
                    (ours.into_iter().collect(), theirs.into_iter().collect());
                case.fail(format!(
                    "{what}: object sets differ\n      only git:  {:?}\n      only rgit: {:?}",
                    theirs.difference(&ours).take(6).collect::<Vec<_>>(),
                    ours.difference(&theirs).take(6).collect::<Vec<_>>()
                ));
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

#[test]
fn seeded_revision_packs_hold_gits_objects() -> Result {
    let mut report = String::new();
    for seed in seeds(1_122_000, 3)? {
        for hash in HASHES {
            let mut case = Case::new("seeded_revision_packs_hold_gits_objects", seed, hash);
            let mut dir = tempfile::tempdir()?;
            let mut rng = SplitMix64(seed ^ 0x1122_9ac4_0b1e_0002);
            pack_objects_case(&mut case, dir.path(), &mut rng)?;
            case.finish(&mut [&mut dir], &mut report);
        }
    }
    assert!(report.is_empty(), "{report}");
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1127: clean --quiet
// ---------------------------------------------------------------------

const UNTRACKED: &[&str] = &[
    "new.txt",
    "x.o",
    "keep.o",
    "a.log",
    "top-only",
    "tmp1",
    "build/out.bin",
    "build/sub/deep.o",
    "dir/new.c",
    "dir/x.o",
    "dir/sub/y.tmp",
    "dir/top-only",
    "fresh/a",
    "fresh/b/c",
    "only/ignored.o",
    "only/more.log",
    "tracked/untracked",
    "tracked/z.o",
];

const IGNORES: &[&str] = &[
    "*.o",
    "build/",
    "*.log",
    "!keep.o",
    "/top-only",
    "tmp*",
    "fresh/b",
    "only/",
];

/// Returns whether the worktree is flat: every untracked file lies in a
/// directory that holds a tracked file.
fn untidy_worktree(case: &mut Case, root: &Path, rng: &mut SplitMix64) -> Result<bool> {
    init(case, root)?;
    case.write(root, "root.txt", b"tracked\n")?;
    let flat = rng.chance(30);
    let mut tracked = vec![""];
    for path in ["tracked/a", "tracked/sub/b", "dir/c.c"] {
        if rng.chance(70) {
            case.write(root, path, b"tracked\n")?;
            tracked.push(path.split_once('/').map_or("", |(top, _)| top));
        }
    }
    let ignores: String = IGNORES
        .iter()
        .filter(|_| rng.chance(45))
        .map(|pattern| format!("{pattern}\n"))
        .collect();
    let committed = rng.chance(60);
    if committed && !ignores.is_empty() {
        case.write(root, ".gitignore", ignores.as_bytes())?;
    }
    case.git(root, &["add", "-A", "."])?;
    case.git(root, &["commit", "-qm", "base"])?;
    if !committed && !ignores.is_empty() {
        // The ignore file is itself untracked.
        case.write(root, ".gitignore", ignores.as_bytes())?;
    }
    if rng.chance(30) {
        let nested = ["*.tmp\n", "!x.o\n", "new.c\n"][rng.below(3)];
        case.write(root, "dir/.gitignore", nested.as_bytes())?;
    }
    if rng.chance(20) {
        case.write(root, ".git/info/exclude", b"*.c\n")?;
    }
    for path in UNTRACKED {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        if rng.chance(45) && (!flat || tracked.contains(&parent)) {
            case.write(root, path, format!("{path}\n").as_bytes())?;
        }
    }
    for path in ["hollow", "dir/hollow/deeper"] {
        if rng.chance(30) && !flat {
            fs::create_dir_all(root.join(path))?;
            case.note(format!("mkdir -p {path}"));
        }
    }
    Ok(flat)
}

fn clean_case(case: &mut Case, scratch: &Path, rng: &mut SplitMix64) -> Result {
    let source = scratch.join("source");
    fs::create_dir(&source)?;
    let flat = untidy_worktree(case, &source, rng)?;
    for run in 0..5 {
        let mut short = String::new();
        short.push(if rng.chance(35) { 'n' } else { 'f' });
        // Known gaps that predate PWR-1127:
        // - `-X` and untracked directories. Without `-d` Git removes the
        //   ignored files inside them and rgit does not look there. With
        //   `-d` Git removes a directory that holds nothing but ignored
        //   files as one entry, and rgit removes the files and leaves the
        //   directory. So `-X` only cleans a flat worktree.
        // - `-x` with `-X`: Git dies with status 128, rgit reports a usage
        //   error with status 2.
        if rng.chance(60) {
            short.push('d');
        }
        match rng.below(100) {
            0..25 => short.push('x'),
            25..50 if flat => short.push('X'),
            _ => {}
        }
        let quiet = rng.below(10);
        if quiet < 4 {
            short.push('q');
        }
        let mut owned: Vec<String> = if rng.chance(50) {
            vec![format!("-{short}")]
        } else {
            short.chars().map(|flag| format!("-{flag}")).collect()
        };
        if (4..6).contains(&quiet) {
            owned.insert(rng.below(owned.len() + 1), "--quiet".into());
        }
        if rng.chance(8) {
            owned.push("--no-quiet".into());
        }
        if rng.chance(20) {
            owned.push("-e".into());
            owned.push(["new.txt", "*.c", "fresh", "x.o", "only"][rng.below(5)].into());
        }
        let mut args = vec!["clean"];
        args.extend(owned.iter().map(String::as_str));
        let (theirs, ours) = (
            scratch.join(format!("git{run}")),
            scratch.join(format!("rgit{run}")),
        );
        copy_dir_all(&source, &theirs)?;
        copy_dir_all(&source, &ours)?;
        let expected = pipe(tool(Tool::Git, &theirs, &theirs).args(&args), b"")?;
        let actual = pipe(tool(Tool::Rgit, &ours, &ours).args(&args), b"")?;
        let what = shell("<tool>", &args);
        case.compare(&what, &expected, &actual, false);
        if let Some(difference) = snapshot_difference(&snapshot(&theirs)?, &snapshot(&ours)?) {
            case.fail(format!("{what}: the worktrees differ{difference}"));
        }
        fs::remove_dir_all(&theirs)?;
        fs::remove_dir_all(&ours)?;
    }
    Ok(())
}

#[test]
fn seeded_quiet_cleans_remove_what_git_removes() -> Result {
    let mut report = String::new();
    for seed in seeds(1_127_000, 4)? {
        for hash in HASHES {
            let mut case = Case::new("seeded_quiet_cleans_remove_what_git_removes", seed, hash);
            let mut dir = tempfile::tempdir()?;
            let mut rng = SplitMix64(seed ^ 0x1127_c1ea_0000_0003);
            clean_case(&mut case, dir.path(), &mut rng)?;
            case.finish(&mut [&mut dir], &mut report);
        }
    }
    assert!(report.is_empty(), "{report}");
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1123, PWR-1124, PWR-1126: merge bases, ranged walks and logs
// ---------------------------------------------------------------------

const PATHS: [&str; 4] = ["init/main.c", "other", "third", "dir/f"];

/// A random history with merges of two and three parents that cross each
/// other, unrelated roots, repeated changes, commits that change nothing
/// and dates that run backwards or collide.
fn tangled_history(
    case: &mut Case,
    root: &Path,
    rng: &mut SplitMix64,
) -> Result<(Vec<String>, bool)> {
    init(case, root)?;
    let commits = 10 + rng.below(30);
    let tied = rng.chance(25);
    let mut trees: Vec<BTreeMap<&str, usize>> = Vec::new();
    let mut stream = Vec::new();
    let mut named = Vec::new();
    for commit in 0..commits {
        let wanted = match rng.below(10) {
            _ if commit == 0 => 0,
            0 if commit > 5 => 0,
            1..3 => 2,
            3 if commit > 3 => 3,
            _ => 1,
        };
        let mut parents: Vec<usize> = Vec::new();
        for _ in 0..wanted {
            let parent = commit - 1 - rng.below(commit.min(7));
            if !parents.contains(&parent) {
                parents.push(parent);
            }
        }
        let mut tree = parents
            .first()
            .map(|&parent| trees[parent].clone())
            .unwrap_or_default();
        for &other in parents.iter().skip(1) {
            for (&path, &content) in &trees[other] {
                if !tree.contains_key(path) && rng.chance(60) {
                    tree.insert(path, content);
                }
            }
        }
        let edits = match (parents.len() > 1, rng.below(10)) {
            (true, 0..7) | (false, 0) => 0,
            (false, 8..10) => 2,
            _ => 1,
        };
        for _ in 0..edits {
            let path = PATHS[rng.below(PATHS.len())];
            if rng.chance(10) && tree.len() > 1 {
                tree.remove(path);
            } else {
                // Few contents: branches repeat each other's changes.
                tree.insert(path, rng.below(5));
            }
        }
        let time = if tied {
            1_700_000_000 + 100 * rng.below(6)
        } else {
            1_700_000_000 + 40 * commit - 7 * rng.below(23)
        };
        let mark = commit + 1;
        let message = mark.to_string();
        writeln!(
            stream,
            "reset refs/heads/work\n\ncommit refs/heads/work\nmark :{mark}\nauthor A <a@a> {} +0000\ncommitter C <c@c> {time} +0000\ndata {}\n{message}",
            1_700_010_000 - mark,
            message.len()
        )?;
        for (nth, parent) in parents.iter().enumerate() {
            let verb = if nth == 0 { "from" } else { "merge" };
            writeln!(stream, "{verb} :{}", parent + 1)?;
        }
        stream.extend_from_slice(b"deleteall\n");
        for (path, content) in &tree {
            writeln!(stream, "M 100644 inline {path}\ndata 2\n{content}\n")?;
        }
        stream.push(b'\n');
        if rng.chance(20) {
            writeln!(stream, "reset refs/heads/b{mark}\nfrom :{mark}\n")?;
        }
        if rng.chance(16) {
            named.push((commit, rng.chance(50)));
        }
        trees.push(tree);
    }
    writeln!(stream, "reset refs/heads/main\nfrom :{commits}\n")?;
    let ids = import(case, root, &stream)?;
    case.git(root, &["update-ref", "-d", "refs/heads/work"])?;
    for (commit, annotated) in named {
        if annotated {
            let name = format!("v{commit}");
            case.git(root, &["tag", "-am", "annotated", &name, &ids[commit]])?;
        } else {
            case.git(root, &["tag", &format!("t{commit}"), &ids[commit]])?;
        }
    }
    // No commit-graph, one of either generation format, one that stops
    // below the newest commits, or a chain of two layers.
    let generation = ["1", "2"][rng.below(2)];
    case.git(
        root,
        &["config", "commitGraph.generationVersion", generation],
    )?;
    let older = ids[..commits / 2 + 1].join("\n") + "\n";
    let mut write = vec!["commit-graph", "write"];
    if rng.chance(50) {
        write.push("--changed-paths");
    }
    match rng.below(5) {
        0 => {}
        1 | 2 => {
            write.push("--reachable");
            case.git(root, &write)?;
        }
        3 => {
            write.push("--stdin-commits");
            case.git_with(root, &write, &[], older.as_bytes())?;
        }
        _ => {
            let layer = [&write[..], &["--stdin-commits", "--split"]].concat();
            case.git_with(root, &layer, &[], older.as_bytes())?;
            let layer = [&write[..], &["--reachable", "--split=no-merge"]].concat();
            case.git(root, &layer)?;
        }
    }
    Ok((ids, tied))
}

/// A query, and whether its rows are compared as a set. `tied` histories
/// repeat committer dates.
fn history_query(rng: &mut SplitMix64, ids: &[String], tied: bool) -> (Vec<String>, bool) {
    let mut pick = || {
        if rng.chance(55) {
            ids[ids.len() - 1 - rng.below(ids.len().min(8))].clone()
        } else {
            ids[rng.below(ids.len())].clone()
        }
    };
    let (a, b, c) = (pick(), pick(), pick());
    let count = (1 + rng.below(12)).to_string();
    let path = PATHS[rng.below(PATHS.len())];
    let symmetric = format!("{a}...{b}");
    let range = format!("{b}..{a}");
    let not_b = format!("^{b}");
    // Left alone, each a known gap outside Wave 12: `%m` without
    // `--left-right` prints another side marker, `log A..B -- <path>` drops
    // a merge that is unchanged relative to an excluded parent, and
    // `log --graph --boundary` is refused. Where several tips share a
    // committer date, `log` in a topological order lists them in the
    // reverse of Git's order, with or without `--simplify-by-decoration`.
    // `rev-list` agrees with Git and stands in for it there. Merge bases
    // that share a committer date come in another order than Git's, and
    // `merge-base` without `--all` prints the first: in a tied history all
    // of them are asked for and compared as a set.
    let template = rng.below(24);
    let query: Vec<&str> = match template {
        0 if tied => vec!["merge-base", "--all", &a, &b],
        0 => vec!["merge-base", &a, &b],
        1 => vec!["merge-base", "--all", &a, &b],
        2 => vec!["merge-base", "--all", &a, &b, &c],
        3 if tied => vec!["merge-base", "--octopus", "--all", &a, &b, &c],
        3 => vec!["merge-base", "--octopus", &a, &b, &c],
        4 => vec!["merge-base", "--independent", &a, &b, &c],
        5 => vec!["merge-base", "--is-ancestor", &a, &b],
        6 => vec!["rev-list", "--topo-order", "-n", &count, &a],
        7 => vec!["rev-list", "--topo-order", &a, &not_b],
        8 => vec!["rev-list", "--date-order", "-n", &count, &a],
        9 => vec!["rev-list", "--date-order", &a, &not_b],
        10 => vec!["rev-list", "--left-right", "--count", &symmetric],
        11 => vec!["rev-list", "--count", &range],
        12 => vec!["rev-list", "--left-right", &symmetric],
        13 => vec!["rev-list", "--left-right", "--cherry-mark", &symmetric],
        14 => vec![
            "rev-list",
            "--cherry-pick",
            "--right-only",
            "--count",
            &symmetric,
        ],
        15 => vec!["rev-list", "-n", &count, &range],
        16 => vec!["rev-list", &range, "--", path],
        17 => vec![
            "log",
            "--simplify-by-decoration",
            "--format=%H %D",
            "-n",
            &count,
            &a,
        ],
        18 if !tied => vec!["log", "--simplify-by-decoration", "--format=%H %D", "--all"],
        18 | 23 => vec!["rev-list", "--simplify-by-decoration", "--all"],
        19 => vec!["log", "-n", &count, "--format=%H", &a, "--", path],
        20 => vec![
            "log",
            "--cherry-mark",
            "--left-right",
            "-n",
            &count,
            "--format=%m %H",
            &symmetric,
        ],
        21 => vec!["log", "--left-right", "--format=%m %H", &symmetric],
        _ => vec![
            "rev-list",
            "--count",
            "--left-right",
            "--cherry-mark",
            &symmetric,
        ],
    };
    (
        query.into_iter().map(str::to_owned).collect(),
        tied && template < 5,
    )
}

fn history_case(case: &mut Case, root: &Path, rng: &mut SplitMix64) -> Result {
    let (ids, tied) = tangled_history(case, root, rng)?;
    for _ in 0..24 {
        let (query, unordered) = history_query(rng, &ids, tied);
        let args: Vec<&str> = query.iter().map(String::as_str).collect();
        if unordered {
            let expected = sorted_rows(&tool(Tool::Git, root, root).args(&args).output()?, b'\n');
            let actual = sorted_rows(&tool(Tool::Rgit, root, root).args(&args).output()?, b'\n');
            let what = format!("{} | sort", shell("<tool>", &args));
            case.compare(&what, &expected, &actual, false);
        } else {
            case.same(root, root, &args, b"", false)?;
        }
    }
    Ok(())
}

#[test]
fn seeded_history_queries_match_git() -> Result {
    let mut report = String::new();
    for seed in seeds(1_123_000, 3)? {
        for hash in HASHES {
            let mut case = Case::new("seeded_history_queries_match_git", seed, hash);
            let mut dir = tempfile::tempdir()?;
            let mut rng = SplitMix64(seed ^ 0x1123_da60_0000_0004);
            history_case(&mut case, dir.path(), &mut rng)?;
            case.finish(&mut [&mut dir], &mut report);
        }
    }
    assert!(report.is_empty(), "{report}");
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1129: rev-parse operands made of dots
// ---------------------------------------------------------------------
//
// Unix only: whether `name/..` exists is the answer of the filesystem, and
// Win32 gives another one.

#[cfg(unix)]
const ATOMS: &[&str] = &[
    "HEAD", "main", "topic", "both", "v1", "nosuch", "f", "sub", "sub/f", "deep", "HEAD^", "@", "",
    ".", "..", "./f", "../f", "sub/..",
];

// Known gaps that predate PWR-1129 keep these out of the generator:
// - `<rev>:<path>` only stands alone. Inside a range or beside dots rgit
//   words an unknown revision differently and calls `HEAD:sub/..` and
//   `HEAD:./f` an "unsafe repository path", which Git resolves or reports
//   as missing from the tree.
// - `--short` is absent: rgit does not abbreviate the ends of a range.
// - No operand starts with `/`: Git accepts an absolute path that exists
//   (`/`, `/.`) and reports it as outside the repository. rgit rejects it
//   as an unknown revision.
// - `^@` is absent: Git excludes `HEAD` by its alias `@`. rgit reads the
//   parents shorthand `<rev>^@` with no revision in front.
// - A parent suffix is never followed by a separator (`HEAD^/..`) or by
//   dots inside the second end of a range (`main..HEAD^..f`): rgit stops at
//   "unsupported repository capability: revision syntax" where Git reports
//   a bad revision or an ambiguous argument.
// - No operand with a name in it climbs above the top of the worktree
//   (`sub/../..`, or `../..` under `--prefix sub/`): Git finds the
//   directory there and rgit does not look outside the worktree. Dots
//   alone may climb.
// - No operand names something below a file (`f/x`): rgit reports the
//   "Not a directory" of the filesystem as an I/O failure where Git reports
//   an ambiguous argument.
// - `--default` and `--` do not meet: Git prints the default revision
//   before the separator, rgit after the paths, and with `--verify` Git
//   then needs a single revision.
// - Under `--verify` only the first operand is a range: rgit prints a
//   range that follows a name which is no revision before it fails.
// - An empty operand is absent below the top of a worktree. Git reads it
//   there as the directory the command runs in, and rgit as no path.
// - Under `--prefix` the errors are compared by class: for a later path
//   that does not exist rgit names the prefixed path and Git the argument.
#[cfg(unix)]
const COLON_ATOMS: &[&str] = &["HEAD:f", "HEAD:sub", "topic:f", "HEAD:nosuch"];

#[cfg(unix)]
const REV_PARSE_FLAGS: &[&[&str]] = &[
    &["--verify"],
    &["-q"],
    &["--symbolic"],
    &["--revs-only"],
    &["--no-revs"],
    &["--flags"],
    &["--no-flags"],
    &["--sq"],
    &["--default", "HEAD"],
    &["--prefix", "sub/"],
];

/// Whether `operand`, read as a path `depth` directories below the top of
/// the worktree, climbs above the top after a name. `named` says that a
/// prefix already put a name in front.
#[cfg(unix)]
fn climbs_out_after_a_name(operand: &str, mut depth: usize, mut named: bool) -> bool {
    for part in operand.split('/') {
        match part {
            "" | "." => {}
            ".." if depth > 0 => depth -= 1,
            ".." if named => return true,
            ".." => {}
            _ => {
                depth += 1;
                named = true;
            }
        }
    }
    false
}

/// Whether a parent suffix meets a separator, or dots inside the second end
/// of a range.
#[cfg(unix)]
fn parent_suffix_gap(operand: &str) -> bool {
    operand.contains("^/")
        || operand
            .find("..")
            .is_some_and(|first| operand[first + 2..].contains("^.."))
}

/// Found by seeds 1129001 and 1129002 and replayed at the top of the
/// worktree, in the Git directory and in a bare repository: outside
/// a worktree an empty operand counted as an existing path, so the operands
/// after it were printed as paths.
#[cfg(unix)]
const PINNED_EMPTY_OPERANDS: &[&[&str]] = &[
    &["rev-parse", ""],
    &["rev-parse", "", "v1...../f"],
    &["rev-parse", "--sq", "", "sub/.....v1", ""],
    &["rev-parse", "HEAD", "", "."],
];

/// Found with the fix for the operands below and replayed in every place:
/// `--prefix` puts a path below the top of the worktree, and rgit looked for
/// it below the directory the command ran in.
#[cfg(unix)]
const PINNED_PREFIXES: &[&[&str]] = &[
    &["rev-parse", "--prefix", "sub/", ".."],
    &["rev-parse", "--prefix", "sub/", "f"],
    &["rev-parse", "--prefix", "sub/", "deep", "f"],
    &["rev-parse", "--prefix", "sub/", ""],
    &["rev-parse", "--prefix", "sub/", "nosuch/.."],
    &["rev-parse", "--prefix", "sub/deep/", "../f", "g"],
];

/// Found by seed 1129000 and replayed at the top of the worktree and in a
/// subdirectory: a `.` or `..` after a name that is a
/// file or missing was removed from the path before the lookup, so the
/// operand was printed as an existing path where Git reports an ambiguous
/// argument.
#[cfg(unix)]
const PINNED_DOTS_AFTER_NAMES: &[&[&str]] = &[
    &["rev-parse", "f/.."],
    &["rev-parse", "f/."],
    &["rev-parse", "nosuch/.."],
    &["rev-parse", "nosuch/."],
    &["rev-parse", "sub/f/.."],
    &["rev-parse", "f/x/.."],
    &["rev-parse", "sub/f/x/."],
    &["rev-parse", "nosuch/x/../.."],
    &["rev-parse", "./f..sub/.."],
    &["rev-parse", "HEAD..sub/.."],
    &["rev-parse", "^sub/.."],
    &["rev-parse", "sub/..", "deep/..", "sub/deep/../.."],
    &["rev-parse", ".", "f/..", "sub"],
];

/// Found by seeds 1129000 and 1129001 and replayed in every place: `--verify` of a range that names no revision printed
/// "bad revision '<range>'" where Git needs "a single revision".
#[cfg(unix)]
const PINNED_UNRESOLVED_RANGES: &[&[&str]] = &[
    &["rev-parse", "--verify", "nosuch..HEAD"],
    &["rev-parse", "--verify", "HEAD..nosuch"],
    &["rev-parse", "--verify", "HEAD..nosuch..topic"],
    &["rev-parse", "--verify", "...sub"],
    &["rev-parse", "--verify", "HEAD..nosuch", "--"],
    &["rev-parse", "--verify", "--", "nosuch...HEAD"],
    &["rev-parse", "-q", "--verify", "nosuch..HEAD"],
    &["rev-parse", "--verify", "-q", "sub..", "--"],
    &["rev-parse", "nosuch..HEAD", "--"],
    &["rev-parse", "-q", "nosuch..HEAD", "--"],
];

#[cfg(unix)]
fn dotted_operand(rng: &mut SplitMix64) -> String {
    let mut atom = || ATOMS[rng.below(ATOMS.len())];
    let (a, b, c) = (atom(), atom(), atom());
    match rng.below(13) {
        0..4 => a.to_owned(),
        4..6 => format!("{a}..{b}"),
        6 => format!("{a}...{b}"),
        7 if a != "@" => format!("^{a}"),
        8 => ".".repeat(1 + rng.below(5)),
        9 if !a.is_empty() => format!("{a}{}", ["/", "/.", "/..", "..", "..."][rng.below(5)]),
        10 => format!("{}{a}", ["./", "../", "..", "..."][rng.below(4)]),
        11 => COLON_ATOMS[rng.below(COLON_ATOMS.len())].to_owned(),
        _ => format!("{a}..{b}..{c}"),
    }
}

/// A worktree with a subdirectory, a bare clone inside it, and a directory
/// outside any repository.
#[cfg(unix)]
fn rev_parse_places(case: &mut Case, scratch: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = scratch.join("repo");
    let plain = scratch.join("plain/sub");
    fs::create_dir_all(&plain)?;
    fs::create_dir(&root)?;
    init(case, &root)?;
    for (path, message) in [("f", "one"), ("sub/f", "two"), ("sub/deep/g", "three")] {
        case.write(&root, path, message.as_bytes())?;
        case.git(&root, &["add", path])?;
        case.git(&root, &["commit", "-qm", message])?;
    }
    case.git(&root, &["branch", "topic", "HEAD~1"])?;
    // One name that is a revision and a file.
    case.git(&root, &["branch", "both", "HEAD~2"])?;
    case.write(&root, "both", b"a file\n")?;
    case.git(&root, &["tag", "-am", "annotated", "v1", "HEAD~1"])?;
    case.git(&root, &["clone", "-q", "--bare", ".", "bare.git"])?;
    Ok((root, plain))
}

#[cfg(unix)]
fn rev_parse_case(case: &mut Case, scratch: &Path, rng: &mut SplitMix64) -> Result {
    let (root, plain) = rev_parse_places(case, scratch)?;
    const WORKTREE_PLACES: usize = 4;
    const PLACES: [&str; 6] = ["", "", "sub", "sub/deep", ".git", "bare.git"];
    for _ in 0..40 {
        let outside = rng.chance(8);
        let place = rng.below(PLACES.len());
        let cwd = if outside {
            plain.clone()
        } else {
            root.join(PLACES[place])
        };
        let mut args = vec!["rev-parse".to_owned()];
        let (mut prefixed, mut verify, mut defaulted) = (false, false, false);
        for _ in 0..rng.below(3) {
            let flag = REV_PARSE_FLAGS[rng.below(REV_PARSE_FLAGS.len())];
            prefixed |= flag[0] == "--prefix";
            verify |= flag[0] == "--verify";
            defaulted |= flag[0] == "--default";
            args.extend(flag.iter().map(|part| (*part).to_owned()));
        }
        let operands = 1 + rng.below(3);
        let separator = (rng.chance(25) && !defaulted).then(|| rng.below(operands + 1));
        for operand_at in 0..=operands {
            if separator == Some(operand_at) {
                args.push("--".into());
            }
            if operand_at < operands {
                args.push(loop {
                    let operand = dotted_operand(rng);
                    let in_worktree = !outside && place < WORKTREE_PLACES;
                    // `--prefix sub/` reads a path from `sub`.
                    let depth = match cwd.strip_prefix(&root) {
                        _ if prefixed => 1,
                        Ok(below) => below.components().count(),
                        Err(_) => 0,
                    };
                    let gap = in_worktree
                        && (operand.is_empty() && cwd != root && !prefixed
                            || climbs_out_after_a_name(&operand, depth, prefixed))
                        || parent_suffix_gap(&operand)
                        || verify && operand_at > 0 && operand.contains("..");
                    if !gap {
                        break operand;
                    }
                });
            }
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // What is printed before a failure is part of the answer. Outside a
        // repository only the wording of the one error differs: Git says
        // "not a git repository", rgit "no repository found".
        case.same(&root, &cwd, &args, b"", !outside && !prefixed)?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn seeded_dotted_rev_parse_operands_match_git() -> Result {
    let mut report = String::new();
    for seed in seeds(1_129_000, 3)? {
        for hash in HASHES {
            let mut case = Case::new("seeded_dotted_rev_parse_operands_match_git", seed, hash);
            let mut dir = tempfile::tempdir()?;
            let mut rng = SplitMix64(seed ^ 0x1129_d075_0000_0005);
            rev_parse_case(&mut case, dir.path(), &mut rng)?;
            case.finish(&mut [&mut dir], &mut report);
        }
    }
    assert!(report.is_empty(), "{report}");
    Ok(())
}

/// The operands the seeded search found rgit and Git to disagree on, each
/// fixed since.
#[cfg(unix)]
#[test]
fn pinned_rev_parse_operands_match_git() -> Result {
    let mut report = String::new();
    for hash in HASHES {
        let mut case = Case::new("pinned_rev_parse_operands_match_git", 0, hash);
        let mut dir = tempfile::tempdir()?;
        let (root, _) = rev_parse_places(&mut case, dir.path())?;
        for place in ["", "sub", ".git", "bare.git"] {
            let cwd = root.join(place);
            for args in PINNED_UNRESOLVED_RANGES.iter().chain(PINNED_PREFIXES) {
                case.same(&root, &cwd, args, b"", true)?;
            }
            if !place.ends_with(".git") {
                for args in PINNED_DOTS_AFTER_NAMES {
                    case.same(&root, &cwd, args, b"", true)?;
                }
            }
            if place != "sub" {
                for args in PINNED_EMPTY_OPERANDS {
                    case.same(&root, &cwd, args, b"", true)?;
                }
            }
        }
        case.finish(&mut [&mut dir], &mut report);
    }
    assert!(report.is_empty(), "{report}");
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1128: diff --diff-algorithm=histogram
// ---------------------------------------------------------------------

fn joined(lines: &[String], ending: &str, last: bool) -> Vec<u8> {
    let mut text = lines.join(ending);
    if last && !lines.is_empty() {
        text.push_str(ending);
    }
    text.into_bytes()
}

fn mutate(rng: &mut SplitMix64, lines: &mut Vec<String>, edits: usize, fresh: &mut usize) {
    for _ in 0..edits {
        let at = rng.below(lines.len() + 1);
        match rng.below(4) {
            0 if at < lines.len() => drop(lines.remove(at)),
            1 => {
                *fresh += 1;
                lines.insert(at, format!("fresh {fresh}"));
            }
            2 if !lines.is_empty() => {
                let from = rng.below(lines.len());
                let take = (1 + rng.below(9)).min(lines.len() - from);
                let block: Vec<String> = lines.drain(from..from + take).collect();
                let to = rng.below(lines.len() + 1);
                lines.splice(to..to, block);
            }
            3 if !lines.is_empty() => {
                let line = lines[rng.below(lines.len())].clone();
                lines.insert(at, line);
            }
            _ => {}
        }
    }
}

/// Two versions of a file in one of the shapes that decide a histogram
/// diff: few distinct lines, rare lines between copies of a common one,
/// moved blocks of unique lines, lines that all occur more often than the
/// algorithm counts, nested anchors, long files, and blank or indented
/// lines.
fn histogram_pair(rng: &mut SplitMix64, fresh: &mut usize) -> (Vec<u8>, Vec<u8>) {
    let word = |name: usize| format!("L{name}");
    let (old, new): (Vec<String>, Vec<String>) = match rng.below(7) {
        0 => {
            let alphabet = [2, 3, 5, 9, 30][rng.below(5)];
            let old: Vec<String> = (0..10 + rng.below(400))
                .map(|_| word(rng.below(alphabet)))
                .collect();
            let mut new = old.clone();
            let edits = 1 + rng.below(old.len() / 6 + 1);
            mutate(rng, &mut new, edits, fresh);
            (old, new)
        }
        1 => {
            let rare = 5 + rng.below(300);
            let old: Vec<String> = (1..=rare)
                .flat_map(|line| [word(0), word(line)])
                .chain([word(rare + 1), word(0)])
                .collect();
            let mut new: Vec<String> = std::iter::repeat_n(word(0), rare + 3)
                .chain([rare + 2, rare, rare + 3, 0, 0, rare + 4, rare + 1].map(word))
                .collect();
            if rng.chance(50) {
                let edits = 1 + rng.below(4);
                mutate(rng, &mut new, edits, fresh);
            }
            (old, new)
        }
        2 => {
            let old: Vec<String> = (0..100 + rng.below(700))
                .map(|line| format!("unique {line}"))
                .collect();
            let mut new = old.clone();
            let edits = 2 + rng.below(12);
            mutate(rng, &mut new, edits, fresh);
            (old, new)
        }
        3 => {
            let alphabet = 2 + rng.below(3);
            let old: Vec<String> = (0..300 + rng.below(900))
                .map(|_| word(rng.below(alphabet)))
                .collect();
            let mut new = old.clone();
            let edits = 1 + rng.below(20);
            mutate(rng, &mut new, edits, fresh);
            (old, new)
        }
        4 => {
            let (mut old, mut new) = (Vec::new(), Vec::new());
            for level in 0..20 + rng.below(150) {
                old.extend([
                    format!("anchor {level}"),
                    format!("old only {level}"),
                    "common".to_owned(),
                    "common".to_owned(),
                ]);
                new.extend([
                    "common".to_owned(),
                    format!("anchor {level}"),
                    "common".to_owned(),
                    format!("new only {level}"),
                ]);
            }
            (old, new)
        }
        5 => {
            let alphabet = [3, 8, 50][rng.below(3)];
            let old: Vec<String> = (0..2500 + rng.below(2500))
                .map(|_| word(rng.below(alphabet)))
                .collect();
            let mut new = old.clone();
            let edits = 5 + rng.below(60);
            mutate(rng, &mut new, edits, fresh);
            (old, new)
        }
        _ => {
            let old: Vec<String> = (0..rng.below(40))
                .map(|line| match rng.below(4) {
                    0 => String::new(),
                    1 => format!("  indented {}", line % 5),
                    2 => format!("tab\tseparated {}", line % 3),
                    _ => format!("plain {}", line % 7),
                })
                .collect();
            let mut new = old.clone();
            for line in &mut new {
                match rng.below(8) {
                    0 => line.push(' '),
                    1 => line.insert(0, '\t'),
                    2 => *line = line.replace(' ', "  "),
                    _ => {}
                }
            }
            let edits = rng.below(6);
            mutate(rng, &mut new, edits, fresh);
            (old, new)
        }
    };
    let ending = if rng.chance(8) { "\r\n" } else { "\n" };
    (
        joined(&old, ending, !rng.chance(8)),
        joined(&new, ending, !rng.chance(8)),
    )
}

const HISTOGRAM_QUERIES: &[&[&str]] = &[
    &["diff", "--diff-algorithm=histogram", "HEAD~", "HEAD"],
    &["diff", "--histogram", "-U0", "HEAD~", "HEAD"],
    &[
        "diff",
        "--histogram",
        "-U7",
        "--stat",
        "-p",
        "HEAD~",
        "HEAD",
    ],
    &["diff", "--histogram", "-R", "HEAD~", "HEAD"],
    &["diff", "--histogram", "--numstat", "HEAD~", "HEAD"],
    &["diff", "--histogram", "--stat", "HEAD~", "HEAD"],
    &["diff", "--histogram", "--shortstat", "HEAD~", "HEAD"],
    &["diff", "--histogram", "-w", "HEAD~", "HEAD"],
    &["diff", "--histogram", "-b", "HEAD~", "HEAD"],
    &[
        "diff",
        "--histogram",
        "--ignore-blank-lines",
        "HEAD~",
        "HEAD",
    ],
    &[
        "diff",
        "--histogram",
        "--no-indent-heuristic",
        "HEAD~",
        "HEAD",
    ],
    &[
        "diff",
        "--histogram",
        "-U1",
        "--inter-hunk-context=3",
        "HEAD~",
        "HEAD",
    ],
    &["-c", "diff.algorithm=histogram", "diff", "HEAD~", "HEAD"],
    &[
        "-c",
        "diff.algorithm=histogram",
        "diff",
        "--numstat",
        "HEAD~",
        "HEAD",
    ],
    &[
        "-c",
        "diff.algorithm=myers",
        "diff",
        "--diff-algorithm=histogram",
        "HEAD~",
        "HEAD",
    ],
];

fn histogram_case(case: &mut Case, root: &Path, rng: &mut SplitMix64) -> Result {
    init(case, root)?;
    let mut fresh = 0;
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = (0..6).map(|_| histogram_pair(rng, &mut fresh)).collect();
    for (number, (old, _)) in pairs.iter().enumerate() {
        case.write(root, &format!("f{number}"), old)?;
    }
    case.git(root, &["add", "."])?;
    case.git(root, &["commit", "-qm", "old"])?;
    for (number, (_, new)) in pairs.iter().enumerate() {
        case.write(root, &format!("f{number}"), new)?;
    }
    case.git(root, &["commit", "-qam", "new"])?;
    let mut localized = false;
    let mut queries = vec![HISTOGRAM_QUERIES[0]];
    for _ in 0..4 {
        queries.push(HISTOGRAM_QUERIES[rng.below(HISTOGRAM_QUERIES.len())]);
    }
    for query in queries {
        if !case.same(root, root, query, b"", false)? && !localized {
            // Name the files whose patch differs.
            localized = true;
            for number in 0..pairs.len() {
                let file = format!("f{number}");
                let args = ["diff", "--histogram", "HEAD~", "HEAD", "--", &file];
                case.same(root, root, &args, b"", false)?;
            }
        }
    }
    // The worktree route reads the new side from disk.
    case.git(root, &["reset", "-q", "--soft", "HEAD~"])?;
    case.git(root, &["reset", "-q"])?;
    case.same(root, root, &["diff", "--histogram"], b"", false)?;
    case.same(
        root,
        root,
        &["diff", "--no-index", "--histogram", "f0", "f1"],
        b"",
        false,
    )?;
    Ok(())
}

#[test]
fn seeded_histogram_diffs_match_git() -> Result {
    let mut report = String::new();
    for seed in seeds(1_128_000, 3)? {
        for hash in HASHES {
            let mut case = Case::new("seeded_histogram_diffs_match_git", seed, hash);
            let mut dir = tempfile::tempdir()?;
            let mut rng = SplitMix64(seed ^ 0x1128_4157_0000_0006);
            histogram_case(&mut case, dir.path(), &mut rng)?;
            case.finish(&mut [&mut dir], &mut report);
        }
    }
    assert!(report.is_empty(), "{report}");
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1125: stash push --include-untracked
// ---------------------------------------------------------------------

fn set_executable(path: &Path, executable: bool) -> Result {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, executable);
    Ok(())
}

/// Wait until the clock has left the second in which `path` last changed.
/// A file's times come from a coarser clock that runs a few milliseconds
/// behind, so the wait ends well inside the next second.
fn leave_the_second_of_its_change(path: &Path) -> Result {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let next = Duration::from_secs(u64::try_from(fs::metadata(path)?.ctime())? + 1)
            + Duration::from_millis(100);
        while SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)? < next {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn backdate(path: &Path, age: Duration) -> Result {
    let file = fs::File::options().write(true).open(path)?;
    file.set_modified(SystemTime::now() - age)?;
    Ok(())
}

/// A committed tree and a worktree with staged, unstaged, untracked,
/// ignored, deleted, renamed and mode-changed files. With `settled` every
/// committed file is older than the index, so that only its stat data says
/// whether it changed. The same seed builds the same worktree twice.
fn dirty_worktree(case: &mut Case, root: &Path, seed: u64) -> Result {
    let mut rng = SplitMix64(seed);
    let rng = &mut rng;
    init(case, root)?;
    // `core.trustctime=false` stays unset. Known gap: with it Git overlooks
    // an edit that keeps a file's size and modification time, and rgit
    // still saves that edit.
    case.write(root, ".gitignore", b"*.ign\nigdir/\n")?;
    let mut tracked = Vec::new();
    for number in 0..6 + rng.below(20) {
        let path = if number % 5 == 0 {
            format!("top{number:02}")
        } else {
            format!("d{}/f{number:02}", number % 4)
        };
        case.write(
            root,
            &path,
            format!("file {number}\nsecond line\n").as_bytes(),
        )?;
        if cfg!(unix) && rng.chance(12) {
            set_executable(&root.join(&path), true)?;
            case.note(format!("chmod +x {path}"));
        }
        tracked.push(path);
    }
    case.git(root, &["add", "-A", "."])?;
    case.git(root, &["commit", "-qm", "base subject"])?;
    let settled = rng.chance(50);
    if settled {
        for path in &tracked {
            backdate(&root.join(path), Duration::from_secs(3600))?;
        }
        backdate(&root.join(".gitignore"), Duration::from_secs(3600))?;
        case.note("set the mtime of every file to an hour ago");
        case.git(
            root,
            &["update-index", "-q", "--refresh", "--force-write-index"],
        )?;
    }
    let edits = if rng.chance(10) { 0 } else { 1 + rng.below(8) };
    for step in 0..edits {
        let Some(path) = tracked.get(rng.below(tracked.len())).cloned() else {
            break;
        };
        let full = root.join(&path);
        let longer = format!("changed in step {step}\nand longer than before\n");
        match rng.below(15) {
            0 | 1 => case.write(root, &path, longer.as_bytes())?,
            2 => {
                // The same length, and sometimes the same mtime. Only the
                // change time then tells, and C Git reads it in whole
                // seconds, so the edit waits for the next one.
                let hidden = cfg!(unix) && settled && rng.chance(60);
                if hidden {
                    leave_the_second_of_its_change(&full)?;
                }
                let mut data = fs::read(&full)?;
                let modified = fs::metadata(&full)?.modified()?;
                data[0] = data[0].to_ascii_uppercase();
                data[1] ^= 1;
                case.write(root, &path, &data)?;
                if hidden {
                    fs::File::options()
                        .write(true)
                        .open(&full)?
                        .set_modified(modified)?;
                    case.note(format!("restore the mtime of {path}"));
                }
            }
            3 => {
                case.write(root, &path, longer.as_bytes())?;
                case.git(root, &["add", &path])?;
            }
            4 => {
                case.write(root, &path, longer.as_bytes())?;
                case.git(root, &["add", &path])?;
                case.write(root, &path, b"and changed again\n")?;
            }
            5 => {
                fs::remove_file(&full)?;
                case.note(format!("rm {path}"));
                tracked.retain(|other| *other != path);
            }
            6 => {
                case.git(root, &["rm", "-qf", &path])?;
                tracked.retain(|other| *other != path);
            }
            7 if cfg!(unix) => {
                set_executable(&full, !executable(&full)?)?;
                case.note(format!("toggle the executable bit of {path}"));
            }
            8 | 9 => {
                let new = [format!("new{step}.txt"), format!("newdir{step}/deep/file")]
                    [rng.below(2)]
                .clone();
                case.write(root, &new, format!("untracked {step}\n").as_bytes())?;
            }
            10 => {
                let new = format!("d0/added{step}");
                case.write(root, &new, format!("added {step}\n").as_bytes())?;
                case.git(root, &["add", &new])?;
                tracked.push(new);
            }
            11 => {
                let new =
                    [format!("junk{step}.ign"), format!("igdir/x{step}")][rng.below(2)].clone();
                case.write(root, &new, b"ignored\n")?;
            }
            12 => {
                let moved = format!("{path}.moved");
                case.git(root, &["mv", &path, &moved])?;
                tracked.retain(|other| *other != path);
                tracked.push(moved);
            }
            // No untracked directory is left without a file. Known gap that
            // predates PWR-1125: `stash -u` of Git removes such a directory
            // and rgit leaves it in place.
            _ => {}
        }
    }
    Ok(())
}

/// Everything a save or a restore decides, read through C Git.
fn stash_state(root: &Path) -> Result<String> {
    let mut state = String::new();
    for args in [
        &["rev-parse", "-q", "--verify", "refs/stash"][..],
        &["rev-parse", "-q", "--verify", "refs/stash^{tree}"],
        &["rev-parse", "-q", "--verify", "refs/stash^1"],
        &["rev-parse", "-q", "--verify", "refs/stash^2"],
        &["rev-parse", "-q", "--verify", "refs/stash^2^{tree}"],
        &["rev-parse", "-q", "--verify", "refs/stash^3"],
        &["rev-parse", "-q", "--verify", "refs/stash^3^{tree}"],
        &["cat-file", "-p", "refs/stash"],
        &["cat-file", "-p", "refs/stash^2"],
        &["cat-file", "-p", "refs/stash^3"],
        &["ls-tree", "-r", "refs/stash"],
        &["ls-tree", "-r", "refs/stash^2"],
        &["ls-tree", "-r", "refs/stash^3"],
        &["stash", "list"],
        &["ls-files", "-s"],
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
        ],
    ] {
        let output = tool(Tool::Git, root, root).args(args).output()?;
        writeln!(
            state,
            "$ {} -> {:?}\n{}",
            shell("git", args),
            output.status.code(),
            String::from_utf8_lossy(&output.stdout)
        )?;
    }
    Ok(state)
}

fn states_agree(case: &mut Case, what: &str, theirs: &Path, ours: &Path) -> Result {
    let (expected, actual) = (stash_state(theirs)?, stash_state(ours)?);
    if expected != actual {
        let at = expected
            .lines()
            .zip(actual.lines())
            .take_while(|(left, right)| left == right)
            .count();
        let command = expected
            .lines()
            .take(at + 1)
            .filter(|line| line.starts_with("$ "))
            .last()
            .unwrap_or_default();
        case.fail(format!(
            "after {what}: {command} differs at line {at}: git {:?} | rgit {:?}",
            expected.lines().nth(at),
            actual.lines().nth(at)
        ));
    }
    if let Some(difference) = snapshot_difference(&snapshot(theirs)?, &snapshot(ours)?) {
        case.fail(format!("after {what}: the worktrees differ{difference}"));
    }
    Ok(())
}

fn stash_case(case: &mut Case, theirs: &Path, ours: &Path, rng: &mut SplitMix64) -> Result {
    let world = rng.below(usize::MAX) as u64;
    dirty_worktree(case, theirs, world)?;
    case.muted = true;
    dirty_worktree(case, ours, world)?;
    case.muted = false;
    let mut args = match rng.below(3) {
        0 => vec!["stash", "push", "-u"],
        1 => vec!["stash", "push", "--include-untracked"],
        _ => vec!["stash", "-u"],
    };
    if rng.chance(60) {
        args.extend(["-m", "a message"]);
    }
    let what = shell("<tool>", &args);
    let expected = pipe(tool(Tool::Git, theirs, theirs).args(&args), b"")?;
    let actual = pipe(tool(Tool::Rgit, ours, ours).args(&args), b"")?;
    case.compare(&what, &expected, &actual, false);
    states_agree(case, &what, theirs, ours)?;
    let saved = |root: &Path| -> Result<bool> {
        Ok(tool(Tool::Git, root, root)
            .args(["rev-parse", "-q", "--verify", "refs/stash"])
            .output()?
            .status
            .success())
    };
    if !saved(theirs)? || !saved(ours)? {
        return Ok(());
    }
    // Each tool restores what the other saved.
    let restore: &[&str] = match rng.below(4) {
        0 => &["stash", "pop"],
        1 => &["stash", "apply"],
        2 => &["stash", "pop", "--index"],
        _ => &["stash", "apply", "--index"],
    };
    let what = format!(
        "{what}, then {} by the other tool",
        shell("<tool>", restore)
    );
    case.note(shell("<other tool>", restore));
    let expected = pipe(tool(Tool::Git, ours, ours).args(restore), b"")?;
    let actual = pipe(tool(Tool::Rgit, theirs, theirs).args(restore), b"")?;
    // Known gap that predates PWR-1125: Git ends a restore with the report
    // of `git status`, which rgit does not print. The exit codes and
    // everything the restore left behind are compared.
    if expected.status.code() != actual.status.code() {
        case.fail(format!(
            "{what}\n      git:  exit {:?}, stderr {:?}\n      rgit: exit {:?}, stderr {:?}",
            expected.status.code(),
            lossy(&expected.stderr),
            actual.status.code(),
            lossy(&actual.stderr),
        ));
    }
    // The repositories changed roles: Git ran in rgit's.
    states_agree(case, &what, ours, theirs)?;
    for root in [theirs, ours] {
        let checked = tool(Tool::Git, root, root)
            .args(["fsck", "--strict", "--no-dangling"])
            .output()?;
        if !checked.status.success() {
            case.fail(format!("after {what}: fsck: {}", lossy(&checked.stderr)));
        }
    }
    Ok(())
}

#[test]
fn seeded_untracked_stashes_write_gits_commits_and_round_trip() -> Result {
    let mut report = String::new();
    for seed in seeds(1_125_000, 4)? {
        for hash in HASHES {
            let mut case = Case::new(
                "seeded_untracked_stashes_write_gits_commits_and_round_trip",
                seed,
                hash,
            );
            let (mut theirs, mut ours) = (tempfile::tempdir()?, tempfile::tempdir()?);
            let mut rng = SplitMix64(seed ^ 0x1125_57a5_0000_0007);
            stash_case(&mut case, theirs.path(), ours.path(), &mut rng)?;
            case.finish(&mut [&mut theirs, &mut ours], &mut report);
        }
    }
    assert!(report.is_empty(), "{report}");
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1130: apply --cached under GIT_INDEX_FILE
// ---------------------------------------------------------------------

type Files = BTreeMap<String, (bool, Vec<u8>)>;

fn prose(rng: &mut SplitMix64, lines: usize) -> Vec<u8> {
    (0..lines)
        .map(|line| match rng.below(5) {
            0 => "a repeated line\n".to_owned(),
            _ => format!("line {line} word{}\n", rng.below(9)),
        })
        .collect::<String>()
        .into_bytes()
}

fn commit_files(case: &mut Case, root: &Path, files: &Files, message: &str) -> Result {
    for (path, (_, data)) in files {
        case.write(root, path, data)?;
    }
    case.git(root, &["add", "-A", "."])?;
    for (path, (executable, _)) in files {
        let mode = if *executable {
            "--chmod=+x"
        } else {
            "--chmod=-x"
        };
        case.git(root, &["update-index", mode, path])?;
    }
    // The edits of a commit can cancel each other.
    case.git(root, &["commit", "-q", "--allow-empty", "-m", message])?;
    Ok(())
}

/// Stage `files` in the index at `index` and return its tree.
fn stage(case: &mut Case, root: &Path, index: &Path, files: &Files) -> Result<String> {
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    if index.exists() {
        fs::remove_file(index)?;
    }
    for (path, (executable, data)) in files {
        let blob = case.git_with(root, &["hash-object", "-w", "--stdin"], &[], data)?;
        let blob = String::from_utf8(blob.stdout)?;
        let mode = if *executable { "100755" } else { "100644" };
        let entry = format!("{mode},{},{path}", blob.trim());
        case.git_with(
            root,
            &["update-index", "--add", "--cacheinfo", &entry],
            &env,
            b"",
        )?;
    }
    if files.is_empty() {
        case.git_with(root, &["read-tree", "--empty"], &env, b"")?;
    }
    let tree = case.git_with(root, &["write-tree"], &env, b"")?;
    Ok(String::from_utf8(tree.stdout)?.trim().to_owned())
}

/// One random edit. Known gap that predates PWR-1130, the same on the
/// repository's own index: where the mode of an index entry is not the one
/// a patch expects, Git warns and applies the patch, and rgit refuses with
/// "local changes or an obstruction". So only an edit made `with_modes`,
/// which a patch carries, changes the mode of a file, and it changes the
/// content with it: an index that holds another mode then holds other
/// content as well, which both tools refuse.
fn edit_files(rng: &mut SplitMix64, files: &mut Files, step: usize, with_modes: bool) {
    let names: Vec<String> = files.keys().cloned().collect();
    let Some(name) = names.get(rng.below(names.len().max(1))).cloned() else {
        files.insert(format!("added{step}"), (false, prose(rng, 6)));
        return;
    };
    let (executable, data) = files[&name].clone();
    let text = !data.contains(&0);
    match rng.below(12) {
        0..5 if text => {
            let mut lines: Vec<&[u8]> = data.split_inclusive(|&byte| byte == b'\n').collect();
            let at = rng.below(lines.len().max(1));
            match rng.below(3) {
                0 if at < lines.len() => drop(lines.remove(at)),
                1 if at < lines.len() => lines[at] = b"a replaced line\n".as_slice(),
                _ => lines.insert(at.min(lines.len()), b"an inserted line\n".as_slice()),
            }
            let mut data = lines.concat();
            if rng.chance(8) && data.last() == Some(&b'\n') {
                data.pop();
            }
            files.insert(name, (executable, data));
        }
        0..5 => {
            // A binary file: only a full-index binary patch carries it.
            files.insert(name, (executable, b"\0other\nbinary\xfe\n".repeat(3)));
        }
        5 | 6 => {
            let new = [
                format!("added{step}"),
                format!("sub/added{step}"),
                format!("newdir{step}/x"),
            ][rng.below(3)]
            .clone();
            let lines = 4 + rng.below(8);
            files.insert(new, (rng.chance(15), prose(rng, lines)));
        }
        7 | 8 if names.len() > 1 => {
            files.remove(&name);
        }
        9 | 10 => {
            // A rename, sometimes with an edit.
            files.remove(&name);
            let mut data = data;
            if rng.chance(40) && text {
                data.extend_from_slice(b"appended after the rename\n");
            }
            let new = [format!("moved{step}"), format!("sub/renamed{step}")][rng.below(2)].clone();
            files.insert(new, (executable, data));
        }
        11 if with_modes => {
            let mut data = data;
            data.extend_from_slice(if text {
                b"and the mode changed\n".as_slice()
            } else {
                b"\0mode\n".as_slice()
            });
            files.insert(name, (!executable, data));
        }
        _ => {}
    }
}

struct Applied {
    index: PathBuf,
    listing: String,
}

/// Run `apply` under an alternate index and report what it left there.
fn apply_under(
    which: Tool,
    root: &Path,
    cwd: &Path,
    value: &OsStr,
    index: &Path,
    args: &[&str],
) -> Result<(Output, Applied)> {
    let output = pipe(
        tool(which, root, cwd)
            .env("GIT_INDEX_FILE", value)
            .args(args),
        b"",
    )?;
    let listing = if index.exists() {
        let listed = tool(Tool::Git, root, root)
            .env("GIT_INDEX_FILE", index)
            .args(["ls-files", "-s"])
            .output()?;
        format!(
            "{:?}\n{}{}",
            listed.status.code(),
            String::from_utf8_lossy(&listed.stdout),
            String::from_utf8_lossy(&listed.stderr)
        )
    } else {
        "<no file>".to_owned()
    };
    Ok((
        output,
        Applied {
            index: index.to_owned(),
            listing,
        },
    ))
}

struct ApplyWorld {
    /// The repository's two commits.
    commits: [Files; 2],
    own_index: Vec<u8>,
    worktree: BTreeMap<String, Node>,
}

fn apply_world(case: &mut Case, root: &Path, rng: &mut SplitMix64) -> Result<ApplyWorld> {
    init(case, root)?;
    let mut files = Files::new();
    for path in ["top", "sub/f", "sub/g", "other/h"] {
        let lines = 8 + rng.below(30);
        files.insert(path.to_owned(), (false, prose(rng, lines)));
    }
    files.insert("exe".into(), (true, b"#!/bin/sh\nexit 0\n".to_vec()));
    files.insert("bin".into(), (false, b"\0binary\xff\n".repeat(4)));
    commit_files(case, root, &files, "first")?;
    let first = files.clone();
    for step in 0..2 + rng.below(3) {
        edit_files(rng, &mut files, 100 + step, false);
    }
    for path in first.keys() {
        if !files.contains_key(path) {
            fs::remove_file(root.join(path))?;
            case.note(format!("rm {path}"));
        }
    }
    commit_files(case, root, &files, "second")?;
    Ok(ApplyWorld {
        commits: [first, files],
        own_index: fs::read(root.join(".git/index"))?,
        worktree: snapshot(root)?,
    })
}

/// A patch between a staged tree and a random edit of it, and the bytes of
/// an index that holds the tree, another tree, the patched tree or a
/// further edit. `None` stands for no index file at all.
struct Plan {
    patch: PathBuf,
    initial: Option<Vec<u8>>,
}

fn apply_plan(
    case: &mut Case,
    root: &Path,
    outside: &Path,
    world: &ApplyWorld,
    rng: &mut SplitMix64,
    number: usize,
    top: bool,
) -> Result<Plan> {
    let scratch = outside.join("scratch-index");
    let base = world.commits[rng.below(2)].clone();
    let old = stage(case, root, &scratch, &base)?;
    let mut target = base.clone();
    for step in 0..1 + rng.below(4) {
        edit_files(rng, &mut target, 10 * number + step, true);
    }
    let new = stage(case, root, &scratch, &target)?;
    let patched = fs::read(&scratch)?;
    let mut diff = vec!["diff", "--binary"];
    // `diff.renames` is on unless a command says otherwise.
    diff.push(if rng.chance(50) && top {
        "-M"
    } else {
        "--no-renames"
    });
    if rng.chance(30) {
        diff.push("--full-index");
    }
    if rng.chance(20) {
        diff.push(["-U1", "-U5", "--src-prefix=old/", "--dst-prefix=new/"][rng.below(4)]);
    }
    diff.extend([old.as_str(), new.as_str()]);
    let mut text = case.git(root, &diff)?.stdout;
    if rng.chance(15) {
        // A context line that no index holds.
        let mut lines: Vec<Vec<u8>> = text
            .split_inclusive(|&byte| byte == b'\n')
            .map(<[u8]>::to_vec)
            .collect();
        if let Some(line) = lines
            .iter_mut()
            .find(|line| line.starts_with(b" ") && line.len() > 2)
        {
            line.insert(1, b'~');
            case.note("damage the first context line of the patch");
        }
        text = lines.concat();
    }
    let patch = outside.join(format!("patch-{number}"));
    fs::write(&patch, &text)?;
    case.note(format!(
        "write {} from the previous command ({} bytes)",
        patch.display(),
        text.len()
    ));
    let initial = match rng.below(20) {
        0..11 => {
            stage(case, root, &scratch, &base)?;
            Some(fs::read(&scratch)?)
        }
        11..14 => {
            let other = world.commits[rng.below(2)].clone();
            stage(case, root, &scratch, &other)?;
            Some(fs::read(&scratch)?)
        }
        14..17 => {
            let mut further = base;
            edit_files(rng, &mut further, 10 * number + 7, false);
            stage(case, root, &scratch, &further)?;
            Some(fs::read(&scratch)?)
        }
        17 | 18 if top => {
            case.note("the index file does not exist");
            None
        }
        17 | 18 => {
            stage(case, root, &scratch, &base)?;
            Some(fs::read(&scratch)?)
        }
        _ => {
            case.note("the index holds the patched tree");
            Some(patched)
        }
    };
    Ok(Plan { patch, initial })
}

/// The file an alternate index lives in and the value that names it.
fn index_place(
    which: Tool,
    root: &Path,
    outside: &Path,
    form: usize,
    number: usize,
) -> (PathBuf, std::ffi::OsString) {
    let name = match which {
        Tool::Git => format!("alt-git-{number}"),
        Tool::Rgit => format!("alt-rgit-{number}"),
    };
    match form {
        0 => {
            let path = outside.join(name);
            (path.clone(), path.into_os_string())
        }
        1 => (root.join(".git").join(&name), format!(".git/{name}").into()),
        // Relative to the top of the worktree, in a subdirectory too.
        _ => (root.join(&name), name.into()),
    }
}

fn apply_case(case: &mut Case, root: &Path, outside: &Path, rng: &mut SplitMix64) -> Result {
    let world = apply_world(case, root, rng)?;
    for number in 0..5 {
        let cwd = if rng.chance(25) {
            root.join("sub")
        } else {
            root.to_owned()
        };
        // Known gaps that predate PWR-1130, the same on the repository's own
        // index. From a subdirectory Git leaves out every path outside it,
        // and a rename across that border with it. rgit refuses such a
        // rename ("patch destination leaves the current directory") or
        // applies one half. And where nothing is left to apply, Git writes
        // a missing index as an empty file and rgit leaves it absent. A
        // patch applied from `sub` therefore spells a rename as a deletion
        // and an addition, and its index exists.
        let plan = apply_plan(case, root, outside, &world, rng, number, cwd == root)?;
        let patch = plan.patch.to_str().ok_or("path")?.to_owned();
        let form = rng.below(3);
        let mut commands = Vec::new();
        for _ in 0..1 + rng.below(2) {
            let mut args = vec!["apply", "--cached"];
            if rng.chance(15) {
                args.push("--check");
            }
            if rng.chance(20) {
                args.push("-R");
            }
            if rng.chance(10) {
                args.push("--whitespace=nowarn");
            }
            args.push(&patch);
            commands.push(args);
        }
        let mut results = Vec::new();
        for which in [Tool::Git, Tool::Rgit] {
            let (index, value) = index_place(which, root, outside, form, number);
            match &plan.initial {
                Some(bytes) => fs::write(&index, bytes)?,
                None => drop(fs::remove_file(&index)),
            }
            let mut runs = Vec::new();
            for args in &commands {
                runs.push(apply_under(which, root, &cwd, &value, &index, args)?);
                let what = format!(
                    "GIT_INDEX_FILE={} {}",
                    value.to_string_lossy(),
                    shell(if which == Tool::Git { "git" } else { "rgit" }, args)
                );
                if fs::read(root.join(".git/index"))? != world.own_index {
                    case.fail(format!("{what} changed the repository's own index"));
                }
                let mut lock = index.clone().into_os_string();
                lock.push(".lock");
                if Path::new(&lock).exists() {
                    case.fail(format!("{what} left its lock"));
                }
            }
            fs::remove_file(&index).or_else(|error| match error.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(error),
            })?;
            results.push(runs);
        }
        let place = if cwd == root { "" } else { "cd sub && " };
        for ((args, expected), actual) in commands.iter().zip(&results[0]).zip(&results[1]) {
            let what = format!(
                "{place}GIT_INDEX_FILE=<form {form}> {}",
                shell("<tool>", args)
            );
            // Known gap that predates PWR-1130, the same on the repository's
            // own index: where a patch does not fit the index Git reports
            // "error: ... does not exist in index" or "patch does not apply"
            // and exits 1. rgit reports "fatal: local changes or an
            // obstruction at <path>" and exits 128. A failure is compared by
            // its class and by what it left in the index.
            case.same_outcome(&what, &expected.0, &actual.0);
            if expected.1.listing != actual.1.listing {
                let at = expected
                    .1
                    .listing
                    .lines()
                    .zip(actual.1.listing.lines())
                    .take_while(|(left, right)| left == right)
                    .count();
                case.fail(format!(
                    "{what}: the named indexes differ at row {at} ({} and {}): git {:?} | rgit {:?}",
                    expected.1.index.display(),
                    actual.1.index.display(),
                    expected.1.listing.lines().nth(at),
                    actual.1.listing.lines().nth(at)
                ));
            }
        }
        if let Some(difference) = snapshot_difference(&world.worktree, &snapshot(root)?) {
            case.fail(format!(
                "patch {number}: the worktree changed (git is the first run){difference}"
            ));
        }
    }
    let checked = tool(Tool::Git, root, root)
        .args(["fsck", "--strict", "--no-dangling"])
        .output()?;
    if !checked.status.success() {
        case.fail(format!("fsck: {}", lossy(&checked.stderr)));
    }
    Ok(())
}

#[test]
fn seeded_cached_applies_patch_the_named_index_like_git() -> Result {
    let mut report = String::new();
    for seed in seeds(1_130_000, 3)? {
        for hash in HASHES {
            let mut case = Case::new(
                "seeded_cached_applies_patch_the_named_index_like_git",
                seed,
                hash,
            );
            let (mut dir, mut outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
            let mut rng = SplitMix64(seed ^ 0x1130_a991_0000_0008);
            apply_case(&mut case, dir.path(), outside.path(), &mut rng)?;
            case.finish(&mut [&mut dir, &mut outside], &mut report);
        }
    }
    assert!(report.is_empty(), "{report}");
    Ok(())
}

/// A documented difference: C Git also applies these modes to an alternate
/// index. rgit refuses them before its first write, whatever the patch.
#[test]
fn seeded_apply_modes_beyond_cached_refuse_an_alternate_index() -> Result {
    const MODES: &[&[&str]] = &[
        &["--index"],
        &["--3way"],
        &["--cached", "--3way"],
        &["-N"],
        &["--intent-to-add"],
        &["--cached", "--reject"],
        &["--index", "--reject"],
        &["--index", "--check"],
    ];
    let mut report = String::new();
    for seed in seeds(1_130_500, 2)? {
        for hash in HASHES {
            let mut case = Case::new(
                "seeded_apply_modes_beyond_cached_refuse_an_alternate_index",
                seed,
                hash,
            );
            let (mut dir, mut outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
            let (root, outside_path) = (dir.path().to_owned(), outside.path().to_owned());
            let mut rng = SplitMix64(seed ^ 0x1130_4ef5_0000_0009);
            let world = apply_world(&mut case, &root, &mut rng)?;
            let objects = |root: &Path| -> Result<Vec<u8>> {
                Ok(tool(Tool::Git, root, root)
                    .args(["count-objects", "-v"])
                    .output()?
                    .stdout)
            };
            for number in 0..4 {
                let plan = apply_plan(
                    &mut case,
                    &root,
                    &outside_path,
                    &world,
                    &mut rng,
                    number,
                    true,
                )?;
                // No patch to read is another error.
                let (Some(initial), true) = (plan.initial, fs::metadata(&plan.patch)?.len() > 0)
                else {
                    continue;
                };
                let form = rng.below(3);
                let (index, value) = index_place(Tool::Rgit, &root, &outside_path, form, number);
                fs::write(&index, &initial)?;
                let before = objects(&root)?;
                let mode = MODES[rng.below(MODES.len())];
                let patch = plan.patch.to_str().ok_or("path")?;
                let args = [&["apply"], mode, &[patch]].concat();
                let output = pipe(
                    tool(Tool::Rgit, &root, &root)
                        .env("GIT_INDEX_FILE", &value)
                        .args(&args),
                    b"",
                )?;
                let what = format!(
                    "GIT_INDEX_FILE={} {}",
                    value.to_string_lossy(),
                    shell("rgit", &args)
                );
                let refused = output.status.code() == Some(128)
                    && String::from_utf8_lossy(&output.stderr)
                        .contains("unsupported capability: GIT_INDEX_FILE with apply");
                if !refused {
                    case.fail(format!(
                        "{what}: exit {:?}: {}",
                        output.status.code(),
                        lossy(&output.stderr)
                    ));
                }
                if fs::read(&index)? != initial {
                    case.fail(format!("{what} wrote the named index"));
                }
                if fs::read(root.join(".git/index"))? != world.own_index {
                    case.fail(format!("{what} wrote the repository's own index"));
                }
                if objects(&root)? != before {
                    case.fail(format!("{what} stored an object"));
                }
                fs::remove_file(&index)?;
                if let Some(difference) = snapshot_difference(&world.worktree, &snapshot(&root)?) {
                    case.fail(format!("{what} changed the worktree{difference}"));
                }
            }
            case.finish(&mut [&mut dir, &mut outside], &mut report);
        }
    }
    assert!(report.is_empty(), "{report}");
    Ok(())
}
