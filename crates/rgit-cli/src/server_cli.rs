use std::{
    ffi::OsString,
    io::{self, BufRead, Read, Write},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use clap::{ArgAction, Args};
use rgit_core::transport::{
    self, FetchPackOptions, KeepMode, ShallowCut,
    server::{self, HttpBackendEnv, Protocol, ServiceMode},
};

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
    #[command(flatten)]
    _quiet: crate::shared_args::QuietArg,
    #[arg(long)]
    stateless_rpc: bool,
    #[arg(long, alias = "http-backend-info-refs")]
    advertise_refs: bool,
    repository: PathBuf,
}

#[derive(Args)]
pub struct HttpBackendArgs {}

// Split into sibling flattened groups so clap's debug augment_args frames
// stay well within the 256 KiB parser stack budget on x86_64 Linux.
#[derive(Args)]
pub struct FetchPackArgs {
    #[command(flatten)]
    scope: FetchPackScope,
    #[command(flatten)]
    transfer: FetchPackTransfer,
    #[command(flatten)]
    target: FetchPackTarget,
}

#[derive(Args)]
#[group(skip)]
struct FetchPackScope {
    #[arg(long)]
    all: bool,
    #[arg(long)]
    stdin: bool,
    #[arg(long)]
    stateless_rpc: bool,
    #[arg(long)]
    depth: Option<NonZeroU32>,
    #[arg(long)]
    deepen_relative: bool,
    #[arg(long)]
    shallow_since: Option<String>,
    #[arg(long)]
    shallow_exclude: Vec<OsString>,
}

#[derive(Args)]
#[group(skip)]
struct FetchPackTransfer {
    #[arg(long)]
    thin: bool,
    #[arg(short = 'k', long, action = ArgAction::Count)]
    keep: u8,
    #[arg(long)]
    lock_pack: bool,
    #[arg(long)]
    no_progress: bool,
    #[arg(short = 'q', long)]
    quiet: bool,
    #[arg(short = 'v', long)]
    verbose: bool,
    #[arg(long)]
    include_tag: bool,
    #[arg(long)]
    filter: Option<OsString>,
}

#[derive(Args)]
#[group(skip)]
struct FetchPackTarget {
    #[arg(long)]
    negotiation_tip: Vec<OsString>,
    #[arg(long = "upload-pack", alias = "exec", value_name = "PATH")]
    upload_pack: Option<OsString>,
    #[arg(long)]
    refetch: bool,
    #[arg(long)]
    check_self_contained_and_connected: bool,
    #[arg(long)]
    diag_url: bool,
    repository: OsString,
    refs: Vec<OsString>,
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
                | TransferCommand::HttpBackend(_)
                | TransferCommand::FetchPack(_)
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
        Command::Transfer(TransferCommand::HttpBackend(_)) => {
            let env = read_http_backend_env();
            let response = rgit_core::without_replace_objects(|| {
                server::http_backend(&env, &mut io::stdin().lock(), output, |repo| {
                    let launcher = crate::external_git::ReceiveLauncher::new(repo, overrides)
                        .map_err(|err| transport::Error::Io(io::Error::other(err.to_string())))?;
                    Ok(Some(launcher))
                })
            })?;
            if let Some(diagnostic) = response.diagnostic {
                let _ = writeln!(io::stderr(), "{diagnostic}");
            }
        }
        Command::Transfer(TransferCommand::FetchPack(args)) => {
            run_fetch_pack(args, base, overrides, output)?;
        }
        _ => return Ok(None),
    }
    Ok(Some(0))
}

fn read_http_backend_env() -> HttpBackendEnv {
    let bytes = |name: &str| {
        rgit_core::environment::var_os(name).map(|value| value.as_encoded_bytes().to_vec())
    };
    HttpBackendEnv {
        request_method: bytes("REQUEST_METHOD"),
        project_root: rgit_core::environment::var_os("GIT_PROJECT_ROOT").map(PathBuf::from),
        export_all: rgit_core::environment::var_os("GIT_HTTP_EXPORT_ALL").is_some(),
        path_info: bytes("PATH_INFO"),
        query_string: bytes("QUERY_STRING"),
        content_type: bytes("CONTENT_TYPE"),
        content_length: bytes("CONTENT_LENGTH"),
        git_protocol: bytes("GIT_PROTOCOL"),
        http_git_protocol: bytes("HTTP_GIT_PROTOCOL"),
        remote_user: bytes("REMOTE_USER"),
        http_content_encoding: bytes("HTTP_CONTENT_ENCODING"),
        git_namespace: bytes("GIT_NAMESPACE"),
        ..HttpBackendEnv::default()
    }
}

fn run_fetch_pack(
    args: &FetchPackArgs,
    base: &Path,
    overrides: &[OsString],
    output: &mut impl Write,
) -> Result<()> {
    let repo = transport::TransportRepository::discover(base)?;
    let remote = crate::os_bytes(&args.target.repository)?;
    let mut options = crate::transport_options(base, Some(overrides))?;
    options.upload_pack = args
        .target
        .upload_pack
        .as_deref()
        .map(crate::os_bytes)
        .transpose()?
        .map(|b| b.to_vec());

    let mut refs = Vec::with_capacity(args.target.refs.len());
    for raw in &args.target.refs {
        refs.push(crate::os_bytes(raw)?.to_vec());
    }
    if args.scope.stdin {
        read_fetch_pack_stdin(args.scope.stateless_rpc, &mut refs)?;
    }

    let since = args
        .scope
        .shallow_since
        .as_deref()
        .map(crate::history_cli::history_date)
        .transpose()?;
    let exclude: Vec<&[u8]> = args
        .scope
        .shallow_exclude
        .iter()
        .map(|v| crate::os_bytes(v).map(AsRef::as_ref))
        .collect::<Result<_>>()?;
    let filter = args
        .transfer
        .filter
        .as_deref()
        .map(crate::os_bytes)
        .transpose()?
        .map(AsRef::as_ref);
    let negotiation_tips: Vec<Vec<u8>> = args
        .target
        .negotiation_tip
        .iter()
        .map(|v| crate::os_bytes(v).map(|b| b.to_vec()))
        .collect::<Result<_>>()?;

    let keep = if args.transfer.lock_pack {
        KeepMode::LockPack
    } else if args.transfer.keep > 0 {
        KeepMode::Keep
    } else {
        KeepMode::None
    };

    if args.target.diag_url && !args.transfer.quiet {
        let _ = writeln!(
            io::stderr(),
            "Diag: url={}",
            String::from_utf8_lossy(remote)
        );
    }

    let _ = (args.transfer.no_progress, args.transfer.verbose);
    let request = FetchPackOptions {
        all: args.scope.all,
        refs: &refs,
        depth: args.scope.depth,
        deepen_relative: args.scope.deepen_relative,
        cut: ShallowCut {
            since,
            exclude: &exclude,
        },
        thin: args.transfer.thin,
        keep,
        include_tag: args.transfer.include_tag,
        filter,
        negotiation_tips: &negotiation_tips,
        stateless_rpc: args.scope.stateless_rpc,
        refetch: args.target.refetch,
        check_self_contained_and_connected: args.target.check_self_contained_and_connected,
    };

    let outcome = transport::fetch_pack(&repo, remote, &request, &options)?;
    if outcome.connectivity_ok {
        writeln!(output, "connectivity-ok")?;
    }
    match keep {
        KeepMode::LockPack => {
            if let Some(keep_path) = &outcome.keep_path {
                let display = keep_path.strip_prefix(base).unwrap_or(keep_path);
                output.write_all(b"lock ")?;
                output.write_all(display.as_os_str().as_encoded_bytes())?;
                output.write_all(b"\n")?;
            }
        }
        KeepMode::Keep => {
            if let Some(pack_hash) = outcome.pack_hash {
                writeln!(output, "keep\t{pack_hash}")?;
            }
        }
        KeepMode::None => {}
    }
    for (oid, name) in outcome.refs {
        write!(output, "{oid} ")?;
        output.write_all(&name)?;
        output.write_all(b"\n")?;
    }
    output.flush()?;
    Ok(())
}

fn read_fetch_pack_stdin(stateless_rpc: bool, refs: &mut Vec<Vec<u8>>) -> Result<()> {
    let mut stdin = io::stdin().lock();
    if stateless_rpc {
        let mut raw = Vec::new();
        stdin.read_to_end(&mut raw)?;
        if let Some(parsed) = transport::parse_pktline_refs(&raw)? {
            refs.extend(parsed);
            return Ok(());
        }
        for line in raw.split(|&b| b == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if !line.is_empty() {
                refs.push(line.to_vec());
            }
        }
        return Ok(());
    }
    let mut line = Vec::new();
    while stdin.read_until(b'\n', &mut line)? != 0 {
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        if !line.is_empty() {
            refs.push(std::mem::take(&mut line));
        }
        line.clear();
    }
    Ok(())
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
