//! History selections which need more than the usual per-commit predicate.
use super::*;
use crate::history_filter::{
    line_trace::{TraceOptions, TraceState},
    past_skip,
};
use crate::log_show::{CommitDiff, HistoryDiff, HistoryEntry};
use crate::rev_list::PatchEquivalence;

type LineOutput = (CommitDiff, Vec<crate::log_show::FileChange>);

impl Walker<'_> {
    /// Follow only the selected parent until a merge splits the claim.
    /// From that point, release rows in full topological order: even an
    /// edge which carries no lines can order two outstanding claims.
    /// Only rows with a claim need Bloom or tree lookups.
    fn line_next(
        &mut self,
        trace: &mut TraceState<'_>,
        path: &[u8],
    ) -> Result<Option<(u32, LineOutput)>, Error> {
        while trace.pending()
            && let Some(pos) = self.next()?
        {
            let graph = &self.graph;
            let id = graph.id(pos);
            let raw = graph.parents(pos).to_vec();
            let Some(current) = trace.path(id) else {
                self.advance(pos, &raw)?;
                continue;
            };
            let (next, output) = if self.options.use_bloom
                && !raw.is_empty()
                && current == path
                && graph.unchanged(pos)
            {
                trace.carry(id, graph.id(raw[0]))?;
                (Some(raw[0]), None)
            } else {
                let parents: Vec<_> = raw.iter().map(|&p| graph.id(p)).collect();
                let step = trace.step(
                    &mut self.changes,
                    id,
                    graph.tree(pos)?,
                    &parents,
                    |parent| {
                        let row = if parents.first() == Some(&parent) {
                            raw[0]
                        } else {
                            graph.position(parent).ok_or(Error::GraphCycle)?
                        };
                        graph.tree(row)
                    },
                    |_| false,
                )?;
                if step.parents.len() > 1 && !self.waits() {
                    self.options.order = Order::Topo;
                    self.ready = Ready::Stack(Vec::new());
                    self.enqueue(pos)?;
                }
                let next = step.parents.first().and_then(|parent| {
                    parents
                        .iter()
                        .position(|p| p == parent)
                        .map(|index| raw[index])
                });
                (next, step.output)
            };
            if self.waits() {
                self.advance(pos, &raw)?;
            } else if let Some(parent) = next {
                self.advance(pos, &[parent])?;
            }
            if let Some(output) = output {
                return Ok(Some((pos, output)));
            }
        }
        Ok(None)
    }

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
                let specs = Pathspecs::with_attributes(&self.inner, options.paths)?;
                if walk.order == Order::Date {
                    if self.has_history_overrides(&common, limits)?
                        || !crate::replace::for_reads(&self.inner)?.is_empty()
                    {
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
                                None,
                            )
                        },
                    )?
                    .unwrap_or(Ok(None));
                }
                let mut objects = InspectionObjects::new(self, &common)?;
                let (tips, exclusions) = self.log_starts(revisions, walk, &mut objects)?;
                if tips.len() == 1 && exclusions.is_empty() {
                    let mut changes = TreeChanges::with_reader_for_repo(self, objects)?;
                    return self
                        .history_lazy_odb_fast(
                            &tips,
                            self.parent_overrides(&common, limits)?,
                            options,
                            &specs,
                            &mut changes,
                            &mut options.filters.compile()?,
                            &mut None,
                            &mut self.abbreviations_for(options.abbreviation, walk.max_count)?,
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
            let mut check: HashSet<_> = graph.indexed_entries(&starts).collect();
            let bottoms = starts.split_off(tips.len());
            let Some(mut walker) = Walker::new(
                self,
                graph,
                changes,
                damaged,
                WalkOptions {
                    order: Order::Default,
                    first_parent: walk.first_parent,
                    since: options.filters.since,
                    use_bloom: !keys.is_empty(),
                    max_count: walk.max_count,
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
            for &pos in &check {
                if walker.commit(pos)?.is_none() {
                    return Ok(None);
                }
            }
            let keep = walk
                .ancestry_path
                .then(|| walker.descendants(&starts, &bottoms))
                .transpose()?;
            let mut abbreviations = self.abbreviations_for(options.abbreviation, walk.max_count)?;
            let mut trace = if let Some(spec) = line {
                if walker.graph.saturated(starts[0]) {
                    return Ok(None);
                }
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
            while entries.len() < limit {
                let (pos, (diff, files)) = if let (Some(trace), Some(spec)) = (&mut trace, line) {
                    let Some(next) = walker.line_next(trace, &spec.path)? else {
                        break;
                    };
                    next
                } else {
                    let Some(pos) = walker.next()? else { break };
                    if keep.as_ref().is_some_and(|keep| !keep.contains(pos)) {
                        continue;
                    }
                    (pos, (CommitDiff::default(), Vec::new()))
                };
                let graph = &walker.graph;
                let id = graph.id(pos);
                let mut following = graph.parents(pos).to_vec();
                let parents: Vec<_> = following.iter().map(|&p| graph.id(p)).collect();
                if walk.selects_parent_count(parents.len())
                    && filter.within_date_filter(graph.time(pos))
                {
                    let Some(data) = walker.commit(pos)? else {
                        return Ok(None);
                    };
                    if line.is_none() {
                        check.insert(pos);
                    }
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
                if line.is_none() && entries.len() < limit {
                    following.retain(|&p| keep.as_ref().is_some_and(|bits| bits.contains(p)));
                    walker.advance(pos, &following)?;
                }
            }
            // Checked the entry and every shown commit against its row.
            // Passed line-history rows require no object probe (ADR 0002).
            if line.is_none() {
                let mut unchecked = walker.visited_rows();
                unchecked.retain(|pos| !check.contains(pos));
                if !unchecked.is_empty()
                    && !rows.covered(&self.inner.object_database()?, &unchecked)?
                {
                    return Ok(None);
                }
            }
            if walk.reverse {
                entries.reverse();
            }
            Ok(Some(entries))
        })?
    }
}
