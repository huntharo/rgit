//! Bisect sessions and an idempotent checkout/publication journal.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    io::{self, Write},
};

use rgit_kernel::{
    oid::{HashKind, ObjectKind, Oid},
    reftable::log_key,
};

use crate::{
    Error, GraphLimits, ObjectId, Repository, UntrackedMode,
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
    switch::{Checkout, IndexSnapshot, Tree, check_content, indexed, tree_index, validate_names},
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
    Testing { id: ObjectId, subject: Vec<u8> },
    Found { id: ObjectId, subject: Vec<u8> },
    Ambiguous(Vec<ObjectId>),
    Stopped(i32),
    Reset,
    Recovered,
}

impl Repository {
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
        self.bisect_checked(action, None)
    }

    pub fn bisect_run(&self, runner: &mut impl BisectRunner) -> Result<BisectOutcome, Error> {
        let local = self.bisect_repository()?;
        let db = local.store.object_database().map_err(boxed)?;
        let bisect = Bisect {
            local: &local,
            db: &db,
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
            let outcome = bisect.select(&marks, &terms)?;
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
            verify_candidate(&local, id)?;
            // A test that leaves build output behind keeps bisecting.
            if !self.status(UntrackedMode::None)?.is_empty() {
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
            )?;
            if !matches!(outcome, BisectOutcome::Testing { .. }) {
                return Ok(outcome);
            }
        }
    }

    fn bisect_checked(
        &self,
        action: BisectAction<'_>,
        candidate: Option<CandidateSnapshot<'_>>,
    ) -> Result<BisectOutcome, Error> {
        let local = self.bisect_repository()?;
        let db = local.store.object_database().map_err(boxed)?;
        let bisect = Bisect {
            local: &local,
            db: &db,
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
        if let Some(CandidateSnapshot { id, terms, marks }) = candidate {
            verify_candidate(&local, id)?;
            if &self.bisect_terms()? != terms || &bisect.read_marks(terms)? != marks {
                return Err(conflict(TERMS));
            }
        }

        // Untracked files never block bisect (PWR-504): the checkout below
        // refuses only untracked files it would overwrite, as Git does.
        if !self.status(UntrackedMode::None)?.is_empty() {
            return Err(Error::UnsupportedCapability(
                "bisect requires a clean worktree and index",
            ));
        }
        let old = local.head()?;
        let old_id = local
            .head_oid(&old)?
            .ok_or(Error::UnsupportedHistory("bisect from unborn HEAD"))?;
        let (plan, outcome) = bisect.plan(action, old, old_id)?;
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
        if super::merge::integration_in_progress(&local.git, local.hash())? {
            return Err(Error::UnsupportedCapability(
                "in-progress history integration",
            ));
        }
        for name in [
            b"MERGE_HEAD".as_slice(),
            b"CHERRY_PICK_HEAD",
            b"REVERT_HEAD",
            b"rebase-apply",
            b"rebase-merge",
            b"sequencer",
            BISECT_HEAD,
        ] {
            if local.git.lstat(name)?.is_some() {
                return Err(Error::UnsupportedCapability(
                    "in-progress operation or no-checkout bisect",
                ));
            }
        }
        if let Some(stack) = local.store.transport_reftable()?
            && stack.reference(BISECT_HEAD).map_err(boxed)?.is_some()
        {
            return Err(Error::UnsupportedCapability("no-checkout bisect"));
        }
        Ok(local)
    }
}

fn verify_candidate(local: &LocalRepository, id: Oid) -> Result<(), Error> {
    if local.head()? != Head::Detached(id)
        || read_expected(local)?.as_deref() != Some(direct(id)?.as_slice())
    {
        return Err(conflict(EXPECTED));
    }
    Ok(())
}

fn table_expected(stack: &reftable::Stack, hash: HashKind) -> Result<Option<Vec<u8>>, Error> {
    match stack.reference(EXPECTED).map_err(boxed)? {
        Some(RefValue::Direct(bytes)) => Ok(Some(direct(Oid::from_bytes(hash, &bytes)?)?)),
        None => Ok(None),
        _ => Err(malformed()),
    }
}

fn read_expected(local: &LocalRepository) -> Result<Option<Vec<u8>>, Error> {
    if let Some(stack) = local.store.transport_reftable()? {
        if stack.reference(BISECT_HEAD).map_err(boxed)?.is_some() {
            return Err(Error::UnsupportedCapability("no-checkout bisect"));
        }
        if let Some(expected) = table_expected(&stack, local.hash())? {
            return Ok(Some(expected));
        }
    }
    if local.git.lstat(BISECT_HEAD)?.is_some() {
        return Err(Error::UnsupportedCapability("no-checkout bisect"));
    }
    read(&local.git, EXPECTED, LIMIT)
}

struct Bisect<'a> {
    local: &'a LocalRepository,
    db: &'a ObjectDatabase,
}

impl Bisect<'_> {
    fn plan(
        &self,
        action: BisectAction<'_>,
        old: Head,
        old_id: Oid,
    ) -> Result<(Plan, BisectOutcome), Error> {
        let git = &self.local.git;
        let mut observed = BTreeMap::new();
        for name in [START, NAMES, LOG, TERMS, EXPECTED, ANCESTORS] {
            observed.insert(name.to_vec(), read(git, name, LIMIT)?);
        }
        let expected = if let Some(stack) = self.local.store.transport_reftable()? {
            observed.insert(
                TABLE_EXPECTED.to_vec(),
                table_expected(&stack, self.local.hash())?,
            );
            TABLE_EXPECTED
        } else {
            EXPECTED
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
        let mut log = observed[LOG].clone().unwrap_or_default();
        let mut starting = false;
        let mut edits = BTreeMap::new();
        let outcome = if let BisectAction::Reset(revision) = action {
            if let Some(start) = start {
                self.validate_session(Some(start), observed[NAMES].as_deref())?;
                target = match revision {
                    Some(revision) => Head::Detached(self.local.resolve_commit(revision)?),
                    None => self.start_head(start)?,
                };
                target_id = self
                    .local
                    .head_oid(&target)?
                    .ok_or(Error::UnsupportedHistory("bisect start branch is missing"))?;
            } else if revision.is_some() {
                return Err(Error::UnsupportedCapability("no bisect session"));
            }
            for value in next.values_mut() {
                *value = None;
            }
            edits.extend(marks.keys().map(|name| (name.clone(), None)));
            BisectOutcome::Reset
        } else {
            match action {
                BisectAction::Start(revisions) | BisectAction::StartWithTerms(revisions, _) => {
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
                    next.insert(START.to_vec(), Some([name.as_slice(), b"\n"].concat()));
                    next.insert(NAMES.to_vec(), Some(b"\n".to_vec()));
                    if let BisectAction::StartWithTerms(_, custom) = action {
                        terms = custom.clone();
                    }
                    if !revisions.is_empty() || matches!(action, BisectAction::StartWithTerms(..)) {
                        next.insert(TERMS.to_vec(), Some(terms.encode()));
                    }
                    log.clear();
                    for (i, revision) in revisions.iter().enumerate() {
                        let mark = if i == 0 {
                            BisectMark::Bad
                        } else {
                            BisectMark::Good
                        };
                        let id = self.local.resolve_commit(revision)?;
                        self.record(&terms, mark, id, &mut log, &mut edits)?;
                    }
                    log.extend_from_slice(b"git bisect start");
                    if matches!(action, BisectAction::StartWithTerms(..)) {
                        for (flag, term) in [
                            (b"--term-old=".as_slice(), terms.old()),
                            (b"--term-new=", terms.new_term()),
                        ] {
                            log.push(b' ');
                            shell_quote(&mut log, &[flag, term].concat())?;
                        }
                    }
                    for revision in revisions {
                        log.push(b' ');
                        shell_quote(&mut log, revision)?;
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
                    let id = revision
                        .map(|rev| self.local.resolve_commit(rev))
                        .transpose()?
                        .unwrap_or(old_id);
                    self.record(&terms, mark, id, &mut log, &mut edits)?;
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
            let result = self.select(&current, &terms)?;
            match &result {
                BisectOutcome::Testing { id, .. } => {
                    target = Head::Detached(id.oid());
                    target_id = id.oid();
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
                BisectOutcome::Ambiguous(_) | BisectOutcome::Waiting => {}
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
        &self,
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
        log.extend_from_slice(&self.subject(id)?);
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
                    _ => return Err(malformed()),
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
        if names.is_some_and(|names| !names.trim_ascii().is_empty()) {
            return Err(Error::UnsupportedCapability("bisect path limits"));
        }
        Ok(())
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

    fn subject(&self, id: Oid) -> Result<Vec<u8>, Error> {
        let object = self.db.read(id)?;
        if object.kind != ObjectKind::Commit {
            return Err(malformed());
        }
        Ok(subject(crate::log_show::split_message(&object.data)?.1))
    }

    fn select(
        &self,
        marks: &BTreeMap<Vec<u8>, Oid>,
        terms: &BisectTerms,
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
        let excluded = graph(&mut reader, good, &HashMap::new())?;
        if excluded.contains_key(&bad) {
            return Err(Error::UnsupportedHistory(
                "bad commit is an ancestor of a good commit",
            ));
        }
        let range = graph(&mut reader, vec![bad], &excluded)?;
        let (best, _) = midpoint(&range, &skips)?;
        if let Some(best) = best.filter(|&id| id != bad) {
            return Ok(BisectOutcome::Testing {
                id: best,
                subject: self.subject(best.oid())?,
            });
        }
        if range.len() == 1 && !skips.contains(&bad) {
            return Ok(BisectOutcome::Found {
                id: bad,
                subject: self.subject(bad.oid())?,
            });
        }
        let mut possible: Vec<_> = range.keys().copied().collect();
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
                        _ => None,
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

    fn apply(&self, plan: &Plan, recovery: bool, guard: &LockFile<'_>) -> Result<(), Error> {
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
        let old = local.tree(Some(plan.old_id))?;
        let target = local.tree(Some(plan.target_id))?;
        let staged = indexed(&snapshot.decode(local)?.entries)?;
        if !(staged == old || recovery && staged == target) {
            return Err(conflict(b"index"));
        }
        let changed: BTreeSet<_> = old
            .keys()
            .chain(target.keys())
            .filter(|path| old.get(*path) != target.get(*path))
            .cloned()
            .collect();
        validate_names(local, target.keys().map(Vec::as_slice))?;
        let checkout = if recovery {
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
                    if old.contains_key(path) && target.contains_key(path) {
                        return Err(conflict(path));
                    }
                    continue;
                }
                let mut matched = false;
                for leaf in [old.get(path), target.get(path)].into_iter().flatten() {
                    if check_content(wt, path, *leaf, self.db, trust_mode)? {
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
            let mut checkout =
                Checkout::new(local, Some(wt), &old, &target, &changed, true, self.db)?;
            checkout.require_clean_tree(self.local, wt, &old, self.db)?;
            checkout.refuse_untracked_overwrites(&old)?;
            checkout
        };
        let mut journal = LockFile::acquire_at(git, JOURNAL)?;
        let already = read(git, JOURNAL, JOURNAL_LIMIT)?;
        if already.is_some() != recovery
            || (recovery && already.as_deref() != Some(&plan.encode()?))
        {
            return Err(conflict(JOURNAL));
        }
        let stack = local.store.transport_reftable()?;
        if stack.is_none() && plan.changes.iter().any(|edit| edit.name == TABLE_EXPECTED) {
            return Err(malformed());
        }
        let mut head_lock = LockFile::acquire_at(git, HEAD)?;
        let mut index_lock = LockFile::acquire_at(git, b"index")?;
        let _packed = LockFile::acquire_at(&local.common, b"packed-refs")?;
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
                branch_guards.push(LockFile::acquire_at(&local.common, branch)?);
            }
        }
        let mut busy = BTreeMap::new();
        for name in [START, NAMES, LOG, TERMS, EXPECTED, ANCESTORS] {
            busy.insert(name.to_vec(), LockFile::acquire_at(git, name)?);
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
        for edit in &plan.changes {
            let table_edit = stack.is_some() && is_table_edit(&edit.name);
            if !table_edit {
                if !busy.contains_key(&edit.name) {
                    busy.insert(edit.name.clone(), LockFile::acquire_at(git, &edit.name)?);
                }
                let actual = read(git, &edit.name, LIMIT)?;
                if actual != edit.before && !(recovery && actual == edit.after) {
                    return Err(conflict(&edit.name));
                }
            }
            if let Some(after) = edit.after.as_ref().filter(|_| edit.before != edit.after) {
                if edit.name.starts_with(b"refs/bisect/") || edit.name == TABLE_EXPECTED {
                    let object = parse_oid(local.hash(), after.trim_ascii_end())?;
                    if object.as_bytes().iter().all(|&byte| byte == 0)
                        || self.db.read(object)?.kind != ObjectKind::Commit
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
        checkout.confirm(wt)?;
        guard.confirm_ownership()?;
        if checkout_needed {
            local.sync_object(plan.target_id)?;
            if stack.is_none() {
                head_lock.write_all(&plan.target.encode()?)?;
                head_lock.sync_content()?;
            }
            index_lock.write_all(&tree_index(local, snapshot.bytes(), &target)?)?;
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
            if checkout_needed {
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
        git.sync()
    }
}

fn is_table_edit(name: &[u8]) -> bool {
    matches!(name, HEAD_LOG | TABLE_EXPECTED) || name.starts_with(b"refs/bisect/")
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
            git.sub(parent)?.sync()
        } else {
            git.sync()
        }
    }
}

type Graph = HashMap<ObjectId, Vec<ObjectId>>;

fn graph(
    reader: &mut ReadSession<&ObjectDatabase>,
    mut pending: Vec<ObjectId>,
    exclude: &Graph,
) -> Result<Graph, Error> {
    let mut graph = HashMap::new();
    let mut links = 0;
    while let Some(id) = pending.pop() {
        if exclude.contains_key(&id) || graph.contains_key(&id) {
            continue;
        }
        let object = reader.read(id.oid())?;
        if object.kind != ObjectKind::Commit {
            return Err(malformed());
        }
        let parents = commit_parents(&object.data, id.kind())?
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
    Ok(graph)
}

/// Count unique ancestors including the commit itself. Linear chains and
/// single-parent branches reuse the parent's count. Merge nodes walk the union.
fn midpoint(graph: &Graph, skip: &HashSet<ObjectId>) -> Result<(Option<ObjectId>, usize), Error> {
    let mut children = HashMap::<ObjectId, Vec<ObjectId>>::new();
    let mut indegree = HashMap::new();
    let mut ready = VecDeque::new();
    let mut edge_count = 0usize;
    for (&id, parents) in graph {
        edge_count += parents.len();
        for &parent in parents {
            children.entry(parent).or_default().push(id);
        }
        indegree.insert(id, parents.len());
        if parents.is_empty() {
            ready.push_back(id);
        }
    }
    let mut counts = HashMap::new();
    let mut best = None;
    let mut visited = HashSet::new();
    let mut pending = Vec::new();
    let mut work = 0usize;
    while let Some(id) = ready.pop_front() {
        let count = match graph[&id].as_slice() {
            [] => 1,
            [parent] => 1 + counts[parent],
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
                visited.len()
            }
        };
        counts.insert(id, count);
        if !skip.contains(&id) {
            let key = (
                count.min(graph.len() - count),
                std::cmp::Reverse(count),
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
                    ready.push_back(*child);
                }
            }
        }
    }
    if counts.len() != graph.len() {
        return Err(Error::GraphCycle);
    }
    Ok((
        best.map(|(_, _, id)| id.0),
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
                START | LOG | NAMES | TERMS | EXPECTED | TABLE_EXPECTED | ANCESTORS | HEAD_LOG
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
            for excluded in [0, 1, 0b10101, 0b11111] {
                let skip: HashSet<_> = (0..N)
                    .filter(|&node| excluded & (1 << node) != 0)
                    .map(id)
                    .collect();
                let mut options: Vec<_> = reachable
                    .iter()
                    .enumerate()
                    .filter(|(node, _)| excluded & (1 << node) == 0)
                    .map(|(node, row)| {
                        let ancestors = row.iter().filter(|&&connected| connected).count();
                        (N - ancestors.min(N - ancestors), ancestors, node)
                    })
                    .collect();
                options.sort_unstable();
                assert_eq!(
                    midpoint(&graph, &skip)?.0,
                    options.first().map(|(_, _, node)| id(*node)),
                    "DAG edge mask {bits:010b}, skipped {excluded:05b}"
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
                midpoint(&graph, &HashSet::new())?,
                (Some(id(len / 2 - 1)), 3 * len - 2)
            );
        }
        Ok(())
    }
}
