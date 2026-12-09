//! Linear replay selection and the private, per-worktree integration journal.

use rgit_kernel::oid::{HashKind, Oid};

use crate::{Error, fsx::Anchor, store::odb::ObjectDatabase};

use super::{
    branch::{Head, WorkflowError, headers, parse_oid, read, read_commit},
    merge::HistoryKind,
};

pub(super) const JOURNAL: &[u8] = b"rgit-integration";
pub(super) const LIMIT: usize = 8 * 1024 * 1024;
const MAX_COMMITS: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Ready,
    Applying(Oid),
    Stopped(Oid),
    Publishing { worktree: Oid, result: Oid },
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum ReplayAction {
    Pick,
    Fixup,
    Squash,
}

impl ReplayAction {
    pub fn command(self) -> &'static [u8] {
        match self {
            Self::Pick => b"pick",
            Self::Fixup => b"fixup",
            Self::Squash => b"squash",
        }
    }

    fn encode(self) -> u8 {
        match self {
            Self::Pick => b'p',
            Self::Fixup => b'f',
            Self::Squash => b's',
        }
    }

    fn decode(value: u8) -> Result<Self, Error> {
        match value {
            b'p' => Ok(Self::Pick),
            b'f' => Ok(Self::Fixup),
            b's' => Ok(Self::Squash),
            _ => Err(WorkflowError::Malformed("autosquash action").into()),
        }
    }
}

pub(super) struct State {
    pub kind: HistoryKind,
    pub original_head: Head,
    pub original: Oid,
    pub current: Oid,
    pub onto: Option<Oid>,
    pub todo: Vec<Oid>,
    pub actions: Vec<ReplayAction>,
    pub position: usize,
    pub phase: Phase,
    pub fast_forward: bool,
    pub no_fast_forward: bool,
    pub label: Vec<u8>,
    pub message: Vec<u8>,
}

impl State {
    pub fn load(git: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        read(git, JOURNAL, LIMIT)?
            .map(|raw| Self::decode(&raw, hash))
            .transpose()
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut raw = if self.actions.is_empty() {
            b"rgit integration 1\n".to_vec()
        } else {
            b"rgit integration 2\n".to_vec()
        };
        raw.extend_from_slice(self.kind.name());
        raw.push(b'\n');
        raw.extend_from_slice(&self.original_head.encode()?);
        for id in [Some(self.original), Some(self.current), self.onto] {
            raw.extend_from_slice(&hex(id)?);
            raw.push(b'\n');
        }
        raw.extend_from_slice(
            format!(
                "{} {} {}\n",
                self.position,
                self.todo.len(),
                u8::from(self.fast_forward) + 2 * u8::from(self.no_fast_forward)
            )
            .as_bytes(),
        );
        let (phase, tree, result) = match self.phase {
            Phase::Ready => (b"ready".as_slice(), None, None),
            Phase::Applying(tree) => (b"applying".as_slice(), Some(tree), None),
            Phase::Stopped(tree) => (b"stopped".as_slice(), Some(tree), None),
            Phase::Publishing { worktree, result } => {
                (b"publishing".as_slice(), Some(worktree), Some(result))
            }
        };
        for field in [phase, &hex(tree)?, &hex(result)?] {
            raw.extend_from_slice(field);
            raw.push(b'\n');
        }
        for &id in &self.todo {
            raw.extend_from_slice(&id.to_hex()?);
            raw.push(b'\n');
        }
        if !self.actions.is_empty() {
            raw.extend(self.actions.iter().map(|action| action.encode()));
            raw.push(b'\n');
        }
        raw.extend_from_slice(&self.label);
        raw.push(b'\n');
        raw.extend_from_slice(&self.message);
        if raw.len() > LIMIT || self.todo.len() > MAX_COMMITS {
            return Err(WorkflowError::Limit("integration journal").into());
        }
        Ok(raw)
    }

    fn decode(raw: &[u8], hash: HashKind) -> Result<Self, Error> {
        let invalid = || WorkflowError::Malformed("integration journal");
        let mut chunks = raw.split(|&byte| byte == b'\n');
        let autosquash = match chunks.next() {
            Some(b"rgit integration 1") => false,
            Some(b"rgit integration 2") => true,
            _ => return Err(invalid().into()),
        };
        let kind = HistoryKind::parse(chunks.next().ok_or_else(invalid)?).ok_or_else(invalid)?;
        let head = chunks.next().ok_or_else(invalid)?;
        let original_head = match head.strip_prefix(b"ref: ") {
            Some(name) if name.starts_with(b"refs/heads/") => {
                rgit_kernel::refname::validate_refname(name)?;
                Head::Branch(name.to_vec())
            }
            Some(_) => return Err(invalid().into()),
            None => Head::Detached(parse_oid(hash, head)?),
        };
        let mut id = || parse_oid(hash, chunks.next().ok_or_else(invalid)?);
        let original = id()?;
        let current = id()?;
        let onto = optional_oid(hash, chunks.next().ok_or_else(invalid)?)?;
        let mut fields = chunks
            .next()
            .ok_or_else(invalid)?
            .split(|&byte| byte == b' ');
        let position = number(fields.next().ok_or_else(invalid)?)?;
        let count = number(fields.next().ok_or_else(invalid)?)?;
        let (fast_forward, no_fast_forward) = match fields.next() {
            Some(b"0") => (false, false),
            Some(b"1") => (true, false),
            Some(b"2") => (false, true),
            _ => return Err(invalid().into()),
        };
        if count > MAX_COMMITS || position > count || fields.next().is_some() {
            return Err(invalid().into());
        }
        let phase = chunks.next().ok_or_else(invalid)?;
        let tree = optional_oid(hash, chunks.next().ok_or_else(invalid)?)?;
        let result = optional_oid(hash, chunks.next().ok_or_else(invalid)?)?;
        let phase = match (phase, tree, result) {
            (b"ready", None, None) => Phase::Ready,
            (b"applying", Some(tree), None) => Phase::Applying(tree),
            (b"stopped", Some(tree), None) => Phase::Stopped(tree),
            (b"publishing", Some(worktree), Some(result)) => Phase::Publishing { worktree, result },
            _ => return Err(invalid().into()),
        };
        let mut todo = Vec::with_capacity(count);
        for _ in 0..count {
            todo.push(parse_oid(hash, chunks.next().ok_or_else(invalid)?)?);
        }
        let actions = if autosquash {
            let raw = chunks.next().ok_or_else(invalid)?;
            if kind != HistoryKind::Rebase || raw.len() != count || !raw.starts_with(b"pp") {
                return Err(invalid().into());
            }
            raw.iter()
                .copied()
                .map(ReplayAction::decode)
                .collect::<Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        let label = chunks.next().ok_or_else(invalid)?.to_vec();
        let message = chunks.collect::<Vec<_>>().join(&b'\n');
        if (kind == HistoryKind::Rebase) != onto.is_some()
            || (kind == HistoryKind::Merge && count != 1)
            || (position == count && phase != Phase::Ready)
        {
            return Err(invalid().into());
        }
        Ok(Self {
            kind,
            original_head,
            original,
            current,
            onto,
            todo,
            actions,
            position,
            phase,
            fast_forward,
            no_fast_forward,
            label,
            message,
        })
    }
}

fn hex(id: Option<Oid>) -> Result<Vec<u8>, Error> {
    Ok(id.map(|id| id.to_hex()).transpose()?.unwrap_or_default())
}

fn optional_oid(hash: HashKind, value: &[u8]) -> Result<Option<Oid>, Error> {
    if value.is_empty() {
        return Ok(None);
    }
    Ok(Some(parse_oid(hash, value)?))
}

fn number(value: &[u8]) -> Result<usize, Error> {
    std::str::from_utf8(value)
        .map_err(super::branch::boxed)?
        .parse()
        .map_err(super::branch::boxed)
}

pub(super) fn linear_commits(
    db: &ObjectDatabase,
    mut commit: Oid,
    base: Option<Oid>,
) -> Result<Vec<Oid>, Error> {
    let mut commits = Vec::new();
    while Some(commit) != base {
        if commits.len() == MAX_COMMITS {
            return Err(WorkflowError::Limit("replay commits").into());
        }
        commits.push(commit);
        match single_parent(db, commit)? {
            Some(parent) => commit = parent,
            None if base.is_none() => break,
            None => return Err(WorkflowError::Malformed("linear replay base").into()),
        }
    }
    commits.reverse();
    Ok(commits)
}

pub(super) fn single_parent(db: &ObjectDatabase, commit: Oid) -> Result<Option<Oid>, Error> {
    let object = read_commit(db, commit)?;
    let mut parents = headers(&object.data, b"parent ");
    let parent = parents
        .next()
        .map(|id| parse_oid(commit.kind(), id))
        .transpose()?;
    if parents.next().is_some() {
        return Err(Error::UnsupportedCapability("replaying a merge commit"));
    }
    Ok(parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autosquash_journal_validates_version_actions_and_replay_bounds() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let old = match hash {
                HashKind::Sha1 => Oid::Sha1([1; 20]),
                HashKind::Sha256 => Oid::Sha256([1; 32]),
            };
            let new = match hash {
                HashKind::Sha1 => Oid::Sha1([2; 20]),
                HashKind::Sha256 => Oid::Sha256([2; 32]),
            };
            let mut state = State {
                kind: HistoryKind::Rebase,
                original_head: Head::Detached(old),
                original: old,
                current: new,
                onto: Some(new),
                todo: vec![new, old, new],
                position: 2,
                phase: Phase::Publishing {
                    worktree: new,
                    result: old,
                },
                fast_forward: false,
                no_fast_forward: false,
                actions: Vec::new(),
                label: Vec::new(),
                message: Vec::new(),
            };
            let prior = state.encode()?;
            assert!(prior.starts_with(b"rgit integration 1\n"));
            assert!(State::decode(&prior, hash)?.actions.is_empty());

            state.actions = vec![ReplayAction::Pick, ReplayAction::Pick, ReplayAction::Fixup];
            let encoded = state.encode()?;
            let mut lines = encoded.split(|&b| b == b'\n').collect::<Vec<_>>();
            let index = lines
                .iter()
                .position(|row| *row == b"ppf")
                .ok_or(WorkflowError::Malformed("test action record"))?;
            for first in [b'p', b'f', b's', b'?'] {
                for second in [b'p', b'f', b's', b'?'] {
                    for third in [b'p', b'f', b's', b'?'] {
                        let actions = [first, second, third];
                        let mut candidate = lines.clone();
                        candidate[index] = &actions;
                        let raw = candidate.join(&b'\n');
                        let valid = first == b'p' && second == b'p' && third != b'?';
                        assert_eq!(State::decode(&raw, hash).is_ok(), valid, "{actions:?}");
                    }
                }
            }
            for actions in [b"".as_slice(), b"pp", b"ppf\r", b"ppff"] {
                lines[index] = actions;
                assert!(State::decode(&lines.join(&b'\n'), hash).is_err());
            }
            state.position = state.todo.len();
            assert!(State::decode(&state.encode()?, hash).is_err());
        }
        Ok(())
    }
}
