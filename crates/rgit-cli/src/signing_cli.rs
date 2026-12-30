use std::{ffi::OsString, io::Write, path::Path};

use clap::{Args, Subcommand};
use rgit_core::{
    ObjectKind, Repository,
    signing::{Signing, Verified, Verifier, gpg},
};

use crate::{
    Command, Result,
    external_git::{self, GpgLauncher, setting},
    os_bytes,
};

pub(crate) fn configured<'a>(
    requested: Signing<'a>,
    runner: &'a GpgLauncher<'_>,
    section: &[u8],
    annotated: bool,
) -> Result<Signing<'a>> {
    let get = |section, key| setting(runner.settings, section, None, key);
    let enabled =
        |name| -> Result<bool> { get(section, name).map_or(Ok(false), |s| Ok(s.entry.boolean()?)) };
    let key = match requested {
        Signing::Off => return Ok(Signing::Off),
        Signing::Config
            if !(enabled(b"gpgsign")?
                || section == b"tag" && annotated && enabled(b"forcesignannotated")?) =>
        {
            return Ok(Signing::Off);
        }
        Signing::Key(key) => Some(key),
        Signing::On | Signing::Config => {
            get(b"user", b"signingkey").and_then(|setting| setting.entry.value.as_deref())
        }
        Signing::Ssh(_) | Signing::External { .. } => return Ok(requested),
    };
    let format = get(b"gpg", b"format").map_or(b"openpgp".as_slice(), |s| {
        s.entry.value.as_deref().unwrap_or_default()
    });
    let format = match format.to_ascii_lowercase().as_slice() {
        b"ssh" => return Ok(Signing::Ssh(key)),
        b"openpgp" => gpg::Format::OpenPgp,
        b"x509" => gpg::Format::X509,
        _ => return Err("unsupported gpg.format".into()),
    };
    runner.program(format)?;
    if key.is_some_and(|key| key.is_empty() || key.iter().any(u8::is_ascii_control)) {
        return Err("invalid signing key id".into());
    }
    Ok(Signing::External {
        format,
        key,
        runner,
    })
}

pub(crate) fn verifier<'a>(
    repo: &'a Repository,
    runner: &'a GpgLauncher<'_>,
    default_trust: gpg::Trust,
) -> Result<Verifier<'a>> {
    let trust = match setting(runner.settings, b"gpg", None, b"mintrustlevel")
        .map(|s| {
            s.entry
                .value
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase()
        })
        .as_deref()
    {
        None => default_trust,
        Some(b"undefined") => gpg::Trust::Undefined,
        Some(b"never") => gpg::Trust::Never,
        Some(b"marginal") => gpg::Trust::Marginal,
        Some(b"fully") => gpg::Trust::Fully,
        Some(b"ultimate") => gpg::Trust::Ultimate,
        Some(_) => return Err("unsupported gpg.minTrustLevel".into()),
    };
    Ok(Verifier::new(repo).with_gpg(runner, trust))
}

#[derive(Args)]
pub(crate) struct CommitSigning {
    /// Sign the commit with the configured or specified key.
    #[arg(short = 'S', num_args = 0..=1, default_missing_value = "",
          overrides_with_all = ["gpg_sign", "no_gpg_sign"])]
    short_sign: Option<OsString>,
    /// Sign the commit with the configured or specified key.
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
    /// Verify signatures on commits.
    VerifyCommit(Box<VerifyArgs>),
    /// Verify signatures on annotated tags.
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
    /// Print ref-format fields only for verified tags.
    #[arg(long)]
    format: Option<String>,
    #[arg(required = true)]
    objects: Vec<OsString>,
}

pub(crate) struct VerifyDisplay<'a> {
    pub(crate) format: Option<&'a str>,
    pub(crate) raw: bool,
    pub(crate) verbose: bool,
}

pub(crate) fn verify_objects(
    kind: ObjectKind,
    directory: &Path,
    overrides: &[OsString],
    objects: &[OsString],
    display: VerifyDisplay<'_>,
    out: &mut impl Write,
) -> Result<u8> {
    let VerifyDisplay {
        format,
        raw,
        verbose,
    } = display;
    if kind != ObjectKind::Tag && format.is_some() {
        return Err("--format requires verify-tag".into());
    }
    let format = format
        .map(rgit_core::ref_format::Format::parse)
        .transpose()?;
    let repo = Repository::discover_history(directory)?;
    let settings = external_git::settings(directory, Some(&repo), overrides)?;
    let runner = GpgLauncher {
        repo: &repo,
        settings: &settings,
    };
    let mut verifier = verifier(&repo, &runner, gpg::Trust::Undefined)?;
    let mut diagnostics = crate::runner::Stderr;
    let mut status = 0;
    for name in objects {
        let result = verifier.read(os_bytes(name)?, kind);
        let (result, gpg_raw) = match result {
            Ok(object) => {
                if verbose && format.is_none() {
                    out.write_all(&verifier.payload(kind, &object.data)?)?;
                }
                let result = verifier.verify(kind, &object.data);
                if result.as_ref().is_ok_and(Option::is_some)
                    && let Some(format) = &format
                {
                    out.write_all(&repo.format_verified_tag(format, os_bytes(name)?, object)?)?;
                    out.write_all(b"\n")?;
                    continue;
                }
                if kind == ObjectKind::Tag && matches!(result, Ok(None)) {
                    writeln!(diagnostics, "error: no signature found")?;
                    status = 1;
                    continue;
                }
                let mut raw_records = verifier.raw_gpg_records().peekable();
                let has_records = raw && raw_records.peek().is_some();
                if has_records {
                    for record in raw_records {
                        diagnostics.write_all(b"[GNUPG:] ")?;
                        diagnostics.write_all(record)?;
                        diagnostics.write_all(b"\n")?;
                    }
                }
                (result, has_records)
            }
            Err(error) => (Err(error), false),
        };
        let valid = if gpg_raw {
            matches!(result, Ok(Some(_)))
        } else {
            report(&mut diagnostics, result, true, raw)?
        };
        if !valid {
            status = 1;
        }
    }
    out.flush()?;
    Ok(status)
}

pub(crate) fn run(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<Option<u8>> {
    let (kind, args) = match command {
        Command::Signing(SigningCommand::VerifyCommit(args)) => (ObjectKind::Commit, args),
        Command::Signing(SigningCommand::VerifyTag(args)) => (ObjectKind::Tag, args),
        _ => return Ok(None),
    };
    verify_objects(
        kind,
        directory,
        overrides,
        &args.objects,
        VerifyDisplay {
            format: args.format.as_deref(),
            raw: args.raw,
            verbose: args.verbose,
        },
        out,
    )
    .map(Some)
}

fn report(
    out: &mut impl Write,
    result: std::result::Result<Option<Verified>, rgit_core::Error>,
    required: bool,
    raw: bool,
) -> Result<bool> {
    match result {
        Ok(Some(Verified {
            format: Some(format),
            principal,
            fingerprint,
            ..
        })) => {
            writeln!(
                out,
                "Good {} signature for {} with key {}",
                format.name(),
                principal.escape_default(),
                fingerprint
            )?;
            Ok(true)
        }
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
                writeln!(out, "No signature")?;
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
