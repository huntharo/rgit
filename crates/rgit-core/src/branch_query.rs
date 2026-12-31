//! Branch selection and tracking configuration shared by revision and ref workflows.

use std::{collections::HashMap, path::PathBuf};

use crate::{
    BStr, Error, ObjectId, ObjectKind, Repository,
    inspection::InspectionObjects,
    log_show::{commit_subject, split_message},
    store::{config::Config, glob::wild, odb::ReadSession},
};

#[derive(Default)]
pub struct BranchSelection<'a> {
    pub locals: bool,
    pub remotes: bool,
    pub patterns: &'a [Vec<u8>],
    pub merged: Option<(&'a BStr, bool)>,
    pub contains: Option<&'a BStr>,
    pub verbose: bool,
}

pub struct BranchListing {
    pub name: Vec<u8>,
    /// The full ref name, or `HEAD` for the detached HEAD row.
    pub refname: Vec<u8>,
    pub current: bool,
    /// Worktree path when this local branch is checked out in another worktree.
    pub worktree: Option<PathBuf>,
    pub id: ObjectId,
    pub symbolic: Option<Vec<u8>>,
    pub subject: Vec<u8>,
    pub tracking: Option<TrackingStatus>,
}

pub struct TrackingStatus {
    pub name: Vec<u8>,
    pub counts: Option<(usize, usize)>,
}

impl Repository {
    pub fn current_branch(&self) -> Result<Option<Vec<u8>>, Error> {
        Ok(self
            .inner
            .head_reference()?
            .0
            .map(|name| name[b"refs/heads/".len()..].to_vec()))
    }

    /// Resolve every branch.merge value against the same effective stack.
    /// Unlike @{upstream}, a targetless merge can have multiple heads.
    pub fn default_merge_targets(
        &self,
        settings: &[crate::store::config_stack::Setting],
    ) -> Result<Vec<Vec<u8>>, Error> {
        let branch = self
            .current_branch()?
            .ok_or_else(|| Error::Other("No current branch.".into()))?;
        let config = Config::from_entries(settings.iter().map(|s| s.entry.clone()).collect());
        let remote = config
            .get(b"branch", Some(&branch), b"remote")
            .and_then(|entry| entry.value.as_deref())
            .ok_or_else(|| Error::Other("No remote for the current branch.".into()))?;
        let mut targets = Vec::new();
        for entry in config.entries().iter().filter(|entry| {
            entry.section.eq_ignore_ascii_case(b"branch")
                && entry.subsection.as_deref() == Some(branch.as_slice())
                && entry.name.eq_ignore_ascii_case(b"merge")
        }) {
            let source = entry
                .value
                .as_deref()
                .filter(|v| !v.is_empty())
                .ok_or(Error::UnsupportedCapability("empty merge head"))?;
            let target = if remote == b"." {
                source.to_vec()
            } else {
                fetch_destination(&config, remote, source).ok_or(Error::UnsupportedCapability(
                    "merge head has no fetch destination",
                ))?
            };
            targets.push(target);
        }
        if targets.is_empty() {
            return Err(Error::Other(
                "No default upstream defined for the current branch.".into(),
            ));
        }
        Ok(targets)
    }

    pub fn list_branches(
        &self,
        options: &BranchSelection<'_>,
    ) -> Result<Vec<BranchListing>, Error> {
        let mut prefixes = Vec::with_capacity(2);
        if options.locals {
            prefixes.push(b"refs/heads/".to_vec());
        }
        if options.remotes {
            prefixes.push(b"refs/remotes/".to_vec());
        }
        if prefixes.is_empty() {
            return Ok(Vec::new());
        }
        let view = crate::store::refs::RefView::open_for(&self.inner, Some(prefixes))?;
        let (head, head_id) = self.inner.head_in(&view)?;
        let refs = view.enumerate_targets(
            |name| {
                options.locals && name.starts_with(b"refs/heads/")
                    || options.remotes && name.starts_with(b"refs/remotes/")
            },
            |_| true,
            |reference, target| (reference, target),
        )?;
        // Git reports the end of a symbolic chain as the current branch and
        // as a symbolic branch's target. Reuse the same prefix-bounded view.
        let referent = |name: &[u8]| -> Result<Vec<u8>, Error> { Ok(view.referent(name)) };
        let head = match head {
            Some(branch)
                if refs.iter().any(|(reference, symbolic)| {
                    reference.name == branch && symbolic.is_some()
                }) =>
            {
                Some(referent(&branch)?)
            }
            head => head,
        };
        let mut candidates = Vec::with_capacity(refs.len() + 1);
        let matches = |name: &[u8]| {
            options.patterns.is_empty()
                || options
                    .patterns
                    .iter()
                    .any(|pattern| wild(pattern, name, false, false))
        };
        if options.locals
            && head.is_none()
            && matches(b"HEAD")
            && let Some(id) = head_id
        {
            candidates.push((
                self.detached_branch_label(id.into())?,
                b"HEAD".to_vec(),
                id.into(),
                true,
                None,
            ));
        }
        for (reference, symbolic) in refs {
            let full = reference.name;
            let (name, pattern_name) = if let Some(short) = full.strip_prefix(b"refs/heads/") {
                (short, short)
            } else {
                let short = &full[b"refs/remotes/".len()..];
                (
                    if options.locals {
                        &full[b"refs/".len()..]
                    } else {
                        short
                    },
                    short,
                )
            };
            if matches(pattern_name) {
                candidates.push((
                    name.to_vec(),
                    full.clone(),
                    reference.oid.into(),
                    head.as_deref() == Some(full.as_slice()),
                    symbolic
                        .filter(|_| !options.verbose || full.starts_with(b"refs/remotes/"))
                        .map(|target| referent(&target).map(|end| short_ref(&end).to_vec()))
                        .transpose()?,
                ));
            }
        }

        if options.merged.is_some() || options.contains.is_some() {
            let tips: Vec<_> = candidates.iter().map(|candidate| candidate.2).collect();
            let merged = options
                .merged
                .filter(|&(_, include)| include)
                .map(|(id, _)| id);
            let excluded = options
                .merged
                .filter(|&(_, include)| !include)
                .map(|(id, _)| id);
            let mut objects = InspectionObjects::new(self, &self.common_anchor()?)?;
            let matching = self.matching_ref_tips(
                &tips,
                &mut objects,
                [
                    merged.as_slice(),
                    excluded.as_slice(),
                    options.contains.as_slice(),
                    &[],
                ],
            )?;
            candidates.retain(|candidate| matching.contains(&candidate.2));
        }

        let worktree_paths = if options.locals {
            crate::write::LocalRepository::checked_out_worktree_paths(&self.inner, true)?
        } else {
            HashMap::new()
        };
        let db = options
            .verbose
            .then(|| self.inner.object_database())
            .transpose()?;
        let mut reader = db.as_ref().map(ReadSession::new);
        let mut stats = HashMap::new();
        let mut result = Vec::with_capacity(candidates.len());
        for (name, full, id, current, symbolic) in candidates {
            let worktree = if current {
                None
            } else {
                worktree_paths.get(&full).cloned()
            };
            let (subject, tracking) = if options.verbose && symbolic.is_none() {
                let object = reader
                    .as_mut()
                    .ok_or(Error::PeelLimit)?
                    .peel(id.oid(), Some(ObjectKind::Commit.kernel()))?
                    .1;
                let subject = commit_subject(split_message(&object.data)?.1);
                let mut tracking = None;
                if let Some(short) = full.strip_prefix(b"refs/heads/")
                    && let Some((name, upstream)) =
                        crate::status::upstream(self.inner.config(), short)
                {
                    let counts = if let Some(other) = self.inner.exact_ref_id(&upstream)? {
                        let other = other.into();
                        let key = (id, other);
                        Some(match stats.entry(key) {
                            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                *entry.insert(self.ahead_behind(id, other)?)
                            }
                        })
                    } else {
                        None
                    };
                    tracking = Some(TrackingStatus { name, counts });
                }
                (subject, tracking)
            } else {
                (Vec::new(), None)
            };
            result.push(BranchListing {
                name,
                refname: full,
                current,
                worktree,
                id,
                symbolic,
                subject,
                tracking,
            });
        }
        Ok(result)
    }

    /// Whether `name` is a ref name as typed: one of the usual expansions
    /// names an existing ref.
    fn names_ref(&self, name: &[u8]) -> Result<bool, Error> {
        for (prefix, suffix) in [
            (b"refs/".as_slice(), b"".as_slice()),
            (b"refs/tags/", b""),
            (b"refs/heads/", b""),
            (b"refs/remotes/", b""),
            (b"refs/remotes/", b"/HEAD"),
        ] {
            let full = [prefix, name, suffix].concat();
            if rgit_kernel::refname::validate_refname(&full).is_ok()
                && rgit_kernel::path::validate_path(&full).is_ok()
                && self.inner.exact_ref_id(&full)?.is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn detached_branch_label(&self, actual: ObjectId) -> Result<Vec<u8>, Error> {
        let log = self
            .inner
            .read_reflog(b"HEAD", usize::MAX)?
            .unwrap_or_default();
        let mut label = None;
        let mut fallback = None;
        for entry in log {
            let Some((_, dest)) = crate::reflog::checkout_message(&entry.message) else {
                continue;
            };
            if matches!(dest, b"HEAD" | b"@") {
                fallback.get_or_insert(entry.new);
                continue;
            }
            let local = [b"refs/heads/".as_slice(), dest].concat();
            let full = if rgit_kernel::refname::validate_refname(&local).is_ok()
                && rgit_kernel::path::validate_path(&local).is_ok()
                && self.inner.exact_ref_id(&local)? == Some(entry.new.oid())
            {
                local
            } else if dest.iter().all(u8::is_ascii_hexdigit) || !self.names_ref(dest)? {
                // Revision expressions such as `main~1` name no ref.
                self.abbreviate(entry.new)?.into_bytes()
            } else {
                dest.to_vec()
            };
            label = Some((entry.new, full));
            break;
        }
        let (start, label) = match label {
            Some(value) => value,
            None => match fallback {
                Some(start) => (start, self.abbreviate(start)?.into_bytes()),
                None => return Ok(b"(no branch)".to_vec()),
            },
        };
        let prefix = if actual == start {
            b"(HEAD detached at ".as_slice()
        } else {
            b"(HEAD detached from "
        };
        Ok([prefix, &label, b")"].concat())
    }
}

pub(crate) fn short_ref(full: &[u8]) -> &[u8] {
    [b"refs/heads/".as_slice(), b"refs/remotes/", b"refs/tags/"]
        .into_iter()
        .find_map(|prefix| full.strip_prefix(prefix))
        .unwrap_or(full)
}

pub(crate) fn fetch_specs<'a>(
    config: &'a Config,
    remote: &'a [u8],
) -> impl Iterator<Item = &'a [u8]> {
    config
        .entries()
        .iter()
        .filter(move |entry| {
            entry.section.as_ref() == b"remote"
                && entry.subsection.as_deref() == Some(remote)
                && entry.name == b"fetch"
        })
        .filter_map(|entry| entry.value.as_deref())
}

pub(crate) fn fetch_destination(config: &Config, remote: &[u8], source: &[u8]) -> Option<Vec<u8>> {
    fetch_mappings(config, remote, source, false).next()
}

pub(crate) fn fetch_mappings<'a>(
    config: &'a Config,
    remote: &'a [u8],
    name: &'a [u8],
    reverse: bool,
) -> impl Iterator<Item = Vec<u8>> + 'a {
    fetch_specs(config, remote).filter_map(move |spec| {
        let spec = spec.strip_prefix(b"+").unwrap_or(spec);
        let colon = spec.iter().position(|&byte| byte == b':')?;
        let (source, dest) = (&spec[..colon], &spec[colon + 1..]);
        let mapped = if reverse {
            map_refspec(dest, source, name)?
        } else {
            map_refspec(source, dest, name)?
        };
        let source = if reverse { mapped.as_slice() } else { name };
        (!fetch_specs(config, remote).any(|negative| {
            negative
                .strip_prefix(b"^")
                .is_some_and(|pattern| refspec_capture(pattern, source).is_some())
        }))
        .then_some(mapped)
    })
}

pub(crate) fn remotes(config: &Config) -> impl Iterator<Item = &[u8]> {
    let names: std::collections::BTreeSet<_> = config
        .entries()
        .iter()
        .filter(|entry| entry.section.as_ref() == b"remote")
        .filter_map(|entry| entry.subsection.as_deref())
        .collect();
    names.into_iter()
}

fn refspec_capture<'a>(pattern: &[u8], name: &'a [u8]) -> Option<&'a [u8]> {
    if let Some(star) = pattern.iter().position(|&byte| byte == b'*') {
        name.strip_prefix(&pattern[..star])?
            .strip_suffix(&pattern[star + 1..])
    } else {
        (pattern == name).then_some(&[])
    }
}

pub(crate) fn map_refspec(source: &[u8], dest: &[u8], name: &[u8]) -> Option<Vec<u8>> {
    let captured = refspec_capture(source, name)?;
    if dest.is_empty() {
        None
    } else if let Some(star) = dest.iter().position(|&byte| byte == b'*') {
        Some([&dest[..star], captured, &dest[star + 1..]].concat())
    } else {
        Some(dest.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rev_list::REACHABILITY_WORK;
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    #[test]
    fn branch_ancestry_walks_have_linear_graph_work() -> Result<(), Box<dyn std::error::Error>> {
        let mut results = Vec::new();
        for n in [10, 100, 1000] {
            let root = tempfile::tempdir()?;
            crate::write::init(root.path(), &crate::write::InitOptions::default())?;
            let mut import = Command::new("git")
                .current_dir(root.path())
                .arg("fast-import")
                .arg("--quiet")
                .stdin(Stdio::piped())
                .spawn()?;
            let mut stream = Vec::new();
            for i in 1..=n {
                write!(
                    stream,
                    "commit refs/heads/main\nmark :{i}\ncommitter T <t@example.com> 1 +0000\ndata 1\nx\n\n"
                )?;
            }
            for i in 1..=n {
                write!(stream, "reset refs/heads/tip-{i:04}\nfrom :{i}\n\n")?;
            }
            import
                .stdin
                .take()
                .ok_or("missing git fast-import stdin")?
                .write_all(&stream)?;
            assert!(import.wait()?.success());
            let repo = Repository::discover_history(root.path())?;
            let middle = format!("tip-{:04}", n / 2);
            let middle = BStr::new(middle.as_bytes());
            let mut measurements = Vec::new();
            for (merged, contains, expected) in [
                (Some((middle, true)), None, n / 2),
                (None, Some(middle), n / 2 + 2),
            ] {
                REACHABILITY_WORK.with(|work| work.set(0));
                let rows = repo.list_branches(&BranchSelection {
                    locals: true,
                    merged,
                    contains,
                    ..BranchSelection::default()
                })?;
                assert_eq!(rows.len(), expected);
                measurements.push(REACHABILITY_WORK.with(std::cell::Cell::get));
            }
            results.push(measurements);
        }
        for pair in results.windows(2) {
            for (&small, &large) in pair[0].iter().zip(&pair[1]) {
                assert!(small > 0 && large <= 11 * small, "{small} -> {large}");
            }
        }
        Ok(())
    }
}
