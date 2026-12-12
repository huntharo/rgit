//! Ordered effects for publishing an index or a reference (ADR 0003).
//!
//! An executor performs each effect before proceeding to the next. It stops
//! at the first error, releases only locks it acquired, and distinguishes
//! reflog and publication effects that already happened. This module performs
//! no I/O and cannot establish durability, lock ownership or CAS itself.

use crate::oid::{HashKind, Oid};
use crate::{KernelError, buffer, path, refname};
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjectAction {
    /// Make the prepared object available without replacing an existing file.
    Install(Oid),
    /// Check an existing object is available and durable.
    Require(Oid),
}

impl ObjectAction {
    fn oid(self) -> Oid {
        match self {
            Self::Install(oid) | Self::Require(oid) => oid,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target<'a> {
    Index,
    DetachedHead,
    Ref(&'a [u8]),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Publication<'a> {
    /// Match the index state read by the caller, including absence.
    Index { expected: Option<Oid> },
    DetachedHead {
        expected: Option<Oid>,
        new: Oid,
        log: bool,
    },
    Ref {
        name: &'a [u8],
        expected: Option<Oid>,
        new: Oid,
        log: bool,
        /// A branch commit checks that HEAD still names the branch under HEAD.lock.
        require_head_target: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect<'a> {
    /// Refuse unsupported repository state, check prepared inputs, and
    /// preflight object, lock, publication and applicable reflog paths.
    Preflight,
    InstallObject(Oid),
    /// Verify availability/type as appropriate and sync the loose object and
    /// containing directory. Packed objects are assumed durable per ADR 0003.
    RequireDurableObject(Oid),
    AcquireHeadLock,
    ReadHeadTarget {
        name: &'a [u8],
        require_match: bool,
    },
    AcquireTargetLock(Target<'a>),
    CompareUnderLock {
        target: Target<'a>,
        expected: Option<Oid>,
    },
    /// Write the prepared index or reference contents and sync the owned lock.
    WriteAndSyncLock {
        target: Target<'a>,
        new: Option<Oid>,
    },
    ConfirmLockOwnership(Target<'a>),
    AppendAndSyncReflog {
        target: Target<'a>,
        old: Option<Oid>,
        new: Oid,
    },
    AppendAndSyncHeadReflogIfMatched {
        old: Option<Oid>,
        new: Oid,
    },
    RenameOwnedLock(Target<'a>),
    SyncTargetDirectory(Target<'a>),
    ReleaseHeadLock,
}

/// A named ref needs HEAD locked if it may log HEAD (bit 0) or must match
/// HEAD's symbolic target (bit 1).
pub fn needs_head_lock(flags: u8) -> bool {
    flags & 0b11 != 0
}

/// Logging alone requires a HEAD sample but does not require a target match.
fn requires_head_match(flags: u8) -> bool {
    flags & 0b10 != 0
}

/// Construct a plan after checking caller-known capabilities and typed inputs.
/// The executor must pass Preflight before the first mutating effect.
pub fn plan<'a>(
    supported: bool,
    kind: HashKind,
    objects: &[ObjectAction],
    publication: Publication<'a>,
) -> Result<Vec<Effect<'a>>, KernelError> {
    if !supported {
        return Err(KernelError::UnsupportedWrite);
    }
    let (target, expected, new, log, head_match) = match publication {
        Publication::Index { expected } => (Target::Index, expected, None, false, false),
        Publication::DetachedHead { expected, new, log } => {
            (Target::DetachedHead, expected, Some(new), log, false)
        }
        Publication::Ref {
            name,
            expected,
            new,
            log,
            require_head_target,
        } => {
            refname::validate_refname(name)?;
            path::validate_path(name)?;
            (
                Target::Ref(name),
                expected,
                Some(new),
                log,
                require_head_target,
            )
        }
    };
    if expected.is_some_and(|oid| oid.kind() != kind) || new.is_some_and(|oid| oid.kind() != kind) {
        return Err(KernelError::InvalidOid);
    }
    let mut offset = 0;
    while offset < objects.len() {
        if objects[offset].oid().kind() != kind {
            return Err(KernelError::InvalidOid);
        }
        offset += 1;
    }

    let capacity = objects
        .len()
        .checked_mul(2)
        .and_then(|n| n.checked_add(13))
        .ok_or(KernelError::Overflow)?;
    let mut effects = buffer(capacity)?;
    effects.push(Effect::Preflight);
    offset = 0;
    while offset < objects.len() {
        let object = objects[offset];
        if let ObjectAction::Install(oid) = object {
            effects.push(Effect::InstallObject(oid));
        }
        effects.push(Effect::RequireDurableObject(object.oid()));
        offset += 1;
    }
    if let Some(oid) = new {
        effects.push(Effect::RequireDurableObject(oid));
    }

    let mut head_lock = false;
    let head_flags = u8::from(log) | (u8::from(head_match) << 1);
    if let Target::Ref(name) = target
        && needs_head_lock(head_flags)
    {
        head_lock = true;
        effects.push(Effect::AcquireHeadLock);
        effects.push(Effect::ReadHeadTarget {
            name,
            require_match: requires_head_match(head_flags),
        });
    }
    effects.push(Effect::AcquireTargetLock(target));
    effects.push(Effect::CompareUnderLock { target, expected });
    effects.push(Effect::WriteAndSyncLock { target, new });
    effects.push(Effect::ConfirmLockOwnership(target));
    if log {
        let new = new.ok_or(KernelError::InvalidWritePlan)?;
        effects.push(Effect::AppendAndSyncReflog {
            target,
            old: expected,
            new,
        });
        if head_lock {
            effects.push(Effect::AppendAndSyncHeadReflogIfMatched { old: expected, new });
        }
    }
    effects.push(Effect::RenameOwnedLock(target));
    effects.push(Effect::SyncTargetDirectory(target));
    if head_lock {
        effects.push(Effect::ReleaseHeadLock);
    }
    Ok(effects)
}

#[test]
fn head_target_match_is_independent_of_logging() -> Result<(), KernelError> {
    for flags in 0..=255 {
        assert_eq!(requires_head_match(flags), flags % 4 >= 2);
    }
    for log in [false, true] {
        for require_head_target in [false, true] {
            let name = b"refs/heads/main";
            let publication = Publication::Ref {
                name,
                expected: None,
                new: Oid::Sha1([1; 20]),
                log,
                require_head_target,
            };
            let effects = plan(true, HashKind::Sha1, &[], publication)?;
            let sample = effects.iter().find_map(|effect| match effect {
                Effect::ReadHeadTarget { require_match, .. } => Some(*require_match),
                _ => None,
            });
            assert_eq!(
                sample,
                (log || require_head_target).then_some(require_head_target)
            );
        }
    }
    Ok(())
}
