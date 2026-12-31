use std::{borrow::Cow, ffi::OsString, io::Write, path::Path};

use clap::{Args, Subcommand};
use rgit_core::{FileSelection, Repository, TreeSelection};

use crate::{Command, Result, os_bytes, repo_relative, worktree_prefix, write_entry_path};

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum ListingCommand {
    /// List references and their object IDs.
    ShowRef(Box<ShowRefArgs>),
    /// List paths in the index and working tree.
    LsFiles(Box<LsFilesArgs>),
    /// List entries from a tree.
    LsTree(Box<LsTreeArgs>),
}

#[derive(Args)]
#[command(args_override_self = true)]
pub(crate) struct ShowRefArgs {
    #[arg(long, visible_alias = "branches")]
    heads: bool,
    #[arg(long)]
    head: bool,
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="")]
    exclude_existing: Option<OsString>,
    #[arg(long)]
    tags: bool,
    #[arg(long)]
    verify: bool,
    #[arg(long, conflicts_with_all = ["heads", "tags", "hash", "abbrev", "dereference", "quiet"], num_args = 1)]
    exists: Option<OsString>,
    #[arg(short = 's', long)]
    hash: bool,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "auto", overrides_with = "no_abbrev")]
    abbrev: Option<String>,
    #[command(flatten)]
    no_abbrev: crate::shared_args::NoAbbrevArg,
    #[arg(short = 'd', long)]
    dereference: bool,
    #[arg(short, long)]
    quiet: bool,
    names: Vec<OsString>,
}

// Flattened groups keep each generated clap builder frame small: x86_64
// debug frames grow by several KiB per argument, and the parser stack tests
// run on 256 KiB threads.
#[derive(Args, Default)]
pub(crate) struct LsFilesArgs {
    #[command(flatten)]
    selection: LsFilesSelection,
    #[command(flatten)]
    filters: LsFilesFilters,
    #[command(flatten)]
    exclusion: LsFilesExclusion,
    #[command(flatten)]
    output: LsFilesOutput,
}

impl LsFilesArgs {
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<Self> {
        let mut args = Self::default();
        let mut literal = false;
        for arg in rest {
            if literal {
                args.filters.paths.push(arg.clone());
                continue;
            }
            let s = arg.to_str()?;
            if s == "--" {
                literal = true;
                continue;
            }
            if s.is_empty() || s == "-" {
                return None;
            }
            if !s.starts_with('-') {
                args.filters.paths.push(arg.clone());
                continue;
            }
            match s {
                "-c" | "--cached" => args.selection.cached = true,
                "-s" | "--stage" => args.filters.stage = true,
                "-u" | "--unmerged" => args.filters.unmerged = true,
                "-o" | "--others" => args.filters.others = true,
                "-i" | "--ignored" => args.filters.ignored = true,
                "-m" | "--modified" => args.filters.modified = true,
                "-d" | "--deleted" => args.filters.deleted = true,
                "-k" | "--killed" => args.filters.killed = true,
                "-t" => args.output.tags = true,
                "-v" => args.output.lowercase_tags = true,
                "-z" => args.output.nul = true,
                "--full-name" => args.output.full_name = true,
                "--deduplicate" => args.selection.deduplicate = true,
                "--exclude-standard" => args.exclusion.exclude_standard = true,
                "--directory" => args.exclusion.show_directory = true,
                "--no-empty-directory" => args.exclusion.no_empty_directory = true,
                "--error-unmatch" => args.selection.error_unmatch = true,
                "--sparse" => args.filters.sparse = true,
                "--eol" => args.output.eol = true,
                "--no-abbrev" => {
                    args.output.no_abbrev.no_abbrev = true;
                    args.output.abbrev = None;
                }
                _ => return None,
            }
        }
        Some(args)
    }
}

#[derive(Args, Default)]
#[group(skip)]
struct LsFilesSelection {
    #[arg(long)]
    with_tree: Option<OsString>,
    #[arg(long)]
    error_unmatch: bool,
    #[arg(long)]
    resolve_undo: bool,
    #[arg(long)]
    deduplicate: bool,
    #[arg(long)]
    debug: bool,
    #[arg(long)]
    format: Option<String>,
    #[arg(long)]
    recurse_submodules: bool,
    #[arg(short, long)]
    cached: bool,
}

#[derive(Args, Default)]
#[group(skip)]
struct LsFilesFilters {
    #[arg(short, long)]
    others: bool,
    #[arg(short, long)]
    ignored: bool,
    #[arg(short, long)]
    modified: bool,
    #[arg(short, long)]
    deleted: bool,
    #[arg(short, long)]
    stage: bool,
    #[arg(short, long)]
    unmerged: bool,
    #[arg(short, long)]
    killed: bool,
    #[arg(long)]
    sparse: bool,
    paths: Vec<OsString>,
}

#[derive(Args, Default)]
#[group(skip)]
pub(crate) struct LsFilesExclusion {
    #[arg(long)]
    exclude_per_directory: Option<OsString>,
    #[arg(long)]
    exclude_standard: bool,
    #[arg(short = 'x', long = "exclude", value_name = "PATTERN")]
    excludes: Vec<OsString>,
    #[arg(short = 'X', long = "exclude-from", value_name = "FILE")]
    exclude_from: Vec<OsString>,
    #[arg(long = "directory")]
    show_directory: bool,
    #[arg(long)]
    no_empty_directory: bool,
}

#[derive(Args, Default)]
#[group(skip)]
pub(crate) struct LsFilesOutput {
    /// Prefix each path with its status tag.
    #[arg(short = 't')]
    tags: bool,
    /// Like -t, with lowercase tags for assume-unchanged entries.
    #[arg(short = 'v')]
    lowercase_tags: bool,
    #[arg(long)]
    full_name: bool,
    #[arg(long, value_name = "N", num_args = 0..=1, require_equals = true, default_missing_value = "auto", overrides_with = "no_abbrev")]
    abbrev: Option<String>,
    #[command(flatten)]
    no_abbrev: crate::shared_args::NoAbbrevArg,
    #[arg(long)]
    eol: bool,
    #[arg(short = 'z')]
    nul: bool,
}

#[derive(Args)]
pub(crate) struct LsTreeArgs {
    #[arg(short = 'r')]
    recursive: bool,
    #[arg(short = 'd')]
    directories_only: bool,
    #[arg(short = 't')]
    include_directories: bool,
    #[arg(short, long, group = "tree_output")]
    long: bool,
    #[arg(long, group = "tree_output")]
    name_only: bool,
    #[arg(long, group = "tree_output")]
    name_status: bool,
    #[arg(long, group = "tree_output")]
    object_only: bool,
    #[arg(long, group = "tree_output")]
    format: Option<String>,
    #[arg(long, value_name = "N", num_args = 0..=1, require_equals = true, overrides_with = "no_abbrev")]
    abbrev: Option<Option<usize>>,
    #[command(flatten)]
    no_abbrev: crate::shared_args::NoAbbrevArg,
    #[arg(long)]
    full_name: bool,
    #[arg(long)]
    full_tree: bool,
    #[arg(short = 'z')]
    nul: bool,
    revision: OsString,
    paths: Vec<OsString>,
}

#[derive(Args, Default)]
pub(crate) struct AddArgs {
    #[command(flatten)]
    pub mode: AddMode,
    #[command(flatten)]
    pub options: Box<AddOptions>,
    #[command(flatten)]
    pub file: crate::PathspecFile,
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    pub paths: Vec<OsString>,
}

impl AddArgs {
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<Self> {
        let mut args = Self::default();
        let mut literal = false;
        for arg in rest {
            if literal {
                args.paths.push(arg.clone());
                continue;
            }
            let s = arg.to_str()?;
            if s == "--" {
                literal = true;
                continue;
            }
            if s.is_empty() || s == "-" {
                return None;
            }
            if !s.starts_with('-') {
                args.paths.push(arg.clone());
                continue;
            }
            match s {
                "-A" | "--all" => {
                    if args.mode.update {
                        return None;
                    }
                    args.mode.all = true;
                }
                "-u" | "--update" => {
                    if args.mode.all {
                        return None;
                    }
                    args.mode.update = true;
                }
                "-f" | "--force" => args.mode.force = true,
                "-n" | "--dry-run" => args.dry_run = true,
                "-v" | "--verbose" => args.options.verbose = true,
                "-N" | "--intent-to-add" => args.mode.intent_to_add = true,
                "--sparse" => args.options.sparse = true,
                _ => return None,
            }
        }
        Some(args)
    }
}

#[derive(Args, Default)]
#[group(skip)]
pub(crate) struct AddMode {
    #[arg(short = 'N', long, conflicts_with_all = ["patch", "renormalize"])]
    pub intent_to_add: bool,
    #[arg(long)]
    pub no_warn_embedded_repo: bool,
    #[arg(short, long, overrides_with = "no_patch", conflicts_with_all = ["update", "all", "force"])]
    pub patch: bool,
    #[command(flatten)]
    pub no_patch: crate::shared_args::NoPatchToggleArg,
    #[arg(short, long, conflicts_with_all=["update","all","force","intent_to_add","dry_run","renormalize","chmod","resolved"])]
    pub interactive: bool,
    #[arg(short = 'u', long, conflicts_with = "all")]
    pub update: bool,
    #[arg(short = 'A', long)]
    pub all: bool,
    #[arg(short, long)]
    pub force: bool,
}

#[derive(Args, Default)]
#[group(skip)]
pub(crate) struct AddOptions {
    /// Restage tracked files through the current clean conversion (implies
    /// `-u`).
    #[arg(long, conflicts_with = "patch")]
    pub renormalize: bool,
    #[arg(long, value_parser=["+x", "-x"], allow_hyphen_values=true, conflicts_with="patch")]
    pub chmod: Option<String>,
    #[arg(long, conflicts_with_all=["patch","all","update","intent_to_add","renormalize"])]
    pub resolved: bool,
    #[arg(short, long)]
    pub verbose: bool,
    #[arg(long, overrides_with = "no_ignore_errors", conflicts_with = "patch")]
    pub ignore_errors: bool,
    #[arg(long, overrides_with = "ignore_errors")]
    pub no_ignore_errors: bool,
    /// Allow updating index entries outside the sparse-checkout cone.
    #[arg(long)]
    pub sparse: bool,
}

pub(crate) fn run(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let Command::Listing(command) = command else {
        return Ok(None);
    };
    let repo = Repository::discover_history(directory)?;
    if !matches!(command, ListingCommand::ShowRef(_)) {
        let settings = repo.config_stack(directory, None, true, overrides)?;
        crate::configure_quoting(&settings)?;
    }
    // Listings can run to millions of lines; write them in large blocks
    // rather than one system call per line.
    let out = &mut std::io::BufWriter::with_capacity(64 * 1024, out);
    let code = match command {
        ListingCommand::ShowRef(args) => show_ref(&repo, args, out)?,
        ListingCommand::LsFiles(args) => ls_files(&repo, directory, args, out)?,
        ListingCommand::LsTree(args) => ls_tree(&repo, directory, overrides, args, out)?,
    };
    out.flush()?;
    Ok(Some(code))
}

fn tree_abbrev(value: &[u8]) -> Result<usize> {
    if value.eq_ignore_ascii_case(b"auto") {
        return Ok(7);
    }
    if [b"no".as_slice(), b"off", b"false"]
        .iter()
        .any(|word| value.eq_ignore_ascii_case(word))
    {
        return Ok(usize::MAX);
    }
    let length = std::str::from_utf8(value)?.parse()?;
    if !(4..=64).contains(&length) {
        return Err("core.abbrev length out of range".into());
    }
    Ok(length)
}

fn ls_tree(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    args: &LsTreeArgs,
    out: &mut impl Write,
) -> Result<u8> {
    const DEFAULT: &str = "%(objectmode) %(objecttype) %(objectname)%x09%(path)";
    const LONG: &str = "%(objectmode) %(objecttype) %(objectname) %(objectsize:padded)%x09%(path)";
    let format = match &args.format {
        Some(format) => format.as_str(),
        None if args.name_only || args.name_status => "%(path)",
        None if args.object_only => "%(objectname)",
        None if args.long => LONG,
        None => DEFAULT,
    };
    // Git's built-in templates write raw paths with -z. A path atom in
    // a custom template stays quoted even with a NUL record terminator.
    let raw_path = args.nul && matches!(format, DEFAULT | LONG | "%(path)");
    let fields = parse_listing_format(format, true)?;
    let prefix = if args.full_tree {
        Vec::new()
    } else {
        prefix(repo, directory)?
    };
    let paths = if args.paths.is_empty() {
        listing_paths(&prefix, &args.paths)?
    } else {
        let mut paths = crate::literal_pathspec_arguments(repo, &prefix, &args.paths)?;
        for (path, raw) in paths.iter_mut().zip(&args.paths) {
            // A final dot or parent component selects directory contents.
            let raw = os_bytes(raw)?;
            let last = raw
                .rsplit(|&b| b == b'/' || cfg!(windows) && b == b'\\')
                .next();
            if path != b"." && !path.ends_with(b"/") && matches!(last, Some(b"" | b"." | b"..")) {
                path.push(b'/');
            }
        }
        paths
    };
    let output_prefix = if args.full_name { &[][..] } else { &prefix };
    let settings = repo.config_stack(directory, None, true, overrides)?;
    let depth = crate::external_git::setting(&settings, b"core", None, b"maxtreedepth")
        .map(|setting| setting.entry.value.as_deref().unwrap_or_default());
    let configured_abbrev = crate::external_git::setting(&settings, b"core", None, b"abbrev")
        .map(|setting| setting.entry.value.as_deref().unwrap_or_default())
        .map(tree_abbrev)
        .transpose()?;
    // Reuse the prefix lookup session across rows. A gitlink may point
    // outside the local object database, just like an unstaged diff ID.
    let mut abbreviations = if args.no_abbrev.no_abbrev {
        None
    } else {
        match args.abbrev {
            None | Some(Some(0)) => None,
            Some(length) => Some(repo.abbreviations(length.or(configured_abbrev))?),
        }
    };
    let walk = repo.list_tree_with_depth(
        os_bytes(&args.revision)?,
        &TreeSelection {
            recursive: args.recursive,
            directories_only: args.directories_only,
            include_directories: args.include_directories,
            long: fields
                .iter()
                .any(|field| matches!(field, FileField::Size(_))),
        },
        &paths,
        depth,
    )?;
    // Resolve large sets of prefixes in pack-index order. The session
    // retains the results while output stays in tree order.
    if let Some(session) = &mut abbreviations
        && walk.rows.len() >= 4096
        && fields.iter().any(|field| matches!(field, FileField::Name))
    {
        let mut ids: Vec<_> = walk.rows.iter().map(|row| row.id).collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            session.diff_id(id)?;
        }
    }
    for row in walk.rows {
        for field in &fields {
            match field {
                FileField::Bytes(bytes) => out.write_all(bytes)?,
                FileField::Mode => write!(out, "{:06o}", row.mode)?,
                FileField::Type => out.write_all(row.kind.as_str().as_bytes())?,
                FileField::Name => match &mut abbreviations {
                    Some(session) => out.write_all(session.diff_id(row.id)?.as_bytes())?,
                    None => write!(out, "{}", row.id)?,
                },
                FileField::Size(padded) => {
                    let size = match row.size {
                        Some(size) => size.to_string(),
                        None if row.kind != rgit_core::ObjectKind::Blob => "-".to_owned(),
                        None if format == LONG => "BAD".to_owned(),
                        None => {
                            return Err(rgit_core::Error::MissingObject(row.id).into());
                        }
                    };
                    write!(out, "{size:>width$}", width = if *padded { 7 } else { 0 })?;
                }
                FileField::Path => {
                    let path = relative(output_prefix, &row.path);
                    crate::write_quoted_path(
                        out,
                        if path.is_empty() { b"./" } else { &path },
                        raw_path,
                        false,
                    )?;
                }
                FileField::Stage
                | FileField::IndexEol
                | FileField::WorktreeEol
                | FileField::Attributes => {
                    unreachable!("ls-files-only fields are rejected while parsing")
                }
            }
        }
        out.write_all(&[if args.nul { 0 } else { b'\n' }])?;
    }
    if walk.depth_exceeded {
        diagnostic!("error: exceeded maximum allowed tree depth");
        return Ok(1);
    }
    Ok(0)
}

fn ls_files(
    repo: &Repository,
    directory: &Path,
    args: &LsFilesArgs,
    out: &mut impl Write,
) -> Result<u8> {
    let prefix = prefix(repo, directory)?;
    let paths = if args.filters.paths.is_empty() {
        listing_paths(&prefix, &args.filters.paths)?
    } else {
        crate::cwd_pathspec_arguments(repo, &prefix, &args.filters.paths)?
    };
    let exclude_files = args
        .exclusion
        .exclude_from
        .iter()
        .map(|file| std::fs::read(directory.join(file)))
        .collect::<std::io::Result<Vec<_>>>()?;
    let excludes = args
        .exclusion
        .excludes
        .iter()
        .map(|pattern| os_bytes(pattern).map(|bytes| bytes.to_vec()))
        .collect::<Result<Vec<_>>>()?;
    let tagged = args.output.tags || args.output.lowercase_tags;
    if args.selection.format.is_some()
        && (args.filters.stage
            || args.filters.others
            || args.filters.killed
            || tagged
            || args.selection.resolve_undo
            || args.selection.deduplicate
            || args.output.eol)
    {
        diagnostic!("error: incompatible ls-files output options with --format");
        return Ok(129);
    }
    let format = args
        .selection
        .format
        .as_deref()
        .map(|fmt| parse_listing_format(fmt, false))
        .transpose()?;
    let shown_prefix: &[u8] = if args.output.full_name { &[] } else { &prefix };
    let no_abbrev = args.output.no_abbrev.no_abbrev || args.output.abbrev.is_none();
    if args.filters.others
        && args.exclusion.exclude_standard
        && prefix.is_empty()
        && args.filters.paths.is_empty()
        && !args.filters.ignored
        && !args.filters.modified
        && !args.filters.deleted
        && !args.filters.killed
        && !args.filters.stage
        && !args.filters.unmerged
        && !args.filters.sparse
        && !args.selection.cached
        && !args.selection.debug
        && !args.selection.resolve_undo
        && !args.selection.recurse_submodules
        && args.selection.with_tree.is_none()
        && !args.output.eol
        && !args.exclusion.show_directory
        && args.exclusion.exclude_per_directory.is_none()
        && excludes.is_empty()
        && exclude_files.is_empty()
    {
        for path in repo.list_others_standard()? {
            if tagged {
                out.write_all(b"? ")?;
            }
            write_entry_path(out, &path, args.output.nul, false)?;
        }
        return Ok(0);
    }
    let streaming_cached = format.is_none()
        && no_abbrev
        && args.filters.paths.is_empty()
        && !args.filters.others
        && !args.filters.modified
        && !args.filters.deleted
        && !args.filters.ignored
        && !args.filters.killed
        && !args.selection.debug
        && !args.selection.resolve_undo
        && !args.selection.recurse_submodules
        && !args.filters.sparse
        && !args.output.eol
        && args.selection.with_tree.is_none();
    if streaming_cached {
        let unmerged_only = args.filters.unmerged;
        let show_stage = args.filters.stage || unmerged_only;
        let deduplicate = args.selection.deduplicate && !(tagged || show_stage);
        let dir_prefix = (!prefix.is_empty()).then(|| [prefix.as_slice(), b"/"].concat());
        let mut previous: Vec<u8> = Vec::new();
        let mut has_prev = false;
        let mut io_err: Option<Box<dyn std::error::Error>> = None;
        let streamed =
            repo.visit_cached_index(|path, mode, id, stage, assume_unchanged, skip_worktree| {
                if io_err.is_some() {
                    return Ok(());
                }
                if unmerged_only && stage == 0 {
                    return Ok(());
                }
                if let Some(dir) = &dir_prefix
                    && !path.starts_with(dir)
                {
                    return Ok(());
                }
                if deduplicate {
                    if has_prev && previous.as_slice() == path {
                        return Ok(());
                    }
                    previous.clear();
                    previous.extend_from_slice(path);
                    has_prev = true;
                }
                let res = (|| -> Result<()> {
                    if tagged {
                        let base = if stage != 0 {
                            b'M'
                        } else if skip_worktree {
                            b'S'
                        } else {
                            b'H'
                        };
                        let tag = if args.output.lowercase_tags && assume_unchanged {
                            base.to_ascii_lowercase()
                        } else {
                            base
                        };
                        out.write_all(&[tag, b' '])?;
                    }
                    if show_stage {
                        write_stage_prefix(out, mode, id, stage)?;
                    }
                    let shown = relative_cow(shown_prefix, path);
                    write_entry_path(out, &shown, args.output.nul, false)
                })();
                if let Err(err) = res {
                    io_err = Some(err);
                }
                Ok(())
            })?;
        if let Some(err) = io_err {
            return Err(err);
        }
        if streamed {
            return Ok(0);
        }
    }
    let needs_eol = format.as_ref().is_some_and(|parts| {
        parts.iter().any(|p| {
            matches!(
                p,
                FileField::IndexEol | FileField::WorktreeEol | FileField::Attributes
            )
        })
    });
    let mut reader = format
        .as_ref()
        .is_some_and(|parts| parts.iter().any(|p| matches!(p, FileField::Size(_))))
        .then(|| rgit_core::plumbing::ObjectReader::new(repo))
        .transpose()?;
    let rows = repo.list_files(
        &FileSelection {
            error_unmatch: args.selection.error_unmatch && !args.filters.paths.is_empty(),
            debug: args.selection.debug,
            resolve_undo: args.selection.resolve_undo,
            with_tree: args
                .selection
                .with_tree
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map(|b| b.to_vec()),
            exclude_per_directory: args
                .exclusion
                .exclude_per_directory
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map(|b| b.to_vec()),
            recurse_submodules: args.selection.recurse_submodules,
            cached: args.selection.cached,
            others: args.filters.others,
            ignored: args.filters.ignored,
            modified: args.filters.modified,
            deleted: args.filters.deleted,
            stage: args.filters.stage,
            sparse: args.filters.sparse && prefix.is_empty(),
            unmerged: args.filters.unmerged,
            exclude_standard: args.exclusion.exclude_standard,
            killed: args.filters.killed,
            directory: args.exclusion.show_directory,
            no_empty_directory: args.exclusion.no_empty_directory,
            excludes,
            exclude_files,
            eol: args.output.eol || needs_eol,
        },
        &paths,
    )?;
    let eol = |out: &mut dyn Write, info: Option<&rgit_core::LineEndings>| -> Result<()> {
        if let Some(info) = info {
            write!(out, "i/{:<5} w/{:<5} attr/", info.index, info.worktree)?;
            out.write_all(&info.attributes)?;
            let pad = 17usize.saturating_sub(info.attributes.len());
            out.write_all(&b" ".repeat(pad))?;
            out.write_all(b"\t")?;
        }
        Ok(())
    };
    for (index, path) in rows.others.iter().enumerate() {
        if tagged {
            out.write_all(b"? ")?;
        }
        eol(out, rows.others_eol.get(index))?;
        write_entry_path(out, &relative(shown_prefix, path), args.output.nul, false)?;
    }
    for path in &rows.killed {
        if tagged {
            out.write_all(b"K ")?;
        }
        write_entry_path(out, &relative(shown_prefix, path), args.output.nul, false)?;
    }
    let mut listing_ids = ListingIds::new(
        repo,
        (!args.output.no_abbrev.no_abbrev)
            .then_some(args.output.abbrev.as_deref())
            .flatten(),
    );
    let deduplicate = args.selection.deduplicate
        && !(tagged || args.filters.stage || args.filters.unmerged || args.selection.resolve_undo);
    let mut previous = None;
    for (index, row) in rows.index.iter().enumerate() {
        if deduplicate && previous == Some(&row.path) {
            continue;
        }
        previous = Some(&row.path);
        let path = relative(shown_prefix, &row.path);
        if tagged {
            let tag = rows.tags.get(index).copied().unwrap_or(b'H');
            let tag = if args.output.lowercase_tags && row.assume_unchanged {
                tag.to_ascii_lowercase()
            } else {
                tag
            };
            out.write_all(&[tag, b' '])?;
        }
        let undo = rows.tags.get(index) == Some(&b'U');
        if let Some(fields) = &format {
            for field in fields {
                let info = || {
                    rows.index_eol
                        .get(index)
                        .ok_or("missing ls-files line endings")
                };
                match field {
                    FileField::Bytes(bytes) => out.write_all(bytes)?,
                    FileField::Mode => write!(out, "{:06o}", row.mode)?,
                    FileField::Name => write!(out, "{}", listing_ids.format(row.id)?)?,
                    FileField::Stage => write!(out, "{}", row.stage)?,
                    FileField::Type => out.write_all(match row.mode {
                        0o160000 => b"commit",
                        0o040000 => b"tree",
                        _ => b"blob",
                    })?,
                    FileField::Size(padded) => {
                        let size = if matches!(row.mode, 0o160000 | 0o040000) {
                            "-".to_owned()
                        } else {
                            reader
                                .as_mut()
                                .ok_or("missing object reader")?
                                .by_id(row.id)?
                                .data
                                .len()
                                .to_string()
                        };
                        write!(out, "{size:>width$}", width = if *padded { 7 } else { 0 })?;
                    }
                    FileField::Path => {
                        crate::write_quoted_path(out, &path, args.output.nul, false)?
                    }
                    FileField::IndexEol => out.write_all(info()?.index.as_bytes())?,
                    FileField::WorktreeEol => out.write_all(info()?.worktree.as_bytes())?,
                    FileField::Attributes => out.write_all(&info()?.attributes)?,
                }
            }
            out.write_all(if args.output.nul { b"\0" } else { b"\n" })?;
        } else {
            if args.filters.stage || args.filters.unmerged || undo {
                let id = listing_ids.format(row.id)?;
                write!(out, "{:06o} {} {}\t", row.mode, id, row.stage)?;
            }
            eol(out, rows.index_eol.get(index))?;
            write_entry_path(out, &path, args.output.nul, false)?;
        }
        if args.selection.debug && !undo {
            let [cs, cn, ms, mn, dev, ino, _, uid, gid, size] = rows
                .stats
                .get(&(row.path.clone(), row.stage))
                .copied()
                .unwrap_or_default();
            let flags = row.stage << 12
                | u32::from(row.assume_unchanged) << 15
                | u32::from(row.skip_worktree || row.intent_to_add) << 14
                | u32::from(row.skip_worktree) << 30
                | u32::from(row.intent_to_add) << 29;
            writeln!(
                out,
                "  ctime: {cs}:{cn}\n  mtime: {ms}:{mn}\n  dev: {dev}\tino: {ino}\n  uid: {uid}\tgid: {gid}\n  size: {size}\tflags: {flags:x}"
            )?;
        }
    }
    if !rows.unmatched.is_empty() {
        let mut err = crate::runner::Stderr;
        for i in rows.unmatched {
            err.write_all(b"error: pathspec '")?;
            err.write_all(os_bytes(&args.filters.paths[i])?)?;
            writeln!(err, "' did not match any file(s) known to git")?;
        }
        writeln!(err, "Did you forget to 'git add'?")?;
        return Ok(1);
    }
    Ok(0)
}

/// Lazily initialized command-local abbreviation cache for multi-row listings.
struct ListingIds<'a> {
    repo: &'a Repository,
    abbrev: Option<&'a str>,
    view: Option<Option<rgit_core::log_show::Abbreviations>>,
}

impl<'a> ListingIds<'a> {
    fn new(repo: &'a Repository, abbrev: Option<&'a str>) -> Self {
        Self {
            repo,
            abbrev,
            view: None,
        }
    }

    fn format(&mut self, id: rgit_core::ObjectId) -> Result<String> {
        let Some(abbrev) = self.abbrev else {
            return Ok(id.to_string());
        };
        let view = match &mut self.view {
            Some(view) => view,
            None => {
                let created = if abbrev == "auto" {
                    Some(self.repo.abbreviations(None)?)
                } else {
                    let length = abbrev
                        .parse::<usize>()
                        .map_err(|error| rgit_core::Error::Other(Box::new(error)))?;
                    let hex_len = self.repo.object_hash().byte_len() * 2;
                    if length == 0 || length >= hex_len {
                        None
                    } else {
                        Some(self.repo.abbreviations(Some(length.max(4)))?)
                    }
                };
                self.view.insert(created)
            }
        };
        match view {
            Some(abbreviations) => Ok(abbreviations.abbreviate(id)?),
            None => Ok(id.to_string()),
        }
    }
}

enum FileField {
    Bytes(Vec<u8>),
    Mode,
    Name,
    Type,
    Size(bool),
    Stage,
    Path,
    IndexEol,
    WorktreeEol,
    Attributes,
}

fn parse_listing_format(mut input: &str, tree: bool) -> Result<Vec<FileField>> {
    let command = if tree { "ls-tree" } else { "ls-files" };
    let mut fields = Vec::new();
    while !input.is_empty() {
        if let Some(rest) = input.strip_prefix("%(") {
            let (atom, tail) = rest
                .split_once(')')
                .ok_or_else(|| format!("unterminated {command} format"))?;
            fields.push(match atom {
                "objectmode" => FileField::Mode,
                "objectname" => FileField::Name,
                "objecttype" => FileField::Type,
                "objectsize" => FileField::Size(false),
                "objectsize:padded" => FileField::Size(true),
                "stage" if !tree => FileField::Stage,
                "path" => FileField::Path,
                "eolinfo:index" if !tree => FileField::IndexEol,
                "eolinfo:worktree" if !tree => FileField::WorktreeEol,
                "eolattr" if !tree => FileField::Attributes,
                _ => return Err(format!("bad {command} format: %({atom})").into()),
            });
            input = tail;
        } else if let Some(tail) = input.strip_prefix("%%") {
            fields.push(FileField::Bytes(vec![b'%']));
            input = tail;
        } else if let Some(tail) = input.strip_prefix("%x")
            && let Some(byte) = tail
                .get(..2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        {
            fields.push(FileField::Bytes(vec![byte]));
            input = &tail[2..];
        } else if tree && input.starts_with('%') {
            return Err(format!("bad ls-tree format: {input}").into());
        } else {
            let end = input
                .char_indices()
                .skip(1)
                .find(|(_, c)| *c == '%')
                .map_or(input.len(), |(i, _)| i);
            fields.push(FileField::Bytes(input.as_bytes()[..end].to_vec()));
            input = &input[end..];
        }
    }
    Ok(fields)
}

pub(crate) fn ref_exists(repo: &Repository, name: &OsString) -> Result<u8> {
    match repo.reference_exists(os_bytes(name)?) {
        Ok(true) => Ok(0),
        Ok(false) => {
            diagnostic!("error: reference does not exist");
            Ok(2)
        }
        Err(error) => {
            diagnostic!("error: failed to look up reference: {error}");
            Ok(1)
        }
    }
}

fn show_ref(repo: &Repository, args: &ShowRefArgs, out: &mut impl Write) -> Result<u8> {
    if let Some(prefix) = &args.exclude_existing {
        use std::io::BufRead;
        if args.verify || args.exists.is_some() {
            return Err("--exclude-existing is incompatible with --exists or --verify".into());
        }
        let prefix: &[u8] = os_bytes(prefix)?.as_ref();
        let names: std::collections::HashSet<_> = repo
            .references()?
            .into_iter()
            .map(|reference| reference.name)
            .collect();
        for line in crate::runner::stdin().split(b'\n') {
            let line = line?;
            let line = line.strip_suffix(b"^{}").unwrap_or(&line);
            let name = line
                .rsplit(u8::is_ascii_whitespace)
                .next()
                .unwrap_or_default();
            if !name.starts_with(prefix) {
                continue;
            }
            if rgit_core::ref_validation::ref_name(name, false, false, false).is_none() {
                diagnostic!("warning: ref '{}' ignored", rgit_core::BStr::new(name));
            } else if !names.contains(name) {
                out.write_all(line)?;
                writeln!(out)?;
            }
        }
        return Ok(0);
    }
    if let Some(name) = &args.exists {
        if args.verify {
            return Err("--exists is incompatible with --verify".into());
        }
        if !args.names.is_empty() {
            return Err("show-ref --exists accepts one reference name".into());
        }
        return ref_exists(repo, name);
    }
    if args.verify && args.names.is_empty() {
        return Err("--verify requires a reference".into());
    }
    let names = args
        .names
        .iter()
        .map(|name| os_bytes(name).map(|bytes| bytes.to_vec()))
        .collect::<Result<Vec<_>>>()?;
    let refs = match repo.show_references(
        &names,
        args.verify,
        args.heads,
        args.tags,
        args.dereference,
        args.head,
    ) {
        Err(rgit_core::Error::Store(error))
            if args.verify
                && args.quiet
                && matches!(
                    *error,
                    rgit_core::store::Error::MissingRef(_) | rgit_core::store::Error::InvalidRef(_)
                ) =>
        {
            return Ok(1);
        }
        result => result?,
    };
    let mut listing_ids = ListingIds::new(
        repo,
        (!args.no_abbrev.no_abbrev)
            .then_some(args.abbrev.as_deref())
            .flatten(),
    );
    if !args.quiet {
        for (reference, peeled) in &refs {
            write!(out, "{}", listing_ids.format(reference.id)?)?;
            if !args.hash {
                out.write_all(b" ")?;
                out.write_all(&reference.name)?;
            }
            writeln!(out)?;
            if let Some(id) = peeled {
                write!(out, "{} ", listing_ids.format(*id)?)?;
                out.write_all(&reference.name)?;
                out.write_all(b"^{}\n")?;
            }
        }
    }
    Ok(u8::from(refs.is_empty()))
}

pub(crate) fn prefix(repo: &Repository, dir: &Path) -> Result<Vec<u8>> {
    if repo.work_dir().is_some() {
        worktree_prefix(repo, dir)
    } else {
        Ok(Vec::new())
    }
}

pub(crate) fn path_arguments(prefix: &[u8], paths: &[OsString]) -> Result<Vec<Vec<u8>>> {
    paths
        .iter()
        .map(|part| repo_relative(prefix, os_bytes(part)?))
        .collect()
}

fn listing_paths(prefix: &[u8], paths: &[OsString]) -> Result<Vec<Vec<u8>>> {
    if paths.is_empty() && !prefix.is_empty() {
        Ok(vec![[prefix, b"/"].concat()])
    } else {
        path_arguments(prefix, paths)
    }
}

fn write_stage_prefix(
    out: &mut impl Write,
    mode: u32,
    id: rgit_core::ObjectId,
    stage: u8,
) -> Result<()> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 6 + 1 + 64 + 1 + 1 + 1];
    let mut pos = 0;
    for shift in (0..6).rev() {
        buf[pos] = b'0' + ((mode >> (shift * 3)) & 7) as u8;
        pos += 1;
    }
    buf[pos] = b' ';
    pos += 1;
    for &byte in id.as_bytes() {
        buf[pos] = HEX[usize::from(byte >> 4)];
        buf[pos + 1] = HEX[usize::from(byte & 0x0f)];
        pos += 2;
    }
    buf[pos] = b' ';
    buf[pos + 1] = b'0' + stage;
    buf[pos + 2] = b'\t';
    pos += 3;
    out.write_all(&buf[..pos])?;
    Ok(())
}

pub(crate) fn relative(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    relative_cow(prefix, path).into_owned()
}

fn relative_cow<'a>(prefix: &[u8], path: &'a [u8]) -> Cow<'a, [u8]> {
    if prefix.is_empty() {
        return Cow::Borrowed(path);
    }
    if let Some(rest) = path.strip_prefix(prefix)
        && let Some(stripped) = rest.strip_prefix(b"/")
    {
        return Cow::Borrowed(stripped);
    }
    let from: Vec<_> = prefix.split(|&b| b == b'/').collect();
    let to: Vec<_> = path.split(|&b| b == b'/').collect();
    let shared = from
        .iter()
        .zip(&to)
        .take_while(|(left, right)| left == right)
        .count();
    let mut result = b"../".repeat(from.len() - shared);
    result.extend_from_slice(&to[shared..].join(&b'/'));
    Cow::Owned(result)
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[command(group(clap::ArgGroup::new("branch_action").args([
    "delete", "force_delete", "move_branch", "set_upstream_to", "unset_upstream", "show_current",
])))]
pub(crate) struct BranchArgs {
    #[command(flatten)]
    create: BranchCreateArgs,
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
    // Keep mutation flags out of the listing parser's debug stack frame.
    #[command(flatten)]
    actions: BranchActions,
    #[command(flatten)]
    listing: BranchListingArgs,
    #[command(flatten)]
    filters: crate::ref_format::RefFilterArgs,
    #[command(flatten)]
    upstream: BranchUpstreamArgs,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct BranchCreateArgs {
    #[arg(short,long,conflicts_with_all=["branch_action","list","copy","force_copy","force_move","recurse_submodules"],requires="names")]
    force: bool,
    #[arg(long,conflicts_with_all=["branch_action","copy","force_copy","force_move","list","edit_description"])]
    recurse_submodules: bool,
    #[arg(short = 't', long, num_args = 0..=1, require_equals = true, default_missing_value = "direct", conflicts_with_all = ["branch_action", "no_track", "list", "copy", "recurse_submodules"])]
    track: Option<TrackMode>,
    #[arg(long, conflicts_with = "branch_action")]
    no_track: bool,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct BranchListingArgs {
    #[arg(short = 'a', long)]
    all: bool,
    #[arg(short = 'r', long)]
    remotes: bool,
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
    #[command(flatten)]
    abbrev: crate::shared_args::AbbrevArgs,
    #[arg(long)]
    show_current: bool,
    #[arg(short = 'l', long)]
    list: bool,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct BranchUpstreamArgs {
    /// Format each listed branch with `for-each-ref` atoms.
    #[arg(long)]
    format: Option<String>,
    /// Sort and filter branches case-insensitively.
    #[arg(short = 'i', long)]
    ignore_case: bool,
    #[arg(short = 'u', long)]
    set_upstream_to: Option<OsString>,
    #[arg(long)]
    unset_upstream: bool,
    names: Vec<OsString>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct BranchActions {
    #[arg(short = 'd', long)]
    delete: bool,
    #[arg(short = 'D')]
    force_delete: bool,
    #[arg(short = 'm', long = "move")]
    move_branch: bool,
    /// Rename even if the new branch name already exists.
    #[arg(short = 'M')]
    force_move: bool,
    /// Copy a branch with its reflog and configuration.
    #[arg(short = 'c', long = "copy")]
    copy: bool,
    /// Copy even if the new branch name already exists (`-C`).
    #[arg(long = "force-copy", hide = true)]
    force_copy: bool,
    /// Edit the branch description in the configured editor.
    #[arg(long)]
    edit_description: bool,
    #[command(flatten)]
    dry_run: crate::shared_args::DryRunLongArg,
}

impl BranchArgs {
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<(bool, Self, bool)> {
        let mut args = Self::default();
        let mut quiet = false;
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            let s = arg.to_str()?;
            if s.is_empty() || s == "-" || s == "--" {
                return None;
            }
            if !s.starts_with('-') {
                args.upstream.names.push(arg.clone());
                continue;
            }
            if args.color.fast_parse_flag(s) {
                continue;
            }
            if let Some(key) = s.strip_prefix("--sort=") {
                args.filters.sort.push(key.to_owned());
                continue;
            }
            if let Some(fmt) = s.strip_prefix("--format=") {
                if args.upstream.format.is_some() {
                    return None;
                }
                args.upstream.format = Some(fmt.to_owned());
                continue;
            }
            match s {
                "--all" => {
                    if args.listing.all {
                        return None;
                    }
                    args.listing.all = true;
                }
                "--remotes" => {
                    if args.listing.remotes {
                        return None;
                    }
                    args.listing.remotes = true;
                }
                "--verbose" => {
                    args.listing.verbose = args.listing.verbose.saturating_add(1);
                }
                "--list" => {
                    if args.listing.list {
                        return None;
                    }
                    args.listing.list = true;
                }
                "--show-current" => {
                    if args.listing.show_current {
                        return None;
                    }
                    args.listing.show_current = true;
                }
                "--ignore-case" => {
                    if args.upstream.ignore_case {
                        return None;
                    }
                    args.upstream.ignore_case = true;
                }
                "--quiet" => {
                    if quiet {
                        return None;
                    }
                    quiet = true;
                }
                "--sort" => {
                    let val = iter.next()?.to_str()?;
                    args.filters.sort.push(val.to_owned());
                }
                "--format" => {
                    if args.upstream.format.is_some() {
                        return None;
                    }
                    let val = iter.next()?.to_str()?;
                    if val.starts_with('-') {
                        return None;
                    }
                    args.upstream.format = Some(val.to_owned());
                }
                _ if !s.starts_with("--") => {
                    for b in s.as_bytes()[1..].iter().copied() {
                        match b {
                            b'a' => {
                                if args.listing.all {
                                    return None;
                                }
                                args.listing.all = true;
                            }
                            b'r' => {
                                if args.listing.remotes {
                                    return None;
                                }
                                args.listing.remotes = true;
                            }
                            b'v' => {
                                args.listing.verbose = args.listing.verbose.saturating_add(1);
                            }
                            b'l' => {
                                if args.listing.list {
                                    return None;
                                }
                                args.listing.list = true;
                            }
                            b'i' => {
                                if args.upstream.ignore_case {
                                    return None;
                                }
                                args.upstream.ignore_case = true;
                            }
                            b'q' => {
                                if quiet {
                                    return None;
                                }
                                quiet = true;
                            }
                            _ => return None,
                        }
                    }
                }
                _ => return None,
            }
        }
        let show_current = args.listing.show_current;
        Some((quiet, args, show_current))
    }

    pub(crate) fn lists_branches(&self) -> bool {
        !self.listing.show_current
            && !self.actions.delete
            && !self.actions.force_delete
            && !self.actions.move_branch
            && !self.actions.force_move
            && !self.actions.copy
            && !self.actions.force_copy
            && !self.actions.edit_description
            && self.upstream.set_upstream_to.is_none()
            && !self.upstream.unset_upstream
            && (self.listing.list
                || self.upstream.names.is_empty()
                || self.listing.all
                || self.listing.remotes
                || !self.filters.merged.is_empty()
                || !self.filters.no_merged.is_empty()
                || !self.filters.contains.is_empty()
                || !self.filters.no_contains.is_empty()
                || !self.filters.points_at.is_empty())
    }
}

pub(crate) fn branch(
    args: &BranchArgs,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    use rgit_core::{
        BranchSelection,
        write::{BranchUpstreamOutcome, LocalRepository},
    };
    if args.actions.dry_run.dry_run
        && (args.actions.move_branch
            || args.actions.force_move
            || args.actions.copy
            || args.actions.force_copy
            || args.actions.edit_description
            || args.upstream.set_upstream_to.is_some()
            || args.upstream.unset_upstream)
    {
        return Err(
            "branch --dry-run does not support rename, copy, description or upstream changes"
                .into(),
        );
    }
    let names = args
        .upstream
        .names
        .iter()
        .map(|name| os_bytes(name).map(AsRef::<[u8]>::as_ref))
        .collect::<Result<Vec<_>>>()?;
    let read = || Repository::discover_history(directory);
    let local = || LocalRepository::discover_ergonomics(directory);
    let output = if args.listing.show_current {
        if !names.is_empty() {
            return Err("branch --show-current accepts no branch name".into());
        }
        if let Some(name) = read()?.current_branch()? {
            out.write_all(&name)?;
            writeln!(out)?;
        }
        0
    } else if args.upstream.set_upstream_to.is_some() || args.upstream.unset_upstream {
        if names.len() > 1 {
            return Err("branch upstream configuration accepts one branch".into());
        }
        let repo = local()?;
        let branch = names
            .first()
            .map(|name| repo.prior_branch_name(name))
            .transpose()?;
        let (branch, outcome) = repo.branch_upstream(
            branch.as_deref(),
            args.upstream
                .set_upstream_to
                .as_deref()
                .map(os_bytes)
                .transpose()?
                .map(AsRef::as_ref),
        )?;
        match outcome {
            BranchUpstreamOutcome::Set(upstream) => {
                out.write_all(b"branch '")?;
                out.write_all(&branch)?;
                out.write_all(b"' set up to track '")?;
                out.write_all(&upstream)?;
                out.write_all(b"'.\n")?;
            }
            BranchUpstreamOutcome::SelfTracking => {
                err.write_all(b"warning: not setting branch '")?;
                err.write_all(&branch)?;
                err.write_all(b"' as its own upstream\n")?;
            }
            BranchUpstreamOutcome::Unset => {}
        }
        0
    } else if args.actions.delete || args.actions.force_delete {
        if names.is_empty() {
            return Err("branch deletion requires a name".into());
        }
        if args.listing.all {
            return Err("cannot use -a with -d".into());
        }
        let repo = local()?;
        let history = read()?;
        let mut code = 0;
        for name in names {
            let name = repo.prior_branch_name(name)?;
            if args.actions.dry_run.dry_run {
                let prefix = if args.listing.remotes {
                    b"refs/remotes/".as_slice()
                } else {
                    b"refs/heads/".as_slice()
                };
                let full = [prefix, name.as_slice()].concat();
                let id = match history.resolve(rgit_core::BStr::new(&full)) {
                    Ok(id) => id,
                    Err(error) => {
                        writeln!(err, "error: {error}")?;
                        code = 1;
                        continue;
                    }
                };
                let short = if args.listing.abbrev.no_abbrev {
                    id.to_string()
                } else {
                    history.abbreviate(id)?
                };
                out.write_all(if args.listing.remotes {
                    b"Would delete remote-tracking branch "
                } else {
                    b"Would delete branch "
                })?;
                out.write_all(&name)?;
                writeln!(out, " (was {short}).")?;
                continue;
            }
            let deleted = if args.listing.remotes {
                history.delete_remote_branch(
                    &name,
                    &rgit_core::write::RefLog {
                        committer: crate::plumbing_cli::ref_committer(&history)?,
                        message: Vec::new(),
                    },
                )
            } else {
                repo.delete_branch_ergonomic(&name, args.actions.force_delete)
            };
            let id = match deleted {
                Ok(id) => id,
                Err(error) => {
                    writeln!(err, "error: {error}")?;
                    code = 1;
                    continue;
                }
            };
            let short = if args.listing.abbrev.no_abbrev {
                id.to_string()
            } else {
                history.abbreviate(id)?
            };
            out.write_all(if args.listing.remotes {
                b"Deleted remote-tracking branch "
            } else {
                b"Deleted branch "
            })?;
            out.write_all(&name)?;
            writeln!(out, " (was {short}).")?;
        }
        code
    } else if args.actions.move_branch
        || args.actions.force_move
        || args.actions.copy
        || args.actions.force_copy
    {
        let repo = local()?;
        let force = args.actions.force_move || args.actions.force_copy;
        let copy = args.actions.copy || args.actions.force_copy;
        let (old, new) = match names.as_slice() {
            [old, new] => (Some(repo.prior_branch_name(old)?), *new),
            [new] => (None, *new),
            _ if copy => return Err("branch copy requires a new name".into()),
            _ => return Err("branch rename requires a new name".into()),
        };
        if copy {
            repo.copy_branch(old.as_deref(), new, force)?;
        } else {
            repo.move_branch(old.as_deref(), new, force)?;
        }
        0
    } else if args.actions.edit_description {
        let name = match names.as_slice() {
            [name] => local()?.prior_branch_name(name)?,
            [] => read()?
                .current_branch()?
                .ok_or("cannot give description to detached HEAD")?,
            _ => return Err("cannot edit description of more than one branch".into()),
        };
        let repo = local()?;
        let full = [b"refs/heads/".as_slice(), &name].concat();
        let history = read()?;
        if history.resolve(rgit_core::BStr::new(&full)).is_err() {
            err.write_all(b"error: no branch named '")?;
            err.write_all(&name)?;
            err.write_all(b"'\n")?;
            return Ok(1);
        }
        let mut template = repo.branch_description(&name)?.unwrap_or_default();
        if !template.is_empty() && !template.ends_with(b"\n") {
            template.push(b'\n');
        }
        template.extend_from_slice(b"# Please edit the description for the branch\n#   ");
        template.extend_from_slice(&name);
        template.extend_from_slice(b"\n# Lines starting with '#' will be stripped.\n");
        let settings = crate::external_git::settings(directory, Some(&history), overrides)?;
        let edited = crate::edited_message(&crate::external_git::edit(
            &history, &settings, &template, false,
        )?);
        repo.set_branch_description(&name, &edited)?;
        0
    } else if args.lists_branches()
        && (args.upstream.format.is_some()
            || args.upstream.ignore_case
            || args.filters.needs_engine())
    {
        let locals = args.listing.all || !args.listing.remotes;
        let remotes = args.listing.all || args.listing.remotes;
        let repo = read()?;
        let color = args.upstream.format.is_none()
            && args
                .color
                .mode(b"branch", directory, Some(&repo), overrides)?
                .enabled();
        if args.upstream.format.is_none() && (args.listing.verbose > 0 || color) {
            // Keep the selection engine's order while using the ordinary
            // renderer for both colored and verbose listings.
            let mut order = Vec::new();
            crate::ref_format::run(
                &repo,
                &crate::ref_format::Listing {
                    options: None,
                    source: rgit_core::ref_format::RefSource::Branches { locals, remotes },
                    format: "%(refname)",
                    filters: &args.filters,
                    ignore_case: args.upstream.ignore_case,
                    count: None,
                    patterns: &names.iter().map(|name| name.to_vec()).collect::<Vec<_>>(),
                    directory,
                    overrides,
                },
                &mut order,
            )?;
            let rows = repo.list_branches(&BranchSelection {
                locals,
                remotes,
                patterns: &[],
                merged: None,
                contains: None,
                verbose: args.listing.verbose > 0,
            })?;
            let mut keyed: std::collections::HashMap<Vec<u8>, _> = rows
                .into_iter()
                .map(|row| {
                    let key = if row.refname == b"HEAD" {
                        row.name.clone()
                    } else {
                        row.refname.clone()
                    };
                    (key, row)
                })
                .collect();
            let selected = order
                .split(|&byte| byte == b'\n')
                .filter_map(|line| keyed.remove(line))
                .collect::<Vec<_>>();
            print_branches(&repo, args, color, selected, directory, overrides, out)?;
            out.flush()?;
            return Ok(0);
        }
        let default = if args.listing.all {
            "%(if)%(HEAD)%(then)* %(else)%(if)%(worktreepath)%(then)+ %(else)  %(end)%(end)%(if:equals=refs/remotes)%(refname:rstrip=-2)%(then)%(refname:lstrip=1)%(else)%(refname:lstrip=2)%(end)%(if)%(symref)%(then) -> %(symref:short)%(end)"
        } else {
            "%(if)%(HEAD)%(then)* %(else)%(if)%(worktreepath)%(then)+ %(else)  %(end)%(end)%(refname:lstrip=2)%(if)%(symref)%(then) -> %(symref:short)%(end)"
        };
        crate::ref_format::run(
            &repo,
            &crate::ref_format::Listing {
                options: None,
                source: rgit_core::ref_format::RefSource::Branches { locals, remotes },
                format: args.upstream.format.as_deref().unwrap_or(default),
                filters: &args.filters,
                ignore_case: args.upstream.ignore_case,
                count: None,
                patterns: &names.iter().map(|name| name.to_vec()).collect::<Vec<_>>(),
                directory,
                overrides,
            },
            out,
        )?;
        0
    } else if args.lists_branches() {
        let repo = read()?;
        let color = args
            .color
            .mode(b"branch", directory, Some(&repo), overrides)?
            .enabled();
        let merged = args
            .filters
            .merged
            .first()
            .or(args.filters.no_merged.first())
            .map(|value| os_bytes(value))
            .transpose()?
            .map(|revision| (revision, args.filters.no_merged.is_empty()));
        let options = BranchSelection {
            locals: args.listing.all || !args.listing.remotes,
            remotes: args.listing.all || args.listing.remotes,
            patterns: &names.into_iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
            merged,
            contains: args
                .filters
                .contains
                .first()
                .map(|value| os_bytes(value))
                .transpose()?,
            verbose: args.listing.verbose > 0,
        };
        let items = repo.list_branches(&options)?;
        print_branches(&repo, args, color, items, directory, overrides, out)?;
        0
    } else {
        let (name, start) = match names.as_slice() {
            [name] => (*name, b"HEAD".as_slice()),
            [name, start] => (*name, *start),
            _ => return Err("branch creation accepts one name and an optional start point".into()),
        };
        if args.actions.dry_run.dry_run {
            let _ = read()?.resolve(rgit_core::BStr::new(start))?;
            return Ok(0);
        }
        if args.create.recurse_submodules {
            Repository::discover_queries(directory)?.branch_with_submodules(name, start)?;
        } else {
            use rgit_core::write::CheckoutTracking;
            let mode = match args.create.track {
                Some(TrackMode::Direct) => CheckoutTracking::Direct,
                Some(TrackMode::Inherit) => CheckoutTracking::Inherit,
                None if args.create.no_track => CheckoutTracking::Disabled,
                None => CheckoutTracking::Auto,
            };
            if args.create.force {
                local()?.force_branch(name, start)?;
            } else if let Some(upstream) = local()?.create_tracking_branch(name, start, mode)? {
                out.write_all(b"branch '")?;
                out.write_all(name)?;
                out.write_all(b"' set up to track '")?;
                out.write_all(&upstream)?;
                out.write_all(b"'.\n")?;
            }
        }
        0
    };
    out.flush()?;
    Ok(output)
}

fn print_branches(
    repo: &Repository,
    args: &BranchArgs,
    color: bool,
    items: Vec<rgit_core::BranchListing>,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<()> {
    let settings = if color {
        crate::external_git::settings(directory, Some(repo), overrides)?
    } else {
        Vec::new()
    };
    let slot = |name: &[u8], default: &[u8]| {
        crate::external_git::setting(&settings, b"color", Some(b"branch"), name)
            .and_then(|s| s.entry.value.as_deref())
            .and_then(rgit_core::store::config_query::color)
            .unwrap_or_else(|| default.to_vec())
    };
    let current = slot(b"current", b"\x1b[32m");
    let local = slot(b"local", b"");
    let remote = slot(b"remote", b"\x1b[31m");
    let upstream = slot(b"upstream", b"\x1b[34m");
    let worktree = slot(b"worktree", b"\x1b[36m");
    let width = items
        .iter()
        .map(|row| display_width(&row.name))
        .max()
        .unwrap_or(0);
    let mut abbreviations = None;
    for row in items {
        out.write_all(if row.current {
            b"* "
        } else if row.worktree.is_some() {
            b"+ "
        } else {
            b"  "
        })?;
        if color {
            out.write_all(if row.current {
                &current
            } else if row.worktree.is_some() {
                &worktree
            } else if row.refname.starts_with(b"refs/remotes/") {
                &remote
            } else {
                &local
            })?;
        }
        out.write_all(&row.name)?;
        if args.listing.verbose > 0 {
            for _ in display_width(&row.name)..width {
                out.write_all(b" ")?;
            }
        }
        if color {
            out.write_all(b"\x1b[m")?;
        }
        if let Some(target) = row.symbolic {
            out.write_all(b" -> ")?;
            out.write_all(&target)?;
        } else if args.listing.verbose > 0 {
            let hex_len = repo.object_hash().byte_len() * 2;
            let oid_text = match args.listing.abbrev.requested(hex_len)? {
                Some(None) => row.id.to_string(),
                Some(Some(n)) => {
                    let req = (n != 0).then_some(n);
                    let view = match &mut abbreviations {
                        Some(view) => view,
                        None => abbreviations.insert(repo.abbreviations(req)?),
                    };
                    view.abbreviate(row.id)?
                }
                None => {
                    let view = match &mut abbreviations {
                        Some(view) => view,
                        None => abbreviations.insert(repo.abbreviations(None)?),
                    };
                    view.abbreviate(row.id)?
                }
            };
            write!(out, " {oid_text} ")?;
            if args.listing.verbose > 1
                && let Some(path) = &row.worktree
            {
                let path = crate::git_path_bytes(dunce::simplified(path))?;
                out.write_all(b"(")?;
                crate::terminal::paint(out, color.then_some(worktree.as_slice()), &path)?;
                out.write_all(b") ")?;
            }
            if let Some(tracking) = row.tracking {
                let detail = match tracking.counts {
                    Some((0, 0)) => String::new(),
                    Some((ahead, 0)) => format!("ahead {ahead}"),
                    Some((0, behind)) => format!("behind {behind}"),
                    Some((ahead, behind)) => format!("ahead {ahead}, behind {behind}"),
                    None => "gone".to_string(),
                };
                if args.listing.verbose > 1 || !detail.is_empty() {
                    out.write_all(b"[")?;
                    if args.listing.verbose > 1 {
                        crate::terminal::paint(
                            out,
                            color.then_some(upstream.as_slice()),
                            &tracking.name,
                        )?;
                        if !detail.is_empty() {
                            out.write_all(b": ")?;
                        }
                    }
                    write!(out, "{detail}] ")?;
                }
            }
            out.write_all(&row.subject)?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn display_width(bytes: &[u8]) -> usize {
    std::str::from_utf8(bytes).map_or(bytes.len(), |name| name.chars().count())
}

#[derive(Clone, Copy, clap::ValueEnum)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum TrackMode {
    Direct,
    Inherit,
}

#[derive(Args, Default)]
pub(crate) struct BranchSelection {
    #[arg(long, overrides_with = "no_guess")]
    guess: bool,
    #[arg(long, overrides_with = "guess")]
    no_guess: bool,
    #[arg(short = 't', long, num_args = 0..=1, require_equals = true, default_missing_value = "direct", conflicts_with_all = ["detach", "orphan", "no_track"])]
    track: Option<TrackMode>,
    #[arg(long)]
    no_track: bool,
}
impl BranchSelection {
    pub(crate) fn options(
        &self,
        force: bool,
        merge: bool,
        overwrite_ignored: bool,
    ) -> rgit_core::write::CheckoutOptions {
        use rgit_core::write::CheckoutTracking;
        rgit_core::write::CheckoutOptions {
            force,
            merge,
            overwrite_ignored,
            ignore_other_worktrees: false,
            recurse_submodules: false,
            quiet: false,
            guess: (self.guess || self.no_guess).then_some(self.guess),
            track: match self.track {
                Some(TrackMode::Direct) => CheckoutTracking::Direct,
                Some(TrackMode::Inherit) => CheckoutTracking::Inherit,
                None if self.no_track => CheckoutTracking::Disabled,
                None => CheckoutTracking::Auto,
            },
        }
    }
}

#[derive(Args, Default)]
#[command(group(clap::ArgGroup::new("checkout_mode").args([
    "create", "reset_branch", "detach", "ours", "theirs", "orphan",
])))]
pub(crate) struct CheckoutArgs {
    #[command(flatten)]
    file: crate::PathspecFile,
    #[command(flatten)]
    selection: BranchSelection,
    #[command(flatten)]
    branch: CheckoutBranchArgs,
    #[command(flatten)]
    conflict: CheckoutConflictArgs,
    #[command(flatten)]
    targets: CheckoutTargetArgs,
}

impl CheckoutArgs {
    /// Zero-Clap fast parser for common branch/detached `checkout` invocations.
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<(bool, Self)> {
        let mut quiet = false;
        let mut args = Self::default();
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            let s = arg.to_str()?;
            if s == "--" {
                // Let Clap handle explicit `--` path separator semantics.
                return None;
            }
            if s.is_empty() {
                return None;
            }
            if !s.starts_with('-') || s == "-" {
                args.targets.operands.push(arg.clone());
                continue;
            }
            match s {
                "-q" | "--quiet" => quiet = true,
                "--detach" => {
                    if args.branch.create.is_some() || args.branch.reset_branch.is_some() {
                        return None;
                    }
                    args.branch.detach = true;
                }
                "-f" | "--force" => {
                    if args.conflict.merge {
                        return None;
                    }
                    args.conflict.force = true;
                }
                "-m" | "--merge" => {
                    if args.conflict.force {
                        return None;
                    }
                    args.conflict.merge = true;
                }
                "-b" => {
                    if args.branch.detach
                        || args.branch.create.is_some()
                        || args.branch.reset_branch.is_some()
                    {
                        return None;
                    }
                    let name = iter.next()?;
                    if name.to_str().is_some_and(|n| n.starts_with('-')) {
                        return None;
                    }
                    args.branch.create = Some(name.clone());
                }
                "-B" => {
                    if args.branch.detach
                        || args.branch.create.is_some()
                        || args.branch.reset_branch.is_some()
                    {
                        return None;
                    }
                    let name = iter.next()?;
                    if name.to_str().is_some_and(|n| n.starts_with('-')) {
                        return None;
                    }
                    args.branch.reset_branch = Some(name.clone());
                }
                _ => return None,
            }
        }
        Some((quiet, args))
    }
}

#[derive(Args, Default)]
#[group(skip)]
struct CheckoutBranchArgs {
    #[arg(long)]
    recurse_submodules: bool,
    #[arg(long, overrides_with = "no_overlay", conflicts_with = "patch")]
    overlay: bool,
    #[arg(long, overrides_with = "overlay")]
    no_overlay: bool,
    // Preserve an empty trailing path list, which forces revision lookup.
    #[arg(long, hide = true)]
    explicit_separator: bool,
    #[arg(short, long, overrides_with = "no_patch", conflicts_with_all = ["checkout_mode", "force"])]
    patch: bool,
    #[command(flatten)]
    no_patch: crate::shared_args::NoPatchToggleArg,
    #[arg(short = 'b', conflicts_with = "paths")]
    create: Option<OsString>,
    #[arg(short = 'B', conflicts_with = "paths")]
    reset_branch: Option<OsString>,
    #[arg(long, conflicts_with = "paths")]
    detach: bool,
}

#[derive(Args, Default)]
#[group(skip)]
struct CheckoutConflictArgs {
    /// Point HEAD at a new unborn branch, keeping (or projecting the start
    /// point into) the index and worktree.
    #[arg(long, value_name = "new-branch", conflicts_with = "paths")]
    orphan: Option<OsString>,
    #[arg(short, long)]
    force: bool,
    #[arg(long)]
    ours: bool,
    #[arg(long)]
    theirs: bool,
    /// Re-create conflicted merges for the paths, including resolved ones.
    #[arg(short = 'm', long, conflicts_with_all = ["force", "ours", "theirs","patch"])]
    merge: bool,
    #[arg(long, conflicts_with_all = ["force", "ours", "theirs", "patch"])]
    conflict: Option<String>,
}

#[derive(Args, Default)]
#[group(skip)]
struct CheckoutTargetArgs {
    #[arg(long, overrides_with = "no_overwrite_ignore")]
    overwrite_ignore: bool,
    #[arg(long, overrides_with = "overwrite_ignore")]
    no_overwrite_ignore: bool,
    #[arg(long, overrides_with = "no_progress")]
    progress: bool,
    #[arg(long, overrides_with = "progress")]
    no_progress: bool,
    operands: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

impl CheckoutArgs {
    pub(crate) fn patch(&self) -> bool {
        self.branch.patch
    }

    pub(crate) fn operands(&self) -> &[OsString] {
        &self.targets.operands
    }

    pub(crate) fn paths(&self) -> &[OsString] {
        &self.targets.paths
    }

    pub(crate) fn empty_path_file(&self, paths: &[OsString]) -> bool {
        self.file.pathspec_from_file.is_some() && paths.is_empty()
    }

    pub(crate) fn read_paths(&self, directory: &Path) -> Result<std::borrow::Cow<'_, [OsString]>> {
        let conflict = if self.branch.patch {
            Some("--patch")
        } else if self.branch.detach {
            Some("--detach")
        } else if self.branch.create.is_some()
            || self.branch.reset_branch.is_some()
            || self.conflict.orphan.is_some()
        {
            Some("branch creation")
        } else {
            None
        };
        let paths = self.file.read(directory, &self.targets.paths, conflict)?;
        if self.file.pathspec_from_file.is_some()
            && paths.is_empty()
            && !self.targets.operands.is_empty()
        {
            return Err("you must specify path(s) to restore".into());
        }
        Ok(paths)
    }
}

/// Return the post-checkout hook's branch/path indicator.
pub(crate) fn checkout(
    args: &CheckoutArgs,
    directory: &Path,
    repo: &Repository,
    raw: &[OsString],
    out: &mut impl Write,
) -> Result<bool> {
    use rgit_core::write::{CheckoutStage, LocalRepository, SwitchTarget};
    let local = LocalRepository::discover_ergonomics(directory)?;
    let mut options = args.selection.options(
        args.conflict.force,
        args.conflict.merge,
        !args.targets.no_overwrite_ignore,
    );
    options.recurse_submodules = args.branch.recurse_submodules;
    let mut target = args
        .targets
        .operands
        .first()
        .map(|arg| os_bytes(arg))
        .transpose()?
        .map(AsRef::as_ref);
    let branch_mode = args.branch.create.is_some()
        || args.branch.reset_branch.is_some()
        || args.conflict.orphan.is_some()
        || args.branch.detach
        || args.selection.track.is_some();
    let paths = if args.branch.explicit_separator || !raw.is_empty() || branch_mode {
        if args.targets.operands.len() > 1 {
            return Err("only one reference expected".into());
        }
        raw
    } else if let Some(name) = target {
        if local.checkout_is_revision(
            name,
            &worktree_prefix(repo, directory)?,
            args.targets.operands.len() > 1,
            options.guess,
        )? {
            &args.targets.operands[1..]
        } else {
            target = None;
            &args.targets.operands[..]
        }
    } else {
        &[]
    };
    if !paths.is_empty() {
        if args.branch.recurse_submodules {
            return Err("recursive checkout of individual paths is unsupported".into());
        }
        if branch_mode
            || (target.is_some()
                && (args.conflict.ours
                    || args.conflict.theirs
                    || args.conflict.merge
                    || args.conflict.conflict.is_some()))
        {
            return Err("incompatible checkout path options".into());
        }
        let original = paths;
        let paths = crate::pathspec_arguments(repo, &worktree_prefix(repo, directory)?, original)?;
        let stage = if args.conflict.ours {
            CheckoutStage::Ours
        } else if args.conflict.theirs {
            CheckoutStage::Theirs
        } else if let Some(style) = &args.conflict.conflict {
            CheckoutStage::MergeWithStyle(
                rgit_core::text_plumbing::ConflictStyle::parse(style.as_bytes())
                    .ok_or("unknown conflict style")?,
            )
        } else if args.conflict.merge {
            CheckoutStage::Merge
        } else {
            CheckoutStage::Index
        };
        let recreated = local
            .checkout_paths_with_overlay(
                &paths,
                target,
                stage,
                args.conflict.force,
                !args.branch.no_overlay,
            )
            .map_err(|error| crate::pathspec_no_match(error, &paths, original, false))?;
        if recreated > 0 {
            diagnostic!(
                "Recreated {recreated} merge conflict{}",
                if recreated == 1 { "" } else { "s" }
            );
        }
    } else {
        if args.conflict.ours
            || args.conflict.theirs
            || args.branch.overlay
            || args.branch.no_overlay
            || args.conflict.conflict.is_some()
        {
            return Err("checkout option requires paths".into());
        }
        let start = target.unwrap_or(b"HEAD");
        let inferred;
        let request = if let Some(name) = &args.branch.create {
            SwitchTarget::New {
                name: os_bytes(name)?,
                start,
            }
        } else if let Some(name) = &args.branch.reset_branch {
            SwitchTarget::Reset {
                name: os_bytes(name)?,
                start,
            }
        } else if let Some(name) = &args.conflict.orphan {
            SwitchTarget::Orphan {
                name: os_bytes(name)?,
                start: target,
            }
        } else if args.branch.detach {
            SwitchTarget::Detached(start)
        } else if args.selection.track.is_some() {
            inferred = local.tracking_branch_name(start)?;
            SwitchTarget::New {
                name: &inferred,
                start,
            }
        } else {
            SwitchTarget::Existing(start)
        };
        let mut options = options;
        let quiet = crate::QUIET_CHECKOUT.get();
        options.quiet = quiet;
        let outcome = local.checkout_requested(request, options)?;
        if let rgit_core::write::Switched::Done { clean } = outcome
            && !quiet
        {
            if let Some(name) = &args.conflict.orphan {
                diagnostic!("Switched to a new branch '{}'", name.to_string_lossy());
            } else if !args.conflict.force && !clean {
                crate::write_carried_changes(repo, out)?;
            }
        }
    }
    Ok(paths.is_empty())
}
