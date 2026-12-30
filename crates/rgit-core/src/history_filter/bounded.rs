//! History selections which need more than the usual per-commit predicate.
use super::*;
use crate::history_filter::{
    line_trace::{TraceOptions, TraceState},
    past_skip,
};
use crate::log_show::{CommitDiff, HistoryDiff, HistoryEntry};
use crate::rev_list::PatchEquivalence;

impl Walker<'_> {
    /// Parents always rank below children. Collect the positive closure
    /// above the lowest bottom, then propagate reachability parents first.
    /// Do not use timestamps here: author and committer dates may go backwards.
    fn descendants(&mut self, tips: &[u32], bottoms: &[u32]) -> Result<BitSet, Error> {
        let mut floor = u64::MAX;
        let mut keep = BitSet::with_bits(self.graph.len());
        for &pos in bottoms {
            keep.insert(pos);
            floor = floor.min(self.graph.rank(pos)?);
        }
        let mut pending = tips.to_vec();
        let mut seen = BitSet::with_bits(self.graph.len());
        let mut ranked = Vec::new();
        while let Some(pos) = pending.pop() {
            if !seen.insert(pos) {
                continue;
            }
            let rank = self.graph.rank(pos)?;
            if rank <= floor || self.leaves_range(pos)? {
                continue;
            }
            self.visit(pos)?;
            ranked.push((rank, pos));
            pending.extend(self.graph.parents(pos).iter().copied());
        }
        ranked.sort_unstable();
        for (_, pos) in ranked {
            if self
                .graph
                .parents(pos)
                .iter()
                .any(|&parent| keep.contains(parent))
            {
                keep.insert(pos);
            }
        }
        Ok(keep)
    }
}

impl crate::Repository {
    /// Use the validated graph for plain ancestry ranges and single-path
    /// line history. Other combinations keep the full simplification walk.
    pub(crate) fn bounded_history(
        &self,
        revisions: &[&crate::BStr],
        options: &HistoryOptions<'_>,
        mailmap: Option<&crate::mailmap::Mailmap>,
    ) -> Result<Option<Vec<HistoryEntry>>, Error> {
        let walk = &options.walk;
        // A small page with no history predicates can use the lazy
        // object heap for a named tip, just as it does for HEAD. Date order
        // still needs verified generations to avoid showing a parent before
        // a child behind a clock-skewed merge.
        if revisions.len() <= 1
            && (walk.order == Order::Date
                || walk.order == Order::Default
                    && revisions
                        .first()
                        .is_some_and(|name| *name != b"HEAD".as_slice()))
            && walk.max_count.is_some_and(|n| (1..=256).contains(&n))
            && walk.skip == 0
            && !walk.has_ref_selectors()
            && !walk.uses_graph_selection()
            && !walk.left_right
            && !walk.full_history
            && !walk.rewrite_merges()
            && !options.graph
            && !options.follow
            && options.paths.is_empty()
            && options.line_trace.is_none()
            && !options.show_pulls
            && !options.filters.selective(walk)
            && options.pickaxe.is_none()
            && options.pickaxe_lines.is_none()
            && options.find_object.is_none()
        {
            let common = self.common_anchor()?;
            let limits = GraphLimits::default();
            let store = common.sub(b"objects")?;
            if self.config_bool("core.commitgraph")? != Some(false)
                && WalkGraph::large_base(&store, self.object_hash())?
            {
                let mut objects = InspectionObjects::new(self, &common)?;
                let specs = Pathspecs::with_attributes(&self.inner, options.paths)?;
                if walk.order == Order::Date {
                    if self.has_history_overrides(&common, limits)? || objects.has_replacements() {
                        return Ok(None);
                    }
                    return WalkGraph::with_query(
                        &store,
                        self.object_hash(),
                        &[],
                        |rows, damaged| {
                            self.history_walk_graph(
                                rows,
                                damaged,
                                false,
                                revisions,
                                options,
                                walk.order,
                                &specs,
                                &mut options.filters.compile()?,
                                &mut None,
                                mailmap,
                                limits,
                            )
                        },
                    )?
                    .unwrap_or(Ok(None));
                }
                let (tips, exclusions) = self.log_starts(revisions, walk, &mut objects)?;
                if tips.len() == 1 && exclusions.is_empty() {
                    return self
                        .history_lazy_odb_fast(
                            &tips,
                            self.parent_overrides(&common, limits)?,
                            options,
                            &specs,
                            &mut objects,
                            &mut TreeChanges::new(self)?,
                            &mut options.filters.compile()?,
                            &mut None,
                            &mut self.abbreviations(options.abbreviation)?,
                            mailmap,
                            limits,
                        )
                        .map(Some);
                }
            }
        }
        let line = options.line_trace;
        if walk.ancestry_path == line.is_some()
            || walk.max_count == Some(0)
            || walk.order != Order::Default
            || options.graph
            || options.follow
            || !options.paths.is_empty()
            || options.show_pulls
            || walk.full_history
            || walk.rewrite_merges()
            || !walk.ancestry_path_commits.is_empty()
            || walk.boundary
            || walk.left_right
            || walk.left_only
            || walk.right_only
            || walk.cherry != PatchEquivalence::Ignore
            || options.pickaxe.is_some()
            || options.pickaxe_lines.is_some()
            || options.find_object.is_some()
            || walk.ancestry_path && (options.diff != HistoryDiff::None || walk.first_parent)
            || matches!(
                options.diff,
                HistoryDiff::Stat | HistoryDiff::StatPatch | HistoryDiff::Dirstat { .. }
            )
            || self.config_bool("core.commitgraph")? == Some(false)
        {
            return Ok(None);
        }
        let limits = GraphLimits::default();
        let common = self.common_anchor()?;
        let mut changes = TreeChanges::new(self)?;
        if self.has_history_overrides(&common, limits)? || changes.objects.has_replacements() {
            return Ok(None);
        }
        let (tips, negatives) = self.log_starts(revisions, walk, &mut changes.objects)?;
        if line.is_some() && (tips.len() != 1 || !negatives.is_empty())
            || walk.ancestry_path && negatives.is_empty()
        {
            return Ok(None);
        }
        let mut filter = options.filters.compile()?;
        let keys = if let Some(spec) = line
            && self.config_bool("commitgraph.readchangedpaths")? != Some(false)
        {
            vec![spec.path.as_slice()]
        } else {
            Vec::new()
        };
        let hash = self.object_hash();
        let rows = match WalkGraph::open_query(&common.sub(b"objects")?, hash, &keys) {
            Ok(Some(rows)) => rows,
            Ok(None) | Err(crate::store::Error::Malformed("missing commit-graph chain layer")) => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        rows.run_query(|damaged| {
            let mut graph = LogGraph::new(&rows);
            let mut roots: Vec<_> = tips.iter().map(|t| t.0).collect();
            roots.extend(&negatives);
            let mut starts = graph.load(&roots, &mut changes.objects, hash, limits)?;
            let check: HashSet<_> = graph.indexed_entries(&starts).collect();
            let bottoms = starts.split_off(tips.len());
            let Some(mut walker) = Walker::new(
                graph,
                changes,
                damaged,
                WalkOptions {
                    order: Order::Default,
                    first_parent: walk.first_parent,
                    since: options.filters.since,
                    use_bloom: !keys.is_empty(),
                    specs: None,
                    hash,
                    limits,
                },
                &starts,
                &bottoms,
            )?
            else {
                return Ok(None);
            };
            for pos in check {
                if walker.commit(pos)?.is_none() {
                    return Ok(None);
                }
            }
            let keep = walk
                .ancestry_path
                .then(|| walker.descendants(&starts, &bottoms))
                .transpose()?;
            let mut abbreviations = self.abbreviations(options.abbreviation)?;
            let mut trace = if let Some(spec) = line {
                walker.changes.objects.expect_long_walk();
                let algorithm = self
                    .config_value("diff.algorithm")
                    .map(crate::diff_options::DiffAlgorithm::parse)
                    .transpose()?
                    .unwrap_or_default();
                Some(TraceState::new(
                    self,
                    &mut walker.changes,
                    tips[0].0,
                    walker.graph.tree(starts[0])?,
                    spec,
                    TraceOptions {
                        first_parent: walk.first_parent,
                        style: options.diff,
                        algorithm,
                        abbreviation: abbreviations.length,
                    },
                )?)
            } else {
                None
            };
            let mut skip = walk.skip;
            let limit = walk.max_count.unwrap_or(usize::MAX);
            let mut entries = Vec::new();
            let mut decorations = self.history_decorations(options.decorate)?;
            let mut bytes = 0usize;
            while entries.len() < limit
                && let Some(pos) = walker.next()?
            {
                if keep.as_ref().is_some_and(|keep| !keep.contains(pos)) {
                    continue;
                }
                let graph = &walker.graph;
                let id = graph.id(pos);
                let mut following = graph.parents(pos).to_vec();
                let parents: Vec<_> = following.iter().map(|&p| graph.id(p)).collect();
                let output = if let (Some(trace), Some(spec)) = (&mut trace, line) {
                    let unchanged = !keys.is_empty()
                        && trace.path(id) == Some(spec.path.as_slice())
                        && graph.unchanged(pos);
                    let step = trace.step(
                        &mut walker.changes,
                        id,
                        graph.tree(pos)?,
                        &parents,
                        |parent| {
                            // The common path follows the first parent. Its
                            // position is already available from this row.
                            let pos = if parents.first() == Some(&parent) {
                                following[0]
                            } else {
                                graph.position(parent).ok_or(Error::GraphCycle)?
                            };
                            graph.tree(pos)
                        },
                        |_| false,
                        unchanged,
                    )?;
                    // Multiple claims at a merge need child counts before they
                    // can be coalesced. Never project each independently.
                    if step.parents.len() > 1 {
                        return Ok(None);
                    }
                    following.retain(|&p| step.parents.contains(&graph.id(p)));
                    step.output
                } else {
                    following.retain(|&p| keep.as_ref().is_some_and(|bits| bits.contains(p)));
                    Some((CommitDiff::default(), Vec::new()))
                };
                if let Some((diff, files)) = output
                    && walk.selects_parent_count(parents.len())
                    && filter.within_date_filter(graph.time(pos))
                {
                    let Some(data) = walker.commit(pos)? else {
                        return Ok(None);
                    };
                    if filter.matches_with_mailmap(&Commit::parse(&data, hash)?, mailmap)?
                        && past_skip(&mut skip)
                    {
                        bytes = bytes.saturating_add(data.len());
                        if bytes > 512 * 1024 * 1024 {
                            return Err(limit_exceeded());
                        }
                        entries.push(HistoryEntry {
                            id,
                            shallow: false,
                            abbreviation: abbreviations.abbreviate(id)?,
                            source: tips[walker.source(pos)].1.clone(),
                            data,
                            display_parents: parents,
                            graph_parents: None,
                            skipped_graph_rows: Vec::new(),
                            decorations: decorations.remove(&id).unwrap_or_default(),
                            files,
                            name_status: options.diff == HistoryDiff::NameStatus,
                            diff,
                            mark: None,
                        });
                    }
                }
                if entries.len() < limit {
                    walker.advance(pos, &following)?;
                }
            }
            if !self
                .inner
                .object_database()?
                .covers_graph_positions(&rows, &walker.visited_rows())?
            {
                return Ok(None);
            }
            if walk.reverse {
                entries.reverse();
            }
            Ok(Some(entries))
        })?
    }
}
