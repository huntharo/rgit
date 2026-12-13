use std::{
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use clap::{Args, Parser, ValueEnum};
use rgit_core::transport::{
    CREDENTIAL_LIMIT, Credential, CredentialOperation, credential, credential_store,
};

use crate::{Command, Result, TransferCommand, external_git};

#[derive(Args)]
pub struct PlumbingArgs {
    operation: Action,
}

#[derive(Args)]
pub struct StoreArgs {
    #[arg(long)]
    file: Option<PathBuf>,
    operation: HelperAction,
}

#[derive(Args)]
pub struct CacheArgs {
    #[arg(long)]
    socket: Option<PathBuf>,
    #[arg(long, default_value_t = 900)]
    timeout: u32,
    operation: CacheAction,
}

#[derive(Clone, Copy, ValueEnum)]
enum Action {
    Fill,
    Approve,
    Reject,
}

#[derive(Clone, Copy, ValueEnum)]
enum HelperAction {
    Get,
    Store,
    Erase,
}

impl From<HelperAction> for CredentialOperation {
    fn from(action: HelperAction) -> Self {
        match action {
            HelperAction::Get => Self::Get,
            HelperAction::Store => Self::Store,
            HelperAction::Erase => Self::Erase,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CacheAction {
    Get,
    Store,
    Erase,
    Exit,
    #[value(hide = true)]
    Daemon,
}

pub fn run(
    command: &Command,
    directory: &Path,
    overrides: &[OsString],
    output: &mut impl Write,
) -> Result<Option<u8>> {
    let response = match command {
        Command::Transfer(TransferCommand::Credential(args)) => {
            let request = Credential::read(io::stdin().lock())?;
            let repo = external_git::discover(directory)?;
            let settings = external_git::settings(directory, repo.as_ref(), overrides)?;
            if let Some(repo) = &repo
                && settings.iter().any(|setting| {
                    !setting.protected()
                        && setting.entry.section.as_ref() == b"credential"
                        && setting.entry.name == b"helper"
                })
            {
                external_git::require_trust(repo, &settings)?;
            }
            let helper = external_git::CredentialLauncher {
                directory: directory.to_owned(),
            };
            let operation = match args.operation {
                Action::Fill => CredentialOperation::Get,
                Action::Approve => CredentialOperation::Store,
                Action::Reject => CredentialOperation::Erase,
            };
            credential(request, &settings, &helper, operation)?
        }
        Command::Transfer(TransferCommand::CredentialStore(args)) => credential_store(
            args.file
                .as_ref()
                .map(|path| directory.join(path))
                .as_deref(),
            args.operation.into(),
            &Credential::read(io::stdin().lock())?,
        )?,
        Command::Transfer(TransferCommand::CredentialCache(args)) => {
            let mut input = Vec::new();
            if matches!(
                args.operation,
                CacheAction::Get | CacheAction::Store | CacheAction::Erase
            ) {
                io::stdin()
                    .lock()
                    .take(CREDENTIAL_LIMIT as u64 + 1)
                    .read_to_end(&mut input)?;
            }
            cache(directory, args, &input, output)?
        }
        _ => return Ok(None),
    };
    output.write_all(&response)?;
    output.flush()?;
    Ok(Some(0))
}

pub fn built_in(
    directory: &Path,
    name: &OsStr,
    arguments: &[OsString],
    operation: CredentialOperation,
    input: &[u8],
) -> Result<Option<Vec<u8>>> {
    let parse = |command| {
        std::iter::once(OsString::from(command))
            .chain(arguments.iter().cloned())
            .chain(std::iter::once(OsString::from(operation.as_str())))
    };
    if name == "store" {
        #[derive(Parser)]
        struct Store {
            #[command(flatten)]
            args: StoreArgs,
        }
        let args = Store::try_parse_from(parse("credential-store"))
            .map_err(|_| "invalid credential-store settings")?
            .args;
        return Ok(Some(credential_store(
            args.file
                .as_ref()
                .map(|path| directory.join(path))
                .as_deref(),
            operation,
            &Credential::parse(input)?,
        )?));
    }
    if name == "cache" {
        #[derive(Parser)]
        struct Cache {
            #[command(flatten)]
            args: CacheArgs,
        }
        let args = Cache::try_parse_from(parse("credential-cache"))
            .map_err(|_| "invalid credential-cache settings")?
            .args;
        return Ok(Some(cache(directory, &args, input, &mut io::sink())?));
    }
    Ok(None)
}

#[cfg(unix)]
fn cache(
    directory: &Path,
    args: &CacheArgs,
    input: &[u8],
    output: &mut impl Write,
) -> Result<Vec<u8>> {
    use rgit_core::transport::credential_cache;
    let socket = match &args.socket {
        Some(socket) => directory.join(socket),
        None => credential_cache::default_socket()?,
    };
    let operation = match args.operation {
        CacheAction::Get => Some(CredentialOperation::Get),
        CacheAction::Store => Some(CredentialOperation::Store),
        CacheAction::Erase => Some(CredentialOperation::Erase),
        CacheAction::Exit => None,
        CacheAction::Daemon => {
            credential_cache::serve(&socket, output)?;
            return Ok(Vec::new());
        }
    };
    Ok(credential_cache::request(
        &socket,
        operation,
        args.timeout,
        input,
        || external_git::start_credential_cache(directory, &socket),
    )?)
}

#[cfg(not(unix))]
fn cache(_: &Path, args: &CacheArgs, _: &[u8], _: &mut impl Write) -> Result<Vec<u8>> {
    let _ = (&args.socket, args.timeout);
    Err("credential-cache requires Unix domain sockets on this platform".into())
}
