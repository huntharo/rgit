//! One word of state for every object an fsck can name.
//!
//! Every stored ID is known before the first object is decoded, so stored
//! objects are rows of a sorted table and workers update them without a
//! lock. Only references to IDs outside the store need a map entry.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed},
    },
};

use rgit_kernel::oid::{HashKind, ObjectKind, Oid};

use crate::{
    Error, ObjectId,
    store::{self, odb::FsckIndex},
};

use super::super::MAX_OBJECTS;

const KINDS: [ObjectKind; 4] = [
    ObjectKind::Blob,
    ObjectKind::Tree,
    ObjectKind::Commit,
    ObjectKind::Tag,
];

/// Packed object state: the actual kind, the kinds references expect, the
/// kind of the first reference, and one bit per fact below.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct State(u32);

impl State {
    const KIND: u32 = 0;
    const EXPECTED: u32 = 3;
    const FIRST: u32 = 7;

    pub(super) const REFERENCED: Self = Self(1 << 10);
    pub(super) const EXAMINED: Self = Self(1 << 11);
    pub(super) const WALKABLE: Self = Self(1 << 12);
    pub(super) const REACHABLE: Self = Self(1 << 13);
    pub(super) const PROMISED: Self = Self(1 << 14);
    pub(super) const PACKED: Self = Self(1 << 15);
    pub(super) const PROMISOR: Self = Self(1 << 16);
    pub(super) const LOOSE: Self = Self(1 << 17);

    fn code(self, shift: u32) -> Option<ObjectKind> {
        KINDS
            .into_iter()
            .find(|&kind| (self.0 >> shift) & 7 == kind as u32 + 1)
    }

    pub(super) fn has(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }

    pub(super) fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The kind of the stored object, once decoded.
    pub(super) fn kind(self) -> Option<ObjectKind> {
        self.code(Self::KIND)
    }

    /// The kind expected by the first reference that named one.
    pub(super) fn first(self) -> Option<ObjectKind> {
        self.code(Self::FIRST)
    }

    /// Expected kinds other than the actual one, in a fixed order.
    pub(super) fn conflicts(self) -> impl Iterator<Item = (ObjectKind, ObjectKind)> {
        let actual = self.kind();
        KINDS.into_iter().filter_map(move |kind| {
            let actual = actual?;
            let expected = self.0 & (1 << (Self::EXPECTED + kind as u32)) != 0;
            (expected && kind != actual).then_some((kind, actual))
        })
    }

    fn decoded(self, kind: ObjectKind) -> Self {
        Self(self.0 & !7 | (kind as u32 + 1))
    }

    fn referenced(self, kind: Option<ObjectKind>) -> Self {
        let mut state = self.with(Self::REFERENCED);
        if let Some(kind) = kind {
            state.0 |= 1 << (Self::EXPECTED + kind as u32);
            if state.first().is_none() {
                state.0 |= (kind as u32 + 1) << Self::FIRST;
            }
        }
        state
    }
}

/// Sorted, distinct object names. A single source is borrowed in place.
enum Names {
    Index(FsckIndex),
    Merged(Vec<u8>),
}

impl Names {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Index(index) => index.names(),
            Self::Merged(bytes) => bytes,
        }
    }
}

/// Merge two sorted name tables, keeping one copy of a shared name.
fn merge(a: &[u8], b: &[u8], width: usize) -> Vec<u8> {
    let mut merged = Vec::with_capacity(a.len() + b.len());
    let (mut a, mut b) = (a.chunks_exact(width), b.chunks_exact(width));
    let (mut left, mut right) = (a.next(), b.next());
    while let (Some(x), Some(y)) = (left, right) {
        let order = x.cmp(y);
        merged.extend_from_slice(if order.is_le() { x } else { y });
        if order.is_le() {
            left = a.next();
        }
        if order.is_ge() {
            right = b.next();
        }
    }
    for rest in left.into_iter().chain(a).chain(right).chain(b) {
        merged.extend_from_slice(rest);
    }
    merged
}

struct Directory {
    names: Names,
    hash: HashKind,
    // Rows starting at each value of the leading `32 - shift` bits.
    first: Vec<u32>,
    shift: u32,
}

impl Directory {
    fn new<'a>(hash: HashKind, packs: impl Iterator<Item = &'a FsckIndex>, loose: Vec<u8>) -> Self {
        let width = hash.byte_len();
        let packs: Vec<_> = packs.collect();
        let names = if let ([index], true) = (packs.as_slice(), loose.is_empty()) {
            Names::Index((*index).clone())
        } else {
            // Merge in rounds so many small packs stay O(n log packs).
            let mut tables: VecDeque<_> = packs
                .iter()
                .map(|index| std::borrow::Cow::Borrowed(index.names()))
                .collect();
            tables.push_back(loose.into());
            while tables.len() > 1 {
                if let (Some(a), Some(b)) = (tables.pop_front(), tables.pop_front()) {
                    tables.push_back(merge(&a, &b, width).into());
                }
            }
            Names::Merged(tables.pop_front().unwrap_or_default().into_owned())
        };
        let count = names.bytes().len() / width;
        // About one name per bucket leaves a constant number of probes.
        let bits = (usize::BITS - count.leading_zeros()).clamp(1, 24);
        let shift = 32 - bits;
        let mut first = Vec::with_capacity((1 << bits) + 1);
        for (row, name) in names.bytes().chunks_exact(width).enumerate() {
            let bucket = (Self::lead(name) >> shift) as usize;
            if bucket >= first.len() {
                first.resize(bucket + 1, row as u32);
            }
        }
        first.resize((1 << bits) + 1, count as u32);
        Self {
            names,
            hash,
            first,
            shift,
        }
    }

    fn lead(name: &[u8]) -> u32 {
        name.first_chunk()
            .map_or(0, |&lead| u32::from_be_bytes(lead))
    }

    fn len(&self) -> usize {
        self.names.bytes().len() / self.hash.byte_len()
    }

    fn name(&self, row: usize) -> &[u8] {
        let width = self.hash.byte_len();
        &self.names.bytes()[row * width..(row + 1) * width]
    }

    fn row(&self, id: Oid) -> Option<usize> {
        let id = id.as_bytes();
        if id.len() != self.hash.byte_len() {
            return None;
        }
        let bucket = (Self::lead(id) >> self.shift) as usize;
        let (mut start, mut end) = (self.first[bucket] as usize, self.first[bucket + 1] as usize);
        while start < end {
            let middle = start + (end - start) / 2;
            match self.name(middle).cmp(id) {
                std::cmp::Ordering::Equal => return Some(middle),
                std::cmp::Ordering::Less => start = middle + 1,
                std::cmp::Ordering::Greater => end = middle,
            }
        }
        None
    }
}

const SHARDS: usize = 64;

/// State of an ID outside the store. `from` orders racing references.
#[derive(Default)]
struct Outside {
    state: State,
    from: Option<ObjectId>,
}

pub(super) struct Registry {
    directory: Directory,
    states: Vec<AtomicU32>,
    outside: Vec<Mutex<HashMap<ObjectId, Outside>>>,
    outside_count: AtomicUsize,
    #[cfg(test)]
    pub(super) references: std::sync::atomic::AtomicU64,
}

impl Registry {
    /// Register every packed and loose object. Both inputs are sorted.
    pub(super) fn new<'a>(
        hash: HashKind,
        packs: impl Iterator<Item = &'a FsckIndex> + Clone,
        loose: impl Iterator<Item = Oid> + Clone,
    ) -> Result<Self, Error> {
        let names = loose.clone().flat_map(|id| id.as_bytes().to_vec());
        let directory = Directory::new(hash, packs.clone(), names.collect());
        if directory.len() > MAX_OBJECTS {
            return Err(store::Error::Limit("fsck object count").into());
        }
        let mut states = Vec::new();
        states.resize_with(directory.len(), AtomicU32::default);
        let registry = Self {
            directory,
            states,
            outside: (0..SHARDS).map(|_| Mutex::default()).collect(),
            outside_count: AtomicUsize::new(0),
            #[cfg(test)]
            references: Default::default(),
        };
        let single = matches!(registry.directory.names, Names::Index(_));
        if single {
            for state in &registry.states {
                state.store(State::PACKED.0, Relaxed);
            }
        } else {
            for index in packs {
                registry.mark_pack(index, State::PACKED)?;
            }
        }
        for id in loose {
            registry.set(id, State::LOOSE)?;
        }
        Ok(registry)
    }

    pub(super) fn mark_pack(&self, index: &FsckIndex, flag: State) -> Result<(), Error> {
        for row in index.rows() {
            self.set(row?.0, flag)?;
        }
        Ok(())
    }

    fn shard(&self, id: ObjectId) -> std::sync::MutexGuard<'_, HashMap<ObjectId, Outside>> {
        let byte = id.oid().as_bytes().first().map_or(0, |&byte| byte);
        // A panicking worker fails the scan. Its states are not reused.
        self.outside[usize::from(byte) % SHARDS]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Apply a pure state change and return the state before it.
    fn update(
        &self,
        id: Oid,
        change: impl Fn(State) -> State,
        from: Option<ObjectId>,
    ) -> Result<State, Error> {
        if let Some(row) = self.directory.row(id) {
            let state = &self.states[row];
            let mut old = state.load(Relaxed);
            loop {
                let new = change(State(old)).0;
                // Popular subtrees are named millions of times. Leave their
                // cache lines shared once nothing changes.
                if new == old {
                    return Ok(State(old));
                }
                match state.compare_exchange_weak(old, new, Relaxed, Relaxed) {
                    Ok(_) => return Ok(State(old)),
                    Err(actual) => old = actual,
                }
            }
        }
        let key = ObjectId::from(id);
        let mut shard = self.shard(key);
        if !shard.contains_key(&key)
            && self.directory.len() + self.outside_count.fetch_add(1, Relaxed) >= MAX_OBJECTS
        {
            return Err(store::Error::Limit("fsck object count").into());
        }
        let entry = shard.entry(key).or_default();
        let old = entry.state;
        entry.state = change(old);
        // Workers race to name an absent object first. Keep the kind from
        // the lowest referring ID, so the report does not depend on timing.
        if from.is_some()
            && old.first().is_some()
            && entry.from.is_some_and(|previous| from < Some(previous))
        {
            let plain = State(entry.state.0 & !(7 << State::FIRST));
            let renamed = change(plain);
            if renamed.first().is_some() {
                entry.state = renamed;
                entry.from = from;
            }
        } else if old.first().is_none() {
            entry.from = from;
        }
        Ok(old)
    }

    pub(super) fn set(&self, id: Oid, flag: State) -> Result<State, Error> {
        self.update(id, |state| state.with(flag), None)
    }

    /// Let one visitor inspect a packed object. A loose copy shadows it.
    pub(super) fn claim(&self, id: Oid) -> Result<bool, Error> {
        let taken = |state: State| state.has(State::LOOSE) || state.has(State::EXAMINED);
        let claim = |state: State| {
            if taken(state) {
                state
            } else {
                state.with(State::EXAMINED)
            }
        };
        Ok(!taken(self.update(id, claim, None)?))
    }

    pub(super) fn decoded(&self, id: Oid, kind: ObjectKind) -> Result<(), Error> {
        let change = |state: State| state.decoded(kind).with(State::EXAMINED);
        self.update(id, change, None).map(drop)
    }

    /// Record a reference and return the state before it.
    pub(super) fn reference(
        &self,
        id: Oid,
        kind: Option<ObjectKind>,
        from: Option<ObjectId>,
    ) -> Result<State, Error> {
        #[cfg(test)]
        self.references.fetch_add(1, Relaxed);
        self.update(id, |state| state.referenced(kind), from)
    }

    pub(super) fn get(&self, id: Oid) -> State {
        if let Some(row) = self.directory.row(id) {
            return State(self.states[row].load(Relaxed));
        }
        let key = ObjectId::from(id);
        self.shard(key)
            .get(&key)
            .map(|entry| entry.state)
            .unwrap_or_default()
    }

    /// Every object with any state: stored ones by name, then the others.
    pub(super) fn select(&self, keep: impl Fn(State) -> bool) -> Result<Vec<(Oid, State)>, Error> {
        let mut selected = Vec::new();
        for (row, state) in self.states.iter().enumerate() {
            let state = State(state.load(Relaxed));
            if state != State::default() && keep(state) {
                let name = self.directory.name(row);
                selected.push((Oid::from_bytes(self.directory.hash, name)?, state));
            }
        }
        let stored = selected.len();
        for shard in &self.outside {
            let shard = shard.lock().unwrap_or_else(PoisonError::into_inner);
            let found = shard.iter().filter(|(_, entry)| keep(entry.state));
            selected.extend(found.map(|(id, entry)| (id.oid(), entry.state)));
        }
        selected[stored..].sort_unstable_by_key(|&(id, _)| id);
        Ok(selected)
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.directory.len() + self.outside_count.load(Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(lead: u32, tail: u8) -> Oid {
        let mut bytes = [tail; 20];
        bytes[..4].copy_from_slice(&lead.to_be_bytes());
        Oid::Sha1(bytes)
    }

    fn registry(ids: &[Oid]) -> Result<Registry, Error> {
        Registry::new(HashKind::Sha1, [].iter(), ids.iter().copied())
    }

    /// Compare lookups with a set for dense, sparse and colliding names.
    #[test]
    fn directory_finds_exactly_the_stored_names() -> Result<(), Error> {
        for spread in [1u32, 97, 1 << 12, 1 << 24] {
            for count in [0u32, 1, 2, 3, 63, 64, 255] {
                let stored: std::collections::BTreeSet<_> = (0..count)
                    .map(|i| id((i / 3).wrapping_mul(spread), (i % 3 * 2) as u8))
                    .collect();
                let ids: Vec<_> = stored.iter().copied().collect();
                let registry = registry(&ids)?;
                assert_eq!(registry.len(), ids.len());
                for i in 0..=count {
                    for tail in 0..6 {
                        let probe = id((i / 3).wrapping_mul(spread), tail);
                        let found = registry.directory.row(probe);
                        assert_eq!(found, ids.iter().position(|&id| id == probe));
                    }
                }
                for probe in [id(0, 0), id(u32::MAX, 255)] {
                    assert_eq!(
                        registry.directory.row(probe).is_some(),
                        stored.contains(&probe)
                    );
                }
                assert!(registry.directory.row(Oid::Sha256([0; 32])).is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn merged_tables_match_a_sorted_set() {
        let mut state = 1u64;
        let mut table = |n: usize| {
            let set: std::collections::BTreeSet<[u8; 2]> = (0..n)
                .map(|_| {
                    state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                    [(state >> 60) as u8, (state >> 56) as u8 & 3]
                })
                .collect();
            set
        };
        for (left, right) in [(0, 0), (0, 5), (5, 0), (9, 9), (40, 3), (3, 40)] {
            let (a, b) = (table(left), table(right));
            let flat = |set: &std::collections::BTreeSet<[u8; 2]>| -> Vec<u8> {
                set.iter().flatten().copied().collect()
            };
            let union = a.union(&b).copied().collect();
            assert_eq!(merge(&flat(&a), &flat(&b), 2), flat(&union));
        }
    }

    /// The first expected kind of an absent object must not depend on
    /// which worker recorded its reference first.
    #[test]
    fn absent_objects_keep_the_kind_from_the_lowest_referrer() -> Result<(), Error> {
        let (target, low, high) = (id(7, 7), id(1, 0).into(), id(2, 0).into());
        for order in [[0, 1], [1, 0]] {
            let registry = registry(&[id(1, 0), id(2, 0)])?;
            for i in order {
                let (from, kind) = [(low, ObjectKind::Tree), (high, ObjectKind::Blob)][i];
                registry.reference(target, Some(kind), Some(from))?;
            }
            // Roots are recorded last and never displace a real edge.
            registry.reference(target, Some(ObjectKind::Commit), None)?;
            assert_eq!(registry.get(target).first(), Some(ObjectKind::Tree));
            registry.decoded(target, ObjectKind::Tree)?;
            let conflicts: Vec<_> = registry.get(target).conflicts().map(|(e, _)| e).collect();
            assert_eq!(conflicts, [ObjectKind::Blob, ObjectKind::Commit]);
        }
        Ok(())
    }
}
