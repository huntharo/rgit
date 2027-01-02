//! Read-only repository state for Git's long human status format.
//!
//! Everything here observes files another command left behind (C Git or
//! rgit): sequencer markers, the rebase todo lists, `BISECT_START`, the stash
//! reflog and the most recent checkout in the HEAD reflog. Nothing is written.

use crate::{Error, ObjectId, Repository, fsx::Anchor, log_show::Abbreviations};

const LIMIT: usize = 16 * 1024 * 1024;

/// How a detached HEAD relates to the last checkout recorded in its reflog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedFrom {
    /// A tag or remote-tracking name, a full ref name, or an abbreviated ID.
    pub label: Vec<u8>,
    /// HEAD still points at the checked-out commit.
    pub at: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebaseProgress {
    pub interactive: bool,
    /// Branch being rebased, without `refs/heads/`.
    pub branch: Option<Vec<u8>>,
    /// Abbreviated `onto` commit.
    pub onto: Vec<u8>,
    /// Commands already done and still to do, with abbreviated IDs.
    pub done: Vec<Vec<u8>>,
    pub todo: Vec<Vec<u8>>,
    /// Display path of the done list.
    pub done_path: Vec<u8>,
    /// Stopped by an `edit` command; `splitting` when HEAD moved since, which
    /// Git reports as splitting only while tracked files have unstaged edits.
    pub editing: bool,
    pub splitting: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Merge,
    Am { empty_patch: bool },
    Rebase(RebaseProgress),
    CherryPick(Option<Vec<u8>>),
    Revert(Option<Vec<u8>>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LongStatusContext {
    pub detached_from: Option<DetachedFrom>,
    pub operation: Option<Operation>,
    /// A merge in progress during an interactive rebase also reports the
    /// rebase todo state first.
    pub merge_rebase: Option<RebaseProgress>,
    /// `Some(branch)` while bisecting; the branch may be absent.
    pub bisect: Option<Option<Vec<u8>>>,
    pub stash_entries: usize,
}

impl Repository {
    /// Collect the operation, detached-HEAD and stash facts that the long
    /// status format reports.
    pub fn long_status_context(&self, stash: bool) -> Result<LongStatusContext, Error> {
        self.long_status_context_with_head(stash, None)
    }

    /// Like [`Self::long_status_context`], reusing an already-resolved HEAD
    /// branch/commit from [`StatusReport::branch`] to avoid re-reading `HEAD`
    /// and its branch reference.
    pub fn long_status_context_with_head(
        &self,
        stash: bool,
        resolved_head: Option<(bool, Option<ObjectId>)>,
    ) -> Result<LongStatusContext, Error> {
        let git = self.git_dir_anchor()?;
        let (on_branch, head_id) = match resolved_head {
            Some(pair) => pair,
            None => {
                let (head_name, head_id) = self.inner.head_reference()?;
                (head_name.is_some(), head_id.map(ObjectId::from))
            }
        };
        let mut context = LongStatusContext::default();
        let mut abbreviations = None;
        if !on_branch {
            context.detached_from = self.detached_from(head_id, &mut abbreviations)?;
        }
        let exists = |name: &[u8]| -> Result<bool, Error> { Ok(git.lstat(name)?.is_some()) };
        let rebase = if exists(b"rebase-merge")? {
            Some(self.rebase_progress(&git, b"rebase-merge", head_id, &mut abbreviations)?)
        } else {
            None
        };
        let am = if exists(b"rebase-apply")? {
            if exists(b"rebase-apply/applying")? || exists(b"rebase-apply/rgit-state")? {
                let patch = crate::store::read_optional(&git, b"rebase-apply/patch", LIMIT)?;
                Some(Operation::Am {
                    empty_patch: patch.is_some_and(|patch| patch.is_empty()),
                })
            } else {
                Some(Operation::Rebase(self.rebase_progress(
                    &git,
                    b"rebase-apply",
                    head_id,
                    &mut abbreviations,
                )?))
            }
        } else {
            None
        };
        let mut reftable_checked = false;
        let mut reftable_stack = None;
        let mut pseudo_ref = |name: &[u8]| -> Result<Option<Option<ObjectId>>, Error> {
            self.pseudo_ref_cached(&git, name, &mut reftable_checked, &mut reftable_stack)
        };
        context.operation = if pseudo_ref(b"MERGE_HEAD")?.is_some() {
            context.merge_rebase = rebase.filter(|progress| progress.interactive);
            Some(Operation::Merge)
        } else if let Some(am) = am {
            Some(am)
        } else if let Some(rebase) = rebase {
            Some(Operation::Rebase(rebase))
        } else if let Some(id) = pseudo_ref(b"CHERRY_PICK_HEAD")? {
            Some(Operation::CherryPick(
                self.marker_commit(id, &mut abbreviations)?,
            ))
        } else if let Some(id) = pseudo_ref(b"REVERT_HEAD")? {
            Some(Operation::Revert(
                self.marker_commit(id, &mut abbreviations)?,
            ))
        } else {
            None
        };
        if let Some(start) = crate::store::read_optional(&git, b"BISECT_START", LIMIT)? {
            let name = first_line(&start);
            context.bisect = Some(if name.is_empty() {
                None
            } else {
                Some(self.branch_or_abbrev(name, &mut abbreviations)?)
            });
        }
        if stash {
            context.stash_entries = self
                .inner
                .read_reflog(b"refs/stash", usize::MAX)?
                .map_or(0, |entries| entries.len());
        }
        Ok(context)
    }

    fn abbreviate_cached(
        &self,
        id: ObjectId,
        abbreviations: &mut Option<Abbreviations>,
    ) -> Result<String, Error> {
        let view = match abbreviations {
            Some(view) => view,
            None => abbreviations.insert(self.abbreviations(None)?),
        };
        view.abbreviate(id)
    }

    fn marker_commit(
        &self,
        id: Option<ObjectId>,
        abbreviations: &mut Option<Abbreviations>,
    ) -> Result<Option<Vec<u8>>, Error> {
        match id {
            Some(id) if !id.is_null() => Ok(Some(
                self.abbreviate_cached(id, abbreviations)?.into_bytes(),
            )),
            _ => Ok(None),
        }
    }

    /// A sequencer pseudo-ref: a file in the git directory, or (as C Git
    /// writes them) a record in the reftable stack. The outer option says
    /// whether it exists; the inner one holds a parsed object ID.
    fn pseudo_ref_cached(
        &self,
        git: &Anchor,
        name: &[u8],
        reftable_checked: &mut bool,
        reftable_stack: &mut Option<crate::reftable::Stack>,
    ) -> Result<Option<Option<ObjectId>>, Error> {
        if let Some(data) = crate::store::read_optional(git, name, LIMIT)? {
            return Ok(Some(ObjectId::from_hex(first_line(&data)).ok()));
        }
        if !*reftable_checked {
            *reftable_stack = self.inner.transport_reftable()?;
            *reftable_checked = true;
        }
        let Some(stack) = reftable_stack.as_ref() else {
            return Ok(None);
        };
        let snapshot = stack
            .snapshot()
            .map_err(|error| Error::Other(Box::new(error)))?;
        let hash = self.object_hash();
        // Newer tables override older ones; the merged snapshot is ordered.
        for entry in snapshot.into_iter().flat_map(|table| table.refs) {
            if entry.key != name {
                continue;
            }
            return Ok(match entry.record {
                crate::reftable::Record::Ref {
                    value:
                        crate::reftable::RefValue::Direct(id) | crate::reftable::RefValue::Peeled(id, _),
                    ..
                } => Some(
                    rgit_kernel::oid::Oid::from_bytes(hash, &id)
                        .ok()
                        .map(Into::into),
                ),
                crate::reftable::Record::Ref {
                    value: crate::reftable::RefValue::Deletion,
                    ..
                } => None,
                crate::reftable::Record::Ref { .. }
                | crate::reftable::Record::Log(_)
                | crate::reftable::Record::Object(_)
                | crate::reftable::Record::Index(_) => Some(None),
            });
        }
        Ok(None)
    }

    fn branch_or_abbrev(
        &self,
        name: &[u8],
        abbreviations: &mut Option<Abbreviations>,
    ) -> Result<Vec<u8>, Error> {
        if let Ok(id) = ObjectId::from_hex(name) {
            return Ok(self.abbreviate_cached(id, abbreviations)?.into_bytes());
        }
        Ok(name.strip_prefix(b"refs/heads/").unwrap_or(name).to_vec())
    }

    fn rebase_progress(
        &self,
        git: &Anchor,
        directory: &[u8],
        head: Option<ObjectId>,
        abbreviations: &mut Option<Abbreviations>,
    ) -> Result<RebaseProgress, Error> {
        let file = |name: &[u8]| -> Result<Option<Vec<u8>>, Error> {
            Ok(crate::store::read_optional(
                git,
                &[directory, b"/", name].concat(),
                LIMIT,
            )?)
        };
        let branch = file(b"head-name")?
            .map(|name| first_line(&name).to_vec())
            .filter(|name| name.starts_with(b"refs/heads/"))
            .map(|name| name[b"refs/heads/".len()..].to_vec());
        let onto = match file(b"onto")? {
            Some(onto) => self.branch_or_abbrev(first_line(&onto), abbreviations)?,
            None => Vec::new(),
        };
        let interactive = directory == b"rebase-merge" && file(b"interactive")?.is_some();
        let mut done = Vec::new();
        let mut todo = Vec::new();
        if interactive {
            for (name, list) in [(&b"done"[..], &mut done), (b"git-rebase-todo", &mut todo)] {
                if let Some(data) = file(name)? {
                    for line in data.split(|&byte| byte == b'\n') {
                        let line = line.strip_suffix(b"\r").unwrap_or(line).trim_ascii();
                        if line.is_empty() || line.starts_with(b"#") {
                            continue;
                        }
                        list.push(self.abbreviate_todo_line(line, abbreviations)?);
                    }
                }
            }
        }
        let amend = file(b"amend")?;
        let editing = amend.is_some();
        let splitting = amend.is_some_and(|amend| {
            ObjectId::from_hex(first_line(&amend))
                .ok()
                .is_some_and(|id| Some(id) != head)
        });
        let done_path = if self
            .work_dir()
            .is_some_and(|root| self.git_dir() == root.join(".git"))
        {
            [b".git/".as_slice(), directory, b"/done"].concat()
        } else {
            let mut path = self.git_dir().as_os_str().as_encoded_bytes().to_vec();
            path.extend_from_slice(b"/");
            path.extend_from_slice(directory);
            path.extend_from_slice(b"/done");
            path
        };
        Ok(RebaseProgress {
            interactive,
            branch,
            onto,
            done,
            todo,
            done_path,
            editing,
            splitting,
        })
    }

    /// Replace a full object ID in the second field with its abbreviation.
    fn abbreviate_todo_line(
        &self,
        line: &[u8],
        abbreviations: &mut Option<Abbreviations>,
    ) -> Result<Vec<u8>, Error> {
        let mut fields = line.splitn(3, |&byte| byte == b' ');
        let command = fields.next().unwrap_or_default();
        let Some(object) = fields.next() else {
            return Ok(line.to_vec());
        };
        let rest = fields.next();
        let Ok(id) = ObjectId::from_hex(object) else {
            return Ok(line.to_vec());
        };
        let mut out = command.to_vec();
        out.push(b' ');
        out.extend_from_slice(self.abbreviate_cached(id, abbreviations)?.as_bytes());
        if let Some(rest) = rest {
            out.push(b' ');
            out.extend_from_slice(rest);
        }
        Ok(out)
    }

    /// Git names a detached HEAD after the newest checkout in the HEAD reflog.
    fn detached_from(
        &self,
        head: Option<ObjectId>,
        abbreviations: &mut Option<Abbreviations>,
    ) -> Result<Option<DetachedFrom>, Error> {
        let Some(entries) = self.inner.read_reflog(b"HEAD", usize::MAX)? else {
            return Ok(None);
        };
        let Some((target, new)) = entries.iter().find_map(|entry| {
            crate::reflog::checkout_message(&entry.message).map(|(_, to)| (to.to_vec(), entry.new))
        }) else {
            return Ok(None);
        };
        let mut label = None;
        for candidate in crate::reflog::log_candidates(&target) {
            if candidate == b"HEAD" || !candidate.starts_with(b"refs/") {
                continue;
            }
            if let Ok(Some(id)) = self.inner.exact_ref_id(&candidate) {
                if ObjectId::from(id) == new {
                    let short = candidate
                        .strip_prefix(b"refs/tags/")
                        .or_else(|| candidate.strip_prefix(b"refs/remotes/"))
                        .unwrap_or(&candidate);
                    label = Some(short.to_vec());
                }
                break;
            }
        }
        let label = match label {
            Some(label) => label,
            None => self.abbreviate_cached(new, abbreviations)?.into_bytes(),
        };
        Ok(Some(DetachedFrom {
            label,
            at: head == Some(new),
        }))
    }
}

fn first_line(data: &[u8]) -> &[u8] {
    let line = data.split(|&byte| byte == b'\n').next().unwrap_or_default();
    line.strip_suffix(b"\r").unwrap_or(line).trim_ascii()
}
