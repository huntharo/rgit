//! Bare-repository-safe in-memory commit replay (`rgit replay`).
//!
//! Replays commit ranges onto a new base or advances a branch without touching
//! any worktree or index. Conflicts exit cleanly without mutating references;
//! `--ref-action=update` publishes all reference updates atomically under
//! ADR-0003 compare-and-swap locks on both `files` and `reftable` backends.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository,
    log_show::Commit,
    plumbing::ObjectReader,
    rev_list::{Order, RevListOptions},
    store,
    write::{RefAction, RefEdit, RefExpectation, RefLog, Signature},
};

/// Where replayed commits are placed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayTarget {
    /// Replay commits onto an arbitrary commit-ish and update branch refs in
    /// the revision range (plus any contained branches when `--contained`).
    Onto(Vec<u8>),
    /// Replay linear commits onto `<branch>` and advance only `<branch>`.
    Advance(Vec<u8>),
}

/// How reference updates produced by replay are handled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReplayRefAction {
    /// Emit `update <refname> <new-oid> <old-oid>` lines without mutating refs.
    #[default]
    Print,
    /// Atomically publish all ref updates under compare-and-swap locks.
    Update,
}

/// Configuration for [`Repository::replay_commits`].
#[derive(Clone, Debug)]
pub struct ReplayOptions {
    pub target: ReplayTarget,
    pub contained: bool,
    pub ref_action: ReplayRefAction,
    pub ranges: Vec<Vec<u8>>,
    /// Committer identity for newly created commits and reflogs. When `None`,
    /// each replayed commit preserves its original committer header.
    pub committer: Option<Signature>,
}

/// One reference update planned (and optionally published) by replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayRefUpdate {
    pub name: Vec<u8>,
    pub new_id: ObjectId,
    pub old_id: ObjectId,
}

/// Outcome of a replay run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayOutcome {
    /// All commits replayed cleanly. Contains every planned ref update.
    Clean(Vec<ReplayRefUpdate>),
    /// A 3-way tree merge conflicted. No references were mutated.
    Conflict,
}

impl Repository {
    /// Replay commits in `options.ranges` in memory without requiring a
    /// worktree.
    pub fn replay_commits(&self, options: &ReplayOptions) -> Result<ReplayOutcome, Error> {
        if options.ranges.is_empty() {
            return Err(Error::UnsupportedCapability(
                "replay requires at least one revision range",
            ));
        }
        if matches!(options.target, ReplayTarget::Advance(_)) && options.contained {
            return Err(Error::UnsupportedCapability(
                "options '--advance' and '--contained' cannot be used together",
            ));
        }

        // Validate target commit / branch before doing any work.
        let (onto_id, advance_ref) = match &options.target {
            ReplayTarget::Onto(rev) => (self.commit_id(BStr::new(rev))?, None),
            ReplayTarget::Advance(branch) => {
                let (full_ref, old_id) = self.resolve_advance_branch(branch)?;
                (old_id, Some((full_ref, old_id)))
            }
        };

        // Parse positive ref candidates from range arguments.
        let mut update_refs: BTreeMap<Vec<u8>, ObjectId> = BTreeMap::new();
        let mut positive_tips: Vec<ObjectId> = Vec::new();
        for range in &options.ranges {
            for pos in positive_tokens(range) {
                let tip_id = self.commit_id(BStr::new(pos))?;
                if !positive_tips.contains(&tip_id) {
                    positive_tips.push(tip_id);
                }
                if advance_ref.is_none()
                    && let Some(full_ref) = self.unadorned_update_ref(pos)?
                {
                    update_refs.insert(full_ref, tip_id);
                }
            }
        }

        if advance_ref.is_some() && positive_tips.len() > 1 {
            return Err(Error::UnsupportedCapability(
                "--advance cannot be used with multiple revision tips",
            ));
        }

        // Walk commits in topological oldest-first order (parents before children).
        let range_bstrs: Vec<&BStr> = options.ranges.iter().map(BStr::new).collect();
        let walk = self.rev_list(
            &range_bstrs,
            &RevListOptions {
                order: Order::Topo,
                reverse: true,
                ..RevListOptions::default()
            },
            GraphLimits::default(),
        )?;

        let commit_ids: Vec<ObjectId> = walk.commits.iter().map(|c| c.id).collect();
        if commit_ids.is_empty() {
            if let Some((full_ref, old_id)) = advance_ref {
                return Ok(ReplayOutcome::Clean(vec![ReplayRefUpdate {
                    name: full_ref,
                    new_id: old_id,
                    old_id,
                }]));
            }
            return Ok(ReplayOutcome::Clean(Vec::new()));
        }

        let hash = self.object_hash();
        let mut reader = ObjectReader::new(self)?;

        // Preflight every commit in the range before creating any objects:
        // reject merge commits up front.
        let mut raw_commits: Vec<(ObjectId, Vec<u8>)> = Vec::with_capacity(commit_ids.len());
        for &id in &commit_ids {
            let obj = reader.by_id(id)?;
            if obj.kind != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual: obj.kind,
                });
            }
            let parsed = Commit::parse(&obj.data, hash)?;
            if parsed.parents.len() > 1 {
                return Err(Error::UnsupportedCapability(
                    "replaying merge commits is not supported",
                ));
            }
            raw_commits.push((id, obj.data));
        }

        // With `--contained`, include every local branch pointing at any commit
        // in the replayed set.
        if options.contained {
            let set: HashSet<ObjectId> = commit_ids.iter().copied().collect();
            for reference in self.references()? {
                if reference.name.starts_with(b"refs/heads/")
                    && let Ok(cid) = self.commit_id(BStr::new(&reference.name))
                    && set.contains(&cid)
                {
                    update_refs.entry(reference.name).or_insert(cid);
                }
            }
        }

        let mut tree_cache: HashMap<ObjectId, ObjectId> = HashMap::new();
        let mut replayed: HashMap<ObjectId, ObjectId> = HashMap::new();
        let mut last_id = onto_id;
        let mut fallback_committer: Option<Signature> = None;

        for (orig_id, raw) in &raw_commits {
            let commit = Commit::parse(raw, hash)?;
            let orig_parent = commit.parents.first().copied();
            let new_parent = orig_parent
                .and_then(|p| replayed.get(&p).copied())
                .unwrap_or(onto_id);

            if fallback_committer.is_none() {
                fallback_committer = Some(signature_from_person(&commit.committer)?);
            }

            // Fast-forward reuse: if the commit's parent did not move, keep the
            // original commit object unmodified.
            if orig_parent == Some(new_parent) {
                replayed.insert(*orig_id, *orig_id);
                tree_cache.insert(*orig_id, commit.tree);
                last_id = *orig_id;
                continue;
            }

            let ours_hex = new_parent.to_string();
            let theirs_hex = orig_id.to_string();
            let base_hex = orig_parent.map(|p| p.to_string());

            let merged = self.merge_tree_with_policy(
                BStr::new(ours_hex.as_bytes()),
                BStr::new(theirs_hex.as_bytes()),
                base_hex.as_deref().map(|s| BStr::new(s.as_bytes())),
                true,
            )?;

            if !merged.conflicts.is_empty() {
                return Ok(ReplayOutcome::Conflict);
            }

            let base_tree = match orig_parent {
                Some(p) => commit_tree_id(&mut reader, &mut tree_cache, p, hash)?,
                None => ObjectId::empty_tree(hash),
            };
            let new_parent_tree = commit_tree_id(&mut reader, &mut tree_cache, new_parent, hash)?;

            // Drop non-empty commits whose changes are already present on the
            // new base; preserve commits that were originally empty.
            let originally_empty = commit.tree == base_tree;
            let result_empty = merged.id == new_parent_tree;
            if !originally_empty && result_empty {
                replayed.insert(*orig_id, new_parent);
                last_id = new_parent;
                continue;
            }

            let new_commit_data =
                build_replayed_commit(merged.id, new_parent, &commit, options.committer.as_ref())?;
            let new_id = self.write_loose_object(ObjectKind::Commit, &new_commit_data)?;
            replayed.insert(*orig_id, new_id);
            tree_cache.insert(new_id, merged.id);
            last_id = new_id;
        }

        let updates = if let Some((full_ref, old_id)) = advance_ref {
            vec![ReplayRefUpdate {
                name: full_ref,
                new_id: last_id,
                old_id,
            }]
        } else {
            let mut list = Vec::new();
            for (name, old_id) in update_refs {
                if let Some(&new_id) = replayed.get(&old_id) {
                    list.push(ReplayRefUpdate {
                        name,
                        new_id,
                        old_id,
                    });
                }
            }
            list
        };

        if options.ref_action == ReplayRefAction::Update && !updates.is_empty() {
            let committer = match &options.committer {
                Some(sig) => sig.clone(),
                None => match fallback_committer {
                    Some(sig) => sig,
                    None => {
                        let obj = reader.by_id(onto_id)?;
                        let parsed = Commit::parse(&obj.data, hash)?;
                        signature_from_person(&parsed.committer)?
                    }
                },
            };
            let edits: Vec<RefEdit> = updates
                .iter()
                .map(|u| RefEdit {
                    name: u.name.clone(),
                    action: RefAction::Set(u.new_id),
                    expected: RefExpectation::MustEqual(u.old_id),
                })
                .collect();
            let log = RefLog {
                committer,
                message: b"replay".to_vec(),
            };
            self.edit_refs(&edits, &log, || Ok(true))?;
        }

        Ok(ReplayOutcome::Clean(updates))
    }

    fn resolve_advance_branch(&self, branch: &[u8]) -> Result<(Vec<u8>, ObjectId), Error> {
        let full = if branch.starts_with(b"refs/heads/") {
            branch.to_vec()
        } else if branch.starts_with(b"refs/") {
            return Err(Error::InvalidRefName(branch.to_vec()));
        } else {
            let mut full = Vec::with_capacity(b"refs/heads/".len() + branch.len());
            full.extend_from_slice(b"refs/heads/");
            full.extend_from_slice(branch);
            full
        };
        if rgit_kernel::refname::validate_refname(&full).is_err() {
            return Err(Error::InvalidRefName(full));
        }
        let Some(oid) = self.inner.exact_ref_id(&full)? else {
            return Err(store::Error::MissingRef(full).into());
        };
        let commit_id = self.commit_id(BStr::new(ObjectId::from(oid).to_string().as_bytes()))?;
        Ok((full, commit_id))
    }

    /// If `token` is an unadorned branch/reference name (or symbolic `HEAD`),
    /// return its full ref name for `--onto` ref-update tracking.
    fn unadorned_update_ref(&self, token: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        if token.is_empty()
            || token.contains(&b'^')
            || token.contains(&b'~')
            || token.contains(&b':')
            || token.windows(2).any(|w| w == b"@{")
        {
            return Ok(None);
        }
        if token == b"HEAD" || token == b"@" {
            let (target, _) = self.inner.head_reference()?;
            return Ok(target);
        }
        if let Some(full) = self.inner.reference_full_name(token)? {
            return Ok(Some(full));
        }
        Ok(None)
    }
}

/// Extract positive revision tokens from a single revision-range operand.
fn positive_tokens(arg: &[u8]) -> Vec<&[u8]> {
    if arg.starts_with(b"^") {
        return Vec::new();
    }
    if let Some(pos) = arg.windows(3).position(|w| w == b"...") {
        let left = if pos == 0 {
            b"HEAD".as_slice()
        } else {
            &arg[..pos]
        };
        let right_raw = &arg[pos + 3..];
        let right = if right_raw.is_empty() {
            b"HEAD".as_slice()
        } else {
            right_raw
        };
        return vec![left, right];
    }
    if let Some(pos) = arg.windows(2).position(|w| w == b"..") {
        let right_raw = &arg[pos + 2..];
        let right = if right_raw.is_empty() {
            b"HEAD".as_slice()
        } else {
            right_raw
        };
        return vec![right];
    }
    vec![arg]
}

fn commit_tree_id(
    reader: &mut ObjectReader<'_>,
    cache: &mut HashMap<ObjectId, ObjectId>,
    commit_id: ObjectId,
    hash: store::HashKind,
) -> Result<ObjectId, Error> {
    if let Some(&tree) = cache.get(&commit_id) {
        return Ok(tree);
    }
    let obj = reader.by_id(commit_id)?;
    if obj.kind != ObjectKind::Commit {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Commit,
            actual: obj.kind,
        });
    }
    let tree = Commit::parse(&obj.data, hash)?.tree;
    cache.insert(commit_id, tree);
    Ok(tree)
}

fn build_replayed_commit(
    tree: ObjectId,
    parent: ObjectId,
    orig: &Commit<'_>,
    committer: Option<&Signature>,
) -> Result<Vec<u8>, Error> {
    let mut data = Vec::with_capacity(256 + orig.message.len());
    data.extend_from_slice(format!("tree {tree}\n").as_bytes());
    data.extend_from_slice(format!("parent {parent}\n").as_bytes());
    data.extend_from_slice(b"author ");
    data.extend_from_slice(orig.author.raw);
    data.push(b'\n');
    data.extend_from_slice(b"committer ");
    match committer {
        Some(sig) => format_signature_into(sig, &mut data),
        None => data.extend_from_slice(orig.committer.raw),
    }
    data.push(b'\n');
    if let Some(encoding) = orig.encoding {
        data.extend_from_slice(b"encoding ");
        data.extend_from_slice(encoding);
        data.push(b'\n');
    }
    data.push(b'\n');
    data.extend_from_slice(orig.message);
    Ok(data)
}

fn format_signature_into(signature: &Signature, out: &mut Vec<u8>) {
    out.extend_from_slice(&signature.name);
    out.extend_from_slice(b" <");
    out.extend_from_slice(&signature.email);
    out.extend_from_slice(b"> ");
    let sign = if signature.offset_minutes < 0 {
        '-'
    } else {
        '+'
    };
    let offset = signature.offset_minutes.unsigned_abs();
    out.extend_from_slice(
        format!(
            "{} {sign}{:02}{:02}",
            signature.seconds,
            offset / 60,
            offset % 60
        )
        .as_bytes(),
    );
}

fn signature_from_person(person: &crate::log_show::Person<'_>) -> Result<Signature, Error> {
    let z = person.zone.as_bytes();
    let sign = if z.first() == Some(&b'-') {
        -1i32
    } else {
        1i32
    };
    let hours: i32 = person.zone[1..3].parse().unwrap_or(0);
    let mins: i32 = person.zone[3..5].parse().unwrap_or(0);
    Ok(Signature {
        name: person.name.to_vec(),
        email: person.email.to_vec(),
        seconds: person.seconds,
        offset_minutes: sign * (hours * 60 + mins),
    })
}
