//! Byte-preserving reflog reads from either repository reference backend.

use rgit_kernel::oid::Oid;
use rgit_kernel::refname::validate_refname;

use crate::{
    BStr, Error, ObjectId, Repository,
    inspection::store_corrupt,
    log_show::Person,
    reftable::{Record, split_log_key},
};

pub struct ReflogEntry {
    pub old: ObjectId,
    pub new: ObjectId,
    pub message: Vec<u8>,
    pub identity: Vec<u8>,
}

pub struct ReflogCommit {
    pub ordinal: usize,
    pub row: ReflogEntry,
    pub entry: crate::log_show::HistoryEntry,
}

pub struct ReflogWalk {
    pub name: Vec<u8>,
    pub short: Vec<u8>,
    pub entries: Vec<ReflogCommit>,
}

impl Repository {
    /// Walk recorded tips, preserving duplicates and the original ordinal
    /// even after filtering. Parent links describe the commit, not the walk.
    pub fn walk_reflog(
        &self,
        name: &BStr,
        start: usize,
        options: &crate::rev_list::RevListOptions,
        abbrev: Option<usize>,
    ) -> Result<ReflogWalk, Error> {
        use crate::log_show::{Commit, HistoryEntry};
        if options.reverse || options.has_ref_selectors() || options.uses_graph_selection() {
            return Err(Error::UnsupportedCapability(
                "graph selection on reflog walks",
            ));
        }
        let (name, mut rows) = self.reflog(name, usize::MAX)?;
        // When HEAD has no history of its own, Git walks the current
        // branch's log but retains HEAD in the displayed selector.
        if rows.is_empty()
            && name == b"HEAD"
            && let Some(target) = self.inner.symbolic_reference(b"HEAD", true)?
            && let Some(branch) = self.inner.read_reflog(&target, usize::MAX)?
        {
            rows = branch;
        }
        let short = self.inner.shorten_reference(&name)?;
        let db = self.inner.object_database()?;
        let mut objects = crate::store::odb::ReadSession::new(&db);
        let mut ids = self.abbreviations(abbrev)?;
        let mut entries = Vec::new();
        let mut skip = options.skip;
        let mut bytes = 0usize;
        for (ordinal, row) in rows.into_iter().enumerate().skip(start) {
            if options.max_count == Some(entries.len()) {
                break;
            }
            if row.new.is_null() {
                continue;
            }
            let (oid, object) = objects.peel(row.new.oid(), None)?;
            if object.kind != crate::store::ObjectKind::Commit {
                continue;
            }
            let parents = Commit::parse(&object.data, self.object_hash())?.parents;
            if !options.selects_parent_count(parents.len()) {
                continue;
            }
            if skip > 0 {
                skip -= 1;
                continue;
            }
            bytes = bytes.saturating_add(object.data.len());
            if bytes > 128 * 1024 * 1024 {
                return Err(crate::store::Error::Limit("reflog walk").into());
            }
            let id = ObjectId::from(oid);
            let entry = HistoryEntry {
                id,
                abbreviation: ids.abbreviate(id)?,
                data: object.data,
                source: name.clone(),
                graph_parents: None,
                skipped_graph_rows: Vec::new(),
                display_parents: parents,
                shallow: false,
                decorations: Vec::new(),
                files: Vec::new(),
                name_status: false,
                diff: Default::default(),
                mark: None,
            };
            entries.push(ReflogCommit {
                ordinal,
                row,
                entry,
            });
        }
        Ok(ReflogWalk {
            name,
            short,
            entries,
        })
    }

    /// Return newest-first entries and the name used in reflog selectors.
    /// Look up only the literal log, with no revision or shorthand expansion.
    pub fn reflog_exists(&self, name: &[u8]) -> Result<bool, Error> {
        if !valid_log_name(name) {
            return Ok(false);
        }
        Ok(self
            .inner
            .read_log_candidates(std::iter::once(name.to_vec()), 0)?
            .is_some())
    }

    pub fn reflog(&self, name: &BStr, limit: usize) -> Result<(Vec<u8>, Vec<ReflogEntry>), Error> {
        let name: &[u8] = name.as_ref();
        if let Some(entries) = self.inner.read_reflog(name, limit)? {
            let name = if name == b"@" { b"HEAD" } else { name };
            return Ok((name.to_vec(), entries));
        }
        self.resolve(BStr::new(name))?;
        Ok((name.to_vec(), Vec::new()))
    }
}

impl crate::store::Repository {
    pub(crate) fn read_reflog(
        &self,
        name: &[u8],
        limit: usize,
    ) -> Result<Option<Vec<ReflogEntry>>, Error> {
        self.read_log_candidates(log_candidates(name), limit)
    }

    fn read_log_candidates(
        &self,
        candidates: impl Iterator<Item = Vec<u8>>,
        limit: usize,
    ) -> Result<Option<Vec<ReflogEntry>>, Error> {
        let git = self.git_anchor();
        let common = self.shared();
        let hash = self.format().hash;
        if let Some(stack) = self.transport_reftable()? {
            let table = stack
                .snapshot()
                .map_err(|error| Error::Other(Box::new(error)))?;
            if let Some(table) = table {
                for candidate in candidates {
                    let mut records = Vec::new();
                    let mut found = false;
                    let start = table
                        .logs
                        .partition_point(|row| row.key.as_slice() < candidate.as_slice());
                    for row in table.logs[start..].iter().take_while(|row| {
                        row.key
                            .strip_prefix(candidate.as_slice())
                            .is_some_and(|suffix| suffix.first() == Some(&0))
                    }) {
                        let (_, _) = split_log_key(&row.key)
                            .map_err(|error| Error::Other(Box::new(error)))?;
                        match &row.record {
                            Record::Log(Some(log)) => {
                                found = true;
                                if records.len() < limit {
                                    records.push(ReflogEntry {
                                        identity: [
                                            log.name.as_slice(),
                                            b" <",
                                            &log.email,
                                            format!("> {} {:+05}", log.seconds, log.offset_hhmm)
                                                .as_bytes(),
                                        ]
                                        .concat(),
                                        old: Oid::from_bytes(hash, &log.old)?.into(),
                                        new: Oid::from_bytes(hash, &log.new)?.into(),
                                        message: log
                                            .message
                                            .strip_suffix(b"\n")
                                            .unwrap_or(&log.message)
                                            .to_vec(),
                                    });
                                }
                            }
                            Record::Log(None) => {}
                            Record::Ref { .. } | Record::Object(_) | Record::Index(_) => {
                                return Err(store_corrupt("Invalid reftable reflog record"));
                            }
                        }
                    }
                    if found {
                        return Ok(Some(records));
                    }
                }
            }
        } else {
            for candidate in candidates {
                let anchor = if shared_log(&candidate) { common } else { git };
                let path = [b"logs/".as_slice(), &candidate].concat();
                if let Some(data) = crate::store::read_optional(anchor, &path, 128 * 1024 * 1024)? {
                    let mut records = Vec::new();
                    let data = data.strip_suffix(b"\n").unwrap_or(&data);
                    for line in data
                        .rsplit(|&b| b == b'\n')
                        .filter(|_| !data.is_empty())
                        .take(limit)
                    {
                        let mut fields = line.splitn(3, |&b| b == b' ');
                        let invalid = || store_corrupt("Invalid files reflog record");
                        let old = ObjectId::from_hex(fields.next().ok_or_else(invalid)?)?;
                        let new = ObjectId::from_hex(fields.next().ok_or_else(invalid)?)?;
                        if old.kind() != hash || new.kind() != hash {
                            return Err(invalid());
                        }
                        let fields = fields.next().ok_or_else(invalid)?;
                        let (identity, message) = fields
                            .iter()
                            .position(|&b| b == b'\t')
                            .map_or((fields, &b""[..]), |i| (&fields[..i], &fields[i + 1..]));
                        Person::parse(identity)?;
                        records.push(ReflogEntry {
                            old,
                            new,
                            message: message.to_vec(),
                            identity: identity.to_vec(),
                        });
                    }
                    return Ok(Some(records));
                }
            }
        }
        Ok(None)
    }
}

pub(crate) fn checkout_message(message: &[u8]) -> Option<(&[u8], &[u8])> {
    let message = message.strip_prefix(b"checkout: moving from ")?;
    let end = message.windows(4).position(|part| part == b" to ")?;
    (end != 0).then(|| (&message[..end], &message[end + 4..]))
}

pub(crate) fn log_candidates(name: &[u8]) -> impl Iterator<Item = Vec<u8>> {
    let name = if name == b"@" { b"HEAD" } else { name };
    [
        name.to_vec(),
        [b"refs/".as_slice(), name].concat(),
        [b"refs/tags/".as_slice(), name].concat(),
        [b"refs/heads/".as_slice(), name].concat(),
        [b"refs/remotes/".as_slice(), name].concat(),
        [b"refs/remotes/".as_slice(), name, b"/HEAD"].concat(),
    ]
    .into_iter()
    .filter(|name| valid_log_name(name))
}

pub(crate) fn shared_log(name: &[u8]) -> bool {
    name.starts_with(b"refs/")
        && !name.starts_with(b"refs/bisect/")
        && !name.starts_with(b"refs/worktree/")
        && !name.starts_with(b"refs/rewritten/")
}

pub(crate) fn valid_log_name(name: &[u8]) -> bool {
    name.starts_with(b"refs/") && validate_refname(name).is_ok()
        || matches!(name, b"HEAD" | b"ORIG_HEAD" | b"FETCH_HEAD")
}
