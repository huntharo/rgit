//! Summarize reachable commits by canonical identities and message trailers.

use std::{
    collections::{HashMap, HashSet},
    hash::{BuildHasher, Hasher},
};

use crate::{
    BStr, Error, HashKind, ObjectId, ObjectKind, Repository,
    history_filter::FilterOptions,
    inspection::store_corrupt,
    log_show::Commit,
    mailmap::{Contact, Mailmap},
    rev_list::RevListOptions,
    store::{Oid, odb::ReadSession, pack},
    trailers,
};

pub struct AuthorSummary {
    pub author: Vec<u8>,
    pub count: usize,
    pub subjects: Vec<Vec<u8>>,
}

pub enum Group<'a> {
    Author,
    Committer,
    Trailer(&'a [u8]),
}

#[derive(Default)]
pub struct ShortlogOptions<'a> {
    pub include_email: bool,
    pub by_count: bool,
    pub summary_only: bool,
    pub groups: &'a [Group<'a>],
}

const HISTORY_BYTES_LIMIT: usize = 512 * 1024 * 1024;
const MAILMAP_CACHE_LIMIT: usize = 16_384;

#[derive(Clone, Copy, Default)]
struct FastBuildHasher;

#[derive(Default)]
struct FastHasher(u64);

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher(0)
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &c in chunks {
            h = (h.rotate_left(5) ^ u64::from_le_bytes(c)).wrapping_mul(K);
        }
        for &b in rem {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.0 = h;
    }
}

struct ShortlogCtx<'a> {
    hash: HashKind,
    groups: &'a [Group<'a>],
    options: &'a ShortlogOptions<'a>,
    mailmap: &'a Mailmap,
    config: &'a trailers::Config,
}

struct WorkerBucket {
    count: usize,
    subjects: Vec<(usize, Vec<u8>)>,
}

struct WorkerScratch {
    authors: HashMap<Vec<u8>, WorkerBucket, FastBuildHasher>,
    mailmap_cache: HashMap<Vec<u8>, Vec<u8>, FastBuildHasher>,
    cache_key: Vec<u8>,
    display_buf: Vec<u8>,
    seen_small: Vec<Vec<u8>>,
    seen_large: HashSet<Vec<u8>, FastBuildHasher>,
    bytes: usize,
}

impl WorkerScratch {
    fn new() -> Self {
        Self {
            authors: HashMap::with_hasher(FastBuildHasher),
            mailmap_cache: HashMap::with_hasher(FastBuildHasher),
            cache_key: Vec::with_capacity(96),
            display_buf: Vec::with_capacity(96),
            seen_small: Vec::with_capacity(8),
            seen_large: HashSet::with_hasher(FastBuildHasher),
            bytes: 0,
        }
    }

    #[inline]
    fn record_author(
        authors: &mut HashMap<Vec<u8>, WorkerBucket, FastBuildHasher>,
        bytes: &mut usize,
        author: &[u8],
        row_idx: usize,
        subject: Option<&[u8]>,
    ) -> Result<(), Error> {
        if let Some(group) = authors.get_mut(author) {
            group.count += 1;
            if let Some(subj) = subject {
                *bytes = bytes.saturating_add(subj.len());
                group.subjects.push((row_idx, subj.to_vec()));
            }
        } else {
            *bytes = bytes.saturating_add(author.len().saturating_mul(2));
            let mut subjects = Vec::new();
            if let Some(subj) = subject {
                *bytes = bytes.saturating_add(subj.len());
                subjects.push((row_idx, subj.to_vec()));
            }
            authors.insert(author.to_vec(), WorkerBucket { count: 1, subjects });
        }
        if *bytes > HISTORY_BYTES_LIMIT {
            return Err(store_corrupt("Shortlog history limit exceeded"));
        }
        Ok(())
    }

    fn process_commit(
        &mut self,
        row_idx: usize,
        data: &[u8],
        ctx: &ShortlogCtx<'_>,
    ) -> Result<(), Error> {
        let parsed = match parse_commit_fast(data, ctx.hash) {
            Some(parsed) => parsed,
            None => {
                let commit = Commit::parse(data, ctx.hash)?;
                FastCommit {
                    author: Contact {
                        name: commit.author.name,
                        email: commit.author.email,
                    },
                    committer: Contact {
                        name: commit.committer.name,
                        email: commit.committer.email,
                    },
                    message: commit.message,
                }
            }
        };

        let subject_owned = (!ctx.options.summary_only).then(|| extract_subject(parsed.message));
        let subject_ref = subject_owned.as_deref();

        // Fast path: single Author or Committer group cannot duplicate within
        // one commit, so avoid any seen-set allocation completely.
        if let [Group::Author] = ctx.groups {
            let author = resolve_display_cached(
                &mut self.mailmap_cache,
                &mut self.cache_key,
                &mut self.display_buf,
                parsed.author,
                ctx.mailmap,
                ctx.options.include_email,
            );
            return Self::record_author(
                &mut self.authors,
                &mut self.bytes,
                author,
                row_idx,
                subject_ref,
            );
        }
        if let [Group::Committer] = ctx.groups {
            let committer = resolve_display_cached(
                &mut self.mailmap_cache,
                &mut self.cache_key,
                &mut self.display_buf,
                parsed.committer,
                ctx.mailmap,
                ctx.options.include_email,
            );
            return Self::record_author(
                &mut self.authors,
                &mut self.bytes,
                committer,
                row_idx,
                subject_ref,
            );
        }

        self.seen_small.clear();
        self.seen_large.clear();
        let mut use_large = false;
        let mut trailers_cache = None;

        for group in ctx.groups {
            match group {
                Group::Author => {
                    let display = resolve_display_cached(
                        &mut self.mailmap_cache,
                        &mut self.cache_key,
                        &mut self.display_buf,
                        parsed.author,
                        ctx.mailmap,
                        ctx.options.include_email,
                    );
                    insert_seen(
                        display,
                        &mut self.seen_small,
                        &mut self.seen_large,
                        &mut use_large,
                    );
                }
                Group::Committer => {
                    let display = resolve_display_cached(
                        &mut self.mailmap_cache,
                        &mut self.cache_key,
                        &mut self.display_buf,
                        parsed.committer,
                        ctx.mailmap,
                        ctx.options.include_email,
                    );
                    insert_seen(
                        display,
                        &mut self.seen_small,
                        &mut self.seen_large,
                        &mut use_large,
                    );
                }
                Group::Trailer(key) => {
                    let entries = trailers_cache.get_or_insert_with(|| {
                        trailers::message_trailers(parsed.message, ctx.config)
                    });
                    for entry in entries
                        .iter()
                        .filter(|entry| entry.key.eq_ignore_ascii_case(key))
                    {
                        if let Ok(contact) = Contact::parse(&entry.value) {
                            let display = resolve_display_cached(
                                &mut self.mailmap_cache,
                                &mut self.cache_key,
                                &mut self.display_buf,
                                contact,
                                ctx.mailmap,
                                ctx.options.include_email,
                            );
                            insert_seen(
                                display,
                                &mut self.seen_small,
                                &mut self.seen_large,
                                &mut use_large,
                            );
                        } else {
                            insert_seen(
                                &entry.value,
                                &mut self.seen_small,
                                &mut self.seen_large,
                                &mut use_large,
                            );
                        }
                    }
                }
            }
        }

        if use_large {
            for author in &self.seen_large {
                Self::record_author(
                    &mut self.authors,
                    &mut self.bytes,
                    author,
                    row_idx,
                    subject_ref,
                )?;
            }
            self.seen_large.clear();
        } else {
            for author in &self.seen_small {
                Self::record_author(
                    &mut self.authors,
                    &mut self.bytes,
                    author,
                    row_idx,
                    subject_ref,
                )?;
            }
        }
        Ok(())
    }
}

#[inline]
fn resolve_display_cached<'a>(
    mailmap_cache: &'a mut HashMap<Vec<u8>, Vec<u8>, FastBuildHasher>,
    cache_key: &mut Vec<u8>,
    display_buf: &'a mut Vec<u8>,
    contact: Contact<'_>,
    mailmap: &Mailmap,
    include_email: bool,
) -> &'a [u8] {
    cache_key.clear();
    cache_key.extend_from_slice(&(contact.name.len() as u32).to_le_bytes());
    cache_key.extend_from_slice(contact.name);
    cache_key.extend_from_slice(contact.email);
    if mailmap_cache.contains_key(cache_key.as_slice()) {
        return mailmap_cache[cache_key.as_slice()].as_slice();
    }
    let resolved = mailmap.resolve(contact);
    display_buf.clear();
    if !include_email {
        display_buf.extend_from_slice(resolved.name);
    } else {
        if resolved.name.is_empty() {
            display_buf.extend_from_slice(b" <");
        } else {
            display_buf.extend_from_slice(resolved.name);
            display_buf.extend_from_slice(b" <");
        }
        display_buf.extend_from_slice(resolved.email);
        display_buf.push(b'>');
    }
    if mailmap_cache.len() < MAILMAP_CACHE_LIMIT {
        mailmap_cache.insert(cache_key.clone(), display_buf.clone());
    }
    display_buf.as_slice()
}

#[inline]
fn insert_seen(
    value: &[u8],
    small: &mut Vec<Vec<u8>>,
    large: &mut HashSet<Vec<u8>, FastBuildHasher>,
    use_large: &mut bool,
) {
    if *use_large {
        if !large.contains(value) {
            large.insert(value.to_vec());
        }
        return;
    }
    if small.iter().any(|existing| existing.as_slice() == value) {
        return;
    }
    if small.len() >= 16 {
        for item in small.drain(..) {
            large.insert(item);
        }
        large.insert(value.to_vec());
        *use_large = true;
    } else {
        small.push(value.to_vec());
    }
}

struct FastCommit<'a> {
    author: Contact<'a>,
    committer: Contact<'a>,
    message: &'a [u8],
}

/// Zero-allocation fast commit header parser. Returns `None` on any unusual
/// or malformed header so callers fall back to `Commit::parse` for identical
/// validation and error reporting.
fn parse_commit_fast<'a>(data: &'a [u8], hash: HashKind) -> Option<FastCommit<'a>> {
    let hex_len = hash.byte_len() * 2;
    let is_lower_hex = |s: &[u8]| {
        s.len() == hex_len
            && s.iter()
                .all(|&b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let mut rest = data;
    // tree <oid>\n
    let nl = memchr_nl(rest)?;
    let tree_line = &rest[..nl];
    let tree_hex = tree_line.strip_prefix(b"tree ")?;
    if !is_lower_hex(tree_hex) {
        return None;
    }
    rest = &rest[nl + 1..];
    // zero or more parent <oid>\n
    while let Some(after) = rest.strip_prefix(b"parent ") {
        let pnl = memchr_nl(after)?;
        if !is_lower_hex(&after[..pnl]) {
            return None;
        }
        rest = &after[pnl + 1..];
    }
    // author <name> <<email>> <seconds> <tz>\n
    let anl = memchr_nl(rest)?;
    let author_raw = rest[..anl].strip_prefix(b"author ")?;
    let author = parse_ident_fast(author_raw)?;
    rest = &rest[anl + 1..];
    // committer <name> <<email>> <seconds> <tz>\n
    let cnl = memchr_nl(rest)?;
    let committer_raw = rest[..cnl].strip_prefix(b"committer ")?;
    let committer = parse_ident_fast(committer_raw)?;
    rest = &rest[cnl + 1..];
    // Advance past remaining headers to the blank line separating the message.
    loop {
        if rest.is_empty() {
            return None;
        }
        if rest[0] == b'\n' {
            return Some(FastCommit {
                author,
                committer,
                message: &rest[1..],
            });
        }
        let hnl = memchr_nl(rest)?;
        rest = &rest[hnl + 1..];
    }
}

#[inline]
fn memchr_nl(bytes: &[u8]) -> Option<usize> {
    bstr::ByteSlice::find_byte(bytes, b'\n')
}

/// Validate and extract `(name, email)` from a commit identity line matching
/// `Person::parse_identity(..., true)` for standard ASCII timestamps/timezones.
#[inline]
fn parse_ident_fast(raw: &[u8]) -> Option<Contact<'_>> {
    let open = bstr::ByteSlice::find_byte(raw, b'<')?;
    if bstr::ByteSlice::find_byte(&raw[..open], b'>').is_some() {
        return None;
    }
    let close = bstr::ByteSlice::find_byte(&raw[open + 1..], b'>')? + open + 1;
    let tail = raw[close + 1..].trim_ascii_start();
    let space = bstr::ByteSlice::find_byte(tail, b' ')?;
    let seconds = &tail[..space];
    if seconds.is_empty() {
        return None;
    }
    let digits = seconds.strip_prefix(b"-").unwrap_or(seconds);
    if digits.is_empty() || digits.len() > 18 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let tz = tail[space + 1..].trim_ascii();
    if tz.len() != 5 || !matches!(tz[0], b'+' | b'-') || !tz[1..].iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(Contact {
        name: raw[..open].trim_ascii_end(),
        email: &raw[open + 1..close],
    })
}

fn extract_subject(message: &[u8]) -> Vec<u8> {
    let mut subject = first_paragraph(message, <[u8]>::trim_ascii_end);
    if subject.is_empty() {
        return b"<none>".to_vec();
    }
    if subject.starts_with(b"[PATCH")
        && let Some(end) = subject.iter().position(|&byte| byte == b']')
    {
        subject = subject[end + 1..].trim_ascii_start().to_vec();
    }
    subject
}

fn merge_workers(
    workers: Vec<WorkerScratch>,
    by_count: bool,
    summary_only: bool,
) -> Result<Vec<AuthorSummary>, Error> {
    let mut merged: HashMap<Vec<u8>, WorkerBucket, FastBuildHasher> =
        HashMap::with_hasher(FastBuildHasher);
    let mut bytes = 0usize;
    for worker in workers {
        for (author, mut bucket) in worker.authors {
            if let Some(existing) = merged.get_mut(&author) {
                existing.count += bucket.count;
                if !summary_only {
                    for (_, subj) in &bucket.subjects {
                        bytes = bytes.saturating_add(subj.len());
                    }
                    existing.subjects.append(&mut bucket.subjects);
                }
            } else {
                bytes = bytes.saturating_add(author.len().saturating_mul(2));
                if !summary_only {
                    for (_, subj) in &bucket.subjects {
                        bytes = bytes.saturating_add(subj.len());
                    }
                }
                merged.insert(author, bucket);
            }
            if bytes > HISTORY_BYTES_LIMIT {
                return Err(store_corrupt("Shortlog history limit exceeded"));
            }
        }
    }
    let mut authors: Vec<AuthorSummary> = merged
        .into_iter()
        .map(|(author, mut bucket)| {
            if !summary_only {
                bucket
                    .subjects
                    .sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
            }
            AuthorSummary {
                author,
                count: bucket.count,
                subjects: bucket.subjects.into_iter().map(|(_, s)| s).collect(),
            }
        })
        .collect();
    if by_count {
        authors
            .sort_unstable_by(|a, b| b.count.cmp(&a.count).then_with(|| a.author.cmp(&b.author)));
    } else {
        authors.sort_unstable_by(|a, b| a.author.cmp(&b.author));
    }
    Ok(authors)
}

impl Repository {
    pub fn shortlog(
        &self,
        revision: &BStr,
        include_email: bool,
        by_count: bool,
        summary_only: bool,
    ) -> Result<Vec<AuthorSummary>, Error> {
        self.shortlog_grouped(
            &[revision],
            &ShortlogOptions {
                include_email,
                by_count,
                summary_only,
                groups: &[],
            },
            &Mailmap::default(),
            &trailers::Config::default(),
        )
    }

    pub fn shortlog_grouped(
        &self,
        revisions: &[&BStr],
        options: &ShortlogOptions<'_>,
        mailmap: &Mailmap,
        config: &trailers::Config,
    ) -> Result<Vec<AuthorSummary>, Error> {
        self.shortlog_grouped_limited(revisions, options, mailmap, config, None)
    }

    /// Limit commits before expanding groups or de-duplicating contacts.
    pub fn shortlog_grouped_limited(
        &self,
        revisions: &[&BStr],
        options: &ShortlogOptions<'_>,
        mailmap: &Mailmap,
        config: &trailers::Config,
        max_count: Option<usize>,
    ) -> Result<Vec<AuthorSummary>, Error> {
        let walk = RevListOptions {
            max_count,
            ..Default::default()
        };
        self.shortlog_with_options(revisions, options, &walk, None, mailmap, config)
    }

    /// Summarize commits matching `revisions`, `walk` revision selectors/options,
    /// and optional history `filters`.
    pub fn shortlog_with_options(
        &self,
        revisions: &[&BStr],
        options: &ShortlogOptions<'_>,
        walk: &RevListOptions,
        filters: Option<&FilterOptions>,
        mailmap: &Mailmap,
        config: &trailers::Config,
    ) -> Result<Vec<AuthorSummary>, Error> {
        let revisions = if revisions.is_empty() && !walk.has_ref_selectors() {
            &[BStr::new(b"HEAD")][..]
        } else {
            revisions
        };
        let rows = self.shortlog_commits(revisions, walk, filters)?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let groups = if options.groups.is_empty() {
            &[Group::Author][..]
        } else {
            options.groups
        };
        let hash = self.object_hash();
        let db = self.inner.object_database()?;
        let mut reader = ReadSession::new(&db);
        if rows.len() >= 16 {
            reader.expect_long_walk();
        }

        // Batch-locate packed commits in OID-sorted order (parallelized across
        // workers on large `.idx` files) and sort hits by `(slot, offset)` so
        // commit reads stream sequentially through pack windows.
        let mut packed_items: Vec<(usize, u32, pack::Entry, Oid)> = Vec::new();
        let mut fallback_items: Vec<(usize, ObjectId)> = Vec::new();
        if rows.len() >= 16 {
            let raw_oids: Vec<Oid> = rows.iter().map(|r| r.id.oid()).collect();
            let located = reader.batch_locate_packed_for_read(&raw_oids)?;
            packed_items.reserve(rows.len());
            for (row_idx, (row, loc)) in rows.iter().zip(located).enumerate() {
                if let Some((slot, entry)) = loc {
                    packed_items.push((row_idx, slot as u32, entry, row.id.oid()));
                } else {
                    fallback_items.push((row_idx, row.id));
                }
            }
            packed_items.sort_unstable_by_key(|&(_, slot, entry, _)| (slot, entry.offset));
        } else {
            fallback_items.extend(rows.iter().enumerate().map(|(i, row)| (i, row.id)));
        }

        let ctx = ShortlogCtx {
            hash,
            groups,
            options,
            mailmap,
            config,
        };
        let mut worker_states: Vec<WorkerScratch> = Vec::new();

        #[cfg(unix)]
        let ran_parallel = if packed_items.len() >= 128 {
            let workers = std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(8))
                .min(packed_items.len() / 64);
            if workers >= 2 {
                reader.expect_long_walk();
                let mut extra_readers = Vec::with_capacity(workers - 1);
                let mut all_forked = true;
                for _ in 1..workers {
                    if let Some(forked) = reader.parallel_pack_reader() {
                        extra_readers.push(forked);
                    } else {
                        all_forked = false;
                        break;
                    }
                }
                if all_forked && !extra_readers.is_empty() {
                    let chunk_len = packed_items.len().div_ceil(workers);
                    let mut chunks = packed_items.chunks(chunk_len);
                    let first_chunk = chunks.next().unwrap_or(&[]);
                    let io_scope = crate::fsx::current_io_scope();
                    let run_slice =
                        |session: &mut ReadSession<&crate::store::odb::ObjectDatabase>,
                         slice: &[(usize, u32, pack::Entry, Oid)]|
                         -> Result<WorkerScratch, Error> {
                            let mut scratch = WorkerScratch::new();
                            for &(row_idx, slot, entry, oid) in slice {
                                let obj = session.read_located_packed(oid, slot as usize, entry)?;
                                let kind: ObjectKind = obj.kind.into();
                                if kind != ObjectKind::Commit {
                                    return Err(Error::UnexpectedKind {
                                        expected: ObjectKind::Commit,
                                        actual: kind,
                                    });
                                }
                                scratch.process_commit(row_idx, &obj.data, &ctx)?;
                            }
                            Ok(scratch)
                        };
                    let results = std::thread::scope(|scope| {
                        let mut handles = Vec::with_capacity(extra_readers.len());
                        for (mut session, slice) in extra_readers.into_iter().zip(chunks) {
                            let io = io_scope.clone();
                            handles.push(std::thread::Builder::new().spawn_scoped(
                                scope,
                                move || -> Result<(WorkerScratch, crate::store::HotpathCounters), Error> {
                                    let _guard = crate::fsx::enter_io_scope(io);
                                    let scratch = run_slice(&mut session, slice)?;
                                    Ok((scratch, crate::store::hotpath_counters()))
                                },
                            ));
                        }
                        let mut collected = Vec::with_capacity(workers);
                        collected.push(
                            run_slice(&mut reader, first_chunk)
                                .map(|scratch| (scratch, Default::default())),
                        );
                        for handle in handles {
                            match handle {
                                Ok(h) => match h.join() {
                                    Ok(res) => collected.push(res),
                                    Err(_) => {
                                        collected.push(Err(store_corrupt("shortlog worker failed")))
                                    }
                                },
                                Err(err) => collected.push(Err(err.into())),
                            }
                        }
                        collected
                    });
                    for res in results {
                        let (scratch, work) = res?;
                        crate::store::add_scan_work(&work);
                        crate::store::count_work(|total| {
                            total.pack_catalog_opens += work.pack_catalog_opens;
                        });
                        worker_states.push(scratch);
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        #[cfg(not(unix))]
        let ran_parallel = false;

        if !ran_parallel && !packed_items.is_empty() {
            let mut scratch = WorkerScratch::new();
            for &(row_idx, slot, entry, oid) in &packed_items {
                let obj = reader.read_located_packed(oid, slot as usize, entry)?;
                let kind: ObjectKind = obj.kind.into();
                if kind != ObjectKind::Commit {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Commit,
                        actual: kind,
                    });
                }
                scratch.process_commit(row_idx, &obj.data, &ctx)?;
            }
            worker_states.push(scratch);
        }

        if !fallback_items.is_empty() {
            let mut scratch = WorkerScratch::new();
            for (row_idx, id) in fallback_items {
                let obj = reader.read(id.oid())?;
                let kind: ObjectKind = obj.kind.into();
                if kind != ObjectKind::Commit {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Commit,
                        actual: kind,
                    });
                }
                scratch.process_commit(row_idx, &obj.data, &ctx)?;
            }
            worker_states.push(scratch);
        }

        merge_workers(worker_states, options.by_count, options.summary_only)
    }
}

pub(crate) fn subject(message: &[u8]) -> Vec<u8> {
    first_paragraph(message, <[u8]>::trim_ascii)
}

fn first_paragraph(message: &[u8], trim: fn(&[u8]) -> &[u8]) -> Vec<u8> {
    message
        .split(|&b| b == b'\n')
        .map(trim)
        .skip_while(|line| line.is_empty())
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(&b' ')
}
