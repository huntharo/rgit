//! Assign revision expressions by walking from named references.
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    rc::Rc,
};

use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository,
    log_show::{Commit, Person},
    rev_list::QueryWalk,
    store::{commit_graph::WalkGraph, glob, odb::ReadSession},
};

const MERGE_COST: u64 = 65_535;

#[derive(Default)]
pub struct NameRevOptions<'a> {
    pub tags: bool,
    pub name_only: bool,
    pub patterns: &'a [&'a BStr],
    pub exclude: &'a [&'a BStr],
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct Name {
    // Tags outrank other refs. Among equally distant names the older tip wins.
    class: u8,
    distance: u64,
    date: i64,
    reference: usize,
    generation: usize,
    path: usize,
    peeled: bool,
}

enum Path {
    Ref(Rc<[u8]>),
    MergeParent {
        previous: usize,
        generation: usize,
        parent: usize,
    },
}

fn generation_suffix(path: &mut Vec<u8>, generation: usize) {
    if generation != 0 {
        path.extend(format!("~{generation}").bytes());
    }
}

impl Name {
    fn expression(&self, paths: &[Path]) -> Vec<u8> {
        let mut components = Vec::new();
        let mut cursor = self.path;
        let mut result = loop {
            match &paths[cursor] {
                Path::Ref(name) => break name.to_vec(),
                Path::MergeParent {
                    previous,
                    generation,
                    parent,
                } => {
                    components.push((*generation, *parent));
                    cursor = *previous;
                }
            }
        };
        for (generation, parent) in components.into_iter().rev() {
            generation_suffix(&mut result, generation);
            result.extend(format!("^{parent}").bytes());
        }
        generation_suffix(&mut result, self.generation);
        if self.peeled {
            result.extend(b"^0");
        }
        result
    }

    fn parent(&self, index: usize, paths: &mut Vec<Path>) -> Self {
        let mut parent = self.clone();
        parent.peeled = false;
        // The merge's other parent is itself a named tip (e.g. main^2).
        // Charge the side traversal only when continuing *beyond* that tip.
        // Thus main^2 can beat main~7, yet main~7 can beat main^2~1.
        parent.distance +=
            if self.generation == 0 && matches!(paths[self.path], Path::MergeParent { .. }) {
                MERGE_COST
            } else {
                1
            };
        if index == 0 {
            parent.generation += 1;
        } else {
            parent.path = paths.len();
            paths.push(Path::MergeParent {
                previous: self.path,
                generation: self.generation,
                parent: index + 1,
            });
            parent.generation = 0;
        }
        parent
    }
}

pub struct RevisionNames {
    known: HashMap<ObjectId, Name>,
    direct: HashMap<ObjectId, Rc<[u8]>>,
    paths: Vec<Path>,
}

impl RevisionNames {
    pub fn name(&self, id: ObjectId) -> Option<Vec<u8>> {
        self.known
            .get(&id)
            .map(|name| name.expression(&self.paths))
            .or_else(|| self.direct.get(&id).map(|name| name.to_vec()))
    }
}

/// A validated graph is closed under parents. No indexed commit can
/// reach an unindexed target, and equal generations must stay eligible
/// (saturated topological levels can tie).
enum Cutoff {
    All,
    Generation(WalkGraph, u64),
    Time(i64),
}

/// A request for an older generation resumes the same priority walk. A
/// deferred node can never improve a name already emitted: its parents
/// cannot be newer than it, including at a saturated v1 level.
pub struct RevisionNamer {
    walk: QueryWalk,
    names: RevisionNames,
    cutoff: Cutoff,
    pending: BinaryHeap<Reverse<(Name, ObjectId)>>,
    deferred: BinaryHeap<(u64, Reverse<(Name, ObjectId)>)>,
}

impl RevisionNamer {
    /// Resolve one stdin token without buffering the input stream. A token
    /// absent from the graph can only be reached via other unindexed nodes.
    pub fn name(&mut self, id: ObjectId) -> Result<Option<Vec<u8>>, Error> {
        if let Cutoff::Generation(graph, floor) = &mut self.cutoff
            && let Some(row) = graph.position(id.oid())
        {
            *floor = (*floor).min(graph.generation(row));
            while self.deferred.peek().is_some_and(|(rank, _)| rank >= floor) {
                if let Some((_, item)) = self.deferred.pop() {
                    self.pending.push(item);
                }
            }
        }
        self.advance(Some(id))?;
        Ok(self.names.name(id))
    }

    fn advance(&mut self, target: Option<ObjectId>) -> Result<(), Error> {
        let RevisionNames { known, paths, .. } = &mut self.names;
        while !self.pending.is_empty() && !target.is_some_and(|id| known.contains_key(&id)) {
            let Some(Reverse((name, id))) = self.pending.pop() else {
                break;
            };
            let std::collections::hash_map::Entry::Vacant(entry) = known.entry(id) else {
                continue;
            };
            if let Cutoff::Generation(graph, floor) = &self.cutoff
                && let Some(pos) = graph.position(id.oid())
                && graph.generation(pos) < *floor
            {
                crate::store::bump_graph_pruned_edges(1);
                if target.is_some() {
                    self.deferred
                        .push((graph.generation(pos), Reverse((name, id))));
                }
                continue;
            }
            let node = self.walk.node(id)?;
            if let Cutoff::Time(min) = self.cutoff
                && node.time < min
            {
                crate::store::bump_graph_pruned_edges(1);
                continue;
            }
            crate::store::bump_graph_visited_nodes();
            for (index, parent) in node.parents.iter().enumerate() {
                self.pending
                    .push(Reverse((name.parent(index, paths), *parent)));
            }
            entry.insert(name);
        }
        Ok(())
    }
}

impl Repository {
    pub fn revision_names(&self, opts: &NameRevOptions<'_>) -> Result<RevisionNames, Error> {
        self.revision_names_for(opts, &[])
    }

    /// Begin a streaming annotation, sharing the visited and deferred nodes
    /// across requests. Without a graph there is no safe stdin date cutoff.
    pub fn revision_namer(&self, opts: &NameRevOptions<'_>) -> Result<RevisionNamer, Error> {
        self.start_naming(opts, &[], true)
    }

    /// Restrict naming to the ancestry needed for explicit operands. Empty
    /// means unrestricted (--all).
    pub fn revision_names_for(
        &self,
        opts: &NameRevOptions<'_>,
        targets: &[ObjectId],
    ) -> Result<RevisionNames, Error> {
        if !targets.is_empty()
            && let Some(names) = self.revision_names_graph(opts, targets)?
        {
            return Ok(names);
        }
        let mut namer = self.start_naming(opts, targets, false)?;
        if targets.len() == 1 {
            namer.advance(Some(targets[0]))?;
        } else {
            namer.advance(None)?;
        }
        Ok(namer.names)
    }

    /// Generation-pruned commit-graph fast path for `describe --contains` and
    /// explicit-target `name-rev`.
    ///
    /// Sorts candidate tips in ascending `(class, date, reference)` order
    /// (tags before non-tags, oldest tip first) and runs per-tip Dijkstra over
    /// `u32` commit-graph positions sharing one `best_out` array. Because each
    /// tip strictly dominates later tips on `(class, date, reference)`, any
    /// node previously expanded with `best_out[pos] <= current_out_dist` is
    /// pruned immediately, visiting each commit in the target's future ~1x
    /// with zero commit-object inflations while preserving exact `MERGE_COST`
    /// two-state semantics and ADR-0002 entry/answer verification.
    fn revision_names_graph(
        &self,
        opts: &NameRevOptions<'_>,
        targets: &[ObjectId],
    ) -> Result<Option<RevisionNames>, Error> {
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        if self.has_history_overrides(&common, limits)?
            || self.config_bool("core.commitgraph")? == Some(false)
        {
            return Ok(None);
        }
        let db = self.inner.object_database()?;
        if db.has_replacements() {
            return Ok(None);
        }
        let distrusted = |error: &crate::store::Error| {
            matches!(
                error,
                crate::store::Error::Malformed(_)
                    | crate::store::Error::GenerationMismatch(_)
                    | crate::store::Error::Checksum(_)
            )
        };
        let hash = self.object_hash();
        let walked = WalkGraph::with_query(&common.sub(b"objects")?, hash, &[], |graph, _| {
            let mut reader = ReadSession::new(&db);
            reader.expect_long_walk();
            // Resolve target positions and verify every target commit row (ADR-0002).
            let mut target_positions = Vec::with_capacity(targets.len());
            let mut verified_targets = HashMap::<u32, usize>::new();
            let mut floor = u64::MAX;
            for (idx, &target) in targets.iter().enumerate() {
                let Some(pos) = graph.position(target.oid()) else {
                    return Ok(None);
                };
                if let std::collections::hash_map::Entry::Vacant(slot) = verified_targets.entry(pos)
                {
                    let raw = reader.read(target.oid())?;
                    if raw.kind != ObjectKind::Commit.kernel()
                        || !crate::rev_list::row_matches(graph, hash, pos, &raw.data)?
                    {
                        return Ok(None);
                    }
                    floor = floor.min(graph.generation(pos));
                    slot.insert(idx);
                }
                target_positions.push(pos);
            }
            if floor == u64::MAX {
                return Ok(None);
            }
            struct Tip {
                class: u8,
                date: i64,
                reference: usize,
                pos: u32,
                raw_oid: rgit_kernel::oid::Oid,
                peeled: bool,
                label: Rc<[u8]>,
            }
            let mut tips = Vec::new();
            let mut direct = HashMap::<ObjectId, Rc<[u8]>>::new();
            let mut budget = glob::budget();
            let refs = self
                .inner
                .query_refs(|name| !opts.tags || name.starts_with(b"refs/tags/"), true)?;
            for (reference, row) in refs.into_iter().enumerate() {
                if match_ref(opts.exclude, &row.name, &mut budget)?.is_some() {
                    continue;
                }
                let matched = match_ref(opts.patterns, &row.name, &mut budget)?;
                if !opts.patterns.is_empty() && matched.is_none() {
                    continue;
                }
                let is_tag = row.name.starts_with(b"refs/tags/");
                let mut label = match matched {
                    Some(offset) if offset != 0 => &row.name[offset..],
                    _ if opts.tags && opts.name_only && opts.patterns.is_empty() => {
                        &row.name[b"refs/tags/".len()..]
                    }
                    _ => row
                        .name
                        .strip_prefix(b"refs/heads/")
                        .or_else(|| row.name.strip_prefix(b"refs/"))
                        .unwrap_or(&row.name),
                };
                if label == b"HEAD" && row.name.starts_with(b"refs/heads/") {
                    label = &row.name[b"refs/".len()..];
                }
                let path: Rc<[u8]> = Rc::from(label);
                // Fast path for packed peeled tags and graph-indexed lightweight refs:
                // prune any ref whose generation is strictly below `floor` with zero object reads.
                if let Some(peeled_oid) = row.peeled {
                    if peeled_oid != row.oid {
                        let entry = direct.entry(row.oid.into()).or_insert_with(|| path.clone());
                        if path.len() < entry.len() {
                            *entry = path.clone();
                        }
                    }
                    if let Some(pos) = graph.position(peeled_oid) {
                        if graph.generation(pos) < floor {
                            crate::store::bump_graph_pruned_edges(1);
                            continue;
                        }
                        let committer_time = graph.time(pos);
                        let date = if is_tag && peeled_oid != row.oid {
                            let raw = reader.read(row.oid)?;
                            if raw.kind != ObjectKind::Tag.kernel() {
                                return Ok(None);
                            }
                            raw.data
                                .split(|&byte| byte == b'\n')
                                .take_while(|line| !line.is_empty())
                                .find_map(|line| line.strip_prefix(b"tagger "))
                                .map(Person::parse)
                                .transpose()?
                                .map_or(committer_time, |person| person.seconds)
                        } else {
                            committer_time
                        };
                        tips.push(Tip {
                            class: u8::from(!is_tag),
                            date,
                            reference,
                            pos,
                            raw_oid: row.oid,
                            peeled: peeled_oid != row.oid,
                            label: path,
                        });
                        continue;
                    }
                } else if let Some(pos) = graph.position(row.oid) {
                    if graph.generation(pos) < floor {
                        crate::store::bump_graph_pruned_edges(1);
                        continue;
                    }
                    tips.push(Tip {
                        class: u8::from(!is_tag),
                        date: graph.time(pos),
                        reference,
                        pos,
                        raw_oid: row.oid,
                        peeled: false,
                        label: path,
                    });
                    continue;
                }
                // Loose annotated tag or unindexed ref: peel via ODB.
                let (id, object) = reader.peel(row.oid, None)?;
                if id != row.oid || object.kind != ObjectKind::Commit.kernel() {
                    let entry = direct.entry(row.oid.into()).or_insert_with(|| path.clone());
                    if path.len() < entry.len() {
                        *entry = path.clone();
                    }
                }
                if object.kind != ObjectKind::Commit.kernel() {
                    continue;
                }
                let Some(pos) = graph.position(id) else {
                    // Unindexed tip commit: fall back to full object-aware walk.
                    return Ok(None);
                };
                if graph.generation(pos) < floor {
                    crate::store::bump_graph_pruned_edges(1);
                    continue;
                }
                let committer_time = graph.time(pos);
                let date = if is_tag && id != row.oid {
                    let raw = reader.read(row.oid)?;
                    raw.data
                        .split(|&byte| byte == b'\n')
                        .take_while(|line| !line.is_empty())
                        .find_map(|line| line.strip_prefix(b"tagger "))
                        .map(Person::parse)
                        .transpose()?
                        .map_or(committer_time, |person| person.seconds)
                } else {
                    committer_time
                };
                tips.push(Tip {
                    class: u8::from(!is_tag),
                    date,
                    reference,
                    pos,
                    raw_oid: row.oid,
                    peeled: id != row.oid,
                    label: path,
                });
            }

            // Oldest tip first (tags before non-tags). Earlier tips strictly
            // dominate later tips at equal `(class, out_dist)`.
            tips.sort_unstable_by_key(|t| (t.class, t.date, t.reference));

            #[derive(Clone)]
            struct TipMerge {
                previous: u32,
                generation: u32,
                parent: u32,
            }
            struct BestTarget {
                packed_dist: u64,
                name: Name,
                tip_pos: u32,
                tip_raw_oid: rgit_kernel::oid::Oid,
                /// Path components `(generation, parent)` from tip to target.
                components: Vec<(usize, usize)>,
                label: Rc<[u8]>,
            }
            // Per-node best settled arrival key `(class << 61) | dist` across
            // tips, matching Git's settle-once semantics (only the minimum
            // arrival at `pos` expands `pos`'s parents). Bit 63 marks nodes
            // previously expanded without `MERGE_COST` so any rare cross-tip
            // merge interception falls back cleanly to global Dijkstra.
            // Stored in lazily allocated 1024-entry slabs so near-tip / exact
            // queries stay O(visited) instead of zeroing 12 MiB on 1.5M commits.
            const KEY_MASK: u64 = (1u64 << 63) - 1;
            const EXPANDED_NON_MERGED: u64 = 1u64 << 63;
            const SLAB_SHIFT: usize = 10;
            const SLAB_LEN: usize = 1 << SLAB_SHIFT;
            struct SparseBest {
                slabs: Vec<Option<Box<[u64; SLAB_LEN]>>>,
            }
            impl SparseBest {
                fn new(len: usize) -> Self {
                    Self {
                        slabs: (0..len.div_ceil(SLAB_LEN)).map(|_| None).collect(),
                    }
                }
                #[inline]
                fn get(&self, pos: u32) -> u64 {
                    let idx = pos as usize;
                    self.slabs[idx >> SLAB_SHIFT]
                        .as_deref()
                        .map_or(KEY_MASK, |slab| slab[idx & (SLAB_LEN - 1)])
                }
                #[inline]
                fn set(&mut self, pos: u32, value: u64) {
                    let idx = pos as usize;
                    let slab = self.slabs[idx >> SLAB_SHIFT]
                        .get_or_insert_with(|| Box::new([KEY_MASK; SLAB_LEN]));
                    slab[idx & (SLAB_LEN - 1)] = value;
                }
            }
            let single_target = (verified_targets.len() == 1).then_some(target_positions[0]);
            let mut best_targets: Vec<Option<BestTarget>> =
                (0..targets.len()).map(|_| None).collect();
            let mut worst_target_key = KEY_MASK;
            let mut best_in = SparseBest::new(graph.len());
            let mut heap: BinaryHeap<Reverse<(u64, u32, u32, u32)>> = BinaryHeap::new();
            let mut tip_merges: Vec<TipMerge> = Vec::new();

            let reconstruct_components = |mut path_idx: u32, merges: &[TipMerge]| {
                let mut comps = Vec::new();
                while path_idx != 0 {
                    let m = &merges[(path_idx - 1) as usize];
                    comps.push((m.generation as usize, m.parent as usize));
                    path_idx = m.previous;
                }
                comps.reverse();
                comps
            };

            let is_target_pos = |pos: u32| -> bool {
                match single_target {
                    Some(t) => pos == t,
                    None => verified_targets.contains_key(&pos),
                }
            };

            for tip in &tips {
                let class_bits = u64::from(tip.class) << 61;
                if class_bits >= worst_target_key {
                    crate::store::bump_graph_pruned_edges(1);
                    break;
                }
                if class_bits >= (best_in.get(tip.pos) & KEY_MASK) {
                    crate::store::bump_graph_pruned_edges(1);
                    continue;
                }
                heap.clear();
                tip_merges.clear();
                heap.push(Reverse((0u64, 0u32, 0u32, tip.pos)));
                let mut found_in_this_tip = false;

                while let Some(Reverse((dist, generation, path_idx, pos))) = heap.pop() {
                    let packed_dist = class_bits | dist;
                    if packed_dist >= worst_target_key {
                        // Since `tips` are sorted by ascending `(class, date, ref)`,
                        // `worst_target_key` from earlier tips cannot be tied or beaten;
                        // and within this tip, Dijkstra pops in non-decreasing `dist`.
                        if !found_in_this_tip || packed_dist > worst_target_key {
                            break;
                        }
                    }
                    let prev_raw = best_in.get(pos);
                    if packed_dist >= (prev_raw & KEY_MASK) {
                        continue;
                    }
                    let just_merged = generation == 0 && path_idx != 0;
                    if just_merged && (prev_raw & EXPANDED_NON_MERGED) != 0 {
                        // An earlier tip expanded `pos` at a larger distance
                        // without MERGE_COST; fall back to global Dijkstra for
                        // exact multi-tip merge-interception parity.
                        return Ok(None);
                    }
                    best_in.set(
                        pos,
                        packed_dist | if just_merged { 0 } else { EXPANDED_NON_MERGED },
                    );
                    if let Some(&target_idx) = verified_targets.get(&pos) {
                        let candidate = Name {
                            class: tip.class,
                            distance: dist,
                            date: tip.date,
                            reference: tip.reference,
                            generation: generation as usize,
                            path: path_idx as usize,
                            peeled: dist == 0 && tip.peeled,
                        };
                        let better = best_targets[target_idx]
                            .as_ref()
                            .is_none_or(|old| candidate < old.name);
                        if better {
                            found_in_this_tip = true;
                            let components = reconstruct_components(path_idx, &tip_merges);
                            best_targets[target_idx] = Some(BestTarget {
                                packed_dist,
                                name: candidate,
                                tip_pos: tip.pos,
                                tip_raw_oid: tip.raw_oid,
                                components,
                                label: tip.label.clone(),
                            });
                            if single_target.is_some() {
                                worst_target_key = packed_dist;
                                crate::store::bump_graph_pruned_edges(1);
                                break;
                            }
                            if verified_targets
                                .values()
                                .all(|&idx| best_targets[idx].is_some())
                            {
                                worst_target_key = verified_targets
                                    .values()
                                    .filter_map(|&idx| {
                                        best_targets[idx].as_ref().map(|b| b.packed_dist)
                                    })
                                    .max()
                                    .unwrap_or(KEY_MASK);
                            }
                        } else if single_target.is_some() {
                            break;
                        }
                    }
                    let out_dist = if just_merged {
                        dist + MERGE_COST - 1
                    } else {
                        dist
                    };
                    let next_dist = out_dist + 1;
                    let packed_next = class_bits | next_dist;
                    if packed_next >= worst_target_key && !found_in_this_tip {
                        continue;
                    }
                    crate::store::bump_graph_visited_nodes();
                    for (index, &parent) in graph.parents(pos).iter().enumerate() {
                        if graph.generation(parent) < floor {
                            crate::store::bump_graph_pruned_edges(1);
                            continue;
                        }
                        if packed_next >= (best_in.get(parent) & KEY_MASK) {
                            continue;
                        }
                        if !is_target_pos(parent)
                            && packed_next >= worst_target_key
                            && !found_in_this_tip
                        {
                            continue;
                        }
                        if index == 0 {
                            heap.push(Reverse((next_dist, generation + 1, path_idx, parent)));
                        } else {
                            let next_path = (tip_merges.len() + 1) as u32;
                            tip_merges.push(TipMerge {
                                previous: path_idx,
                                generation,
                                parent: (index + 1) as u32,
                            });
                            heap.push(Reverse((next_dist, 0, next_path, parent)));
                        }
                    }
                }
            }

            // ADR-0002 verification: verify every winning tip commit row AND
            // (for packed peeled tags) confirm the tag object actually peels to
            // the selected commit before returning any graph-derived answer.
            let mut verified_tips = HashMap::<(u32, ObjectId), bool>::new();
            let mut known = HashMap::new();
            let mut paths = Vec::new();
            for (&target_pos, &target_idx) in &verified_targets {
                let Some(best) = &best_targets[target_idx] else {
                    continue;
                };
                if let std::collections::hash_map::Entry::Vacant(slot) =
                    verified_tips.entry((best.tip_pos, ObjectId::from(best.tip_raw_oid)))
                {
                    let tip_oid = graph.id(best.tip_pos);
                    let raw = if best.tip_raw_oid != tip_oid {
                        let (peeled_oid, peeled_obj) = reader.peel(best.tip_raw_oid, None)?;
                        if peeled_oid != tip_oid {
                            return Ok(None);
                        }
                        peeled_obj
                    } else {
                        reader.read(tip_oid)?
                    };
                    if raw.kind != ObjectKind::Commit.kernel()
                        || !crate::rev_list::row_matches(graph, hash, best.tip_pos, &raw.data)?
                    {
                        return Ok(None);
                    }
                    slot.insert(true);
                }
                let mut cursor = paths.len();
                paths.push(Path::Ref(best.label.clone()));
                for &(generation, parent) in &best.components {
                    let next = paths.len();
                    paths.push(Path::MergeParent {
                        previous: cursor,
                        generation,
                        parent,
                    });
                    cursor = next;
                }
                let mut name = best.name.clone();
                name.path = cursor;
                known.insert(ObjectId::from(graph.id(target_pos)), name);
            }
            Ok(Some(RevisionNames {
                known,
                direct,
                paths,
            }))
        });
        match walked {
            Ok(Some(Ok(names))) => Ok(names),
            Ok(Some(Err(Error::Other(cause))))
                if cause
                    .downcast_ref::<crate::store::Error>()
                    .is_some_and(distrusted) =>
            {
                Ok(None)
            }
            Ok(Some(Err(error))) => Err(error),
            Ok(None) => Ok(None),
            Err(error) if distrusted(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn start_naming(
        &self,
        opts: &NameRevOptions<'_>,
        targets: &[ObjectId],
        streaming: bool,
    ) -> Result<RevisionNamer, Error> {
        let db = self.inner.object_database()?;
        let mut reader = ReadSession::new(&db);
        let mut walk = QueryWalk::new(self, GraphLimits::default())?;
        reader.expect_long_walk();
        let cutoff = if (targets.is_empty() && !streaming) || !walk.uses_stored_edges() {
            Cutoff::All
        } else {
            let graph = if self.config_bool("core.commitgraph")? == Some(false) {
                None
            } else {
                WalkGraph::load(&self.common_anchor()?.sub(b"objects")?, self.object_hash())?
            };
            if let Some(graph) = graph {
                let min = targets
                    .iter()
                    .filter_map(|id| graph.position(id.oid()))
                    .map(|row| graph.generation(row))
                    .min()
                    .unwrap_or(u64::MAX);
                Cutoff::Generation(graph, min)
            } else if streaming {
                Cutoff::All
            } else {
                // Without generations allow a day for skew, as in name-rev.
                // Non-commit operands are resolved by the direct ref table.
                let mut oldest = i64::MAX;
                for target in targets {
                    if reader.read_header(target.oid())?.0 == ObjectKind::Commit.kernel() {
                        oldest = oldest.min(walk.node(*target)?.time);
                    }
                }
                Cutoff::Time(oldest.saturating_sub(86_400))
            }
        };
        let mut pending = BinaryHeap::new();
        let mut direct = HashMap::new();
        let mut paths = Vec::new();
        let mut budget = glob::budget();
        let refs = self
            .inner
            .query_refs(|name| !opts.tags || name.starts_with(b"refs/tags/"), true)?;
        for (reference, row) in refs.into_iter().enumerate() {
            if match_ref(opts.exclude, &row.name, &mut budget)?.is_some() {
                continue;
            }
            let matched = match_ref(opts.patterns, &row.name, &mut budget)?;
            if !opts.patterns.is_empty() && matched.is_none() {
                continue;
            }
            let is_tag = row.name.starts_with(b"refs/tags/");
            let mut label = match matched {
                Some(offset) if offset != 0 => &row.name[offset..],
                _ if opts.tags && opts.name_only && opts.patterns.is_empty() => {
                    &row.name[b"refs/tags/".len()..]
                }
                _ => row
                    .name
                    .strip_prefix(b"refs/heads/")
                    .or_else(|| row.name.strip_prefix(b"refs/"))
                    .unwrap_or(&row.name),
            };
            if label == b"HEAD" && row.name.starts_with(b"refs/heads/") {
                label = &row.name[b"refs/".len()..];
            }
            let path: Rc<[u8]> = Rc::from(label);
            let (id, object) = reader.peel(row.oid, None)?;
            if id != row.oid || object.kind != ObjectKind::Commit.kernel() {
                let entry = direct.entry(row.oid.into()).or_insert_with(|| path.clone());
                if path.len() < entry.len() {
                    *entry = path.clone();
                }
            }
            if object.kind != ObjectKind::Commit.kernel() {
                continue;
            }
            let id = id.into();
            let time = Commit::parse(&object.data, self.object_hash())?
                .committer
                .seconds;
            if let Cutoff::Time(min) = cutoff
                && time < min
            {
                crate::store::bump_graph_pruned_edges(1);
                continue;
            }
            let tagger = if id != row.oid.into() {
                let raw = reader.read(row.oid)?;
                raw.data
                    .split(|&byte| byte == b'\n')
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| line.strip_prefix(b"tagger "))
                    .map(Person::parse)
                    .transpose()?
                    .map_or(time, |person| person.seconds)
            } else {
                time
            };
            let index = paths.len();
            paths.push(Path::Ref(path));
            let name = Name {
                class: u8::from(!is_tag),
                distance: 0,
                date: if is_tag { tagger } else { time },
                reference,
                generation: 0,
                path: index,
                peeled: id != row.oid.into(),
            };
            pending.push(Reverse((name, id)));
        }
        Ok(RevisionNamer {
            walk,
            names: RevisionNames {
                known: HashMap::new(),
                direct,
                paths,
            },
            cutoff,
            pending,
            deferred: BinaryHeap::new(),
        })
    }
}

fn match_ref(patterns: &[&BStr], name: &[u8], budget: &mut usize) -> Result<Option<usize>, Error> {
    let offsets = std::iter::once(0).chain(
        name.iter()
            .enumerate()
            .filter_map(|(i, &byte)| (byte == b'/').then_some(i + 1)),
    );
    for offset in offsets {
        for pattern in patterns {
            let suffix = &name[offset..];
            *budget = budget
                .checked_sub(pattern.len().saturating_mul(suffix.len() + 1))
                .ok_or(crate::store::Error::Limit("name-rev ref matching"))?;
            if glob::wild(pattern, suffix, false, false) {
                return Ok(Some(offset));
            }
        }
    }
    Ok(None)
}
