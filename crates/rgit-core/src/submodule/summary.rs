//! `diff --submodule=log|diff` presentation of gitlink changes.
use crate::diff::{DiffRequest, DiffSource};
use crate::fsx::Anchor;
use crate::log_show::{commit_subject, split_message};
use crate::rev_list::{RevListOptions, Side};
use crate::{BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository};

use super::open_child;

/// How `diff` presents a changed gitlink.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SubmoduleFormat {
    /// `Subproject commit <id>` lines, as for any other text.
    #[default]
    Short,
    /// A header and the first-parent commit subjects between the endpoints.
    Log,
    /// A header and the submodule's own patch with prefixed paths.
    Diff,
}

impl SubmoduleFormat {
    pub fn parse(value: &[u8]) -> Result<Self, Error> {
        match value {
            b"short" => Ok(Self::Short),
            b"log" => Ok(Self::Log),
            b"diff" => Ok(Self::Diff),
            _ => Err(Error::UnsupportedCapability("diff --submodule format")),
        }
    }
}

/// One changed gitlink as seen by a superproject diff.
pub(crate) struct GitlinkChange<'a> {
    pub(crate) path: &'a [u8],
    pub(crate) old: Option<ObjectId>,
    pub(crate) new: Option<ObjectId>,
    pub(crate) modified: bool,
    pub(crate) untracked: bool,
    /// The new side is the checked-out submodule worktree.
    pub(crate) worktree: bool,
}

pub struct SubmoduleSummary {
    pub path: Vec<u8>,
    pub old: String,
    pub new: String,
    pub count: usize,
    pub subjects: Vec<(Side, Vec<u8>)>,
}

const MAX_LOG: usize = 100_000;

impl Repository {
    pub(crate) fn has_module_commit(&self, id: ObjectId) -> Result<bool, Error> {
        has_commit(self, id)
    }

    pub fn submodule_summary(
        &self,
        revision: Option<&BStr>,
        cached: bool,
        files: bool,
        paths: &[Vec<u8>],
        limit: Option<usize>,
    ) -> Result<Vec<SubmoduleSummary>, Error> {
        use std::collections::BTreeMap;
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        let filter = crate::pathspec::Pathspecs::new(paths)?;
        let index = self.index_entries()?;
        let before = if files {
            index.clone()
        } else if let Some(rev) = revision {
            self.tree_entries(rev)?
        } else {
            self.head_entries(&self.git_dir_anchor()?, &self.common_anchor()?)?
        };
        let mut links = BTreeMap::new();
        for entry in before
            .into_iter()
            .filter(|e| e.mode == super::GITLINK && e.stage == 0)
        {
            links.insert(entry.path, (Some(entry.id), None));
        }
        for entry in index
            .into_iter()
            .filter(|e| e.mode == super::GITLINK && e.stage == 0)
        {
            links.entry(entry.path).or_default().1 = Some(entry.id);
        }
        let mut summaries = Vec::new();
        for (path, (old, mut new)) in links {
            if !filter.is_match(&path)? {
                continue;
            }
            if !cached && new.is_some() {
                let wt = self.worktree_anchor()?;
                if let Some(child) = open_child(&wt, &self.common_anchor()?, &path)? {
                    new = child.inner.head_id()?.map(ObjectId::from).or(new);
                } else if wt.lstat(&path)?.is_none() {
                    new = None;
                }
            }
            if old == new {
                continue;
            }
            let child = self.lookup_gitlink(&path, Self::gitlink_metadata)?;
            let short = |id: Option<ObjectId>| -> Result<String, Error> {
                match (&child, id) {
                    (Some(child), Some(id)) if has_commit(child, id)? => child.abbreviate(id),
                    (_, Some(id)) => Ok(id.to_string()[..7].to_owned()),
                    (_, None) => Ok("0000000".to_owned()),
                }
            };
            let mut row = SubmoduleSummary {
                path,
                old: short(old)?,
                new: short(new)?,
                count: 0,
                subjects: Vec::new(),
            };
            if let (Some(child), Some(new)) = (child, new)
                && has_commit(&child, new)?
                && old
                    .map(|id| has_commit(&child, id))
                    .transpose()?
                    .unwrap_or(true)
            {
                let range = old.map_or_else(|| new.to_string(), |old| format!("{old}...{new}"));
                let commits = child
                    .rev_list(
                        &[BStr::new(range.as_bytes())],
                        &RevListOptions {
                            first_parent: true,
                            max_count: Some(MAX_LOG + 1),
                            ..RevListOptions::default()
                        },
                        GraphLimits::default(),
                    )?
                    .commits;
                if commits.len() > MAX_LOG {
                    return Err(crate::store::Error::Limit("submodule summary").into());
                }
                row.count = commits.len();
                let db = child.inner.object_database()?;
                let mut reader = crate::store::odb::ReadSession::new(&db);
                let take = if old.is_none() {
                    1
                } else {
                    limit.unwrap_or(MAX_LOG)
                };
                for commit in commits.into_iter().take(take) {
                    let object = reader.read(commit.id.oid())?;
                    let (_, message) = split_message(&object.data)?;
                    row.subjects.push((commit.side, commit_subject(message)));
                }
            }
            summaries.push(row);
        }
        Ok(summaries)
    }

    /// The `diff.submodule` presentation, defaulting to `short`.
    pub fn diff_submodule_format(&self) -> Result<SubmoduleFormat, Error> {
        self.config_value("diff.submodule")
            .map(SubmoduleFormat::parse)
            .transpose()
            .map(Option::unwrap_or_default)
    }

    pub(crate) fn gitlink_summary(
        &self,
        change: &GitlinkChange<'_>,
        request: &DiffRequest<'_>,
        prefix: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        // Headers name the module relative to its own superproject; patch
        // paths below carry the full prefix.
        let display = change.path.to_vec();
        let line = |out: &mut Vec<u8>, text: &[u8]| {
            out.extend_from_slice(b"Submodule ");
            out.extend_from_slice(&display);
            out.push(b' ');
            out.extend_from_slice(text);
            out.push(b'\n');
        };
        if change.untracked {
            line(out, b"contains untracked content");
        }
        if change.modified {
            line(out, b"contains modified content");
        }
        let child = self.lookup_gitlink(change.path, Self::gitlink_metadata)?;
        let hash = self.object_hash();
        let null = ObjectId::null(hash);
        let (old, new) = (change.old.unwrap_or(null), change.new.unwrap_or(null));
        let child_prefix = [prefix, change.path, b"/"].concat();
        if change.old.is_some() && change.old == change.new {
            if request.submodule == SubmoduleFormat::Diff
                && change.worktree
                && change.modified
                && let Some(child) = &child
            {
                let hex = old.to_string();
                child.render_nested(
                    DiffSource::TreeToWorktree(BStr::new(hex.as_bytes())),
                    request,
                    &child_prefix,
                    out,
                )?;
            }
            return Ok(());
        }
        let short = |id: ObjectId| -> Result<(String, bool), Error> {
            match &child {
                Some(child) if id != null && has_commit(child, id)? => {
                    Ok((child.abbreviate(id)?, true))
                }
                _ => Ok((id.to_string()[..7].to_string(), false)),
            }
        };
        let ((a, has_old), (b, has_new)) = (short(old)?, short(new)?);
        if change.old.is_none() || change.new.is_none() {
            let (added, id) = (
                change.old.is_none(),
                if change.old.is_none() { new } else { old },
            );
            let label = if added {
                "(new submodule)"
            } else {
                "(submodule deleted)"
            };
            line(out, format!("{a}...{b} {label}").as_bytes());
            if request.submodule == SubmoduleFormat::Diff
                && (has_old || has_new)
                && let Some(child) = child
            {
                let empty = empty_tree(hash);
                let hex = id.to_string();
                let (from, to) = if added {
                    (empty, hex.as_str())
                } else {
                    (hex.as_str(), empty)
                };
                child.render_nested(
                    DiffSource::Trees(BStr::new(from.as_bytes()), BStr::new(to.as_bytes())),
                    request,
                    &child_prefix,
                    out,
                )?;
            }
            return Ok(());
        }
        let Some(child) = child.filter(|_| has_old && has_new) else {
            line(out, format!("{a}...{b} (commits not present)").as_bytes());
            return Ok(());
        };
        let (old_hex, new_hex) = (old.to_string(), new.to_string());
        let limits = GraphLimits::default();
        let forward = child.is_ancestor(
            BStr::new(old_hex.as_bytes()),
            BStr::new(new_hex.as_bytes()),
            limits,
        )?;
        let rewind = !forward
            && child.is_ancestor(
                BStr::new(new_hex.as_bytes()),
                BStr::new(old_hex.as_bytes()),
                limits,
            )?;
        let separator = if forward || rewind { ".." } else { "..." };
        let suffix = if rewind { " (rewind)" } else { "" };
        line(out, format!("{a}{separator}{b}{suffix}:").as_bytes());
        match request.submodule {
            SubmoduleFormat::Log | SubmoduleFormat::Short => {
                let range = format!("{old_hex}...{new_hex}");
                let listed = child.rev_list(
                    &[BStr::new(range.as_bytes())],
                    &RevListOptions {
                        first_parent: true,
                        max_count: Some(MAX_LOG),
                        ..RevListOptions::default()
                    },
                    limits,
                )?;
                let db = child.inner.object_database()?;
                let mut reader = crate::store::odb::ReadSession::new(&db);
                for commit in listed.commits {
                    let object = reader.read(commit.id.oid())?;
                    let (_, message) = split_message(&object.data)?;
                    out.extend_from_slice(match commit.side {
                        Side::Left => b"  < ",
                        Side::Right => b"  > ",
                    });
                    out.extend_from_slice(&commit_subject(message));
                    out.push(b'\n');
                }
            }
            SubmoduleFormat::Diff => {
                let current = child.inner.head_id()?.map(ObjectId::from);
                let source = if change.worktree && current == Some(new) {
                    DiffSource::TreeToWorktree(BStr::new(old_hex.as_bytes()))
                } else {
                    DiffSource::Trees(BStr::new(old_hex.as_bytes()), BStr::new(new_hex.as_bytes()))
                };
                child.render_nested(source, request, &child_prefix, out)?;
            }
        }
        Ok(())
    }

    fn render_nested(
        &self,
        source: DiffSource<'_>,
        request: &DiffRequest<'_>,
        prefix: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let report = self.diff_report_prefixed(source, &[], request, prefix)?;
        out.extend_from_slice(&report.diff.patch);
        Ok(())
    }

    /// The checked-out repository at a gitlink path, or else its absorbed
    /// Git directory under `modules/`, which still holds its history.
    pub(crate) fn gitlink_repository(&self, path: &[u8]) -> Result<Option<Repository>, Error> {
        self.lookup_gitlink(path, Self::gitmodules)
    }

    fn lookup_gitlink(
        &self,
        path: &[u8],
        load: fn(&Self, super::GitModulesSource<'_>) -> Result<super::GitModules, Error>,
    ) -> Result<Option<Repository>, Error> {
        let common: &Anchor = self.inner.shared();
        if let Some(wt) = self.inner.worktree_anchor()
            && let Some(child) = open_child(wt, common, path)?
        {
            return Ok(Some(child));
        }
        let mut modules = if self.inner.worktree_anchor().is_some() {
            load(self, super::GitModulesSource::Worktree)?
        } else {
            load(self, super::GitModulesSource::Index)?
        };
        if modules.by_path(path).is_none() && self.inner.head_id()?.is_some() {
            modules = load(self, super::GitModulesSource::Revision(BStr::new(b"HEAD")))?;
        }
        let name = modules
            .by_path(path)
            .map_or(path, |module| module.name.as_slice());
        super::validate_name(name)?;
        let location = [b"modules/".as_slice(), name].concat();
        if !common
            .lstat(&location)?
            .is_some_and(|meta| meta.kind == crate::fsx::Kind::Dir)
        {
            return Ok(None);
        }
        let git = common.sub(&location)?;
        Ok(Some(Repository {
            inner: crate::store::Repository::open_module_gitdir(git)?,
        }))
    }
}

/// The well-known empty tree, which a diff endpoint names without storing.
pub(crate) fn empty_tree(hash: crate::store::HashKind) -> &'static str {
    match hash {
        crate::store::HashKind::Sha1 => "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        crate::store::HashKind::Sha256 => {
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
        }
    }
}

fn has_commit(repo: &Repository, id: ObjectId) -> Result<bool, Error> {
    match repo.inner.object_database()?.read_one(id.oid()) {
        Ok(object) => Ok(ObjectKind::from(object.kind) == ObjectKind::Commit),
        Err(crate::store::Error::MissingObject(missing)) if missing == id.oid() => Ok(false),
        Err(error) => Err(error.into()),
    }
}
