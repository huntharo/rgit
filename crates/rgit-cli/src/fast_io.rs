use std::{
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
};

use clap::{Args, ValueEnum};
use rgit_core::{
    BStr, Repository,
    write::fast_io::{ExportOptions, ImportOptions, Reencode, SignedCommits, SignedTags},
};

use crate::{Command, Result, TransferCommand, os_bytes};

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
    signed_commits: Signed,
    #[arg(long, value_enum, default_value = "verbatim")]
    signed_tags: Signed,
}

#[derive(Clone, Copy, ValueEnum)]
enum Signed {
    Verbatim,
    WarnVerbatim,
    Strip,
    WarnStrip,
    Abort,
}

impl From<Signed> for SignedTags {
    fn from(mode: Signed) -> Self {
        match mode {
            Signed::Abort => Self::Abort,
            Signed::Verbatim => Self::Verbatim,
            Signed::WarnVerbatim => Self::WarnVerbatim,
            Signed::Strip => Self::Strip,
            Signed::WarnStrip => Self::WarnStrip,
        }
    }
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
        Command::Transfer(TransferCommand::FastImport(args)) => {
            let repo = Repository::discover_scripting(directory)?;
            let stats = repo.fast_import(
                std::io::BufReader::with_capacity(256 * 1024, crate::runner::stdin()),
                &ImportOptions {
                    force: args.force,
                    import_marks_if_exists: relative(&args.import_marks_if_exists).as_deref(),
                    require_done: args.done,
                    import_marks: relative(&args.import_marks).as_deref(),
                    export_marks: relative(&args.export_marks).as_deref(),
                    signed_tags: Some(args.signed_tags.into()),
                    signed_commits: match args.signed_commits {
                        Signed::Verbatim => SignedCommits::Verbatim,
                        Signed::WarnVerbatim => SignedCommits::WarnVerbatim,
                        Signed::Strip => SignedCommits::Strip,
                        Signed::WarnStrip => SignedCommits::WarnStrip,
                        Signed::Abort => SignedCommits::Abort,
                    },
                },
            )?;
            for warning in &stats.warnings {
                err.write_all(b"warning: ")?;
                err.write_all(warning)?;
                err.write_all(b"\n")?;
            }
            if args.stats || (!args.quiet && (stats.show_stats || !stats.quiet)) {
                writeln!(
                    err,
                    "fast-import published {} objects and {} ref updates",
                    stats.objects, stats.refs
                )?;
            }
        }
        Command::Transfer(TransferCommand::FastExport(args)) => {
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
                    signed_tags: args.signed_tags.into(),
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
