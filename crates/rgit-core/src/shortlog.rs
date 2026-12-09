//! Group reachable commits by their stored author identity.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashSet},
};

use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository,
    inspection::{InspectionObjects, store_corrupt},
    log_show::Commit,
};

pub struct AuthorSummary {
    pub author: Vec<u8>,
    pub count: usize,
    pub subjects: Vec<Vec<u8>>,
}

impl Repository {
    pub fn shortlog(
        &self,
        revision: &BStr,
        include_email: bool,
        by_count: bool,
        summary_only: bool,
    ) -> Result<Vec<AuthorSummary>, Error> {
        let tip = self.commit_id(revision)?;
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        let shallow = self.history_boundaries(&common, limits)?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let mut seen = HashSet::new();
        let mut queued = vec![tip];
        let mut pending = BinaryHeap::<(i64, Reverse<usize>, ObjectId, Vec<u8>)>::new();
        let mut authors = BTreeMap::new();
        let mut bytes = 0usize;
        let mut links = 0usize;
        loop {
            for id in queued.drain(..) {
                if !seen.insert(id) {
                    continue;
                }
                let (kind, data) = objects.read(id)?;
                if kind != ObjectKind::Commit {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Commit,
                        actual: kind,
                    });
                }
                bytes = bytes.saturating_add(data.len());
                if seen.len() > limits.max_commits || bytes > 512 * 1024 * 1024 {
                    return Err(store_corrupt("Shortlog history limit exceeded"));
                }
                let commit = Commit::parse(&data, self.object_hash())?;
                pending.push((commit.committer.seconds, Reverse(seen.len()), id, data));
            }
            let Some((_, _, id, data)) = pending.pop() else {
                break;
            };
            let commit = Commit::parse(&data, self.object_hash())?;
            let mut author = commit.author.name.to_vec();
            if include_email {
                author.extend_from_slice(b" <");
                author.extend_from_slice(commit.author.email);
                author.push(b'>');
            }
            let group = authors
                .entry(author.clone())
                .or_insert_with(|| AuthorSummary {
                    author,
                    count: 0,
                    subjects: Vec::new(),
                });
            group.count += 1;
            if !summary_only {
                group.subjects.push(subject(commit.message));
            }
            if !shallow.contains(&id) {
                links = links.saturating_add(commit.parents.len());
                if links > limits.max_parent_links {
                    return Err(store_corrupt("Shortlog parent link limit exceeded"));
                }
                queued = commit.parents;
            }
        }
        let mut authors: Vec<_> = authors.into_values().collect();
        if by_count {
            authors.sort_by_key(|group| Reverse(group.count));
        }
        for group in &mut authors {
            group.subjects.reverse();
        }
        Ok(authors)
    }
}

pub(crate) fn subject(message: &[u8]) -> Vec<u8> {
    message
        .split(|&b| b == b'\n')
        .map(|line| line.trim_ascii())
        .skip_while(|line| line.is_empty())
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(&b' ')
}
