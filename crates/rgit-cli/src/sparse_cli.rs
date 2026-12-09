use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

use clap::{Args, Subcommand};
use rgit_core::Repository;
use rgit_core::write::SparseAction;

use crate::{Result, os_bytes, repo_relative, worktree_prefix};

#[derive(Subcommand)]
pub enum SparseCheckout {
    Init(Mode),
    Set {
        #[command(flatten)]
        mode: Mode,
        patterns: Vec<OsString>,
    },
    Add {
        #[arg(required = true)]
        patterns: Vec<OsString>,
    },
    List,
    Reapply,
    Disable,
}

#[derive(Args)]
pub struct Mode {
    #[arg(long, conflicts_with = "no_cone")]
    cone: bool,
    #[arg(long)]
    no_cone: bool,
}

impl Mode {
    fn value(&self) -> Option<bool> {
        if self.cone {
            Some(true)
        } else if self.no_cone {
            Some(false)
        } else {
            None
        }
    }
}

pub fn run(
    action: &SparseCheckout,
    repo: &Repository,
    directory: &Path,
    out: &mut impl Write,
) -> Result<u8> {
    let patterns = |mode: Option<bool>, raw: &[OsString]| {
        let cone = match mode {
            Some(mode) => mode,
            None => repo.sparse_checkout_cone()?,
        };
        let prefix = if cone {
            worktree_prefix(repo, directory)?
        } else {
            Vec::new()
        };
        raw.iter()
            .map(|arg| {
                let raw = os_bytes(arg)?;
                if cone {
                    repo_relative(&prefix, raw)
                } else {
                    Ok(raw.to_vec())
                }
            })
            .collect::<Result<Vec<_>>>()
    };
    match action {
        SparseCheckout::Init(mode) => repo.sparse_checkout(SparseAction::Init(mode.value()))?,
        SparseCheckout::Set {
            mode,
            patterns: args,
        } => repo.sparse_checkout(SparseAction::Set(
            mode.value(),
            &patterns(mode.value(), args)?,
        ))?,
        SparseCheckout::Add { patterns: args } => {
            repo.sparse_checkout(SparseAction::Add(&patterns(None, args)?))?
        }
        SparseCheckout::List => {
            for path in repo.sparse_checkout_list()? {
                crate::write_entry_path(out, &path, false, false)?;
            }
        }
        SparseCheckout::Reapply => repo.sparse_checkout(SparseAction::Reapply)?,
        SparseCheckout::Disable => repo.sparse_checkout(SparseAction::Disable)?,
    }
    Ok(0)
}
