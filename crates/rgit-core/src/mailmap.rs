//! Byte-oriented identity canonicalization shared by history readers.
use std::{collections::HashMap, ffi::OsString, path::Path};

use crate::{
    BStr, Error, ObjectKind, Repository,
    inspection::store_corrupt,
    log_show::Person,
    store::{self, config_stack},
};

const LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
pub struct Contact<'a> {
    pub name: &'a [u8],
    pub email: &'a [u8],
}

impl<'a> Contact<'a> {
    pub fn parse(line: &'a [u8]) -> Result<Self, Error> {
        let (contact, _) = split_contact(line).ok_or_else(|| store_corrupt("Invalid contact"))?;
        Ok(contact)
    }

    pub fn from_argument(line: &'a [u8]) -> Self {
        split_contact(line).map_or(
            Self {
                name: b"",
                email: line,
            },
            |(contact, _)| contact,
        )
    }

    pub fn display(self, email: bool) -> Vec<u8> {
        if !email {
            return self.name.to_vec();
        }
        let sep = if self.name.is_empty() {
            &b"<"[..]
        } else {
            &b" <"[..]
        };
        [self.name, sep, self.email, b">"].concat()
    }
}

#[derive(Default)]
struct Entry {
    default: Mapping,
    named: HashMap<Vec<u8>, Mapping>,
}

#[derive(Default)]
struct Mapping {
    name: Option<Vec<u8>>,
    email: Option<Vec<u8>>,
}

#[derive(Default)]
pub struct Mailmap {
    by_email: HashMap<Vec<u8>, Entry>,
    skipped_symlink: bool,
}

impl Mailmap {
    pub fn from_config(
        repo: &Repository,
        directory: &Path,
        overrides: &[OsString],
        enabled: Option<bool>,
        toggle: Option<&[u8]>,
    ) -> Result<Self, Error> {
        if enabled == Some(false) && toggle.is_none() {
            return Ok(Self::default());
        }
        let settings = config_stack::load(directory, Some(&repo.inner), None, true, overrides)?;
        Self::from_settings(repo, &settings, enabled, toggle, true)
    }

    /// Reuse the history command's configuration snapshot. A format
    /// without identity fields still reports an unsafe worktree link,
    /// but need not parse mappings or open the object database.
    pub fn from_settings(
        repo: &Repository,
        settings: &[config_stack::Setting],
        enabled: Option<bool>,
        toggle: Option<&[u8]>,
        read_identities: bool,
    ) -> Result<Self, Error> {
        let enabled = match (enabled, toggle) {
            (Some(value), _) => value,
            (None, Some(key)) => settings
                .iter()
                .rev()
                .find_map(|setting| {
                    config_stack::matches_key(&setting.entry, key)
                        .ok()?
                        .then_some(&setting.entry)
                })
                .map_or(Ok(true), store::config::boolean)?,
            _ => true,
        };
        if !enabled {
            return Ok(Self::default());
        }
        if !read_identities {
            return Ok(Self {
                skipped_symlink: repo
                    .inner
                    .worktree_anchor()
                    .map(|root| root.lstat(b".mailmap"))
                    .transpose()?
                    .flatten()
                    .is_some_and(|meta| meta.kind == crate::fsx::Kind::Symlink),
                ..Self::default()
            });
        }
        let get = |key: &[u8]| {
            settings
                .iter()
                .rev()
                .find(|setting| config_stack::matches_key(&setting.entry, key).unwrap_or(false))
                .and_then(|setting| setting.entry.value.as_deref())
        };
        Self::load_with_sources(repo, get(b"mailmap.blob"), get(b"mailmap.file"))
    }

    /// Load a mailmap using an already-resolved configuration object.
    pub(crate) fn from_repo_config(
        repo: &Repository,
        config: &store::config::Config,
    ) -> Result<Self, Error> {
        let blob = config
            .get(b"mailmap", None, b"blob")
            .and_then(|entry| entry.value.as_deref());
        let file = config
            .get(b"mailmap", None, b"file")
            .and_then(|entry| entry.value.as_deref());
        Self::load_with_sources(repo, blob, file)
    }

    fn load_with_sources(
        repo: &Repository,
        blob_config: Option<&[u8]>,
        file_config: Option<&[u8]>,
    ) -> Result<Self, Error> {
        let mut map = Self::default();
        if let Some(root) = repo.inner.worktree_anchor() {
            // The anchored open never follows a link. Diagnose that case
            // without letting it disable the other configured sources.
            match store::read_optional(root, b".mailmap", LIMIT) {
                Ok(Some(data)) => map.read(&data),
                Ok(None) => {}
                Err(_)
                    if root
                        .lstat(b".mailmap")?
                        .is_some_and(|meta| meta.kind == crate::fsx::Kind::Symlink) =>
                {
                    map.skipped_symlink = true
                }
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(blob) = blob_config.or_else(|| repo.is_bare().then_some(&b"HEAD:.mailmap"[..]))
        {
            match repo.resolve(BStr::new(blob)) {
                Ok(id) => {
                    // Verify the selected record and reconstructed object ID.
                    // A mailmap lookup does not need a whole-pack audit.
                    let raw = repo.inner.object_database()?.read_one(id.oid())?;
                    if raw.kind != ObjectKind::Blob.kernel() {
                        return Err(Error::UnexpectedKind {
                            expected: ObjectKind::Blob,
                            actual: raw.kind.into(),
                        });
                    }
                    if raw.data.len() > LIMIT {
                        return Err(store::Error::Limit("mailmap blob").into());
                    }
                    map.read(&raw.data);
                }
                Err(Error::Store(error))
                    if matches!(
                        *error,
                        store::Error::MissingRef(_)
                            | store::Error::Malformed("Path is absent from the tree")
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        if let Some(file) = file_config {
            let file =
                repo.work_dir()
                    .unwrap_or(repo.git_dir())
                    .join(config_stack::interpolate_path(
                        file,
                        config_stack::home().as_deref(),
                    )?);
            if let Some(data) = config_stack::read_file(&file, LIMIT)? {
                map.read(&data);
            }
        }
        Ok(map)
    }

    /// The worktree mailmap was a symlink and could not be opened safely.
    pub fn skipped_symlink(&self) -> bool {
        self.skipped_symlink
    }

    pub fn read(&mut self, data: &[u8]) {
        for line in data.split(|&byte| byte == b'\n') {
            let line = line.trim_ascii();
            if line.starts_with(b"#") {
                continue;
            }
            let Some((canonical, rest)) = split_contact(line) else {
                continue;
            };
            if canonical.email.is_empty() {
                continue;
            }
            let old = split_contact(rest)
                .map(|(old, _)| old)
                .filter(|old| !old.email.is_empty());
            let entry = self
                .by_email
                .entry(old.unwrap_or(canonical).email.to_ascii_lowercase())
                .or_default();
            let mapping = match old {
                Some(contact) if !contact.name.is_empty() => entry
                    .named
                    .entry(contact.name.to_ascii_lowercase())
                    .or_default(),
                _ => &mut entry.default,
            };
            if !canonical.name.is_empty() {
                mapping.name = Some(canonical.name.to_vec());
            }
            if old.is_some() {
                mapping.email = Some(canonical.email.to_vec());
            }
        }
    }

    pub fn resolve<'a>(&'a self, contact: Contact<'a>) -> Contact<'a> {
        let Some(entry) = self.by_email.get(&contact.email.to_ascii_lowercase()) else {
            return contact;
        };
        let mapping = entry
            .named
            .get(&contact.name.to_ascii_lowercase())
            .unwrap_or(&entry.default);
        Contact {
            name: mapping.name.as_deref().unwrap_or(contact.name),
            email: mapping.email.as_deref().unwrap_or(contact.email),
        }
    }

    pub fn map_person<'a>(&'a self, person: &Person<'a>) -> Person<'a> {
        let contact = self.resolve(Contact {
            name: person.name,
            email: person.email,
        });
        Person {
            name: contact.name,
            email: contact.email,
            ..*person
        }
    }
}

fn split_contact(line: &[u8]) -> Option<(Contact<'_>, &[u8])> {
    let open = line.iter().position(|&byte| byte == b'<')?;
    let end = line[open + 1..].iter().position(|&byte| byte == b'>')? + open + 1;
    let email = &line[open + 1..end];
    Some((
        Contact {
            name: line[..open].trim_ascii(),
            email,
        },
        &line[end + 1..],
    ))
}
