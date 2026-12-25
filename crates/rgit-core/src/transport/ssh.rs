use std::{
    io::{self, Read, Write},
    net::{Ipv6Addr, TcpStream, ToSocketAddrs},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use puressh::{
    client::{Client, ClientChannelStream, Config, Transport},
    key::PrivateKey,
    known_hosts::KnownHosts,
};
use rgit_kernel::{
    pktline::hex_digit,
    ssh_argv::{self, Variant},
    transport::{Refusal, scheme},
};

use super::{Cancellation, Error, Options, Repository};
use crate::store::discover::{owned_by_current_user, protected_directory};

const TIMEOUT: Duration = Duration::from_secs(15);
const SESSION: Duration = Duration::from_secs(600);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SshService {
    Upload,
    Receive,
    Archive,
}

impl SshService {
    pub fn name(self) -> &'static str {
        match self {
            Self::Upload => "git-upload-pack",
            Self::Receive => "git-receive-pack",
            Self::Archive => "git-upload-archive",
        }
    }
}

pub trait SshSession: Read + Write {
    /// Close the request and report the remote process status on success.
    /// Dropping an unfinished session must abort it and release resources.
    fn finish(self: Box<Self>) -> io::Result<()>;
}

pub trait SshRunner: Send + Sync {
    /// Settings from the operator's protected configuration scopes.
    fn configuration(&self) -> Result<SshConfig, Error> {
        Ok(SshConfig::default())
    }

    fn open(
        &self,
        target: &SshTarget,
        service: SshService,
        settings: &SshSettings,
        cancellation: &Cancellation,
    ) -> io::Result<Box<dyn SshSession>>;

    /// Open an archive service with an optional operator-selected remote executable.
    fn open_archive(
        &self,
        target: &SshTarget,
        executable: Option<&[u8]>,
        settings: &SshSettings,
        cancellation: &Cancellation,
    ) -> io::Result<Box<dyn SshSession>> {
        if executable.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "remote archive executable override",
            ));
        }
        self.open(target, SshService::Archive, settings, cancellation)
    }
}

#[derive(Default)]
pub struct SshConfig {
    pub global: SshSettings,
    pub overrides: SshSettings,
    pub safe_directories: Vec<PathBuf>,
}

#[derive(Default)]
pub struct SshSettings {
    pub command: Option<Vec<u8>>,
    pub variant: Option<Vec<u8>>,
}

impl SshSettings {
    pub fn variant(&self) -> Option<Variant> {
        self.variant
            .as_deref()
            .map(Variant::parse)
            .unwrap_or(Some(Variant::Auto))
    }
}

pub struct SshTarget {
    protocol: Option<&'static str>,
    host: String,
    user: Option<String>,
    port: Option<u16>,
    path: Vec<u8>,
    executable: Option<Vec<u8>>,
}

impl SshTarget {
    pub fn protocol_parameter(&self, service: SshService) -> Option<&'static str> {
        match service {
            SshService::Upload => self.protocol,
            SshService::Receive if self.protocol == Some("version=1") => self.protocol,
            SshService::Receive | SshService::Archive => None,
        }
    }

    pub fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.host),
            None => self.host.clone(),
        }
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    pub fn command(&self, service: SshService) -> Result<Vec<u8>, Error> {
        self.command_with_executable(service, None)
    }

    pub fn command_with_executable(
        &self,
        service: SshService,
        executable: Option<&[u8]>,
    ) -> Result<Vec<u8>, Error> {
        let executable = executable
            .or(self.executable.as_deref())
            .unwrap_or(service.name().as_bytes());
        // A remote shell interprets this one SSH argument. Recognize only
        // the fixed subcommand matching this service, never arbitrary argv.
        let suffix = match service {
            SshService::Upload => b" upload-pack".as_slice(),
            SshService::Receive => b" receive-pack",
            SshService::Archive => b" upload-archive",
        };
        let program = executable
            .strip_suffix(suffix)
            .filter(|path| matches!(path.rsplit(|&b| b == b'/').next(), Some(b"rgit" | b"git")))
            .unwrap_or(executable);
        let name = program.rsplit(|&b| b == b'/').next().unwrap_or_default();
        if name.is_empty()
            || program.starts_with(b"-")
            || name.contains(&b' ')
            || program.contains(&b' ') && !program.starts_with(b"/")
            || program.windows(2).any(|pair| pair == b" -")
            || !program
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"_./- ".contains(b))
            || matches!(
                name,
                b"." | b".."
                    | b"source"
                    | b"eval"
                    | b"exec"
                    | b"env"
                    | b"command"
                    | b"sh"
                    | b"bash"
                    | b"dash"
                    | b"ksh"
                    | b"zsh"
                    | b"fish"
                    | b"busybox"
            )
        {
            return Err(Error::Protocol("invalid remote Git executable"));
        }
        let quoted;
        let word = if program.contains(&b' ') {
            quoted = ssh_argv::quote_path(program)?;
            quoted.as_slice()
        } else {
            program
        };
        Ok([
            word,
            &executable[program.len()..],
            b" ",
            &ssh_argv::quote_path(&self.path)?,
        ]
        .concat())
    }

    pub(super) fn clone_stem(&self) -> Vec<u8> {
        let path = self.path.strip_suffix(b"/").unwrap_or(&self.path);
        path.rsplit(|&byte| byte == b'/')
            .next()
            .unwrap_or_default()
            .to_vec()
    }

    pub(super) fn parse(url: &[u8]) -> Result<Self, Error> {
        let invalid = Refusal::InvalidUrl;
        let (authority, path, explicit) = if let Some(rest) = ssh_url(url) {
            // Apply the same kernel URL validation to both SSH aliases.
            if url.starts_with(b"ssh://") {
                scheme(url)?;
            } else {
                scheme(&[b"ssh://", rest].concat())?;
            }
            let slash = rest.iter().position(|&b| b == b'/').ok_or(invalid)?;
            let (authority, path) = rest.split_at(slash);
            (authority, path, true)
        } else {
            let colon = scp_colon(url).ok_or(invalid)?;
            (&url[..colon], &url[colon + 1..], false)
        };
        let (user, host_port) = match split_byte(authority, b'@') {
            Some((user, host)) if ssh_argv::name(user) => (Some(ascii(user)?.to_owned()), host),
            Some(_) => return Err(invalid.into()),
            None => (None, authority),
        };
        let (host, port) = if let Some(ip) = host_port.strip_prefix(b"[") {
            let (host, tail) = split_byte(ip, b']').ok_or(invalid)?;
            ascii(host)?.parse::<Ipv6Addr>().map_err(|_| invalid)?;
            (
                host,
                if tail.is_empty() {
                    None
                } else {
                    Some(tail.strip_prefix(b":").ok_or(invalid)?)
                },
            )
        } else {
            let (host, port) = split_byte(host_port, b':')
                .map_or((host_port, None), |(host, port)| (host, Some(port)));
            if !ssh_argv::name(host) {
                return Err(invalid.into());
            }
            (host, port)
        };
        let port = port
            .map(|digits| -> Result<u16, Error> {
                if !explicit || !digits.iter().all(u8::is_ascii_digit) {
                    return Err(invalid.into());
                }
                ascii(digits)?
                    .parse::<u16>()
                    .ok()
                    .filter(|&port| port != 0)
                    .ok_or_else(|| invalid.into())
            })
            .transpose()?;
        let path = if explicit {
            decode_url_path(path)?
        } else {
            path.to_vec()
        };
        if path == b"/" || !ssh_argv::repository_path(&path) {
            return Err(invalid.into());
        }
        Ok(Self {
            host: ascii(host)?.to_owned(),
            port,
            user,
            path,
            executable: None,
            protocol: Some("version=2"),
        })
    }
}

fn split_byte(bytes: &[u8], needle: u8) -> Option<(&[u8], &[u8])> {
    let index = bytes.iter().position(|&byte| byte == needle)?;
    Some((&bytes[..index], &bytes[index + 1..]))
}

fn ascii(bytes: &[u8]) -> Result<&str, Error> {
    std::str::from_utf8(bytes).map_err(|_| Refusal::InvalidUrl.into())
}

// Colon before a slash is SCP syntax. In a bracketed literal, skip the IPv6
// colons. An explicit scheme or helper delimiter is handled at classification.
pub(super) fn scp_colon(input: &[u8]) -> Option<usize> {
    let mut bracket = false;
    for (index, &byte) in input.iter().enumerate() {
        match byte {
            b'/' => return None,
            b'\\' if cfg!(windows) => return None,
            b'[' => bracket = true,
            b']' => bracket = false,
            b':' if !bracket => return Some(index),
            _ => {}
        }
    }
    None
}

fn ssh_url(url: &[u8]) -> Option<&[u8]> {
    url.strip_prefix(b"ssh://")
        .or_else(|| url.strip_prefix(b"git+ssh://"))
        .or_else(|| url.strip_prefix(b"ssh+git://"))
}

pub(super) fn is_ssh(url: &[u8]) -> bool {
    #[cfg(windows)]
    if matches!(url, [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic()) {
        return false;
    }
    ssh_url(url).is_some()
        || scp_colon(url).is_some_and(|i| {
            let tail = &url[i + 1..];
            !tail.starts_with(b"//") && !tail.starts_with(b":")
        })
}

fn decode_url_path(mut path: &[u8]) -> Result<Vec<u8>, Error> {
    let mut decoded = Vec::with_capacity(path.len());
    while let Some((&byte, tail)) = path.split_first() {
        path = tail;
        decoded.push(match byte {
            b'%' => {
                let [high, low] = path.first_chunk::<2>().ok_or(Refusal::InvalidUrl)?;
                let high = hex_digit(*high);
                let low = hex_digit(*low);
                if high > 15 || low > 15 {
                    return Err(Refusal::InvalidUrl.into());
                }
                path = &path[2..];
                high * 16 + low
            }
            b'?' | b'#' => return Err(Refusal::InvalidUrl.into()),
            _ => byte,
        });
    }
    Ok(decoded)
}

pub(super) struct Ssh<'a> {
    target: SshTarget,
    settings: SshSettings,
    pub(super) options: &'a Options,
    /// A v2 upload service that can accept another command.
    pub(super) idle: Option<super::wire::Idle>,
    /// An authenticated connection that can open another channel.
    client: Option<(Box<Client>, Instant)>,
}

impl<'a> Ssh<'a> {
    pub(super) fn new(
        url: &[u8],
        executable: Option<Vec<u8>>,
        options: &'a Options,
        repo: Option<&Repository>,
    ) -> Result<Self, Error> {
        if options.ssh_runner.is_some() && options.ssh_credential.is_some() {
            return Err(Error::Protocol(
                "select either an SSH runner or an in-process credential",
            ));
        }
        let mut target = SshTarget::parse(url)?;
        target.executable = executable;
        target.protocol = super::protocol_parameter(repo, options)?;
        let settings = match &options.ssh_runner {
            Some(runner) => match super::config_stack(repo, options)? {
                Some(stack) => stack_settings(repo, &stack)?,
                None => settings(repo, runner.configuration()?)?,
            },
            None => SshSettings::default(),
        };
        Ok(Self {
            target,
            settings,
            options,
            idle: None,
            client: None,
        })
    }

    /// Start the operator's SSH client, or return `None` for in-process SSH.
    pub(super) fn open(&self, service: SshService) -> Result<Option<Box<dyn SshSession>>, Error> {
        self.options.cancellation.check()?;
        if self.target.executable.is_some() {
            // Refuse invalid overrides before either SSH adapter can dial.
            self.target.command(service)?;
        }
        let Some(runner) = &self.options.ssh_runner else {
            return Ok(None);
        };
        Ok(Some(runner.open(
            &self.target,
            service,
            &self.settings,
            &self.options.cancellation,
        )?))
    }

    pub(super) fn session<T>(
        &mut self,
        service: SshService,
        use_stream: impl FnOnce(&mut dyn SshSession) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let Some(mut stream) = self.open(service)? else {
            return self.in_process(service, use_stream);
        };
        let value = use_stream(stream.as_mut())?;
        stream.finish()?;
        Ok(value)
    }

    /// Release the in-process connection after its last command.
    pub(super) fn disconnect(&mut self) {
        self.client = None;
    }

    pub(super) fn archive_session<T>(
        &self,
        executable: Option<&[u8]>,
        use_stream: impl FnOnce(&mut dyn SshSession) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.options.cancellation.check()?;
        let runner = self.options.ssh_runner.as_ref().ok_or(Error::Protocol(
            "remote archive requires an external SSH runner",
        ))?;
        let mut stream = runner.open_archive(
            &self.target,
            executable,
            &self.settings,
            &self.options.cancellation,
        )?;
        let value = use_stream(stream.as_mut())?;
        stream.finish()?;
        Ok(value)
    }

    fn in_process<T>(
        &mut self,
        service: SshService,
        use_stream: impl FnOnce(&mut dyn SshSession) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let bytes = self.target.command(service)?;
        let command = std::str::from_utf8(&bytes)
            .map_err(|_| Error::Protocol("in-process SSH command is not UTF-8"))?;
        let env: Vec<_> = self
            .target
            .protocol_parameter(service)
            .map(|version| ("GIT_PROTOCOL".into(), version.into()))
            .into_iter()
            .collect();
        let cancel = &self.options.cancellation;
        let mut use_stream = Some(use_stream);
        // The peer, host key and user are fixed for this target. Another
        // channel avoids repeating the key exchange and authentication.
        if let Some((mut client, since)) = self
            .client
            .take()
            .filter(|(_, since)| since.elapsed() < TIMEOUT)
        {
            client.set_session_env(env.clone());
            // A server may allow one session per connection. Nothing was
            // sent to the service, so a new connection can replace this one.
            let resumed = match client.exec_stream(command) {
                Ok(channel) => use_stream
                    .take()
                    .map(|act| use_channel(channel, cancel, since + SESSION, act)),
                Err(_) => None,
            };
            if let Some(result) = resumed {
                let value = result?;
                self.client = Some((client, since));
                return Ok(value);
            }
            cancel.check()?;
        }
        let since = Instant::now();
        let mut client = Box::new(self.connect(since + SESSION)?);
        client.set_session_env(env);
        let channel = client.exec_stream(command)?;
        let act = use_stream
            .take()
            .ok_or(Error::Protocol("SSH command already ran"))?;
        let value = use_channel(channel, cancel, since + SESSION, act)?;
        self.client = Some((client, since));
        Ok(value)
    }

    fn connect(&self, until: Instant) -> Result<Client, Error> {
        let credential = self.options.ssh_credential.as_ref().ok_or(Error::Protocol(
            "SSH requires an explicit identity and known_hosts file",
        ))?;
        let cancel = &self.options.cancellation;
        let known = KnownHosts::from_bytes(&read_credential(
            &credential.known_hosts,
            4 * 1024 * 1024,
            cancel,
        )?);
        let key_bytes = read_credential(&credential.identity_file, 128 * 1024, cancel)?;
        let pem =
            std::str::from_utf8(&key_bytes).map_err(|_| Error::Protocol("invalid SSH key file"))?;
        let key = PrivateKey::parse_openssh_pem(pem, None)?;
        let config = Config::with_known_hosts(Arc::new(Mutex::new(known)));
        let mut socket = None;
        let mut failure = None;
        let session = until;
        let until = Instant::now() + TIMEOUT;
        let port = self.target.port.unwrap_or(22);
        let user = self
            .target
            .user
            .as_deref()
            .ok_or(Error::Protocol("in-process SSH requires an explicit user"))?;
        let addresses = Retry::InterruptedOnly.run(cancel, until, |_| {
            (self.target.host.as_str(), port).to_socket_addrs()
        })?;
        for addr in addresses.take(16) {
            let result = Retry::InterruptedOnly.run(cancel, until, |remaining| {
                TcpStream::connect_timeout(&addr, remaining)
            });
            cancel.check()?;
            match result {
                Ok(stream) => {
                    socket = Some(stream);
                    break;
                }
                Err(error) => {
                    failure = Some(error);
                    if Instant::now() >= until {
                        break;
                    }
                }
            }
        }
        let socket = socket.ok_or_else(|| {
            failure.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "SSH address unavailable")
            })
        })?;
        let setup = Instant::now() + TIMEOUT;
        // Requests and window adjustments are small writes. Do not hold them
        // while earlier bytes are unacknowledged.
        Retry::InterruptedOnly.run(cancel, setup, |_| socket.set_nodelay(true))?;
        let poll_interval = Some(POLL_INTERVAL);
        Retry::InterruptedOnly.run(cancel, setup, |_| socket.set_read_timeout(poll_interval))?;
        Retry::InterruptedOnly.run(cancel, setup, |_| socket.set_write_timeout(poll_interval))?;
        let transport = CheckedIo {
            inner: socket,
            cancel: cancel.clone(),
            until: session,
            retry: Retry::Socket,
        };
        let mut client = Client::connect_via(Box::new(transport), &self.target.host, port, config)?;
        client.authenticate_publickey(user, key.into_host_key()?)?;
        Ok(client)
    }
}

fn use_channel<T>(
    channel: ClientChannelStream<'_>,
    cancel: &Cancellation,
    until: Instant,
    use_stream: impl FnOnce(&mut dyn SshSession) -> Result<T, Error>,
) -> Result<T, Error> {
    use_stream(&mut CheckedIo {
        inner: channel,
        cancel: cancel.clone(),
        until,
        retry: Retry::InterruptedOnly,
    })
}

impl<T: Read + Write> SshSession for CheckedIo<T> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        Ok(())
    }
}

fn read_credential(
    path: &std::path::Path,
    limit: u64,
    cancel: &Cancellation,
) -> Result<Vec<u8>, Error> {
    let until = Instant::now() + TIMEOUT;
    let file = Retry::InterruptedOnly.run(cancel, until, |_| std::fs::File::open(path))?;
    if !Retry::InterruptedOnly
        .run(cancel, until, |_| file.metadata())?
        .is_file()
    {
        return Err(Error::Protocol(
            "SSH credential path must be a regular file",
        ));
    }
    let mut data = Vec::new();
    let reader = CheckedIo {
        inner: file,
        cancel: cancel.clone(),
        until,
        retry: Retry::InterruptedOnly,
    };
    reader.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(Error::Protocol("SSH credential file exceeds size limit"));
    }
    Ok(data)
}

// Only the TCP socket uses short timeouts to poll for cancellation. A timeout
// returned by the SSH channel is final and must not start another socket poll.
#[derive(Clone, Copy)]
enum Retry {
    InterruptedOnly,
    Socket,
}

impl Retry {
    fn run<T>(
        self,
        cancel: &Cancellation,
        deadline: Instant,
        action: impl FnMut(Duration) -> io::Result<T>,
    ) -> io::Result<T> {
        self.run_with_clock(cancel, deadline, Instant::now, action)
    }

    fn run_with_clock<T>(
        self,
        cancel: &Cancellation,
        deadline: Instant,
        mut now: impl FnMut() -> Instant,
        mut action: impl FnMut(Duration) -> io::Result<T>,
    ) -> io::Result<T> {
        loop {
            if cancel.is_cancelled() {
                return Err(io::Error::other("SSH transport cancelled"));
            }
            let remaining = deadline.saturating_duration_since(now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "SSH transport timed out",
                ));
            }
            match action(remaining) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error)
                    if matches!(self, Self::Socket)
                        && matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) => {}
                result => return result,
            }
        }
    }
}

struct CheckedIo<S> {
    inner: S,
    cancel: Cancellation,
    until: Instant,
    retry: Retry,
}

impl<S> CheckedIo<S> {
    fn poll<T>(&mut self, mut action: impl FnMut(&mut S) -> io::Result<T>) -> io::Result<T> {
        let deadline = self.until.min(Instant::now() + TIMEOUT);
        self.retry
            .run(&self.cancel, deadline, |_| action(&mut self.inner))
    }
}

impl<S: Read> Read for CheckedIo<S> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.poll(|inner| inner.read(buffer))
    }
}

impl<S: Write> Write for CheckedIo<S> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.poll(|inner| inner.write(buffer))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.poll(Write::flush)
    }
}

impl Transport for CheckedIo<TcpStream> {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        let timeout = timeout.unwrap_or(TIMEOUT).min(POLL_INTERVAL);
        let deadline = self.until.min(Instant::now() + TIMEOUT);
        Retry::InterruptedOnly.run(&self.cancel, deadline, |_| {
            self.inner.set_read_timeout(Some(timeout))
        })
    }
}

fn stack_settings(
    repo: Option<&Repository>,
    stack: &[crate::store::config_stack::Setting],
) -> Result<SshSettings, Error> {
    let mut settings = SshSettings::default();
    let mut trust = None;
    for setting in stack.iter().rev() {
        let field = match (
            setting.entry.section.as_ref(),
            setting.entry.subsection.as_deref(),
            setting.entry.name.as_slice(),
        ) {
            (b"core", None, b"sshcommand") => &mut settings.command,
            (b"ssh", None, b"variant") => &mut settings.variant,
            _ => continue,
        };
        if field.is_some() {
            continue;
        }
        if !setting.protected()
            && let Some(repo) = repo
        {
            let trusted = if let Some(trusted) = trust {
                trusted
            } else {
                let trusted =
                    repo.execution_trusted(&crate::store::config_stack::safe_directories(stack)?)?;
                trust = Some(trusted);
                trusted
            };
            if !trusted {
                return Err(Refusal::UntrustedRepository.into());
            }
        }
        *field = Some(setting.entry.value.clone().unwrap_or_default());
    }
    Ok(settings)
}

fn settings(repo: Option<&Repository>, config: SshConfig) -> Result<SshSettings, Error> {
    let mut local = SshSettings::default();
    if let Some(repo) = repo {
        for entry in super::configuration(repo).filter(|entry| entry.subsection.is_none()) {
            let field = match (entry.section.as_ref(), entry.name.as_slice()) {
                (b"core", b"sshcommand") => &mut local.command,
                (b"ssh", b"variant") => &mut local.variant,
                _ => continue,
            };
            *field = Some(entry.value.clone().unwrap_or_default());
        }
        if (local.command.is_some() || local.variant.is_some())
            && !trusted_repository(repo, &config.safe_directories, owned_by_current_user)?
        {
            return Err(Refusal::UntrustedRepository.into());
        }
    }
    Ok(SshSettings {
        command: config
            .overrides
            .command
            .or(local.command)
            .or(config.global.command),
        variant: config
            .overrides
            .variant
            .or(local.variant)
            .or(config.global.variant),
    })
}

impl Repository {
    /// Apply the SSH ownership boundary to all repository executable settings.
    pub fn execution_trusted(&self, safe_directories: &[PathBuf]) -> Result<bool, Error> {
        trusted_repository(self, safe_directories, owned_by_current_user)
    }

    pub fn config_stack(
        &self,
        dir: &std::path::Path,
        selected: Option<crate::store::config_stack::Scope>,
        includes: bool,
        overrides: &[std::ffi::OsString],
    ) -> Result<Vec<crate::store::config_stack::Setting>, crate::store::Error> {
        crate::store::config_stack::load(dir, Some(&self.inner), selected, includes, overrides)
    }

    /// Settings from one explicit config file, in the command scope.
    pub fn config_file_settings(
        &self,
        path: &std::path::Path,
        includes: bool,
    ) -> Result<Vec<crate::store::config_stack::Setting>, crate::store::Error> {
        crate::store::config_stack::load_file(path, Some(&self.inner), includes)
    }

    /// Settings parsed from a blob named by `revision`, in the command scope.
    pub fn config_blob_settings(
        &self,
        revision: &crate::BStr,
        includes: bool,
    ) -> Result<Vec<crate::store::config_stack::Setting>, Error> {
        let data = self.object_data(revision, crate::ObjectKind::Blob)?;
        // The blob reader, unlike the file reader, treats a leading BOM
        // as data on the first configuration line.
        if data.starts_with(b"\xef\xbb\xbf") {
            return Err(crate::store::Error::ConfigSyntax(1).into());
        }
        let config = crate::store::config::Config::parse(data)?;
        Ok(crate::store::config_stack::load_entries(
            config.entries().to_vec(),
            Some(&self.inner),
            includes,
        )?)
    }
}

fn trusted_repository(
    repo: &Repository,
    safe_directories: &[PathBuf],
    owned: impl Fn(&crate::fsx::Anchor) -> Result<bool, crate::Error>,
) -> Result<bool, Error> {
    let inner = &repo.inner;
    let root = inner
        .worktree_anchor()
        .unwrap_or_else(|| inner.git_anchor());
    if protected_directory(root, safe_directories) {
        return Ok(true);
    }
    // The implicit ownership check covers normal and bare repositories.
    // A .git pointer introduces another trust root. Require an explicit
    // allowance for repository-local executable config in that layout.
    if let Some(worktree) = inner.worktree_anchor()
        && (!worktree
            .lstat(b".git")?
            .is_some_and(|meta| meta.kind == crate::fsx::Kind::Dir)
            || !owned(worktree)?)
    {
        return Ok(false);
    }
    Ok(owned(inner.git_anchor())? && owned(inner.shared())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct InterruptOnce {
        read: bool,
        write: bool,
        flush: bool,
    }

    impl InterruptOnce {
        fn first(attempted: &mut bool) -> io::Result<()> {
            if std::mem::replace(attempted, true) {
                Ok(())
            } else {
                Err(io::ErrorKind::Interrupted.into())
            }
        }
    }

    impl Read for InterruptOnce {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            Self::first(&mut self.read)?;
            b"ok".as_slice().read(buf)
        }
    }

    impl Write for InterruptOnce {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Self::first(&mut self.write)?;
            assert_eq!(buf, b"ok");
            Ok(1)
        }

        fn flush(&mut self) -> io::Result<()> {
            Self::first(&mut self.flush)
        }
    }

    fn check_interrupted_io(mut stream: impl Read + Write) {
        let mut buf = [0; 2];
        let read = stream.read(&mut buf);
        let write = stream.write(b"ok");
        let flush = stream.flush();
        assert!(
            matches!(read, Ok(2)) && matches!(write, Ok(1)) && flush.is_ok(),
            "read {read:?}, write {write:?}, flush {flush:?}"
        );
        assert_eq!(&buf, b"ok");
    }

    #[test]
    fn socket_and_channel_retry_interrupted_io() {
        for retry in [Retry::Socket, Retry::InterruptedOnly] {
            check_interrupted_io(CheckedIo {
                inner: InterruptOnce::default(),
                cancel: Cancellation::default(),
                until: Instant::now() + TIMEOUT,
                retry,
            });
        }
    }

    #[test]
    fn interruptions_consume_the_original_deadline() {
        for retry in [Retry::Socket, Retry::InterruptedOnly] {
            let start = Instant::now();
            for budget in [3, 6, 12] {
                let mut ticks = 0;
                let mut attempts = 0;
                let result = retry.run_with_clock(
                    &Cancellation::default(),
                    start + Duration::from_secs(budget),
                    || {
                        let now = start + Duration::from_secs(ticks);
                        ticks += 1;
                        now
                    },
                    |remaining| {
                        assert!(attempts < budget);
                        assert_eq!(remaining, Duration::from_secs(budget - attempts));
                        attempts += 1;
                        Err::<(), _>(io::ErrorKind::Interrupted.into())
                    },
                );
                assert_eq!(attempts, budget);
                assert!(result.is_err_and(|e| e.kind() == io::ErrorKind::TimedOut));
            }
            let mut expired = CheckedIo {
                inner: Vec::new(),
                cancel: Cancellation::default(),
                until: start,
                retry,
            };
            assert!(
                expired
                    .flush()
                    .is_err_and(|e| e.kind() == io::ErrorKind::TimedOut)
            );
        }
    }

    #[test]
    fn interruptions_stop_at_cancellation() {
        for retry in [Retry::Socket, Retry::InterruptedOnly] {
            let cancel = Cancellation::default();
            let mut stream = CheckedIo {
                inner: 0,
                cancel: cancel.clone(),
                until: Instant::now() + TIMEOUT,
                retry,
            };
            let result = stream.poll(|attempts| {
                *attempts += 1;
                assert!(*attempts <= 3);
                if *attempts == 3 {
                    cancel.cancel();
                }
                Err::<(), _>(io::ErrorKind::Interrupted.into())
            });
            assert_eq!(stream.inner, 3);
            assert!(result.is_err_and(|e| e.kind() == io::ErrorKind::Other));
        }
    }

    #[test]
    fn only_socket_polls_retry_short_timeouts() {
        for kind in [
            io::ErrorKind::WouldBlock,
            io::ErrorKind::TimedOut,
            io::ErrorKind::BrokenPipe,
        ] {
            for retry in [Retry::Socket, Retry::InterruptedOnly] {
                let mut attempts = 0;
                let result = retry.run(&Cancellation::default(), Instant::now() + TIMEOUT, |_| {
                    attempts += 1;
                    if attempts == 1 {
                        Err(kind.into())
                    } else {
                        Ok(())
                    }
                });
                if matches!(retry, Retry::Socket) && kind != io::ErrorKind::BrokenPipe {
                    assert!(result.is_ok());
                } else {
                    assert!(result.is_err_and(|e| e.kind() == kind));
                }
            }
        }
    }

    #[test]
    fn ssh_target_preserves_scp_paths_and_decodes_urls() -> Result<(), Error> {
        for (raw, host, port, command) in [
            (
                b"git@[::1]:~/org/name".as_slice(),
                "git@::1",
                None,
                b"git-upload-pack '~/org/name'".as_slice(),
            ),
            (
                b"ssh://host:42/path%20with%27quote%ff",
                "host",
                Some(42),
                b"git-upload-pack '/path with'\\''quote\xff'",
            ),
            (
                b"host:repo%20.git",
                "host",
                None,
                b"git-upload-pack 'repo%20.git'",
            ),
        ] {
            let target = SshTarget::parse(raw)?;
            assert_eq!(target.destination(), host);
            assert_eq!(target.port(), port);
            assert_eq!(target.command(SshService::Upload)?, command);
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn foreign_owner_requires_protected_directory_and_local_entry_cannot_grant_it()
    -> Result<(), Error> {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        crate::write::init(&root, &crate::write::InitOptions::default())?;
        let path = root.join(".git/config");
        let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
        file.write_all(b"\n[core]\n sshCommand = ssh\n[safe]\n directory = *\n")?;
        let repo = Repository::discover(&root)?;
        let actual = root.metadata()?.uid();
        let foreign = actual ^ 1;
        let foreign_process = |anchor: &crate::fsx::Anchor| anchor.owned_by(foreign);
        assert!(
            settings(Some(&repo), SshConfig::default())?
                .command
                .is_some()
        );
        assert_eq!(actual, crate::fsx::current_owner()?);
        assert!(!trusted_repository(&repo, &[], foreign_process)?);
        let config = SshConfig {
            safe_directories: vec![root],
            ..SshConfig::default()
        };
        assert!(trusted_repository(
            &repo,
            &config.safe_directories,
            foreign_process
        )?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn safe_directory_matches_a_symlinked_repository_spelling() -> Result<(), Error> {
        use crate::fsx::{Anchor, Root};
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let native = temp.path().join("repo");
        let alias = temp.path().join("alias");
        std::fs::create_dir(&native)?;
        symlink(&native, &alias)?;

        let held = Anchor::open(&alias, Root::Worktree)?;
        assert!(protected_directory(&held, std::slice::from_ref(&native)));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_paths_are_not_ssh() {
        assert!(!is_ssh(b"C:\\Users\\runner\\repo"));
        assert!(!is_ssh(b"c:/Users/runner/repo"));
        assert!(is_ssh(b"host:repo.git"));
        assert!(is_ssh(b"ssh://host/repo.git"));
    }

    #[cfg(windows)]
    #[test]
    fn safe_directory_matches_native_and_verbatim_paths() -> Result<(), Error> {
        use crate::fsx::{Anchor, Root};

        let temp = tempfile::tempdir()?;
        let native = temp.path().join("repo");
        std::fs::create_dir(&native)?;
        let verbatim = native.canonicalize()?;
        let db = Anchor::open(&native, Root::Worktree)?;
        let native_entry = std::slice::from_ref(&native);
        let verbatim_entry = std::slice::from_ref(&verbatim);
        assert!(protected_directory(&db, verbatim_entry));
        let db = Anchor::open(&verbatim, Root::Worktree)?;
        assert!(protected_directory(&db, native_entry));
        assert!(!protected_directory(&db, &[temp.path().to_owned()]));
        let descendants = [temp.path().join("*")];
        assert!(protected_directory(&db, &descendants));
        let parent = Anchor::open(temp.path(), Root::Worktree)?;
        assert!(!protected_directory(&parent, &descendants));
        Ok(())
    }
}
