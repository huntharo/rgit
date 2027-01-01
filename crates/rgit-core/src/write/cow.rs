//! Verified copy-on-write checkout materialization (decision 0011).
//!
//! A donor is the same path in another worktree of this repository, or of
//! the local repository named by `remote.origin.url`, on the destination
//! volume. A donor file is tried only when the donor index records the same
//! blob and mode and the caller owns a plain regular file of the right size.
//! Donor conversion settings cannot establish what bytes are on disk.
//! The clone itself is the proof: the private clone is read back and compared
//! byte for byte with the bytes ordinary materialization would write. Once
//! that comparison passes, the clone is an independent copy that no later
//! donor edit can change. Anything unproven falls back to an ordinary write,
//! and publication stays with the caller's lock-then-rename lifecycle.

#[cfg(unix)]
use std::cell::OnceCell;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::collections::BTreeMap;
use std::{cell::RefCell, collections::BTreeSet, fs::File, io::Read};

use rgit_kernel::oid::HashKind;

use crate::{
    Error,
    fsx::{Anchor, FileId, Kind, Meta},
    store::{config::Config, index::IndexView},
};

use super::{
    LockFile,
    branch::{LocalRepository, WorkflowError, read},
    switch::Leaf,
    worktree::donors as roots,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod sample;

/// Non-authoritative record of files known to share extents (see
/// [`ledger`]). It lives in the common Git directory.
pub(super) const LEDGER: &[u8] = b"rgit-cow-ledger";
const DONOR_LIMIT: usize = 4;
const INDEX_BUDGET: usize = 256 * 1024 * 1024;

/// Whether this platform has a reflink primitive rgit can call safely.
pub(super) const PLATFORM: bool = cfg!(any(
    target_os = "macos",
    all(
        target_os = "linux",
        not(any(target_arch = "sparc", target_arch = "sparc64"))
    )
));

/// `rgit.cowCheckout`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CowMode {
    /// Clone verified donors when the volume supports it; otherwise write.
    Auto,
    /// Like `Auto`, but refuse before the first write when the destination
    /// volume cannot clone.
    Always,
    /// Never look for donors.
    Never,
}

fn mode(config: &Config) -> Result<CowMode, Error> {
    let entry = config.get(b"rgit", None, b"cowcheckout");
    if entry.is_none()
        && let Some(alias) = config.get(b"checkout", None, b"reflink")
    {
        return match alias
            .value
            .as_deref()
            .unwrap_or(b"true")
            .to_ascii_lowercase()
            .as_slice()
        {
            b"true" | b"auto" => Ok(CowMode::Auto),
            b"false" => Ok(CowMode::Never),
            _ => {
                Err(WorkflowError::Malformed("checkout.reflink value (true, false or auto)").into())
            }
        };
    }
    let Some(entry) = entry else {
        return Ok(CowMode::Auto);
    };
    match entry
        .value
        .as_deref()
        .unwrap_or(b"true")
        .to_ascii_lowercase()
        .as_slice()
    {
        b"auto" | b"true" | b"yes" | b"on" | b"1" => Ok(CowMode::Auto),
        b"always" => Ok(CowMode::Always),
        b"never" | b"false" | b"no" | b"off" | b"0" => Ok(CowMode::Never),
        _ => Err(WorkflowError::Malformed("rgit.cowCheckout value (auto, always or never)").into()),
    }
}

struct Donor {
    wt: Anchor,
    index: IndexView,
}

/// Consume each registration at most once, including failed reads. Keep the
/// decoded views for later paths, even across private clone batches.
struct Search {
    roots: Box<dyn Iterator<Item = roots::RootPair>>,
    admitted: BTreeSet<u128>,
    remaining: usize,
    volume: u64,
    exclude: Option<FileId>,
    donors: Vec<Donor>,
}

impl Search {
    fn donor(&mut self, position: usize, hash: HashKind) -> Option<&Donor> {
        self.donor_if(position, hash, || true)
    }

    fn donor_if(
        &mut self,
        position: usize,
        hash: HashKind,
        ready: impl Fn() -> bool,
    ) -> Option<&Donor> {
        if position == self.donors.len() {
            while self.admitted.len() < DONOR_LIMIT {
                let (wt, git) = self.roots.next()?;
                let Ok(id) = wt.id() else { continue };
                #[cfg(all(feature = "failpoints", debug_assertions))]
                let id = if std::env::var_os("RGIT_TEST_COW_OTHER_VOLUME")
                    .is_some_and(|prefix| wt.display_path().starts_with(prefix))
                {
                    FileId {
                        volume: self.volume ^ 1,
                        ..id
                    }
                } else {
                    id
                };
                if id.volume != self.volume
                    || Some(id) == self.exclude
                    || !self.admitted.insert(id.index)
                {
                    continue;
                }
                // An eligible root is enough to justify a volume probe.
                // Avoid opening and decoding its index on a negative result.
                if !ready() {
                    return None;
                }
                if let Some(index) = self.index(&git, hash) {
                    #[cfg(all(feature = "failpoints", debug_assertions))]
                    crate::fsx::observe_io("cow-decoded", index.heap_bytes());
                    self.remaining -= index.heap_bytes();
                    self.donors.push(Donor { wt, index });
                    break;
                }
            }
        } else if !ready() {
            return None;
        }
        self.donors.get(position)
    }

    fn index(&self, git: &Anchor, hash: HashKind) -> Option<IndexView> {
        let (mut file, meta) = git.open_read(b"index").ok()?;
        let len = usize::try_from(meta.len)
            .ok()
            .filter(|&n| n <= self.remaining)?;
        #[cfg(all(feature = "failpoints", debug_assertions))]
        crate::fsx::observe_io("cow-index", len);
        let mut data = vec![0; len];
        file.read_exact(&mut data).ok()?;
        if file.read(&mut [0]).ok()? != 0 {
            return None;
        }
        IndexView::donor(data, hash, self.remaining).ok()?
    }
}

fn automatic(repo: &LocalRepository) -> impl Iterator<Item = roots::RootPair> + use<> {
    let store = repo.store.clone();
    let hash = repo.hash();
    let common = repo.common.clone();
    // Even discovering the origin can involve opening a second repository.
    // Leave it and both registries untouched on a local primary hit.
    roots::main(repo).into_iter().chain(
        std::iter::once_with(move || {
            let origin = crate::transport::local_clone::origin_repository(&store)
                .filter(|other| other.hash() == hash);
            origin
                .as_ref()
                .and_then(roots::main)
                .into_iter()
                .chain(roots::alternates(common))
                .chain(
                    origin
                        .into_iter()
                        .flat_map(|owner| roots::alternates(owner.common)),
                )
        })
        .flatten(),
    )
}

/// An open donor file whose metadata passed the cheap checks. Its bytes are
/// proven only by reading back the clone made from it.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(super) struct DonorFile {
    file: File,
    pub(super) meta: Meta,
}

/// The verified-donor session of one checkout operation.
pub(super) struct Donors {
    #[cfg(unix)]
    clone_supported: OnceCell<bool>,
    search: RefCell<Search>,
    hash: HashKind,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    uid: u32,
    #[cfg(target_os = "macos")]
    permissions: OnceCell<u32>,
    common: Anchor,
    /// Each donor with the leaf cloned from it.
    records: RefCell<Vec<(Meta, Meta)>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ledger: OnceCell<BTreeMap<(u64, u128), ledger::Record>>,
}

impl Donors {
    // Platforms without the donor sampling module cannot clone checkout files.
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(crate) fn has_donor(&self) -> bool {
        false
    }

    /// Find donors for writes below `dest`, excluding a live destination.
    /// Refuse invalid settings and unsupported `always` volumes before
    /// the caller's first write.
    pub(super) fn discover(
        repo: &LocalRepository,
        dest: &Anchor,
        live: bool,
    ) -> Result<Option<Self>, Error> {
        Self::discover_from(repo, dest, live, None, None)
    }

    pub(super) fn discover_from(
        repo: &LocalRepository,
        dest: &Anchor,
        live: bool,
        source: Option<&[u8]>,
        reflink: Option<bool>,
    ) -> Result<Option<Self>, Error> {
        let config = crate::filter::checkout_config(&repo.store)?;
        let mode = match reflink {
            None => mode(&config)?,
            Some(true) => CowMode::Auto,
            Some(false) => CowMode::Never,
        };
        if mode == CowMode::Never {
            return Ok(None);
        }
        if !PLATFORM {
            return if mode == CowMode::Always {
                Err(Error::UnsupportedCapability(
                    "copy-on-write checkout on this platform",
                ))
            } else {
                Ok(None)
            };
        }
        if mode == CowMode::Always && !probe::clones(dest)? {
            return Err(Error::UnsupportedCapability(
                "copy-on-write checkout on this volume (rgit.cowCheckout=always)",
            ));
        }
        let dest_id = dest.id()?;
        let pin = if let Some(source) = source {
            Some(source.to_vec())
        } else if let Some(entry) = config.get(b"checkout", None, b"reflinksource") {
            let Some(raw) = &entry.value else {
                return Ok(None);
            };
            let Ok(marker) = roots::marker(repo, super::worktree::native_name(raw)?) else {
                return Ok(None);
            };
            Some(marker)
        } else if live {
            let Ok(marker) = read(&repo.git, roots::MARKER, 65536) else {
                return Ok(None);
            };
            marker
                .map(|bytes| bytes.trim_ascii_end().to_vec())
                .filter(|value| !value.is_empty())
        } else {
            None
        };
        let roots: Box<dyn Iterator<Item = roots::RootPair>> = match pin {
            Some(marker) => Box::new(roots::pinned(repo, &marker).into_iter()),
            None => Box::new(automatic(repo)),
        };
        let budget = INDEX_BUDGET;
        #[cfg(all(feature = "failpoints", debug_assertions))]
        let budget = std::env::var("RGIT_TEST_COW_INDEX_BUDGET")
            .ok()
            .and_then(|s| s.parse().ok())
            .map_or(budget, |limit| budget.min(limit));
        let search = Search {
            roots,
            admitted: BTreeSet::new(),
            remaining: budget,
            volume: dest_id.volume,
            exclude: live.then_some(dest_id),
            donors: Vec::new(),
        };
        Ok(Some(Self {
            #[cfg(unix)]
            clone_supported: if mode == CowMode::Always {
                OnceCell::from(true)
            } else {
                OnceCell::new()
            },
            search: RefCell::new(search),
            hash: repo.hash(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            uid: crate::fsx::current_owner()?,
            #[cfg(target_os = "macos")]
            permissions: OnceCell::new(),
            common: repo.common.clone(),
            records: RefCell::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ledger: OnceCell::new(),
        }))
    }

    /// A donor on the same volume says nothing about reflink support.
    /// Probe once before choosing a serial writer. In auto mode a failed
    /// probe (including a read-only root) only rules out this optimization.
    #[cfg(unix)]
    pub(super) fn usable_for_checkout(&self, wt: &Anchor) -> bool {
        self.search
            .borrow_mut()
            .donor_if(0, self.hash, || {
                *self.clone_supported.get_or_init(|| {
                    let usable = probe::clones(wt).unwrap_or(false);
                    #[cfg(all(feature = "failpoints", debug_assertions))]
                    crate::fsx::observe_io("checkout-reflink", usize::from(usable));
                    usable
                })
            })
            .is_some()
    }

    /// Retry only after the previous private clone has been discarded.
    /// The caller records the winning donor after publication.
    pub(super) fn materialize(
        &self,
        parent: &Anchor,
        name: &[u8],
        path: &[u8],
        leaf: Leaf,
        data: &[u8],
        sync: bool,
    ) -> Result<Option<DonorFile>, Error> {
        if !matches!(leaf.mode, 0o100644 | 0o100755) || data.is_empty() {
            return Ok(None);
        }
        #[cfg(all(feature = "failpoints", debug_assertions))]
        crate::fsx::observe_io("cow-materialize", 1);
        self.find(path, leaf, data.len() as u64, |_, candidate| {
            Ok(self
                .try_clone(parent, name, data, leaf.mode, &candidate, sync)?
                .then_some(candidate))
        })
    }

    /// Share checkout's lazy, pinned and budgeted search with maintenance.
    /// A miss (including a failed proof) continues to the next donor.
    pub(super) fn find<T>(
        &self,
        path: &[u8],
        leaf: Leaf,
        len: u64,
        mut visit: impl FnMut(&Anchor, DonorFile) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        let mut search = self.search.borrow_mut();
        let volume = search.volume;
        let mut position = 0;
        while let Some(donor) = search.donor(position, self.hash) {
            position += 1;
            let Some(entry) = donor.index.stage_zero(path) else {
                continue;
            };
            if entry.assume_valid
                || entry.skip_worktree
                || entry.intent_to_add
                || entry.mode != leaf.mode
                || entry.id.oid() != leaf.oid
            {
                continue;
            }
            let Ok((file, meta)) = donor.wt.open_read(path) else {
                continue;
            };
            if meta.kind
                != (Kind::File {
                    executable: leaf.mode == 0o100755,
                })
                || meta.len != len
                || meta.id.volume != volume
            {
                continue;
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let Ok(details) = crate::fsx::cow_details(&file) else {
                    continue;
                };
                if details.uid != self.uid || details.flags != 0 {
                    continue;
                }
            }
            let candidate = DonorFile { file, meta };
            if let Some(result) = visit(&donor.wt, candidate)? {
                return Ok(Some(result));
            }
        }
        Ok(None)
    }

    /// Create the private entry `name` below `parent` as a clone of `donor`
    /// holding exactly `data` with checkout permissions for `mode`. `false`
    /// means nothing was created and the caller writes the bytes instead.
    /// Only an unpublished fresh clone may omit the sync after verification.
    fn try_clone(
        &self,
        parent: &Anchor,
        name: &[u8],
        data: &[u8],
        mode: u32,
        donor: &DonorFile,
        sync: bool,
    ) -> Result<bool, Error> {
        // Test hook: an injected error simulates a volume without reflinks.
        if super::failpoint("cow.before-clone").is_err() {
            return Ok(false);
        }
        #[cfg(target_os = "macos")]
        {
            let permissions = match self.permissions.get() {
                Some(bits) => *bits,
                None => {
                    let bits = probe::permissions(parent)?;
                    let _ = self.permissions.set(bits);
                    bits
                }
            };
            if !parent.try_clone_new_file(&donor.file, name)? {
                return Ok(false);
            }
            let result = (|| {
                let (file, _) = parent.open_read(name)?;
                crate::fsx::purge_extended_attributes(&file)?;
                let bits = if mode == 0o100755 {
                    permissions
                } else {
                    permissions & 0o666
                };
                crate::fsx::set_checkout_metadata(&file, bits)?;
                let verified = same_bytes(&file, data)?;
                if verified && sync {
                    crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Worktree)?;
                }
                Ok::<_, Error>(verified)
            })();
            if matches!(result, Ok(true)) {
                return Ok(true);
            }
            parent.unlink(name)?;
            Ok(false)
        }
        #[cfg(all(
            target_os = "linux",
            not(any(target_arch = "sparc", target_arch = "sparc64"))
        ))]
        {
            let bits = if mode == 0o100755 { 0o777 } else { 0o666 };
            let file = parent.create_new(name, bits)?;
            let result = (|| {
                if !crate::fsx::try_clone_file_data(&donor.file, &file)? {
                    return Ok(false);
                }
                let (reader, _) = parent.open_read(name)?;
                let verified = same_bytes(&reader, data)?;
                if verified && sync {
                    crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Worktree)?;
                }
                Ok::<_, Error>(verified)
            })();
            if matches!(result, Ok(true)) {
                return Ok(true);
            }
            drop(file);
            parent.unlink(name)?;
            Ok(false)
        }
        #[cfg(not(any(
            target_os = "macos",
            all(
                target_os = "linux",
                not(any(target_arch = "sparc", target_arch = "sparc64"))
            )
        )))]
        {
            let _ = (parent, name, data, mode, donor, sync);
            Ok(false)
        }
    }

    /// Remember that the published `parent/leaf` shares extents with `donor`.
    pub(super) fn record(&self, parent: &Anchor, leaf: &[u8], donor: &DonorFile) {
        if let Ok(Some(meta)) = parent.lstat(leaf) {
            self.records.borrow_mut().push((donor.meta, meta));
        }
    }

    /// Merge this operation's clone records into the ledger. The ledger is
    /// an optimization for `worktree reshare`, so a busy or failing update is
    /// skipped rather than failing a completed checkout.
    pub(super) fn flush(&self) {
        let records = std::mem::take(&mut *self.records.borrow_mut());
        if !records.is_empty() {
            let _ = ledger::merge(&self.common, &records);
        }
    }
}

#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
fn same_bytes(file: &File, expected: &[u8]) -> Result<bool, Error> {
    // Hydrated payloads can be large. Bound scratch space and require EOF
    // even when the donor grew between the metadata check and the clone.
    let mut reader = file;
    let mut buffer = [0; 32 * 1024];
    for chunk in expected.chunks(buffer.len()) {
        let actual = &mut buffer[..chunk.len()];
        reader.read_exact(actual)?;
        if actual != chunk {
            return Ok(false);
        }
    }
    Ok(reader.read(&mut buffer[..1])? == 0)
}

/// Private probes in the destination directory. Each probe removes what it
/// created; the names never collide with tracked paths.
pub(super) mod probe {
    use super::{Anchor, Error};

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn name(kind: &str) -> Vec<u8> {
        format!(
            ".rgit-cow-probe-{kind}-{}",
            super::super::object::unique_suffix()
        )
        .into_bytes()
    }

    /// Permission bits an ordinary `0o777` checkout creation gets here. Only
    /// macOS clones inherit donor permissions; Linux `FICLONE` fills a file
    /// rgit created itself.
    #[cfg(target_os = "macos")]
    pub(in super::super) fn permissions(dir: &Anchor) -> Result<u32, Error> {
        let name = name("mode");
        let file = dir.create_new(&name, 0o777)?;
        let details = crate::fsx::cow_details(&file);
        drop(file);
        dir.unlink(&name)?;
        Ok(details?.permissions & 0o777)
    }

    /// Whether two private entries in `dir` can be exchanged atomically.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in super::super) fn exchanges(dir: &Anchor) -> Result<bool, Error> {
        let first = name("first");
        let second = name("second");
        drop(dir.create_new(&first, 0o600)?);
        let result = dir.create_new(&second, 0o600).and_then(|file| {
            drop(file);
            dir.exchange(&first, &second)
        });
        for name in [&first, &second] {
            if dir.lstat(name)?.is_some() {
                dir.unlink(name)?;
            }
        }
        result
    }

    /// Whether a private file in `dir` can be cloned within `dir`.
    pub(in super::super) fn clones(dir: &Anchor) -> Result<bool, Error> {
        #[cfg(any(
            target_os = "macos",
            all(
                target_os = "linux",
                not(any(target_arch = "sparc", target_arch = "sparc64"))
            )
        ))]
        {
            use std::io::Write;
            if super::super::failpoint("cow.before-clone").is_err() {
                return Ok(false);
            }
            let source = name("source");
            let copy = name("clone");
            let mut file = dir.create_new(&source, 0o600)?;
            let result = (|| {
                file.write_all(b"rgit copy-on-write probe\n")?;
                let (reader, _) = dir.open_read(&source)?;
                #[cfg(target_os = "macos")]
                let cloned = dir.try_clone_new_file(&reader, &copy)?;
                #[cfg(target_os = "linux")]
                let cloned = {
                    let target = dir.create_new(&copy, 0o600)?;
                    crate::fsx::try_clone_file_data(&reader, &target).unwrap_or(false)
                };
                Ok::<_, Error>(cloned)
            })();
            drop(file);
            // On Linux even an unsupported ioctl leaves our created
            // target. On macOS only a successful clone creates a name.
            // Never unlink an existing name when exclusive creation failed.
            let copied =
                matches!(result, Ok(true)) || (cfg!(target_os = "linux") && result.is_ok());
            let cleanup = copied.then(|| dir.unlink(&copy));
            dir.unlink(&source)?;
            cleanup.transpose()?;
            result
        }
        #[cfg(not(any(
            target_os = "macos",
            all(
                target_os = "linux",
                not(any(target_arch = "sparc", target_arch = "sparc64"))
            )
        )))]
        {
            let _ = dir;
            Ok(false)
        }
    }
}

/// The sharing ledger: identities of files rgit published as clones, keyed
/// by `(volume, inode)` with the size and both timestamps observed right
/// after publication. A record is fresh while the file still has all of
/// them; any content write changes `ctime`. Files with fresh records of the
/// same lineage share extents. The ledger never justifies a write: reshare
/// only uses it to skip files that are already shared, and a lost or stale
/// ledger only means verified work is repeated.
pub(super) mod ledger {
    use std::collections::BTreeMap;

    use super::{Anchor, Error, FileId, LEDGER, LockFile, Meta};

    const HEADER: &[u8] = b"# rgit copy-on-write ledger v1\n";
    const LIMIT: usize = 64 * 1024 * 1024;
    pub(in super::super) const RECORDS: usize = 1 << 20;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in super::super) struct Record {
        pub(in super::super) id: FileId,
        len: u64,
        mtime: (i64, u32),
        ctime: (i64, u32),
        pub(in super::super) lineage: FileId,
    }

    pub(in super::super) fn key(id: FileId) -> (u64, u128) {
        (id.volume, id.index)
    }

    impl Record {
        pub(in super::super) fn of(meta: &Meta, lineage: FileId) -> Self {
            Self {
                id: meta.id,
                len: meta.len,
                mtime: meta.mtime,
                ctime: meta.ctime,
                lineage,
            }
        }

        pub(in super::super) fn fresh(&self, meta: &Meta) -> bool {
            self.id == meta.id
                && self.len == meta.len
                && self.mtime == meta.mtime
                && self.ctime == meta.ctime
        }
    }

    pub(in super::super) fn load(common: &Anchor) -> Result<BTreeMap<(u64, u128), Record>, Error> {
        let Some(bytes) = super::read(common, LEDGER, LIMIT)? else {
            return Ok(BTreeMap::new());
        };
        Ok(decode(&bytes).unwrap_or_default())
    }

    fn decode(bytes: &[u8]) -> Option<BTreeMap<(u64, u128), Record>> {
        let body = bytes.strip_prefix(HEADER)?;
        let mut records = BTreeMap::new();
        for line in body.split(|&byte| byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let fields = std::str::from_utf8(line).ok()?;
            let mut fields = fields.split(' ');
            let mut next = || fields.next();
            let id = FileId {
                volume: next()?.parse().ok()?,
                index: next()?.parse().ok()?,
            };
            let len = next()?.parse().ok()?;
            let mtime = (next()?.parse().ok()?, next()?.parse().ok()?);
            let ctime = (next()?.parse().ok()?, next()?.parse().ok()?);
            let lineage = FileId {
                volume: next()?.parse().ok()?,
                index: next()?.parse().ok()?,
            };
            if next().is_some() {
                return None;
            }
            records.insert(
                key(id),
                Record {
                    id,
                    len,
                    mtime,
                    ctime,
                    lineage,
                },
            );
        }
        Some(records)
    }

    fn encode(records: &BTreeMap<(u64, u128), Record>) -> Vec<u8> {
        let mut out = HEADER.to_vec();
        for record in records.values() {
            out.extend_from_slice(
                format!(
                    "{} {} {} {} {} {} {} {} {}\n",
                    record.id.volume,
                    record.id.index,
                    record.len,
                    record.mtime.0,
                    record.mtime.1,
                    record.ctime.0,
                    record.ctime.1,
                    record.lineage.volume,
                    record.lineage.index,
                )
                .as_bytes(),
            );
        }
        out
    }

    /// Publish `records` through the held ledger lock.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in super::super) fn publish(
        mut lock: LockFile<'_>,
        records: &BTreeMap<(u64, u128), Record>,
    ) -> Result<(), Error> {
        lock.write_all(&encode(records))?;
        lock.commit()
    }

    /// Record `(donor, clone)` pairs. A clone joins its donor's lineage.
    pub(super) fn merge(common: &Anchor, clones: &[(Meta, Meta)]) -> Result<(), Error> {
        let mut lock = LockFile::private(common, LEDGER, crate::fsx::FsyncComponent::Worktree)?;
        let mut all = load(common)?;
        for (donor, clone) in clones {
            let lineage = all
                .get(&key(donor.id))
                .filter(|record| record.fresh(donor))
                .map_or(donor.id, |record| record.lineage);
            for meta in [donor, clone] {
                all.insert(key(meta.id), Record::of(meta, lineage));
            }
        }
        while all.len() > RECORDS {
            all.pop_first();
        }
        lock.write_all(&encode(&all))?;
        lock.commit_hint()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn records_round_trip_and_reject_damage() {
            let id = FileId {
                volume: 7,
                index: u128::from(u64::MAX) + 3,
            };
            let record = Record {
                id,
                len: 42,
                mtime: (-1, 999_999_999),
                ctime: (1_700_000_000, 0),
                lineage: FileId {
                    volume: 7,
                    index: 9,
                },
            };
            let records = BTreeMap::from([(key(id), record)]);
            let bytes = encode(&records);
            assert_eq!(decode(&bytes), Some(records));
            assert_eq!(decode(&bytes[HEADER.len()..]), None);
            let mut extra = bytes.clone();
            extra.truncate(extra.len() - 1);
            extra.extend_from_slice(b" 1\n");
            assert_eq!(decode(&extra), None);
            assert_eq!(decode(HEADER).map(|records| records.len()), Some(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_alias_is_default_on_and_respects_the_native_setting() -> Result<(), Error> {
        for (value, expected) in [
            ("true", CowMode::Auto),
            ("auto", CowMode::Auto),
            ("FALSE", CowMode::Never),
        ] {
            let config = Config::parse(format!("[checkout]\nreflink = {value}\n").into_bytes())?;
            assert_eq!(mode(&config)?, expected);
        }
        assert_eq!(mode(&Config::default())?, CowMode::Auto);
        let invalid = Config::parse(b"[checkout]\nreflink = sometimes\n".to_vec())?;
        assert!(mode(&invalid).is_err());
        let native =
            Config::parse(b"[rgit]\ncowCheckout = always\n[checkout]\nreflink = false\n".to_vec())?;
        assert_eq!(mode(&native)?, CowMode::Always);
        Ok(())
    }
}
