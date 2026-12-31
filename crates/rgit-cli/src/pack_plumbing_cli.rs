use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use rgit_core::{
    Error, Repository,
    maintenance::pack_plumbing::{
        MidxCompactOptions, MidxWriteOptions, PackOptions, VerifiedRecord,
        index_pack_file_with_options, verify_index_pack, verify_local_pack,
    },
    rev_list::MissingAction,
    store::{self, HashKind},
};

use crate::{Command, Result};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum PackPlumbing {
    CountObjects(Box<CountObjects>),
    VerifyPack(Box<VerifyPack>),
    IndexPack(Box<IndexPack>),
    UnpackObjects(Box<UnpackObjects>),
    PackObjects(Box<PackObjects>),
    MultiPackIndex {
        #[command(subcommand)]
        action: MultiPackIndex,
    },
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct CountObjects {
    #[arg(short, long)]
    verbose: bool,
    #[arg(short = 'H', long)]
    human_readable: bool,
}

impl CountObjects {
    pub(crate) fn fast_parse(rest: &[std::ffi::OsString]) -> Option<Self> {
        let mut args = Self::default();
        for arg in rest {
            match arg.to_str()? {
                "-v" | "--verbose" => {
                    if args.verbose {
                        return None;
                    }
                    args.verbose = true;
                }
                "-H" | "--human-readable" => {
                    if args.human_readable {
                        return None;
                    }
                    args.human_readable = true;
                }
                "-vH" | "-Hv" => {
                    if args.verbose || args.human_readable {
                        return None;
                    }
                    args.verbose = true;
                    args.human_readable = true;
                }
                _ => return None,
            }
        }
        Some(args)
    }
}

#[derive(Args)]
pub(crate) struct VerifyPack {
    #[arg(short, long, conflicts_with = "stat_only")]
    verbose: bool,
    #[arg(short, long)]
    stat_only: bool,
    #[arg(required = true)]
    packs: Vec<PathBuf>,
}

fn index_version(spec: &str) -> Result<Option<u32>> {
    if spec == "2" {
        return Ok(None);
    }
    // The first record starts at 12. Forcing every offset into the
    // large table produces an index C Git itself cannot open.
    match spec
        .strip_prefix("2,")
        .and_then(|value| value.parse::<u32>().ok())
    {
        Some(limit @ 12..=0x7fff_ffff) => Ok(Some(limit)),
        _ => Err("expected index version 2 or 2,<maximum inline offset> (12..2147483647)".into()),
    }
}

#[derive(Args)]
pub(crate) struct IndexPack {
    #[arg(long, group = "verification", conflicts_with_all = ["stdin", "output", "strict"])]
    verify: bool,
    #[arg(long, group = "verification", conflicts_with_all = ["stdin", "output", "strict"])]
    verify_stat_only: bool,
    #[arg(long, conflicts_with = "no_rev_index")]
    rev_index: bool,
    #[arg(long)]
    no_rev_index: bool,
    #[arg(long, default_value = "2")]
    index_version: String,
    #[arg(long)]
    stdin: bool,
    /// Accepted for compatibility; rgit reports no progress.
    #[arg(short = 'v')]
    _verbose: bool,
    #[arg(long, requires = "stdin")]
    fix_thin: bool,
    #[arg(short = 'o')]
    output: Option<PathBuf>,
    #[arg(long)]
    strict: bool,
    #[arg(required_unless_present = "stdin")]
    pack: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct UnpackObjects {
    #[arg(short = 'n')]
    dry_run: bool,
    #[arg(short)]
    quiet: bool,
    #[arg(short = 'r')]
    recover: bool,
    #[arg(long)]
    strict: bool,
}

#[derive(Args)]
pub(crate) struct PackObjects {
    #[command(flatten)]
    core: PackCore,
    #[command(flatten)]
    selection: Box<PackSelection>,
    #[command(flatten)]
    filters: Box<PackFilters>,
    #[command(flatten)]
    encoding: PackEncoding,
    #[command(flatten)]
    extra: Box<PackExtra>,
}

#[derive(Args)]
#[group(skip)]
struct PackExtra {
    #[arg(long, overrides_with = "no_progress")]
    _progress: bool,
    #[arg(long = "no-progress", overrides_with = "_progress")]
    no_progress: bool,
    #[arg(long = "all-progress")]
    _all_progress: bool,
    #[arg(long = "all-progress-implied")]
    _all_progress_implied: bool,
    #[arg(long)]
    local: bool,
    #[arg(long)]
    honor_pack_keep: bool,
    #[arg(long = "keep-pack", value_name = "NAME")]
    keep_pack: Vec<String>,
    #[arg(long)]
    unpacked: bool,
    #[arg(long, value_name = "N")]
    threads: Option<usize>,
    #[arg(long, value_name = "N")]
    window_memory: Option<String>,
    #[arg(long, value_name = "N")]
    max_pack_size: Option<String>,
}

#[derive(Args)]
#[group(skip)]
struct PackCore {
    #[arg(long, conflicts_with_all = ["revs", "all", "incremental", "stdin_packs", "filter", "missing"])]
    cruft: bool,
    #[arg(long, allow_negative_numbers = true)]
    depth: Option<i32>,
    #[arg(long, allow_negative_numbers = true)]
    compression: Option<i32>,
    #[arg(long)]
    window: Option<usize>,
    #[arg(long)]
    non_empty: bool,
    #[arg(long, conflicts_with = "base")]
    stdout: bool,
    #[arg(required_unless_present = "stdout")]
    base: Option<PathBuf>,
    #[arg(long)]
    revs: bool,
    #[arg(long)]
    all: bool,
}

#[derive(Args)]
#[group(skip)]
struct PackSelection {
    /// Sparse traversal is a selection optimization. The ordinary full
    /// walk already visits all required trees.
    #[arg(long = "sparse", overrides_with = "_no_sparse")]
    _sparse: bool,
    #[arg(long = "no-sparse", overrides_with = "_sparse")]
    _no_sparse: bool,
    #[arg(long = "no-path-walk")]
    _no_path_walk: bool,
    #[arg(long, default_value = "2")]
    index_version: String,
    #[arg(long, alias = "stdin", conflicts_with_all = ["revs", "all", "incremental", "filter", "missing"])]
    stdin_packs: bool,
    #[arg(long)]
    incremental: bool,
}

#[derive(Args)]
#[group(skip)]
struct PackFilters {
    #[arg(long)]
    include_tag: bool,
    #[arg(long)]
    delta_islands: bool,
    #[arg(long)]
    filter: Vec<String>,
    #[arg(long, requires = "revs")]
    missing: Option<String>,
    #[arg(long, value_name = "time", requires = "cruft")]
    cruft_expiration: Option<String>,
}

#[derive(Args)]
#[group(skip)]
struct PackEncoding {
    #[arg(long)]
    delta_base_offset: bool,
    #[arg(long)]
    no_reuse_delta: bool,
    #[arg(long)]
    no_reuse_object: bool,
    #[arg(long, requires_all = ["stdout", "revs"])]
    thin: bool,
    #[arg(long, overrides_with = "no_use_bitmap_index")]
    use_bitmap_index: bool,
    #[arg(long, overrides_with = "use_bitmap_index")]
    no_use_bitmap_index: bool,
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
}

#[derive(Subcommand)]
pub(crate) enum MultiPackIndex {
    Write(Box<MidxWrite>),
    Compact(Box<MidxCompact>),
    Verify,
}

#[derive(Args)]
pub(crate) struct MidxWrite {
    /// Also write a reachability bitmap for the new MIDX.
    #[arg(long, overrides_with = "no_bitmap")]
    bitmap: bool,
    #[arg(long, overrides_with = "bitmap")]
    no_bitmap: bool,
    /// Append a new incremental MIDX layer under `multi-pack-index.d/`.
    #[arg(long, overrides_with = "no_incremental")]
    incremental: bool,
    #[arg(long, overrides_with = "incremental")]
    no_incremental: bool,
    /// Pack whose objects win duplicate selection and lead the bitmap order.
    #[arg(long, value_name = "pack")]
    preferred_pack: Option<std::ffi::OsString>,
    /// Accepted for compatibility; rgit reports no progress.
    #[arg(long = "progress", overrides_with = "_no_progress")]
    _progress: bool,
    #[arg(long = "no-progress")]
    _no_progress: bool,
}

#[derive(Args)]
pub(crate) struct MidxCompact {
    /// Compact incremental layers (accepted for C Git parity).
    #[arg(long, overrides_with = "no_incremental")]
    incremental: bool,
    #[arg(long, overrides_with = "incremental")]
    no_incremental: bool,
    /// Also write a reachability bitmap for the compacted layer.
    #[arg(long, overrides_with = "no_bitmap")]
    bitmap: bool,
    #[arg(long, overrides_with = "bitmap")]
    no_bitmap: bool,
    /// First layer hash in the chain range to compact (inclusive).
    #[arg(long, value_name = "hash")]
    incremental_from: Option<String>,
    /// Last layer hash in the chain range to compact (inclusive).
    #[arg(long, value_name = "hash")]
    incremental_to: Option<String>,
    /// Pack whose objects win duplicate selection within the compacted layer.
    #[arg(long, value_name = "pack")]
    preferred_pack: Option<std::ffi::OsString>,
    /// Positional `<from> <to>` layer hashes (C Git syntax).
    #[arg(value_name = "hash", num_args = 0..=2)]
    range: Vec<String>,
    /// Accepted for compatibility; rgit reports no progress.
    #[arg(long = "progress", overrides_with = "_no_progress")]
    _progress: bool,
    #[arg(long = "no-progress")]
    _no_progress: bool,
}

pub(crate) fn run(
    command: &Command,
    directory: &Path,
    overrides: &[std::ffi::OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let Command::PackPlumbing(command) = command else {
        return Ok(None);
    };
    let repo = match Repository::discover_scripting(directory) {
        Ok(repo) => Some(repo),
        Err(Error::Store(error))
            if matches!(*error, store::Error::NotRepository(_))
                && (matches!(command, PackPlumbing::VerifyPack(_))
                    || matches!(command, PackPlumbing::IndexPack(args) if !args.stdin)) =>
        {
            None
        }
        Err(error) => return Err(error.into()),
    };
    let repository = || repo.as_ref().ok_or("this command requires a repository");
    match command {
        PackPlumbing::CountObjects(args) => count_objects(repository()?, args, out)?,
        PackPlumbing::VerifyPack(args) => {
            let hash = repo
                .as_ref()
                .map_or(HashKind::Sha1, Repository::object_hash);
            return verify_pack(hash, args, directory, out).map(Some);
        }
        PackPlumbing::IndexPack(args) => {
            let limit = index_version(&args.index_version)?;
            let pack = args.pack.as_ref().map(|path| directory.join(path));
            let index = args.output.as_ref().map(|path| directory.join(path));
            let reverse = resolve_write_rev_index(
                repo.as_ref(),
                directory,
                overrides,
                args.rev_index,
                args.no_rev_index,
            )?;
            if args.stdin {
                let index = match &pack {
                    Some(pack) => Some(output_index(pack, index)?),
                    None => index,
                };
                let id = repository()?.index_pack_stream_with_options(
                    crate::runner::stdin(),
                    pack.as_deref(),
                    index.as_deref(),
                    args.strict,
                    args.fix_thin,
                    limit,
                    reverse,
                )?;
                writeln!(out, "pack\t{id}")?;
            } else {
                let pack = pack.ok_or("index-pack needs a pack path")?;
                if args.verify || args.verify_stat_only {
                    if pack.extension().is_none_or(|ext| ext != "pack") {
                        return Err("expected a .pack path".into());
                    }
                    let hash = repo
                        .as_ref()
                        .map_or(HashKind::Sha1, Repository::object_hash);
                    let records = verify_index_pack(&pack, hash, reverse)?;
                    if args.verify_stat_only {
                        report_records(records.into_iter().map(Ok), false, out)?;
                    }
                    return Ok(Some(0));
                }
                let index = output_index(&pack, index)?;
                writeln!(
                    out,
                    "{}",
                    index_pack_file_with_options(
                        repo.as_ref(),
                        &pack,
                        &index,
                        args.strict,
                        limit,
                        reverse,
                    )?
                )?;
            }
        }
        PackPlumbing::UnpackObjects(args) => {
            repository()?.unpack_objects_with(
                crate::runner::stdin(),
                args.dry_run,
                args.strict,
                args.recover,
            )?;
        }
        PackPlumbing::PackObjects(args) => {
            let extra = &args.extra;
            if extra.local || extra.honor_pack_keep || !extra.keep_pack.is_empty() || extra.unpacked
            {
                return Err("pack-objects selection option is unsupported".into());
            }
            if extra.threads.is_some()
                || extra.window_memory.is_some()
                || extra.max_pack_size.is_some()
            {
                return Err("pack-objects resource option is unsupported".into());
            }
            let repo = repository()?;
            let settings = crate::external_git::settings(directory, Some(repo), overrides)?;
            let configured =
                |section| crate::external_git::setting(&settings, section, None, b"compression");
            let compression = match args.core.compression {
                Some(level) => Some(level),
                None => configured(b"pack")
                    .or_else(|| configured(b"core"))
                    .map(|s| -> Result<i32> {
                        let raw = s
                            .entry
                            .value
                            .as_deref()
                            .ok_or("missing compression level")?;
                        Ok(std::str::from_utf8(raw)?.parse()?)
                    })
                    .transpose()?,
            };
            let write_rev_index =
                resolve_write_rev_index(Some(repo), directory, overrides, false, false)?;
            let base = args.core.base.as_ref().map(|path| directory.join(path));
            let result = repo.pack_objects_to(
                crate::runner::stdin(),
                PackOptions {
                    compression,
                    cruft: args.core.cruft,
                    cruft_expiration: args.filters.cruft_expiration.clone(),
                    write_rev_index: Some(write_rev_index),
                    depth: args.core.depth.map(|depth| depth.max(0) as u32),
                    window: args.core.window,
                    revisions: args.core.revs,
                    offset_limit: index_version(&args.selection.index_version)?,
                    stdin_packs: args.selection.stdin_packs,
                    incremental: args.selection.incremental,
                    include_tag: args.filters.include_tag,
                    delta_islands: args.filters.delta_islands,
                    filter: crate::query_cli::object_filter(&args.filters.filter)?,
                    missing: match args.filters.missing.as_deref() {
                        None | Some("error") => MissingAction::Error,
                        Some("allow-any") => MissingAction::AllowAny,
                        Some("allow-promisor") => MissingAction::AllowPromisor,
                        Some(other) => {
                            return Err(format!("invalid argument to --missing: '{other}'").into());
                        }
                    },
                    all: args.core.all,
                    delta_base_offset: args.encoding.delta_base_offset,
                    no_reuse_delta: args.encoding.no_reuse_delta,
                    no_reuse_object: args.encoding.no_reuse_object,
                    thin: args.encoding.thin,
                    no_bitmap: args.encoding.no_use_bitmap_index
                        || (!args.encoding.use_bitmap_index
                            && repo.config_bool("pack.usebitmaps")? == Some(false)),
                },
                args.core.non_empty,
                base.as_deref(),
                out,
            );
            let id = if base.is_none() {
                crate::stdout_result(result)?
            } else {
                result?
            };
            if let Some(id) = id {
                writeln!(out, "{id}")?;
            }
        }
        PackPlumbing::MultiPackIndex { action } => match action {
            MultiPackIndex::Write(args) => {
                let preferred_pack = args
                    .preferred_pack
                    .as_ref()
                    .map(|name| crate::os_bytes(name).map(|name| name.to_vec()))
                    .transpose()?;
                let opts = MidxWriteOptions {
                    bitmap: args.bitmap && !args.no_bitmap,
                    preferred_pack,
                };
                let written = if args.incremental && !args.no_incremental {
                    repository()?.write_multi_pack_index_incremental(&opts)?
                } else {
                    let Some(bitmap) = repository()?.write_multi_pack_index_report(&opts)? else {
                        diagnostic!("error: no pack files to index.");
                        return Ok(Some(255));
                    };
                    bitmap
                };
                if args.bitmap && !args.no_bitmap && !written {
                    diagnostic!(
                        "warning: no reachability bitmap written; the packs do not contain \
                         every object reachable from the refs"
                    );
                }
            }
            MultiPackIndex::Compact(args) => {
                if args.no_incremental {
                    return Err(
                        "multi-pack-index compact requires an incremental MIDX chain".into(),
                    );
                }
                let (from, to) = match (
                    &args.incremental_from,
                    &args.incremental_to,
                    args.range.as_slice(),
                ) {
                    (Some(from), Some(to), []) => {
                        (from.as_bytes().to_vec(), to.as_bytes().to_vec())
                    }
                    (None, None, [from, to]) => (from.as_bytes().to_vec(), to.as_bytes().to_vec()),
                    _ => {
                        return Err(
                            "multi-pack-index compact requires --incremental-from=<hash> \
                             --incremental-to=<hash> or <from> <to>"
                                .into(),
                        );
                    }
                };
                let preferred_pack = args
                    .preferred_pack
                    .as_ref()
                    .map(|name| crate::os_bytes(name).map(|name| name.to_vec()))
                    .transpose()?;
                let written = repository()?.compact_multi_pack_index(&MidxCompactOptions {
                    from,
                    to,
                    bitmap: args.bitmap && !args.no_bitmap,
                    preferred_pack,
                })?;
                if args.bitmap && !args.no_bitmap && !written {
                    diagnostic!("warning: no reachability bitmap written for compacted MIDX layer");
                }
            }
            MultiPackIndex::Verify => repository()?.verify_multi_pack_index()?,
        },
    }
    Ok(Some(0))
}

fn resolve_write_rev_index(
    repo: Option<&Repository>,
    directory: &Path,
    overrides: &[std::ffi::OsString],
    rev_index: bool,
    no_rev_index: bool,
) -> Result<bool> {
    if rev_index || no_rev_index {
        return Ok(rev_index);
    }
    let settings = match repo {
        Some(repo) => repo.config_stack(directory, None, true, overrides)?,
        None => store::config_stack::load(directory, None, None, true, overrides)?,
    };
    Ok(settings
        .iter()
        .rev()
        .map(|setting| &setting.entry)
        .find(|e| {
            e.section.as_ref() == b"pack"
                && e.subsection.is_none()
                && e.name == b"writereverseindex"
        })
        .map(|e| e.boolean())
        .transpose()?
        .unwrap_or(true))
}

fn output_index(pack: &Path, index: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(index) = index {
        Ok(index)
    } else if pack.extension().is_some_and(|ext| ext == "pack") {
        Ok(pack.with_extension("idx"))
    } else {
        Err("pack path requires a .pack extension or an explicit -o path".into())
    }
}

fn count_objects(repo: &Repository, args: &CountObjects, out: &mut impl Write) -> Result<()> {
    let result = repo.count_objects(args.verbose)?;
    let mut buf = Vec::with_capacity(256);
    if args.verbose {
        writeln!(buf, "count: {}", result.loose)?;
        writeln!(
            buf,
            "size: {}",
            size(result.loose_bytes, args.human_readable)
        )?;
        writeln!(buf, "in-pack: {}", result.packed)?;
        writeln!(buf, "packs: {}", result.packs)?;
        writeln!(
            buf,
            "size-pack: {}",
            size(result.pack_bytes, args.human_readable)
        )?;
        writeln!(buf, "prune-packable: {}", result.prune_packable)?;
        writeln!(buf, "garbage: {}", result.garbage)?;
        writeln!(
            buf,
            "size-garbage: {}",
            size(result.garbage_bytes, args.human_readable)
        )?;
        out.write_all(&buf)?;
        if !result.garbage_paths.is_empty() {
            let mut err_buf = Vec::with_capacity(result.garbage_paths.len() * 64);
            let common = repo.common_dir().as_os_str().as_encoded_bytes();
            for path in result.garbage_paths {
                err_buf.extend_from_slice(b"warning: garbage found: ");
                err_buf.extend_from_slice(common);
                err_buf.extend_from_slice(b"/objects/");
                err_buf.extend_from_slice(&path);
                err_buf.push(b'\n');
            }
            crate::runner::Stderr.write_all(&err_buf)?;
        }
    } else if args.human_readable {
        writeln!(
            buf,
            "{} objects, {}",
            result.loose,
            size(result.loose_bytes, true)
        )?;
        out.write_all(&buf)?;
    } else {
        writeln!(
            buf,
            "{} objects, {} kilobytes",
            result.loose,
            result.loose_bytes / 1024
        )?;
        out.write_all(&buf)?;
    }
    Ok(())
}

fn size(bytes: u64, human_readable: bool) -> String {
    if !human_readable {
        return (bytes / 1024).to_string();
    }
    let mut value = bytes as f64;
    for unit in ["bytes", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        if value < 1024.0 || unit == "EiB" {
            return if unit == "bytes" {
                format!("{bytes} byte{}", plural(bytes as usize))
            } else {
                format!("{value:.2} {unit}")
            };
        }
        value /= 1024.0;
    }
    bytes.to_string()
}

fn verify_pack(
    hash: HashKind,
    args: &VerifyPack,
    directory: &Path,
    out: &mut impl Write,
) -> Result<u8> {
    let mut status = 0;
    for path in &args.packs {
        let shown = path.with_extension("pack");
        let records = match verify_local_pack(&directory.join(path), hash) {
            Ok(records) => records,
            Err(error) => {
                let mut err = crate::runner::Stderr;
                writeln!(err, "error: {error}")?;
                if args.verbose || args.stat_only {
                    out.write_all(shown.as_os_str().as_encoded_bytes())?;
                    writeln!(out, ": bad")?;
                }
                status = 1;
                continue;
            }
        };
        if args.stat_only {
            report_histogram(records.chain_counts(), out)?;
        } else if args.verbose {
            report_records(records.records(), true, out)?;
            out.write_all(shown.as_os_str().as_encoded_bytes())?;
            writeln!(out, ": ok")?;
        }
    }
    Ok(status)
}

fn report_records(
    records: impl Iterator<Item = std::result::Result<VerifiedRecord, Error>>,
    verbose: bool,
    out: &mut impl Write,
) -> Result<()> {
    let mut histogram = BTreeMap::new();
    let mut out = std::io::BufWriter::with_capacity(128 * 1024, out);
    for row in records {
        let row = row?;
        let depth = row.delta.map_or(0, |(_, depth)| depth);
        *histogram.entry(depth).or_insert(0usize) += 1;
        if verbose {
            write!(
                out,
                "{} {:<6} {} {} {}",
                row.id,
                row.kind.as_str(),
                row.size,
                row.packed_size,
                row.offset
            )?;
            if let Some((base, depth)) = row.delta {
                write!(out, " {depth} {base}")?;
            }
            writeln!(out)?;
        }
    }
    report_histogram(histogram, &mut out)?;
    out.flush()?;
    Ok(())
}

fn report_histogram(mut histogram: BTreeMap<u8, usize>, out: &mut impl Write) -> Result<()> {
    if let Some(full) = histogram.remove(&0) {
        writeln!(out, "non delta: {full} object{}", plural(full))?;
    }
    for (depth, count) in histogram {
        writeln!(
            out,
            "chain length = {depth}: {count} object{}",
            plural(count)
        )?;
    }
    Ok(())
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}
