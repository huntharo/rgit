use std::{
    ffi::OsString,
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

use clap::Args;
use rgit_core::{Repository, maintenance::PruneOptions, store::config_stack::matches_key};

use crate::Result;

#[derive(Args)]
pub struct PruneArgs {
    #[arg(short = 'n', long)]
    dry_run: bool,
    #[arg(short, long)]
    verbose: bool,
    #[arg(long, value_name = "TIME")]
    expire: Option<String>,
    #[arg(long)]
    exclude_promisor_objects: bool,
    #[arg(long, overrides_with = "no_progress")]
    progress: bool,
    #[arg(long)]
    no_progress: bool,
}

pub fn prune(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    args: &PruneArgs,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    let settings = repo.config_stack(directory, None, true, overrides)?;
    let mut expire = args.expire.as_deref();
    for setting in settings.iter().rev() {
        if matches_key(&setting.entry, b"gc.recentObjectsHook")? {
            return Err("prune cannot honor gc.recentObjectsHook".into());
        }
        if expire.is_none() && matches_key(&setting.entry, b"gc.pruneExpire")? {
            expire = Some(std::str::from_utf8(
                setting
                    .entry
                    .value
                    .as_deref()
                    .ok_or("missing gc.pruneExpire value")?,
            )?);
        }
    }
    let start = Instant::now();
    let report = repo.prune(PruneOptions {
        dry_run: args.dry_run,
        expire,
        exclude_promisor_objects: args.exclude_promisor_objects,
    })?;
    if args.progress && start.elapsed() >= Duration::from_secs(2) {
        writeln!(err, "Checking connectivity: {}, done.", report.reachable)?;
    }
    if args.dry_run || args.verbose {
        for (id, kind) in report.objects {
            writeln!(out, "{id} {kind}")?;
        }
    }
    Ok(0)
}
