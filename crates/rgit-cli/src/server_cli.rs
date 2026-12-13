use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use clap::Args;
use rgit_core::transport::server::{self, Protocol, ServiceMode};

use crate::{Command, Result, TransferCommand};

#[derive(Args)]
pub struct ArchiveArgs {
    repository: PathBuf,
}

#[derive(Args)]
pub struct UploadArgs {
    #[arg(long)]
    strict: bool,
    #[arg(long, default_value_t = 0)]
    timeout: u32,
    #[arg(long)]
    stateless_rpc: bool,
    #[arg(long, alias = "http-backend-info-refs")]
    advertise_refs: bool,
    repository: PathBuf,
}

#[derive(Args)]
pub struct ReceiveArgs {
    #[arg(long)]
    stateless_rpc: bool,
    #[arg(long, alias = "http-backend-info-refs")]
    advertise_refs: bool,
    repository: PathBuf,
}

fn mode(stateless_rpc: bool, advertise_refs: bool) -> ServiceMode {
    if advertise_refs {
        ServiceMode::Advertise
    } else if stateless_rpc {
        ServiceMode::Stateless
    } else {
        ServiceMode::Stateful
    }
}

pub fn run(
    command: &Command,
    base: &Path,
    overrides: &[OsString],
    output: &mut impl Write,
) -> Result<Option<u8>> {
    if matches!(
        command,
        Command::Transfer(
            TransferCommand::UploadArchive(_)
                | TransferCommand::UploadPack(_)
                | TransferCommand::ReceivePack(_)
        )
    ) {
        crate::runner::require_process()?;
    }
    match command {
        Command::Transfer(TransferCommand::UploadArchive(args)) => {
            reject_namespace()?;
            let repo = server::open(&base.join(&args.repository))?;
            server::upload_archive(&repo, &mut io::stdin().lock(), output)?;
        }
        Command::Transfer(TransferCommand::UploadPack(args)) => {
            reject_namespace()?;
            let path = base.join(&args.repository);
            let repo = match server::open(&path) {
                Err(error) if !args.strict && server::may_try_git_suffix(&error) => {
                    let mut alternate = path.into_os_string();
                    alternate.push(".git");
                    server::open(Path::new(&alternate))?
                }
                result => result?,
            };
            let protocol = protocol();
            let mode = mode(args.stateless_rpc, args.advertise_refs);
            rgit_core::without_replace_objects(|| {
                if args.timeout == 0 || mode == ServiceMode::Advertise {
                    server::upload_pack(&repo, protocol, mode, &mut io::stdin().lock(), output)
                } else {
                    let mut input = TimedStdin::new(Duration::from_secs(u64::from(args.timeout)))?;
                    server::upload_pack(&repo, protocol, mode, &mut input, output)
                }
            })?;
        }
        Command::Transfer(TransferCommand::ReceivePack(args)) => {
            reject_namespace()?;
            let repo = server::open(&base.join(&args.repository))?;
            let mode = mode(args.stateless_rpc, args.advertise_refs);
            let hooks = crate::external_git::ReceiveLauncher::new(&repo, overrides)?;
            rgit_core::without_replace_objects(|| {
                server::receive_pack(
                    &repo,
                    protocol(),
                    mode,
                    Some(&hooks),
                    &mut io::stdin().lock(),
                    output,
                )
            })?;
        }
        _ => return Ok(None),
    }
    Ok(Some(0))
}

fn protocol() -> Protocol {
    let extra = rgit_core::environment::var_os("GIT_PROTOCOL").unwrap_or_default();
    Protocol::negotiate(extra.as_encoded_bytes())
}

fn reject_namespace() -> Result<()> {
    if rgit_core::environment::var_os("GIT_NAMESPACE").is_some_and(|value| !value.is_empty()) {
        return Err("server namespaces are unsupported".into());
    }
    Ok(())
}

/// Read stdin on demand so a silent peer cannot block the service indefinitely.
struct TimedStdin {
    request: mpsc::Sender<Vec<u8>>,
    response: mpsc::Receiver<io::Result<(Vec<u8>, usize)>>,
    timeout: Duration,
}

impl TimedStdin {
    fn new(timeout: Duration) -> io::Result<Self> {
        let (request, reads) = mpsc::channel::<Vec<u8>>();
        let (writes, response) = mpsc::channel();
        std::thread::Builder::new()
            .name("rgit-upload-input".into())
            .spawn(move || {
                let mut input = io::stdin().lock();
                while let Ok(mut buffer) = reads.recv() {
                    let result = input.read(&mut buffer).map(|size| (buffer, size));
                    if writes.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            request,
            response,
            timeout,
        })
    }
}

impl Read for TimedStdin {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.request
            .send(vec![0; out.len()])
            .map_err(io::Error::other)?;
        let (buffer, size) =
            self.response
                .recv_timeout(self.timeout)
                .map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => {
                        io::Error::new(io::ErrorKind::TimedOut, "upload-pack input timed out")
                    }
                    mpsc::RecvTimeoutError::Disconnected => {
                        io::Error::new(io::ErrorKind::BrokenPipe, "upload-pack input closed")
                    }
                })??;
        out[..size].copy_from_slice(&buffer[..size]);
        Ok(size)
    }
}
