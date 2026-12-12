use std::{
    ffi::OsString,
    io::{self, Write},
    path::{Path, PathBuf},
};

use clap::{Args, ValueEnum};
use rgit_core::{
    BStr, Repository,
    write::fast_io::{ExportOptions, ImportOptions, Reencode, SignedCommits, SignedTags},
};

use crate::{Command, Result, os_bytes};

#[derive(Args)]
pub struct Import {
    #[arg(long)]
    force: bool,
    #[arg(long)]
    quiet: bool,
    #[arg(long)]
    stats: bool,
    #[arg(long)]
    import_marks: Option<PathBuf>,
    #[arg(long, conflicts_with = "import_marks")]
    import_marks_if_exists: Option<PathBuf>,
    #[arg(long)]
    export_marks: Option<PathBuf>,
    #[arg(long)]
    done: bool,
    #[arg(long, value_enum, default_value = "verbatim")]
    signed_commits: SignedCommitMode,
}

#[derive(Clone, Copy, ValueEnum)]
enum SignedCommitMode {
    Verbatim,
    WarnVerbatim,
    Strip,
    WarnStrip,
    Abort,
}

#[derive(Clone, Copy, ValueEnum)]
enum Signed {
    Abort,
    Verbatim,
    WarnVerbatim,
    Strip,
}

#[derive(Clone, Copy, ValueEnum)]
enum Encoding {
    Yes,
    No,
    Abort,
}

#[derive(Args)]
pub struct Export {
    #[arg(long)]
    all: bool,
    #[arg(long)]
    branches: bool,
    #[arg(long)]
    tags: bool,
    #[arg(long)]
    remotes: bool,
    #[arg(long, value_enum, default_value = "abort")]
    signed_tags: Signed,
    #[arg(long, value_enum, default_value = "abort")]
    reencode: Encoding,
    #[arg(long)]
    import_marks: Option<PathBuf>,
    #[arg(long)]
    export_marks: Option<PathBuf>,
    #[arg(long)]
    no_data: bool,
    #[arg(long)]
    anonymize: bool,
    revisions: Vec<OsString>,
}

pub fn run(
    command: &Command,
    directory: &Path,
    output: &mut impl Write,
    mut err: &mut impl Write,
) -> Result<Option<u8>> {
    let relative = |path: &Option<PathBuf>| path.as_ref().map(|path| directory.join(path));
    match command {
        Command::FastImport(args) => {
            let repo = Repository::discover_scripting(directory)?;
            let stats = repo.fast_import(
                io::stdin().lock(),
                &ImportOptions {
                    force: args.force,
                    import_marks_if_exists: relative(&args.import_marks_if_exists).as_deref(),
                    require_done: args.done,
                    import_marks: relative(&args.import_marks).as_deref(),
                    export_marks: relative(&args.export_marks).as_deref(),
                    signed_commits: match args.signed_commits {
                        SignedCommitMode::Verbatim => SignedCommits::Verbatim,
                        SignedCommitMode::WarnVerbatim => SignedCommits::WarnVerbatim,
                        SignedCommitMode::Strip => SignedCommits::Strip,
                        SignedCommitMode::WarnStrip => SignedCommits::WarnStrip,
                        SignedCommitMode::Abort => SignedCommits::Abort,
                    },
                },
            )?;
            for warning in &stats.warnings {
                writeln!(err, "warning: {warning}")?;
            }
            if args.stats || (!args.quiet && (stats.show_stats || !stats.quiet)) {
                writeln!(
                    err,
                    "fast-import published {} objects and {} ref updates",
                    stats.objects, stats.refs
                )?;
            }
        }
        Command::FastExport(args) => {
            let repo = Repository::discover_scripting(directory)?;
            let revisions = args
                .revisions
                .iter()
                .map(|revision| os_bytes(revision).map(BStr::new))
                .collect::<Result<Vec<_>>>()?;
            repo.fast_export(
                &ExportOptions {
                    all: args.all,
                    branches: args.branches,
                    tags: args.tags,
                    remotes: args.remotes,
                    revisions: &revisions,
                    signed_tags: match args.signed_tags {
                        Signed::Abort => SignedTags::Abort,
                        Signed::Verbatim => SignedTags::Verbatim,
                        Signed::WarnVerbatim => SignedTags::WarnVerbatim,
                        Signed::Strip => SignedTags::Strip,
                    },
                    reencode: match args.reencode {
                        Encoding::Yes => Reencode::Yes,
                        Encoding::No => Reencode::No,
                        Encoding::Abort => Reencode::Abort,
                    },
                    no_data: args.no_data,
                    anonymize: args.anonymize,
                    import_marks: relative(&args.import_marks).as_deref(),
                    export_marks: relative(&args.export_marks).as_deref(),
                },
                output,
                &mut err,
            )?;
        }
        _ => return Ok(None),
    }
    Ok(Some(0))
}
