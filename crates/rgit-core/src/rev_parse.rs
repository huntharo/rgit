//! Read-only revision expressions shared by rev-parse and rev-list.
use super::{QueryWalk, RevListOptions};
use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository,
    grep::Pattern,
    log_show::{Commit, Person},
    plumbing::ObjectReader,
    store,
};
use std::{
    borrow::Cow,
    cmp::Reverse,
    collections::{BinaryHeap, HashSet},
};

fn missing(name: &[u8]) -> Error {
    store::Error::MissingRef(name.to_vec()).into()
}

impl Repository {
    /// Expand selectors before splitting on ':' (also part of timestamps and
    /// message expressions). Leave ordinary revisions on the store fast path.
    pub fn expand_revision<'a>(&self, raw: &'a [u8]) -> Result<Cow<'a, [u8]>, Error> {
        if let Some(pattern) = raw.strip_prefix(b":/") {
            return Ok(self
                .search_message(None, pattern)?
                .to_string()
                .into_bytes()
                .into());
        }
        let mut name = Cow::Borrowed(raw);
        if let Some(pos) = raw.windows(2).position(|part| part == b"@{")
            && !raw[..pos].iter().any(|c| b":^~".contains(c))
        {
            let mut base = raw[..pos].to_vec();
            let mut tail = &raw[pos..];
            for _ in 0..32 {
                let Some(rest) = tail.strip_prefix(b"@{") else {
                    break;
                };
                let end = rest
                    .iter()
                    .position(|&c| c == b'}')
                    .ok_or_else(|| missing(raw))?;
                let selector = &rest[..end];
                if selector.starts_with(b"-") && base.is_empty() {
                    base = self
                        .inner
                        .checkout_alias(&tail[..end + 3])?
                        .ok_or_else(|| missing(raw))?;
                } else if selector.eq_ignore_ascii_case(b"u")
                    || selector.eq_ignore_ascii_case(b"upstream")
                {
                    base = self
                        .inner
                        .reference_full_name(&[base.as_slice(), b"@{u}"].concat())?
                        .ok_or_else(|| missing(raw))?;
                } else if selector.eq_ignore_ascii_case(b"push") {
                    base = self.push_tracking_ref(&base)?;
                } else {
                    if base.is_empty() {
                        base = self
                            .inner
                            .head_reference()?
                            .0
                            .unwrap_or_else(|| b"HEAD".to_vec());
                    }
                    base = self.log_selector(&base, selector)?.to_string().into_bytes();
                }
                tail = &rest[end + 1..];
            }
            if tail.starts_with(b"@{") {
                return Err(store::Error::Limit("reflog selectors").into());
            }
            base.extend_from_slice(tail);
            name = Cow::Owned(base);
        }
        if let Some(pos) = name.windows(3).position(|s| s == b"^{/")
            && !name[..pos].contains(&b':')
        {
            let spec = &name[pos + 3..];
            let end = spec
                .iter()
                .rposition(|&c| c == b'}')
                .ok_or_else(|| missing(raw))?;
            let root = self.commit_id(BStr::new(&name[..pos]))?;
            let id = self.search_message(Some(root), &spec[..end])?;
            name = Cow::Owned([id.to_string().as_bytes(), &spec[end + 1..]].concat());
        }
        let end = name
            .iter()
            .position(|c| b"^~:".contains(c))
            .unwrap_or(name.len());
        let prefix = &name[..end];
        if (4..self.object_hash().byte_len() * 2).contains(&end)
            && prefix.iter().all(u8::is_ascii_hexdigit)
        {
            let hint = match &name[end..] {
                suffix if suffix.starts_with(b"^{tree}") || suffix.starts_with(b":") => {
                    Some(b"treeish".as_slice())
                }
                suffix
                    if suffix.starts_with(b"^{commit}")
                        || suffix.starts_with(b"~")
                        || suffix.starts_with(b"^") && !suffix.starts_with(b"^{") =>
                {
                    Some(b"committish".as_slice())
                }
                _ => self.config_value("core.disambiguate"),
            };
            if let Some(hint) = hint
                && hint != b"none"
                && matches!(
                    self.inner.resolve(prefix),
                    Err(store::Error::Malformed("ambiguous abbreviated object ID"))
                )
            {
                let mut found = None;
                let mut objects = ObjectReader::new(self)?;
                for id in self.disambiguate_prefix(prefix)? {
                    let mut kind = objects.by_id(id)?.kind;
                    if kind == ObjectKind::Tag && matches!(hint, b"treeish" | b"committish") {
                        let peeled = self.resolve(BStr::new(format!("{id}^{{}}").as_bytes()))?;
                        kind = objects.by_id(peeled)?.kind;
                    }
                    let matches = match hint {
                        b"commit" | b"committish" => kind == ObjectKind::Commit,
                        b"treeish" => matches!(kind, ObjectKind::Tree | ObjectKind::Commit),
                        b"tree" => kind == ObjectKind::Tree,
                        b"blob" => kind == ObjectKind::Blob,
                        _ => return Err(Error::UnsupportedCapability("core.disambiguate value")),
                    };
                    if matches && found.replace(id).is_some() {
                        return Err(
                            store::Error::Malformed("ambiguous abbreviated object ID").into()
                        );
                    }
                }
                if let Some(id) = found {
                    name = Cow::Owned([id.to_string().as_bytes(), &name[end..]].concat());
                }
            }
        }
        Ok(name)
    }

    pub fn disambiguate_prefix(&self, prefix: &[u8]) -> Result<Vec<ObjectId>, Error> {
        if !(4..=self.object_hash().byte_len() * 2).contains(&prefix.len())
            || !prefix.iter().all(u8::is_ascii_hexdigit)
        {
            return Ok(Vec::new());
        }
        let prefix = prefix.to_ascii_lowercase();
        Ok(self
            .all_object_ids(false)?
            .into_iter()
            .filter(|id| id.to_string().as_bytes().starts_with(&prefix))
            .collect())
    }

    fn push_tracking_ref(&self, branch: &[u8]) -> Result<Vec<u8>, Error> {
        let full = self
            .inner
            .reference_full_name(if matches!(branch, b"" | b"@") {
                b"HEAD"
            } else {
                branch
            })?
            .ok_or_else(|| missing(branch))?;
        let short = full
            .strip_prefix(b"refs/heads/")
            .ok_or_else(|| missing(branch))?;
        let config = self.inner.config();
        let get = |name: &[u8]| {
            config
                .get(b"branch", Some(short), name)
                .and_then(|v| v.value.as_deref())
        };
        let remote = get(b"pushremote")
            .or_else(|| self.config_value("remote.pushdefault"))
            .or_else(|| get(b"remote"))
            .unwrap_or(b"origin");
        let mapped = |dest: &[u8]| {
            if remote == b"." {
                Some(dest.to_vec())
            } else {
                crate::branch_query::fetch_destination(config, remote, dest)
            }
        };
        // remote.<name>.push is multi-valued. A nonmatching later
        // refspec must not mask an earlier mapping for this branch.
        let mut pushes = config
            .entries()
            .iter()
            .filter(|entry| {
                entry.section.as_ref() == b"remote"
                    && entry.subsection.as_deref() == Some(remote)
                    && entry.name == b"push"
            })
            .filter_map(|entry| entry.value.as_deref())
            .peekable();
        if pushes.peek().is_some() {
            return pushes
                .find_map(|push| {
                    let push = push.strip_prefix(b"+").unwrap_or(push);
                    let mut parts = push.splitn(2, |&c| c == b':');
                    let src = parts.next().unwrap_or_default();
                    let dst = parts.next().unwrap_or(src);
                    crate::branch_query::map_refspec(src, dst, &full)
                })
                .and_then(|dst| mapped(&dst))
                .ok_or_else(|| missing(branch));
        }
        let current = mapped(&full);
        let upstream = crate::status::upstream(config, short).map(|(_, name)| name);
        match self.config_value("push.default").unwrap_or(b"simple") {
            b"upstream" | b"tracking" => upstream,
            b"current" | b"matching" => current,
            b"simple" if current == upstream => current,
            _ => None,
        }
        .ok_or_else(|| missing(branch))
    }

    fn log_selector(&self, name: &[u8], selector: &[u8]) -> Result<ObjectId, Error> {
        let text = std::str::from_utf8(selector).map_err(|_| missing(name))?;
        if let Ok(index) = text.parse::<usize>()
            && index < 100_000_000
        {
            let entries = self
                .inner
                .read_reflog(name, index + 1)?
                .ok_or_else(|| missing(name))?;
            return entries.get(index).map(|e| e.new).ok_or_else(|| {
                Error::Other(Box::new(super::RevisionError(format!(
                    "log for '{}' only has {} entries",
                    BStr::new(name),
                    entries.len()
                ))))
            });
        }
        let time = crate::dates::history_date(text)
            .or_else(|| crate::dates::parse_date(text).map(|v| v.0))
            .ok_or_else(|| missing(name))?;
        self.log_at_time(name, time)
    }

    // Scan newest first and stop at the first qualifying timestamp. Avoid
    // allocating the entire message history just to inspect its dates.
    fn log_at_time(&self, name: &[u8], time: i64) -> Result<ObjectId, Error> {
        let mut oldest = None;
        if let Some(stack) = self.inner.transport_reftable()? {
            if let Some(table) = stack.snapshot().map_err(|e| Error::Other(Box::new(e)))? {
                for candidate in crate::reflog::log_candidates(name) {
                    let start = table
                        .logs
                        .partition_point(|r| r.key.as_slice() < candidate.as_slice());
                    for row in table.logs[start..].iter().take_while(|r| {
                        r.key
                            .strip_prefix(candidate.as_slice())
                            .is_some_and(|s| s.first() == Some(&0))
                    }) {
                        if let crate::reftable::Record::Log(Some(log)) = &row.record {
                            let id =
                                rgit_kernel::oid::Oid::from_bytes(self.object_hash(), &log.new)?
                                    .into();
                            if i128::from(log.seconds) <= i128::from(time) {
                                return Ok(id);
                            }
                            oldest = Some(id);
                        }
                    }
                    if oldest.is_some() {
                        break;
                    }
                }
            }
        } else {
            for candidate in crate::reflog::log_candidates(name) {
                let anchor = if crate::reflog::shared_log(&candidate) {
                    self.inner.shared()
                } else {
                    self.inner.git_anchor()
                };
                if let Some(bytes) = store::read_optional(
                    anchor,
                    &[b"logs/".as_slice(), &candidate].concat(),
                    128 * 1024 * 1024,
                )? {
                    for line in bytes.rsplit(|&c| c == b'\n').filter(|l| !l.is_empty()) {
                        let mut parts = line.splitn(3, |&c| c == b' ');
                        parts.next();
                        let id = ObjectId::from_hex(parts.next().unwrap_or_default())?;
                        let identity = parts
                            .next()
                            .unwrap_or_default()
                            .split(|&c| c == b'\t')
                            .next()
                            .unwrap_or_default();
                        if Person::parse(identity)?.seconds <= time {
                            return Ok(id);
                        }
                        oldest = Some(id);
                    }
                    break;
                }
            }
        }
        oldest.ok_or_else(|| missing(name))
    }

    fn search_message(&self, root: Option<ObjectId>, pattern: &[u8]) -> Result<ObjectId, Error> {
        let (negative, pattern) = if let Some(rest) = pattern.strip_prefix(b"!-") {
            (true, rest)
        } else if pattern.starts_with(b"!!") {
            (false, &pattern[1..])
        } else if pattern.starts_with(b"!") {
            return Err(missing(pattern));
        } else {
            (false, pattern)
        };
        let expression = Pattern::extended(pattern)?;
        let mut states = Vec::new();
        let mut budget = 100_000_000;
        let mut walk = QueryWalk::new(self, GraphLimits::default())?;
        let mut queue = BinaryHeap::new();
        let mut seen = HashSet::new();
        let mut insert =
            |walk: &mut QueryWalk, queue: &mut BinaryHeap<_>, id| -> Result<(), Error> {
                if seen.insert(id) {
                    queue.push((walk.node(id)?.time, Reverse(seen.len()), id))
                }
                Ok(())
            };
        if let Some(id) = root {
            insert(&mut walk, &mut queue, id)?
        } else {
            let db = self.inner.object_database()?;
            let mut reader = store::odb::ReadSession::new(&db);
            for (id, _) in self.history_refs(&RevListOptions {
                all: true,
                ..Default::default()
            })? {
                let (id, object) = reader.peel(id.oid(), None)?;
                if object.kind == ObjectKind::Commit.kernel() {
                    insert(&mut walk, &mut queue, id.into())?
                }
            }
        }
        while let Some((_, _, id)) = queue.pop() {
            let (_, data) = walk.objects.read(id)?;
            let commit = Commit::parse(&data, self.object_hash())?;
            if expression.matches(commit.message, &mut states, &mut budget)? != negative {
                return Ok(id);
            }
            for parent in walk.node(id)?.parents.clone() {
                insert(&mut walk, &mut queue, parent)?
            }
        }
        Err(missing(pattern))
    }
}

impl Repository {
    pub fn revision_path_exists(
        &self,
        directory: &std::path::Path,
        raw: &[u8],
    ) -> Result<bool, Error> {
        let Some(root) = self.inner.worktree_anchor() else {
            return Ok(false);
        };
        let Ok(prefix) = directory.strip_prefix(root.display_path()) else {
            return Ok(false);
        };
        // These directories always exist. Recognize them lexically for
        // revision disambiguation without looking outside the anchor. A
        // subsequent pathspec parse still enforces worktree containment.
        // Win32 removes the dots that end a name, so there a longer run of
        // dots is the current directory as well. Recognize that alias only
        // for disambiguation. Never pass it to anchored filesystem
        // operations or relax path validation.
        if matches!(raw, b"." | b"..") || cfg!(windows) && win32_dot_run(raw) {
            return Ok(true);
        }
        let separators: &[u8] = if cfg!(windows) { b"/\\" } else { b"/" };
        if raw.is_empty() || separators.contains(&raw[0]) {
            return Ok(false);
        }
        // Normalize only the lookup key. Never follow a parent outside
        // the anchor or rewrite the bytes printed by rev-parse.
        let mut parts: Vec<_> = prefix
            .components()
            .map(|component| component.as_os_str().as_encoded_bytes())
            .collect();
        let mut named = false;
        for part in raw.split(|byte| separators.contains(byte)) {
            match part {
                b"" => {}
                b"." | b".." => {
                    // Only a directory holds these entries. Git asks the
                    // filesystem, where `file/..` and `missing/.` name
                    // nothing. A link may lead to a directory. Win32
                    // removes the entries from a name before it looks, so
                    // there the answer stays lexical.
                    if cfg!(not(windows)) && named && !parts.is_empty() {
                        let name = parts.join(&b'/');
                        if crate::inspection::validate_path(&name).is_ok() {
                            let directory = match root.lstat(&name) {
                                Ok(meta) => meta.is_some_and(|meta| {
                                    matches!(
                                        meta.kind,
                                        crate::fsx::Kind::Dir | crate::fsx::Kind::Symlink
                                    )
                                }),
                                // A file earlier in the name.
                                Err(Error::Io(error))
                                    if error.kind() == std::io::ErrorKind::NotADirectory =>
                                {
                                    false
                                }
                                Err(error) => return Err(error),
                            };
                            if !directory {
                                return Ok(false);
                            }
                        }
                    }
                    if part == b".." && parts.pop().is_none() {
                        return Ok(false);
                    }
                }
                part => {
                    parts.push(part);
                    named = true;
                }
            }
        }
        if parts.is_empty() {
            return Ok(true);
        }
        let name = parts.join(&b'/');
        if crate::inspection::validate_path(&name).is_err() {
            return Ok(false);
        }
        Ok(root.lstat(&name)?.is_some_and(|meta| {
            !separators.contains(&raw[raw.len() - 1]) || meta.kind == crate::fsx::Kind::Dir
        }))
    }
}

/// Whether Win32 reads `raw` as the current directory: three or more dots
/// and nothing else.
fn win32_dot_run(raw: &[u8]) -> bool {
    raw.len() >= 3 && raw.iter().all(|&byte| byte == b'.')
}

/// Exclusions are consumed by the next pseudo-ref option. Keep them separate
/// from negative revision roots, which exclude the entire reachable history.
#[derive(Default)]
pub struct RefSelection {
    exclude: Vec<Vec<u8>>,
    hidden: Option<Vec<Vec<u8>>>,
}

impl RefSelection {
    pub fn exclude(&mut self, pattern: &[u8]) {
        self.exclude.push(pattern.to_vec());
    }

    pub fn exclude_hidden(
        &mut self,
        section: &[u8],
        settings: &[store::config_stack::Setting],
    ) -> Result<(), Error> {
        if !matches!(section, b"fetch" | b"receive" | b"uploadpack") {
            return Err(Error::Other(Box::new(super::RevisionError(format!(
                "unsupported section for hidden refs: {}",
                BStr::new(section)
            )))));
        }
        if self.hidden.is_some() {
            return Err(Error::Other(Box::new(super::RevisionError(
                "--exclude-hidden= passed more than once".into(),
            ))));
        }
        self.hidden = Some(
            settings
                .iter()
                .map(|s| &s.entry)
                .filter(|e| {
                    e.subsection.is_none()
                        && e.name.eq_ignore_ascii_case(b"hiderefs")
                        && (e.section.eq_ignore_ascii_case(b"transfer")
                            || e.section.eq_ignore_ascii_case(section))
                })
                .filter_map(|e| e.value.clone())
                .collect(),
        );
        Ok(())
    }

    pub fn has_hidden(&self) -> bool {
        self.hidden.is_some()
    }

    fn hidden(&self, name: &[u8]) -> bool {
        let Some(rules) = &self.hidden else {
            return false;
        };
        for rule in rules.iter().rev() {
            let allow = rule.starts_with(b"!");
            let rule = rule.strip_prefix(b"!").unwrap_or(rule);
            let mut prefix = rule.strip_prefix(b"^").unwrap_or(rule);
            while let Some(rest) = prefix.strip_suffix(b"/") {
                prefix = rest;
            }
            if name
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
            {
                return !allow;
            }
        }
        false
    }

    pub fn select(
        &mut self,
        repo: &Repository,
        namespace: &[u8],
        pattern: &[u8],
        include_head: bool,
    ) -> Result<Vec<crate::Reference>, Error> {
        let selection = std::mem::take(self);
        let mut glob = pattern.to_vec();
        if namespace.is_empty() && !glob.is_empty() && !glob.starts_with(b"refs/") {
            glob = [b"refs/".as_slice(), &glob].concat();
        }
        if !glob.is_empty() && !glob.iter().any(|c| b"*?[".contains(c)) {
            if !glob.ends_with(b"/") {
                glob.push(b'/');
            }
            glob.push(b'*');
        }
        let mut result = Vec::new();
        let mut budget = store::glob::budget();
        for reference in repo
            .inner
            .query_refs(|name| name.starts_with(namespace), true)?
        {
            let name = &reference.name[namespace.len()..];
            let mut matches = |pat: &[u8]| -> Result<bool, Error> {
                budget = budget
                    .checked_sub(pat.len().saturating_mul(name.len() + 1))
                    .ok_or(store::Error::Limit("revision ref matching"))?;
                Ok(store::glob::wild(pat, name, false, false))
            };
            if (!glob.is_empty() && !matches(&glob)?) || selection.hidden(&reference.name) {
                continue;
            }
            let mut excluded = false;
            for pat in &selection.exclude {
                if matches(pat)? {
                    excluded = true;
                    break;
                }
            }
            if !excluded {
                result.push(crate::Reference {
                    name: reference.name,
                    id: reference.oid.into(),
                });
            }
        }
        if include_head
            && !selection.hidden(b"HEAD")
            && !selection
                .exclude
                .iter()
                .any(|pat| store::glob::wild(pat, b"HEAD", false, false))
            && let Some(id) = repo.inner.head_id()?
        {
            result.push(crate::Reference {
                name: b"HEAD".to_vec(),
                id: id.into(),
            });
        }
        Ok(result)
    }
}

/// One argument emitted by a revision-set shorthand.
pub struct RevisionTerm {
    pub name: Vec<u8>,
    pub id: ObjectId,
    pub exclude: bool,
}

impl Repository {
    /// Expand A..B and A...B into positive revisions and excluded bases.
    /// Paths and message search patterns can contain literal dots.
    pub fn range_set(&self, raw: &[u8]) -> Result<Option<Vec<RevisionTerm>>, Error> {
        let range = super::range_prefix(raw);
        let Some(at) = range.windows(2).position(|p| p == b"..") else {
            return Ok(None);
        };
        if raw == b".." {
            return Ok(None);
        }
        let symmetric = raw[at..].starts_with(b"...");
        let term = |name: &[u8], exclude| -> Result<RevisionTerm, Error> {
            let name = if name.is_empty() { b"HEAD" } else { name };
            let id = self.resolve(BStr::new(&self.expand_revision(name)?))?;
            Ok(RevisionTerm {
                name: name.to_vec(),
                id,
                exclude,
            })
        };
        let mut terms = vec![
            term(&raw[at + if symmetric { 3 } else { 2 }..], false)?,
            term(&raw[..at], !symmetric)?,
        ];
        if symmetric {
            for id in self.merge_bases(
                BStr::new(&terms[1].name),
                BStr::new(&terms[0].name),
                GraphLimits::default(),
            )? {
                terms.push(RevisionTerm {
                    name: id.to_string().into_bytes(),
                    id,
                    exclude: true,
                });
            }
        }
        Ok(Some(terms))
    }

    /// Expand the terminal parent-set operators. Keep both the original
    /// spelling and the resolved ID so a wide merge only needs one decode.
    pub fn parent_set(&self, raw: &[u8]) -> Result<Option<Vec<RevisionTerm>>, Error> {
        let Some(pos) = raw.iter().rposition(|&c| c == b'^') else {
            return Ok(None);
        };
        let (name, suffix) = raw.split_at(pos);
        let selected = match suffix {
            b"^!" | b"^@" => None,
            b"^-" => Some(1),
            _ if suffix.starts_with(b"^-") => Some(
                std::str::from_utf8(&suffix[2..])
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or_else(|| missing(raw))?,
            ),
            _ => return Ok(None),
        };
        if name.starts_with(b"^") {
            return Err(missing(raw));
        }
        let expanded = self.expand_revision(name)?;
        let id = self.commit_id(BStr::new(&expanded))?;
        let mut walk = QueryWalk::open(self, GraphLimits::default(), true)?;
        let parents = &walk.node(id)?.parents;
        if selected.is_some_and(|n| n == 0 || n > parents.len()) {
            return Err(missing(raw));
        }
        let mut result = Vec::new();
        if suffix != b"^@" {
            result.push(RevisionTerm {
                name: name.to_vec(),
                id: self.resolve(BStr::new(&expanded))?,
                exclude: false,
            });
        }
        for (i, parent) in parents.iter().enumerate() {
            if selected.is_some_and(|n| n != i + 1) {
                continue;
            }
            let mut expr = name.to_vec();
            expr.extend_from_slice(format!("^{}", i + 1).as_bytes());
            result.push(RevisionTerm {
                name: expr,
                id: *parent,
                exclude: suffix != b"^@",
            });
        }
        Ok(Some(result))
    }
}
