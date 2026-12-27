//! Read-only comparison of explicitly selected native filesystem paths.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use crate::{
    DiffChange, DiffReport, DiffRequest, Error, IndexEntry, ObjectId, ObjectKind, Rename,
    Repository,
    diff::{DiffPair, Version, rename_stat_path, report_pair},
    diff_plumbing::{DiffEndpoint, RawDiff},
    fsx::{Anchor, Hardening, Kind, Root},
    log_show::{Abbreviations, HistoryDiff},
    store::HashKind,
    write::hash_object,
};

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Compare standalone paths with the default object format.
pub fn diff_no_index(
    directory: &Path,
    left: &Path,
    right: &Path,
    request: &DiffRequest<'_>,
) -> Result<DiffReport, Error> {
    diff_no_index_with_hash(directory, left, right, request, HashKind::Sha1)
}

/// Use the discovered repository's hash for blob IDs and rename candidates.
pub fn diff_no_index_with_hash(
    directory: &Path,
    left: &Path,
    right: &Path,
    request: &DiffRequest<'_>,
    hash: HashKind,
) -> Result<DiffReport, Error> {
    compare(directory, left, right, request, hash, None)
}

impl Repository {
    /// Compare filesystem paths using this repository's hash and unique
    /// prefixes, including for blobs that haven't been written to the ODB.
    pub fn diff_no_index(
        &self,
        directory: &Path,
        left: &Path,
        right: &Path,
        request: &DiffRequest<'_>,
    ) -> Result<DiffReport, Error> {
        let ids = request
            .content
            .abbreviation
            .map(|n| self.abbreviations((!request.content.auto_abbrev).then_some(n)))
            .transpose()?;
        compare(directory, left, right, request, self.object_hash(), ids)
    }
}

fn compare(
    directory: &Path,
    left: &Path,
    right: &Path,
    request: &DiffRequest<'_>,
    hash: HashKind,
    mut abbreviations: Option<Abbreviations>,
) -> Result<DiffReport, Error> {
    if crate::fsx::HARDENING != Hardening::Anchored {
        return Err(Error::UnsupportedCapability("anchored standalone diff"));
    }
    let (mut left, mut right) = (
        Endpoint::open(directory, left)?,
        Endpoint::open(directory, right)?,
    );
    match (left.kind, right.kind) {
        (Some(Kind::Dir), Some(kind)) if kind != Kind::Dir => left = left.child(&right)?,
        (Some(kind), Some(Kind::Dir)) if kind != Kind::Dir => right = right.child(&left)?,
        _ => {}
    }
    let old = left.files()?;
    let new = right.files()?;

    let removed = old
        .keys()
        .filter(|path| !new.contains_key(*path))
        .collect::<Vec<_>>();
    let added = new
        .keys()
        .filter(|path| !old.contains_key(*path))
        .collect::<Vec<_>>();
    let detect = request.renames.is_some() && !removed.is_empty() && !added.is_empty();
    let renames = if let Some(threshold) = request.renames.filter(|_| detect) {
        find_renames(
            (&left, &old, &removed),
            (&right, &new, &added),
            threshold,
            hash,
        )?
    } else {
        BTreeMap::new()
    };
    let sources: BTreeSet<_> = renames.values().map(|rename| &rename.from).collect();
    let paths: BTreeSet<_> = old
        .keys()
        .chain(new.keys())
        .filter(|path| !sources.contains(path))
        .collect();
    let mut report = DiffReport::default();
    let mut selected = false;
    let mut search = crate::history_filter::ChangeFilter::new(request.pickaxe, false)?;
    let mut found = false;
    for path in paths {
        let rename = renames.get(path);
        let (a, b) = (
            old.get(rename.map_or(path, |rename| &rename.from)),
            new.get(path),
        );
        let (before, after) = (left.version(a, hash)?, right.version(b, hash)?);
        let status = match (&before, &after) {
            (Some(_), Some(_)) if rename.is_some() => b'R',
            (Some(a), Some(b)) if a.mode == b.mode && a.data == b.data => continue,
            (Some(a), Some(b)) if a.mode & 0o170000 != b.mode & 0o170000 => b'T',
            (Some(_), Some(_)) => b'M',
            (Some(_), None) => b'D',
            (None, Some(_)) => b'A',
            (None, None) => continue,
        };
        if let Some(id) = request.pickaxe.object
            && !before.iter().chain(&after).any(|v| v.id == id)
        {
            continue;
        }
        if let Some(search) = &mut search
            && !(request.pickaxe.all && found)
        {
            let matched = search.matches_bytes(
                before.as_ref().map_or(&[], |v| &v.data),
                after.as_ref().map_or(&[], |v| &v.data),
                &request.content,
            )?;
            found |= matched;
            if !matched && !request.pickaxe.all {
                continue;
            }
        }
        let matches = request.filter.matches(status);
        if !matches && !request.filter.all_or_none() {
            continue;
        }
        let from = a
            .map(|leaf| left.label(leaf))
            .unwrap_or_else(|| b"/dev/null".to_vec());
        let to = b
            .map(|leaf| right.label(leaf))
            .unwrap_or_else(|| b"/dev/null".to_vec());
        let display_rename = rename.map(|rename| Rename {
            from: from.clone(),
            score: rename.score,
        });
        let pair = DiffPair {
            from: if before.is_none() { &to } else { &from },
            to: if after.is_none() { &from } else { &to },
            old: before.as_ref(),
            new: after.as_ref(),
            rename: display_rename.as_ref(),
            copy: false,
            dissimilarity: None,
            unhashed: false,
        };
        let display = rename_stat_path(&from, &to);
        let stat = report_pair(
            &mut report,
            &pair,
            display,
            status,
            request,
            None,
            abbreviations.as_mut(),
        )?;
        selected |= matches;
        let (status_path, other_path) = match status {
            b'R' | b'A' => (&to, &from),
            _ => (&from, &to),
        };
        report.entries.push(DiffChange {
            path: to.clone(),
            code: status,
            rename: display_rename.clone(),
            dissimilarity: None,
        });
        if request.raw || request.style == HistoryDiff::Stat {
            let endpoint = |version: &Version| DiffEndpoint {
                id: if detect && matches!(status, b'A' | b'D' | b'R') {
                    version.id
                } else {
                    ObjectId::null(version.id.kind())
                },
                mode: version.mode,
            };
            report.raw.push(RawDiff {
                path: status_path.clone(),
                from: (from != to).then(|| other_path.clone()),
                old: before.as_ref().map(endpoint),
                new: after.as_ref().map(endpoint),
                status,
                similarity: rename.map(|rename| rename.score),
                stat,
            });
        }
    }
    if (request.filter.all_or_none() && !selected) || (search.is_some() && !found) {
        return Ok(DiffReport::default());
    }
    Ok(report)
}

type Candidates<'a> = (&'a Endpoint, &'a BTreeMap<Vec<u8>, Leaf>, &'a [&'a Vec<u8>]);

fn find_renames(
    (left, old, removed): Candidates<'_>,
    (right, new, added): Candidates<'_>,
    threshold: u8,
    hash: HashKind,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    let candidates = |endpoint: &Endpoint, files: &BTreeMap<Vec<u8>, Leaf>, paths: &[&Vec<u8>]| {
        paths
            .iter()
            .map(|&path| {
                let version = endpoint
                    .version(files.get(path), hash)?
                    .ok_or_else(|| missing(&endpoint.path))?;
                Ok(IndexEntry {
                    path: path.to_vec(),
                    mode: version.mode,
                    id: version.id,
                    stage: 0,
                    assume_unchanged: false,
                    skip_worktree: false,
                    intent_to_add: false,
                })
            })
            .collect::<Result<Vec<_>, Error>>()
    };
    let removed = candidates(left, old, removed)?;
    let added = candidates(right, new, added)?;
    crate::rename::detect(
        &removed.iter().collect::<Vec<_>>(),
        &added.iter().collect::<Vec<_>>(),
        threshold,
        |entry| {
            let (endpoint, leaf) = if let Some(leaf) = old.get(&entry.path) {
                (left, leaf)
            } else {
                (
                    right,
                    new.get(&entry.path).ok_or_else(|| missing(&right.path))?,
                )
            };
            endpoint
                .version(Some(leaf), hash)?
                .filter(|version| version.id == entry.id)
                .map(|version| version.data)
                .ok_or(Error::UnsupportedCapability(
                    "standalone diff path changed during rename detection",
                ))
        },
    )
}

struct Endpoint {
    anchor: Anchor,
    kind: Option<Kind>,
    path: PathBuf,
    leaf: Vec<u8>,
}

impl Endpoint {
    fn open(directory: &Path, path: &Path) -> Result<Self, Error> {
        let absolute = directory.join(path);
        if path == Path::new("/dev/null") {
            return Ok(Self {
                anchor: Anchor::open(directory, Root::ExplicitDiff)?,
                kind: None,
                path: path.to_owned(),
                leaf: Vec::new(),
            });
        }
        if let Some(name) = absolute.file_name() {
            let parent = absolute.parent().ok_or_else(|| missing(path))?;
            let anchor = Anchor::open(parent, Root::ExplicitDiff)?;
            let leaf = name.as_encoded_bytes().to_vec();
            let kind = anchor.lstat(&leaf)?.ok_or_else(|| missing(path))?.kind;
            return Ok(Self {
                anchor,
                kind: Some(kind),
                path: path.to_owned(),
                leaf,
            });
        }
        Ok(Self {
            anchor: Anchor::open(&absolute, Root::ExplicitDiff)?,
            kind: Some(Kind::Dir),
            path: path.to_owned(),
            leaf: Vec::new(),
        })
    }

    fn child(self, file: &Self) -> Result<Self, Error> {
        let leaf = file.leaf.clone();
        let path = self
            .path
            .join(file.path.file_name().ok_or_else(|| missing(&file.path))?);
        let anchor = if self.leaf.is_empty() {
            self.anchor
        } else {
            self.anchor.sub(&self.leaf)?
        };
        let kind = anchor.lstat(&leaf)?.ok_or_else(|| missing(&path))?.kind;
        Ok(Self {
            anchor,
            kind: Some(kind),
            path,
            leaf,
        })
    }

    fn files(&mut self) -> Result<BTreeMap<Vec<u8>, Leaf>, Error> {
        let mut files = BTreeMap::new();
        match self.kind {
            None => {}
            Some(Kind::Dir) => {
                if !self.leaf.is_empty() {
                    self.anchor = self.anchor.sub(&self.leaf)?;
                }
                let mut directories = vec![Vec::new()];
                while let Some(dir) = directories.pop() {
                    for (name, kind) in self.anchor.read_dir(&dir)? {
                        let relative = join(&dir, &name);
                        if kind == Kind::Dir {
                            directories.push(relative);
                        } else {
                            files.insert(relative.clone(), Leaf { relative, kind });
                        }
                    }
                }
            }
            Some(kind) => {
                files.insert(
                    Vec::new(),
                    Leaf {
                        relative: self.leaf.clone(),
                        kind,
                    },
                );
            }
        }
        Ok(files)
    }

    fn label(&self, leaf: &Leaf) -> Vec<u8> {
        let mut path = self.path.as_os_str().as_encoded_bytes().to_vec();
        #[cfg(windows)]
        for byte in &mut path {
            if *byte == b'\\' {
                *byte = b'/';
            }
        }
        if self.kind == Some(Kind::Dir) {
            if !path.ends_with(b"/") {
                path.push(b'/');
            }
            path.extend_from_slice(&leaf.relative);
        }
        path
    }

    fn version(&self, leaf: Option<&Leaf>, hash: HashKind) -> Result<Option<Version>, Error> {
        let Some(Leaf { relative, kind }) = leaf else {
            return Ok(None);
        };
        let (mode, data) = match kind {
            Kind::File { .. } => {
                let (mut file, observed) = self.anchor.open_read(relative)?;
                let Kind::File { executable } = observed.kind else {
                    return Err(Error::UnsupportedCapability(
                        "standalone diff requires regular files or symlinks",
                    ));
                };
                let mut data = Vec::new();
                if !crate::fsx::read_regular_into_bounded(
                    &mut file,
                    observed.len,
                    MAX_FILE_BYTES,
                    &mut data,
                )? {
                    return Err(Error::UnsupportedCapability(
                        "standalone diff file exceeds 64 MiB",
                    ));
                }
                (if executable { 0o100755 } else { 0o100644 }, data)
            }
            Kind::Symlink => (0o120000, self.anchor.read_link(relative)?),
            Kind::Dir | Kind::Other => {
                return Err(Error::UnsupportedCapability(
                    "standalone diff requires regular files or symlinks",
                ));
            }
        };
        Ok(Some(Version {
            mode,
            id: hash_object(hash, ObjectKind::Blob, &data)?,
            data,
        }))
    }
}

struct Leaf {
    relative: Vec<u8>,
    kind: Kind,
}

fn missing(path: &Path) -> Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("could not access '{}'", path.display()),
    )
    .into()
}

fn join(parent: &[u8], name: &[u8]) -> Vec<u8> {
    if parent.is_empty() {
        name.to_vec()
    } else {
        [parent, b"/", name].concat()
    }
}
