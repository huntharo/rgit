//! Per-stream pseudonyms. Only the order of first occurrence affects numbering.
use std::{collections::BTreeMap, io::Write};

use rgit_kernel::oid::HashKind;

use super::{MAX_OBJECTS, MAX_PATH, MAX_TREE_PATH_BYTES, import, invalid};
use crate::{Error, ObjectId, ObjectKind, plumbing::split_once, write::hash_object};

#[derive(Default)]
pub(super) struct Anonymizer {
    refs: Tokens,
    paths: Tokens,
    names: Tokens,
    emails: Tokens,
    messages: BTreeMap<ObjectId, usize>,
    objects: Tokens,
    blobs: usize,
}

#[derive(Default)]
struct Tokens {
    ids: BTreeMap<Vec<u8>, usize>,
    bytes: usize,
}

impl Tokens {
    fn id(&mut self, value: &[u8]) -> Result<usize, Error> {
        if let Some(&id) = self.ids.get(value) {
            return Ok(id);
        }
        self.bytes += value.len();
        let id = self.ids.len();
        if self.bytes > MAX_TREE_PATH_BYTES || id >= MAX_OBJECTS {
            return Err(invalid("fast-export anonymization token limit"));
        }
        self.ids.insert(value.to_vec(), id);
        Ok(id)
    }

    fn components(&mut self, path: &[u8], label: &str) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        for part in path.split(|&b| b == b'/') {
            if !out.is_empty() {
                out.push(b'/');
            }
            write!(out, "{label}{}", self.id(part)?)?;
            if out.len() > MAX_PATH {
                return Err(invalid("anonymized path too long"));
            }
        }
        Ok(out)
    }
}

impl Anonymizer {
    pub(super) fn reference(&mut self, name: &[u8]) -> Result<Vec<u8>, Error> {
        for prefix in [
            b"refs/heads/".as_slice(),
            b"refs/tags/",
            b"refs/remotes/",
            b"refs/",
        ] {
            if let Some(rest) = name.strip_prefix(prefix) {
                let mut result = prefix.to_vec();
                result.extend(self.refs.components(rest, "ref")?);
                if result.len() > 1024 {
                    return Err(invalid("anonymized ref too long"));
                }
                return Ok(result);
            }
        }
        Err(invalid("invalid ref to anonymize"))
    }

    pub(super) fn path(&mut self, name: &[u8]) -> Result<Vec<u8>, Error> {
        self.paths.components(name, "path")
    }

    pub(super) fn identity(&mut self, value: &[u8]) -> Result<Vec<u8>, Error> {
        import::signature(value)?;
        let (name, rest) = split_once(value, b'<').ok_or_else(|| invalid("missing email"))?;
        let (email, date) = split_once(rest, b'>').ok_or_else(|| invalid("missing date"))?;
        let name = self.names.id(name.trim_ascii_end())?;
        let email = self.emails.id(email)?;
        let mut out = format!("User {name} <user{email}@example.com>").into_bytes();
        out.extend_from_slice(date);
        Ok(out)
    }

    pub(super) fn message(&mut self, hash: HashKind, value: &[u8]) -> Result<Vec<u8>, Error> {
        // Keep digests instead of retaining every message in memory.
        let key = hash_object(hash, ObjectKind::Blob, value)?;
        let next = self.messages.len();
        let id = self.messages.entry(key).or_insert(next);
        Ok(format!("subject {id}\n\nbody\n").into_bytes())
    }

    // Gitlinks and --no-data records need stable, non-null object names
    // of the repository's hash width, even though the objects are omitted.
    pub(super) fn object(&mut self, id: rgit_kernel::oid::Oid) -> Result<String, Error> {
        let n = self.objects.id(id.as_bytes())? + 1;
        Ok(format!("{n:0width$x}", width = id.kind().byte_len() * 2))
    }

    pub(super) fn blob(&mut self) -> Vec<u8> {
        // The exporter already emits each distinct blob once by object ID.
        let id = self.blobs;
        self.blobs += 1;
        format!("anonymous blob {id}").into_bytes()
    }
}
