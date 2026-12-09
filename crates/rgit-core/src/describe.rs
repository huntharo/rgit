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
            let order = walk.ordered(id)?;
            let mut best = None;
            let mut best_distance = usize::MAX;
            // Git's default candidate limit is ten tags encountered in date order.
            for (candidate, tag) in order
                .iter()
                .filter_map(|id| Some((*id, tags.get(id)?)))
                .take(10)
            {
                let distance = order.len() - walk.reachable([candidate])?.len();
                if distance < best_distance {
                    best = Some((tag, distance));
                    best_distance = distance;
                }
            }
            best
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
