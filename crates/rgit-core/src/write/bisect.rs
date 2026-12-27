//! Bisect sessions and an idempotent checkout/publication journal.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::{self, Write},
};

use rgit_kernel::{
    oid::{HashKind, ObjectKind, Oid},
    reftable::log_key,
};

use crate::{
    Error, GraphLimits, ObjectId, Repository,
    fsx::{Anchor, Kind},
    graph::commit_parents,
    inspection::store_corrupt,
    reftable::{self, Entry, Record, RefValue, Table, split_log_key},
    shortlog::subject,
    store::odb::{ObjectDatabase, ReadSession},
};

use super::{
    LocalRepository, LockFile,
    branch::{HEAD, Head, WorkflowError, boxed, direct, log_line, parse_oid, preflight_path, read},
    failpoint,
    object::check_object_store,
    refs::create_ref_dirs,
    refs_migrate::{encode_log, parse_log},
    switch::{
        Checkout, IndexSnapshot, Tree, changed_paths, check_content, indexed_gitlinks, tree_index,
    },
};

const START: &[u8] = b"BISECT_START";
const NAMES: &[u8] = b"BISECT_NAMES";
const LOG: &[u8] = b"BISECT_LOG";
const TERMS: &[u8] = b"BISECT_TERMS";
const EXPECTED: &[u8] = b"BISECT_EXPECTED_REV";
// A distinct journal key preserves replay of older reftable journals that
// stored the expected revision in a regular state file.
const TABLE_EXPECTED: &[u8] = b"@reftable:BISECT_EXPECTED_REV";
const BISECT_HEAD: &[u8] = b"BISECT_HEAD";
// Reftable stores the no-checkout candidate as a pseudo-ref in the table.
const TABLE_BISECT_HEAD: &[u8] = b"@reftable:BISECT_HEAD";
const FIRST_PARENT: &[u8] = b"BISECT_FIRST_PARENT";
const ANCESTORS: &[u8] = b"BISECT_ANCESTORS_OK";
const JOURNAL: &[u8] = b"rgit-bisect";
const HEAD_LOG: &[u8] = b"logs/HEAD";
const REFS: &[u8] = b"refs/bisect";
const LIMIT: usize = 16 * 1024 * 1024;
const JOURNAL_LIMIT: usize = LIMIT * 5;

#[derive(Clone, Copy)]
pub enum BisectMark {
    Good,
    Bad,
    Skip,
}

pub enum BisectAction<'a> {
    Start(&'a [Vec<u8>]),
    StartWithTerms(&'a [Vec<u8>], &'a BisectTerms),
    /// `bisect start` with its raw arguments: `--term-old=`/`--term-new=`
    /// (or the good/bad aliases), `--no-checkout`, `--first-parent`,
    /// revisions and `-- <pathspec>...`, logged in the order given.
    StartArgs(&'a [Vec<u8>]),
    Mark(BisectMark, Option<&'a [u8]>),
    MarkTerm(&'a [u8], Option<&'a [u8]>),
    Reset(Option<&'a [u8]>),
    Recover,
}

#[derive(Clone, PartialEq, Eq)]
pub struct BisectTerms {
    old: Vec<u8>,
    new: Vec<u8>,
}

impl BisectTerms {
    pub fn new(old: &[u8], new: &[u8]) -> Result<Self, Error> {
        if old == new || matches!(old, b"bad" | b"new") || matches!(new, b"good" | b"old") {
            return Err(Error::UnsupportedCapability("conflicting bisect terms"));
        }
        validate_term(old)?;
        validate_term(new)?;
        let terms = Self {
            old: old.to_vec(),
            new: new.to_vec(),
        };
        // A direct new ref cannot also be the parent of a generated old or skip ref.
        let new_ref = terms.prefix(BisectMark::Bad);
        for mark in [BisectMark::Good, BisectMark::Skip] {
            if terms
                .prefix(mark)
                .strip_prefix(new_ref.as_slice())
                .is_some_and(|rest| rest.starts_with(b"/"))
            {
                return Err(Error::UnsupportedCapability("conflicting bisect ref paths"));
            }
        }
        Ok(terms)
    }

    pub fn old(&self) -> &[u8] {
        &self.old
    }

    pub fn new_term(&self) -> &[u8] {
        &self.new
    }

    fn standard() -> Self {
        Self {
            old: b"good".to_vec(),
            new: b"bad".to_vec(),
        }
    }

    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut fields = bytes.splitn(3, |&b| b == b'\n');
        let (Some(new), Some(old), Some(b"")) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(malformed());
        };
        Self::new(old, new)
    }

    fn encode(&self) -> Vec<u8> {
        [self.new.as_slice(), b"\n", &self.old, b"\n"].concat()
    }

    fn word(&self, mark: BisectMark) -> &[u8] {
        match mark {
            BisectMark::Good => &self.old,
            BisectMark::Bad => &self.new,
            BisectMark::Skip => b"skip",
        }
    }

    fn mark(&self, word: &[u8]) -> Result<BisectMark, Error> {
        [BisectMark::Good, BisectMark::Bad, BisectMark::Skip]
            .into_iter()
            .find(|&mark| self.word(mark) == word)
            .ok_or(Error::UnsupportedCapability(
                "unknown term for the active bisect",
            ))
    }

    fn prefix(&self, mark: BisectMark) -> Vec<u8> {
        let separator = if matches!(mark, BisectMark::Bad) {
            b"".as_slice()
        } else {
            b"-"
        };
        [REFS, b"/", self.word(mark), separator].concat()
    }

    fn valid_mark(&self, hash: HashKind, name: &[u8]) -> bool {
        name == self.prefix(BisectMark::Bad)
            || [BisectMark::Good, BisectMark::Skip]
                .into_iter()
                .any(|mark| {
                    name.strip_prefix(self.prefix(mark).as_slice())
                        .is_some_and(|suffix| parse_oid(hash, suffix).is_ok())
                })
    }

    fn validate_mark(&self, hash: HashKind, name: &[u8], id: Oid) -> Result<(), Error> {
        if !self.valid_mark(hash, name)
            || (name != self.prefix(BisectMark::Bad) && !name.ends_with(&id.to_hex()?))
        {
            return Err(malformed());
        }
        Ok(())
    }
}

/// An operator-selected test program, executed by the caller's adapter.
pub trait BisectRunner {
    fn test(&mut self, candidate: ObjectId) -> io::Result<i32>;
}

struct CandidateSnapshot<'a> {
    id: Oid,
    terms: &'a BisectTerms,
    marks: &'a BTreeMap<Vec<u8>, Oid>,
}

pub enum BisectOutcome {
    Waiting,
    Testing {
        id: ObjectId,
        subject: Vec<u8>,
    },
    Found {
        id: ObjectId,
        subject: Vec<u8>,
    },
    Ambiguous(Vec<ObjectId>),
    Stopped(i32),
    Reset,
    Recovered,
    /// The pathspec left no commit to test between the old and new marks.
    NoTestable,
}

/// A parsed `bisect start` command line.
struct StartSpec {
    revisions: Vec<Vec<u8>>,
    terms: Option<BisectTerms>,
    no_checkout: bool,
    first_parent: bool,
    /// The `-- <pathspec>...` words; `None` without a `--`.
    paths: Option<Vec<Vec<u8>>>,
    words: Vec<Vec<u8>>,
}

impl StartSpec {
    fn parse(words: &[Vec<u8>]) -> Result<Self, Error> {
        let mut spec = Self {
            revisions: Vec::new(),
            terms: None,
            no_checkout: false,
            first_parent: false,
            paths: None,
            words: words.to_vec(),
        };
        let (mut old, mut new) = (None, None);
        let mut iter = words.iter();
        while let Some(word) = iter.next() {
            if let Some(paths) = &mut spec.paths {
                paths.push(word.clone());
                continue;
            }
            let mut term = |slot: &mut Option<Vec<u8>>, inline: Option<&[u8]>| {
                let value = match inline {
                    Some(value) => value.to_vec(),
                    None => iter
                        .next()
                        .ok_or(Error::UnsupportedCapability(
                            "bisect term option needs a value",
                        ))?
                        .clone(),
                };
                *slot = Some(value);
                Ok::<_, Error>(())
            };
            match word.as_slice() {
                b"--" => spec.paths = Some(Vec::new()),
                b"--no-checkout" => spec.no_checkout = true,
                b"--first-parent" => spec.first_parent = true,
                b"--term-old" | b"--term-good" => term(&mut old, None)?,
                b"--term-new" | b"--term-bad" => term(&mut new, None)?,
                other => {
                    if let Some(value) = other
                        .strip_prefix(b"--term-old=")
                        .or_else(|| other.strip_prefix(b"--term-good="))
                    {
                        term(&mut old, Some(value))?;
                    } else if let Some(value) = other
                        .strip_prefix(b"--term-new=")
                        .or_else(|| other.strip_prefix(b"--term-bad="))
                    {
                        term(&mut new, Some(value))?;
                    } else if other.starts_with(b"-") {
                        return Err(Error::UnsupportedCapability(
                            "unrecognized bisect start option",
                        ));
                    } else {
                        spec.revisions.push(other.to_vec());
                    }
                }
            }
        }
        if old.is_some() || new.is_some() {
            spec.terms = Some(BisectTerms::new(
                old.as_deref().unwrap_or(b"good"),
                new.as_deref().unwrap_or(b"bad"),
            )?);
        }
        if spec.paths.as_ref().is_some_and(|paths| paths.len() > 4096) {
            return Err(WorkflowError::Limit("bisect pathspecs").into());
        }
        Ok(spec)
    }

    /// The legacy actions, as the words C Git would log for them.
    fn from_action(action: &BisectAction<'_>) -> Result<Option<Self>, Error> {
        let words = match action {
            BisectAction::Start(revisions) => revisions.to_vec(),
            BisectAction::StartWithTerms(revisions, terms) => {
                let mut words = vec![
                    [b"--term-old=".as_slice(), terms.old()].concat(),
                    [b"--term-new=".as_slice(), terms.new_term()].concat(),
                ];
                words.extend(revisions.iter().cloned());
                words
            }
            BisectAction::StartArgs(words) => words.to_vec(),
            _ => return Ok(None),
        };
        let mut spec = Self::parse(&words)?;
        if let BisectAction::StartWithTerms(_, terms) = action {
            spec.terms = Some((*terms).clone());
        }
        Ok(Some(spec))
    }

    /// `BISECT_NAMES`: the shell-quoted words from `--` on, or a bare newline.
    fn names(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        if let Some(paths) = &self.paths {
            for word in std::iter::once(b"--".as_slice()).chain(paths.iter().map(Vec::as_slice)) {
                out.push(b' ');
                shell_quote(&mut out, word)?;
            }
        }
        out.push(b'\n');
        Ok(out)
    }
}

/// Session-wide bisection modes read back from the state files.
#[derive(Default)]
struct Mode {
    no_checkout: bool,
    first_parent: bool,
    paths: Vec<Vec<u8>>,
}

impl Mode {
    fn pathspecs(&self) -> Result<Option<crate::pathspec::Pathspecs<'static>>, Error> {
        if self.paths.is_empty() {
            return Ok(None);
        }
        crate::pathspec::Pathspecs::new(&self.paths).map(Some)
    }
}

/// Decode `BISECT_NAMES` written by C Git or rgit: shell-quoted words, the
/// first of which is `--` when paths are present.
fn decode_names(names: Option<&[u8]>) -> Result<Vec<Vec<u8>>, Error> {
    let Some(names) = names else {
        return Ok(Vec::new());
    };
    let words = shell_words(names.strip_suffix(b"\n").unwrap_or(names))?;
    match words.split_first() {
        None => Ok(Vec::new()),
        Some((first, rest)) if first == b"--" => {
            for path in rest {
                rgit_kernel::path::validate_path(path).map_err(|_| malformed())?;
            }
            Ok(rest.to_vec())
        }
        Some(_) => Err(malformed()),
    }
}

/// Split shell words made of single-quoted segments and bare safe bytes, as
/// Git writes them to `BISECT_NAMES` and `BISECT_LOG`.
fn shell_words(line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    let mut words = Vec::new();
    let mut current: Option<Vec<u8>> = None;
    let mut bytes = line.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        match byte {
            b' ' | b'\t' => {
                if let Some(word) = current.take() {
                    words.push(word);
                }
            }
            b'\'' => {
                let word = current.get_or_insert_with(Vec::new);
                loop {
                    match bytes.next() {
                        Some(b'\'') => break,
                        Some(byte) => word.push(byte),
                        None => return Err(replay_error("unterminated quote")),
                    }
                }
            }
            b'\\' if bytes.peek() == Some(&b'\'') => {
                bytes.next();
                current.get_or_insert_with(Vec::new).push(b'\'');
            }
            byte if byte.is_ascii_alphanumeric() || b"-_.,/:=+~^@{}%".contains(&byte) => {
                current.get_or_insert_with(Vec::new).push(byte);
            }
            _ => return Err(replay_error("unsupported shell syntax")),
        }
    }
    if let Some(word) = current {
        words.push(word);
    }
    Ok(words)
}

fn replay_error(reason: &'static str) -> Error {
    Error::UnsupportedCapability(reason)
}

impl Repository {
    // Non-recursive bisect changes only the recorded pin. The checked-out
    // child can differ from it immediately after the first midpoint.
    fn bisect_dirty(&self) -> Result<bool, Error> {
        let report = self.checkout_status()?;
        Ok(report.tracked.iter().any(|row| {
            row.stages.is_some()
                || row.index.mode != crate::submodule::GITLINK
                || row.head.mode != row.index.mode
                || row.index.id != row.head.id
                || row.worktree_mode != row.index.mode
        }))
    }

    pub fn bisect_terms(&self) -> Result<BisectTerms, Error> {
        let git = self.git_dir_anchor()?;
        if read(&git, JOURNAL, JOURNAL_LIMIT)?.is_some() {
            return Err(Error::UnsupportedCapability(
                "interrupted bisect; recover it before reading terms",
            ));
        }
        let terms = read(&git, TERMS, LIMIT)?
            .ok_or(Error::UnsupportedCapability("no bisect terms defined"))?;
        BisectTerms::decode(&terms)
    }

    pub fn bisect_log(&self) -> Result<Vec<u8>, Error> {
        let git = self.git_dir_anchor()?;
        if read(&git, JOURNAL, JOURNAL_LIMIT)?.is_some() {
            return Err(Error::UnsupportedCapability(
                "interrupted bisect; run a mutating bisect command to recover",
            ));
        }
        read(&git, LOG, LIMIT)?.ok_or(Error::UnsupportedCapability("no bisect session"))
    }

    pub fn bisect(&self, action: BisectAction<'_>) -> Result<BisectOutcome, Error> {
        let _fsync = self.enter_fsync_policy()?;
        self.bisect_checked(action, None, false)
    }

    pub fn bisect_run(&self, runner: &mut impl BisectRunner) -> Result<BisectOutcome, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let local = self.bisect_repository()?;
        let db = local.store.object_database().map_err(boxed)?;
        let bisect = Bisect {
            local: &local,
            db: &db,
            defer_next: false,
        };
        loop {
            let guard = local.worktrees_lock()?;
            if read(&local.git, JOURNAL, JOURNAL_LIMIT)?.is_some() {
                drop(guard);
                return self.bisect(BisectAction::Recover);
            }
            let start = read(&local.git, START, LIMIT)?;
            let names = read(&local.git, NAMES, LIMIT)?;
            bisect.validate_session(start.as_deref(), names.as_deref())?;
            let terms = self.bisect_terms()?;
            let marks = bisect.read_marks(&terms)?;
            let mode = bisect.mode(names.as_deref())?;
            let outcome = bisect.select(&marks, &terms, &mode)?;
            let BisectOutcome::Testing { .. } = outcome else {
                return match outcome {
                    BisectOutcome::Waiting => Err(Error::UnsupportedCapability(
                        "bisect run requires both an old and a new revision",
                    )),
                    _ => Ok(outcome),
                };
            };
            let expected = read_expected(&local)?.ok_or_else(malformed)?;
            let id = parse_oid(local.hash(), expected.trim_ascii_end())?;
            let no_checkout = bisect.no_checkout()?;
            verify_candidate(&local, id, no_checkout)?;
            // A test that leaves build output behind keeps bisecting.
            if !no_checkout && self.bisect_dirty()? {
                return Err(Error::UnsupportedCapability(
                    "bisect requires a clean worktree and index",
                ));
            }
            drop(guard);
            let code = runner.test(ObjectId::from(id))?;
            let mark = match code {
                0 => BisectMark::Good,
                125 => BisectMark::Skip,
                1..=127 => BisectMark::Bad,
                _ => return Ok(BisectOutcome::Stopped(code)),
            };
            let outcome = self.bisect_checked(
                BisectAction::Mark(mark, None),
                Some(CandidateSnapshot {
                    id,
                    terms: &terms,
                    marks: &marks,
                }),
                false,
            )?;
            if !matches!(outcome, BisectOutcome::Testing { .. }) {
                return Ok(outcome);
            }
        }
    }

    /// Replay a saved `bisect log`: one `start` line followed by marks, each
    /// with an explicit revision. The whole script is parsed and every
    /// revision resolved before the first write, so a malformed or
    /// unsupported directive leaves the repository untouched.
    pub fn bisect_replay(&self, script: &[u8]) -> Result<Vec<BisectOutcome>, Error> {
        let _fsync = self.enter_fsync_policy()?;
        if script.len() > LIMIT {
            return Err(WorkflowError::Limit("bisect replay script").into());
        }
        let mut start = None;
        let mut marks = Vec::new();
        for line in script.split(|&byte| byte == b'\n') {
            let line = line.trim_ascii();
            if line.is_empty() || line.starts_with(b"#") {
                continue;
            }
            let rest = line
                .strip_prefix(b"git bisect ")
                .or_else(|| line.strip_prefix(b"git-bisect "))
                .ok_or_else(|| replay_error("unrecognized bisect replay line"))?;
            let words = shell_words(rest)?;
            let (command, args) = words
                .split_first()
                .ok_or_else(|| replay_error("empty bisect replay directive"))?;
            if command == b"start" {
                if start.is_some() || !marks.is_empty() {
                    return Err(replay_error("bisect replay start must come first, once"));
                }
                start = Some(args.to_vec());
            } else {
                if start.is_none() {
                    return Err(replay_error("bisect replay must begin with start"));
                }
                let [revision] = args else {
                    return Err(replay_error(
                        "bisect replay marks need exactly one revision",
                    ));
                };
                marks.push((command.clone(), revision.clone()));
            }
            if marks.len() > 100_000 {
                return Err(WorkflowError::Limit("bisect replay directives").into());
            }
        }
        let start = start.ok_or_else(|| replay_error("bisect replay must begin with start"))?;
        let spec = StartSpec::parse(&start)?;
        let local = self.bisect_repository()?;
        if read(&local.git, START, LIMIT)?.is_some()
            || read(&local.git, JOURNAL, JOURNAL_LIMIT)?.is_some()
        {
            return Err(Error::UnsupportedCapability(
                "bisect session already active; reset it first",
            ));
        }
        let terms = spec.terms.clone().unwrap_or_else(BisectTerms::standard);
        for revision in &spec.revisions {
            local.resolve_commit(revision)?;
        }
        let mut resolved = Vec::with_capacity(marks.len());
        for (word, revision) in &marks {
            let known = terms.mark(word).is_ok()
                || spec.terms.is_none() && matches!(word.as_slice(), b"old" | b"new");
            if !known {
                return Err(replay_error("unknown term in bisect replay"));
            }
            resolved.push((word, direct(local.resolve_commit(revision)?)?));
        }
        // Like Git, replay chooses a candidate after the start and after the
        // last mark only; the marks between are recorded as they stand.
        let mut outcomes = vec![self.bisect(BisectAction::StartArgs(&start))?];
        let last = resolved.len();
        for (index, (word, id)) in resolved.into_iter().enumerate() {
            let defer = index + 1 < last;
            let outcome = self.bisect_checked(
                BisectAction::MarkTerm(word, Some(id.trim_ascii_end())),
                None,
                defer,
            )?;
            if !defer {
                outcomes.push(outcome);
            }
        }
        Ok(outcomes)
    }

    fn bisect_checked(
        &self,
        action: BisectAction<'_>,
        candidate: Option<CandidateSnapshot<'_>>,
        defer_next: bool,
    ) -> Result<BisectOutcome, Error> {
        let local = self.bisect_repository()?;
        let db = local.store.object_database().map_err(boxed)?;
        let bisect = Bisect {
            local: &local,
            db: &db,
            defer_next,
        };
        let guard = local.worktrees_lock()?;
        if let Some(journal) = read(&local.git, JOURNAL, JOURNAL_LIMIT)? {
            if candidate.is_some() {
                return Err(conflict(JOURNAL));
            }
            let plan = Plan::decode(&journal, local.hash())?;
            bisect.apply(&plan, true, &guard)?;
            return Ok(BisectOutcome::Recovered);
        }
        let no_checkout = bisect.no_checkout()?;
        if let Some(CandidateSnapshot { id, terms, marks }) = candidate {
            verify_candidate(&local, id, no_checkout)?;
            if &self.bisect_terms()? != terms || &bisect.read_marks(terms)? != marks {
                return Err(conflict(TERMS));
            }
        }

        // Untracked files never block bisect (PWR-504): the checkout below
        // refuses only untracked files it would overwrite, as Git does. A
        // no-checkout session never touches the worktree or index.
        let starts_without_checkout =
            StartSpec::from_action(&action)?.is_some_and(|spec| spec.no_checkout);
        if !no_checkout && !starts_without_checkout && self.bisect_dirty()? {
            return Err(Error::UnsupportedCapability(
                "bisect requires a clean worktree and index",
            ));
        }
        let old = local.head()?;
        let old_id = local
            .head_oid(&old)?
            .ok_or(Error::UnsupportedHistory("bisect from unborn HEAD"))?;
        let starting = matches!(
            action,
            BisectAction::Start(_) | BisectAction::StartWithTerms(..) | BisectAction::StartArgs(_)
        );
        let (plan, outcome) = bisect.plan(action, old, old_id)?;
        // Like Git, a start whose pathspec leaves nothing to test records no
        // session at all.
        if starting && matches!(outcome, BisectOutcome::NoTestable) {
            return Ok(outcome);
        }
        bisect.apply(&plan, false, &guard)?;
        Ok(outcome)
    }

    fn bisect_repository(&self) -> Result<LocalRepository, Error> {
        let root = self
            .work_dir()
            .ok_or(Error::UnsupportedCapability("bisect requires a worktree"))?;
        let local = LocalRepository::discover_tags(root)?;
        let wt = local.workdir()?;
        for (ours, reopened) in [
            (self.git_dir_anchor()?, &local.git),
            (self.common_anchor()?, &local.common),
            (self.worktree_anchor()?, wt),
        ] {
            if ours.id()? != reopened.id()? {
                return Err(conflict(b"repository roots"));
            }
        }
        self.inspection_execution_policy()?;
        local.check_full_history()?;
        check_object_store(&local.common)?;
        local.preflight_history()?;
        Ok(local)
    }
}

fn verify_candidate(local: &LocalRepository, id: Oid, no_checkout: bool) -> Result<(), Error> {
    let checked_out = if no_checkout {
        read_bisect_head(local)? == Some(id)
    } else {
        local.head()? == Head::Detached(id)
    };
    if !checked_out || read_expected(local)?.as_deref() != Some(direct(id)?.as_slice()) {
        return Err(conflict(EXPECTED));
    }
    Ok(())
}

/// The no-checkout candidate, from the reftable pseudo-ref or the file.
fn read_bisect_head(local: &LocalRepository) -> Result<Option<Oid>, Error> {
    if let Some(stack) = local.store.transport_reftable()? {
        return match stack.reference(BISECT_HEAD).map_err(boxed)? {
            Some(RefValue::Direct(bytes)) => Ok(Some(Oid::from_bytes(local.hash(), &bytes)?)),
            None => Ok(None),
            _ => Err(malformed()),
        };
    }
    read(&local.git, BISECT_HEAD, LIMIT)?
        .map(|bytes| parse_oid(local.hash(), bytes.trim_ascii_end()))
        .transpose()
}

fn table_bisect_head(stack: &reftable::Stack, hash: HashKind) -> Result<Option<Vec<u8>>, Error> {
    match stack.reference(BISECT_HEAD).map_err(boxed)? {
        Some(RefValue::Direct(bytes)) => Ok(Some(direct(Oid::from_bytes(hash, &bytes)?)?)),
        None => Ok(None),
        _ => Err(malformed()),
    }
}

fn table_expected(stack: &reftable::Stack, hash: HashKind) -> Result<Option<Vec<u8>>, Error> {
    match stack.reference(EXPECTED).map_err(boxed)? {
        Some(RefValue::Direct(bytes)) => Ok(Some(direct(Oid::from_bytes(hash, &bytes)?)?)),
        None => Ok(None),
        _ => Err(malformed()),
    }
}

fn read_expected(local: &LocalRepository) -> Result<Option<Vec<u8>>, Error> {
    if let Some(stack) = local.store.transport_reftable()?
        && let Some(expected) = table_expected(&stack, local.hash())?
    {
        return Ok(Some(expected));
    }
    read(&local.git, EXPECTED, LIMIT)
}

struct Bisect<'a> {
    local: &'a LocalRepository,
    db: &'a ObjectDatabase,
    /// Record a mark without choosing the next candidate, as replay does for
    /// every mark but the last.
    defer_next: bool,
}

impl Bisect<'_> {
    fn plan(
        &self,
        action: BisectAction<'_>,
        old: Head,
        old_id: Oid,
    ) -> Result<(Plan, BisectOutcome), Error> {
        let git = &self.local.git;
        let start_spec = StartSpec::from_action(&action)?;
        let mut observed = BTreeMap::new();
        for name in [START, NAMES, LOG, TERMS, EXPECTED, ANCESTORS, FIRST_PARENT] {
            observed.insert(name.to_vec(), read(git, name, LIMIT)?);
        }
        let (expected, head_key) = if let Some(stack) = self.local.store.transport_reftable()? {
            observed.insert(
                TABLE_EXPECTED.to_vec(),
                table_expected(&stack, self.local.hash())?,
            );
            observed.insert(
                TABLE_BISECT_HEAD.to_vec(),
                table_bisect_head(&stack, self.local.hash())?,
            );
            (TABLE_EXPECTED, TABLE_BISECT_HEAD)
        } else {
            observed.insert(BISECT_HEAD.to_vec(), read(git, BISECT_HEAD, LIMIT)?);
            (EXPECTED, BISECT_HEAD)
        };
        let mut mode = Mode {
            no_checkout: observed[head_key].is_some(),
            first_parent: observed[FIRST_PARENT].is_some(),
            paths: decode_names(observed[NAMES].as_deref())?,
        };
        let configured = observed[TERMS]
            .as_deref()
            .map(BisectTerms::decode)
            .transpose()?;
        let mut terms = configured.clone().unwrap_or_else(BisectTerms::standard);
        let mut marks = self.read_marks(&terms)?;
        let start = observed[START].as_deref();
        let mut target = old.clone();
        let mut target_id = old_id;
        let mut next = observed.clone();
        let mut reader = ReadSession::new(self.db);
        let mut log = observed[LOG].clone().unwrap_or_default();
        let mut starting = false;
        let mut edits = BTreeMap::new();
        let outcome = if let BisectAction::Reset(revision) = action {
            if let Some(start) = start {
                self.validate_session(Some(start), observed[NAMES].as_deref())?;
                target = match revision {
                    Some(revision) => {
                        Head::Detached(self.local.resolve_commit_with(&mut reader, revision)?)
                    }
                    None => self.start_head(start)?,
                };
                target_id = self
                    .local
                    .head_oid(&target)?
                    .ok_or(Error::UnsupportedHistory("bisect start branch is missing"))?;
            } else if revision.is_some() {
                return Err(Error::UnsupportedCapability("no bisect session"));
            }
            // A no-checkout session never moved HEAD, so reset leaves it.
            if mode.no_checkout {
                target = old.clone();
                target_id = old_id;
            }
            for value in next.values_mut() {
                *value = None;
            }
            edits.extend(marks.keys().map(|name| (name.clone(), None)));
            BisectOutcome::Reset
        } else {
            match action {
                BisectAction::Start(_)
                | BisectAction::StartWithTerms(..)
                | BisectAction::StartArgs(_) => {
                    let spec = start_spec.as_ref().ok_or_else(malformed)?;
                    if start.is_some() || !marks.is_empty() {
                        return Err(Error::UnsupportedCapability(
                            "bisect session already active; reset it first",
                        ));
                    }
                    starting = true;
                    let name = match &old {
                        Head::Branch(name) => name
                            .strip_prefix(b"refs/heads/")
                            .ok_or_else(malformed)?
                            .to_vec(),
                        Head::Detached(id) => id.to_hex()?,
                    };
                    mode = Mode {
                        no_checkout: spec.no_checkout,
                        first_parent: spec.first_parent,
                        paths: spec.paths.clone().unwrap_or_default(),
                    };
                    for path in &mode.paths {
                        rgit_kernel::path::validate_path(path)
                            .map_err(|_| Error::UnsupportedCapability("bisect pathspec"))?;
                    }
                    mode.pathspecs()?;
                    next.insert(START.to_vec(), Some([name.as_slice(), b"\n"].concat()));
                    next.insert(NAMES.to_vec(), Some(spec.names()?));
                    if let Some(custom) = &spec.terms {
                        terms = custom.clone();
                    }
                    if !spec.revisions.is_empty() || spec.terms.is_some() {
                        next.insert(TERMS.to_vec(), Some(terms.encode()));
                    }
                    if spec.first_parent {
                        next.insert(FIRST_PARENT.to_vec(), Some(b"\n".to_vec()));
                    }
                    if spec.no_checkout {
                        next.insert(head_key.to_vec(), Some(direct(old_id)?));
                    }
                    log.clear();
                    for (i, revision) in spec.revisions.iter().enumerate() {
                        let mark = if i == 0 {
                            BisectMark::Bad
                        } else {
                            BisectMark::Good
                        };
                        let id = self.local.resolve_commit_with(&mut reader, revision)?;
                        Self::record(&mut reader, &terms, mark, id, &mut log, &mut edits)?;
                    }
                    log.extend_from_slice(b"git bisect start");
                    for word in &spec.words {
                        log.push(b' ');
                        shell_quote(&mut log, word)?;
                    }
                    log.push(b'\n');
                }
                BisectAction::Mark(_, revision) | BisectAction::MarkTerm(_, revision) => {
                    self.validate_session(start, observed[NAMES].as_deref())?;
                    let mark = match action {
                        BisectAction::Mark(mark, _) => mark,
                        BisectAction::MarkTerm(word, _) => {
                            if configured.is_none() && matches!(word, b"old" | b"new") {
                                terms = BisectTerms::new(b"old", b"new")?;
                            }
                            terms.mark(word)?
                        }
                        _ => return Err(malformed()),
                    };
                    if configured.is_none() && !matches!(mark, BisectMark::Skip) {
                        next.insert(TERMS.to_vec(), Some(terms.encode()));
                    }
                    let current = if mode.no_checkout {
                        let head = observed[head_key].as_deref().ok_or_else(malformed)?;
                        parse_oid(self.local.hash(), head.trim_ascii_end())?
                    } else {
                        old_id
                    };
                    let id = revision
                        .map(|rev| self.local.resolve_commit_with(&mut reader, rev))
                        .transpose()?
                        .unwrap_or(current);
                    Self::record(&mut reader, &terms, mark, id, &mut log, &mut edits)?;
                    log.extend_from_slice(b"git bisect ");
                    log.extend_from_slice(terms.word(mark));
                    writeln!(log, " {}", ObjectId::from(id))?;
                }
                BisectAction::Recover => {
                    return Err(Error::UnsupportedCapability(
                        "no interrupted bisect transition",
                    ));
                }
                BisectAction::Reset(_) => unreachable!("reset handled separately"),
            }
            let mut current = marks.clone();
            for (name, id) in &edits {
                if let Some(id) = id {
                    current.insert(name.clone(), *id);
                }
            }
            let result = if self.defer_next {
                BisectOutcome::Waiting
            } else {
                self.select(&current, &terms, &mode)?
            };
            match &result {
                BisectOutcome::Testing { id, .. } => {
                    if mode.no_checkout {
                        next.insert(head_key.to_vec(), Some(direct(id.oid())?));
                    } else {
                        target = Head::Detached(id.oid());
                        target_id = id.oid();
                    }
                    next.insert(expected.to_vec(), Some(direct(id.oid())?));
                    if expected == TABLE_EXPECTED {
                        next.insert(EXPECTED.to_vec(), None);
                    }
                    next.insert(ANCESTORS.to_vec(), Some(Vec::new()));
                }
                BisectOutcome::Found { id, subject } => {
                    log.extend_from_slice(b"# first '");
                    log.extend_from_slice(terms.new_term());
                    write!(log, "' commit: [{id}] ")?;
                    log.extend_from_slice(subject);
                    log.push(b'\n');
                }
                BisectOutcome::Ambiguous(_)
                | BisectOutcome::Waiting
                | BisectOutcome::NoTestable => {}
                BisectOutcome::Reset | BisectOutcome::Recovered | BisectOutcome::Stopped(_) => {
                    unreachable!("selection returns bisect progress")
                }
            }
            next.insert(LOG.to_vec(), Some(log));
            result
        };

        let mut changes = Vec::new();
        for (name, after) in next {
            let before = observed.remove(&name).ok_or_else(malformed)?;
            if before != after {
                changes.push(Mutation {
                    name,
                    before,
                    after,
                });
            }
        }
        for (name, id) in edits {
            let before = marks.remove(&name).map(direct).transpose()?;
            let after = id.map(direct).transpose()?;
            if before != after {
                changes.push(Mutation {
                    name,
                    before,
                    after,
                });
            }
        }
        for (name, id) in marks {
            let bytes = direct(id)?;
            changes.push(Mutation {
                name,
                before: Some(bytes.clone()),
                after: Some(bytes),
            });
        }
        if target != old || target_id != old_id {
            let before = if let Some(stack) = self.local.store.transport_reftable()? {
                self.table_head_log(&stack.snapshot().map_err(boxed)?.ok_or_else(malformed)?)?
            } else {
                preflight_path(git, HEAD_LOG)?;
                read(git, HEAD_LOG, LIMIT)?
            };
            let mut after = before.clone().unwrap_or_default();
            let signature = self.local.log_identity()?;
            after.extend_from_slice(&log_line(
                self.local.hash(),
                Some(old_id),
                target_id,
                &signature,
                b"checkout: bisect",
            )?);
            changes.push(Mutation {
                name: HEAD_LOG.to_vec(),
                before,
                after: Some(after),
            });
        }
        // A start is discoverable before checkout begins. During reset keep
        // BISECT_START until the original checkout and remaining state are gone.
        changes.sort_by_key(|edit| match edit.name.as_slice() {
            START if starting => 0,
            HEAD_LOG => 2,
            START => 3,
            _ => 1,
        });
        Ok((
            Plan {
                old,
                old_id,
                target,
                target_id,
                changes,
            },
            outcome,
        ))
    }

    fn record(
        reader: &mut ReadSession<&ObjectDatabase>,
        terms: &BisectTerms,
        mark: BisectMark,
        id: Oid,
        log: &mut Vec<u8>,
        edits: &mut BTreeMap<Vec<u8>, Option<Oid>>,
    ) -> Result<(), Error> {
        let mut name = terms.prefix(mark);
        if !matches!(mark, BisectMark::Bad) {
            name.extend(id.to_hex()?);
        }
        log.extend_from_slice(b"# ");
        log.extend_from_slice(terms.word(mark));
        write!(log, ": [{}] ", ObjectId::from(id))?;
        log.extend_from_slice(&Self::subject(reader, id)?);
        log.push(b'\n');
        edits.insert(name, Some(id));
        Ok(())
    }

    fn read_marks(&self, terms: &BisectTerms) -> Result<BTreeMap<Vec<u8>, Oid>, Error> {
        if let Some(stack) = self.local.store.transport_reftable()? {
            let table = stack.snapshot().map_err(boxed)?.ok_or_else(malformed)?;
            let mut result = BTreeMap::new();
            for entry in table
                .refs
                .into_iter()
                .filter(|row| row.key.starts_with(b"refs/bisect/"))
            {
                match entry.record {
                    Record::Ref {
                        value: RefValue::Deletion,
                        ..
                    } => {}
                    Record::Ref {
                        value: RefValue::Direct(bytes),
                        ..
                    } => {
                        let id = Oid::from_bytes(self.local.hash(), &bytes)?;
                        terms.validate_mark(self.local.hash(), &entry.key, id)?;
                        result.insert(entry.key, id);
                    }
                    Record::Ref { .. } | Record::Log(_) | Record::Object(_) | Record::Index(_) => {
                        return Err(malformed());
                    }
                }
            }
            return Ok(result);
        }
        let git = &self.local.git;
        let mut result = BTreeMap::new();
        if git.lstat(REFS)?.is_none() {
            return Ok(result);
        }
        let mut directories = vec![REFS.to_vec()];
        let mut visited = 0usize;
        while let Some(parent) = directories.pop() {
            for (leaf, kind) in git.read_dir(&parent)? {
                visited += 1;
                if visited > GraphLimits::default().max_commits {
                    return Err(WorkflowError::Limit("bisect ref entries").into());
                }
                let name = [parent.as_slice(), b"/", &leaf].concat();
                if leaf.ends_with(b".lock") {
                    return Err(Error::Locked(
                        git.display_path()
                            .join(super::worktree::native_name(&name)?),
                    ));
                }
                if kind == Kind::Dir {
                    directories.push(name);
                    continue;
                }
                let bytes = read(git, &name, 4096)?.ok_or_else(malformed)?;
                let id = parse_oid(self.local.hash(), bytes.trim_ascii_end())?;
                terms.validate_mark(self.local.hash(), &name, id)?;
                result.insert(name, id);
            }
        }
        Ok(result)
    }

    fn validate_session(&self, start: Option<&[u8]>, names: Option<&[u8]>) -> Result<(), Error> {
        self.start_head(start.ok_or(Error::UnsupportedCapability("no bisect session"))?)?;
        Mode {
            paths: decode_names(names)?,
            ..Mode::default()
        }
        .pathspecs()?;
        Ok(())
    }

    fn no_checkout(&self) -> Result<bool, Error> {
        if let Some(stack) = self.local.store.transport_reftable()?
            && stack.reference(BISECT_HEAD).map_err(boxed)?.is_some()
        {
            return Ok(true);
        }
        Ok(self.local.git.lstat(BISECT_HEAD)?.is_some())
    }

    fn mode(&self, names: Option<&[u8]>) -> Result<Mode, Error> {
        Ok(Mode {
            no_checkout: self.no_checkout()?,
            first_parent: self.local.git.lstat(FIRST_PARENT)?.is_some(),
            paths: decode_names(names)?,
        })
    }

    fn start_head(&self, start: &[u8]) -> Result<Head, Error> {
        let name = start.strip_suffix(b"\n").unwrap_or(start);
        if let Ok(id) = parse_oid(self.local.hash(), name) {
            return Ok(Head::Detached(id));
        }
        let full = [b"refs/heads/".as_slice(), name].concat();
        validate_branch_ref(&full)?;
        Ok(Head::Branch(full))
    }

    fn subject(reader: &mut ReadSession<&ObjectDatabase>, id: Oid) -> Result<Vec<u8>, Error> {
        let object = reader.read(id)?;
        if object.kind != ObjectKind::Commit {
            return Err(malformed());
        }
        Ok(subject(crate::log_show::split_message(&object.data)?.1))
    }

    fn select(
        &self,
        marks: &BTreeMap<Vec<u8>, Oid>,
        terms: &BisectTerms,
        mode: &Mode,
    ) -> Result<BisectOutcome, Error> {
        let old = terms.prefix(BisectMark::Good);
        let new = terms.prefix(BisectMark::Bad);
        let skip = terms.prefix(BisectMark::Skip);
        let good = marks
            .iter()
            .filter(|(name, _)| **name != new && name.starts_with(&old))
            .map(|(_, id)| ObjectId::from(*id))
            .collect::<Vec<_>>();
        let skips = marks
            .iter()
            .filter(|(name, _)| **name != new && name.starts_with(&skip))
            .map(|(_, id)| ObjectId::from(*id))
            .collect::<HashSet<_>>();
        let Some(&bad) = marks.get(&new).filter(|_| !good.is_empty()) else {
            return Ok(BisectOutcome::Waiting);
        };
        let mut reader = ReadSession::new(self.db);
        let bad = ObjectId::from(bad);
        let hash = self.local.hash();
        let mut dates = HashMap::new();
        let specs = mode.pathspecs()?;
        let mut paths = specs.as_ref().map(|specs| PathFilter::new(specs, hash));
        // A single good commit at the end of a linear chain excludes its
        // entire ancestry. No other edge can enter it. Keep the full walk
        // for path simplification, merges, and multiple good tips.
        let linear = if let [boundary] = good.as_slice()
            && *boundary != bad
            && paths.is_none()
        {
            let good_commit = reader.read(boundary.oid())?;
            if good_commit.kind != ObjectKind::Commit {
                return Err(malformed());
            }
            commit_parents(&good_commit.data, boundary.kind())?;
            super::rebase::linear_range(bad, *boundary, |id| {
                let object = reader.read(id.oid())?;
                if object.kind != ObjectKind::Commit {
                    return Err(malformed());
                }
                dates.insert(id, committer_time(&object.data));
                let parents = commit_parents(&object.data, id.kind())?;
                Ok(match parents.as_slice() {
                    [parent] => Some(*parent),
                    _ => None,
                })
            })?
        } else {
            None
        };
        let (range, interesting) = if let Some(chain) = linear {
            let range = chain
                .iter()
                .enumerate()
                .map(|(i, &id)| (id, chain.get(i + 1).copied().into_iter().collect()))
                .collect();
            (range, HashSet::new())
        } else {
            let excluded = graph(&mut reader, good, &HashMap::new(), false, None, &mut dates)?.0;
            if excluded.contains_key(&bad) {
                return Err(Error::UnsupportedHistory(
                    "bad commit is an ancestor of a good commit",
                ));
            }
            graph(
                &mut reader,
                vec![bad],
                &excluded,
                mode.first_parent,
                paths.as_mut(),
                &mut dates,
            )?
        };
        // Commits that leave the selected paths alone stay in the graph to
        // carry ancestry, but are never weighed or tested.
        let interesting = paths.is_some().then_some(&interesting);
        let counted = |id: &ObjectId| interesting.is_none_or(|set| set.contains(id));
        let candidates = range.keys().filter(|id| counted(id)).count();
        if candidates == 0 {
            return Ok(BisectOutcome::NoTestable);
        }
        let (best, _) = midpoint(&range, &skips, interesting, &dates)?;
        if let Some(best) = best.filter(|&id| id != bad) {
            return Ok(BisectOutcome::Testing {
                id: best,
                subject: Self::subject(&mut reader, best.oid())?,
            });
        }
        if candidates == 1 && counted(&bad) && !skips.contains(&bad) {
            return Ok(BisectOutcome::Found {
                id: bad,
                subject: Self::subject(&mut reader, bad.oid())?,
            });
        }
        let mut possible: Vec<_> = range.keys().copied().filter(|id| counted(id)).collect();
        possible.sort_unstable();
        Ok(BisectOutcome::Ambiguous(possible))
    }

    fn table_head_log(&self, table: &Table) -> Result<Option<Vec<u8>>, Error> {
        let mut bytes = Vec::new();
        for row in table.logs.iter().rev() {
            if split_log_key(&row.key).map_err(boxed)?.0 == HEAD
                && let Record::Log(Some(log)) = &row.record
            {
                bytes.extend(encode_log(self.local.hash(), log)?);
                if bytes.len() > LIMIT {
                    return Err(WorkflowError::Limit("bisect HEAD reflog").into());
                }
            }
        }
        Ok((!bytes.is_empty()).then_some(bytes))
    }

    fn edit_table(
        &self,
        stack: &reftable::Stack,
        plan: &Plan,
        recovery: bool,
        checkout: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let hash = self.local.hash();
        stack
            .edit_snapshot(|table, update| {
                let find = |name: &[u8]| -> Option<&RefValue> {
                    let index = table
                        .refs
                        .binary_search_by(|row| row.key.as_slice().cmp(name))
                        .ok()?;
                    match &table.refs[index].record {
                        Record::Ref {
                            value: RefValue::Deletion,
                            ..
                        } => None,
                        Record::Ref { value, .. } => Some(value),
                        Record::Log(_) | Record::Object(_) | Record::Index(_) => None,
                    }
                };
                let value = |head: &Head| match head {
                    Head::Branch(name) => RefValue::Symbolic(name.clone()),
                    Head::Detached(id) => RefValue::Direct(id.as_bytes().to_vec()),
                };
                let old_head = value(&plan.old);
                let new_head = value(&plan.target);
                if find(HEAD) != Some(&old_head) && !(recovery && find(HEAD) == Some(&new_head)) {
                    return Err(reftable::Error::Conflict(HEAD.to_vec()));
                }
                for (head, id) in [(&plan.old, plan.old_id), (&plan.target, plan.target_id)] {
                    if let Head::Branch(name) = head
                        && find(name) != Some(&RefValue::Direct(id.as_bytes().to_vec()))
                    {
                        return Err(reftable::Error::Conflict(name.clone()));
                    }
                }
                let mut changed = BTreeMap::new();
                if old_head != new_head && find(HEAD) != Some(&new_head) {
                    changed.insert(HEAD.to_vec(), Some(new_head));
                }
                let mut new_log = None;
                for edit in plan.changes.iter().filter(|edit| is_table_edit(&edit.name)) {
                    if edit.name == HEAD_LOG {
                        let actual = self.table_head_log(table)?;
                        if actual != edit.before && !(recovery && actual == edit.after) {
                            return Err(reftable::Error::Conflict(edit.name.clone()));
                        }
                        if actual != edit.after {
                            let bytes = edit.after.as_deref().ok_or_else(malformed)?;
                            let suffix = bytes
                                .strip_prefix(edit.before.as_deref().unwrap_or_default())
                                .ok_or_else(malformed)?;
                            new_log = Some(parse_log(hash, suffix)?);
                        }
                    } else {
                        let to_value =
                            |field: &Option<Vec<u8>>| -> Result<Option<RefValue>, Error> {
                                field
                                    .as_ref()
                                    .map(|bytes| {
                                        let id = parse_oid(hash, bytes.trim_ascii_end())?;
                                        Ok(RefValue::Direct(id.as_bytes().to_vec()))
                                    })
                                    .transpose()
                            };
                        let before = to_value(&edit.before)?;
                        let after = to_value(&edit.after)?;
                        let name = match edit.name.as_slice() {
                            TABLE_EXPECTED => EXPECTED,
                            TABLE_BISECT_HEAD => BISECT_HEAD,
                            name => name,
                        };
                        let actual = find(name);
                        if actual != before.as_ref() && !(recovery && actual == after.as_ref()) {
                            return Err(reftable::Error::Conflict(name.to_vec()));
                        }
                        if actual != after.as_ref() {
                            changed.insert(name.to_vec(), after);
                        }
                    }
                }
                checkout()?;
                let needs_write = !changed.is_empty() || new_log.is_some();
                table.refs.retain(|row| !changed.contains_key(&row.key));
                table
                    .refs
                    .extend(changed.into_iter().filter_map(|(key, value)| {
                        value.map(|value| Entry {
                            key,
                            record: Record::Ref { value, update },
                        })
                    }));
                if let Some(log) = new_log {
                    table.logs.push(Entry {
                        key: log_key(HEAD, update)?,
                        record: Record::Log(Some(log)),
                    });
                }
                Ok(needs_write)
            })
            .map_err(boxed)
    }

    fn apply(
        &self,
        plan: &Plan,
        recovery: bool,
        guard: &crate::write::Advisory<'_>,
    ) -> Result<(), Error> {
        let local = self.local;
        let git = &local.git;
        let wt = local.workdir()?;
        let current = local.head()?;
        let id = local.head_oid(&current)?.ok_or_else(malformed)?;
        if !(current == plan.old && id == plan.old_id
            || recovery && current == plan.target && id == plan.target_id)
        {
            return Err(conflict(HEAD));
        }
        let checkout_needed = plan.old != plan.target || plan.old_id != plan.target_id;
        let snapshot = IndexSnapshot::read(git)?;
        // A no-checkout transition never reads or writes the worktree or
        // index; only the state files and refs change.
        let checkout = if checkout_needed {
            let staged = indexed_gitlinks(&snapshot.decode(local)?.entries, false)?;
            // Authenticate the index against the old root, then reuse its
            // unchanged subtrees while walking and validating the candidate.
            // Recovery may already have published the candidate index.
            let mut reader = ReadSession::new(self.db);
            let (previous, staged) =
                local.integration_snapshot(&mut reader, plan.old_id, staged, None)?;
            let target = local
                .snapshot_tree(&mut reader, plan.target_id, Some(&previous))?
                .leaves;
            let old = previous.leaves;
            if staged.is_some_and(|s| s != old && !(recovery && s == target)) {
                return Err(conflict(b"index"));
            }
            let changed = changed_paths(&old, &target);
            let checkout = if recovery {
                let mut checker = crate::store::odb::ReadSession::new(self.db);
                let mut observed = Tree::new();
                let trust_mode = local
                    .store
                    .config()
                    .boolean(b"core", b"filemode")?
                    .unwrap_or(!cfg!(windows));
                for path in &changed {
                    // A file replacing a directory can hide a prior leaf below it.
                    let mut visible = true;
                    for parent in super::branch::parents(path) {
                        match wt.lstat(parent)? {
                            Some(meta) if meta.kind == Kind::Dir => {}
                            None => {
                                visible = false;
                                break;
                            }
                            Some(_) if old.contains_key(parent) || target.contains_key(parent) => {
                                visible = false;
                                break;
                            }
                            Some(_) => return Err(conflict(path)),
                        }
                    }
                    if !visible {
                        continue;
                    }
                    let Some(meta) = wt.lstat(path)? else {
                        continue;
                    };
                    if meta.kind == Kind::Dir {
                        if old
                            .get(path)
                            .into_iter()
                            .chain(target.get(path))
                            .all(|leaf| leaf.mode == crate::submodule::GITLINK)
                        {
                            continue;
                        }
                        if old.contains_key(path) && target.contains_key(path) {
                            return Err(conflict(path));
                        }
                        continue;
                    }
                    let mut matched = false;
                    for leaf in [old.get(path), target.get(path)].into_iter().flatten() {
                        if check_content(wt, path, *leaf, &mut checker, trust_mode)? {
                            observed.insert(path.clone(), *leaf);
                            matched = true;
                            break;
                        }
                    }
                    if !matched {
                        return Err(conflict(path));
                    }
                }
                Checkout::new(
                    local,
                    Some(wt),
                    &observed,
                    &target,
                    &changed,
                    false,
                    self.db,
                )?
            } else {
                // bisect_dirty already checked the whole worktree (including
                // live APFS mappings). Only the delta can be overwritten.
                // Keep its content and identity checks at every barrier.
                let checkout =
                    Checkout::new(local, Some(wt), &old, &target, &changed, true, self.db)?;
                for path in &changed {
                    if old.get(path).is_some_and(|leaf| leaf.mode != 0o160000)
                        && checkout.was_missing(path)
                    {
                        return Err(conflict(path));
                    }
                }
                checkout.refuse_untracked_overwrites(&old)?;
                checkout
            };
            Some((checkout, target))
        } else {
            None
        };
        let mut journal = LockFile::private(git, JOURNAL, crate::fsx::FsyncComponent::Reference)?;
        let already = read(git, JOURNAL, JOURNAL_LIMIT)?;
        if already.is_some() != recovery
            || (recovery && already.as_deref() != Some(&plan.encode()?))
        {
            return Err(conflict(JOURNAL));
        }
        let stack = local.store.transport_reftable()?;
        if stack.is_none()
            && plan
                .changes
                .iter()
                .any(|edit| matches!(edit.name.as_slice(), TABLE_EXPECTED | TABLE_BISECT_HEAD))
        {
            return Err(malformed());
        }
        let mut head_lock = local.store.lock_ref(git, HEAD)?;
        let mut index_lock =
            LockFile::acquire_at(git, b"index", crate::fsx::FsyncComponent::Index)?;
        let _packed = local.store.lock_ref(&local.common, b"packed-refs")?;
        let mut branch_guards = Vec::new();
        let branches: BTreeSet<_> = [&plan.old, &plan.target]
            .into_iter()
            .filter_map(|head| match head {
                Head::Branch(name) => Some(name.as_slice()),
                Head::Detached(_) => None,
            })
            .collect();
        if stack.is_none() {
            for branch in branches {
                branch_guards.push(local.store.lock_ref(&local.common, branch)?);
            }
        }
        let mut busy = BTreeMap::new();
        for name in [
            START,
            NAMES,
            LOG,
            TERMS,
            EXPECTED,
            ANCESTORS,
            FIRST_PARENT,
            BISECT_HEAD,
        ] {
            busy.insert(
                name.to_vec(),
                LockFile::acquire_at(git, name, crate::fsx::FsyncComponent::Reference)?,
            );
        }
        let (before_terms, after_terms) =
            if let Some(edit) = plan.changes.iter().find(|edit| edit.name == TERMS) {
                (edit.before.clone(), edit.after.clone())
            } else {
                let terms = read(git, TERMS, LIMIT)?;
                (terms.clone(), terms)
            };
        let decode_terms = |bytes: Option<&[u8]>| {
            bytes
                .map(BisectTerms::decode)
                .transpose()
                .map(|terms| terms.unwrap_or_else(BisectTerms::standard))
        };
        let before_terms = decode_terms(before_terms.as_deref())?;
        let after_terms = decode_terms(after_terms.as_deref())?;
        for edit in plan
            .changes
            .iter()
            .filter(|edit| edit.name.starts_with(b"refs/bisect/"))
        {
            for (value, terms) in [(&edit.before, &before_terms), (&edit.after, &after_terms)] {
                if let Some(value) = value {
                    let id = parse_oid(local.hash(), value.trim_ascii_end())?;
                    terms.validate_mark(local.hash(), &edit.name, id)?;
                }
            }
            if edit.before.is_none() && edit.after.is_none() {
                return Err(malformed());
            }
        }
        if stack.is_none() {
            for edit in plan
                .changes
                .iter()
                .filter(|edit| edit.name.starts_with(b"refs/bisect/") && edit.after.is_some())
            {
                if git.lstat(&edit.name)?.is_none() {
                    create_ref_dirs(git, &edit.name)?;
                }
            }
        }
        if stack.is_none() && plan.changes.iter().any(|edit| edit.name == HEAD_LOG) {
            create_ref_dirs(git, HEAD_LOG)?;
        }
        let mut checker = crate::store::odb::ReadSession::new(self.db);
        for edit in &plan.changes {
            let table_edit = stack.is_some() && is_table_edit(&edit.name);
            if !table_edit {
                if !busy.contains_key(&edit.name) {
                    busy.insert(
                        edit.name.clone(),
                        LockFile::acquire_at(
                            git,
                            &edit.name,
                            crate::fsx::FsyncComponent::Reference,
                        )?,
                    );
                }
                let actual = read(git, &edit.name, LIMIT)?;
                if actual != edit.before && !(recovery && actual == edit.after) {
                    return Err(conflict(&edit.name));
                }
            }
            if let Some(after) = edit.after.as_ref().filter(|_| edit.before != edit.after) {
                if edit.name.starts_with(b"refs/bisect/")
                    || matches!(
                        edit.name.as_slice(),
                        TABLE_EXPECTED | TABLE_BISECT_HEAD | BISECT_HEAD
                    )
                {
                    let object = parse_oid(local.hash(), after.trim_ascii_end())?;
                    if object.as_bytes().iter().all(|&byte| byte == 0)
                        || checker.read(object)?.kind != ObjectKind::Commit
                    {
                        return Err(malformed());
                    }
                    local.sync_object(object)?;
                }
                if !table_edit {
                    let lock = busy.get_mut(&edit.name).ok_or_else(malformed)?;
                    lock.write_all(after)?;
                    lock.sync_content()?;
                }
            }
        }
        local.check_head(&current, Some(id))?;
        for (head, expected) in [(&plan.old, plan.old_id), (&plan.target, plan.target_id)] {
            if local.head_oid(head)? != Some(expected) {
                return Err(conflict(HEAD));
            }
        }
        if let Head::Branch(branch) = &plan.target {
            local.require_unused(branch, current == plan.target)?;
        }
        snapshot.confirm(git)?;
        if let Some((checkout, _)) = &checkout {
            checkout.confirm(wt)?;
        }
        guard.confirm_ownership()?;
        if let Some((_, target)) = &checkout {
            local.sync_object(plan.target_id)?;
            if stack.is_none() {
                head_lock.write_all(&plan.target.encode()?)?;
                head_lock.sync_content()?;
            }
            index_lock.write_all(&tree_index(local, snapshot.bytes(), target)?)?;
            index_lock.sync_content()?;
        }
        for lock in busy
            .values()
            .chain(&branch_guards)
            .chain([&head_lock, &index_lock, &_packed])
        {
            lock.confirm_ownership()?;
        }
        failpoint("bisect.before-journal")?;
        if !recovery {
            journal.write_all(&plan.encode()?)?;
            journal.commit()?;
        } else {
            journal.confirm_ownership()?;
        }
        failpoint("bisect.after-journal")?;
        for edit in plan
            .changes
            .iter()
            .filter(|edit| edit.name == START && edit.before.is_none())
        {
            publish(git, &mut busy, edit, recovery)?;
        }
        let apply_checkout = || -> Result<(), Error> {
            if let Some((checkout, _)) = &checkout {
                checkout.apply(wt, None)?;
                failpoint("bisect.after-worktree")?;
                index_lock.publish_synced()?;
                failpoint("bisect.after-index")?;
            }
            Ok(())
        };
        if let Some(stack) = &stack {
            self.edit_table(stack, plan, recovery, apply_checkout)?;
        } else {
            apply_checkout()?;
            if checkout_needed {
                if let Some(edit) = plan.changes.iter().find(|edit| edit.name == HEAD_LOG) {
                    publish(git, &mut busy, edit, recovery)?;
                }
                head_lock.publish_synced()?;
            }
        }
        failpoint("bisect.after-head")?;
        for edit in plan.changes.iter().filter(|edit| {
            edit.name != HEAD_LOG
                && (edit.name != START || edit.before.is_some())
                && (stack.is_none() || !is_table_edit(&edit.name))
        }) {
            publish(git, &mut busy, edit, recovery)?;
            failpoint("bisect.after-state-file")?;
        }
        failpoint("bisect.before-journal-removal")?;
        git.unlink(JOURNAL)?;
        git.sync_component(crate::fsx::FsyncComponent::Reference)
    }
}

fn is_table_edit(name: &[u8]) -> bool {
    matches!(name, HEAD_LOG | TABLE_EXPECTED | TABLE_BISECT_HEAD)
        || name.starts_with(b"refs/bisect/")
}

fn publish(
    git: &Anchor,
    locks: &mut BTreeMap<Vec<u8>, LockFile<'_>>,
    edit: &Mutation,
    recovery: bool,
) -> Result<(), Error> {
    let lock = locks.remove(&edit.name).ok_or_else(malformed)?;
    lock.confirm_ownership()?;
    let actual = read(git, &edit.name, LIMIT)?;
    if actual != edit.before && !(recovery && actual == edit.after) {
        return Err(conflict(&edit.name));
    }
    if actual == edit.after {
        return Ok(());
    }
    if edit.after.is_some() {
        lock.publish_synced()
    } else {
        git.unlink(&edit.name)?;
        if let Some((parent, _)) = edit
            .name
            .iter()
            .rposition(|&byte| byte == b'/')
            .map(|i| edit.name.split_at(i))
        {
            git.sub(parent)?
                .sync_component(crate::fsx::FsyncComponent::Reference)
        } else {
            git.sync_component(crate::fsx::FsyncComponent::Reference)
        }
    }
}

type Graph = HashMap<ObjectId, Vec<ObjectId>>;

/// Path limiting for a bisect walk: whether a commit changes paths selected
/// by the session pathspec, with commit trees cached by ID.
struct PathFilter<'s> {
    specs: &'s crate::pathspec::Pathspecs<'static>,
    hash: HashKind,
    trees: HashMap<ObjectId, Oid>,
    work: usize,
}

impl<'s> PathFilter<'s> {
    fn new(specs: &'s crate::pathspec::Pathspecs<'static>, hash: HashKind) -> Self {
        Self {
            specs,
            hash,
            trees: HashMap::new(),
            work: 0,
        }
    }

    fn tree(
        &mut self,
        reader: &mut ReadSession<&ObjectDatabase>,
        id: ObjectId,
    ) -> Result<Oid, Error> {
        if let Some(&tree) = self.trees.get(&id) {
            return Ok(tree);
        }
        let object = reader.read(id.oid())?;
        if object.kind != ObjectKind::Commit {
            return Err(malformed());
        }
        let hex = object
            .data
            .strip_prefix(b"tree ")
            .and_then(|rest| rest.split(|&byte| byte == b'\n').next())
            .ok_or_else(malformed)?;
        let tree = parse_oid(self.hash, hex)?;
        self.trees.insert(id, tree);
        Ok(tree)
    }

    /// Whether the selected paths differ between two trees.
    fn differs(
        &mut self,
        reader: &mut ReadSession<&ObjectDatabase>,
        prefix: &[u8],
        old: Option<Oid>,
        new: Option<Oid>,
    ) -> Result<bool, Error> {
        if old == new {
            return Ok(false);
        }
        type Side = Option<(rgit_kernel::tree::TreeMode, Oid)>;
        let mut entries = BTreeMap::<Vec<u8>, [Side; 2]>::new();
        for (side, tree) in [old, new].into_iter().enumerate() {
            let Some(tree) = tree else {
                continue;
            };
            self.work += 1;
            if self.work > 4_000_000 {
                return Err(Error::UnsupportedHistory(
                    "bisect path filtering exceeds limits",
                ));
            }
            let object = reader.read(tree)?;
            if object.kind != ObjectKind::Tree {
                return Err(malformed());
            }
            for entry in crate::inspection::decode_tree(&object.data, self.hash)? {
                entries.entry(entry.name.to_vec()).or_default()[side] =
                    Some((entry.mode, entry.oid));
            }
        }
        let is_tree =
            |side: &Side| side.is_some_and(|(mode, _)| mode == rgit_kernel::tree::TreeMode::Tree);
        for (name, [left, right]) in entries {
            if left == right {
                continue;
            }
            let path = if prefix.is_empty() {
                name
            } else {
                [prefix, b"/", &name].concat()
            };
            let leaf = |side: Side| side.filter(|_| !is_tree(&side));
            let tree = |side: Side| side.filter(|_| is_tree(&side)).map(|(_, id)| id);
            if leaf(left) != leaf(right) && self.specs.is_match(&path)? {
                return Ok(true);
            }
            if tree(left) != tree(right)
                && self.specs.may_select_within(&path)
                && self.differs(reader, &path, tree(left), tree(right))?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Walk commits from `pending`, stopping at `exclude`. With `first_parent`
/// only first parents are followed. With a path filter, a merge that leaves
/// the selected paths as one parent had them follows only that parent, as
/// Git's default history simplification does, and the second result holds
/// the commits that change the selected paths.
fn graph(
    reader: &mut ReadSession<&ObjectDatabase>,
    mut pending: Vec<ObjectId>,
    exclude: &Graph,
    first_parent: bool,
    mut paths: Option<&mut PathFilter<'_>>,
    dates: &mut HashMap<ObjectId, i64>,
) -> Result<(Graph, HashSet<ObjectId>), Error> {
    let mut graph = HashMap::new();
    let mut interesting = HashSet::new();
    let mut links = 0;
    while let Some(id) = pending.pop() {
        if exclude.contains_key(&id) || graph.contains_key(&id) {
            continue;
        }
        let object = reader.read(id.oid())?;
        if object.kind != ObjectKind::Commit {
            return Err(malformed());
        }
        let mut parents = commit_parents(&object.data, id.kind())?;
        dates.insert(id, committer_time(&object.data));
        if first_parent {
            parents.truncate(1);
        }
        if let Some(paths) = paths.as_deref_mut() {
            let tree = paths.tree(reader, id)?;
            let mut same = None;
            for &parent in &parents {
                let parent_tree = paths.tree(reader, parent)?;
                if !paths.differs(reader, b"", Some(parent_tree), Some(tree))? {
                    same = Some(parent);
                    break;
                }
            }
            match same {
                Some(parent) => parents = vec![parent],
                None if parents.is_empty() => {
                    if paths.differs(reader, b"", None, Some(tree))? {
                        interesting.insert(id);
                    }
                }
                None => {
                    interesting.insert(id);
                }
            }
        }
        let parents = parents
            .into_iter()
            .filter(|parent| !exclude.contains_key(parent))
            .collect::<Vec<_>>();
        links += parents.len();
        if graph.len() >= 262_144 || links > 4_000_000 {
            return Err(Error::UnsupportedHistory("bisect graph exceeds limits"));
        }
        pending.extend(&parents);
        graph.insert(id, parents);
    }
    Ok((graph, interesting))
}

/// Choose the next candidate the way Git does. A commit's weight counts the
/// tested commits among its ancestors in the range, itself included; with a
/// pathspec only commits that change the selected paths count and can be
/// chosen. A candidate halves the range when `|2w - n| <= 1`. A halving
/// merge (two or more parents in the range) wins first, then the oldest
/// halving non-root commit; otherwise the one with the largest
/// `min(w, n - w)`. Ties prefer the lighter, then the earlier committed
/// commit. These rules were
/// inferred from black-box C Git sessions. Linear chains reuse the parent's
/// weight; merges walk the union.
/// The committer timestamp of a commit object; zero when unreadable.
fn committer_time(data: &[u8]) -> i64 {
    data.split(|&byte| byte == b'\n')
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix(b"committer "))
        .and_then(|line| {
            let close = line.iter().rposition(|&byte| byte == b'>')?;
            let stamp = line[close + 1..]
                .trim_ascii()
                .split(|&byte| byte == b' ')
                .next()?;
            std::str::from_utf8(stamp).ok()?.parse().ok()
        })
        .unwrap_or_default()
}

fn midpoint(
    graph: &Graph,
    skip: &HashSet<ObjectId>,
    interesting: Option<&HashSet<ObjectId>>,
    dates: &HashMap<ObjectId, i64>,
) -> Result<(Option<ObjectId>, usize), Error> {
    let counted = |id: &ObjectId| interesting.is_none_or(|set| set.contains(id));
    let total = graph.keys().filter(|id| counted(id)).count();
    let mut children = HashMap::<ObjectId, Vec<ObjectId>>::new();
    let mut indegree = HashMap::new();
    let mut ready = BTreeSet::new();
    let mut edge_count = 0usize;
    for (&id, parents) in graph {
        edge_count += parents.len();
        for &parent in parents {
            children.entry(parent).or_default().push(id);
        }
        indegree.insert(id, parents.len());
        if parents.is_empty() {
            ready.insert(id);
        }
    }
    let mut counts = HashMap::new();
    let mut halfway: [Option<(usize, i64, ObjectId)>; 2] = [None, None];
    let mut best = None;
    let mut visited = HashSet::new();
    let mut pending = Vec::new();
    let mut work = 0usize;
    let mut processed = 0usize;
    while let Some(id) = ready.pop_first() {
        processed += 1;
        let own = usize::from(counted(&id));
        let count = match graph[&id].as_slice() {
            [] => own,
            [parent] => own + counts[parent],
            _ => {
                visited.clear();
                pending.push(id);
                while let Some(node) = pending.pop() {
                    work += 1;
                    if work > 64_000_000 {
                        return Err(Error::UnsupportedHistory(
                            "bisect merge reachability exceeds limits",
                        ));
                    }
                    if visited.insert(node) {
                        pending.extend(&graph[&node]);
                    }
                }
                visited.iter().filter(|node| counted(node)).count()
            }
        };
        counts.insert(id, count);
        if own == 1 && !skip.contains(&id) {
            let slot = usize::from(graph[&id].len() < 2);
            let date = dates.get(&id).copied().unwrap_or_default();
            if !graph[&id].is_empty()
                && (2 * count).abs_diff(total) <= 1
                && halfway[slot].is_none_or(|previous| (count, date, id) < previous)
            {
                halfway[slot] = Some((count, date, id));
            }
            let key = (
                count.min(total - count),
                std::cmp::Reverse(count),
                std::cmp::Reverse(date),
                std::cmp::Reverse(id),
            );
            if best.is_none_or(|previous| key > previous) {
                best = Some(key);
            }
        }
        if let Some(children) = children.get(&id) {
            for child in children {
                let degree = indegree.get_mut(child).ok_or_else(malformed)?;
                *degree -= 1;
                if *degree == 0 {
                    ready.insert(*child);
                }
            }
        }
    }
    if processed != graph.len() {
        return Err(Error::GraphCycle);
    }
    Ok((
        halfway[0]
            .or(halfway[1])
            .map(|(_, _, id)| id)
            .or(best.map(|(_, _, _, id)| id.0)),
        graph.len() + 2 * edge_count + work,
    ))
}

struct Mutation {
    name: Vec<u8>,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
}

struct Plan {
    old: Head,
    old_id: Oid,
    target: Head,
    target_id: Oid,
    changes: Vec<Mutation>,
}

impl Plan {
    fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = b"rgit-bisect-v1\n".to_vec();
        for field in [
            self.old.encode()?,
            self.old_id.to_hex()?,
            self.target.encode()?,
            self.target_id.to_hex()?,
        ] {
            field_write(&mut out, Some(&field))?;
        }
        for edit in &self.changes {
            field_write(&mut out, Some(&edit.name))?;
            field_write(&mut out, edit.before.as_deref())?;
            field_write(&mut out, edit.after.as_deref())?;
        }
        if out.len() > JOURNAL_LIMIT {
            return Err(malformed());
        }
        Ok(out)
    }

    fn decode(bytes: &[u8], hash: HashKind) -> Result<Self, Error> {
        let mut fields = bytes
            .strip_prefix(b"rgit-bisect-v1\n")
            .ok_or_else(malformed)?;
        let mut head = || -> Result<(Head, Oid), Error> {
            let head = field_read(&mut fields)?.ok_or_else(malformed)?;
            let id = parse_oid(hash, field_read(&mut fields)?.ok_or_else(malformed)?)?;
            let head = if let Some(branch) = head
                .strip_prefix(b"ref: ")
                .and_then(|bytes| bytes.strip_suffix(b"\n"))
            {
                validate_branch_ref(branch)?;
                Head::Branch(branch.to_vec())
            } else if head == direct(id)? {
                Head::Detached(id)
            } else {
                return Err(malformed());
            };
            Ok((head, id))
        };
        let (old, old_id) = head()?;
        let (target, target_id) = head()?;
        let mut changes = Vec::new();
        let mut seen = HashSet::new();
        while !fields.is_empty() {
            let name = field_read(&mut fields)?.ok_or_else(malformed)?;
            if !(matches!(
                name,
                START
                    | LOG
                    | NAMES
                    | TERMS
                    | EXPECTED
                    | TABLE_EXPECTED
                    | ANCESTORS
                    | HEAD_LOG
                    | FIRST_PARENT
                    | BISECT_HEAD
                    | TABLE_BISECT_HEAD
            ) || (name.starts_with(b"refs/bisect/")
                && rgit_kernel::refname::validate_refname(name).is_ok()
                && rgit_kernel::path::validate_path(name).is_ok()))
                || !seen.insert(name)
            {
                return Err(malformed());
            }
            let before = field_read(&mut fields)?.map(<[u8]>::to_vec);
            let after = field_read(&mut fields)?.map(<[u8]>::to_vec);
            changes.push(Mutation {
                name: name.to_vec(),
                before,
                after,
            });
        }
        Ok(Self {
            old,
            old_id,
            target,
            target_id,
            changes,
        })
    }
}

fn field_write(out: &mut Vec<u8>, value: Option<&[u8]>) -> Result<(), Error> {
    if let Some(value) = value {
        if value.len() > LIMIT {
            return Err(malformed());
        }
        out.extend_from_slice(&(value.len() as u32).to_be_bytes());
        out.extend_from_slice(value);
    } else {
        out.extend_from_slice(&u32::MAX.to_be_bytes());
    }
    Ok(())
}

fn field_read<'a>(data: &mut &'a [u8]) -> Result<Option<&'a [u8]>, Error> {
    let (size, rest) = data.split_at_checked(4).ok_or_else(malformed)?;
    let len = u32::from_be_bytes(size.try_into().map_err(|_| malformed())?);
    if len == u32::MAX {
        *data = rest;
        return Ok(None);
    }
    if len as usize > LIMIT {
        return Err(malformed());
    }
    let (value, rest) = rest.split_at_checked(len as usize).ok_or_else(malformed)?;
    *data = rest;
    Ok(Some(value))
}

fn validate_branch_ref(name: &[u8]) -> Result<(), Error> {
    if !name.starts_with(b"refs/heads/") || rgit_kernel::refname::validate_refname(name).is_err() {
        return Err(Error::InvalidRefName(name.to_vec()));
    }
    rgit_kernel::path::validate_path(name)?;
    Ok(())
}

fn validate_term(term: &[u8]) -> Result<(), Error> {
    let name = [REFS, b"/", term].concat();
    if term.is_empty()
        || term.starts_with(b"-")
        || matches!(
            term,
            b"start"
                | b"skip"
                | b"reset"
                | b"terms"
                | b"log"
                | b"run"
                | b"next"
                | b"replay"
                | b"visualize"
                | b"view"
                | b"help"
        )
        || rgit_kernel::refname::validate_refname(&name).is_err()
    {
        return Err(Error::InvalidRefName(name));
    }
    rgit_kernel::path::validate_path(&name)?;
    Ok(())
}

fn shell_quote(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
    if bytes.iter().any(|byte| b"\0\r\n".contains(byte)) {
        return Err(malformed());
    }
    out.push(b'\'');
    for &byte in bytes {
        if byte == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(byte);
        }
    }
    out.push(b'\'');
    Ok(())
}

fn malformed() -> Error {
    store_corrupt("Malformed bisect session")
}

fn conflict(name: &[u8]) -> Error {
    WorkflowError::Conflict(name.to_vec()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: usize) -> ObjectId {
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&(n as u64).to_be_bytes());
        ObjectId::Sha256(bytes)
    }

    #[test]
    fn midpoint_matches_transitive_closure_for_every_five_node_dag() -> Result<(), Error> {
        const N: usize = 5;
        let edges: Vec<_> = (0..N)
            .flat_map(|child| (0..child).map(move |parent| (child, parent)))
            .collect();
        for bits in 0..(1 << edges.len()) {
            let mut graph: Graph = (0..N).map(|node| (id(node), Vec::new())).collect();
            let mut reachable = [[false; N]; N];
            for (node, row) in reachable.iter_mut().enumerate() {
                row[node] = true;
            }
            for (i, &(child, parent)) in edges.iter().enumerate() {
                if bits & (1 << i) != 0 {
                    graph
                        .get_mut(&id(child))
                        .ok_or_else(malformed)?
                        .push(id(parent));
                    reachable[child][parent] = true;
                }
            }
            for via in 0..N {
                for child in 0..N {
                    for parent in 0..N {
                        reachable[child][parent] |= reachable[child][via] && reachable[via][parent];
                    }
                }
            }
            for (excluded, counted) in [
                (0, 0b11111),
                (1, 0b11111),
                (0b10101, 0b11111),
                (0b11111, 0b11111),
                (0, 0b01011),
                (0b00010, 0b11010),
            ] {
                let skip: HashSet<_> = (0..N)
                    .filter(|&node| excluded & (1 << node) != 0)
                    .map(id)
                    .collect();
                let interesting: HashSet<_> = (0..N)
                    .filter(|&node| counted & (1 << node) != 0)
                    .map(id)
                    .collect();
                let total = interesting.len();
                let weight = |row: &[bool; N]| {
                    (0..N)
                        .filter(|&other| row[other] && counted & (1 << other) != 0)
                        .count()
                };
                let eligible: Vec<_> = (0..N)
                    .filter(|&node| excluded & (1 << node) == 0 && counted & (1 << node) != 0)
                    .map(|node| (node, weight(&reachable[node])))
                    .collect();
                let halfway = |merges: bool| {
                    eligible
                        .iter()
                        .filter(|&&(node, w)| {
                            let parents = graph[&id(node)].len();
                            parents > 0 && (parents > 1) == merges && (2 * w).abs_diff(total) <= 1
                        })
                        .min_by_key(|&&(node, w)| (w, node))
                };
                let best = eligible.iter().max_by_key(|&&(node, w)| {
                    (
                        w.min(total - w),
                        std::cmp::Reverse(w),
                        std::cmp::Reverse(node),
                    )
                });
                let expected = halfway(true)
                    .or(halfway(false))
                    .or(best)
                    .map(|&(node, _)| id(node));
                let chosen = if counted == 0b11111 {
                    midpoint(&graph, &skip, None, &HashMap::new())?.0
                } else {
                    midpoint(&graph, &skip, Some(&interesting), &HashMap::new())?.0
                };
                assert_eq!(
                    chosen, expected,
                    "DAG edge mask {bits:010b}, skipped {excluded:05b}, counted {counted:05b}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn midpoint_work_scales_linearly_on_single_parent_history() -> Result<(), Error> {
        for len in [512, 1024, 2048] {
            let graph = (0..len)
                .map(|i| (id(i), if i == 0 { vec![] } else { vec![id(i - 1)] }))
                .collect();
            assert_eq!(
                midpoint(&graph, &HashSet::new(), None, &HashMap::new())?,
                (Some(id(len / 2 - 1)), 3 * len - 2)
            );
        }
        Ok(())
    }
}
