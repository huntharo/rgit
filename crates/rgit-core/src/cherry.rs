//! Find commits with an equivalent patch on the other side of a branch.

use std::collections::{HashMap, HashSet};

use crate::{
    BStr, Error, GraphLimits, ObjectId, Repository,
    diff::{diff_blob, render_patch},
    history_filter::TreeChanges,
    inspection::hash_chunks,
    log_show::{Commit, commit_subject},
    patch_id::{self, Mode},
    rev_list::{ListedCommit, QueryWalk, Side},
};

pub struct CherryCommit {
    pub id: ObjectId,
    pub equivalent: bool,
    pub subject: Vec<u8>,
}

impl Repository {
    pub fn cherry(
        &self,
        upstream: Option<&BStr>,
        head: Option<&BStr>,
        limit: Option<&BStr>,
        verbose: bool,
    ) -> Result<Vec<CherryCommit>, Error> {
        let upstream = match upstream {
            Some(name) => self.commit_id(name)?,
            None => {
                let (branch, _) = self.inner.head_reference()?;
                let (_, name) = branch
                    .as_deref()
                    .and_then(|name| name.strip_prefix(b"refs/heads/"))
                    .and_then(|name| crate::status::upstream(self.inner.config(), name))
                    .ok_or(Error::UnsupportedCapability(
                        "no upstream configured for the current branch",
                    ))?;
                self.commit_id(BStr::new(&name))?
            }
        };
        let head = self.commit_id(head.unwrap_or_else(|| BStr::new(b"HEAD")))?;
        let limit = limit.map(|rev| self.commit_id(rev)).transpose()?;
        self.cherry_between(upstream, head, limit, verbose)
    }

    pub(crate) fn cherry_between(
        &self,
        upstream: ObjectId,
        head: ObjectId,
        limit: Option<ObjectId>,
        verbose: bool,
    ) -> Result<Vec<CherryCommit>, Error> {
        let mut walk = QueryWalk::new(self, GraphLimits::default())?;
        let head_history = walk.reachable([head])?;
        let mut excluded = walk.reachable([upstream])?;
        let upstream_only = walk.ordered_excluding(upstream, &head_history)?;
        excluded.extend(walk.reachable(limit)?);
        let mut picks = walk.ordered_excluding(head, &excluded)?;
        picks.reverse();

        let mut signatures = Signatures {
            trees: TreeChanges::new(self)?,
            ids: HashMap::new(),
            bytes: 0,
        };
        let mut upstream_ids = HashSet::new();
        for id in upstream_only {
            if let Some(signature) = signatures.signature(&mut walk, id)? {
                upstream_ids.insert(signature);
            }
        }

        let mut result = Vec::new();
        for id in picks {
            if walk.node(id)?.parents.len() > 1 {
                continue;
            }
            let equivalent = signatures
                .signature(&mut walk, id)?
                .is_some_and(|signature| upstream_ids.contains(&signature));
            let subject = if verbose {
                let (_, data) = signatures.trees.objects.read(id)?;
                commit_subject(Commit::parse(&data, self.object_hash())?.message)
            } else {
                Vec::new()
            };
            result.push(CherryCommit {
                id,
                equivalent,
                subject,
            });
        }
        Ok(result)
    }
}

pub(crate) fn equivalent(
    repo: &Repository,
    walk: &mut QueryWalk,
    commits: &[ListedCommit],
) -> Result<HashSet<ObjectId>, Error> {
    let mut signatures = Signatures {
        trees: TreeChanges::new(repo)?,
        ids: HashMap::new(),
        bytes: 0,
    };
    let mut ids = [HashSet::new(), HashSet::new()];
    let mut candidates = Vec::new();
    for row in commits {
        if let Some(signature) = signatures.signature(walk, row.id)? {
            let side = usize::from(row.side == Side::Right);
            ids[side].insert(signature);
            candidates.push((row.id, signature, side));
        }
    }
    Ok(candidates
        .into_iter()
        .filter_map(|(id, signature, side)| ids[1 - side].contains(&signature).then_some(id))
        .collect())
}

struct Signatures {
    trees: TreeChanges,
    ids: HashMap<(Option<ObjectId>, ObjectId), Option<ObjectId>>,
    bytes: usize,
}

impl Signatures {
    fn signature(&mut self, walk: &mut QueryWalk, id: ObjectId) -> Result<Option<ObjectId>, Error> {
        let row = walk.node(id)?;
        if row.parents.len() > 1 {
            return Ok(None);
        }
        let tree = row.tree;
        let parent = row.parents.first().copied();
        let old = parent
            .map(|id| walk.node(id).map(|row| row.tree))
            .transpose()?;
        if let Some(&signature) = self.ids.get(&(old, tree)) {
            return Ok(signature);
        }
        let mut patch = Vec::new();
        let mut file_ids = Vec::new();
        for (path, row) in self.trees.between(old, tree, &[])? {
            let mut version = |entry| diff_blob(&mut self.trees.objects, entry);
            let before = row.before.as_ref().map(&mut version).transpose()?;
            let after = row.after.as_ref().map(&mut version).transpose()?;
            self.bytes = self
                .bytes
                .saturating_add(before.as_ref().map_or(0, |v| v.data.len()))
                .saturating_add(after.as_ref().map_or(0, |v| v.data.len()));
            if self.bytes > 512 * 1024 * 1024 {
                return Err(Error::GraphLimit {
                    resource: "cherry blob bytes",
                    limit: 512 * 1024 * 1024,
                });
            }
            if before
                .as_ref()
                .zip(after.as_ref())
                .is_some_and(|(a, b)| a.mode & 0o170000 != b.mode & 0o170000)
            {
                render_patch(&mut patch, &path, before.as_ref(), None)?;
                render_patch(&mut patch, &path, None, after.as_ref())?;
            } else {
                render_patch(&mut patch, &path, before.as_ref(), after.as_ref())?;
            }
            patch_id::read(patch.as_slice(), id.kind(), Mode::Stable, |entry| {
                file_ids.push(entry.patch);
                Ok(())
            })?;
            patch.clear();
        }
        file_ids.sort_unstable();
        let signature = if file_ids.is_empty() {
            None
        } else {
            let chunks = file_ids.iter().map(ObjectId::as_slice).collect::<Vec<_>>();
            Some(hash_chunks(id.kind(), &chunks)?)
        };
        self.ids.insert((old, tree), signature);
        Ok(signature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::{CommitRequest, InitOptions, Signature};

    #[test]
    fn cherry_signature_work_scales_with_distinct_tree_pairs() -> Result<(), Error> {
        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &InitOptions::default())?;
        let signature = Signature {
            name: b"Oracle".to_vec(),
            email: b"oracle@example.invalid".to_vec(),
            seconds: 1_000_000_000,
            offset_minutes: 0,
        };
        let request = CommitRequest {
            message: b"append\n".to_vec(),
            author: signature.clone(),
            committer: signature,
            allow_empty: false,
        };
        let mut commits = Vec::new();
        for i in 0..1000 {
            let blob = repo.write_blob(format!("{i:04}\n").as_bytes())?;
            let tree = repo.mktree(
                format!("100644 blob {blob}\ttest\n").as_bytes(),
                false,
                false,
            )?;
            let parents: Vec<_> = commits.last().copied().into_iter().collect();
            commits.push(repo.commit_tree(tree, &parents, &request)?);
        }
        for count in [10, 100, 1000] {
            let mut walk = QueryWalk::new(&repo, GraphLimits::default())?;
            let rows = walk.ordered(commits[count - 1])?;
            let mut signatures = Signatures {
                trees: TreeChanges::new(&repo)?,
                ids: HashMap::new(),
                bytes: 0,
            };
            let mut distinct = HashSet::new();
            for &id in &rows {
                distinct.extend(signatures.signature(&mut walk, id)?);
            }
            assert_eq!(distinct.len(), count);
            assert_eq!(walk.nodes.len(), count);
            assert_eq!(signatures.ids.len(), count);
            assert_eq!(signatures.bytes, 10 * count - 5);
            for id in rows {
                assert!(signatures.signature(&mut walk, id)?.is_some());
            }
            assert_eq!(signatures.bytes, 10 * count - 5);
        }
        Ok(())
    }
}
