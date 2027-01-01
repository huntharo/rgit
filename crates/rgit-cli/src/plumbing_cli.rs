use std::{
    ffi::OsString,
    fs,
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand, ValueEnum};
use rgit_core::{
    BStr, Error, ObjectId, ObjectKind, Repository,
    plumbing::{ObjectReader, hash_input, parse_kind},
    write::{
        NoteEdit, NotesMerge, RefAction, RefCommand, RefEdit, RefExpectation, RefLog, SymbolicEdit,
    },
};

use crate::{
    Command, Result, identity, integration_request, os_bytes, stripspace, worktree_prefix,
    write_entry_path,
};

// Split object plumbing across two sibling flattened families so clap's debug
// augment_subcommands frames stay small on 256 KiB parser stacks while keeping
// ObjectCommand at 16 bytes.
#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum ObjectCommand {
    /// Read object metadata and contents.
    CatFile(Box<CatFile>),
    HashObject(Box<HashObject>),
    #[command(name = "mktree")]
    MkTree(Box<MkTree>),
    #[command(name = "mktag")]
    MkTag {
        #[arg(long)]
        no_strict: bool,
        #[arg(long, hide = true)]
        end_of_options: bool,
    },
    CommitTree(Box<CommitTree>),
    UpdateRef(Box<UpdateRef>),
    CheckoutIndex(Box<CheckoutIndex>),
    ForEachRef(Box<ForEachRef>),
    Grep(Box<Grep>),
    Notes(Box<Notes>),
}

impl ObjectCommand {
    pub(crate) fn is_checkout_index(&self) -> bool {
        matches!(self, Self::CheckoutIndex(_))
    }
}

#[derive(Subcommand)]
#[command(defer = true)]
pub(crate) enum ObjectToolsCommand {
    Replace(Box<Replace>),
    /// Run a three-way file merge, inside or outside a repository.
    MergeFile(Box<MergeFile>),
    /// External merge tools are disabled.
    Mergetool(Box<MergetoolArgs>),
    /// Clean up message text, optionally stripping or adding comments.
    Stripspace(Box<Stripspace>),
    /// Show the commit that last modified each path in a tree.
    LastModified(Box<LastModifiedArgs>),
    /// Annotate file lines with commit information (git blame -c compatibility).
    Annotate(Box<crate::blame_cli::BlameArgs>),
    /// Remove loose objects already present in a packfile.
    PrunePacked(Box<PrunePackedArgs>),
    /// Parse a pack .idx v2 stream from stdin.
    ShowIndex(Box<ShowIndexArgs>),
    /// Write a blob object to a temporary .merge_file_XXXXXX file.
    UnpackFile(Box<UnpackFileArgs>),
    /// Extract the commit ID from a tar archive created by git archive.
    GetTarCommitId,
}

impl ObjectToolsCommand {
    pub(crate) fn last_modified_mut(&mut self) -> Option<&mut LastModifiedArgs> {
        match self {
            Self::LastModified(args) => Some(args),
            _ => None,
        }
    }
}

#[derive(Args)]
pub struct LastModifiedArgs {
    #[arg(short = 'r', long, overrides_with = "no_recursive")]
    recursive: bool,
    #[arg(long, overrides_with = "recursive")]
    no_recursive: bool,
    #[arg(short = 't', long, overrides_with = "no_show_trees")]
    show_trees: bool,
    #[arg(long, overrides_with = "show_trees")]
    no_show_trees: bool,
    #[arg(long, value_name = "N")]
    max_depth: Option<usize>,
    #[arg(short = 'z')]
    nul: bool,
    #[arg(skip)]
    pub(crate) path_separator: bool,
    operands: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct PrunePackedArgs {
    #[arg(short = 'n', long)]
    dry_run: bool,
    #[arg(short = 'q', long)]
    quiet: bool,
}

#[derive(Args)]
pub struct ShowIndexArgs {
    #[arg(long, value_name = "FORMAT")]
    object_format: Option<String>,
}

#[derive(Args)]
pub struct UnpackFileArgs {
    blob: OsString,
}

#[derive(Args)]
pub(crate) struct MergetoolArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    arguments: Vec<OsString>,
}

#[derive(Args)]
pub struct MergeFile {
    #[arg(short = 'p', long)]
    stdout: bool,
    #[arg(long)]
    object_id: bool,
    #[arg(short = 'q', long)]
    quiet: bool,
    #[arg(short = 'L', value_name = "LABEL")]
    labels: Vec<OsString>,
    #[arg(long, overrides_with_all = ["zdiff3"])]
    diff3: bool,
    #[arg(long, overrides_with_all = ["diff3"])]
    zdiff3: bool,
    #[arg(long, overrides_with_all = ["theirs", "union"])]
    ours: bool,
    #[arg(long, overrides_with_all = ["ours", "union"])]
    theirs: bool,
    #[arg(long, overrides_with_all = ["ours", "theirs"])]
    union: bool,
    #[arg(long, value_name = "N", default_value_t = 7)]
    marker_size: usize,
    current: PathBuf,
    base: PathBuf,
    other: PathBuf,
}

#[derive(Args)]
pub struct Stripspace {
    #[arg(short = 's', long, conflicts_with = "comment_lines")]
    strip_comments: bool,
    #[arg(short = 'c', long)]
    comment_lines: bool,
}

#[derive(Args)]
pub struct HashObject {
    #[arg(short = 'w')]
    write: bool,
    #[arg(short = 't', default_value = "blob")]
    kind: String,
    #[arg(long)]
    stdin: bool,
    #[arg(long, conflicts_with_all = ["stdin", "files", "path"])]
    stdin_paths: bool,
    #[arg(long, conflicts_with = "path")]
    no_filters: bool,
    #[arg(long)]
    path: Option<PathBuf>,
    files: Vec<PathBuf>,
}

#[derive(Args)]
pub struct MkTree {
    #[arg(long)]
    batch: bool,
    #[arg(long)]
    missing: bool,
    #[arg(short = 'z')]
    nul: bool,
}

#[derive(Args)]
pub struct CommitTree {
    tree: OsString,
    #[arg(short = 'p')]
    parents: Vec<OsString>,
    #[arg(short = 'm')]
    messages: Vec<OsString>,
}

#[derive(Args)]
pub struct CheckoutIndex {
    #[arg(long)]
    ignore_skip_worktree_bits: bool,
    #[arg(short, long, conflicts_with_all = ["stdin", "paths"])]
    all: bool,
    #[arg(short, long)]
    force: bool,
    #[arg(short = 'u', long)]
    index: bool,
    #[arg(short, long)]
    quiet: bool,
    #[arg(short = 'n', long)]
    no_create: bool,
    #[arg(long)]
    prefix: Option<OsString>,
    #[arg(long, conflicts_with = "paths")]
    stdin: bool,
    #[arg(short = 'z')]
    nul: bool,
    #[arg(long, value_parser = ["1", "2", "3", "all"])]
    stage: Option<String>,
    #[arg(long, overrides_with = "no_temp")]
    temp: bool,
    #[arg(long, overrides_with = "temp")]
    no_temp: bool,
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct UpdateRef {
    #[arg(long)]
    create_reflog: bool,
    #[arg(short = 'm', long = "message")]
    reason: Option<OsString>,
    #[arg(long)]
    no_deref: bool,
    #[arg(short = 'd', conflicts_with = "stdin")]
    delete: bool,
    #[arg(long)]
    stdin: bool,
    #[arg(short = 'z', requires = "stdin")]
    nul: bool,
    #[arg(num_args = 1..=3, required_unless_present = "stdin", conflicts_with = "stdin")]
    operands: Vec<OsString>,
}

#[derive(Args)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct ForEachRef {
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
    #[arg(long)]
    count: Option<usize>,
    #[arg(long, conflicts_with = "patterns")]
    stdin: bool,
    #[command(flatten)]
    filters: crate::ref_format::RefFilterArgs,
    #[command(flatten)]
    options: crate::ref_format::ListOptions,
    /// Sort and filter refs case-insensitively.
    #[arg(long)]
    ignore_case: bool,
    #[arg(long, default_value = "%(objectname) %(objecttype)\t%(refname)")]
    format: String,
    patterns: Vec<OsString>,
}

impl ForEachRef {
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<Self> {
        let mut args = Self {
            color: crate::terminal::ColorArgs::default(),
            count: None,
            stdin: false,
            filters: crate::ref_format::RefFilterArgs::default(),
            options: crate::ref_format::ListOptions::default(),
            ignore_case: false,
            format: "%(objectname) %(objecttype)\t%(refname)".to_owned(),
            patterns: Vec::new(),
        };
        let mut seen_format = false;
        let mut seen_count = false;
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            let s = arg.to_str()?;
            if s.is_empty() || s == "-" || s == "--" {
                return None;
            }
            if !s.starts_with('-') {
                args.patterns.push(arg.clone());
                continue;
            }
            if args.color.fast_parse_flag(s) {
                continue;
            }
            if let Some(fmt) = s.strip_prefix("--format=") {
                if seen_format {
                    return None;
                }
                seen_format = true;
                args.format = fmt.to_owned();
                continue;
            }
            if let Some(key) = s.strip_prefix("--sort=") {
                args.filters.sort.push(key.to_owned());
                continue;
            }
            if let Some(n) = s.strip_prefix("--count=") {
                if seen_count {
                    return None;
                }
                seen_count = true;
                args.count = Some(n.parse().ok()?);
                continue;
            }
            match s {
                "--format" => {
                    if seen_format {
                        return None;
                    }
                    let val = iter.next()?.to_str()?;
                    if val.starts_with('-') {
                        return None;
                    }
                    seen_format = true;
                    args.format = val.to_owned();
                }
                "--sort" => {
                    let val = iter.next()?.to_str()?;
                    args.filters.sort.push(val.to_owned());
                }
                "--count" => {
                    if seen_count {
                        return None;
                    }
                    let val = iter.next()?.to_str()?;
                    seen_count = true;
                    args.count = Some(val.parse().ok()?);
                }
                "--ignore-case" => {
                    if args.ignore_case {
                        return None;
                    }
                    args.ignore_case = true;
                }
                "--omit-empty" => {
                    if args.filters.omit_empty {
                        return None;
                    }
                    args.filters.omit_empty = true;
                }
                "--include-root-refs" => {
                    if args.options.include_root_refs {
                        return None;
                    }
                    args.options.include_root_refs = true;
                }
                _ => return None,
            }
        }
        Some(args)
    }
}

// Split into sibling flattened groups so clap's debug augment_args frames
// stay well within the 256 KiB parser stack budget on x86_64 Linux.
#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct CatFile {
    #[command(flatten)]
    mode: CatFileMode,
    #[command(flatten)]
    batch: CatFileBatch,
    #[command(flatten)]
    targets: CatFileTargets,
}

impl CatFile {
    pub(crate) fn fast_parse(rest: &[OsString]) -> Option<Self> {
        let mut args = Self::default();
        let mut has_mode = false;
        for arg in rest {
            let s = arg.to_str()?;
            if s.is_empty() || s == "-" || s == "--" {
                return None;
            }
            if !s.starts_with('-') {
                if args.targets.mode_or_object.is_none() {
                    args.targets.mode_or_object = Some(arg.clone());
                } else if args.targets.object.is_none() {
                    args.targets.object = Some(arg.clone());
                } else {
                    return None;
                }
                continue;
            }
            if let Some(fmt) = s.strip_prefix("--batch-check=") {
                if has_mode {
                    return None;
                }
                has_mode = true;
                args.batch.batch_check = Some(fmt.to_owned());
                continue;
            }
            if let Some(fmt) = s.strip_prefix("--batch=") {
                if has_mode {
                    return None;
                }
                has_mode = true;
                args.batch.batch = Some(fmt.to_owned());
                continue;
            }
            if let Some(fmt) = s.strip_prefix("--batch-command=") {
                if has_mode {
                    return None;
                }
                has_mode = true;
                args.batch.batch_command = Some(fmt.to_owned());
                continue;
            }
            match s {
                "--batch-check" => {
                    if has_mode {
                        return None;
                    }
                    has_mode = true;
                    args.batch.batch_check = Some(String::new());
                }
                "--batch" => {
                    if has_mode {
                        return None;
                    }
                    has_mode = true;
                    args.batch.batch = Some(String::new());
                }
                "--batch-command" => {
                    if has_mode {
                        return None;
                    }
                    has_mode = true;
                    args.batch.batch_command = Some(String::new());
                }
                "--batch-all-objects" => {
                    if args.targets.batch_all_objects {
                        return None;
                    }
                    args.targets.batch_all_objects = true;
                }
                "--unordered" => {
                    if args.targets.unordered {
                        return None;
                    }
                    args.targets.unordered = true;
                }
                "--buffer" => {
                    if args.targets.buffer {
                        return None;
                    }
                    args.targets.buffer = true;
                    args.mode.no_buffer = false;
                }
                "--no-buffer" => {
                    args.mode.no_buffer = true;
                    args.targets.buffer = false;
                }
                "-t" => {
                    if has_mode {
                        return None;
                    }
                    has_mode = true;
                    args.batch.object_type = true;
                }
                "-s" => {
                    if has_mode {
                        return None;
                    }
                    has_mode = true;
                    args.batch.size = true;
                }
                "-p" => {
                    if has_mode {
                        return None;
                    }
                    has_mode = true;
                    args.batch.pretty = true;
                }
                "-e" => {
                    if has_mode {
                        return None;
                    }
                    has_mode = true;
                    args.mode.exists = true;
                }
                "-z" => {
                    if args.mode.nul_input || args.targets.nul {
                        return None;
                    }
                    args.mode.nul_input = true;
                }
                "-Z" => {
                    if args.targets.nul || args.mode.nul_input {
                        return None;
                    }
                    args.targets.nul = true;
                }
                _ => return None,
            }
        }
        Some(args)
    }
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct CatFileMode {
    #[arg(short = 'e', group = "object_mode", conflicts_with = "filters")]
    exists: bool,
    #[arg(short = 'z', conflicts_with = "nul")]
    nul_input: bool,
    #[arg(long, overrides_with = "buffer")]
    no_buffer: bool,
    #[arg(long, overrides_with = "no_filter")]
    filter: Option<String>,
    #[arg(long, overrides_with = "filter")]
    no_filter: bool,
    /// Apply checkout conversions to blob contents.
    #[arg(long, conflicts_with_all = ["object_type", "size", "pretty", "batch_command", "batch_all_objects"])]
    filters: bool,
    #[arg(long, requires = "filters", conflicts_with_all = ["batch", "batch_check"])]
    path: Option<OsString>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct CatFileBatch {
    #[arg(short = 't', group = "object_mode")]
    object_type: bool,
    #[arg(short = 's', group = "object_mode")]
    size: bool,
    #[arg(short = 'p', group = "object_mode")]
    pretty: bool,
    /// Print object information and contents for each stdin name.
    #[arg(long, group = "object_mode", num_args = 0..=1, require_equals = true, default_missing_value = "", value_name = "FORMAT")]
    batch: Option<String>,
    /// Print object information for each stdin name.
    #[arg(long, group = "object_mode", num_args = 0..=1, require_equals = true, default_missing_value = "", value_name = "FORMAT")]
    batch_check: Option<String>,
    /// Read `contents <object>`, `info <object>` and `flush` commands.
    #[arg(long, group = "object_mode", num_args = 0..=1, require_equals = true, default_missing_value = "", value_name = "FORMAT")]
    batch_command: Option<String>,
}

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
struct CatFileTargets {
    #[arg(long)]
    batch_all_objects: bool,
    #[arg(long)]
    unordered: bool,
    /// Flush output only when the batch ends or a `flush` command arrives.
    #[arg(long)]
    buffer: bool,
    /// NUL-delimited batch input and output.
    #[arg(short = 'Z')]
    nul: bool,
    mode_or_object: Option<OsString>,
    object: Option<OsString>,
}

#[derive(Clone, Copy, ValueEnum)]
enum BinaryFiles {
    Binary,
    Text,
    WithoutMatch,
}

#[derive(Args)]
#[group(skip)]
struct GrepScan {
    #[arg(long, action=clap::ArgAction::Help)]
    help: Option<bool>,
    #[arg(short = 'h', overrides_with = "with_filename")]
    no_filename: bool,
    #[arg(short = 'H', overrides_with = "no_filename")]
    with_filename: bool,
    #[arg(short='P',long, overrides_with_all=["fixed_strings","extended_regexp","basic_regexp"])]
    perl_regexp: bool,
    #[arg(short = 'a', long, overrides_with_all = ["ignore_binary", "binary_files"])]
    text: bool,
    #[arg(short = 'I', overrides_with_all = ["text", "binary_files"])]
    ignore_binary: bool,
    #[arg(long, value_enum, overrides_with_all = ["text", "ignore_binary"])]
    binary_files: Option<BinaryFiles>,
    #[arg(long, allow_negative_numbers = true)]
    threads: Option<i32>,
    #[arg(short='O',long,num_args=0..=1,require_equals=true,default_missing_value="")]
    open_files_in_pager: Option<OsString>,
}

#[path = "grep_cli.rs"]
pub(crate) mod grep_cli;

#[derive(Args)]
#[command(disable_help_flag = true)]
pub struct Grep {
    #[command(flatten)]
    expression: grep_cli::Expression,
    #[arg(skip)]
    pub(crate) terms: Vec<rgit_core::grep::Token>,
    #[command(flatten)]
    scan: GrepScan,
    #[command(flatten)]
    matching: GrepMatch,
    #[command(flatten)]
    output: GrepOutput,
    #[command(flatten)]
    extra: Box<GrepExtra>,
    #[command(flatten)]
    input: GrepInput,
}

#[derive(Args)]
#[group(skip)]
struct GrepExtra {
    #[arg(long, overrides_with = "no_full_name")]
    full_name: bool,
    #[arg(long, overrides_with = "full_name")]
    no_full_name: bool,
    #[arg(short = 'm', long = "max-count", value_name = "NUM")]
    max_count: Option<usize>,
    #[arg(long, overrides_with = "no_exclude_standard")]
    exclude_standard: bool,
    #[arg(long = "no-exclude-standard", overrides_with = "exclude_standard")]
    no_exclude_standard: bool,
    #[arg(long, overrides_with = "line_number")]
    no_line_number: bool,
    #[arg(long, overrides_with = "heading")]
    no_heading: bool,
    #[arg(long, overrides_with = "file_break")]
    no_break: bool,
}

#[derive(Args)]
#[group(skip)]
struct GrepMatch {
    #[arg(long, overrides_with = "no_recurse_submodules")]
    recurse_submodules: bool,
    #[arg(long, overrides_with = "recurse_submodules")]
    no_recurse_submodules: bool,
    #[arg(short = 'G', long, overrides_with_all = ["fixed_strings","extended_regexp"])]
    basic_regexp: bool,
    #[arg(short = 'n', long)]
    line_number: bool,
    #[arg(short = 'i', long)]
    ignore_case: bool,
    #[arg(short = 'l', long, group = "grep_summary", visible_alias = "name-only")]
    files_with_matches: bool,
    #[arg(short = 'L', long, group = "grep_summary")]
    files_without_match: bool,
    #[arg(short = 'c', long, group = "grep_summary")]
    count: bool,
}

#[derive(Args)]
#[group(skip)]
struct GrepOutput {
    #[command(flatten)]
    quiet: crate::shared_args::QuietArg,
    #[command(flatten)]
    nul: crate::shared_args::NulLongArg,
    #[command(flatten)]
    color: crate::terminal::ColorArgs,
    #[arg(short = 'F', long, overrides_with = "extended_regexp")]
    fixed_strings: bool,
    #[arg(short = 'E', long, overrides_with = "fixed_strings")]
    extended_regexp: bool,
    #[arg(short = 'v', long)]
    invert_match: bool,
    #[arg(short = 'w', long)]
    word_regexp: bool,
    #[arg(short = 'A', long)]
    after_context: Option<usize>,
    #[arg(short = 'B', long)]
    before_context: Option<usize>,
    #[arg(long)]
    context: Option<usize>,
    #[arg(long)]
    heading: bool,
}

#[derive(Args)]
#[group(skip)]
struct GrepInput {
    #[arg(short = 'p', long)]
    show_function: bool,
    #[arg(short = 'W', long)]
    function_context: bool,
    #[arg(long = "break")]
    file_break: bool,
    #[arg(long)]
    cached: bool,
    #[arg(long)]
    untracked: bool,
    #[arg(long)]
    no_index: bool,
    #[arg(short = 'e', long = "regexp", allow_hyphen_values = true)]
    patterns: Vec<OsString>,
    #[arg(long, hide = true)]
    explicit_separator: bool,
    #[arg(long, hide = true, allow_hyphen_values = true)]
    post_pattern_flag: Vec<OsString>,
    operands: Vec<OsString>,
    #[arg(last = true)]
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct Replace {
    #[arg(short = 'f', long, conflicts_with_all = ["delete", "list", "format"])]
    force: bool,
    #[arg(short = 'd', long, conflicts_with_all = ["list", "graft", "format"])]
    delete: bool,
    #[arg(short = 'l', long, conflicts_with = "graft")]
    list: bool,
    #[arg(long)]
    graft: bool,
    #[arg(long, value_enum)]
    format: Option<ReplacementFormat>,
    operands: Vec<OsString>,
}

#[derive(Clone, Copy, ValueEnum)]
enum ReplacementFormat {
    Short,
    Medium,
    Long,
}

#[derive(Args)]
pub struct Notes {
    #[arg(long = "ref", global = true)]
    reference: Option<OsString>,
    #[command(subcommand)]
    command: Option<NotesCommand>,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum NotesCommand {
    GetRef,
    List {
        object: Option<OsString>,
    },
    Show {
        object: Option<OsString>,
    },
    Add {
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(long)]
        allow_empty: bool,
        #[command(flatten)]
        input: NoteInput,
        object: Option<OsString>,
    },
    Append {
        #[command(flatten)]
        input: NoteInput,
        object: Option<OsString>,
    },
    Copy {
        #[arg(short = 'f', long)]
        force: bool,
        from: OsString,
        to: OsString,
    },
    Edit {
        object: Option<OsString>,
    },
    Remove {
        objects: Vec<OsString>,
    },
    Prune {
        #[arg(short = 'n', long)]
        dry_run: bool,
        #[command(flatten)]
        verbose: crate::shared_args::VerboseArg,
    },
    Merge {
        #[command(flatten)]
        quiet: crate::shared_args::QuietArg,
        #[command(flatten)]
        verbose: crate::shared_args::VerboseArg,
        #[arg(short = 's', long, value_enum, conflicts_with_all = ["commit", "abort"])]
        strategy: Option<NoteStrategy>,
        #[arg(long, conflicts_with = "abort")]
        commit: bool,
        #[arg(long)]
        abort: bool,
        #[arg(required_unless_present_any = ["commit", "abort"], conflicts_with_all = ["commit", "abort"])]
        source: Option<OsString>,
    },
}

#[derive(Args)]
struct NoteInput {
    #[arg(long, overrides_with = "no_stripspace")]
    stripspace: bool,
    #[arg(long)]
    no_stripspace: bool,
    #[arg(short = 'm', conflicts_with = "files")]
    messages: Vec<OsString>,
    #[arg(short = 'F')]
    files: Vec<PathBuf>,
}

#[derive(Clone, Copy, ValueEnum)]
enum NoteStrategy {
    Manual,
    Ours,
    Theirs,
    Union,
    #[value(name = "cat_sort_uniq")]
    CatSortUniq,
}

impl ForEachRef {
    pub(crate) fn run(
        &self,
        directory: &Path,
        overrides: &[OsString],
        out: &mut impl Write,
        err: &mut impl Write,
    ) -> Result<u8> {
        let patterns = if self.stdin {
            crate::runner::stdin()
                .split(b'\n')
                .collect::<io::Result<Vec<_>>>()?
        } else {
            bytes(&self.patterns)?
        };
        if self.options.start_after.is_some()
            && (self.stdin || !patterns.is_empty() || !self.filters.sort.is_empty())
        {
            return Err("cannot use --start-after with patterns, --stdin or custom sorting".into());
        }
        let _color = self.color.mode(b"ui", directory, None, overrides)?;
        if let Err(error) = crate::ref_format::run(
            &Repository::discover_scripting(directory)?,
            &crate::ref_format::Listing {
                options: Some(&self.options),
                source: rgit_core::ref_format::RefSource::All,
                format: &self.format,
                filters: &self.filters,
                ignore_case: self.ignore_case,
                count: self.count,
                patterns: &patterns,
                directory,
                overrides,
            },
            out,
        ) {
            if let Some(rgit_core::Error::Other(cause)) = error.downcast_ref::<rgit_core::Error>()
                && cause.is::<rgit_core::ref_format::MalformedFormat>()
            {
                writeln!(err, "error: {cause}")?;
                return Ok(129);
            }
            return Err(error);
        }
        Ok(0)
    }
}

pub fn run(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<Option<u8>> {
    match command {
        Command::Object(ObjectCommand::HashObject(args)) => hash_object(directory, args, out)?,
        Command::Object(ObjectCommand::MkTree(args)) => {
            let repo = Repository::discover_scripting(directory)?;
            let mut tree = Vec::new();
            let separator = if args.nul { 0 } else { b'\n' };
            let mut input = crate::runner::stdin();
            loop {
                let before = tree.len();
                let count = input.read_until(separator, &mut tree)?;
                if count == 0 {
                    if !args.batch || !tree.is_empty() {
                        writeln!(out, "{}", repo.mktree(&tree, args.nul, args.missing)?)?;
                    }
                    break;
                }
                if args.batch && count == 1 && tree[before] == separator {
                    tree.truncate(before);
                    writeln!(out, "{}", repo.mktree(&tree, args.nul, args.missing)?)?;
                    out.flush()?;
                    tree.clear();
                }
            }
        }
        Command::Object(ObjectCommand::MkTag { no_strict, .. }) => {
            let repo = Repository::discover_scripting(directory)?;
            let (id, warnings) = repo.mktag(&stdin_bytes()?, !no_strict)?;
            for warning in warnings {
                writeln!(err, "warning: tag input does not pass fsck: {warning}")?;
            }
            writeln!(out, "{id}")?;
        }
        Command::Object(ObjectCommand::CommitTree(args)) => {
            let repo = Repository::discover_scripting(directory)?;
            let tree = exact_oid(&repo, os_bytes(&args.tree)?.as_ref(), ObjectKind::Tree)?;
            let parents = bytes(&args.parents)?
                .iter()
                .map(|arg| exact_oid(&repo, arg, ObjectKind::Commit))
                .collect::<Result<Vec<_>>>()?;
            let mut seen = std::collections::BTreeSet::new();
            for parent in &parents {
                if !seen.insert(parent) {
                    writeln!(err, "error: duplicate parent {parent} ignored")?;
                }
            }
            let mut request = integration_request(&repo, &args.messages)?;
            if args.messages.is_empty() {
                request.message = stdin_bytes()?;
            }
            writeln!(out, "{}", repo.commit_tree(tree, &parents, &request)?)?;
        }
        Command::Object(ObjectCommand::CatFile(args)) => {
            let mut repo = Repository::discover_scripting(directory)?;
            if let Some(paths) = rgit_core::environment::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            {
                repo = repo.with_read_alternates(directory, &paths)?;
            }
            let batch = args.batch.batch.is_some()
                || args.batch.batch_check.is_some()
                || args.batch.batch_command.is_some();
            if (!batch
                && (args.targets.buffer
                    || args.mode.no_buffer
                    || args.targets.nul
                    || args.mode.nul_input
                    || args.mode.filter.is_some()))
                || (args.targets.batch_all_objects
                    && !(args.batch.batch.is_some() || args.batch.batch_check.is_some()))
                || (batch && args.targets.mode_or_object.is_some())
            {
                writeln!(err, "error: invalid combination of cat-file batch options")?;
                return Ok(Some(129));
            }
            if args.mode.exists {
                if args.targets.object.is_some() || args.targets.mode_or_object.is_none() {
                    writeln!(err, "error: cat-file -e requires a single object")?;
                    return Ok(Some(129));
                }
                let name = os_bytes(
                    args.targets
                        .mode_or_object
                        .as_deref()
                        .ok_or("missing object")?,
                )?;
                return match repo.object_info(name) {
                    Ok(_) => Ok(Some(0)),
                    Err(Error::MissingObject(_)) => Ok(Some(1)),
                    Err(error) => Err(error.into()),
                };
            }
            if args.mode.filters {
                rgit_core::filter::with_launcher(
                    directory.to_owned(),
                    overrides.to_vec(),
                    crate::external_git::FilterLauncher {
                        overrides: overrides.to_vec(),
                    },
                    || cat_file(&repo, args, directory, overrides, out),
                )?;
            } else {
                cat_file(&repo, args, directory, overrides, out)?;
            }
        }
        Command::Object(ObjectCommand::ForEachRef(args)) => {
            return args.run(directory, overrides, out, err).map(Some);
        }
        Command::Object(ObjectCommand::CheckoutIndex(args)) => {
            return checkout_index(directory, args, out, err).map(Some);
        }
        Command::Object(ObjectCommand::UpdateRef(args)) => update_ref(
            &Repository::discover_scripting(directory)?,
            args,
            out,
            false,
        )?,
        Command::Object(ObjectCommand::Notes(args)) => {
            let repo = Repository::discover_scripting(directory)?;
            return match notes(&repo, directory, overrides, args, out) {
                Err(error) if matches!(error.downcast_ref::<Error>(), Some(Error::Other(cause)) if cause.is::<rgit_core::write::NoteConflict>()) =>
                {
                    writeln!(err, "error: {error}")?;
                    Ok(Some(1))
                }
                result => result.map(Some),
            };
        }
        Command::ObjectTools(ObjectToolsCommand::Replace(args)) => {
            replace(&Repository::discover_scripting(directory)?, args, out)?
        }
        Command::Object(ObjectCommand::Grep(args)) => {
            return grep(directory, args, overrides, out).map(Some);
        }
        Command::ObjectTools(ObjectToolsCommand::Mergetool(_)) => {
            return Err("external merge tools are disabled".into());
        }
        Command::ObjectTools(ObjectToolsCommand::MergeFile(args)) => {
            return merge_file(directory, args, out).map(Some);
        }
        Command::ObjectTools(ObjectToolsCommand::Stripspace(args)) => {
            let repo = crate::metadata_cli::optional_repo(directory)?;
            let settings = crate::external_git::settings(directory, repo.as_ref(), overrides)?;
            let mut comment = b"#".as_slice();
            if args.comment_lines || args.strip_comments {
                for setting in &settings {
                    let entry = &setting.entry;
                    if entry.section.as_ref() == b"core"
                        && entry.subsection.is_none()
                        && matches!(entry.name.as_slice(), b"commentchar" | b"commentstring")
                    {
                        let value = entry
                            .value
                            .as_deref()
                            .ok_or("comment string requires a value")?;
                        if value.is_empty() || value.contains(&b'\n') {
                            return Err("invalid comment string".into());
                        }
                        if !value.eq_ignore_ascii_case(b"auto") {
                            comment = value;
                        }
                    }
                }
            }
            let input = stdin_bytes()?;
            let output = if args.comment_lines {
                rgit_core::text_plumbing::comment_lines(&input, comment)
            } else {
                rgit_core::text_plumbing::stripspace(&input, args.strip_comments.then_some(comment))
            };
            out.write_all(&output)?;
        }
        Command::ObjectTools(ObjectToolsCommand::LastModified(args)) => {
            return last_modified(directory, args, out).map(Some);
        }
        Command::ObjectTools(ObjectToolsCommand::Annotate(args)) => {
            return crate::blame_cli::annotate(directory, overrides, out, args).map(Some);
        }
        Command::ObjectTools(ObjectToolsCommand::PrunePacked(args)) => {
            return prune_packed(directory, args, out).map(Some);
        }
        Command::ObjectTools(ObjectToolsCommand::ShowIndex(args)) => {
            return show_index(directory, args, out).map(Some);
        }
        Command::ObjectTools(ObjectToolsCommand::UnpackFile(args)) => {
            return unpack_file(directory, args, out).map(Some);
        }
        Command::ObjectTools(ObjectToolsCommand::GetTarCommitId) => {
            return get_tar_commit_id(out).map(Some);
        }
        _ => return Ok(None),
    }
    Ok(Some(0))
}

fn checkout_index(
    directory: &Path,
    args: &CheckoutIndex,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    use rgit_core::write::{CheckoutIndexOptions, CheckoutIndexStage};

    if args.no_temp && args.stage.as_deref() == Some("all") {
        return Err("options '--stage=all' and '--no-temp' cannot be used together".into());
    }
    let repo = Repository::discover_scripting(directory)?;
    let cwd = worktree_prefix(&repo, directory)?;
    let mut paths = bytes(&args.paths)?;
    if args.stdin {
        let delimiter = if args.nul { 0 } else { b'\n' };
        let mut input = crate::runner::stdin();
        loop {
            let mut line = Vec::new();
            if input.read_until(delimiter, &mut line)? == 0 {
                break;
            }
            if line.last() == Some(&delimiter) {
                line.pop();
            }
            if !args.nul && line.starts_with(b"\"") {
                let (value, tail) = rgit_core::plumbing::quoted_path(&line)?;
                if !tail.is_empty() {
                    return Err("trailing bytes after quoted checkout-index path".into());
                }
                line = value;
            }
            paths.push(line);
        }
    }
    let paths = paths
        .iter()
        .map(|path| {
            if path.starts_with(b":") {
                // checkout-index accepts literal filenames, including a
                // leading colon on filesystems which allow that byte.
                return crate::repo_relative(&cwd, BStr::new(&[b"./".as_slice(), path].concat()));
            }
            crate::repo_relative(&cwd, BStr::new(path))
        })
        .collect::<Result<Vec<_>>>()?;
    let stage = match args.stage.as_deref() {
        None => CheckoutIndexStage::Merged,
        Some("all") => CheckoutIndexStage::All,
        Some(value) => CheckoutIndexStage::Conflict(value.parse()?),
    };
    let prefix = args
        .prefix
        .as_deref()
        .map(Path::new)
        .map(crate::git_path_bytes)
        .transpose()?
        .unwrap_or_default();
    let result = repo.checkout_index(
        &paths,
        CheckoutIndexOptions {
            ignore_skip_worktree_bits: args.ignore_skip_worktree_bits,
            all: args.all,
            force: args.force,
            refresh: args.index,
            no_create: args.no_create,
            temporary: args.temp,
            stage,
            prefix: prefix.as_ref(),
            cwd: &cwd,
        },
    )?;
    for (path, names) in result.temporary {
        for (index, name) in names.iter().enumerate() {
            if index != 0 {
                out.write_all(b" ")?;
            }
            out.write_all(name)?;
        }
        out.write_all(b"\t")?;
        write_entry_path(out, &path, args.nul, false)?;
    }
    if !args.quiet {
        for issue in &result.issues {
            writeln!(err, "{issue}")?;
        }
    }
    Ok(u8::from(!result.issues.is_empty()))
}

/// Exit with the conflict count (at most 127), 255 when an input cannot be
/// merged, or 129 for too many labels, as Git's `merge-file` does.
fn merge_file(directory: &Path, args: &MergeFile, out: &mut impl Write) -> Result<u8> {
    use rgit_core::text_plumbing::{
        ConflictStyle, Favor, FileOptions, merge_text, read_merge_input, replace_merged_file,
    };
    if args.labels.len() > 3 {
        diagnostic!("error: too many labels on the command line");
        return Ok(129);
    }
    let paths = [&args.current, &args.base, &args.other];
    let repo = crate::metadata_cli::optional_repo(directory)?;
    let objects = if args.object_id {
        Some(repo.as_ref().ok_or("--object-id requires a repository")?)
    } else {
        None
    };
    let mut reader = objects.map(ObjectReader::new).transpose()?;
    let mut current = None;
    let mut inputs = Vec::with_capacity(3);
    for path in paths {
        let data = if let Some(reader) = &mut reader {
            let name = os_bytes(path.as_os_str())?;
            let Some(object) = reader.get(name)? else {
                if !args.quiet {
                    diagnostic!("error: object '{}' does not exist", path.display());
                }
                return Ok(255);
            };
            if object.kind != ObjectKind::Blob {
                return Err(format!("unable to read blob object {}", object.id).into());
            }
            let data = object.data;
            if data.len() as u64 > rgit_core::text_plumbing::MERGE_INPUT_LIMIT {
                return Err("merge-file input exceeds size limit".into());
            }
            data
        } else {
            let mut input = match read_merge_input(&directory.join(path)) {
                Ok(input) => input,
                Err(error) => {
                    if !args.quiet {
                        diagnostic!("error: Could not read {}: {error}", path.display());
                    }
                    return Ok(255);
                }
            };
            let data = std::mem::take(&mut input.data);
            if current.is_none() {
                current = Some(input);
            }
            data
        };
        if data[..data.len().min(8000)].contains(&0) {
            if !args.quiet {
                diagnostic!("error: Cannot merge binary files: {}", path.display());
            }
            return Ok(255);
        }
        inputs.push(data);
    }
    let defaults = paths.map(|path| path.as_os_str().to_os_string());
    let mut labels = Vec::with_capacity(3);
    for (index, default) in defaults.iter().enumerate() {
        labels.push(os_bytes(args.labels.get(index).unwrap_or(default))?);
    }
    // Inside a repository the default style is `merge.conflictStyle`, as in
    // Git; outside one it is `merge` (PWR-504).
    // An invalid value is fatal even with an explicit style option.
    let configured = repo
        .as_ref()
        .and_then(|repo| repo.config_bytes("merge.conflictstyle"));
    let configured = match configured.as_deref() {
        None | Some(b"merge") => ConflictStyle::Merge,
        Some(b"diff3") => ConflictStyle::Diff3,
        Some(b"zdiff3") => ConflictStyle::Zdiff3,
        Some(value) => {
            diagnostic!(
                "error: unknown style '{}' given for 'merge.conflictstyle'",
                String::from_utf8_lossy(value)
            );
            return Ok(128);
        }
    };
    let style = if args.diff3 {
        ConflictStyle::Diff3
    } else if args.zdiff3 {
        ConflictStyle::Zdiff3
    } else {
        configured
    };
    let options = FileOptions {
        style,
        favor: if args.ours {
            Favor::Ours
        } else if args.theirs {
            Favor::Theirs
        } else if args.union {
            Favor::Union
        } else {
            Favor::None
        },
        labels: [labels[0].as_ref(), labels[1].as_ref(), labels[2].as_ref()],
        marker_width: args.marker_size,
    };
    let merged = match merge_text(&inputs[1], &inputs[0], &inputs[2], &options) {
        Ok(merged) => merged,
        Err(error) => {
            if !args.quiet {
                diagnostic!("error: {error}: {}", args.current.display());
            }
            return Ok(255);
        }
    };
    if args.stdout {
        out.write_all(&merged.output)?;
    } else if let Some(repo) = objects {
        writeln!(out, "{}", repo.write_blob(&merged.output)?)?;
    } else if let Some(input) = current {
        replace_merged_file(&directory.join(&args.current), &input, &merged.output)?;
    }
    Ok(merged.conflicts.min(127) as u8)
}

pub(crate) fn stdin_bytes() -> Result<Vec<u8>> {
    let mut input = Vec::new();
    crate::runner::stdin().read_to_end(&mut input)?;
    Ok(input)
}

fn bytes(args: &[OsString]) -> Result<Vec<Vec<u8>>> {
    args.iter().map(|arg| Ok(os_bytes(arg)?.to_vec())).collect()
}

fn exact_oid(repo: &Repository, arg: &[u8], kind: ObjectKind) -> Result<ObjectId> {
    let resolved = repo.resolve(BStr::new(arg))?;
    let object = ObjectReader::new(repo)?.by_id(resolved)?;
    if object.kind != kind {
        return Err(Error::UnexpectedKind {
            expected: kind,
            actual: object.kind,
        }
        .into());
    }
    Ok(resolved)
}

fn hash_object(directory: &Path, args: &HashObject, out: &mut impl Write) -> Result<()> {
    let repo = match Repository::discover_scripting(directory) {
        Ok(repo) => Some(repo),
        Err(Error::Store(error))
            if !args.write
                && matches!(error.as_ref(), rgit_core::store::Error::NotRepository(_)) =>
        {
            None
        }
        Err(error) => return Err(error.into()),
    };
    let kind = parse_kind(args.kind.as_bytes())?;
    let prefix = match &repo {
        Some(repo) if repo.work_dir().is_some() => worktree_prefix(repo, directory)?,
        _ => Vec::new(),
    };
    let hash = |mut data: Vec<u8>, file: Option<&Path>, out: &mut dyn Write| -> Result<()> {
        if !args.no_filters
            && kind == ObjectKind::Blob
            && let Some(repo) = &repo
            && let Some(path) = args.path.as_deref().or(file)
        {
            let relative = if path.is_absolute() {
                repo.work_dir()
                    .and_then(|root| path.strip_prefix(root).ok())
                    .map(|p| (p, &[][..]))
            } else {
                Some((path, prefix.as_slice()))
            };
            if let Some((path, base)) = relative {
                let path = crate::git_path_bytes(path)?;
                let name = crate::repo_relative(base, BStr::new(&path))?;
                data = repo.hash_object_input(&name, data)?;
            }
        }
        writeln!(
            out,
            "{}",
            hash_input(repo.as_ref(), kind, &data, args.write)?
        )?;
        Ok(())
    };
    if args.stdin {
        hash(stdin_bytes()?, None, out)?;
    }
    for name in &args.files {
        hash(fs::read(directory.join(name))?, Some(name), out)?;
    }
    if args.stdin_paths {
        for line in crate::runner::stdin().split(b'\n') {
            let line = line?;
            let name = if line.starts_with(b"\"") {
                let (name, tail) = rgit_core::plumbing::quoted_path(&line)?;
                if !tail.is_empty() {
                    return Err("invalid quoted path".into());
                }
                name
            } else {
                line
            };
            let path = crate::native_path(&name)?;
            hash(fs::read(directory.join(&path))?, Some(&path), out)?;
            out.flush()?;
        }
    }
    Ok(())
}

/// One piece of a `--batch=<format>` template.
enum BatchPiece {
    Text(Vec<u8>),
    Name,
    Kind,
    Size,
    DiskSize,
    Rest,
}

fn batch_format(text: &str) -> Result<Vec<BatchPiece>> {
    let text = if text.is_empty() {
        "%(objectname) %(objecttype) %(objectsize)"
    } else {
        text
    };
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        pieces.push(BatchPiece::Text(rest.as_bytes()[..start].to_vec()));
        rest = &rest[start + 1..];
        let Some(field) = rest.strip_prefix('(') else {
            pieces.push(BatchPiece::Text(vec![b'%']));
            rest = rest.strip_prefix('%').unwrap_or(rest);
            continue;
        };
        let (atom, after) = field
            .split_once(')')
            .ok_or("malformed cat-file batch format")?;
        pieces.push(match atom {
            "objectname" => BatchPiece::Name,
            "objecttype" => BatchPiece::Kind,
            "objectsize" => BatchPiece::Size,
            "objectsize:disk" => BatchPiece::DiskSize,
            "rest" => BatchPiece::Rest,
            other => return Err(format!("unknown format element: {other}").into()),
        });
        rest = after;
    }
    pieces.push(BatchPiece::Text(rest.as_bytes().to_vec()));
    Ok(pieces)
}

type BlobFilter<'a> = dyn FnMut(&[u8], Vec<u8>) -> std::result::Result<Vec<u8>, Error> + 'a;

enum BatchSelection {
    All,
    Kind(ObjectKind),
    BlobLimit(u64),
}

impl BatchSelection {
    fn parse(spec: Option<&str>) -> Result<Self> {
        use rgit_core::rev_list::ObjectFilter;
        let Some(spec) = spec else {
            return Ok(Self::All);
        };
        if let Some(kind) = spec.strip_prefix("object:type=") {
            return Ok(Self::Kind(parse_kind(kind.as_bytes())?));
        }
        match ObjectFilter::parse_spec(spec)? {
            ObjectFilter::BlobNone => Ok(Self::BlobLimit(0)),
            ObjectFilter::BlobLimit(n) => Ok(Self::BlobLimit(n)),
            ObjectFilter::TreeDepth(_) | ObjectFilter::SparseOid(_) | ObjectFilter::Combine(_) => {
                Err("unsupported cat-file filter".into())
            }
        }
    }

    fn includes(&self, kind: ObjectKind, size: u64) -> bool {
        match self {
            Self::All => true,
            Self::Kind(expected) => kind == *expected,
            Self::BlobLimit(limit) => kind != ObjectKind::Blob || size < *limit,
        }
    }
}

struct Batch<'a> {
    repo: &'a Repository,
    directory: &'a Path,
    overrides: &'a [OsString],
    selection: BatchSelection,
    filter: Option<&'a mut BlobFilter<'a>>,
    reader: ObjectReader<'a>,
    pieces: Vec<BatchPiece>,
    splits_rest: bool,
    delimiter: u8,
    buffer: bool,
}

const BATCH_HEX_PAIR: [[u8; 2]; 256] = {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut table = [[0u8; 2]; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = [H[i >> 4], H[i & 15]];
        i += 1;
    }
    table
};

#[inline]
fn push_batch_hex(buf: &mut Vec<u8>, id: ObjectId) {
    let mut hex = [0u8; 64];
    let bytes = id.as_bytes();
    for (pair, &byte) in hex.as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
        *pair = BATCH_HEX_PAIR[usize::from(byte)];
    }
    buf.extend_from_slice(&hex[..bytes.len() * 2]);
}

#[inline]
fn push_batch_decimal(buf: &mut Vec<u8>, mut value: u64) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    buf.extend_from_slice(&digits[at..]);
}

impl Batch<'_> {
    fn has_disk_size(&self) -> bool {
        self.pieces
            .iter()
            .any(|piece| matches!(piece, BatchPiece::DiskSize))
    }

    fn split_request<'r>(&self, request: &'r [u8]) -> (&'r [u8], &'r [u8]) {
        if self.splits_rest {
            match request.iter().position(u8::is_ascii_whitespace) {
                Some(at) => (&request[..at], request[at + 1..].trim_ascii_start()),
                None => (request, &[][..]),
            }
        } else {
            (request, &[][..])
        }
    }

    fn is_default_format(&self) -> bool {
        matches!(
            self.pieces.as_slice(),
            [
                BatchPiece::Name,
                BatchPiece::Text(a),
                BatchPiece::Kind,
                BatchPiece::Text(b),
                BatchPiece::Size,
            ] if a.as_slice() == b" " && b.as_slice() == b" "
        )
    }

    fn append_header_fast(
        &self,
        id: ObjectId,
        info: rgit_core::ObjectInfo,
        rest: &[u8],
        disk_size: Option<u64>,
        remote: bool,
        buf: &mut Vec<u8>,
    ) {
        for piece in &self.pieces {
            match piece {
                BatchPiece::Text(text) => buf.extend_from_slice(text),
                BatchPiece::Name => push_batch_hex(buf, id),
                BatchPiece::Kind => buf.extend_from_slice(info.kind.as_str().as_bytes()),
                BatchPiece::Size => push_batch_decimal(buf, info.size),
                BatchPiece::DiskSize if remote => {}
                BatchPiece::DiskSize => push_batch_decimal(buf, disk_size.unwrap_or_default()),
                BatchPiece::Rest => buf.extend_from_slice(rest),
            }
        }
        buf.push(self.delimiter);
    }

    fn header(
        &mut self,
        id: ObjectId,
        info: rgit_core::ObjectInfo,
        rest: &[u8],
        remote: bool,
        out: &mut impl Write,
    ) -> Result<()> {
        let disk_size = if !remote && self.has_disk_size() {
            Some(self.reader.disk_size(id)?.unwrap_or_default())
        } else {
            None
        };
        let mut line = Vec::with_capacity(96);
        self.append_header_fast(id, info, rest, disk_size, remote, &mut line);
        out.write_all(&line)?;
        Ok(())
    }

    fn remote_info(&mut self, arguments: &[u8], out: &mut impl Write) -> Result<()> {
        let mut fields = arguments.split(|&b| b == b' ');
        let remote = fields
            .next()
            .filter(|s| !s.is_empty())
            .ok_or("remote-object-info requires a remote")?;
        let ids = fields
            .map(ObjectId::from_hex)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if ids.is_empty() {
            return Err("remote-object-info requires objects".into());
        }
        let options = rgit_core::transport::Options {
            directory: Some(self.directory.to_owned()),
            config_overrides: Some(self.overrides.to_owned()),
            ..Default::default()
        };
        let replies = rgit_core::transport::remote_object_info(self.repo, remote, &ids, &options)?;
        for (id, reply) in ids.into_iter().zip(replies) {
            if let Some(info) = reply {
                self.header(id, info, b"", true, out)?;
            } else {
                write!(out, "{id} missing")?;
                out.write_all(&[self.delimiter])?;
            }
        }
        if !self.buffer {
            out.flush()?;
        }
        Ok(())
    }

    fn write(
        &mut self,
        id: ObjectId,
        info: rgit_core::ObjectInfo,
        data: Option<Vec<u8>>,
        rest: &[u8],
        out: &mut impl Write,
    ) -> Result<bool> {
        if !self.selection.includes(info.kind, info.size) {
            return Ok(false);
        }
        let kind = info.kind;
        self.header(id, info, rest, false, out)?;
        if let Some(data) = data {
            // The header always describes the stored blob, even when
            // conversion changes the length of its emitted contents.
            if let Some(filter) = &mut self.filter
                && kind == ObjectKind::Blob
            {
                if rest.is_empty() {
                    return Err(format!("missing path for '{id}'").into());
                }
                out.write_all(&filter(rest, data)?)?;
            } else {
                out.write_all(&data)?;
            }
            out.write_all(&[self.delimiter])?;
        }
        Ok(true)
    }

    fn write_contents(
        &mut self,
        object: rgit_core::plumbing::Object,
        rest: &[u8],
        out: &mut impl Write,
    ) -> Result<bool> {
        let info = rgit_core::ObjectInfo {
            kind: object.kind,
            size: object.data.len() as u64,
        };
        self.write(object.id, info, Some(object.data), rest, out)
    }

    fn needs_only_ids(&self) -> bool {
        matches!(self.selection, BatchSelection::All)
            && self.pieces.iter().all(|piece| {
                matches!(
                    piece,
                    BatchPiece::Text(_) | BatchPiece::Name | BatchPiece::Rest
                )
            })
    }

    /// Print every stored object's formatted ID directly from `.idx`/MIDX OID
    /// tables and loose directories without opening or scanning `.pack` files.
    fn scan_all_ids(&mut self, ordered: bool, out: &mut impl Write) -> Result<()> {
        const BLOCK: usize = 256 * 1024;
        let pieces = &self.pieces;
        let delimiter = self.delimiter;
        let plain_name_only = pieces
            .iter()
            .filter(|p| matches!(p, BatchPiece::Name))
            .count()
            == 1
            && pieces.iter().all(|p| match p {
                BatchPiece::Name | BatchPiece::Rest => true,
                BatchPiece::Text(t) => t.is_empty(),
                _ => false,
            });
        let mut block = Vec::with_capacity(BLOCK + 256);
        if ordered && plain_name_only {
            let width = self.repo.object_hash().byte_len();
            let scanned = self.repo.scan_sorted_object_id_blocks(&mut |names| {
                for name in names.chunks_exact(width) {
                    let start = block.len();
                    block.resize(start + width * 2 + 1, delimiter);
                    for (pair, &byte) in block[start..].as_chunks_mut::<2>().0.iter_mut().zip(name)
                    {
                        *pair = BATCH_HEX_PAIR[usize::from(byte)];
                    }
                    if block.len() >= BLOCK {
                        out.write_all(&block)?;
                        block.clear();
                    }
                }
                Ok(())
            });
            let written = out.write_all(&block);
            scanned?;
            written?;
            return Ok(());
        }
        let scanned = self.repo.scan_object_ids(ordered, &mut |id| {
            if plain_name_only {
                push_batch_hex(&mut block, id);
            } else {
                for piece in pieces {
                    match piece {
                        BatchPiece::Text(text) => block.extend_from_slice(text),
                        BatchPiece::Name => push_batch_hex(&mut block, id),
                        BatchPiece::Rest => {}
                        BatchPiece::Kind | BatchPiece::Size | BatchPiece::DiskSize => {}
                    }
                }
            }
            block.push(delimiter);
            if block.len() >= BLOCK {
                out.write_all(&block)?;
                block.clear();
            }
            Ok(())
        });
        let written = out.write_all(&block);
        scanned?;
        written?;
        Ok(())
    }

    /// Print the header of every stored object from one pass over the
    /// object directory, without reading a payload. Returns `false`, having
    /// printed nothing, when the storage layout needs per-object lookups.
    fn scan_all(&mut self, ordered: bool, out: &mut impl Write) -> Result<bool> {
        // Standard output flushes at every newline. Hand it whole blocks.
        const BLOCK: usize = 64 * 1024;
        let (pieces, selection, delimiter) = (&self.pieces, &self.selection, self.delimiter);
        let mut block = Vec::with_capacity(BLOCK + 256);
        let scanned = self
            .repo
            .scan_object_headers(ordered, &mut |id, info, disk| {
                if !selection.includes(info.kind, info.size) {
                    return Ok(());
                }
                for piece in pieces {
                    match piece {
                        BatchPiece::Text(text) => block.extend_from_slice(text),
                        BatchPiece::Name => push_batch_hex(&mut block, id),
                        BatchPiece::Kind => block.extend_from_slice(info.kind.as_str().as_bytes()),
                        BatchPiece::Size => push_batch_decimal(&mut block, info.size),
                        BatchPiece::DiskSize => push_batch_decimal(&mut block, disk),
                        // Enumerated objects carry no request text.
                        BatchPiece::Rest => {}
                    }
                }
                block.push(delimiter);
                if block.len() >= BLOCK {
                    out.write_all(&block)?;
                    block.clear();
                }
                Ok(())
            });
        // A scan that fails part-way has still listed the objects before
        // the failure, as Git has printed them before it dies.
        let written = out.write_all(&block);
        let scanned = scanned?;
        written?;
        Ok(scanned)
    }

    /// Answer one request for `name`; an unresolved name prints `missing`.
    fn answer(&mut self, request: &[u8], contents: bool, out: &mut impl Write) -> Result<()> {
        let (name, rest) = if self.splits_rest {
            match request.iter().position(u8::is_ascii_whitespace) {
                Some(at) => (&request[..at], request[at + 1..].trim_ascii_start()),
                None => (request, &[][..]),
            }
        } else {
            (request, &[][..])
        };
        let result = if contents {
            self.reader
                .get(BStr::new(name))?
                .map(|object| self.write_contents(object, rest, out))
        } else {
            self.reader
                .info(BStr::new(name))?
                .map(|(id, info)| self.write(id, info, None, rest, out))
        }
        .transpose()?;
        if result != Some(true) {
            out.write_all(name)?;
            out.write_all(if result.is_none() {
                b" missing"
            } else {
                b" excluded"
            })?;
            out.write_all(&[self.delimiter])?;
        }
        if !self.buffer {
            out.flush()?;
        }
        Ok(())
    }

    /// Run one `--batch-command` line.
    fn command(&mut self, line: &[u8], out: &mut impl Write) -> Result<()> {
        let (command, argument) = match line.iter().position(|&b| b == b' ') {
            Some(at) => (&line[..at], Some(&line[at + 1..])),
            None => (line, None),
        };
        match command {
            b"remote-object-info" => self.remote_info(argument.unwrap_or_default(), out),
            b"contents" | b"info" => {
                let argument = argument.filter(|value| !value.is_empty()).ok_or_else(|| {
                    format!("{} requires arguments", String::from_utf8_lossy(command))
                })?;
                self.answer(argument, command == b"contents", out)
            }
            b"flush" => {
                if !self.buffer {
                    return Err("flush is only for --buffer mode".into());
                }
                if argument.is_some() {
                    return Err("flush takes no arguments".into());
                }
                out.flush()?;
                Ok(())
            }
            _ => Err(format!("unknown command: '{}'", String::from_utf8_lossy(line)).into()),
        }
    }
}

fn cat_file(
    repo: &Repository,
    args: &CatFile,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<()> {
    let mode = args
        .batch
        .batch
        .as_deref()
        .map(|format| (format, true, false))
        .or(args
            .batch
            .batch_check
            .as_deref()
            .map(|format| (format, false, false)))
        .or(args
            .batch
            .batch_command
            .as_deref()
            .map(|format| (format, false, true)));
    if let Some((format, contents, commands)) = mode {
        let pieces = batch_format(format)?;
        // Commands take the whole argument as the object name.
        let splits_rest = args.mode.filters
            || (!commands && pieces.iter().any(|piece| matches!(piece, BatchPiece::Rest)));
        let mut filter = repo.checkout_filter();
        let mut reader = ObjectReader::new(repo)?;
        reader.expect_long_walk();
        let mut batch = Batch {
            repo,
            directory,
            overrides,
            selection: BatchSelection::parse(args.mode.filter.as_deref())?,
            filter: args.mode.filters.then_some(&mut filter),
            reader,
            pieces,
            splits_rest,
            delimiter: if args.targets.nul { b'\0' } else { b'\n' },
            buffer: args.targets.buffer,
        };
        if args.targets.batch_all_objects {
            if !contents && batch.needs_only_ids() {
                batch.scan_all_ids(!args.targets.unordered, out)?;
                out.flush()?;
                return Ok(());
            }
            if !contents && batch.scan_all(!args.targets.unordered, out)? {
                out.flush()?;
                return Ok(());
            }
            for id in repo.all_object_ids(args.targets.unordered)? {
                if contents {
                    let object = batch.reader.by_id(id)?;
                    batch.write_contents(object, b"", out)?;
                } else {
                    let info = batch.reader.info_by_id(id)?;
                    batch.write(id, info, None, b"", out)?;
                }
            }
            out.flush()?;
            return Ok(());
        }
        let delimiter = if args.mode.nul_input {
            0
        } else {
            batch.delimiter
        };
        let hash = repo.object_hash();
        let hex_len = hash.byte_len() * 2;
        let has_disk_size = batch.has_disk_size();
        let default_format = batch.is_default_format();
        let mut stdin = crate::runner::stdin();
        let mut pending = Vec::new();
        let mut chunk = vec![0u8; 512 * 1024];
        let mut out_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut exact_ids: Vec<ObjectId> = Vec::new();
        let flush_out = |out_buf: &mut Vec<u8>, out: &mut dyn Write, flush: bool| -> Result<()> {
            if !out_buf.is_empty() {
                out.write_all(out_buf)?;
                out_buf.clear();
            }
            if flush {
                out.flush()?;
            }
            Ok(())
        };
        loop {
            let count = stdin.read(&mut chunk)?;
            if count == 0 && pending.is_empty() {
                break;
            }
            let start = pending.len();
            pending.extend_from_slice(&chunk[..count]);
            let last = if count == 0 {
                pending.len()
            } else if let Some(last) = chunk[..count].iter().rposition(|&byte| byte == delimiter) {
                start + last
            } else {
                continue;
            };
            let records = pending[..last].split(|&byte| byte == delimiter);
            let names = records.clone().filter_map(|record| {
                if commands {
                    record
                        .strip_prefix(b"contents ")
                        .or_else(|| record.strip_prefix(b"info "))
                } else {
                    Some(record)
                }
            });
            // A hint over requests already read from stdin. Resolve them in
            // order so a later miss cannot hide an earlier valid result.
            let _ = batch.reader.prefetch_exact(names);
            if !commands && !contents && !has_disk_size {
                let est = (last / (hex_len + 1)).max(16);
                let mut parsed = Vec::with_capacity(est);
                exact_ids.clear();
                exact_ids.reserve(est);
                for record in records {
                    if count == 0 && record.is_empty() {
                        continue;
                    }
                    let (name, rest) = batch.split_request(record);
                    let exact = rgit_core::plumbing::parse_exact_oid(hash, name);
                    if let Some(id) = exact {
                        exact_ids.push(id);
                    }
                    parsed.push((record, name, rest, exact));
                }
                if exact_ids.len() >= 4 {
                    let infos = batch.reader.batch_info_exact(&exact_ids)?;
                    let mut info_iter = infos.into_iter();
                    for (record, name, rest, exact) in parsed {
                        if let Some(id) = exact {
                            let opt_info = info_iter.next().flatten();
                            if let Some(info) = opt_info {
                                if batch.selection.includes(info.kind, info.size) {
                                    if default_format {
                                        push_batch_hex(&mut out_buf, id);
                                        out_buf.push(b' ');
                                        out_buf.extend_from_slice(info.kind.as_str().as_bytes());
                                        out_buf.push(b' ');
                                        push_batch_decimal(&mut out_buf, info.size);
                                        out_buf.push(batch.delimiter);
                                    } else {
                                        batch.append_header_fast(
                                            id,
                                            info,
                                            rest,
                                            None,
                                            false,
                                            &mut out_buf,
                                        );
                                    }
                                } else {
                                    out_buf.extend_from_slice(name);
                                    out_buf.extend_from_slice(b" excluded");
                                    out_buf.push(batch.delimiter);
                                }
                            } else {
                                out_buf.extend_from_slice(name);
                                out_buf.extend_from_slice(b" missing");
                                out_buf.push(batch.delimiter);
                            }
                        } else {
                            flush_out(&mut out_buf, out, false)?;
                            batch.answer(record, false, out)?;
                        }
                        if out_buf.len() >= 256 * 1024 {
                            flush_out(&mut out_buf, out, false)?;
                        }
                    }
                    if !batch.buffer {
                        flush_out(&mut out_buf, out, true)?;
                    }
                } else {
                    for (record, _, _, _) in parsed {
                        batch.answer(record, false, out)?;
                    }
                }
            } else if !commands && contents && !has_disk_size {
                let est = (last / (hex_len + 1)).max(16);
                let mut parsed = Vec::with_capacity(est);
                exact_ids.clear();
                exact_ids.reserve(est);
                let mut all_exact = true;
                for record in records {
                    if count == 0 && record.is_empty() {
                        continue;
                    }
                    let (name, rest) = batch.split_request(record);
                    let exact = rgit_core::plumbing::parse_exact_oid(hash, name);
                    if let Some(id) = exact {
                        exact_ids.push(id);
                    } else {
                        all_exact = false;
                    }
                    parsed.push((record, name, rest, exact));
                }
                if all_exact && exact_ids.len() >= 4 {
                    let selection = &batch.selection;
                    let pieces = &batch.pieces;
                    let delimiter = batch.delimiter;
                    let filter = &mut batch.filter;
                    let append_header =
                        |id: ObjectId,
                         info: rgit_core::ObjectInfo,
                         rest: &[u8],
                         buf: &mut Vec<u8>| {
                            for piece in pieces {
                                match piece {
                                    BatchPiece::Text(text) => buf.extend_from_slice(text),
                                    BatchPiece::Name => push_batch_hex(buf, id),
                                    BatchPiece::Kind => {
                                        buf.extend_from_slice(info.kind.as_str().as_bytes())
                                    }
                                    BatchPiece::Size => push_batch_decimal(buf, info.size),
                                    BatchPiece::DiskSize => {}
                                    BatchPiece::Rest => buf.extend_from_slice(rest),
                                }
                            }
                            buf.push(delimiter);
                        };
                    batch
                        .reader
                        .batch_stream_exact::<Box<dyn std::error::Error>>(
                            &exact_ids,
                            |idx, obj| {
                                let (_, name, rest, _) = parsed[idx];
                                match obj {
                                    Some(object) => {
                                        let info = rgit_core::ObjectInfo {
                                            kind: object.kind,
                                            size: object.data.len() as u64,
                                        };
                                        if !selection.includes(info.kind, info.size) {
                                            out_buf.extend_from_slice(name);
                                            out_buf.extend_from_slice(b" excluded");
                                            out_buf.push(delimiter);
                                        } else {
                                            append_header(object.id, info, rest, &mut out_buf);
                                            if let Some(filter_fn) = filter.as_deref_mut()
                                                && object.kind == ObjectKind::Blob
                                            {
                                                if rest.is_empty() {
                                                    return Err(format!(
                                                        "missing path for '{}'",
                                                        object.id
                                                    )
                                                    .into());
                                                }
                                                let converted = filter_fn(rest, object.data)?;
                                                out_buf.extend_from_slice(&converted);
                                            } else {
                                                out_buf.extend_from_slice(&object.data);
                                            }
                                            out_buf.push(delimiter);
                                        }
                                    }
                                    None => {
                                        out_buf.extend_from_slice(name);
                                        out_buf.extend_from_slice(b" missing");
                                        out_buf.push(delimiter);
                                    }
                                }
                                if out_buf.len() >= 256 * 1024 {
                                    flush_out(&mut out_buf, out, false)?;
                                }
                                Ok(())
                            },
                        )?;
                    if !batch.buffer {
                        flush_out(&mut out_buf, out, true)?;
                    }
                } else {
                    for (record, _, _, _) in parsed {
                        batch.answer(record, true, out)?;
                    }
                }
            } else {
                for record in records {
                    if count == 0 && record.is_empty() {
                        continue;
                    }
                    if commands {
                        batch.command(record, out)?;
                    } else {
                        batch.answer(record, contents, out)?;
                    }
                }
            }
            if count == 0 {
                break;
            }
            pending.drain(..=last);
        }
        flush_out(&mut out_buf, out, true)?;
        return Ok(());
    }
    let first = os_bytes(
        args.targets
            .mode_or_object
            .as_deref()
            .ok_or("cat-file requires an object")?,
    )?;
    if args.mode.filters {
        if args.targets.object.is_some() {
            return Err("cat-file --filters requires a single object".into());
        }
        let raw: &[u8] = first.as_ref();
        let spec = raw
            .iter()
            .position(|&b| b == b':')
            .map(|at| (&raw[..at], &raw[at + 1..]));
        let path = match &args.mode.path {
            Some(path) => os_bytes(path)?.as_ref(),
            None => {
                spec.ok_or("cat-file --filters requires <object>:<path> or --path")?
                    .1
            }
        };
        let object = ObjectReader::new(repo)?.by_id(repo.resolve(first)?)?;
        let regular = match spec {
            Some((base, name)) if object.kind == ObjectKind::Blob => {
                repo.checkout_regular_blob(BStr::new(base), name)?
            }
            _ => object.kind == ObjectKind::Blob,
        };
        if regular {
            out.write_all(&repo.checkout_filter()(path, object.data)?)?;
        } else {
            out.write_all(&object.data)?;
        }
    } else if args.batch.object_type || args.batch.size || args.batch.pretty {
        if args.targets.object.is_some() {
            return Err("cat-file takes one object with -t, -s or -p".into());
        }
        if args.batch.object_type {
            writeln!(out, "{}", repo.object_info(first)?.kind)?;
        } else if args.batch.size {
            writeln!(out, "{}", repo.object_info(first)?.size)?;
        } else {
            let revision = first;
            let id = repo.resolve(revision)?;
            let object = ObjectReader::new(repo)?.by_id(id)?;
            if object.kind == ObjectKind::Tree {
                for row in object.tree_rows()? {
                    write!(out, "{:06o} {} {}\t", row.mode, row.kind, row.id)?;
                    write_entry_path(out, row.name, false, false)?;
                }
            } else {
                out.write_all(&object.data)?;
            }
        }
    } else {
        let object = os_bytes(
            args.targets
                .object
                .as_deref()
                .ok_or("cat-file requires a type and object")?,
        )?;
        out.write_all(&repo.object_data(object, parse_kind(first.as_ref())?)?)?;
    }
    Ok(())
}

fn grep(directory: &Path, args: &Grep, overrides: &[OsString], out: &mut impl Write) -> Result<u8> {
    use rgit_core::grep::{Matches, Query, Source};

    if u8::from(args.input.cached) + u8::from(args.input.untracked) + u8::from(args.input.no_index)
        > 1
    {
        return Err(
            "options '--cached', '--untracked' and '--no-index' cannot be used together".into(),
        );
    }
    if let Some(flag) = args.input.post_pattern_flag.first() {
        let flag = flag.to_string_lossy();
        if args.input.explicit_separator || !args.input.paths.is_empty() {
            return Err(format!("unable to resolve revision: {flag}").into());
        }
        return Err(format!("option '{flag}' must come before non-option arguments").into());
    }
    let repo = if args.input.no_index {
        None
    } else {
        Some(Repository::discover_scripting(directory)?)
    };
    let mut patterns = bytes(&args.input.patterns)?;
    let (operands, trailing_paths, has_path_separator): (&[OsString], &[OsString], bool) =
        if patterns.is_empty() {
            if let Some((pattern, operands)) = args.input.operands.split_first() {
                patterns.push(os_bytes(pattern)?.to_vec());
                (operands, &args.input.paths, args.input.explicit_separator)
            } else if let Some((pattern, rest)) = args.input.paths.split_first() {
                patterns.push(os_bytes(pattern)?.to_vec());
                if let Some(sep) = rest.iter().position(|arg| arg == "--") {
                    (&rest[..sep], &rest[sep + 1..], true)
                } else {
                    (rest, &[], false)
                }
            } else {
                return Err("grep requires a pattern".into());
            }
        } else {
            (
                &args.input.operands,
                &args.input.paths,
                args.input.explicit_separator,
            )
        };
    let (patterns, tokens) = grep_cli::expand(&patterns, &args.terms);
    let prefix = match &repo {
        Some(repo) if repo.work_dir().is_some() => worktree_prefix(repo, directory)?,
        _ => Vec::new(),
    };
    let mut paths = Vec::new();
    let mut revisions = Vec::new();
    let mut parsing_paths = args.input.no_index;
    let check_worktree_path = !has_path_separator
        && trailing_paths.is_empty()
        && (args.input.no_index || repo.as_ref().is_some_and(|r| r.work_dir().is_some()));
    for operand in operands {
        let raw = os_bytes(operand)?;
        if !parsing_paths {
            let repo = repo.as_ref().ok_or("grep revisions require a repository")?;
            match repo.resolve(raw) {
                Ok(_) => {
                    revisions.push(raw.to_vec());
                    continue;
                }
                Err(error) if !trailing_paths.is_empty() || has_path_separator => {
                    return Err(error.into());
                }
                Err(Error::Store(error))
                    if matches!(
                        *error,
                        rgit_core::store::Error::MissingRef(_)
                            | rgit_core::store::Error::InvalidRef(_)
                    ) =>
                {
                    parsing_paths = true;
                }
                Err(error) => return Err(error.into()),
            }
        }
        if check_worktree_path {
            let raw_bytes: &[u8] = raw.as_ref();
            let has_magic_or_glob = raw_bytes.starts_with(b":")
                || raw_bytes.iter().any(|b| matches!(b, b'*' | b'?' | b'['));
            if !has_magic_or_glob
                && !raw_bytes.is_empty()
                && !rgit_core::grep::path_exists(
                    repo.as_ref(),
                    directory,
                    &crate::repo_relative(&prefix, raw)?,
                )?
            {
                let display = operand.to_string_lossy();
                if args.input.no_index {
                    return Err(format!(
                        "{display}: no such path in the working tree.\nUse 'git <command> -- <path>...' to specify paths that do not exist locally."
                    )
                    .into());
                }
                return Err(format!(
                    "ambiguous argument '{display}': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'"
                )
                .into());
            }
        }
        paths.push(operand.clone());
    }
    paths.extend(trailing_paths.iter().cloned());
    let mut paths = match &repo {
        Some(repo) if !paths.is_empty() => crate::cwd_pathspec_arguments(repo, &prefix, &paths)?,
        _ => paths
            .iter()
            .map(|path| crate::repo_relative(&prefix, os_bytes(path)?))
            .collect::<Result<Vec<_>>>()?,
    };
    if paths.is_empty() && !prefix.is_empty() {
        paths.push(prefix.clone());
    }
    if !revisions.is_empty() && (args.input.cached || args.input.untracked) {
        return Err("grep tree operands cannot be combined with --cached or --untracked".into());
    }
    let attributes =
        if args.input.no_index && (args.input.show_function || args.input.function_context) {
            crate::external_git::discover(directory)?.filter(|repo| repo.work_dir().is_some())
        } else {
            None
        };
    let settings =
        crate::external_git::settings(directory, repo.as_ref().or(attributes.as_ref()), overrides)?;
    let setting = |section, name| {
        crate::external_git::setting(&settings, section, None, name).map(|s| &s.entry)
    };
    if let Some(pager) = &args.scan.open_files_in_pager
        && (!pager.is_empty() || crate::terminal::is_terminal())
    {
        if args.input.cached || !revisions.is_empty() {
            return Err("--open-files-in-pager only works on the worktree".into());
        }
        return Err("unsupported capability: opening grep results in an external pager".into());
    }
    let threads = match args.scan.threads {
        Some(n) => i64::from(n),
        None => setting(b"grep", b"threads")
            .and_then(|e| e.value.as_deref())
            .map(rgit_core::store::config_query::parse_integer)
            .transpose()?
            .unwrap_or(0),
    };
    let threads = usize::try_from(threads)
        .map_err(|_| format!("invalid number of threads specified ({threads})"))?;
    let recurse_submodules = !args.input.no_index
        && !args.matching.no_recurse_submodules
        && (args.matching.recurse_submodules
            || setting(b"submodule", b"recurse")
                .map(|e| e.boolean())
                .transpose()?
                .unwrap_or(false));
    let (fixed, extended, perl) = if args.scan.perl_regexp
        || args.output.fixed_strings
        || args.output.extended_regexp
        || args.matching.basic_regexp
    {
        (
            args.output.fixed_strings,
            args.output.extended_regexp,
            args.scan.perl_regexp,
        )
    } else {
        match setting(b"grep", b"patterntype")
            .and_then(|e| e.value.as_deref())
            .map(|v| v.to_ascii_lowercase())
            .as_deref()
        {
            Some(b"perl") => (false, false, true),
            Some(b"fixed") => (true, false, false),
            Some(b"extended") => (false, true, false),
            Some(b"basic") => (false, false, false),
            Some(b"default") | None => (
                false,
                setting(b"grep", b"extendedregexp")
                    .map(|e| e.boolean())
                    .transpose()?
                    .unwrap_or(false),
                false,
            ),
            _ => return Err("unsupported grep.patternType".into()),
        }
    };
    let use_color = !args.output.quiet.is_quiet()
        && args
            .output
            .color
            .mode_from_settings(b"grep", &settings)?
            .enabled();
    if (args.extra.exclude_standard || args.extra.no_exclude_standard) && !args.input.untracked {
        return Err("grep exclusion options require --untracked".into());
    }
    let options = rgit_core::grep::Options {
        max_count: args.extra.max_count,
        include_ignored: args.extra.no_exclude_standard,
        highlight: use_color,
        tokens: &tokens,
        all_match: args.expression.all_match,
        column: args.expression.column,
        only_matching: args.expression.only_matching,
        perl,
        unicode: perl && grep_cli::utf8_locale(),
        show_function: args.input.show_function,
        function_context: args.input.function_context,
        config_settings: Some(&settings),
    };
    if recurse_submodules && args.input.untracked {
        return Err("--untracked not supported with --recurse-submodules".into());
    }
    let query = Query {
        threads,
        binary: if args.scan.text || matches!(args.scan.binary_files, Some(BinaryFiles::Text)) {
            rgit_core::grep::Binary::Text
        } else if args.scan.ignore_binary
            || matches!(args.scan.binary_files, Some(BinaryFiles::WithoutMatch))
        {
            rgit_core::grep::Binary::Skip
        } else {
            rgit_core::grep::Binary::Report
        },
        recurse_submodules,
        patterns: &patterns,
        fixed,
        extended,
        ignore_case: args.matching.ignore_case,
        invert: args.output.invert_match,
        word: args.output.word_regexp,
        without_match: args.matching.files_without_match,
        summary: args.matching.files_with_matches
            || args.matching.files_without_match
            || args.matching.count,
        before: args
            .output
            .before_context
            .or(args.output.context)
            .unwrap_or(0),
        after: args
            .output
            .after_context
            .or(args.output.context)
            .unwrap_or(0),
        paths: &paths,
        revisions: &revisions,
    };
    let quiet = args.output.quiet.is_quiet();
    let nul = args.output.nul.nul;
    let full_name = args.extra.full_name && !args.extra.no_full_name;
    let show_line_number = args.matching.line_number && !args.extra.no_line_number;
    let show_heading = args.output.heading && !args.extra.no_heading;
    let show_break = args.input.file_break && !args.extra.no_break;
    let context = options.function_context || query.before != 0 || query.after != 0;
    let mut printed = false;
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, out);
    let visit = |matches: Matches| {
        if quiet {
            return Ok(());
        }
        // Paths outside the current directory print as `../`, unless --full-name.
        let path = if full_name {
            matches.path.clone()
        } else {
            crate::ergonomics_cli::relative(&prefix, &matches.path)
        };
        let name = if matches.revision.is_empty() {
            path
        } else {
            [matches.revision.as_slice(), b":", &path].concat()
        };
        let filename_sep: &[u8] = if nul { b"\0" } else { b":" };
        if args.matching.files_with_matches || args.matching.files_without_match {
            crate::terminal::paint(&mut out, use_color.then_some(b"\x1b[35m".as_slice()), &name)?;
            out.write_all(if nul { b"\0" } else { b"\n" })?;
        } else if args.matching.count {
            if !args.scan.no_filename {
                crate::terminal::paint(
                    &mut out,
                    use_color.then_some(b"\x1b[35m".as_slice()),
                    &name,
                )?;
                crate::terminal::paint(
                    &mut out,
                    use_color.then_some(b"\x1b[36m".as_slice()),
                    filename_sep,
                )?;
            }
            writeln!(out, "{}", matches.count)?;
        } else if matches.binary {
            out.write_all(b"Binary file ")?;
            out.write_all(&name)?;
            writeln!(out, " matches")?;
            printed = true;
        } else {
            let mut shown = 0;
            let mut attempted = 0;
            let mut trailing_end = 0;
            for line in matches.lines {
                if line.number != attempted {
                    // Git emits separators before testing for a printable
                    // span. Leading context can revisit earlier silent rows.
                    let first = line.number.saturating_sub(query.before).max(shown + 1);
                    let repeat = if line.selected && !options.function_context {
                        trailing_end.min(line.number - 1)
                    } else {
                        0
                    };
                    for number in (first..=repeat)
                        .chain([line.number])
                        .chain(line.revisited.then_some(line.number))
                    {
                        if printed {
                            if shown == 0 && show_break {
                                writeln!(out)?;
                            } else if context && (shown == 0 || number > shown + 1) {
                                writeln!(out, "--")?;
                            }
                        }
                        printed = true;
                    }
                    if line.selected {
                        trailing_end = line.number.saturating_add(query.after);
                    }
                    attempted = line.number;
                }
                if options.only_matching && !query.invert && line.bytes.is_empty() {
                    continue;
                }
                if shown == 0 && show_heading {
                    crate::terminal::paint(
                        &mut out,
                        use_color.then_some(b"\x1b[35m".as_slice()),
                        &name,
                    )?;
                    writeln!(out)?;
                }
                shown = line.number;
                let separator: &[u8] = if nul {
                    b"\0"
                } else if line.selected {
                    b":"
                } else if line.function {
                    b"="
                } else {
                    b"-"
                };
                if !show_heading && !args.scan.no_filename {
                    crate::terminal::paint(
                        &mut out,
                        use_color.then_some(b"\x1b[35m".as_slice()),
                        &name,
                    )?;
                    crate::terminal::paint(
                        &mut out,
                        use_color.then_some(b"\x1b[36m".as_slice()),
                        separator,
                    )?;
                }
                if show_line_number {
                    let num = line.number.to_string();
                    crate::terminal::paint(
                        &mut out,
                        use_color.then_some(b"\x1b[32m".as_slice()),
                        num.as_bytes(),
                    )?;
                    crate::terminal::paint(
                        &mut out,
                        use_color.then_some(b"\x1b[36m".as_slice()),
                        separator,
                    )?;
                }
                if let Some(column) = line.column {
                    write!(out, "{column}")?;
                    crate::terminal::paint(
                        &mut out,
                        use_color.then_some(b"\x1b[36m".as_slice()),
                        separator,
                    )?;
                }
                if use_color && line.selected && !args.output.invert_match {
                    if options.only_matching {
                        crate::terminal::paint(&mut out, Some(b"\x1b[1;31m"), &line.bytes)?;
                    } else {
                        let mut start = 0;
                        for span in line.highlights {
                            out.write_all(&line.bytes[start..span.start])?;
                            start = span.end;
                            crate::terminal::paint(
                                &mut out,
                                Some(b"\x1b[1;31m"),
                                &line.bytes[span],
                            )?;
                        }
                        out.write_all(&line.bytes[start..])?;
                    }
                } else {
                    out.write_all(&line.bytes)?;
                }
                writeln!(out)?;
            }
        }
        Ok(())
    };
    let found = if let Some(repo) = &repo {
        let source = if args.input.cached {
            Source::Index
        } else if args.input.untracked {
            Source::Untracked
        } else {
            Source::Worktree
        };
        repo.grep_with_options(&query, source, &options, visit)?
    } else {
        let prefix = attributes
            .as_ref()
            .map(|repo| worktree_prefix(repo, directory))
            .transpose()?;
        rgit_core::grep::no_index_with_attributes(
            directory,
            &query,
            &options,
            attributes.as_ref().zip(prefix.as_deref()),
            visit,
        )?
    };
    out.flush()?;
    Ok(u8::from(!found))
}

pub(crate) fn selected_notes_ref(
    repo: &Repository,
    explicit: Option<&OsString>,
    settings: &[rgit_core::store::config_stack::Setting],
) -> Result<Vec<u8>> {
    let env_ref = rgit_core::environment::var_os("GIT_NOTES_REF");
    let name = explicit
        .map(OsString::as_os_str)
        .or(env_ref.as_deref())
        .map(os_bytes)
        .transpose()?
        .map(AsRef::as_ref)
        .or_else(|| {
            crate::external_git::setting(settings, b"core", None, b"notesref")?
                .entry
                .value
                .as_deref()
        });
    Ok(repo.notes_ref(name)?)
}

fn notes(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    args: &Notes,
    out: &mut impl Write,
) -> Result<u8> {
    let settings = crate::external_git::settings(directory, Some(repo), overrides)?;
    let name = selected_notes_ref(repo, args.reference.as_ref(), &settings)?;
    let target = |object: Option<&OsString>| -> Result<ObjectId> {
        Ok(repo.resolve(
            object
                .map(|arg| os_bytes(arg))
                .transpose()?
                .unwrap_or(BStr::new(b"HEAD")),
        )?)
    };
    let edit = |content: &[u8]| -> Result<Vec<u8>> {
        crate::external_git::require_trust(repo, &settings)?;
        Ok(crate::edited_message(&crate::external_git::edit(
            repo, &settings, content, false,
        )?))
    };
    let message = |input: &NoteInput| -> Result<Option<Vec<u8>>> {
        if input.messages.is_empty() && input.files.is_empty() {
            return Ok(None);
        }
        let mut parts = bytes(&input.messages)?;
        let mut read_stdin = false;
        for path in &input.files {
            let mut content = if path == Path::new("-") {
                if std::mem::replace(&mut read_stdin, true) {
                    return Err("notes can read stdin only once".into());
                }
                stdin_bytes()?
            } else {
                fs::read(directory.join(path))?
            };
            if content.len() > 8 * 1024 * 1024 {
                return Err("note file exceeds size limit".into());
            }
            parts.push(std::mem::take(&mut content));
        }
        Ok(Some(if input.no_stripspace {
            parts.join(b"\n".as_slice())
        } else {
            stripspace(&parts.join(b"\n\n".as_slice()))
        }))
    };
    match &args.command {
        Some(NotesCommand::GetRef) => {
            out.write_all(&name)?;
            writeln!(out)?;
        }
        None | Some(NotesCommand::List { object: None }) => {
            for (id, note) in repo.notes_list(&name)? {
                writeln!(out, "{note} {id}")?;
            }
        }
        Some(NotesCommand::List {
            object: Some(object),
        }) => {
            let id = target(Some(object))?;
            let notes = repo.notes_list(&name)?;
            let Some(note) = notes.get(&id) else {
                diagnostic!("error: no note found for object {id}.");
                return Ok(1);
            };
            writeln!(out, "{note}")?;
        }
        Some(NotesCommand::Show { object }) => {
            let id = target(object.as_ref())?;
            let Some(note) = repo.note_content(&name, id)? else {
                diagnostic!("error: no note found for object {id}.");
                return Ok(1);
            };
            out.write_all(&note)?;
        }
        Some(NotesCommand::Add {
            force,
            allow_empty,
            input,
            object,
        }) => {
            let id = target(object.as_ref())?;
            let old = repo.notes_tip(&name)?;
            let content = match message(input)? {
                Some(message) => message,
                None if *allow_empty => Vec::new(),
                None => {
                    let initial = repo.note_content(&name, id)?;
                    if initial.is_some() && !force {
                        return Err(Error::from(rgit_core::write::NoteConflict::Exists(id)).into());
                    }
                    edit(initial.as_deref().unwrap_or_default())?
                }
            };
            let action = if *allow_empty && content.is_empty() {
                NoteEdit::AddEmpty { force: *force }
            } else {
                NoteEdit::Add {
                    message: &content,
                    force: *force,
                }
            };
            repo.edit_note_at(
                &name,
                id,
                action,
                Some(old),
                &integration_request(repo, &[])?,
            )?;
        }
        Some(NotesCommand::Append { input, object }) => {
            let id = target(object.as_ref())?;
            let old = repo.notes_tip(&name)?;
            let content = match message(input)? {
                Some(content) => content,
                None => edit(&[])?,
            };
            repo.edit_note_at(
                &name,
                id,
                NoteEdit::Append(&content),
                Some(old),
                &integration_request(repo, &[])?,
            )?;
        }
        Some(NotesCommand::Copy { force, from, to }) => {
            repo.copy_note(
                &name,
                target(Some(from))?,
                target(Some(to))?,
                *force,
                &integration_request(repo, &[])?,
            )?;
        }
        Some(NotesCommand::Edit { object }) => {
            let id = target(object.as_ref())?;
            let old = repo.notes_tip(&name)?;
            let content = edit(&repo.note_content(&name, id)?.unwrap_or_default())?;
            repo.edit_note_at(
                &name,
                id,
                NoteEdit::Add {
                    message: &content,
                    force: true,
                },
                Some(old),
                &integration_request(repo, &[])?,
            )?;
        }
        Some(NotesCommand::Remove { objects }) => {
            let ids = if objects.is_empty() {
                vec![target(None)?]
            } else {
                objects
                    .iter()
                    .map(|object| Ok(repo.parse_ref_edit_oid(os_bytes(object)?)?))
                    .collect::<Result<_>>()?
            };
            repo.remove_notes(&name, &ids, &integration_request(repo, &[])?)?;
        }
        Some(NotesCommand::Prune { dry_run, verbose }) => {
            let request = (!*dry_run)
                .then(|| integration_request(repo, &[]))
                .transpose()?;
            let pruned = repo.prune_notes(&name, request.as_ref())?;
            if *dry_run || verbose.is_verbose() {
                // Git reports pruned targets in reverse object ID order.
                for id in pruned.into_iter().rev() {
                    writeln!(out, "{id}")?;
                }
            }
        }
        Some(NotesCommand::Merge {
            quiet,
            verbose,
            strategy,
            source,
            commit,
            abort,
        }) => {
            let is_quiet = quiet.is_quiet();
            let _is_verbose = verbose.is_verbose();
            if *abort {
                repo.finish_notes_merge(None)?;
                return Ok(0);
            }
            let request = integration_request(repo, &[])?;
            if *commit {
                repo.finish_notes_merge(Some(&request))?;
                return Ok(0);
            }
            let source = repo.notes_ref(Some(os_bytes(
                source
                    .as_deref()
                    .ok_or("notes merge requires a source ref")?,
            )?))?;
            let configured = || -> Result<NoteStrategy> {
                let setting =
                    |sub| crate::external_git::setting(&settings, b"notes", sub, b"mergestrategy");
                let Some(entry) =
                    setting(name.strip_prefix(b"refs/notes/")).or_else(|| setting(None))
                else {
                    return Ok(NoteStrategy::Manual);
                };
                let value = std::str::from_utf8(entry.entry.value.as_deref().unwrap_or_default())?;
                Ok(<NoteStrategy as ValueEnum>::from_str(value, true)?)
            };
            let mode = match strategy {
                Some(mode) => *mode,
                None => configured()?,
            };
            let strategy = match mode {
                NoteStrategy::Manual => NotesMerge::Manual,
                NoteStrategy::Ours => NotesMerge::Ours,
                NoteStrategy::Theirs => NotesMerge::Theirs,
                NoteStrategy::Union => NotesMerge::Union,
                NoteStrategy::CatSortUniq => NotesMerge::CatSortUniq,
            };
            let conflict =
                repo.merge_notes(&name, &source, strategy, &request, |id, conflict| {
                    let action = match strategy {
                        NotesMerge::Manual => "Auto-merging notes",
                        NotesMerge::Ours => "Using local notes",
                        NotesMerge::Theirs => "Using remote notes",
                        NotesMerge::Union => "Concatenating local and remote notes",
                        NotesMerge::CatSortUniq => {
                            "Concatenating unique lines in local and remote notes"
                        }
                    };
                    if !is_quiet {
                        writeln!(out, "{action} for {id}")?;
                    }
                    if conflict {
                        writeln!(
                            out,
                            "CONFLICT (content): Merge conflict in notes for object {id}"
                        )?;
                    }
                    Ok(())
                })?;
            if conflict {
                diagnostic!(
                    "Automatic notes merge failed. Fix conflicts in NOTES_MERGE_WORKTREE and commit the result with 'git notes merge --commit', or abort the merge with 'git notes merge --abort'."
                );
                return Ok(1);
            }
        }
    }
    Ok(0)
}

fn replace(repo: &Repository, args: &Replace, out: &mut impl Write) -> Result<()> {
    let names: Vec<&[u8]> = args
        .operands
        .iter()
        .map(|name| os_bytes(name).map(AsRef::as_ref))
        .collect::<Result<_>>()?;
    if args.list
        || args.format.is_some()
        || (names.len() < 2 && !args.graft && !args.delete && !args.force)
    {
        if names.len() > 1 {
            return Err("replace --list accepts one pattern".into());
        }
        let format = args.format.unwrap_or(ReplacementFormat::Short);
        let pattern = names.first().copied().unwrap_or(b"*");
        for row in repo.replacements(pattern, matches!(format, ReplacementFormat::Long))? {
            let old = row.original;
            let new = row.replacement;
            match format {
                ReplacementFormat::Short => writeln!(out, "{old}")?,
                ReplacementFormat::Medium => writeln!(out, "{old} -> {new}")?,
                ReplacementFormat::Long => {
                    let (original, replacement) = row.kinds.unwrap_or_default();
                    let name =
                        |kind: Option<ObjectKind>| kind.map_or("unknown", ObjectKind::as_str);
                    writeln!(
                        out,
                        "{old} ({}) -> {new} ({})",
                        name(original),
                        name(replacement)
                    )?;
                }
            }
        }
        return Ok(());
    }
    let log = RefLog {
        committer: ref_committer(repo)?,
        message: b"replace".to_vec(),
    };
    match names.as_slice() {
        [_, ..] if args.delete => {
            for id in repo.delete_replacements(&names, &log)? {
                writeln!(out, "Deleted replace ref '{id}'")?;
            }
        }
        [original, parents @ ..] if args.graft => {
            repo.graft_replacement(BStr::new(original), parents, args.force, &log)?;
        }
        [original, replacement] if !args.graft && !args.delete => {
            repo.set_replacement(
                BStr::new(original),
                BStr::new(replacement),
                args.force,
                &log,
            )?;
        }
        _ => {
            return Err(
                "replace requires an object and replacement, a graft commit, or objects to delete"
                    .into(),
            );
        }
    }
    Ok(())
}

#[derive(Args)]
pub(crate) struct CreateRef {
    #[arg(long)]
    message: Option<OsString>,
    #[arg(long)]
    no_deref: bool,
    #[arg(long)]
    create_reflog: bool,
    name: OsString,
    new: OsString,
}

#[derive(Args)]
pub(crate) struct DeleteRef {
    #[arg(long)]
    message: Option<OsString>,
    #[arg(long)]
    no_deref: bool,
    name: OsString,
    old: Option<OsString>,
}

#[derive(Args)]
pub(crate) struct RenameRef {
    #[arg(long)]
    message: Option<OsString>,
    old: OsString,
    new: OsString,
}

fn ref_message(message: Option<&OsString>) -> Result<Vec<u8>> {
    match message {
        Some(reason) if reason.is_empty() => {
            Err("refusing to perform update with empty message".into())
        }
        Some(reason) => Ok(os_bytes(reason)?.to_vec()),
        None => Ok(Vec::new()),
    }
}

pub(crate) fn change_ref(directory: &Path, action: &crate::RefsCommand) -> Result<u8> {
    use crate::RefsCommand;
    let repo = Repository::discover_scripting(directory)?;
    let (fields, reason, no_deref, create_reflog) = match action {
        RefsCommand::Create(args) => (
            vec![
                b"create".to_vec(),
                os_bytes(&args.name)?.to_vec(),
                os_bytes(&args.new)?.to_vec(),
            ],
            &args.message,
            args.no_deref,
            args.create_reflog,
        ),
        RefsCommand::Delete(args) => {
            let mut fields = vec![b"delete".to_vec(), os_bytes(&args.name)?.to_vec()];
            if let Some(old) = &args.old {
                fields.push(os_bytes(old)?.to_vec());
            }
            (fields, &args.message, args.no_deref, false)
        }
        RefsCommand::Rename(args) => {
            let message = ref_message(args.message.as_ref())?;
            rgit_core::write::LocalRepository::discover_ergonomics(directory)?.rename_reference(
                os_bytes(&args.old)?,
                os_bytes(&args.new)?,
                &message,
            )?;
            return Ok(0);
        }
        RefsCommand::Optimize(_)
        | RefsCommand::Verify { .. }
        | RefsCommand::List(_)
        | RefsCommand::Exists(_)
        | RefsCommand::Update(_)
        | RefsCommand::Migrate { .. } => unreachable!("only called for create, delete and rename"),
    };
    let log = RefLog {
        committer: ref_committer(&repo)?,
        message: ref_message(reason.as_ref())?,
    };
    let mut edit = ref_edit(&repo, &fields, false, no_deref)?;
    if matches!(edit.edit.action, RefAction::Set(id) if id.is_null())
        || matches!(
            (edit.edit.action, &edit.edit.expected),
            (RefAction::Delete, RefExpectation::MustNotExist)
        )
    {
        return Err("cannot create or delete reference with null object ID".into());
    }
    edit.create_reflog = create_reflog;
    if let Err(error) = repo.edit_single_ref(edit, &log) {
        diagnostic!("error: {error}");
        return Ok(1);
    }
    Ok(0)
}

pub(crate) fn ref_committer(repo: &Repository) -> Result<rgit_core::write::Signature> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    Ok(
        if repo.config_bytes("user.name").is_none()
            && rgit_core::environment::var_os("GIT_COMMITTER_NAME").is_none()
        {
            rgit_core::write::Signature {
                name: b"rgit".to_vec(),
                email: b"rgit@localhost".to_vec(),
                seconds: now,
                offset_minutes: 0,
            }
        } else {
            identity(repo, "COMMITTER", now)?
        },
    )
}

pub(crate) fn update_ref(
    repo: &Repository,
    args: &UpdateRef,
    out: &mut impl Write,
    refs_command: bool,
) -> Result<()> {
    let committer = ref_committer(repo)?;
    let log = RefLog {
        committer,
        message: ref_message(args.reason.as_ref())?,
    };
    if args.stdin {
        update_stream(repo, &log, args, crate::runner::stdin(), out)
    } else {
        let mut fields = bytes(&args.operands)?;
        if args.delete {
            fields.insert(0, b"delete".to_vec());
        } else {
            fields.insert(0, b"update".to_vec());
        }
        let mut edit = ref_edit(repo, &fields, false, args.no_deref)?;
        edit.create_reflog = args.create_reflog;
        match repo.edit_single_ref(edit, &log) {
            // Keep corrupt storage fatal. An ordinary failed comparison in
            // refs update, like a refused single deletion, is a nonfatal error.
            Err(error)
                if args.delete || refs_command && matches!(error, Error::RefConflict { .. }) =>
            {
                Err(crate::PathspecReport {
                    message: format!("error: {error}"),
                    code: 1,
                }
                .into())
            }
            result => result.map_err(Into::into),
        }
    }
}

fn ref_edit(
    repo: &Repository,
    fields: &[Vec<u8>],
    nul: bool,
    no_deref: bool,
) -> Result<RefCommand> {
    let invalid = || "invalid update-ref command";
    let [verb, name, args @ ..] = fields else {
        return Err(invalid().into());
    };
    let oid = |raw: &[u8]| repo.parse_ref_edit_oid(BStr::new(raw));
    let expect = |raw: Option<&Vec<u8>>| -> Result<RefExpectation> {
        match raw.map(Vec::as_slice) {
            None => Ok(RefExpectation::Any),
            Some(b"") => Ok(RefExpectation::MustNotExist),
            Some(bytes) => {
                let id = oid(bytes)?;
                Ok(if id.is_null() {
                    RefExpectation::MustNotExist
                } else {
                    RefExpectation::MustEqual(id)
                })
            }
        }
    };
    let mut symbolic = None;
    let (action, expected) = match (verb.as_slice(), args) {
        (b"update", [new, old @ ..]) if old.len() <= 1 => {
            let new = if nul && new.is_empty() {
                None
            } else {
                Some(oid(new)?)
            };
            let action = new
                .filter(|id| !id.is_null())
                .map_or(RefAction::Delete, RefAction::Set);
            (action, expect(old.first())?)
        }
        (b"create", [new]) => (RefAction::Set(oid(new)?), RefExpectation::MustNotExist),
        (b"delete", old) if old.len() <= 1 => (RefAction::Delete, expect(old.first())?),
        (b"verify", old) if old.len() <= 1 => (
            RefAction::Verify,
            if old.is_empty() {
                RefExpectation::MustNotExist
            } else {
                expect(old.first())?
            },
        ),
        (b"symref-create", [new]) => {
            symbolic = Some(SymbolicEdit {
                target: Some(new.clone()),
                expected_target: None,
            });
            (RefAction::Verify, RefExpectation::MustNotExist)
        }
        (b"symref-update", [new, old @ ..]) => {
            let (target, expected) = match old {
                [] => (None, RefExpectation::Any),
                [kind, value] if kind == b"ref" => (Some(value.clone()), RefExpectation::Any),
                [kind, value] if kind == b"oid" => (None, expect(Some(value))?),
                _ => return Err(invalid().into()),
            };
            symbolic = Some(SymbolicEdit {
                target: Some(new.clone()),
                expected_target: target,
            });
            (RefAction::Verify, expected)
        }
        (b"symref-delete" | b"symref-verify", old) if no_deref && old.len() <= 1 => {
            symbolic = Some(SymbolicEdit {
                target: None,
                expected_target: old.first().cloned(),
            });
            if verb == b"symref-delete" {
                (RefAction::Delete, RefExpectation::Any)
            } else {
                let expected = if old.is_empty() {
                    RefExpectation::MustNotExist
                } else {
                    RefExpectation::Any
                };
                (RefAction::Verify, expected)
            }
        }
        (b"symref-delete" | b"symref-verify", _) if !no_deref => {
            return Err(format!("{}: cannot operate with deref mode", BStr::new(verb)).into());
        }
        _ => return Err(invalid().into()),
    };
    Ok(RefCommand {
        edit: RefEdit {
            name: name.clone(),
            action,
            expected,
        },
        no_deref,
        create_reflog: false,
        symbolic,
    })
}

fn read_field(input: &mut impl BufRead, delimiter: u8) -> io::Result<Option<Vec<u8>>> {
    let mut field = Vec::new();
    if input.read_until(delimiter, &mut field)? == 0 {
        return Ok(None);
    }
    if field.pop() != Some(delimiter) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unterminated input record",
        ));
    }
    Ok(Some(field))
}

fn record(input: &mut impl BufRead, nul: bool) -> io::Result<Option<Vec<Vec<u8>>>> {
    let delimiter = if nul { 0 } else { b'\n' };
    let mut line = Vec::new();
    if input.read_until(delimiter, &mut line)? == 0 {
        return Ok(None);
    }
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "malformed update-ref record");
    if line.pop() != Some(delimiter) {
        return Err(invalid());
    }
    if nul {
        let mut parts = line
            .splitn(2, |&byte| byte == b' ')
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        if parts.len() == 2 {
            let mut field = || read_field(input, 0)?.ok_or_else(invalid);
            match parts[0].as_slice() {
                b"update" => {
                    parts.push(field()?);
                    let old = field()?;
                    if !old.is_empty() {
                        parts.push(old);
                    }
                }
                b"create" | b"verify" | b"symref-create" => parts.push(field()?),
                b"delete" | b"symref-delete" | b"symref-verify" => {
                    let old = field()?;
                    if !old.is_empty() {
                        parts.push(old);
                    }
                }
                b"symref-update" => {
                    parts.push(field()?);
                    let kind = field()?;
                    if !kind.is_empty() {
                        parts.push(kind);
                        parts.push(field()?);
                    }
                }
                b"option" => {}
                _ => return Err(invalid()),
            }
        }
        return Ok(Some(parts));
    }
    let mut parts = Vec::new();
    let mut rest = line.as_slice();
    while !rest.is_empty() {
        if rest.starts_with(b"\"") {
            let (value, tail) = rgit_core::plumbing::quoted_path(rest).map_err(io::Error::other)?;
            parts.push(value);
            if !tail.is_empty() && !tail.starts_with(b" ") {
                return Err(invalid());
            }
            rest = tail;
        } else {
            let end = rest.iter().position(|&b| b == b' ').unwrap_or(rest.len());
            if end == 0 {
                return Err(invalid());
            }
            parts.push(rest[..end].to_vec());
            rest = &rest[end..];
        }
        rest = rest.strip_prefix(b" ").unwrap_or(rest);
    }
    if parts.is_empty() {
        return Err(invalid());
    }
    Ok(Some(parts))
}

fn update_stream(
    repo: &Repository,
    log: &RefLog,
    args: &UpdateRef,
    mut input: impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    let mut edits = Vec::new();
    #[derive(PartialEq)]
    enum Transaction {
        Implicit,
        Started,
        Closed,
    }
    let mut state = Transaction::Implicit;
    let nul = args.nul;
    let no_deref = args.no_deref;
    let mut literal = no_deref;
    while let Some(fields) = record(&mut input, nul)? {
        let response = match fields.as_slice() {
            [verb, mode] if verb == b"option" && mode == b"no-deref" => {
                literal = true;
                continue;
            }
            [verb] if verb == b"start" && state != Transaction::Started => {
                state = Transaction::Started;
                "start: ok"
            }
            _ if state == Transaction::Closed => return Err("transaction is closed".into()),
            [verb] if verb == b"prepare" => {
                let mut explicit = true;
                let committed = repo.transact_refs(&edits, log, || {
                    writeln!(out, "prepare: ok")?;
                    out.flush()?;
                    match record(&mut input, nul)?.as_deref() {
                        Some([verb]) if verb == b"commit" => Ok(true),
                        Some([verb]) if verb == b"abort" => Ok(false),
                        None => {
                            explicit = false;
                            Ok(false)
                        }
                        _ => Err(Error::UnsupportedCapability(
                            "prepared transaction requires commit or abort",
                        )),
                    }
                })?;
                edits.clear();
                state = Transaction::Closed;
                if !explicit {
                    return Ok(());
                }
                if committed { "commit: ok" } else { "abort: ok" }
            }
            [verb] if verb == b"commit" => {
                repo.transact_refs(&edits, log, || Ok(true))?;
                edits.clear();
                state = Transaction::Closed;
                "commit: ok"
            }
            [verb] if verb == b"abort" => {
                edits.clear();
                state = Transaction::Closed;
                "abort: ok"
            }
            _ => {
                let mut edit = ref_edit(repo, &fields, nul, literal)?;
                edit.create_reflog = args.create_reflog;
                edits.push(edit);
                literal = no_deref;
                continue;
            }
        };
        writeln!(out, "{response}")?;
        out.flush()?;
    }
    if state == Transaction::Implicit && !edits.is_empty() {
        repo.transact_refs(&edits, log, || Ok(true))?;
    }
    Ok(())
}

fn last_modified(directory: &Path, args: &LastModifiedArgs, out: &mut impl Write) -> Result<u8> {
    let repo = Repository::discover_scripting(directory)?;
    let prefix = crate::ergonomics_cli::prefix(&repo, directory)?;

    let (raw_revs, raw_paths): (Vec<Vec<u8>>, Vec<Vec<u8>>) =
        if args.path_separator || !args.paths.is_empty() {
            (bytes(&args.operands)?, bytes(&args.paths)?)
        } else if args.operands.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let ops = bytes(&args.operands)?;
            let first = &ops[0];
            let first_is_rev = first == b"HEAD"
                || first.starts_with(b"^")
                || first.windows(2).any(|w| w == b"..")
                || repo
                    .object_data(BStr::new(first), ObjectKind::Commit)
                    .is_ok();
            if first_is_rev {
                (vec![first.clone()], ops[1..].to_vec())
            } else {
                (Vec::new(), ops)
            }
        };

    let mut normalized_paths = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        if prefix.is_empty() || raw.starts_with(b":") {
            normalized_paths.push(raw);
        } else if raw == b"." || raw == b"./" {
            normalized_paths.push(prefix.clone());
        } else {
            let stripped = raw.strip_prefix(b"./").unwrap_or(&raw);
            let mut joined = Vec::with_capacity(prefix.len() + stripped.len());
            joined.extend_from_slice(&prefix);
            joined.extend_from_slice(stripped);
            normalized_paths.push(joined);
        }
    }

    let options = rgit_core::last_modified::LastModifiedOptions {
        recursive: args.recursive,
        show_trees: args.show_trees,
        max_depth: args.max_depth,
        revisions: raw_revs,
        paths: normalized_paths,
    };
    let entries = repo.last_modified(&options)?;
    for entry in entries {
        if entry.boundary {
            out.write_all(b"^")?;
        }
        write!(out, "{}\t", entry.commit)?;
        write_entry_path(out, &entry.path, args.nul, false)?;
    }
    Ok(0)
}

fn prune_packed(directory: &Path, args: &PrunePackedArgs, out: &mut impl Write) -> Result<u8> {
    let repo = rgit_core::maintenance::discover(directory)?;
    let report = repo.prune_packed(args.dry_run)?;
    if args.dry_run {
        let objects_dir = repo.common_dir().join("objects");
        let display_dir = match objects_dir.strip_prefix(directory) {
            Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().replace('\\', "/"),
            _ => objects_dir.to_string_lossy().replace('\\', "/"),
        };
        for rel_path in &report.paths {
            out.write_all(b"rm -f ")?;
            out.write_all(display_dir.as_bytes())?;
            out.write_all(b"/")?;
            out.write_all(rel_path)?;
            out.write_all(b"\n")?;
        }
    }
    let _ = args.quiet;
    Ok(0)
}

fn show_index(directory: &Path, args: &ShowIndexArgs, out: &mut impl Write) -> Result<u8> {
    use rgit_core::store::HashKind;
    let hash = match args.object_format.as_deref() {
        Some("sha1") => HashKind::Sha1,
        Some("sha256") => HashKind::Sha256,
        Some(other) => return Err(format!("unknown hash algorithm '{other}'").into()),
        None => Repository::discover_scripting(directory)
            .ok()
            .map_or(HashKind::Sha1, |repo| repo.object_hash()),
    };
    let raw = stdin_bytes()?;
    let entries = rgit_core::plumbing::parse_pack_index(&raw, hash)?;
    for entry in entries {
        writeln!(out, "{} {} ({:08x})", entry.offset, entry.id, entry.crc32)?;
    }
    Ok(0)
}

fn unpack_file(directory: &Path, args: &UnpackFileArgs, out: &mut impl Write) -> Result<u8> {
    let repo = Repository::discover_scripting(directory)?;
    let data = repo.read_blob(os_bytes(&args.blob)?)?;
    let name = rgit_core::plumbing::write_unpack_file(directory, &data)?;
    writeln!(out, "{name}")?;
    Ok(0)
}

fn get_tar_commit_id(out: &mut impl Write) -> Result<u8> {
    // A tar archive from `git archive` places its PAX global header in the
    // first 512-byte header block followed by its data block(s). Read bounded
    // prefix bytes so arbitrarily large archives do not need to be buffered.
    const MAX_PAX_READ: usize = 1024 * 1024;
    let mut stdin = crate::runner::stdin();
    let mut buf = Vec::with_capacity(1024);
    let mut header = [0u8; 512];
    let mut filled = 0;
    while filled < 512 {
        let n = stdin.read(&mut header[filled..])?;
        if n == 0 {
            return Ok(1);
        }
        filled += n;
    }
    if header[156] != b'g' {
        return Ok(1);
    }
    buf.extend_from_slice(&header);
    // Read up to MAX_PAX_READ additional bytes to cover the PAX payload.
    let mut chunk = [0u8; 4096];
    let mut extra = 0usize;
    while extra < MAX_PAX_READ {
        let want = chunk.len().min(MAX_PAX_READ - extra);
        let n = stdin.read(&mut chunk[..want])?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        extra += n;
        // Fast path: once we have at least 1024 bytes, check if the PAX header
        // is already complete so we do not read the entire archive payload.
        if let Some(oid) = rgit_core::plumbing::tar_commit_id(&buf) {
            writeln!(out, "{oid}")?;
            return Ok(0);
        }
    }
    if let Some(oid) = rgit_core::plumbing::tar_commit_id(&buf) {
        writeln!(out, "{oid}")?;
        return Ok(0);
    }
    Ok(1)
}
