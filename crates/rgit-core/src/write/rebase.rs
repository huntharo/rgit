//! Linear replay selection and the private, per-worktree integration journal.

use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::oid::{HashKind, Oid};

use crate::{Error, fsx::Anchor, store::odb::ObjectDatabase};

use super::{
    branch::{Head, WorkflowError, headers, parse_oid, read, read_commit},
    merge::{EmptyMode, HistoryKind, StrategyOptions},
};

pub mod interactive;
use interactive::{Interactive, Pause};

pub(super) const JOURNAL: &[u8] = b"rgit-integration";
pub(super) const LIMIT: usize = 8 * 1024 * 1024;
const MAX_COMMITS: usize = 10_000;
const MAX_REF_UPDATES: usize = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Ready,
    Applying(Oid),
    Stopped(Oid),
    MovingPrefix(Oid),
    Publishing { worktree: Oid, result: Oid },
    Paused(Pause),
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum ReplayAction {
    Pick,
    Reword,
    Edit,
    Fixup,
    FixupEdit,
    FixupReplace,
    Squash,
    Drop,
}

impl ReplayAction {
    pub(super) fn folds(self) -> bool {
        matches!(
            self,
            Self::Fixup | Self::FixupEdit | Self::FixupReplace | Self::Squash
        )
    }

    pub fn command(self) -> &'static [u8] {
        match self {
            Self::Pick => b"pick",
            Self::Reword => b"reword",
            Self::Edit => b"edit",
            Self::Fixup => b"fixup",
            Self::FixupEdit => b"fixup -c",
            Self::FixupReplace => b"fixup -C",
            Self::Squash => b"squash",
            Self::Drop => b"drop",
        }
    }

    fn encode(self) -> u8 {
        match self {
            Self::Pick => b'p',
            Self::Reword => b'r',
            Self::Edit => b'e',
            Self::Fixup => b'f',
            Self::FixupEdit => b'c',
            Self::FixupReplace => b'C',
            Self::Squash => b's',
            Self::Drop => b'd',
        }
    }

    fn decode(value: u8) -> Result<Self, Error> {
        match value {
            b'p' => Ok(Self::Pick),
            b'r' => Ok(Self::Reword),
            b'e' => Ok(Self::Edit),
            b'f' => Ok(Self::Fixup),
            b'c' => Ok(Self::FixupEdit),
            b'C' => Ok(Self::FixupReplace),
            b's' => Ok(Self::Squash),
            b'd' => Ok(Self::Drop),
            _ => Err(WorkflowError::Malformed("autosquash action").into()),
        }
    }
}

#[derive(Default)]
pub(super) struct RefUpdates {
    pub(super) names: Vec<Vec<u8>>,
    pub(super) new: Option<Oid>,
}

#[derive(Default)]
pub(super) struct RebaseSettings {
    pub detaching: Option<Head>,
    pub fix_whitespace: bool,
    pub trailers: Vec<Vec<u8>>,
    pub autostash: Option<Oid>,
    pub signed: bool,
    pub subtree: Vec<u8>,
}

impl RebaseSettings {
    fn enabled(&self) -> bool {
        !self.subtree.is_empty()
            || self.signed
            || self.autostash.is_some()
            || !self.trailers.is_empty()
    }

    pub fn decorate(
        &self,
        message: &[u8],
        config: &crate::trailers::Config,
    ) -> Result<Vec<u8>, Error> {
        use crate::trailers::{Addition, Options, interpret};
        let mut options = Options::default();
        for input in &self.trailers {
            if input.is_empty() || input.iter().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
                return Err(WorkflowError::Malformed("rebase trailer").into());
            }
            options.additions.push(Addition {
                input: input.clone(),
                rule: Default::default(),
            });
        }
        interpret(message, &options, config)
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ReplayFlags {
    pub fast_forward: bool,
    pub origin: bool,
    pub signoff: bool,
    pub allow_empty: bool,
    pub signed: bool,
}

pub(super) struct State {
    pub replay: ReplayFlags,
    pub rebase: RebaseSettings,
    pub kind: HistoryKind,
    pub original_head: Head,
    pub original: Oid,
    pub current: Oid,
    pub onto: Option<Oid>,
    pub todo: Vec<Oid>,
    pub actions: Vec<ReplayAction>,
    pub root_replay: bool,
    pub keep_empty: bool,
    pub updates: BTreeMap<Oid, RefUpdates>,
    // One result per completed step, with null for the onto step, a skip,
    // or an empty commit dropped by replay. None denotes a legacy journal.
    pub rewrites: Option<Vec<Option<Oid>>>,
    pub position: usize,
    pub phase: Phase,
    pub fast_forward: bool,
    pub no_fast_forward: bool,
    pub manual_merge_commit: bool,
    pub interactive: Option<Interactive>,
    pub label: Vec<u8>,
    pub message: Vec<u8>,
    /// `-X` options for every content merge of this integration.
    pub strategy: StrategyOptions,
    /// `merge -s ours`: record the merge without changing our tree.
    pub ours_strategy: bool,
    /// `merge --squash`: stage the result and write `SQUASH_MSG` only.
    pub squash: bool,
    /// 1-based parent of each replayed merge (`-m`/`--mainline`).
    pub mainline: Option<u32>,
    /// Apply changes to the index and worktree without committing.
    pub no_commit: bool,
    /// With `no_commit`, the tree staged by the completed steps.
    pub staged: Option<Oid>,
    /// `--empty` for cherry-pick and rebase; None is rgit's default.
    pub empty: Option<EmptyMode>,
}

impl State {
    pub(super) fn ref_updates(&self) -> impl Iterator<Item = (&Vec<u8>, Oid, Option<Oid>)> {
        self.updates
            .iter()
            .flat_map(|(&old, group)| group.names.iter().map(move |name| (name, old, group.new)))
            .chain(self.interactive.iter().flat_map(|interactive| {
                interactive
                    .refs
                    .iter()
                    .map(|(name, update)| (name, update.old, update.new))
            }))
    }

    pub fn load(git: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        read(git, JOURNAL, LIMIT)?
            .map(|raw| Self::decode(&raw, hash))
            .transpose()
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let advanced = self.root_replay
            || self.keep_empty
            || !self.updates.is_empty()
            || self.rewrites.is_some();
        let options = self.mainline.is_some() || self.no_commit;
        if options
            && (!matches!(self.kind, HistoryKind::CherryPick | HistoryKind::Revert)
                || advanced
                || !self.actions.is_empty()
                || self.interactive.is_some()
                || self.mainline == Some(0)
                || (self.staged.is_some() && !self.no_commit))
        {
            return Err(WorkflowError::Malformed("replay options journal").into());
        }
        let mut raw = if options {
            b"rgit integration 7\n".to_vec()
        } else if let Some(interactive) = &self.interactive {
            if interactive.refs.is_empty() {
                b"rgit integration 5\n".to_vec()
            } else {
                b"rgit integration 6\n".to_vec()
            }
        } else if self.rewrites.is_some() {
            b"rgit integration 4\n".to_vec()
        } else if advanced {
            b"rgit integration 3\n".to_vec()
        } else if self.actions.is_empty() {
            b"rgit integration 1\n".to_vec()
        } else {
            b"rgit integration 2\n".to_vec()
        };
        let mut tokens = self.strategy.tokens();
        if self.replay.fast_forward {
            tokens.push(b"pick-ff");
        }
        if self.rebase.fix_whitespace {
            tokens.push(b"fix-whitespace");
        }
        if self.replay.origin {
            tokens.push(b"record-origin");
        }
        if self.replay.signoff {
            tokens.push(b"signoff");
        }
        if self.replay.allow_empty {
            tokens.push(b"allow-empty");
        }
        if self.replay.signed {
            tokens.push(b"signed-replay");
        }
        if self.ours_strategy {
            tokens.push(b"strategy-ours");
        }
        if self.squash {
            tokens.push(b"squash");
        }
        if let Some(mode) = self.empty {
            if !matches!(self.kind, HistoryKind::CherryPick | HistoryKind::Rebase) {
                return Err(WorkflowError::Malformed("empty mode journal").into());
            }
            tokens.push(mode.token());
        }
        if self.rebase.enabled() {
            if self.kind != HistoryKind::Rebase || self.rewrites.is_none() {
                return Err(WorkflowError::Malformed("rebase settings").into());
            }
            tokens.push(b"rebase-settings");
        }
        if !tokens.is_empty() {
            raw.pop();
            raw.extend_from_slice(b" options=");
            raw.extend_from_slice(&tokens.join(&b',')[..]);
            raw.push(b'\n');
        }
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
                u8::from(self.fast_forward)
                    + 2 * u8::from(self.no_fast_forward)
                    + 4 * u8::from(self.manual_merge_commit)
            )
            .as_bytes(),
        );
        if let Some(head) = &self.rebase.detaching {
            raw.extend_from_slice(b"detaching ");
            raw.extend_from_slice(&head.encode()?);
        }
        let (phase, tree, result) = match self.phase {
            Phase::Ready => (b"ready".as_slice(), None, None),
            Phase::Applying(tree) => (b"applying".as_slice(), Some(tree), None),
            Phase::Stopped(tree) => (b"stopped".as_slice(), Some(tree), None),
            Phase::MovingPrefix(result) => (b"moving-prefix".as_slice(), None, Some(result)),
            Phase::Publishing { worktree, result } => {
                (b"publishing".as_slice(), Some(worktree), Some(result))
            }
            Phase::Paused(pause) => (pause.encode(), None, None),
        };
        for field in [phase, &hex(tree)?, &hex(result)?] {
            raw.extend_from_slice(field);
            raw.push(b'\n');
        }
        for &id in &self.todo {
            raw.extend_from_slice(&id.to_hex()?);
            raw.push(b'\n');
        }
        if options {
            raw.extend_from_slice(
                format!(
                    "{} {} ",
                    self.mainline.unwrap_or(0),
                    u8::from(self.no_commit)
                )
                .as_bytes(),
            );
            raw.extend_from_slice(&hex(self.staged)?);
            raw.push(b'\n');
        }
        if advanced || !self.actions.is_empty() {
            raw.extend(self.actions.iter().map(|action| action.encode()));
            raw.push(b'\n');
        }
        if advanced {
            let ref_count: usize = self.updates.values().map(|group| group.names.len()).sum();
            if ref_count > MAX_REF_UPDATES {
                return Err(WorkflowError::Limit("rebase ref updates").into());
            }
            raw.extend_from_slice(
                format!(
                    "{} {} {ref_count}\n",
                    u8::from(self.root_replay),
                    u8::from(self.keep_empty)
                )
                .as_bytes(),
            );
            for (&old, group) in &self.updates {
                for name in &group.names {
                    raw.extend_from_slice(&old.to_hex()?);
                    raw.push(b' ');
                    raw.extend_from_slice(&hex(group.new)?);
                    raw.push(b' ');
                    raw.extend_from_slice(name);
                    raw.push(b'\n');
                }
            }
        }
        if let Some(rewrites) = &self.rewrites {
            if self.kind != HistoryKind::Rebase || rewrites.len() != self.position {
                return Err(WorkflowError::Malformed("rebase rewrite journal").into());
            }
            for &id in rewrites {
                raw.extend_from_slice(&hex(id)?);
                raw.push(b'\n');
            }
        }
        if let Some(interactive) = &self.interactive {
            interactive.encode(&mut raw, self.todo.len())?;
        }
        if self.rebase.enabled() {
            raw.extend_from_slice(&hex(self.rebase.autostash)?);
            raw.push(b'\n');
            raw.push(if self.rebase.signed { b'1' } else { b'0' });
            raw.push(b'\n');
            raw.extend_from_slice(&self.rebase.subtree);
            raw.push(b'\n');
            raw.extend_from_slice(format!("{}\n", self.rebase.trailers.len()).as_bytes());
            for input in &self.rebase.trailers {
                raw.extend_from_slice(input);
                raw.push(b'\n');
            }
        }
        raw.extend_from_slice(&self.label);
        raw.push(b'\n');
        raw.extend_from_slice(&self.message);
        if raw.len() > LIMIT || self.todo.len() > MAX_COMMITS {
            return Err(WorkflowError::Limit("integration journal").into());
        }
        Ok(raw)
    }

    pub fn rewrite_input(&self) -> Result<Vec<u8>, Error> {
        let Some(rewrites) = &self.rewrites else {
            return Ok(Vec::new());
        };
        let mut input = Vec::new();
        let mut first = usize::from(!self.root_replay);
        while first < rewrites.len() {
            let mut end = first + 1;
            while end < rewrites.len()
                && self.actions.get(end).is_some_and(|&action| action.folds())
            {
                end += 1;
            }
            if let Some(new) = rewrites[first..end].iter().rev().flatten().next() {
                let new = new.to_hex()?;
                for (index, slot) in rewrites.iter().enumerate().take(end).skip(first) {
                    if slot.is_some() {
                        input.extend_from_slice(&self.todo[index].to_hex()?);
                        input.push(b' ');
                        input.extend_from_slice(&new);
                        input.push(b'\n');
                    }
                }
            }
            first = end;
        }
        Ok(input)
    }

    fn decode(raw: &[u8], hash: HashKind) -> Result<Self, Error> {
        let invalid = || WorkflowError::Malformed("integration journal");
        let mut chunks = raw.split(|&byte| byte == b'\n');
        let header = chunks.next().ok_or_else(invalid)?;
        let (header, suffix) = match header.windows(9).position(|window| window == b" options=") {
            Some(at) => (&header[..at], Some(&header[at + 9..])),
            None => (header, None),
        };
        let (mut strategy, mut ours_strategy, mut squash, mut empty) =
            (StrategyOptions::default(), false, false, None);
        let mut has_settings = false;
        let mut fix_whitespace = false;
        let mut replay = ReplayFlags::default();
        for token in suffix
            .into_iter()
            .flat_map(|list| list.split(|&byte| byte == b','))
        {
            match token {
                b"pick-ff" if !replay.fast_forward => replay.fast_forward = true,
                b"fix-whitespace" if !fix_whitespace => fix_whitespace = true,
                b"record-origin" if !replay.origin => replay.origin = true,
                b"signoff" if !replay.signoff => replay.signoff = true,
                b"allow-empty" if !replay.allow_empty => replay.allow_empty = true,
                b"signed-replay" if !replay.signed => replay.signed = true,
                b"rebase-settings" if !has_settings => has_settings = true,
                b"strategy-ours" if !ours_strategy => ours_strategy = true,
                b"squash" if !squash => squash = true,
                token if empty.is_none() && EmptyMode::decode_token(token).is_some() => {
                    empty = EmptyMode::decode_token(token);
                }
                token => strategy.decode_token(token).ok_or_else(invalid)?,
            }
        }
        if suffix.is_some_and(|list| list.is_empty()) {
            return Err(invalid().into());
        }
        let (version, options) = match header {
            b"rgit integration 1" => (1, false),
            b"rgit integration 2" => (2, false),
            b"rgit integration 3" => (3, false),
            b"rgit integration 4" => (4, false),
            b"rgit integration 5" => (5, false),
            b"rgit integration 6" => (6, false),
            // Version 1 plus one replay options record after the todo list.
            b"rgit integration 7" => (1, true),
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
        let (fast_forward, no_fast_forward, manual_merge_commit) = match fields.next() {
            Some(b"0") => (false, false, false),
            Some(b"1") => (true, false, false),
            Some(b"2") => (false, true, false),
            Some(b"4") if kind == HistoryKind::Merge => (false, false, true),
            Some(b"6") if kind == HistoryKind::Merge => (false, true, true),
            _ => return Err(invalid().into()),
        };
        if count > MAX_COMMITS || position > count || fields.next().is_some() {
            return Err(invalid().into());
        }
        let mut phase = chunks.next().ok_or_else(invalid)?;
        let detaching = if let Some(head) = phase.strip_prefix(b"detaching ") {
            phase = chunks.next().ok_or_else(invalid)?;
            let previous = match head.strip_prefix(b"ref: ") {
                Some(name) if name.starts_with(b"refs/heads/") => {
                    rgit_kernel::refname::validate_refname(name)?;
                    Head::Branch(name.to_vec())
                }
                Some(_) => return Err(invalid().into()),
                None if parse_oid(hash, head)? == current => Head::Detached(current),
                _ => return Err(invalid().into()),
            };
            if kind != HistoryKind::Rebase
                || position != 0
                || phase != b"ready"
                || (if previous == original_head {
                    current != original
                } else {
                    Some(current) != onto
                })
            {
                return Err(invalid().into());
            }
            Some(previous)
        } else {
            None
        };
        let tree = optional_oid(hash, chunks.next().ok_or_else(invalid)?)?;
        let result = optional_oid(hash, chunks.next().ok_or_else(invalid)?)?;
        let phase = match (phase, tree, result) {
            (b"ready", None, None) => Phase::Ready,
            (b"applying", Some(tree), None) => Phase::Applying(tree),
            (b"stopped", Some(tree), None) => Phase::Stopped(tree),
            (b"moving-prefix", None, Some(id)) if kind == HistoryKind::Rebase && position > 0 => {
                Phase::MovingPrefix(id)
            }
            (b"publishing", Some(worktree), Some(result)) => Phase::Publishing { worktree, result },
            (pause, None, None) if version >= 5 => Phase::Paused(Pause::decode(pause)?),
            _ => return Err(invalid().into()),
        };
        let mut todo = Vec::with_capacity(count);
        for _ in 0..count {
            todo.push(parse_oid(hash, chunks.next().ok_or_else(invalid)?)?);
        }
        let (mainline, no_commit, staged) = if options {
            let mut fields = chunks
                .next()
                .ok_or_else(invalid)?
                .split(|&byte| byte == b' ');
            let mainline = match fields.next().ok_or_else(invalid)? {
                b"0" => None,
                value
                    if value
                        .first()
                        .is_some_and(|byte| (b'1'..=b'9').contains(byte)) =>
                {
                    Some(
                        std::str::from_utf8(value)
                            .map_err(super::branch::boxed)?
                            .parse::<u32>()
                            .map_err(super::branch::boxed)?,
                    )
                }
                _ => return Err(invalid().into()),
            };
            let no_commit = match fields.next() {
                Some(b"0") => false,
                Some(b"1") => true,
                _ => return Err(invalid().into()),
            };
            let staged = optional_oid(hash, fields.next().ok_or_else(invalid)?)?;
            if fields.next().is_some()
                || !matches!(kind, HistoryKind::CherryPick | HistoryKind::Revert)
                || (mainline.is_none() && !no_commit)
                || (staged.is_some() && !no_commit)
                || fast_forward
                || no_fast_forward
            {
                return Err(invalid().into());
            }
            (mainline, no_commit, staged)
        } else {
            (None, false, None)
        };
        let actions = if version >= 2 {
            let raw = chunks.next().ok_or_else(invalid)?;
            if kind != HistoryKind::Rebase
                || (version == 2 || !raw.is_empty())
                    && (raw.len() != count || version < 5 && !raw.starts_with(b"p"))
            {
                return Err(invalid().into());
            }
            raw.iter()
                .copied()
                .map(ReplayAction::decode)
                .collect::<Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        let mut updates = BTreeMap::<Oid, RefUpdates>::new();
        let (root_replay, keep_empty) = if version >= 3 {
            let mut flags = chunks
                .next()
                .ok_or_else(invalid)?
                .split(|&byte| byte == b' ');
            let boolean = |value: Option<&[u8]>| match value {
                Some(b"0") => Ok(false),
                Some(b"1") => Ok(true),
                _ => Err(invalid()),
            };
            let root = boolean(flags.next())?;
            let keep = boolean(flags.next())?;
            let refs = number(flags.next().ok_or_else(invalid)?)?;
            if refs > MAX_REF_UPDATES || flags.next().is_some() || kind != HistoryKind::Rebase {
                return Err(invalid().into());
            }
            let mut group_end = count;
            let positions: BTreeMap<_, _> = todo
                .iter()
                .copied()
                .enumerate()
                .skip(usize::from(!root))
                .rev()
                .map(|(index, id)| {
                    if !actions
                        .get(index + 1)
                        .copied()
                        .unwrap_or(ReplayAction::Pick)
                        .folds()
                    {
                        group_end = index;
                    }
                    (id, (index, group_end))
                })
                .collect();
            let mut names = BTreeSet::new();
            for _ in 0..refs {
                let mut record = chunks
                    .next()
                    .ok_or_else(invalid)?
                    .splitn(3, |&byte| byte == b' ');
                let old = parse_oid(hash, record.next().ok_or_else(invalid)?)?;
                let new = optional_oid(hash, record.next().ok_or_else(invalid)?)?;
                let name = record.next().ok_or_else(invalid)?;
                let (index, group_end) = *positions.get(&old).ok_or_else(invalid)?;
                if !name.starts_with(b"refs/heads/")
                    || !names.insert(name)
                    || original_head == Head::Branch(name.to_vec())
                    || (index == 0 && !root)
                    || (group_end < position) != new.is_some()
                {
                    return Err(invalid().into());
                }
                rgit_kernel::refname::validate_refname(name)?;
                let group = updates.entry(old).or_insert_with(|| RefUpdates {
                    new,
                    names: Vec::new(),
                });
                if group.new != new {
                    return Err(invalid().into());
                }
                group.names.push(name.to_vec());
            }
            (root, keep)
        } else {
            (false, false)
        };
        if version < 5
            && !root_replay
            && !actions.is_empty()
            && actions.get(1).is_none_or(|action| action.folds())
        {
            return Err(invalid().into());
        }
        let rewrites = if version >= 4 {
            let mut rewrites = Vec::with_capacity(position);
            for step in 0..position {
                let rewritten = optional_oid(hash, chunks.next().ok_or_else(invalid)?)?;
                if step == 0 && !root_replay && rewritten.is_some() {
                    return Err(invalid().into());
                }
                rewrites.push(rewritten);
            }
            Some(rewrites)
        } else {
            None
        };
        let interactive = if version >= 5 {
            let interactive = Interactive::decode(
                &mut chunks,
                hash,
                count,
                position,
                root_replay,
                version == 6,
            )?;
            if version == 6
                && (!updates.is_empty()
                    || matches!(&original_head, Head::Branch(name) if interactive.refs.contains_key(name)))
            {
                return Err(invalid().into());
            }
            Some(interactive)
        } else {
            None
        };
        let mut rebase = RebaseSettings {
            detaching,
            ..Default::default()
        };
        if has_settings {
            if kind != HistoryKind::Rebase || version < 4 {
                return Err(invalid().into());
            }
            rebase.autostash = optional_oid(hash, chunks.next().ok_or_else(invalid)?)?;
            rebase.signed = match chunks.next() {
                Some(b"1") => true,
                Some(b"0") => false,
                _ => return Err(invalid().into()),
            };
            rebase.subtree = chunks.next().ok_or_else(invalid)?.to_vec();
            let count = number(chunks.next().ok_or_else(invalid)?)?;
            for _ in 0..count {
                let line = chunks.next().ok_or_else(invalid)?;
                if line.is_empty() || line.contains(&0) || line.contains(&b'\r') {
                    return Err(invalid().into());
                }
                rebase.trailers.push(line.to_vec());
            }
            if !rebase.enabled() {
                return Err(invalid().into());
            }
        }
        if fix_whitespace && kind != HistoryKind::Rebase
            || replay.fast_forward
                && (kind != HistoryKind::CherryPick || no_commit || replay.origin || replay.signoff)
        {
            return Err(invalid().into());
        }
        rebase.fix_whitespace = fix_whitespace;
        let label = chunks.next().ok_or_else(invalid)?.to_vec();
        let message = chunks.collect::<Vec<_>>().join(&b'\n');
        if (replay != ReplayFlags::default()
            && !matches!(kind, HistoryKind::CherryPick | HistoryKind::Revert))
            || ((replay.origin || replay.allow_empty) && kind != HistoryKind::CherryPick)
            || (replay.signed && no_commit)
            || ((ours_strategy || squash) && kind != HistoryKind::Merge)
            || (empty.is_some() && !matches!(kind, HistoryKind::CherryPick | HistoryKind::Rebase))
            || (kind == HistoryKind::Rebase) != onto.is_some()
            || (kind == HistoryKind::Rebase && (count == 0 || Some(todo[0]) != onto))
            || (kind == HistoryKind::Merge
                && (count == 0
                    || count > super::merge::MAX_MERGE_HEADS
                    || (position != 0 && position != count)
                    || (fast_forward && count != 1)))
            || (position == count && !matches!(phase, Phase::Ready | Phase::Paused(_)))
            || (manual_merge_commit
                && !matches!(phase, Phase::Publishing { .. })
                && position != count)
        {
            return Err(invalid().into());
        }
        Ok(Self {
            replay,
            rebase,
            kind,
            original_head,
            original,
            current,
            onto,
            todo,
            actions,
            root_replay,
            keep_empty,
            updates,
            rewrites,
            position,
            phase,
            fast_forward,
            no_fast_forward,
            manual_merge_commit,
            interactive,
            label,
            message,
            strategy,
            ours_strategy,
            squash,
            mainline,
            no_commit,
            staged,
            empty,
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

/// Parent-first traversal. Defer walking excluded ancestry until a fork
/// actually requires it. The ordinary linear case stops at the base.
pub(super) fn has_merge_in_range(
    db: &ObjectDatabase,
    tip: Oid,
    base: Option<Oid>,
    shallow: &std::collections::HashSet<crate::ObjectId>,
) -> Result<bool, Error> {
    let mut cursor = tip;
    let mut steps = 0usize;
    while Some(cursor) != base {
        steps += 1;
        if steps > MAX_COMMITS {
            return Err(WorkflowError::Limit("replay commits").into());
        }
        if shallow.contains(&crate::ObjectId::from(cursor)) {
            break;
        }
        let object = read_commit(db, cursor)?;
        let mut parents = headers(&object.data, b"parent ");
        let Some(first) = parents.next() else {
            break;
        };
        if parents.next().is_some() {
            return Ok(true);
        }
        cursor = parse_oid(cursor.kind(), first)?;
    }
    Ok(false)
}

/// Prove a short, linear range without enumerating the boundary's ancestors.
/// The caller must fall back to its normal graph walk on a merge, a root
/// before the boundary, or a range too long for this speculative walk.
pub(super) fn linear_range(
    mut tip: crate::ObjectId,
    boundary: crate::ObjectId,
    mut parent: impl FnMut(crate::ObjectId) -> Result<Option<crate::ObjectId>, Error>,
) -> Result<Option<Vec<crate::ObjectId>>, Error> {
    let mut range = Vec::new();
    while tip != boundary {
        if range.len() == 4096 {
            return Ok(None);
        }
        let Some(previous) = parent(tip)? else {
            return Ok(None);
        };
        range.push(tip);
        tip = previous;
    }
    Ok(Some(range))
}

pub(super) fn replay_graph(
    repo: &crate::Repository,
    db: &ObjectDatabase,
    tip: Oid,
    base: Option<Oid>,
    shallow: &std::collections::HashSet<crate::ObjectId>,
) -> Result<Vec<(Oid, Vec<Oid>)>, Error> {
    let mut excluded = std::collections::HashSet::new();
    let mut seen = BTreeSet::new();
    let mut pending = vec![(tip, None)];
    let mut result = Vec::new();
    while let Some((id, parents)) = pending.pop() {
        if let Some(parents) = parents {
            result.push((id, parents));
            continue;
        }
        if Some(id) == base || excluded.contains(&crate::ObjectId::from(id)) || !seen.insert(id) {
            continue;
        }
        if seen.len() > MAX_COMMITS {
            return Err(WorkflowError::Limit("replay commits").into());
        }
        let object = read_commit(db, id)?;
        let parents = if shallow.contains(&crate::ObjectId::from(id)) {
            Vec::new()
        } else {
            headers(&object.data, b"parent ")
                .map(|p| parse_oid(id.kind(), p))
                .collect::<Result<Vec<_>, _>>()?
        };
        if parents.len() > 1
            && excluded.is_empty()
            && let Some(base) = base
        {
            excluded = crate::rev_list::QueryWalk::new(repo, crate::GraphLimits::default())?
                .reachable([base.into()])?;
        }
        pending.push((id, Some(parents.clone())));
        pending.extend(parents.into_iter().rev().map(|parent| (parent, None)));
    }
    Ok(result)
}

/// Express a multi-parent DAG (including octopus merges) using the existing
/// resumable todo vocabulary. Only branch points and non-first parents need labels.
pub(super) fn merge_plan(
    graph: &[(Oid, Vec<Oid>)],
    base: Option<Oid>,
    onto: Oid,
    root: bool,
) -> Result<(Vec<Oid>, Interactive), Error> {
    use interactive::Control;
    let mut needed = BTreeSet::new();
    let mut previous = base;
    for (id, parents) in graph {
        if parents.len() > super::merge::MAX_MERGE_HEADS + 1 {
            return Err(WorkflowError::Limit("rebase octopus merge parents").into());
        }
        if parents.first().copied() != previous {
            needed.extend(parents.first().copied());
        }
        needed.extend(parents.iter().skip(1).copied());
        previous = Some(*id);
    }
    let mut todo = Vec::new();
    let mut plan = Interactive::default();
    let mut labels = BTreeMap::new();
    let mut control = |todo: &mut Vec<Oid>, step| {
        plan.controls.insert(todo.len(), step);
        todo.push(onto);
    };
    if !root {
        todo.push(onto);
        if let Some(base) = base
            && needed.contains(&base)
        {
            control(&mut todo, Control::Label(b"onto".to_vec()));
            labels.insert(base, b"onto".to_vec());
        }
    }
    let unknown = || Error::UnsupportedHistory("rebase merge parent outside selected history");
    previous = base;
    for (id, parents) in graph {
        if parents.first().copied() != previous {
            let parent = parents.first().ok_or_else(unknown)?;
            control(
                &mut todo,
                Control::Reset(labels.get(parent).ok_or_else(unknown)?.clone()),
            );
        }
        if parents.len() >= 2 {
            let mut merge_labels = Vec::with_capacity(parents.len() - 1);
            for parent in &parents[1..] {
                merge_labels.push(labels.get(parent).ok_or_else(unknown)?.clone());
            }
            control(
                &mut todo,
                Control::Merge {
                    labels: merge_labels,
                    original: Some(*id),
                    edit: false,
                },
            );
        } else {
            todo.push(*id);
        }
        if needed.contains(id) {
            let label = id.to_hex()?.to_vec();
            control(&mut todo, Control::Label(label.clone()));
            labels.insert(*id, label);
        }
        previous = Some(*id);
    }
    Ok((todo, plan))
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
    fn strategy_options_round_trip_and_refuse_ambiguous_journals() -> Result<(), Error> {
        let id = Oid::Sha1([7; 20]);
        let strategy = StrategyOptions::parse([
            b"ours".as_slice(),
            b"ignore-space-change",
            b"theirs",
            b"renormalize",
        ])?;
        let mut state = State {
            rebase: Default::default(),
            kind: HistoryKind::Merge,
            original_head: Head::Detached(id),
            original: id,
            current: id,
            onto: None,
            todo: vec![id],
            actions: Vec::new(),
            root_replay: false,
            keep_empty: false,
            empty: None,
            replay: Default::default(),
            updates: BTreeMap::new(),
            rewrites: None,
            position: 0,
            phase: Phase::Stopped(id),
            fast_forward: false,
            no_fast_forward: false,
            manual_merge_commit: false,
            interactive: None,
            label: b"side".to_vec(),
            message: b"Squashed commit of the following:\n".to_vec(),
            strategy,
            ours_strategy: false,
            squash: true,
            mainline: None,
            no_commit: false,
            staged: None,
        };
        let encoded = state.encode()?;
        assert!(encoded.starts_with(
            b"rgit integration 1 options=favor-theirs,space-change,renormalize,squash\n"
        ));
        let decoded = State::decode(&encoded, HashKind::Sha1)?;
        assert_eq!(decoded.strategy, strategy);
        assert!(decoded.squash && !decoded.ours_strategy);
        assert_eq!(decoded.message, state.message);
        state.squash = false;
        state.strategy = StrategyOptions::default();
        assert!(state.encode()?.starts_with(b"rgit integration 1\n"));
        let header = |options: &[u8]| {
            let mut raw = encoded.clone();
            let end = raw.iter().position(|&b| b == b'\n').unwrap_or(0);
            raw.splice(..end, [b"rgit integration 1".as_slice(), options].concat());
            raw
        };
        for bad in [
            b" options=".as_slice(),
            b" options=squash,squash",
            b" options=favor-ours,favor-theirs",
            b" options=space-all,space-eol",
            b" options=patience",
            b" options=pick-ff",
            b" options=fix-whitespace",
        ] {
            assert!(
                State::decode(&header(bad), HashKind::Sha1).is_err(),
                "{bad:?}"
            );
        }
        state.kind = HistoryKind::CherryPick;
        state.squash = true;
        assert!(State::decode(&state.encode()?, HashKind::Sha1).is_err());
        state.squash = false;
        state.ours_strategy = true;
        assert!(State::decode(&state.encode()?, HashKind::Sha1).is_err());
        state.ours_strategy = false;
        state.replay.fast_forward = true;
        assert!(
            State::decode(&state.encode()?, HashKind::Sha1)?
                .replay
                .fast_forward
        );
        state.replay.origin = true;
        assert!(State::decode(&state.encode()?, HashKind::Sha1).is_err());
        state.replay = Default::default();
        state.strategy = strategy;
        assert_eq!(
            State::decode(&state.encode()?, HashKind::Sha1)?.strategy,
            strategy
        );
        assert!(StrategyOptions::parse([b"subtree=x".as_slice()]).is_err());
        assert!(
            StrategyOptions::parse([b"renormalize".as_slice(), b"no-renormalize"])?.is_default()
        );
        Ok(())
    }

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
                rebase: Default::default(),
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
                manual_merge_commit: false,
                interactive: None,
                actions: Vec::new(),
                root_replay: false,
                keep_empty: false,
                empty: None,
                replay: Default::default(),
                updates: BTreeMap::new(),
                rewrites: None,
                label: Vec::new(),
                message: Vec::new(),
                strategy: StrategyOptions::default(),
                ours_strategy: false,
                squash: false,
                mainline: None,
                no_commit: false,
                staged: None,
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
            for first in *b"pfs?" {
                for second in *b"pfs?" {
                    for third in *b"pfs?" {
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

    #[test]
    fn replay_options_journal_round_trips_and_rejects_invalid_records() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let id = |byte: u8| match hash {
                HashKind::Sha1 => Oid::Sha1([byte; 20]),
                HashKind::Sha256 => Oid::Sha256([byte; 32]),
            };
            for kind in [HistoryKind::CherryPick, HistoryKind::Revert] {
                for (mainline, no_commit, staged) in [
                    (Some(1), false, None),
                    (Some(2), true, Some(id(9))),
                    (None, true, None),
                    (Some(31), true, None),
                ] {
                    let state = State {
                        rebase: Default::default(),
                        kind,
                        original_head: Head::Branch(b"refs/heads/main".to_vec()),
                        original: id(1),
                        current: id(1),
                        onto: None,
                        todo: vec![id(2), id(3)],
                        position: 1,
                        phase: Phase::Stopped(id(4)),
                        fast_forward: false,
                        no_fast_forward: false,
                        manual_merge_commit: false,
                        interactive: None,
                        actions: Vec::new(),
                        root_replay: false,
                        keep_empty: false,
                        empty: None,
                        replay: Default::default(),
                        updates: BTreeMap::new(),
                        rewrites: None,
                        label: Vec::new(),
                        message: b"msg\n".to_vec(),
                        mainline,
                        no_commit,
                        staged,
                        strategy: StrategyOptions::default(),
                        ours_strategy: false,
                        squash: false,
                    };
                    let encoded = state.encode()?;
                    assert!(encoded.starts_with(b"rgit integration 7\n"));
                    let decoded = State::decode(&encoded, hash)?;
                    assert_eq!(decoded.mainline, mainline);
                    assert_eq!(decoded.no_commit, no_commit);
                    assert_eq!(decoded.staged, staged);
                    assert_eq!(decoded.todo, state.todo);
                    assert_eq!(decoded.message, state.message);
                    assert_eq!(decoded.encode()?, encoded);
                    // Corrupt the options record in every invalid way.
                    let text = encoded.clone();
                    let mut lines: Vec<&[u8]> = text.split(|&b| b == b'\n').collect();
                    let index = 10 + state.todo.len();
                    for bad in [
                        b"0 0 ".as_slice(),
                        b"x 1 ",
                        b"01 1 ",
                        b"1 2 ",
                        b"1 0 aa",
                        b"1 1",
                        b"1 1  extra",
                    ] {
                        lines[index] = bad;
                        assert!(State::decode(&lines.join(&b'\n'), hash).is_err(), "{bad:?}");
                    }
                }
            }
            // Only cherry-pick and revert carry replay options.
            let mut rebase = State {
                rebase: Default::default(),
                kind: HistoryKind::Rebase,
                original_head: Head::Detached(id(1)),
                original: id(1),
                current: id(1),
                onto: Some(id(2)),
                todo: vec![id(2)],
                position: 0,
                phase: Phase::Ready,
                fast_forward: false,
                no_fast_forward: false,
                manual_merge_commit: false,
                interactive: None,
                actions: Vec::new(),
                root_replay: false,
                keep_empty: false,
                empty: None,
                replay: Default::default(),
                updates: BTreeMap::new(),
                rewrites: None,
                label: Vec::new(),
                message: Vec::new(),
                mainline: Some(1),
                no_commit: false,
                staged: None,
                strategy: StrategyOptions::default(),
                ours_strategy: false,
                squash: false,
            };
            assert!(rebase.encode().is_err());
            rebase.kind = HistoryKind::CherryPick;
            rebase.onto = None;
            rebase.staged = Some(id(3));
            assert!(rebase.encode().is_err());
        }
        Ok(())
    }
}
