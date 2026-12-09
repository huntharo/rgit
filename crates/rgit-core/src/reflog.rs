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
}

impl Repository {
    /// Return newest-first entries and the name used in reflog selectors.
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
        let name = if name == b"@" { b"HEAD" } else { name };
        let candidates = [
            name.to_vec(),
            [b"refs/".as_slice(), name].concat(),
            [b"refs/tags/".as_slice(), name].concat(),
            [b"refs/heads/".as_slice(), name].concat(),
            [b"refs/remotes/".as_slice(), name].concat(),
            [b"refs/remotes/".as_slice(), name, b"/HEAD"].concat(),
        ];
        let git = self.git_anchor();
        let common = self.shared();
        let hash = self.format().hash;
        if let Some(stack) = self.transport_reftable()? {
            let table = stack
                .snapshot()
                .map_err(|error| Error::Other(Box::new(error)))?;
            if let Some(table) = table {
                for candidate in candidates.iter().filter(|name| valid_log_name(name)) {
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
            for candidate in candidates.iter().filter(|name| valid_log_name(name)) {
                let anchor = if candidate.starts_with(b"refs/")
                    && !candidate.starts_with(b"refs/bisect/")
                    && !candidate.starts_with(b"refs/worktree/")
                    && !candidate.starts_with(b"refs/rewritten/")
                {
                    common
                } else {
                    git
                };
                let path = [b"logs/".as_slice(), candidate].concat();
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

fn valid_log_name(name: &[u8]) -> bool {
    name.starts_with(b"refs/") && validate_refname(name).is_ok()
        || matches!(name, b"HEAD" | b"ORIG_HEAD" | b"FETCH_HEAD")
}
