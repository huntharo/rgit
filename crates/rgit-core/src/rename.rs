//! Pair additions and deletions with deterministic, bounded content matching.
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::{Error, IndexEntry, ObjectId};

const SEEDS: usize = 32;
const POSTINGS: usize = 8;
const CANDIDATES: usize = 16;
/// Git's similarity scale. The printed percentage is `score / 600`.
const MAX_SCORE: u32 = 60_000;
/// Git keeps this many candidate sources for each destination.
const SLOTS: usize = 4;
/// Candidate slots are not replayed over more sources than this, or once one
/// detection has spent this many chunk lookups replaying them. Past either
/// cap, equal candidates keep path order.
const SLOT_SOURCES: usize = 1024;
const SLOT_WORK: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    pub from: Vec<u8>,
    pub score: u8,
}

struct Signature {
    chunks: BTreeMap<u64, usize>,
    size: usize,
}

impl Signature {
    fn new(mut bytes: &[u8]) -> Self {
        let size = bytes.len();
        let mut chunks = BTreeMap::new();
        while !bytes.is_empty() {
            let limit = bytes.len().min(64);
            let end = bytes[..limit]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(limit, |offset| offset + 1);
            let (chunk, rest) = bytes.split_at(end);
            // Deterministic FNV-1a fingerprint of a short content span.
            let key = chunk.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            });
            *chunks.entry(key).or_default() += chunk.len();
            bytes = rest;
        }
        Self { chunks, size }
    }

    fn seeds(&self) -> impl Iterator<Item = &u64> {
        self.chunks.keys().take(SEEDS)
    }

    fn common_bytes(&self, other: &Self) -> usize {
        let (smaller, larger) = if self.chunks.len() <= other.chunks.len() {
            (&self.chunks, &other.chunks)
        } else {
            (&other.chunks, &self.chunks)
        };
        smaller
            .iter()
            .map(|(key, bytes)| (*bytes).min(larger.get(key).copied().unwrap_or_default()))
            .sum()
    }

    fn similarity(&self, other: &Self) -> u8 {
        let size = self.size.max(other.size);
        (100 * self.common_bytes(other) as u128 / size.max(1) as u128) as u8
    }

    /// Similarity on Git's scale. A pair whose sizes alone rule out
    /// `minimum` scores zero, which ranks it below any pair sharing content.
    fn score(&self, other: &Self, minimum: u32) -> u32 {
        let larger = self.size.max(other.size) as u128;
        let gap = self.size.abs_diff(other.size) as u128;
        let scale = u128::from(MAX_SCORE);
        if larger == 0 || gap * scale > larger * u128::from(MAX_SCORE.saturating_sub(minimum)) {
            return 0;
        }
        (self.common_bytes(other) as u128 * scale / larger) as u32
    }
}

/// One source in a destination's candidate slots: its score, whether it
/// shares the destination's basename, and its position among the offers.
type Slot = (u32, bool, usize);

/// Replays Git's candidate slots for one destination. Sources are offered in
/// path order. Each takes the worst slot, the first of equals with empty
/// slots worst of all, only when it is strictly better. Git pairs equal
/// candidates in slot order, so the result decides ties.
fn candidate_slots(offers: impl IntoIterator<Item = (u32, bool)>) -> [Option<Slot>; SLOTS] {
    let mut slots: [Option<Slot>; SLOTS] = [None; SLOTS];
    let key = |slot: &Option<Slot>| slot.map(|(score, same_name, _)| (score, same_name));
    for (offer, (score, same_name)) in offers.into_iter().enumerate() {
        let mut worst = 0;
        for index in 1..SLOTS {
            if key(&slots[index]) < key(&slots[worst]) {
                worst = index;
            }
        }
        if key(&slots[worst]) < Some((score, same_name)) {
            slots[worst] = Some((score, same_name, offer));
        }
    }
    slots
}

fn basename(path: &[u8]) -> &[u8] {
    path.rsplit(|&byte| byte == b'/').next().unwrap_or(path)
}

fn file_type(entry: &IndexEntry) -> u32 {
    entry.mode & 0o170000
}

pub(crate) fn detect(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    Ok(detect_with_work(removed, added, threshold, Mode::Plain, None, read_blob)?.0)
}

/// Pairs renames for `diff`. When copies are also wanted, `copy_sources`
/// names every source Git offers a destination, so those that cannot be
/// renamed still hold candidate slots.
pub(crate) fn detect_diff(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    copy_sources: Option<&[&IndexEntry]>,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    let mode = Mode::Renames;
    Ok(detect_with_work(removed, added, threshold, mode, copy_sources, read_blob)?.0)
}

pub(crate) fn copies(
    sources: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    Ok(detect_with_work(sources, added, threshold, Mode::Copies, None, read_blob)?.0)
}

pub(crate) fn rewrite_scores(old: &[u8], new: &[u8]) -> Option<(u8, u8)> {
    if old.is_empty() || new.len() < 400 {
        return None;
    }
    let old = Signature::new(old);
    let new = Signature::new(new);
    let common = old.common_bytes(&new);
    let deleted = old.size - common;
    let changed = deleted.saturating_add(new.size - common);
    let score = |value, total| (100 * value as u128 / total as u128).min(100) as u8;
    Some((
        score(changed, old.size.max(new.size)),
        score(deleted, old.size),
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Pair each source once. Equal candidates keep path order.
    Plain,
    /// `diff` renames: pair each source once, with Git's candidate slots.
    Renames,
    /// `diff` copies: sources are reusable, with Git's candidate slots.
    Copies,
}

fn detect_with_work(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    mode: Mode,
    copy_sources: Option<&[&IndexEntry]>,
    mut read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<(BTreeMap<Vec<u8>, Rename>, usize), Error> {
    let reusable = mode == Mode::Copies;
    let diff_limit = mode == Mode::Renames;
    let slotted = mode != Mode::Plain;
    let mut exact: BTreeMap<(ObjectId, u32), VecDeque<usize>> = BTreeMap::new();
    let mut names: BTreeMap<_, VecDeque<usize>> = BTreeMap::new();
    for (index, entry) in removed.iter().enumerate() {
        let key = (entry.id, file_type(entry));
        exact.entry(key).or_default().push_back(index);
        names
            .entry((key, basename(&entry.path)))
            .or_default()
            .push_back(index);
    }
    let mut used = BTreeSet::new();
    let mut paired = BTreeMap::new();
    // Give duplicate blobs a same-basename match before taking the first
    // remaining source by pathname.
    for same_name in [true, false] {
        for entry in added {
            if paired.contains_key(&entry.path) {
                continue;
            }
            let key = (entry.id, file_type(entry));
            let sources = if same_name {
                names.get_mut(&(key, basename(&entry.path)))
            } else {
                exact.get_mut(&key)
            };
            if let Some(source) = sources.and_then(|queue| {
                if reusable {
                    return queue.front().copied();
                }
                while let Some(source) = queue.pop_front() {
                    if used.insert(source) {
                        return Some(source);
                    }
                }
                None
            }) {
                paired.insert(
                    entry.path.clone(),
                    Rename {
                        from: removed[source].path.clone(),
                        score: 100,
                    },
                );
            }
        }
    }
    let mut work = 0;
    if threshold == 100 || used.len() == removed.len() || paired.len() == added.len() {
        return Ok((paired, work));
    }
    // Beyond the default diff.renameLimit, retain exact moves and the
    // unique-basename pass without building a repository-wide signature index.
    if diff_limit
        && (removed.len() - used.len()).saturating_mul(added.len() - paired.len()) > 1_000_000
    {
        let mut old = BTreeMap::new();
        let mut new = BTreeMap::new();
        for (index, entry) in removed.iter().enumerate() {
            if !used.contains(&index) {
                old.entry(basename(&entry.path))
                    .and_modify(|e| *e = None)
                    .or_insert(Some(*entry));
            }
        }
        for entry in added {
            if !paired.contains_key(&entry.path) {
                new.entry(basename(&entry.path))
                    .and_modify(|e| *e = None)
                    .or_insert(Some(*entry));
            }
        }
        for (name, dest) in new {
            let (Some(Some(source)), Some(dest)) = (old.get(name), dest) else {
                continue;
            };
            if file_type(source) != 0o100000 || file_type(dest) != 0o100000 {
                continue;
            }
            let a = Signature::new(&read_blob(source)?);
            let b = Signature::new(&read_blob(dest)?);
            work += a.chunks.len() + b.chunks.len();
            let score = a.similarity(&b);
            if score >= 50 + threshold / 2 {
                paired.insert(
                    dest.path.clone(),
                    Rename {
                        from: source.path.clone(),
                        score,
                    },
                );
            }
        }
        return Ok((paired, work));
    }
    let mut sources = BTreeMap::new();
    let mut inverted: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (index, entry) in removed.iter().enumerate() {
        if used.contains(&index) || file_type(entry) != 0o100000 {
            continue;
        }
        let signature = Signature::new(&read_blob(entry)?);
        work += signature.chunks.len();
        for &seed in signature.seeds() {
            let posting = inverted.entry(seed).or_default();
            if posting.len() < POSTINGS {
                posting.push(index);
            }
        }
        sources.insert(index, signature);
    }
    // Git offers a destination every source still in play, whatever its
    // type or size. An exact rename takes its source out of play only when
    // no copies are wanted. Each offer names its pairable source, if any.
    let offered: Vec<(Option<usize>, &IndexEntry)> = match copy_sources {
        Some(all) => {
            let pairable: BTreeMap<_, _> = (0..removed.len())
                .filter(|index| !used.contains(index))
                .map(|index| (removed[index].path.as_slice(), index))
                .collect();
            all.iter()
                .map(|entry| (pairable.get(entry.path.as_slice()).copied(), *entry))
                .collect()
        }
        None => (0..removed.len())
            .filter(|index| !used.contains(index))
            .map(|index| (Some(index), removed[index]))
            .collect(),
    };
    let mut twins: BTreeMap<ObjectId, usize> = BTreeMap::new();
    for (_, source) in &offered {
        if file_type(source) == 0o100000 {
            *twins.entry(source.id).or_default() += 1;
        }
    }
    let mut unpairable: BTreeMap<usize, Signature> = BTreeMap::new();
    let replay = slotted && offered.len() > SLOTS && offered.len() <= SLOT_SOURCES;
    let minimum = u32::from(threshold) * (MAX_SCORE / 100);
    let mut slot_work = SLOT_WORK;
    let mut matches = Vec::new();
    for (destination, entry) in added.iter().enumerate() {
        if paired.contains_key(&entry.path) || file_type(entry) != 0o100000 || sources.is_empty() {
            continue;
        }
        let signature = Signature::new(&read_blob(entry)?);
        work += signature.chunks.len();
        let mut votes = BTreeMap::new();
        for seed in signature.seeds() {
            if let Some(posting) = inverted.get(seed) {
                work += posting.len();
                for &source in posting {
                    *votes.entry(source).or_insert(0_u8) += 1;
                }
            }
        }
        let mut shortlist: Vec<_> = votes.into_iter().collect();
        shortlist.sort_unstable_by_key(|&(source, votes)| {
            (
                std::cmp::Reverse(votes),
                basename(&removed[source].path) != basename(&entry.path),
                source,
            )
        });
        let other_name = |source: usize| basename(&removed[source].path) != basename(&entry.path);
        if !slotted {
            for (source, _) in shortlist.into_iter().take(CANDIDATES) {
                let old = &sources[&source];
                work += old.chunks.len().min(signature.chunks.len());
                let score = old.similarity(&signature);
                if score >= threshold {
                    matches.push((
                        std::cmp::Reverse(u32::from(score)),
                        other_name(source),
                        [source, destination],
                        (source, destination, score),
                    ));
                }
            }
            continue;
        }
        let mut ranked = Vec::new();
        for (source, _) in shortlist.into_iter().take(CANDIDATES) {
            let old = &sources[&source];
            work += old.chunks.len().min(signature.chunks.len());
            let score = old.score(&signature, minimum);
            if score >= minimum {
                ranked.push((std::cmp::Reverse(score), other_name(source), source));
            }
        }
        ranked.sort_unstable();
        // Distinct candidates fill the slots best first, so only equal ones
        // need the replay: two shortlisted sources that rank alike, or one
        // whose blob another offered source shares.
        let tied = ranked
            .windows(2)
            .any(|pair| (pair[0].0, pair[0].1) == (pair[1].0, pair[1].1))
            || ranked
                .iter()
                .any(|&(_, _, source)| twins.get(&removed[source].id).is_some_and(|&n| n > 1));
        if replay && tied && slot_work > 0 {
            // Once one replay does not fit, later destinations skip theirs
            // too, so the outcome never depends on what remains.
            let budget = slot_work;
            let mut offers = Vec::with_capacity(offered.len());
            for (offer, (pairable, source)) in offered.iter().enumerate() {
                let old = match pairable {
                    Some(index) => sources.get(index),
                    None if file_type(source) == 0o100000 => {
                        let read = match unpairable.entry(offer) {
                            Entry::Occupied(read) => read.into_mut(),
                            Entry::Vacant(unread) => {
                                let signature = Signature::new(&read_blob(source)?);
                                slot_work = slot_work.saturating_sub(signature.chunks.len() + 1);
                                unread.insert(signature)
                            }
                        };
                        Some(&*read)
                    }
                    None => None,
                };
                let score = old.map_or(0, |old| {
                    let lookups = old.chunks.len().min(signature.chunks.len()) + 1;
                    slot_work = slot_work.saturating_sub(lookups);
                    old.score(&signature, minimum)
                });
                if slot_work == 0 {
                    break;
                }
                offers.push((score, basename(&source.path) == basename(&entry.path)));
            }
            work += budget - slot_work;
            if slot_work > 0 {
                ranked = candidate_slots(offers)
                    .iter()
                    .flatten()
                    .filter(|&&(score, _, _)| score >= minimum)
                    .filter_map(|&(score, same_name, offer)| {
                        Some((std::cmp::Reverse(score), !same_name, offered[offer].0?))
                    })
                    .collect();
            }
        }
        // Git orders equal scores by destination and then by slot.
        for (rank, (score, other_name, source)) in ranked.into_iter().take(SLOTS).enumerate() {
            let percent = (score.0 / (MAX_SCORE / 100)) as u8;
            matches.push((
                score,
                other_name,
                [destination, rank],
                (source, destination, percent),
            ));
        }
    }
    matches.sort_unstable();
    for (_, _, _, (source, destination, score)) in matches {
        let entry = added[destination];
        if !paired.contains_key(&entry.path) && (reusable || used.insert(source)) {
            paired.insert(
                entry.path.clone(),
                Rename {
                    from: removed[source].path.clone(),
                    score,
                },
            );
        }
    }
    Ok((paired, work))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::HashKind;

    #[test]
    fn large_diff_reads_only_unambiguous_basename_candidates() -> Result<(), Error> {
        for count in [1100, 11000] {
            let entries = |side: u8| -> Result<Vec<_>, Error> {
                let id = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(
                    HashKind::Sha1,
                    &[side; 20],
                )?);
                Ok((0..count)
                    .map(|i| IndexEntry {
                        path: if i == 0 {
                            format!("{side}/one")
                        } else {
                            format!("{side}/{i}/duplicate")
                        }
                        .into_bytes(),
                        id,
                        mode: 0o100644,
                        stage: 0,
                        intent_to_add: false,
                        assume_unchanged: false,
                        skip_worktree: false,
                    })
                    .collect())
            };
            let old = entries(1)?;
            let new = entries(2)?;
            let mut reads = 0;
            let pairs = detect_diff(
                &old.iter().collect::<Vec<_>>(),
                &new.iter().collect::<Vec<_>>(),
                50,
                None,
                |entry| {
                    reads += 1;
                    Ok([
                        b"shared line long enough for a move\n".as_slice(),
                        &entry.path,
                    ]
                    .concat())
                },
            )?;
            assert_eq!(reads, 2);
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[&new[0].path].from, old[0].path);
        }
        Ok(())
    }

    #[test]
    fn shared_seeds_keep_candidate_and_comparison_work_bounded() -> Result<(), Error> {
        let mut previous = None;
        for count in [10, 100, 1_000] {
            let old = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(HashKind::Sha1, &[1; 20])?);
            let new = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(HashKind::Sha1, &[2; 20])?);
            let entry = |side: u8, id, index: usize| IndexEntry {
                path: format!("{side}/{index:04}").into_bytes(),
                id,
                mode: 0o100644,
                stage: 0,
                intent_to_add: false,
                assume_unchanged: false,
                skip_worktree: false,
            };
            let removed: Vec<_> = (0..count).map(|index| entry(1, old, index)).collect();
            let added: Vec<_> = (0..count).map(|index| entry(2, new, index)).collect();
            let (_, work) = detect_with_work(
                &removed.iter().collect::<Vec<_>>(),
                &added.iter().collect::<Vec<_>>(),
                50,
                Mode::Plain,
                None,
                |entry| {
                    Ok([
                        b"content shared by every candidate\n".as_slice(),
                        &entry.path,
                    ]
                    .concat())
                },
            )?;
            eprintln!("{count} files on each side: {work} units of rename matching work");
            assert!(work <= count * 32, "{count} files: {work} comparisons");
            if let Some(previous) = previous {
                assert!(work <= previous * 10);
            }
            previous = Some(work);
        }
        Ok(())
    }

    /// The source Git pairs: the best slot, the first of equals.
    fn slot_winner(offers: &[(u32, bool)]) -> Option<usize> {
        let mut best: Option<Slot> = None;
        for slot in candidate_slots(offers.iter().copied())
            .into_iter()
            .flatten()
        {
            if best.is_none_or(|(score, name, _)| (score, name) < (slot.0, slot.1)) {
                best = Some(slot);
            }
        }
        best.map(|(_, _, offer)| offer)
    }

    #[test]
    fn candidate_slots_reproduce_probed_git_choices() {
        const X: u32 = 85;
        // Similarity percentages in path order and the offer C Git 2.56.0
        // paired with a destination 85% similar to each `X`.
        let rows: &[(&[u32], usize)] = &[
            (&[10, 20, X, 30, X], 4),
            (&[30, 20, X, 10, X], 2),
            (&[10, 10, X, 10, X], 4),
            (&[X, 10, 20, 30, X], 0),
            (&[10, 20, X, 30, 40, X], 5),
            (&[10, X, 20, 30, X], 4),
            (&[20, X, 10, 30, X], 1),
            (&[10, X, X, 20, X], 4),
            (&[10, 20, X, X], 2),
            (&[0, 0, X, 0, X], 4),
            (&[10, 20, 30, 40, X, 45, X], 4),
            (&[X, X, 10, 20, 30], 0),
            (&[10, 20, 30, X, X], 4),
            (&[10, 20, 30, 40, X, X], 4),
            (&[X, X, X, X, X], 0),
            (&[X, X, X, X, X, X, X, X, X], 0),
            (&[10, 10, X, 10, X, X], 4),
        ];
        for (scores, expected) in rows {
            let offers: Vec<_> = scores.iter().map(|score| (score * 600, false)).collect();
            assert_eq!(slot_winner(&offers), Some(*expected), "{scores:?}");
        }
        // A source sharing the destination's basename outranks its equals.
        let named: &[(&[(u32, bool)], usize)] = &[
            (&[(X, false), (X, true), (X, true)], 1),
            (
                &[(X, false), (X, false), (X, false), (X, true), (X, true)],
                4,
            ),
            (
                &[
                    (X, false),
                    (X, false),
                    (X, false),
                    (X, false),
                    (X, false),
                    (X, true),
                    (X, true),
                ],
                5,
            ),
            (
                &[(10, true), (10, true), (X, false), (10, false), (X, false)],
                2,
            ),
        ];
        for (offers, expected) in named {
            assert_eq!(slot_winner(offers), Some(*expected), "{offers:?}");
        }
        assert_eq!(slot_winner(&[]), None);
    }

    #[test]
    fn size_gap_scores_zero_only_past_the_threshold() {
        let body = |lines: usize| -> Vec<u8> {
            (0..lines)
                .flat_map(|line| format!("shared line {line:04}\n").into_bytes())
                .collect()
        };
        let small = Signature::new(&body(50));
        let double = Signature::new(&body(100));
        let more = Signature::new(&body(101));
        assert_eq!(small.score(&double, 30_000), 30_000);
        assert_eq!(small.score(&more, 30_000), 0);
        assert_eq!(more.score(&small, 30_000), 0);
        assert_eq!(small.score(&more, 29_400), 29_702);
        assert_eq!(small.score(&small, 60_000), 60_000);
        assert_eq!(Signature::new(b"").score(&Signature::new(b""), 0), 0);
    }

    fn tie_entries(scores: &[u32], extra: usize) -> Result<Vec<IndexEntry>, Error> {
        (0..scores.len() + extra)
            .map(|index| {
                // Equal scores name one blob, as identical files do.
                let score = scores.get(index).copied().unwrap_or(1000 + index as u32);
                let mut id = [0_u8; 20];
                id[..4].copy_from_slice(&score.to_be_bytes());
                Ok(IndexEntry {
                    path: format!("p{index:04}/f.c").into_bytes(),
                    id: ObjectId::from(rgit_kernel::oid::Oid::from_bytes(HashKind::Sha1, &id)?),
                    mode: 0o100644,
                    stage: 0,
                    intent_to_add: false,
                    assume_unchanged: false,
                    skip_worktree: false,
                })
            })
            .collect()
    }

    fn tie_blob(entry: &IndexEntry) -> Vec<u8> {
        let id = entry.id.as_bytes();
        let shared = u32::from_be_bytes([id[0], id[1], id[2], id[3]]) as usize;
        (0..100)
            .flat_map(|line| {
                if line < shared && shared <= 100 {
                    format!("shared line {line:04}\n")
                } else {
                    format!("only in {shared} {line:04}\n")
                }
                .into_bytes()
            })
            .collect()
    }

    fn tie_source(mode: Mode, scores: &[u32], extra: usize) -> Result<Option<Vec<u8>>, Error> {
        let removed = tie_entries(scores, extra)?;
        let mut added = tie_entries(&[100], 0)?;
        added[0].path = b"z/to.c".to_vec();
        let (pairs, _) = detect_with_work(
            &removed.iter().collect::<Vec<_>>(),
            &added.iter().collect::<Vec<_>>(),
            50,
            mode,
            None,
            |entry| Ok(tie_blob(entry)),
        )?;
        Ok(pairs
            .get(added[0].path.as_slice())
            .map(|pair| pair.from.clone()))
    }

    #[test]
    fn diff_ties_follow_slots_and_other_callers_keep_path_order() -> Result<(), Error> {
        let later = Some(b"p0004/f.c".to_vec());
        let first = Some(b"p0002/f.c".to_vec());
        for mode in [Mode::Renames, Mode::Copies] {
            assert_eq!(tie_source(mode, &[10, 20, 85, 30, 85], 0)?, later);
            assert_eq!(tie_source(mode, &[30, 20, 85, 10, 85], 0)?, first);
            assert_eq!(tie_source(mode, &[10, 20, 85, 85], 0)?, first);
        }
        assert_eq!(tie_source(Mode::Plain, &[10, 20, 85, 30, 85], 0)?, first);
        Ok(())
    }

    #[test]
    fn unpairable_copy_sources_hold_slots_in_the_rename_pass() -> Result<(), Error> {
        let all = tie_entries(&[10, 20, 85, 30, 85], 0)?;
        let all: Vec<_> = all.iter().collect();
        let removed = [all[2], all[4]];
        let mut added = tie_entries(&[100], 0)?;
        added[0].path = b"z/to.c".to_vec();
        let added = [&added[0]];
        let mut reads = 0;
        let mut source = |copy_sources| -> Result<_, Error> {
            let pairs = detect_diff(&removed, &added, 50, copy_sources, |entry| {
                reads += 1;
                Ok(tie_blob(entry))
            })?;
            Ok(pairs
                .get(b"z/to.c".as_slice())
                .map(|pair| pair.from.clone()))
        };
        assert_eq!(source(None)?, Some(b"p0002/f.c".to_vec()));
        assert_eq!(source(Some(&all))?, Some(b"p0004/f.c".to_vec()));
        // Three blobs without copy sources, then those and the other three.
        assert_eq!(reads, 9);
        Ok(())
    }

    #[test]
    fn slot_replay_stops_at_the_source_cap() -> Result<(), Error> {
        let scores = [10, 20, 85, 30, 85];
        let fits = SLOT_SOURCES - scores.len();
        assert_eq!(
            tie_source(Mode::Renames, &scores, fits)?,
            Some(b"p0004/f.c".to_vec())
        );
        assert_eq!(
            tie_source(Mode::Renames, &scores, fits + 1)?,
            Some(b"p0002/f.c".to_vec())
        );
        Ok(())
    }
}
