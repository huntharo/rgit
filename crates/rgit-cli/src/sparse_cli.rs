use std::{
    ffi::OsString,
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use rgit_core::{
    BStr, Repository,
    check_meta::decode_path_line,
    write::{SparseAction, SparseOptions},
};

use crate::{Result, os_bytes, repo_relative, worktree_prefix};

const MAX_INPUT: usize = 8 * 1024 * 1024;

#[derive(Subcommand)]
#[command(defer = true)]
pub enum SparseCheckout {
    Init {
        #[command(flatten)]
        mode: Mode,
        #[command(flatten)]
        index: IndexMode,
    },
    Set {
        #[command(flatten)]
        mode: Mode,
        #[command(flatten)]
        index: IndexMode,
        #[arg(long, conflicts_with = "patterns")]
        stdin: bool,
        #[arg(long)]
        skip_checks: bool,
        patterns: Vec<OsString>,
    },
    Add {
        #[arg(long, conflicts_with = "patterns")]
        stdin: bool,
        #[arg(required_unless_present = "stdin")]
        patterns: Vec<OsString>,
    },
    List,
    Reapply {
        #[command(flatten)]
        index: IndexMode,
    },
    Disable,
    CheckRules(Box<CheckRules>),
}

#[derive(Args)]
pub struct CheckRules {
    #[command(flatten)]
    mode: Mode,
    #[arg(long)]
    rules_file: Option<PathBuf>,
    #[arg(short)]
    z: bool,
    #[arg(long, conflicts_with = "paths")]
    stdin: bool,
    paths: Vec<OsString>,
}

#[derive(Args)]
pub struct Mode {
    #[arg(long, conflicts_with = "no_cone")]
    cone: bool,
    #[arg(long)]
    no_cone: bool,
}

#[derive(Args)]
pub struct IndexMode {
    #[arg(long, conflicts_with = "no_sparse_index")]
    sparse_index: bool,
    #[arg(long)]
    no_sparse_index: bool,
}

impl Mode {
    fn value(&self) -> Option<bool> {
        mode(self.cone, self.no_cone)
    }
}

impl IndexMode {
    fn options(&self, skip_checks: bool) -> SparseOptions {
        SparseOptions {
            sparse_index: mode(self.sparse_index, self.no_sparse_index),
            skip_checks,
        }
    }
}

fn mode(enable: bool, disable: bool) -> Option<bool> {
    if enable {
        Some(true)
    } else if disable {
        Some(false)
    } else {
        None
    }
}

pub fn run(
    action: &SparseCheckout,
    repo: &Repository,
    directory: &Path,
    out: &mut impl Write,
) -> Result<u8> {
    let patterns = |mode: Option<bool>, stdin: bool, raw: &[OsString]| {
        let cone = mode.map_or_else(|| repo.sparse_checkout_cone(), Ok)?;
        let prefix = if cone {
            worktree_prefix(repo, directory)?
        } else {
            Vec::new()
        };
        operands(raw, stdin, false, cone)?
            .into_iter()
            .map(|raw| {
                if cone {
                    repo_relative(&prefix, BStr::new(&raw))
                } else {
                    Ok(raw)
                }
            })
            .collect::<Result<Vec<_>>>()
    };
    match action {
        SparseCheckout::Init { mode, index } => repo
            .sparse_checkout_with_options(SparseAction::Init(mode.value()), index.options(false))?,
        SparseCheckout::Set {
            mode,
            index,
            stdin,
            skip_checks,
            patterns: args,
        } => {
            repo.sparse_checkout_with_options(
                SparseAction::Set(mode.value(), &patterns(mode.value(), *stdin, args)?),
                index.options(*skip_checks),
            )?;
        }
        SparseCheckout::Add {
            stdin,
            patterns: args,
        } => {
            repo.sparse_checkout(SparseAction::Add(&patterns(None, *stdin, args)?))?;
        }
        SparseCheckout::List => {
            for path in repo.sparse_checkout_list()? {
                crate::write_entry_path(out, &path, false, false)?;
            }
        }
        SparseCheckout::Reapply { index } => {
            repo.sparse_checkout_with_options(SparseAction::Reapply, index.options(false))?;
        }
        SparseCheckout::Disable => repo.sparse_checkout(SparseAction::Disable)?,
        SparseCheckout::CheckRules(args) => {
            let CheckRules {
                mode,
                rules_file,
                z,
                stdin,
                paths,
            } = args.as_ref();
            let rules = rules_file
                .as_ref()
                .map(|path| {
                    let reader = BufReader::new(File::open(directory.join(path))?);
                    read_rows(reader, false, mode.value().unwrap_or(true))
                })
                .transpose()?;
            let paths = operands(paths, *stdin || paths.is_empty(), *z, true)?;
            for i in repo.sparse_check_rules(mode.value(), rules.as_deref(), &paths)? {
                crate::write_entry_path(out, &paths[i], *z, false)?;
            }
        }
    }
    Ok(0)
}

fn operands(args: &[OsString], stdin: bool, nul: bool, quote: bool) -> Result<Vec<Vec<u8>>> {
    if stdin {
        read_rows(crate::runner::stdin(), nul, quote)
    } else {
        args.iter()
            .map(|arg| os_bytes(arg).map(|bytes| bytes.to_vec()))
            .collect()
    }
}

fn read_rows(mut input: impl BufRead, nul: bool, quote: bool) -> Result<Vec<Vec<u8>>> {
    let separator = if nul { 0 } else { b'\n' };
    let mut remaining = MAX_INPUT;
    let mut rows = Vec::new();
    loop {
        let mut line = Vec::new();
        let count = input
            .by_ref()
            .take(remaining as u64 + 1)
            .read_until(separator, &mut line)?;
        if count == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(count)
            .ok_or("sparse checkout input exceeds 8 MiB")?;
        if line.last() == Some(&separator) {
            line.pop();
        }
        if rows.len() >= 500_000 {
            return Err("sparse checkout input has too many entries".into());
        }
        if !nul && quote {
            rows.push(decode_path_line(&line)?);
        } else {
            rows.push(line);
        }
    }
    Ok(rows)
}
