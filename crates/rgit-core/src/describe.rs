//! Reachable tag descriptions based on commit ancestry.
use std::collections::HashMap;

use crate::inspection::store_corrupt;
use crate::log_show::Person;
use crate::rev_list::QueryWalk;
use crate::store::glob;
use crate::store::odb::ReadSession;
use crate::{BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository};

#[derive(Default)]
pub struct DescribeOptions<'a> {
    pub tags: bool,
    pub always: bool,
    pub exact_match: bool,
    pub long: bool,
    pub abbrev: Option<usize>,
    pub dirty: Option<&'a [u8]>,
    pub patterns: &'a [&'a BStr],
}

struct Tag {
    name: Vec<u8>,
    date: Option<i64>,
}

impl Repository {
    pub fn describe(
        &self,
        revision: Option<&BStr>,
        options: &DescribeOptions<'_>,
    ) -> Result<Vec<u8>, Error> {
        self.try_describe(revision, options)?
            .ok_or_else(|| store_corrupt("No tag can describe this commit"))
    }

    pub(crate) fn try_describe(
        &self,
        revision: Option<&BStr>,
        options: &DescribeOptions<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        if options.dirty.is_some() && revision.is_some() {
            return Err(Error::UnsupportedCapability("--dirty with a commit-ish"));
        }
        if options.long && options.abbrev == Some(0) {
            return Err(Error::UnsupportedCapability("--long with --abbrev=0"));
        }
        let id = self.commit_id(revision.unwrap_or(BStr::new(b"HEAD")))?;
        let db = self.inner.object_database()?;
        let mut reader = ReadSession::new(&db);
        let mut tags = HashMap::<ObjectId, Tag>::new();
        let mut pattern_budget = glob::budget();
        for reference in self
            .inner
            .query_refs(|name| name.starts_with(b"refs/tags/"), true)?
        {
            let Some(name) = reference.name.strip_prefix(b"refs/tags/") else {
                continue;
            };
            let mut matched = options.patterns.is_empty();
            for pattern in options.patterns {
                pattern_budget = pattern_budget
                    .checked_sub(pattern.len().saturating_mul(name.len() + 1))
                    .ok_or(crate::store::Error::Limit("describe tag matching"))?;
                if glob::wild(pattern, name, false, false) {
                    matched = true;
                    break;
                }
            }
            if !matched {
                continue;
            }
            let raw = reader.read(reference.oid)?;
            let (name, date) = if raw.kind == ObjectKind::Tag.kernel() {
                let mut name = name;
                let mut date = i64::MIN;
                for line in raw
                    .data
                    .split(|&byte| byte == b'\n')
                    .take_while(|line| !line.is_empty())
                {
                    if let Some(tag) = line.strip_prefix(b"tag ") {
                        name = tag;
                    }
                    if let Some(tagger) = line.strip_prefix(b"tagger ") {
                        date = Person::parse(tagger)?.seconds;
                    }
                }
                (name, Some(date))
            } else if options.tags && raw.kind == ObjectKind::Commit.kernel() {
                (name, None)
            } else {
                continue;
            };
            let (target, object) = reader.peel(reference.oid, None)?;
            if object.kind != ObjectKind::Commit.kernel() {
                continue;
            }
            let entry = tags.entry(target.into()).or_insert_with(|| Tag {
                name: name.to_vec(),
                date,
            });
            if date > entry.date {
                *entry = Tag {
                    name: name.to_vec(),
                    date,
                };
            }
        }
        let candidate = if let Some(tag) = tags.get(&id) {
            Some((tag, 0))
        } else if options.exact_match || tags.is_empty() {
            None
        } else {
            let mut walk = QueryWalk::new(self, GraphLimits::default())?;
            nearest_tag(&mut walk, id, &tags)?
        };

        let mut result = match candidate {
            Some((tag, distance)) => {
                let mut name = tag.name.clone();
                if (options.long || distance != 0) && options.abbrev != Some(0) {
                    let short = self.abbreviate_to(id, options.abbrev)?;
                    name.extend_from_slice(format!("-{distance}-g{short}").as_bytes());
                }
                name
            }
            None if options.always && !options.exact_match => {
                if options.abbrev == Some(0) {
                    id.to_string().into_bytes()
                } else {
                    self.abbreviate_to(id, options.abbrev)?.into_bytes()
                }
            }
            None => return Ok(None),
        };
        if let Some(mark) = options.dirty
            && self.describe_dirty(id)?
        {
            result.extend_from_slice(mark);
        }
        Ok(Some(result))
    }
    fn describe_dirty(&self, id: ObjectId) -> Result<bool, Error> {
        self.inspection_execution_policy()?;
        let worktree = self.worktree_anchor()?;
        let common = self.common_anchor()?;
        let index = self.index_entries()?;
        let head = self.tree_entries_at(&common, id)?;
        if index.iter().any(|entry| entry.stage != 0)
            || !crate::status::staged_changes(&head, &index).is_empty()
        {
            return Ok(true);
        }
        let mut reader =
            crate::diff::WorktreeRead::new(self, &worktree, &common, &index, std::iter::empty())?;
        for entry in index.iter().filter(|entry| entry.mode != 0o160000) {
            if reader.change(entry)?.is_some() {
                return Ok(true);
            }
        }
        if index.iter().any(|entry| entry.mode == 0o160000) {
            return Ok(self
                .submodule_status(false)?
                .iter()
                .any(|row| row.state == crate::submodule::SubmoduleState::Different));
        }
        Ok(false)
    }
}

fn nearest_tag<'a>(
    walk: &mut QueryWalk,
    id: ObjectId,
    tags: &'a HashMap<ObjectId, Tag>,
) -> Result<Option<(&'a Tag, usize)>, Error> {
    const LIMIT: usize = 10;
    let order = walk.ordered(id)?;
    let mut ancestors = HashMap::<ObjectId, u16>::new();
    let mut candidates = Vec::<(&Tag, usize)>::new();
    let mut winner = None;
    // Carry the candidate bits to parents as commits are visited in date
    // order. With clock skew, a shared parent may have been visited before
    // its candidate was discovered. That visit contributes to the distance.
    for id in &order {
        #[cfg(test)]
        tests::record_work(1);
        let mut mask = ancestors.remove(id).unwrap_or_default();
        if winner.is_none()
            && let Some(tag) = tags.get(id)
        {
            if candidates.len() == LIMIT {
                // Rank candidates at the cutoff. Further visits finish the
                // winner's distance without giving it a different rank.
                winner = candidates
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, (_, covered))| std::cmp::Reverse(*covered))
                    .map(|(index, _)| index);
            } else {
                mask |= 1 << candidates.len();
                candidates.push((tag, 0));
            }
        }
        for (index, (_, covered)) in candidates.iter_mut().enumerate() {
            #[cfg(test)]
            tests::record_work(1);
            *covered += usize::from(mask & (1 << index) != 0);
        }
        if mask != 0 {
            for parent in &walk.node(*id)?.parents {
                #[cfg(test)]
                tests::record_work(1);
                *ancestors.entry(*parent).or_default() |= mask;
            }
        }
    }
    if let Some(winner) = winner {
        let (tag, covered) = candidates[winner];
        return Ok(Some((tag, order.len() - covered)));
    }
    Ok(candidates
        .into_iter()
        .map(|(tag, covered)| (tag, order.len() - covered))
        .min_by_key(|(_, distance)| *distance))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rev_list::merge_chain;
    use std::cell::Cell;

    thread_local! {
        static WORK: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record_work(units: usize) {
        WORK.set(WORK.get() + units);
    }

    #[test]
    fn describe_candidate_and_parent_work_is_linear_with_dense_tags()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (repo, ids) = merge_chain(root.path(), 1000)?;
        let mut tags = HashMap::new();
        let mut previous = None;
        for (i, id) in ids.into_iter().enumerate() {
            let size = i + 1;
            if matches!(size, 10 | 100 | 1000) {
                let mut walk = QueryWalk::new(&repo, GraphLimits::default())?;
                WORK.set(0);
                let (tag, distance) =
                    nearest_tag(&mut walk, id, &tags)?.ok_or("missing nearest tag")?;
                assert_eq!(tag.name, format!("tag-{}", size - 1).as_bytes());
                assert_eq!(distance, 1);
                assert_eq!(walk.nodes.len(), size);
                let work = WORK.get();
                eprintln!("{size} commits used {work} tag-walk operations");
                assert!(work <= 13 * size, "{size} commits used {work} operations");
                if let Some(old) = previous {
                    assert!(
                        work <= 21 * old,
                        "10x commits used {old} -> {work} operations"
                    );
                }
                previous = Some(work);
            }
            tags.insert(
                id,
                Tag {
                    name: format!("tag-{size}").into_bytes(),
                    date: None,
                },
            );
        }
        Ok(())
    }
}
