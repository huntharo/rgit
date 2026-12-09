use std::{
    ffi::OsString,
    io::{self, Write},
    path::Path,
};

use clap::{Args, Subcommand};
use rgit_core::{
    ObjectKind, Repository,
    signing::{Signing, Verified, Verifier},
};

use crate::{Command, Result, os_bytes};

#[derive(Args)]
pub(crate) struct CommitSigning {
    /// Sign the commit with the configured or specified private key.
    #[arg(short = 'S', num_args = 0..=1, default_missing_value = "",
          overrides_with_all = ["gpg_sign", "no_gpg_sign"])]
    short_sign: Option<OsString>,
    /// Sign the commit with the configured or specified private key.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "",
          overrides_with_all = ["short_sign", "no_gpg_sign"])]
    gpg_sign: Option<OsString>,
    /// Disable signing for this commit.
    #[arg(long, overrides_with_all = ["short_sign", "gpg_sign"])]
    no_gpg_sign: bool,
}

impl CommitSigning {
    pub(crate) fn mode(&self) -> Result<Signing<'_>> {
        let key = self.gpg_sign.as_deref().or(self.short_sign.as_deref());
        Ok(match key.map(os_bytes).transpose()? {
            Some(key) if !key.is_empty() => Signing::Key(key.as_ref()),
            Some(_) => Signing::On,
            None if self.no_gpg_sign => Signing::Off,
            None => Signing::Config,
        })
    }
}

#[derive(Subcommand)]
pub(crate) enum SigningCommand {
    /// Verify SSH signatures on commits.
    VerifyCommit(Box<VerifyArgs>),
    /// Verify SSH signatures on annotated tags.
    VerifyTag(Box<VerifyArgs>),
}

#[derive(Args)]
pub(crate) struct VerifyArgs {
    /// Show the verifier's raw diagnostics.
    #[arg(long)]
    raw: bool,
    /// Print the verified object's contents.
    #[arg(short, long)]
    verbose: bool,
    #[arg(required = true)]
    objects: Vec<OsString>,
}

pub(crate) fn run(command: &Command, directory: &Path, out: &mut impl Write) -> Result<Option<u8>> {
    let (kind, args) = match command {
        Command::Signing(SigningCommand::VerifyCommit(args)) => (ObjectKind::Commit, args),
        Command::Signing(SigningCommand::VerifyTag(args)) => (ObjectKind::Tag, args),
        _ => return Ok(None),
    };
    let repo = Repository::discover_history(directory)?;
    let mut verifier = Verifier::new(&repo);
    let mut diagnostics = io::stderr().lock();
    let mut status = 0;
    for name in &args.objects {
        let result = verifier.read(os_bytes(name)?, kind);
        let result = match result {
            Ok(object) => {
                if args.verbose {
                    out.write_all(&verifier.payload(kind, &object.data)?)?;
                }
                verifier.verify(kind, &object.data)
            }
            Err(error) => Err(error),
        };
        // SSH diagnostics are already human-readable in raw mode.
        if !report(&mut diagnostics, result, true, args.raw)? {
            status = 1;
        }
    }
    out.flush()?;
    Ok(Some(status))
}

fn report(
    out: &mut impl Write,
    result: std::result::Result<Option<Verified>, rgit_core::Error>,
    required: bool,
    raw: bool,
) -> Result<bool> {
    match result {
        Ok(Some(verified)) => {
            writeln!(
                out,
                "Good \"git\" signature for {} with {} key SHA256:{}",
                verified.principal, verified.key_type, verified.fingerprint
            )?;
            Ok(true)
        }
        Ok(None) if !required => Ok(true),
        Ok(None) => {
            if !raw {
                writeln!(out, "No SSH signature")?;
            }
            Ok(false)
        }
        Err(error) => {
            writeln!(out, "{error}")?;
            Ok(false)
        }
    }
}

pub(crate) fn show(
    out: &mut impl Write,
    verifier: &mut Option<Verifier<'_>>,
    kind: ObjectKind,
    data: &[u8],
) -> Result<()> {
    if let Some(verifier) = verifier {
        report(out, verifier.verify(kind, data), false, false)?;
    }
    Ok(())
}
