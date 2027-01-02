//! Local references and revision lookup.
use std::{
    borrow::Cow,
    cell::{Cell, OnceCell},
    collections::{BTreeMap, BTreeSet},
};

use rgit_kernel::refname::validate_refname;

use crate::{
    fsx::{Anchor, Kind, Meta},
    reftable::scan::{Found, RefRows, RefTables},
};

use super::{
    Error, HashKind, ObjectKind, Oid, Repository, odb::ReadSession, oid_from_hex, read_optional,
};

mod packed;
use packed::PackedRefs;

const REF_LIMIT: usize = 4096;
const SYMREF_LIMIT: usize = 64;
pub(crate) const REF_COUNT_LIMIT: usize = 1_000_000;
pub(crate) const PACKED_REFS_LIMIT: usize = 128 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub name: Vec<u8>,
    pub oid: Oid,
    /// Cached peeled ID recorded in the packed-refs file, if still applicable.
    pub peeled: Option<Oid>,
}

#[derive(Clone, Copy)]
pub(crate) struct PackedRef {
    pub(crate) oid: Oid,
    peeled: Option<Oid>,
}

#[derive(Clone)]
enum Value {
    Direct(PackedRef),
    Symbolic(Vec<u8>),
}

/// One listed reference. Names borrow from the view where they can.
pub(crate) struct Listed<'a> {
    pub(crate) name: Cow<'a, [u8]>,
    pub(crate) oid: Oid,
    pub(crate) peeled: Option<Oid>,
}

type RefAndSymref = (Reference, Option<Vec<u8>>);

/// A stored reference fsck reports without letting it hide the others.
#[derive(Debug)]
pub(crate) enum RefDefect {
    /// A loose file whose path is not a valid reference name.
    BadName,
    /// A reference whose stored value cannot be read.
    BadContent(Error),
}

/// Defective references by name, as fsck reports them.
pub(crate) type RefDefects = Vec<(Vec<u8>, RefDefect)>;

impl Repository {
    pub fn references(&self) -> Result<Vec<Reference>, Error> {
        self.validate_reference_objects(self.reference_names_and_ids()?)
    }
    pub(crate) fn transport_references(&self) -> Result<Vec<Reference>, Error> {
        let refs = self.enumerate_targets(
            |_| true,
            |name| name.starts_with(b"refs/remotes/") && name.ends_with(b"/HEAD"),
            |reference, _| reference,
        )?;
        self.validate_reference_objects(refs)
    }
    fn validate_reference_objects(&self, result: Vec<Reference>) -> Result<Vec<Reference>, Error> {
        self.validate_targets(result.iter().map(|r| (r.oid, r.peeled)))?;
        Ok(result)
    }

    pub(crate) fn validate_targets(
        &self,
        targets: impl Iterator<Item = (Oid, Option<Oid>)>,
    ) -> Result<(), Error> {
        let db = self.raw_object_database()?;
        let mut reader = ReadSession::new(&db);
        for (oid, peeled) in targets {
            if let Some(peeled) = peeled {
                let (actual, _) = reader.peel(oid, None)?;
                if peeled != actual || peeled == oid {
                    return Err(Error::Malformed("packed reference peeled ID"));
                }
            } else {
                reader.read(oid)?;
            }
        }
        Ok(())
    }

    /// Fast direct read of `.git/HEAD` symbolic target for `files` ref
    /// repositories without opening `packed-refs` or resolving the target ref.
    /// Returns `Ok(None)` for detached HEAD, reftable repos, or unusual files.
    pub(crate) fn fast_head_symbolic(&self) -> Result<Option<Vec<u8>>, Error> {
        use std::io::Read;
        if self.transport_reftable()?.is_some() {
            return Ok(None);
        }
        let Ok((mut f, meta)) = self.git.open_read(b"HEAD") else {
            return Ok(None);
        };
        if meta.len == 0 || meta.len > 4096 {
            return Ok(None);
        }
        let mut raw = Vec::with_capacity(meta.len as usize);
        if f.read_to_end(&mut raw).is_err() {
            return Ok(None);
        }
        while raw.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
            raw.pop();
        }
        let Some(rest) = raw.strip_prefix(b"ref:") else {
            return Ok(None);
        };
        let target = rest.trim_ascii_start();
        if !target.starts_with(b"refs/heads/") || validate_name(target).is_err() {
            return Ok(None);
        }
        Ok(Some(target.to_vec()))
    }

    /// Return the raw sorted `packed-refs` byte slice for `prefix` (e.g.
    /// `b"refs/tags/"`) ONLY when the repository uses the `files` ref backend,
    /// has zero loose files under `prefix`, and has a sorted `packed-refs`
    /// file. Returns `Ok(None)` to fall back cleanly to `RefView`.
    pub(crate) fn packed_only_prefix_bytes(&self, prefix: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        if self.transport_reftable()?.is_some() {
            return Ok(None);
        }
        let dir = prefix.strip_suffix(b"/").unwrap_or(prefix);
        match self.shared().read_dir_types(dir) {
            Ok(entries) if !entries.is_empty() => return Ok(None),
            Ok(_) => {}
            Err(crate::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Ok(None),
        }
        let (file, meta) = match self.shared().open_read(b"packed-refs") {
            Ok(pair) => pair,
            Err(crate::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Some(Vec::new()));
            }
            Err(err) => return Err(Error::Filesystem(err)),
        };
        if !matches!(meta.kind, Kind::File { .. }) {
            return Ok(None);
        }
        let packed = PackedRefs::open_with_hint(file, meta.len, self.format().hash, 4096)?;
        packed.raw_prefix_bytes(prefix)
    }

    /// A negative probe avoids decoding and allocating every unrelated
    /// packed ref when opening an ODB without replacement objects.
    pub(crate) fn packed_may_have_prefix(&self, base: &[u8]) -> Result<bool, Error> {
        let (mut file, meta) = match self.shared().open_read(b"packed-refs") {
            Ok(pair) => pair,
            Err(crate::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(err) => return Err(err.into()),
        };
        if meta.len > PACKED_REFS_LIMIT as u64 {
            return Err(Error::Limit("repository file size"));
        }
        let kind = self.format().hash;
        if let Some(found) = packed::sorted_has_prefix(&mut file, meta.len, kind, base)? {
            return Ok(found);
        }
        std::io::Seek::rewind(&mut file)?;
        contains_prefix(file, base, meta.len as usize)
    }

    pub(crate) fn reference_names_and_ids(&self) -> Result<Vec<Reference>, Error> {
        self.query_refs(|_| true, false)
    }

    pub(crate) fn query_refs(
        &self,
        select: impl Fn(&[u8]) -> bool,
        skip_dangling: bool,
    ) -> Result<Vec<Reference>, Error> {
        self.enumerate_targets(select, |_| skip_dangling, |reference, _| reference)
    }

    /// Every resolvable reference for fsck, with per-reference defects
    /// (invalid loose names, unreadable values) reported beside them rather
    /// than failing the whole enumeration. Dangling symbolic refs are skipped.
    pub(crate) fn fsck_references(&self) -> Result<(Vec<Reference>, RefDefects), Error> {
        self.list_references(false, &mut BTreeMap::new(), &RefView::open(self)?)
    }

    pub(crate) fn list_references(
        &self,
        include_root: bool,
        symbolic: &mut BTreeMap<Vec<u8>, Vec<u8>>,
        refs: &RefView<'_>,
    ) -> Result<(Vec<Reference>, RefDefects), Error> {
        let (listed, defects) = refs.list(include_root, symbolic)?;
        let references = listed
            .into_iter()
            .map(|row| Reference {
                name: row.name.into_owned(),
                oid: row.oid,
                peeled: row.peeled,
            })
            .collect();
        Ok((references, defects))
    }

    /// Collect deduplicated object IDs of every live reference under `refs/`
    /// (plus `HEAD` when `include_head` is true) in first-seen order without
    /// allocating per-reference name buffers.
    pub(crate) fn all_ref_tips(&self, include_head: bool) -> Result<Vec<Oid>, Error> {
        let refs = RefView::open_inner(self, None, None, true)?;
        let mut tips = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut last: Option<Oid> = None;
        let mut push_oid = |oid: Oid| {
            if last == Some(oid) {
                return;
            }
            last = Some(oid);
            if seen.insert(crate::ObjectId::from(oid)) {
                tips.push(oid);
            }
        };
        let resolve_sym = |name: &[u8]| -> Result<Option<Oid>, Error> {
            match refs.follow(name) {
                Ok(Some(target)) => Ok(Some(target.oid)),
                Ok(None) | Err(Error::MissingRef(_) | Error::RefCycle) => Ok(None),
                Err(error) => Err(error),
            }
        };
        let mut streamed = false;
        if let Some(table) = &refs.table
            && table.rows.get().is_none()
            && refs.prefixes.is_none()
            && refs.limit.is_none()
        {
            let mut plain = false;
            streamed = table
                .tables
                .visit_single_common(table_error, |name, shared, value| {
                    plain = packed::plain_after_shared(name, if plain { shared } else { 0 });
                    if !plain {
                        validate_stored_name(name)?;
                    }
                    match value {
                        Found::Direct(oid, _) => {
                            if name.starts_with(b"refs/") {
                                push_oid(oid);
                            }
                        }
                        Found::Symbolic(target) => {
                            validate_name(&target)?;
                            if name.starts_with(b"refs/")
                                && let Some(oid) = resolve_sym(name)?
                            {
                                push_oid(oid);
                            }
                        }
                        Found::Deletion => {}
                    }
                    Ok::<_, Error>(())
                })?;
        }
        if !streamed {
            refs.names(false, None, |name, known| {
                match known {
                    Some(target) => push_oid(target.oid),
                    None => {
                        if let Some(oid) = resolve_sym(&name)? {
                            push_oid(oid);
                        }
                    }
                }
                Ok(true)
            })?;
        }
        if include_head && let Some(oid) = resolve_sym(b"HEAD")? {
            push_oid(oid);
        }
        Ok(tips)
    }

    pub(crate) fn query_refs_with_targets(
        &self,
        select: impl Fn(&[u8]) -> bool,
        skip_dangling: bool,
    ) -> Result<Vec<RefAndSymref>, Error> {
        self.enumerate_targets(
            select,
            |_| skip_dangling,
            |reference, target| (reference, target),
        )
    }

    fn enumerate_targets<T>(
        &self,
        select: impl Fn(&[u8]) -> bool,
        skip: impl Fn(&[u8]) -> bool,
        project: impl Fn(Reference, Option<Vec<u8>>) -> T,
    ) -> Result<Vec<T>, Error> {
        let refs = RefView::open_inner(self, None, None, true)?;
        refs.enumerate_targets(select, skip, project)
    }

    pub(crate) fn symbolic_reference(
        &self,
        name: &[u8],
        recursive: bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.symbolic_chain(name, recursive)?.pop())
    }

    pub(crate) fn symbolic_chain(
        &self,
        name: &[u8],
        recursive: bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        validate_name(name)?;
        let view = RefView::open(self)?;
        let mut current = name.to_vec();
        let mut chain = Vec::new();
        let mut seen = BTreeSet::new();
        for _ in 0..=SYMREF_LIMIT {
            if !seen.insert(current.clone()) {
                return Err(Error::RefCycle);
            }
            match view.value(&current)? {
                Some(Value::Symbolic(target)) => {
                    chain.push(target.clone());
                    if !recursive {
                        return Ok(chain);
                    }
                    current = target;
                }
                Some(Value::Direct(_)) | None => return Ok(chain),
            }
        }
        Err(Error::Limit("symbolic reference depth"))
    }

    pub(crate) fn ambiguous_shorthand(&self, revision: &[u8]) -> Result<bool, Error> {
        let end = revision
            .iter()
            .position(|&b| matches!(b, b'^' | b'~'))
            .unwrap_or(revision.len());
        let name = &revision[..end];
        // `@{-N}` names a previous branch by its short name, which Git then
        // resolves like any other shorthand. Resolution reports a bad alias.
        let previous = if name.starts_with(b"@{-") {
            self.checkout_alias(name).ok().flatten()
        } else {
            None
        };
        let name = previous.as_deref().unwrap_or(name);
        if name == b"HEAD"
            || name == b"@"
            || name.starts_with(b"refs/")
            || (name.len() == self.format().hash.byte_len() * 2
                && name.iter().all(u8::is_ascii_hexdigit))
        {
            return Ok(false);
        }
        let view = self.lookup_view()?;
        let mut found = false;
        for candidate in dwim(name) {
            if validate_name(&candidate).is_ok() && view.value(&candidate)?.is_some() {
                if found {
                    return Ok(true);
                }
                found = true;
            }
        }
        Ok(false)
    }

    pub(crate) fn reference_short_name(
        &self,
        name: &[u8],
        strict: bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        self.reference_full_name(name)?
            .map(|full| self.shorten_reference_with_mode(&full, strict))
            .transpose()
    }

    pub(crate) fn reference_full_name(&self, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let view = self.lookup_view()?;
        let expanded = self.revision_alias(name, &view)?;
        let name = expanded.as_deref().unwrap_or(name);
        let candidates = dwim(name);
        for full in candidates {
            if validate_name(&full).is_err() || view.value(&full)?.is_none() {
                continue;
            }
            return Ok(Some(self.symbolic_reference(&full, true)?.unwrap_or(full)));
        }
        Ok(None)
    }

    pub(crate) fn shorten_reference(&self, full: &[u8]) -> Result<Vec<u8>, Error> {
        self.shorten_reference_with_mode(full, true)
    }

    fn shorten_reference_with_mode(&self, full: &[u8], strict: bool) -> Result<Vec<u8>, Error> {
        let view = self.lookup_view()?;
        for prefix in [
            b"refs/remotes/".as_slice(),
            b"refs/heads/",
            b"refs/tags/",
            b"refs/",
        ] {
            let Some(short) = full.strip_prefix(prefix) else {
                continue;
            };
            let short = if prefix == b"refs/remotes/" {
                short.strip_suffix(b"/HEAD").unwrap_or(short)
            } else {
                short
            };
            let mut unique = true;
            for candidate in dwim(short) {
                if candidate == full && !strict {
                    break;
                }
                if candidate != full
                    && validate_name(&candidate).is_ok()
                    && view.value(&candidate)?.is_some()
                {
                    unique = false;
                    break;
                }
            }
            if unique {
                return Ok(short.to_vec());
            }
        }
        Ok(full.to_vec())
    }

    pub(crate) fn head_id(&self) -> Result<Option<Oid>, Error> {
        Ok(self.head_reference()?.1)
    }

    pub(crate) fn head_reference(&self) -> Result<(Option<Vec<u8>>, Option<Oid>), Error> {
        self.head_in(&self.head_view()?)
    }

    pub(crate) fn head_in(
        &self,
        refs: &RefView<'_>,
    ) -> Result<(Option<Vec<u8>>, Option<Oid>), Error> {
        match refs.value(b"HEAD")? {
            Some(Value::Direct(reference)) => Ok((None, Some(reference.oid))),
            Some(Value::Symbolic(target)) if target.starts_with(b"refs/heads/") => {
                let id = refs.follow(&target)?.map(|reference| reference.oid);
                Ok((Some(target), id))
            }
            _ => Err(Error::Malformed("HEAD")),
        }
    }

    pub(crate) fn raw_ref_exists(&self, name: &[u8]) -> Result<bool, Error> {
        if validate_name(name).is_err() {
            return Ok(false);
        }
        Ok(self.lookup_view()?.value(name)?.is_some())
    }

    pub(crate) fn exact_ref_id(&self, name: &[u8]) -> Result<Option<Oid>, Error> {
        // show-ref --verify accepts stored names. Worktree selectors are
        // lookup syntax for revisions and show-ref --exists only.
        validate_stored_name(name)?;
        Ok(self
            .lookup_view()?
            .follow(name)?
            .map(|reference| reference.oid))
    }

    pub(crate) fn files_ref_values(
        &self,
    ) -> Result<BTreeMap<Vec<u8>, crate::reftable::RefValue>, Error> {
        use crate::reftable::RefValue;

        let refs = RefView::open(self)?;
        let mut names: BTreeSet<_> = refs
            .packed
            .range(b"")
            .map(|(name, _)| name.to_vec())
            .collect();
        // From a linked worktree, the shared refs directory also holds the
        // main worktree's private refs, which this view cannot resolve.
        collect_checked(
            self.shared(),
            b"refs",
            &mut names,
            true,
            self.common.is_some(),
            None,
        )?;
        names.insert(b"HEAD".to_vec());
        let mut values = BTreeMap::new();
        for name in names {
            let value = match refs.value(&name)? {
                Some(Value::Direct(PackedRef {
                    oid,
                    peeled: Some(peeled),
                })) => RefValue::Peeled(oid.as_bytes().to_vec(), peeled.as_bytes().to_vec()),
                Some(Value::Direct(reference)) => {
                    RefValue::Direct(reference.oid.as_bytes().to_vec())
                }
                Some(Value::Symbolic(target)) => RefValue::Symbolic(target),
                None => return Err(Error::MissingRef(name)),
            };
            values.insert(name, value);
        }
        if let Some(bytes) = read_optional(self.shared(), b"ORIG_HEAD", REF_LIMIT)? {
            let oid = oid_from_hex(self.format().hash, bytes.trim_ascii_end())?;
            values.insert(
                b"ORIG_HEAD".to_vec(),
                RefValue::Direct(oid.as_bytes().to_vec()),
            );
        }
        Ok(values)
    }

    pub(crate) fn previous_checkout(&self, count: usize) -> Result<Option<Vec<u8>>, Error> {
        if count == 0 {
            return Ok(None);
        }
        Ok(self
            .read_reflog(b"HEAD", usize::MAX)?
            .unwrap_or_default()
            .into_iter()
            .filter_map(|entry| {
                crate::reflog::checkout_message(&entry.message).map(|(source, _)| source.to_vec())
            })
            .nth(count - 1))
    }

    pub(crate) fn checkout_alias(&self, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let digits = if name == b"-" {
            &b"1"[..]
        } else if let Some(digits) = name.strip_prefix(b"@{-").and_then(|n| n.strip_suffix(b"}")) {
            digits
        } else {
            return Ok(None);
        };
        let count = std::str::from_utf8(digits)
            .ok()
            .filter(|_| digits.iter().all(u8::is_ascii_digit))
            .and_then(|value| value.parse::<usize>().ok())
            .ok_or_else(|| Error::InvalidRef(name.to_vec()))?;
        Ok(Some(
            self.previous_checkout(count)?
                .ok_or_else(|| Error::MissingRef(name.to_vec()))?,
        ))
    }

    fn revision_alias(&self, name: &[u8], refs: &RefView<'_>) -> Result<Option<Vec<u8>>, Error> {
        if let Some(prior) = self.checkout_alias(name)? {
            return Ok(Some(prior));
        }
        let Some(branch) = name
            .strip_suffix(b"@{upstream}")
            .or_else(|| name.strip_suffix(b"@{u}"))
        else {
            return Ok(None);
        };
        let key = if branch.is_empty() || branch == b"HEAD" || branch == b"@" {
            match refs.value(b"HEAD")? {
                Some(Value::Symbolic(target)) => target,
                _ => return Err(Error::Unsupported("upstream of detached HEAD")),
            }
        } else if branch.starts_with(b"refs/heads/") {
            branch.to_vec()
        } else {
            [b"refs/heads/".as_slice(), branch].concat()
        };
        let short = key
            .strip_prefix(b"refs/heads/")
            .ok_or_else(|| Error::InvalidRef(key.clone()))?;
        if refs.value(&key)?.is_none() {
            return Err(Error::MissingRef(key));
        }
        let (_, full) = crate::status::upstream(self.config(), short)
            .ok_or(Error::Unsupported("no upstream configured for branch"))?;
        validate_name(&full)?;
        Ok(Some(full))
    }

    pub(crate) fn no_table_replacements(
        &self,
        tables: &crate::reftable::scan::RefTables,
    ) -> Result<bool, Error> {
        // Defer to the ordinary path for custom non-directory prefixes,
        // disabled replacement processing or malformed configuration.
        if !matches!(
            self.config().boolean(b"core", b"usereplacerefs"),
            Ok(None | Some(true))
        ) {
            return Ok(false);
        }
        let Ok(base) = crate::replace::base() else {
            return Ok(false);
        };
        Ok(base.ends_with(b"/")
            && tables
                .first_live_under(&base)
                .map_err(table_error)?
                .is_none())
    }

    /// For a single HEAD lookup, defer loading packed refs until a
    /// symbolic target is missing from loose storage. With no initial
    /// packed metadata, replaced_packed loads even an existing snapshot.
    pub(crate) fn head_view(&self) -> Result<RefView<'_>, Error> {
        if let Some(stack) = self.transport_reftable()? {
            return Ok(RefView {
                table: Some(TableRefs {
                    tables: stack.ref_tables().map_err(table_error)?,
                    rows: OnceCell::new(),
                }),
                ..self.unread_view()
            });
        }
        crate::write::failpoint("inspect.refs-snapshot")?;
        Ok(self.unread_view())
    }

    fn unread_view(&self) -> RefView<'_> {
        RefView {
            repo: self,
            limit: None,
            prefixes: None,
            packed: PackedRefs::empty(self.format().hash),
            listed: OnceCell::new(),
            packed_meta: None,
            replaced_packed: OnceCell::new(),
            saw_refs_replace: Cell::new(None),
            kind: self.format().hash,
            table: None,
        }
    }

    pub(crate) fn open_ref_view(&self) -> Result<RefView<'_>, Error> {
        RefView::open(self)
    }

    /// A view for resolving a few names. It searches a sorted
    /// `packed-refs` for each, so damage elsewhere is not reported, and
    /// reads the whole file only if something lists its names.
    pub(crate) fn lookup_view(&self) -> Result<RefView<'_>, Error> {
        if self.format().reftable {
            return self.head_view();
        }
        let (packed, packed_meta) =
            PackedRefs::open_in_with_meta(self.shared(), self.format().hash, 256)?;
        crate::write::failpoint("inspect.refs-snapshot")?;
        Ok(RefView {
            packed,
            packed_meta,
            ..self.unread_view()
        })
    }

    /// Resolve a simple ref name or full hex OID using an already-opened ref
    /// view without reading the target object from the ODB. Returns `Ok(None)`
    /// for revisions requiring suffix evaluation, abbreviated OID prefix
    /// lookup, or path specs.
    pub(crate) fn resolve_name_only(
        &self,
        revision: &[u8],
        refs: &RefView<'_>,
    ) -> Result<Option<Oid>, Error> {
        Ok(self
            .resolve_peeled_name_only(revision, refs)?
            .map(|(oid, _)| oid))
    }

    /// Resolve a plain ref name or full hex OID, preserving any peeled tag
    /// target already recorded by `packed-refs` or reftable.
    pub(crate) fn resolve_peeled_name_only(
        &self,
        revision: &[u8],
        refs: &RefView<'_>,
    ) -> Result<Option<(Oid, Option<Oid>)>, Error> {
        if revision.len() > REF_LIMIT {
            return Err(Error::Limit("revision name"));
        }
        if revision.iter().any(|&b| matches!(b, b'^' | b'~' | b':')) {
            return Ok(None);
        }
        let expanded = self.revision_alias(revision, refs)?;
        let name = expanded.as_deref().unwrap_or(revision);
        if name.len() == self.format().hash.byte_len() * 2 && name.iter().all(u8::is_ascii_hexdigit)
        {
            return Ok(Some((
                oid_from_hex(self.format().hash, &name.to_ascii_lowercase())?,
                None,
            )));
        }
        let name = if name == b"@" { b"HEAD" } else { name };
        match refs.resolve_name_peeled(name) {
            Ok((reference, _)) => Ok(Some((reference.oid, reference.peeled))),
            Err(Error::MissingRef(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Resolve object IDs and refs, with bounded ancestry and peeling suffixes.
    pub fn resolve(&self, revision: &[u8]) -> Result<Oid, Error> {
        let refs = if revision.split(|&b| matches!(b, b'^' | b'~')).next() == Some(b"HEAD") {
            self.head_view()?
        } else {
            self.lookup_view()?
        };
        let db = if refs.no_table_replacements()? {
            self.raw_object_database()?
        } else {
            self.object_database()?
        };
        self.resolve_with_refs(revision, &refs, &mut ReadSession::new(&db))
    }

    pub(crate) fn resolve_with<D: std::borrow::Borrow<super::odb::ObjectDatabase>>(
        &self,
        revision: &[u8],
        reader: &mut ReadSession<D>,
    ) -> Result<Oid, Error> {
        let refs = if revision.split(|&b| matches!(b, b'^' | b'~')).next() == Some(b"HEAD") {
            self.head_view()?
        } else {
            self.lookup_view()?
        };
        self.resolve_with_refs(revision, &refs, reader)
    }

    pub(crate) fn resolve_with_refs<D: std::borrow::Borrow<super::odb::ObjectDatabase>>(
        &self,
        revision: &[u8],
        refs: &RefView<'_>,
        reader: &mut ReadSession<D>,
    ) -> Result<Oid, Error> {
        Ok(self.resolve_named_with_refs(revision, refs, reader)?.0)
    }

    /// Return the full name chosen by the same lookup that produced the ID.
    /// An object expression (including a peeled or relative ref) is anonymous.
    pub(crate) fn resolve_named_with_refs<D: std::borrow::Borrow<super::odb::ObjectDatabase>>(
        &self,
        revision: &[u8],
        refs: &RefView<'_>,
        reader: &mut ReadSession<D>,
    ) -> Result<(Oid, Option<Vec<u8>>), Error> {
        if revision.len() > REF_LIMIT {
            return Err(Error::Limit("revision name"));
        }
        let end = revision
            .iter()
            .position(|&b| matches!(b, b'^' | b'~'))
            .unwrap_or(revision.len());
        let (name, suffixes) = revision.split_at(end);
        let expanded = self.revision_alias(name, refs)?;
        let name = expanded.as_deref().unwrap_or(name);
        let mut matched = None;
        let mut oid = if name.len() == self.format().hash.byte_len() * 2
            && name.iter().all(u8::is_ascii_hexdigit)
        {
            oid_from_hex(self.format().hash, &name.to_ascii_lowercase())?
        } else {
            let name = if name == b"@" { b"HEAD" } else { name };
            match refs.resolve_name_peeled(name) {
                Ok((reference, full)) => {
                    if suffixes.is_empty()
                        && (full.starts_with(b"refs/") || full.as_ref() == b"HEAD")
                    {
                        matched = Some(full.into_owned());
                    }
                    reference.oid
                }
                Err(Error::MissingRef(_))
                    if (4..self.format().hash.byte_len() * 2).contains(&name.len())
                        && name.iter().all(u8::is_ascii_hexdigit) =>
                {
                    reader
                        .resolve_prefix(&name.to_ascii_lowercase())?
                        .ok_or_else(|| Error::MissingRef(name.to_vec()))?
                }
                Err(error) => return Err(error),
            }
        };
        if suffixes.is_empty() {
            reader.read(oid)?;
            return Ok((oid, matched));
        }
        let mut suffixes = suffixes;
        let mut ancestry_budget = crate::GraphLimits::default().max_commits;
        let mut shallow = None;
        for _ in 0..SYMREF_LIMIT {
            if !matches!(suffixes.first(), Some(b'^' | b'~')) {
                return Err(Error::Unsupported("revision syntax"));
            }
            if !suffixes.starts_with(b"^{") {
                let (operator, number) = suffixes.split_at(1);
                let digits = number
                    .iter()
                    .take_while(|byte| byte.is_ascii_digit())
                    .count();
                let count = if digits == 0 {
                    1
                } else {
                    std::str::from_utf8(&number[..digits])
                        .ok()
                        .and_then(|value| value.parse::<usize>().ok())
                        .ok_or(Error::Limit("revision ancestry"))?
                };
                suffixes = &number[digits..];
                if !suffixes.is_empty() && !matches!(suffixes[0], b'^' | b'~') {
                    return Err(Error::Unsupported("revision syntax"));
                }
                let steps = if operator == b"~" {
                    count
                } else {
                    usize::from(count != 0)
                };
                ancestry_budget = ancestry_budget
                    .checked_sub(steps)
                    .ok_or(Error::Limit("revision ancestry"))?;
                let (commit, mut object) = reader.peel(oid, Some(ObjectKind::Commit))?;
                oid = commit;
                if steps != 0 && shallow.is_none() {
                    shallow = Some(crate::graph::read_shallow_boundaries(
                        self.shared(),
                        self.format().hash,
                        crate::GraphLimits::default(),
                    )?);
                }
                for _ in 0..steps {
                    if shallow
                        .as_ref()
                        .is_some_and(|ids| ids.contains(&oid.into()))
                    {
                        return Err(Error::Malformed(
                            "missing commit parent at shallow boundary",
                        ));
                    }
                    let parents = crate::graph::commit_parents(&object.data, self.format().hash)?;
                    let parent = if operator == b"~" { 0 } else { count - 1 };
                    oid = parents
                        .get(parent)
                        .ok_or(Error::Malformed("missing commit parent"))?
                        .oid();
                    object = reader.read(oid)?;
                    if object.kind != ObjectKind::Commit {
                        return Err(Error::UnexpectedKind {
                            expected: ObjectKind::Commit,
                            actual: object.kind,
                        });
                    }
                }
                if suffixes.is_empty() {
                    return Ok((oid, matched));
                }
                continue;
            }
            let end = suffixes
                .iter()
                .position(|&b| b == b'}')
                .ok_or(Error::Unsupported("revision syntax"))?;
            let expected = match &suffixes[..=end] {
                b"^{}" => None,
                b"^{object}" => {
                    reader.read(oid)?;
                    suffixes = &suffixes[end + 1..];
                    if suffixes.is_empty() {
                        return Ok((oid, matched));
                    }
                    continue;
                }
                b"^{commit}" => Some(ObjectKind::Commit),
                b"^{tree}" => Some(ObjectKind::Tree),
                b"^{blob}" => Some(ObjectKind::Blob),
                b"^{tag}" => Some(ObjectKind::Tag),
                _ => return Err(Error::Unsupported("revision syntax")),
            };
            (oid, _) = reader.peel(oid, expected)?;
            suffixes = &suffixes[end + 1..];
            if suffixes.is_empty() {
                return Ok((oid, matched));
            }
        }
        Err(Error::Limit("revision peeling"))
    }
}

fn table_value(kind: HashKind, value: crate::reftable::RefValue) -> Result<Option<Value>, Error> {
    use crate::reftable::RefValue;
    Ok(Some(match value {
        RefValue::Deletion => return Ok(None),
        RefValue::Direct(oid) => Value::Direct(PackedRef {
            oid: Oid::from_bytes(kind, &oid)?,
            peeled: None,
        }),
        RefValue::Peeled(oid, peeled) => Value::Direct(PackedRef {
            oid: Oid::from_bytes(kind, &oid)?,
            peeled: Some(Oid::from_bytes(kind, &peeled)?),
        }),
        RefValue::Symbolic(target) => {
            validate_name(&target)?;
            Value::Symbolic(target)
        }
    }))
}

fn found_value(found: &Found) -> Result<Option<Value>, Error> {
    Ok(match found {
        Found::Deletion => None,
        &Found::Direct(oid, peeled) => Some(Value::Direct(PackedRef { oid, peeled })),
        Found::Symbolic(target) => {
            validate_name(target)?;
            Some(Value::Symbolic(target.clone()))
        }
    })
}

/// A reftable stack, with the rows of the view's prefixes once decoded.
struct TableRefs {
    tables: RefTables,
    rows: OnceCell<RefRows>,
}

pub(crate) struct RefView<'a> {
    repo: &'a Repository,
    limit: Option<usize>,
    /// Names the view lists: every name, or those starting with one of
    /// these. Lookups by full name are never limited.
    prefixes: Option<Vec<Vec<u8>>>,
    packed: PackedRefs,
    /// The packed names under `prefixes`, once something lists them, when
    /// `packed` is only searched.
    listed: OnceCell<PackedRefs>,
    packed_meta: Option<Meta>,
    replaced_packed: OnceCell<PackedRefs>,
    /// Memoized presence of `refs/replace` observed while scanning `refs/`.
    saw_refs_replace: Cell<Option<bool>>,
    kind: HashKind,
    table: Option<TableRefs>,
}

fn table_error(error: crate::reftable::Error) -> Error {
    Error::Filesystem(crate::Error::Other(Box::new(error)))
}

impl<'a> RefView<'a> {
    pub(crate) fn open(repo: &'a Repository) -> Result<Self, Error> {
        Self::open_for(repo, None)
    }

    /// Open a view that lists only names starting with one of `prefixes`.
    /// It reads just those rows from sorted storage, so damage elsewhere
    /// is not reported.
    pub(crate) fn open_for(
        repo: &'a Repository,
        prefixes: Option<Vec<Vec<u8>>>,
    ) -> Result<Self, Error> {
        Self::open_limited(repo, prefixes, None)
    }

    pub(crate) fn open_limited(
        repo: &'a Repository,
        prefixes: Option<Vec<Vec<u8>>>,
        limit: Option<usize>,
    ) -> Result<Self, Error> {
        Self::open_inner(repo, prefixes, limit, false)
    }

    fn open_inner(
        repo: &'a Repository,
        prefixes: Option<Vec<Vec<u8>>>,
        limit: Option<usize>,
        stream: bool,
    ) -> Result<Self, Error> {
        let kind = repo.format().hash;
        // Drop repeats and names already covered by a shorter prefix.
        let prefixes = prefixes.map(|mut prefixes| {
            prefixes.sort();
            prefixes.dedup_by(|longer, shorter| longer.starts_with(shorter));
            prefixes
        });
        if let Some(stack) = repo.transport_reftable()? {
            let view = Self {
                repo,
                limit,
                packed: PackedRefs::empty(kind),
                listed: OnceCell::new(),
                packed_meta: None,
                replaced_packed: OnceCell::new(),
                saw_refs_replace: Cell::new(None),
                kind,
                table: Some(TableRefs {
                    tables: stack.ref_tables().map_err(table_error)?,
                    rows: OnceCell::new(),
                }),
                prefixes,
            };
            if !stream {
                view.table_rows()?;
            }
            return Ok(view);
        }
        let (packed, packed_meta) = if prefixes.is_some() || limit.is_some() {
            let head_hint = match (prefixes.is_none(), limit) {
                (true, Some(n)) => n
                    .saturating_mul(kind.byte_len() * 2 + 28)
                    .saturating_add(64)
                    .clamp(4096, 65536),
                _ => 4096,
            };
            PackedRefs::open_in_with_meta(repo.shared(), kind, head_hint)?
        } else {
            let packed_meta = repo.shared().lstat(b"packed-refs")?;
            let packed = match read_optional(repo.shared(), b"packed-refs", PACKED_REFS_LIMIT)? {
                Some(bytes) => PackedRefs::parse(bytes, kind)?,
                None => PackedRefs::empty(kind),
            };
            (packed, packed_meta)
        };
        let view = Self {
            repo,
            limit,
            packed,
            listed: OnceCell::new(),
            packed_meta,
            replaced_packed: OnceCell::new(),
            saw_refs_replace: Cell::new(None),
            kind,
            table: None,
            prefixes,
        };
        if limit.is_none() {
            view.listed_packed()?;
        }
        crate::write::failpoint("inspect.refs-snapshot")?;
        Ok(view)
    }

    /// The captured packed names that the view lists.
    fn listed_packed(&self) -> Result<&PackedRefs, Error> {
        if self.listed.get().is_none() {
            match self.packed.subset(&self.owned_prefixes())? {
                Some(rows) => drop(self.listed.set(rows)),
                None => return Ok(&self.packed),
            }
        }
        Ok(self.listed.get().unwrap_or(&self.packed))
    }

    /// Point lookup for the replacement namespace on this same immutable
    /// snapshot. An independent full listing would defeat a bounded query.
    pub(crate) fn no_table_replacements(&self) -> Result<bool, Error> {
        if let Some(table) = &self.table {
            return self.repo.no_table_replacements(&table.tables);
        }
        if !matches!(
            self.repo.config().boolean(b"core", b"usereplacerefs"),
            Ok(None | Some(true))
        ) {
            return Ok(false);
        }
        let Ok(base) = crate::replace::base() else {
            return Ok(false);
        };
        let Some(directory) = base.strip_suffix(b"/") else {
            return Ok(false);
        };
        if directory == b"refs/replace" && self.saw_refs_replace.get() == Some(false) {
            return Ok(self.packed.has_prefix(&base)? == Some(false));
        }
        if self.repo.shared().lstat(directory)?.is_some() {
            return Ok(false);
        }
        Ok(self.packed.has_prefix(&base)? == Some(false))
    }

    fn owned_prefixes(&self) -> Vec<Vec<u8>> {
        let prefixes = self.listed_prefixes();
        prefixes.into_iter().map(<[u8]>::to_vec).collect()
    }

    /// The listed prefixes, where one empty prefix covers every name.
    fn listed_prefixes(&self) -> Vec<&[u8]> {
        match &self.prefixes {
            Some(prefixes) => prefixes.iter().map(Vec::as_slice).collect(),
            None => vec![b""],
        }
    }

    fn lists(&self, name: &[u8]) -> bool {
        self.prefixes
            .as_ref()
            .is_none_or(|prefixes| prefixes.iter().any(|prefix| name.starts_with(prefix)))
    }

    fn table_rows(&self) -> Result<Option<&RefRows>, Error> {
        let Some(table) = &self.table else {
            return Ok(None);
        };
        if table.rows.get().is_none() {
            let rows = if let Some(limit) = self.limit {
                let prefixes = self.listed_prefixes();
                if prefixes.len() == 1 {
                    table.tables.first_rows_under(prefixes[0], limit)
                } else {
                    table.tables.rows(&prefixes)
                }
            } else {
                table.tables.rows(&self.listed_prefixes())
            }
            .map_err(table_error)?;
            for (name, value) in rows.iter() {
                if packed::check_name(name).is_err() {
                    validate_stored_name(name)?;
                }
                if let Found::Symbolic(target) = value {
                    validate_name(target)?;
                }
            }
            let _ = table.rows.set(rows);
        }
        Ok(table.rows.get())
    }

    fn replaced_packed(&self) -> Result<Option<&PackedRefs>, Error> {
        if self.replaced_packed.get().is_none()
            && self.repo.shared().lstat(b"packed-refs")? != self.packed_meta
        {
            // A view that read every name is a listing and looks each of
            // them up again. Other views search for the few they need.
            let lists = self.packed.len() > 0 || self.listed.get().is_some();
            let latest = if lists {
                match read_optional(self.repo.shared(), b"packed-refs", PACKED_REFS_LIMIT)? {
                    Some(bytes) => PackedRefs::parse(bytes, self.kind)?,
                    None => PackedRefs::empty(self.kind),
                }
            } else {
                PackedRefs::open_in(self.repo.shared(), self.kind)?
            };
            let _ = self.replaced_packed.set(latest);
        }
        Ok(self.replaced_packed.get())
    }

    /// Pass each of the view's names in order, with its value when that is
    /// already known. Loose files that are not references are
    /// added to `invalid`, or fail the listing without it.
    fn names<'v>(
        &'v self,
        include_root: bool,
        mut invalid: Option<&mut Vec<Vec<u8>>>,
        mut found: impl FnMut(Cow<'v, [u8]>, Option<PackedRef>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let root = |name: &[u8]| {
            include_root && root_ref(name) && !matches!(name, b"FETCH_HEAD" | b"MERGE_HEAD")
        };
        if let Some(rows) = self.table_rows()? {
            for (name, value) in rows.iter() {
                if !name.starts_with(b"refs/") && !root(name) {
                    continue;
                }
                let known = match value {
                    &Found::Direct(oid, peeled) => Some(PackedRef { oid, peeled }),
                    Found::Symbolic(_) | Found::Deletion => None,
                };
                if !found(Cow::Borrowed(name), known)? {
                    break;
                }
            }
            return Ok(());
        }
        let git = &self.repo.git;
        let linked = self.repo.common.is_some();
        let mut loose: BTreeMap<Vec<u8>, Option<PackedRef>> = BTreeMap::new();
        if include_root {
            for (name, _) in git.read_dir_types(b"")? {
                if root(&name) && self.lists(&name) {
                    loose.insert(name, None);
                }
            }
        }
        let loose_limit = self.limit.filter(|_| !include_root && !linked);
        let mut direct_loose = 0usize;
        for prefix in self.listed_prefixes() {
            if loose_limit.is_some_and(|lim| direct_loose >= lim) {
                break;
            }
            if let Some(directory) =
                loose_directory(self.repo.shared(), prefix, Some(&self.saw_refs_replace))?
            {
                collect_checked_values(
                    self.repo.shared(),
                    &directory,
                    self.kind,
                    &mut loose,
                    false,
                    linked,
                    invalid.as_deref_mut(),
                    loose_limit,
                    &mut direct_loose,
                    Some(&self.saw_refs_replace),
                    |name| self.lists(name),
                )?;
            }
        }
        if linked {
            let mut ignored_direct = 0usize;
            for prefix in [
                b"refs/bisect".as_slice(),
                b"refs/worktree",
                b"refs/rewritten",
            ] {
                collect_checked_values(
                    git,
                    prefix,
                    self.kind,
                    &mut loose,
                    true,
                    false,
                    invalid.as_deref_mut(),
                    None,
                    &mut ignored_direct,
                    None,
                    |name| self.lists(name),
                )?;
            }
        }
        if self.prefixes.is_some() {
            loose.retain(|name, _| self.lists(name));
            if let Some(invalid) = &mut invalid {
                invalid.retain(|name| self.lists(name));
            }
        }
        let mut emitted = 0usize;
        let mut emit = |name: Cow<'v, [u8]>, known: Option<PackedRef>| -> Result<bool, Error> {
            if emitted >= REF_COUNT_LIMIT {
                return Err(Error::Limit("reference count"));
            }
            emitted += 1;
            found(name, known)
        };
        if let Some(latest) = self.replaced_packed()? {
            // The loose names cover the newer file. A captured entry that
            // it lacks was deleted.
            let rows = latest.subset(&self.owned_prefixes())?;
            let latest = rows.as_ref().unwrap_or(latest);
            for prefix in self.listed_prefixes() {
                for (name, _) in latest.range(prefix) {
                    if loose.len() >= REF_COUNT_LIMIT && !loose.contains_key(name) {
                        return Err(Error::Limit("reference count"));
                    }
                    loose.entry(name.to_vec()).or_insert(None);
                }
            }
            for name in loose.into_keys() {
                if !emit(Cow::Owned(name), None)? {
                    break;
                }
            }
            return Ok(());
        }
        // Directory enumeration already tells which names can have loose
        // overrides. Direct regular files were read while their parent
        // directory anchor was open; symrefs and unusual leaves resolve below.
        // Every direct loose ref is guaranteed to emit a valid entry; only
        // non-direct loose entries (symrefs/broken files) can shadow a packed
        // ref without producing a valid output, so `limit + non_direct` packed
        // rows suffice to cover the first `limit` valid sorted references.
        if let Some(limit) = self.limit {
            let non_direct = loose.values().filter(|v| v.is_none()).count();
            let prefixes = self.listed_prefixes();
            if prefixes.len() == 1
                && let Some(rows) = self
                    .packed
                    .first_rows_under(prefixes[0], limit.saturating_add(non_direct))?
            {
                let _ = self.listed.set(rows);
            }
        }
        let packed = self.listed_packed()?;
        let mut loose = loose.into_iter().peekable();
        for prefix in self.listed_prefixes() {
            for (name, value) in packed.range(prefix) {
                while let Some((first, known)) = loose.next_if(|(first, _)| first.as_slice() < name)
                {
                    if !emit(Cow::Owned(first), known)? {
                        return Ok(());
                    }
                }
                if let Some((same, known)) = loose.next_if(|(first, _)| first == name) {
                    if !emit(Cow::Owned(same), known)? {
                        return Ok(());
                    }
                } else if !emit(Cow::Borrowed(name), Some(value))? {
                    return Ok(());
                }
            }
        }
        for (name, known) in loose {
            if !emit(Cow::Owned(name), known)? {
                break;
            }
        }
        Ok(())
    }

    /// List readable references in name order, with their defects beside
    /// them. The targets of symbolic references go to `symbolic`.
    pub(crate) fn list(
        &self,
        include_root: bool,
        symbolic: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> Result<(Vec<Listed<'_>>, RefDefects), Error> {
        let mut invalid = Vec::new();
        let mut defects = Vec::new();
        let mut result = Vec::with_capacity(match self.limit {
            Some(n) => n.min(4096),
            None => self.estimated_len(),
        });
        self.names(include_root, Some(&mut invalid), |name, known| {
            if self.limit == Some(result.len()) {
                return Ok(false);
            }
            let resolved = match known {
                Some(target) => Ok(Some(target)),
                None => {
                    let mut symref = None;
                    let resolved = self.follow_recording(&name, &mut symref);
                    if let Some(target) = symref {
                        symbolic.insert(name.to_vec(), target);
                    }
                    resolved
                }
            };
            match resolved {
                Ok(Some(target)) => result.push(Listed {
                    name,
                    oid: target.oid,
                    peeled: target.peeled,
                }),
                Ok(None) | Err(Error::MissingRef(_)) => {}
                Err(error @ Error::Limit(_)) => return Err(error),
                Err(error) => defects.push((name.into_owned(), RefDefect::BadContent(error))),
            }
            Ok(self.limit != Some(result.len()))
        })?;
        defects.extend(invalid.into_iter().map(|name| (name, RefDefect::BadName)));
        defects.sort_by(|left, right| left.0.cmp(&right.0));
        Ok((result, defects))
    }

    fn estimated_len(&self) -> usize {
        if let Some(table) = &self.table {
            return table.rows.get().map_or(0, |rows| rows.len());
        }
        self.listed.get().map_or(self.packed.len(), PackedRefs::len)
    }

    /// Strict ref listing over this already-opened (optionally prefix-bounded) view.
    /// Skips dangling and cyclic symrefs like `listed_references`, borrows packed names,
    /// and optionally records immediate symbolic targets without re-opening the store.
    pub(crate) fn list_strict(
        &self,
        include_root: bool,
        mut symbolic: Option<&mut BTreeMap<Vec<u8>, Vec<u8>>>,
    ) -> Result<Vec<Listed<'_>>, Error> {
        let mut result = Vec::with_capacity(match self.limit {
            Some(n) => n.min(4096),
            None => self.estimated_len(),
        });
        self.names(include_root, None, |name, known| {
            if self.limit == Some(result.len()) {
                return Ok(false);
            }
            let target = match known {
                Some(target) => target,
                None => {
                    let mut symref = None;
                    match self.follow_recording(&name, &mut symref) {
                        Ok(Some(target)) => {
                            if let (Some(map), Some(dest)) = (symbolic.as_deref_mut(), symref) {
                                map.insert(name.to_vec(), dest);
                            }
                            target
                        }
                        Ok(None) | Err(Error::MissingRef(_) | Error::RefCycle) => return Ok(true),
                        Err(error) => return Err(error),
                    }
                }
            };
            result.push(Listed {
                name,
                oid: target.oid,
                peeled: target.peeled,
            });
            Ok(self.limit != Some(result.len()))
        })?;
        Ok(result)
    }

    pub(crate) fn enumerate_targets<T>(
        &self,
        select: impl Fn(&[u8]) -> bool,
        skip: impl Fn(&[u8]) -> bool,
        project: impl Fn(Reference, Option<Vec<u8>>) -> T,
    ) -> Result<Vec<T>, Error> {
        let mut result = Vec::with_capacity(self.estimated_len());
        let mut append = |name: Cow<'_, [u8]>, known: Option<PackedRef>| {
            if !select(&name) {
                return Ok(true);
            }
            let mut symbolic = None;
            let target = match known {
                Some(target) => target,
                None => match self.follow_recording(&name, &mut symbolic) {
                    Ok(Some(target)) => target,
                    Ok(None) => return Ok(true),
                    Err(Error::MissingRef(_) | Error::RefCycle) if skip(&name) => return Ok(true),
                    Err(error) => return Err(error),
                },
            };
            result.push(project(
                Reference {
                    name: name.into_owned(),
                    oid: target.oid,
                    peeled: target.peeled,
                },
                symbolic,
            ));
            Ok(true)
        };
        if let Some(table) = &self.table
            && table.rows.get().is_none()
            && self.prefixes.is_none()
            && self.limit.is_none()
        {
            let mut plain = false;
            if table
                .tables
                .visit_single_common(table_error, |name, shared, value| {
                    plain = packed::plain_after_shared(name, if plain { shared } else { 0 });
                    if !plain {
                        validate_stored_name(name)?;
                    }
                    let known = match value {
                        Found::Direct(oid, peeled) => Some(PackedRef { oid, peeled }),
                        Found::Symbolic(target) => {
                            validate_name(&target)?;
                            None
                        }
                        Found::Deletion => return Ok(()),
                    };
                    if name.starts_with(b"refs/") {
                        append(Cow::Borrowed(name), known)?;
                    }
                    Ok::<_, Error>(())
                })?
            {
                return Ok(result);
            }
        }
        self.names(false, None, append)?;
        Ok(result)
    }

    fn value(&self, name: &[u8]) -> Result<Option<Value>, Error> {
        if let Some((id, short)) = qualified(name)? {
            let common = self.repo.shared();
            let git = if let Some(id) = id {
                let path = [b"worktrees/".as_slice(), id].concat();
                if common.lstat(&path)?.is_none() {
                    return Ok(None);
                }
                let admin = common.sub(&path)?;
                // Never follow an admin redirect supplied by a lookup. Only
                // registered children of the held common directory qualify.
                if read_optional(&admin, b"commondir", REF_LIMIT)?.is_none()
                    || read_optional(&admin, b"gitdir", REF_LIMIT)?.is_none()
                {
                    return Ok(None);
                }
                admin
            } else {
                common.clone()
            };
            // Git qualifies only the first hop. A symbolic target is
            // another name resolved in the caller's ordinary ref view.
            return self.value_at(&git, short, true);
        }
        let root = if is_per_worktree(name) {
            &self.repo.git
        } else {
            self.repo.shared()
        };
        self.value_at(root, name, false)
    }

    fn value_at(
        &self,
        root: &Anchor,
        name: &[u8],
        qualified: bool,
    ) -> Result<Option<Value>, Error> {
        if matches!(name, b"FETCH_HEAD" | b"MERGE_HEAD")
            && let Some(oid) = pseudoref(root, self.kind, name)?
        {
            return Ok(Some(Value::Direct(PackedRef { oid, peeled: None })));
        }
        if let Some(table) = &self.table {
            if !qualified {
                return match table.tables.find(name).map_err(table_error)? {
                    Some(found) => found_value(&found),
                    None => Ok(None),
                };
            }
            let hash = match self.kind {
                HashKind::Sha1 => crate::reftable::Hash::Sha1,
                HashKind::Sha256 => crate::reftable::Hash::Sha256,
            };
            return match crate::reftable::Stack::open_at(root, hash)
                .and_then(|stack| stack.reference(name))
                .map_err(|error| Error::Filesystem(crate::Error::Other(Box::new(error))))?
            {
                Some(value) => table_value(self.kind, value),
                None => Ok(None),
            };
        }
        let local = is_per_worktree(name);
        // Descending through a leaf or looking up a directory does not name a ref.
        let packed = || -> Result<Option<Value>, Error> {
            let captured = if self.limit.is_none()
                && self.lists(name)
                && let Some(listed) = self.listed.get()
            {
                listed.get(name)?
            } else {
                self.packed.get(name)?
            };
            if local || !name.starts_with(b"refs/") {
                return Ok(captured.map(Value::Direct));
            }
            // A pack-refs writer can remove the loose file after this view
            // captured packed-refs. The captured value can be older than
            // the removed file, so a whole-file replacement decides alone.
            // A name it lacks was deleted.
            Ok(match self.replaced_packed()? {
                Some(latest) => latest.get(name)?,
                None => captured,
            }
            .map(Value::Direct))
        };
        match root.lstat(name) {
            Ok(Some(meta)) if meta.kind != Kind::Dir => {}
            Ok(_) => return packed(),
            Err(crate::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory => {
                return packed();
            }
            Err(error) => return Err(error.into()),
        }
        let Some(bytes) = read_optional(root, name, REF_LIMIT)? else {
            return packed();
        };
        let bytes = bytes.trim_ascii_end();
        if let Some(symref) = bytes.strip_prefix(b"ref:") {
            let symref = symref.trim_ascii_start();
            validate_name(symref)?;
            Ok(Some(Value::Symbolic(symref.to_vec())))
        } else {
            let oid = oid_from_hex(self.kind, bytes)?;
            Ok(Some(Value::Direct(PackedRef { oid, peeled: None })))
        }
    }

    /// The name a symbolic chain from `name` ends at: the reference that
    /// holds the value. Git reports this name, not the first hop, as a
    /// listed reference's symbolic target and as the current branch. A
    /// chain that is broken, cyclic or too deep stops wherever the walk
    /// does. Listings leave such references out, so that name is not shown.
    pub(crate) fn referent(&self, name: &[u8]) -> Vec<u8> {
        let mut name = name.to_vec();
        for _ in 0..=SYMREF_LIMIT {
            match self.value(&name) {
                Ok(Some(Value::Symbolic(target))) => name = target,
                _ => break,
            }
        }
        name
    }

    pub(crate) fn exact_ref_id(&self, name: &[u8]) -> Result<Option<Oid>, Error> {
        validate_stored_name(name)?;
        Ok(self.follow(name)?.map(|reference| reference.oid))
    }

    /// Whether `name` resolves to a valid live reference in this view.
    /// Used by bounded/prefixed `ref_format` `%(refname:short)` disambiguation
    /// without enumerating the entire reference namespace or reading unrelated
    /// `packed-refs` windows.
    pub(crate) fn has_ref_name(&self, name: &[u8]) -> bool {
        if validate_name(name).is_err() {
            return false;
        }
        if self.table.is_none() {
            for prefix in [b"refs/tags/".as_slice(), b"refs/heads/", b"refs/remotes/"] {
                if name.starts_with(prefix)
                    && matches!(self.packed.has_prefix(prefix), Ok(Some(false)))
                {
                    let anchor = if is_per_worktree(name) {
                        &self.repo.git
                    } else {
                        self.repo.shared()
                    };
                    if !matches!(anchor.lstat(name), Ok(Some(_))) {
                        return false;
                    }
                    break;
                }
            }
        }
        matches!(self.follow(name), Ok(Some(_)))
    }

    /// Conservative check for whether any ref might exist under a namespace
    /// prefix such as `refs/tags/`, `refs/heads/`, or `refs/remotes/`.
    /// Returns `false` only when both loose directory and `packed-refs` prove
    /// the namespace is empty.
    pub(crate) fn may_have_namespace(&self, prefix: &[u8]) -> bool {
        if self.table.is_some() {
            return true;
        }
        let Some(dir) = prefix.strip_suffix(b"/") else {
            return true;
        };
        if self.repo.shared().lstat(dir).ok().flatten().is_some() {
            return true;
        }
        if self.repo.common.is_some() && self.repo.git.lstat(dir).ok().flatten().is_some() {
            return true;
        }
        !matches!(self.packed.has_prefix(prefix), Ok(Some(false)))
    }

    fn follow(&self, name: &[u8]) -> Result<Option<PackedRef>, Error> {
        self.follow_recording(name, &mut None)
    }

    // Capture the advertised target during resolution. Rereading the first
    // ref separately could pair a changed target with the previous OID.
    fn follow_recording(
        &self,
        name: &[u8],
        symbolic: &mut Option<Vec<u8>>,
    ) -> Result<Option<PackedRef>, Error> {
        let mut name = name.to_vec();
        let mut seen = BTreeSet::new();
        for _ in 0..=SYMREF_LIMIT {
            if !seen.insert(name.clone()) {
                return Err(Error::RefCycle);
            }
            match self.value(&name)? {
                Some(Value::Direct(data)) => return Ok(Some(data)),
                None if seen.len() == 1 => return Ok(None),
                None => return Err(Error::MissingRef(name)),
                Some(Value::Symbolic(target)) => {
                    if seen.len() == 1 {
                        *symbolic = Some(target.clone());
                    }
                    name = target;
                }
            }
        }
        Err(Error::Limit("symbolic reference depth"))
    }

    fn resolve_name_peeled<'n>(&self, name: &'n [u8]) -> Result<(PackedRef, Cow<'n, [u8]>), Error> {
        if root_ref(name)
            && let Some(reference) = self.follow(name)?
        {
            return Ok((reference, Cow::Borrowed(name)));
        }
        if name == b"HEAD" || name.starts_with(b"refs/") || qualified(name)?.is_some() {
            validate_name(name)?;
            return self
                .follow(name)?
                .map(|reference| (reference, Cow::Borrowed(name)))
                .ok_or_else(|| Error::MissingRef(name.to_vec()));
        }
        for prefix in [
            b"refs/".as_slice(),
            b"refs/tags/",
            b"refs/heads/",
            b"refs/remotes/",
        ] {
            let full = [prefix, name].concat();
            validate_name(&full)?;
            if let Some(reference) = self.follow(&full)? {
                return Ok((reference, Cow::Owned(full)));
            }
        }
        let full = [b"refs/remotes/".as_slice(), name, b"/HEAD"].concat();
        validate_name(&full)?;
        self.follow(&full)?
            .map(|reference| (reference, Cow::Owned(full)))
            .ok_or_else(|| Error::MissingRef(name.to_vec()))
    }
}

/// Git stores FETCH_HEAD and MERGE_HEAD as files with either backend.
/// Revision lookup selects the first object from their multi-record format.
fn pseudoref(git: &Anchor, kind: HashKind, name: &[u8]) -> Result<Option<Oid>, Error> {
    let Some(bytes) = read_optional(git, name, FETCH_HEAD_LIMIT)? else {
        return Ok(None);
    };
    let Some(first) = bytes
        .split(|&byte| byte == b'\n')
        .next()
        .filter(|line| !line.is_empty())
    else {
        return Ok(None);
    };
    let end = first
        .iter()
        .position(|&byte| byte == b'\t' || byte == b' ')
        .unwrap_or(first.len());
    oid_from_hex(kind, &first[..end]).map(Some)
}

const FETCH_HEAD_LIMIT: usize = 64 * 1024 * 1024;

fn dwim(name: &[u8]) -> [Vec<u8>; 6] {
    [
        name.to_vec(),
        [b"refs/".as_slice(), name].concat(),
        [b"refs/tags/".as_slice(), name].concat(),
        [b"refs/heads/".as_slice(), name].concat(),
        [b"refs/remotes/".as_slice(), name].concat(),
        [b"refs/remotes/".as_slice(), name, b"/HEAD"].concat(),
    ]
}

fn root_ref(name: &[u8]) -> bool {
    (name.ends_with(b"_HEAD")
        || name.starts_with(b"BISECT_")
        || matches!(
            name,
            b"HEAD"
                | b"AUTO_MERGE"
                | b"MERGE_AUTOSTASH"
                | b"NOTES_MERGE_PARTIAL"
                | b"NOTES_MERGE_REF"
        ))
        && name
            .iter()
            .all(|b| b.is_ascii_uppercase() || matches!(b, b'-' | b'_'))
}

type Qualified<'a> = (Option<&'a [u8]>, &'a [u8]);

fn qualified(name: &[u8]) -> Result<Option<Qualified<'_>>, Error> {
    let invalid = || Error::InvalidRef(name.to_vec());
    let (id, short) = if let Some(rest) = name.strip_prefix(b"worktrees/") {
        let end = rest.iter().position(|&b| b == b'/').ok_or_else(invalid)?;
        let id = &rest[..end];
        if rgit_kernel::path::validate_component(id).is_err()
            || id.starts_with(b".rgit-wt-")
            || id.ends_with(b".lock")
        {
            return Err(invalid());
        }
        (Some(id), &rest[end + 1..])
    } else if let Some(short) = name.strip_prefix(b"main-worktree/") {
        (None, short)
    } else {
        return Ok(None);
    };
    if name.len() > REF_LIMIT || !is_per_worktree(short) || validate_stored_name(short).is_err() {
        return Err(invalid());
    }
    Ok(Some((id, short)))
}

pub(crate) fn validate_name(name: &[u8]) -> Result<(), Error> {
    if qualified(name)?.is_some() {
        return Ok(());
    }
    validate_stored_name(name)
}

fn validate_stored_name(name: &[u8]) -> Result<(), Error> {
    if root_ref(name) && name.len() <= REF_LIMIT {
        return Ok(());
    }
    if name.len() > REF_LIMIT
        || !name.starts_with(b"refs/")
        || validate_refname(name).is_err()
        || rgit_kernel::path::validate_path(name).is_err()
    {
        return Err(Error::InvalidRef(name.to_vec()));
    }
    Ok(())
}

pub(crate) fn is_per_worktree(name: &[u8]) -> bool {
    !name.contains(&b'/')
        || [
            b"refs/bisect/".as_slice(),
            b"refs/worktree/",
            b"refs/rewritten/",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

pub(crate) fn collect_private(git: &Anchor, names: &mut BTreeSet<Vec<u8>>) -> Result<(), Error> {
    for prefix in [
        b"refs/bisect".as_slice(),
        b"refs/worktree",
        b"refs/rewritten",
    ] {
        collect_checked(git, prefix, names, true, false, None)?;
    }
    Ok(())
}

/// The loose directory holding every name that starts with `prefix`, when
/// it exists. Each step compares listed names, because a lookup would accept
/// another spelling on a file system that ignores case.
fn loose_directory(
    anchor: &Anchor,
    prefix: &[u8],
    saw_refs_replace: Option<&Cell<Option<bool>>>,
) -> Result<Option<Vec<u8>>, Error> {
    if b"refs/".starts_with(prefix) {
        return Ok(Some(b"refs".to_vec()));
    }
    let Some(end) = prefix.iter().rposition(|&byte| byte == b'/') else {
        return Ok(None);
    };
    let mut parts = prefix[..end].split(|&byte| byte == b'/');
    if parts.next() != Some(b"refs") {
        return Ok(None);
    }
    let mut directory = b"refs".to_vec();
    for part in parts {
        let entries = read_present(anchor, &directory)?;
        if directory == b"refs"
            && let Some(cell) = saw_refs_replace
            && cell.get().is_none()
        {
            cell.set(Some(entries.iter().any(|(name, _)| name == b"replace")));
        }
        let found = entries
            .into_iter()
            .any(|(name, kind)| name == part && kind == Kind::Dir);
        if !found {
            return Ok(None);
        }
        directory.push(b'/');
        directory.extend_from_slice(part);
    }
    Ok(Some(directory))
}

/// The entries of a loose directory. Deleting the last reference below a
/// directory removes it, possibly after its parent was read.
fn read_present(anchor: &Anchor, directory: &[u8]) -> Result<Vec<(Vec<u8>, Kind)>, Error> {
    match anchor.read_dir_types(directory) {
        Err(crate::Error::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound && directory != b"refs" =>
        {
            Ok(Vec::new())
        }
        entries => Ok(entries?),
    }
}

/// Collect loose reference names below `prefix`. With `invalid`, a path that
/// is not a valid reference name (including a hidden leaf) is recorded there
/// instead of being skipped or failing the walk.
fn collect_checked(
    anchor: &Anchor,
    prefix: &[u8],
    names: &mut BTreeSet<Vec<u8>>,
    optional: bool,
    skip_per_worktree: bool,
    mut invalid: Option<&mut Vec<Vec<u8>>>,
) -> Result<(), Error> {
    if optional && anchor.lstat(prefix)?.is_none() {
        return Ok(());
    }
    let mut pending = vec![prefix.to_vec()];
    let mut count = 0;
    while let Some(parent) = pending.pop() {
        for (leaf, kind) in read_present(anchor, &parent)? {
            count += 1;
            if names.len() >= REF_COUNT_LIMIT || count > REF_COUNT_LIMIT {
                return Err(Error::Limit("reference count"));
            }
            // Ref updates publish through *.lock files.
            if leaf.ends_with(b".lock") {
                continue;
            }
            let name = [parent.as_slice(), b"/", &leaf].concat();
            if leaf.starts_with(b".") {
                if let Some(invalid) = invalid.as_deref_mut() {
                    invalid.push(name);
                }
                continue;
            }
            if skip_per_worktree
                && (is_per_worktree(&name)
                    || matches!(
                        name.as_slice(),
                        b"refs/bisect" | b"refs/worktree" | b"refs/rewritten"
                    ))
            {
                continue;
            }
            match (validate_name(&name), invalid.as_deref_mut()) {
                (Ok(()), _) => {}
                (Err(_), Some(invalid)) => {
                    invalid.push(name);
                    continue;
                }
                (Err(error), None) => return Err(error),
            }
            if kind == Kind::Dir {
                pending.push(name);
            } else {
                names.insert(name);
            }
        }
    }
    Ok(())
}

/// Compare two directory entries in the exact byte order of their full
/// reference names: a directory entry represents names starting with
/// `<leaf>/`, whereas a regular leaf ends at `<leaf>`.
fn compare_ref_dir_entries(left: &(Vec<u8>, Kind), right: &(Vec<u8>, Kind)) -> std::cmp::Ordering {
    let a = left.0.as_slice();
    let b = right.0.as_slice();
    let common = a.len().min(b.len());
    match a[..common].cmp(&b[..common]) {
        std::cmp::Ordering::Equal => {
            let next_a = a
                .get(common)
                .copied()
                .or_else(|| (left.1 == Kind::Dir).then_some(b'/'));
            let next_b = b
                .get(common)
                .copied()
                .or_else(|| (right.1 == Kind::Dir).then_some(b'/'));
            next_a.cmp(&next_b)
        }
        other => other,
    }
}

/// Collect loose references and read direct regular files directly through
/// each already-open directory anchor, avoiding per-ref `lstat` + directory
/// re-open overhead. Symrefs, non-regular entries, and malformed files stay
/// `None` so callers resolve and report them through the ordinary `value_at` path.
#[allow(clippy::too_many_arguments)]
fn collect_checked_values(
    anchor: &Anchor,
    prefix: &[u8],
    hash: HashKind,
    out: &mut BTreeMap<Vec<u8>, Option<PackedRef>>,
    optional: bool,
    skip_per_worktree: bool,
    mut invalid: Option<&mut Vec<Vec<u8>>>,
    limit: Option<usize>,
    direct_found: &mut usize,
    saw_refs_replace: Option<&Cell<Option<bool>>>,
    want: impl Fn(&[u8]) -> bool,
) -> Result<(), Error> {
    if optional && anchor.lstat(prefix)?.is_none() {
        return Ok(());
    }
    let hex_len = hash.byte_len() * 2;
    let mut count = 0usize;
    let mut buf = [0u8; 80];
    if let Some(lim) = limit {
        struct Frame {
            parent: Vec<u8>,
            dir_anchor: Anchor,
            entries: Vec<(Vec<u8>, Kind)>,
            index: usize,
        }
        let open_frame =
            |base_anchor: &Anchor, rel: &[u8], parent: Vec<u8>| -> Result<Option<Frame>, Error> {
                let dir_anchor = match base_anchor.sub(rel) {
                    Ok(dir) => dir,
                    Err(crate::Error::Io(error))
                        if error.kind() == std::io::ErrorKind::NotFound && parent != b"refs" =>
                    {
                        return Ok(None);
                    }
                    Err(error) => return Err(error.into()),
                };
                let mut entries = match dir_anchor.read_dir_types(b"") {
                    Ok(entries) => entries,
                    Err(crate::Error::Io(error))
                        if error.kind() == std::io::ErrorKind::NotFound && parent != b"refs" =>
                    {
                        return Ok(None);
                    }
                    Err(error) => return Err(error.into()),
                };
                if parent == b"refs"
                    && let Some(cell) = saw_refs_replace
                {
                    cell.set(Some(entries.iter().any(|(name, _)| name == b"replace")));
                }
                entries.sort_unstable_by(compare_ref_dir_entries);
                Ok(Some(Frame {
                    parent,
                    dir_anchor,
                    entries,
                    index: 0,
                }))
            };
        let mut stack = Vec::new();
        if let Some(frame) = open_frame(anchor, prefix, prefix.to_vec())? {
            stack.push(frame);
        }
        while let Some(frame) = stack.last_mut() {
            if *direct_found >= lim {
                break;
            }
            if frame.index >= frame.entries.len() {
                stack.pop();
                continue;
            }
            let (leaf, kind) =
                std::mem::replace(&mut frame.entries[frame.index], (Vec::new(), Kind::Dir));
            frame.index += 1;
            count += 1;
            if out.len() >= REF_COUNT_LIMIT || count > REF_COUNT_LIMIT {
                return Err(Error::Limit("reference count"));
            }
            if leaf.ends_with(b".lock") {
                continue;
            }
            let name = [frame.parent.as_slice(), b"/", &leaf].concat();
            if leaf.starts_with(b".") {
                if let Some(invalid) = invalid.as_deref_mut() {
                    invalid.push(name);
                }
                continue;
            }
            if skip_per_worktree
                && (is_per_worktree(&name)
                    || matches!(
                        name.as_slice(),
                        b"refs/bisect" | b"refs/worktree" | b"refs/rewritten"
                    ))
            {
                continue;
            }
            match (validate_name(&name), invalid.as_deref_mut()) {
                (Ok(()), _) => {}
                (Err(_), Some(invalid)) => {
                    invalid.push(name);
                    continue;
                }
                (Err(error), None) => return Err(error),
            }
            if kind == Kind::Dir {
                if let Some(child) = open_frame(&frame.dir_anchor, &leaf, name)? {
                    stack.push(child);
                }
            } else {
                let wanted = want(&name);
                if !wanted {
                    continue;
                }
                let known = if matches!(kind, Kind::File { .. }) {
                    if let Ok((mut file, meta)) = frame.dir_anchor.open_read(&leaf)
                        && meta.len as usize >= hex_len
                        && (meta.len as usize) <= buf.len()
                    {
                        let len = meta.len as usize;
                        if std::io::Read::read_exact(&mut file, &mut buf[..len]).is_ok() {
                            let trimmed = buf[..len].trim_ascii_end();
                            if trimmed.len() == hex_len
                                && let Ok(oid) = oid_from_hex(hash, trimmed)
                            {
                                Some(PackedRef { oid, peeled: None })
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if known.is_some() {
                    *direct_found += 1;
                }
                out.insert(name, known);
            }
        }
        return Ok(());
    }
    const MAX_OPEN_DIR_ANCHORS: usize = 32;
    let mut open_anchors = 0usize;
    let mut pending: Vec<(Vec<u8>, Option<Anchor>)> = vec![(prefix.to_vec(), None)];
    while let Some((parent, existing_anchor)) = pending.pop() {
        let dir_anchor = match existing_anchor {
            Some(dir) => {
                open_anchors = open_anchors.saturating_sub(1);
                dir
            }
            None => match anchor.sub(&parent) {
                Ok(dir) => dir,
                Err(crate::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound && parent != b"refs" =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            },
        };
        let entries = match dir_anchor.read_dir_types(b"") {
            Ok(entries) => entries,
            Err(crate::Error::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound && parent != b"refs" =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if parent == b"refs"
            && let Some(cell) = saw_refs_replace
        {
            cell.set(Some(entries.iter().any(|(name, _)| name == b"replace")));
        }
        for (leaf, kind) in entries {
            count += 1;
            if out.len() >= REF_COUNT_LIMIT || count > REF_COUNT_LIMIT {
                return Err(Error::Limit("reference count"));
            }
            if leaf.ends_with(b".lock") {
                continue;
            }
            let name = [parent.as_slice(), b"/", &leaf].concat();
            if leaf.starts_with(b".") {
                if let Some(invalid) = invalid.as_deref_mut() {
                    invalid.push(name);
                }
                continue;
            }
            if skip_per_worktree
                && (is_per_worktree(&name)
                    || matches!(
                        name.as_slice(),
                        b"refs/bisect" | b"refs/worktree" | b"refs/rewritten"
                    ))
            {
                continue;
            }
            match (validate_name(&name), invalid.as_deref_mut()) {
                (Ok(()), _) => {}
                (Err(_), Some(invalid)) => {
                    invalid.push(name);
                    continue;
                }
                (Err(error), None) => return Err(error),
            }
            if kind == Kind::Dir {
                let child = if open_anchors < MAX_OPEN_DIR_ANCHORS {
                    match dir_anchor.sub(&leaf) {
                        Ok(dir) => {
                            open_anchors += 1;
                            Some(dir)
                        }
                        Err(crate::Error::Io(error))
                            if error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    None
                };
                pending.push((name, child));
            } else {
                let known = if matches!(kind, Kind::File { .. }) && want(&name) {
                    if let Ok((mut file, meta)) = dir_anchor.open_read(&leaf)
                        && meta.len as usize >= hex_len
                        && (meta.len as usize) <= buf.len()
                    {
                        let len = meta.len as usize;
                        if std::io::Read::read_exact(&mut file, &mut buf[..len]).is_ok() {
                            let trimmed = buf[..len].trim_ascii_end();
                            if trimmed.len() == hex_len
                                && let Ok(oid) = oid_from_hex(hash, trimmed)
                            {
                                Some(PackedRef { oid, peeled: None })
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                out.insert(name, known);
            }
        }
    }
    Ok(())
}

pub(crate) fn parse_packed(
    bytes: &[u8],
    kind: HashKind,
) -> Result<BTreeMap<Vec<u8>, PackedRef>, Error> {
    Ok(PackedRefs::parse(bytes.to_vec(), kind)?.into_map())
}

/// Keep only the suffix needed for a prefix spanning two reads. A substring
/// hit may be a false positive and still requires the full reference parser.
fn contains_prefix(mut file: impl std::io::Read, base: &[u8], len: usize) -> Result<bool, Error> {
    const BLOCK: usize = 128 * 1024;
    // Every packed name starts with refs/. Search the discriminating
    // suffix, then check the entire prefix including the overlap.
    let needle = base
        .strip_prefix(b"refs/")
        .filter(|n| !n.is_empty())
        .unwrap_or(base);
    let full = bstr::Finder::new(base);
    let finder = bstr::Finder::new(needle);
    let mut buf = vec![0; len.clamp(1, BLOCK) + base.len().min(PACKED_REFS_LIMIT)];
    let mut tail = 0;
    let mut total = 0;
    loop {
        let read = file.read(&mut buf[tail..])?;
        if read == 0 {
            return Ok(false);
        }
        total += read;
        if total > PACKED_REFS_LIMIT {
            return Err(Error::Limit("repository file size"));
        }
        let end = tail + read;
        if finder.find(&buf[..end]).is_some() && full.find(&buf[..end]).is_some() {
            return Ok(true);
        }
        tail = base.len().saturating_sub(1).min(end);
        buf.copy_within(end - tail..end, 0);
    }
}

#[cfg(test)]
mod prefix_tests {
    use super::*;

    #[test]
    fn a_pruned_directory_lists_as_empty() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let anchor = Anchor::open(dir.path(), crate::fsx::Root::GitDir)?;
        // Without `refs` itself this is not a repository.
        assert!(read_present(&anchor, b"refs").is_err());
        std::fs::create_dir_all(dir.path().join("refs/heads/topic"))?;
        assert_eq!(read_present(&anchor, b"refs/heads")?.len(), 1);
        std::fs::remove_dir(dir.path().join("refs/heads/topic"))?;
        assert!(read_present(&anchor, b"refs/heads/topic")?.is_empty());
        Ok(())
    }

    #[test]
    fn packed_refs_keep_peels_and_reject_duplicates() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let oid = "a".repeat(hash.byte_len() * 2);
            let peel = "b".repeat(hash.byte_len() * 2);
            let mut raw = String::new();
            for n in 0..10_000 {
                raw.push_str(&format!("{oid} refs/tags/v{n:05}\r\n^{peel}\r\n"));
            }
            let rows = parse_packed(raw.as_bytes(), hash)?;
            assert_eq!(rows.len(), 10_000);
            let expected = oid_from_hex(hash, peel.as_bytes())?;
            assert!(rows.values().all(|row| row.peeled == Some(expected)));
            raw.push_str(&format!("{oid} refs/tags/v00000\n"));
            assert!(matches!(
                parse_packed(raw.as_bytes(), hash),
                Err(Error::Malformed("duplicate packed reference"))
            ));
        }
        Ok(())
    }

    /// One pass reads a sorted file, and one a file with a late duplicate.
    #[test]
    fn packed_runs_keep_peels_and_reject_cross_run_duplicates() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let oid = "a".repeat(hash.byte_len() * 2);
            let peel = "b".repeat(hash.byte_len() * 2);
            let mut raw = String::new();
            for n in 0..10_000 {
                raw.push_str(&format!("{oid} refs/tags/v{n:05}\r\n^{peel}\r\n"));
            }
            packed::VISITED.set(0);
            let rows = PackedRefs::parse(raw.clone().into_bytes(), hash)?.into_map();
            assert_eq!(packed::VISITED.get(), raw.len());
            assert_eq!(rows.len(), 10_000);
            let expected = oid_from_hex(hash, peel.as_bytes())?;
            assert!(rows.values().all(|row| row.peeled == Some(expected)));
            raw.push_str(&format!("{oid} refs/tags/v00000\n"));
            packed::VISITED.set(0);
            assert!(matches!(
                PackedRefs::parse(raw.clone().into_bytes(), hash),
                Err(Error::Malformed("duplicate packed reference"))
            ));
            assert_eq!(packed::VISITED.get(), raw.len());
        }
        Ok(())
    }

    #[test]
    fn replacement_probe_keeps_cross_block_matches() -> Result<(), Error> {
        let base = b"refs/replace/";
        for blocks in [1, 2, 4] {
            let boundary = blocks * 128 * 1024;
            let mut bytes = vec![b'x'; boundary + base.len()];
            assert!(!contains_prefix(bytes.as_slice(), base, bytes.len())?);
            for split in 0..=base.len() {
                let at = boundary - split;
                bytes[at..at + base.len()].copy_from_slice(base);
                assert!(contains_prefix(bytes.as_slice(), base, bytes.len())?);
                bytes[at..at + base.len()].fill(b'x');
            }
        }
        Ok(())
    }

    /// One name costs the lines it needs, whatever the file holds, while a
    /// listing from the same view stays complete, also after a repack.
    #[test]
    fn a_lookup_view_reads_one_name_and_still_lists_all() -> Result<(), Box<dyn std::error::Error>>
    {
        let work = tempfile::tempdir()?;
        for directory in ["objects", "refs"] {
            std::fs::create_dir_all(work.path().join(".git").join(directory))?;
        }
        std::fs::write(work.path().join(".git/HEAD"), "ref: refs/heads/main\n")?;
        let write = |count: usize, digit: &str| {
            let oid = digit.repeat(40);
            let mut raw = String::from("# pack-refs with: peeled fully-peeled sorted \n");
            for n in 0..count {
                raw.push_str(&format!("{oid} refs/heads/b{n:06}\n"));
            }
            // A new file, as every writer replaces the old one.
            let path = work.path().join(".git/packed-refs");
            std::fs::write(path.with_extension("new"), raw)?;
            std::fs::rename(path.with_extension("new"), path)
        };
        let names = |view: &RefView<'_>| -> Result<usize, Error> {
            let mut count = 0;
            view.names(false, None, |_, _| {
                count += 1;
                Ok(true)
            })?;
            Ok(count)
        };
        let mut work_done = Vec::new();
        for count in [1_000, 4_000, 16_000] {
            write(count, "a")?;
            let repo = Repository::discover(work.path())?;
            packed::VISITED.set(0);
            let page = RefView::open_limited(&repo, None, Some(100))?;
            let (listed, defects) = page.list(false, &mut BTreeMap::new())?;
            assert!(defects.is_empty());
            assert_eq!(listed.len(), 100);
            assert_eq!(listed[99].name.as_ref(), b"refs/heads/b000099");
            assert_eq!(packed::VISITED.get(), 60 * 100);
            let view = repo.lookup_view()?;
            packed::VISITED.set(0);
            assert!(view.value(b"refs/heads/b000500")?.is_some());
            assert!(view.value(b"refs/heads/missing")?.is_none());
            work_done.push(packed::VISITED.get());
            assert_eq!(names(&view)?, count);

            // The view was opened before the repack, so the new file wins.
            let view = repo.lookup_view()?;
            write(count + 1, "b")?;
            let added = format!("refs/heads/b{count:06}");
            assert!(view.value(added.as_bytes())?.is_some());
            assert_eq!(names(&view)?, count + 1);
        }
        assert!(work_done[0] < 200, "{work_done:?}");
        assert!(work_done.iter().all(|&done| done == work_done[0]));
        Ok(())
    }
}
