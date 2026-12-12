use std::{
    io::{self, Read, Write},
    net::{Ipv6Addr, TcpStream, ToSocketAddrs},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use puressh::{
    client::{Client, Config, Transport},
    key::PrivateKey,
    known_hosts::KnownHosts,
};
use rgit_kernel::{
    pktline::hex_digit,
    ssh_argv::{self, Variant},
    transport::{Refusal, scheme},
};

use super::{Cancellation, Error, Options, Repository};

const TIMEOUT: Duration = Duration::from_secs(15);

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
    host: String,
    user: Option<String>,
    port: Option<u16>,
    path: Vec<u8>,
    executable: Option<Vec<u8>>,
}

impl SshTarget {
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
        let (authority, path, explicit) = if let Some(rest) = url.strip_prefix(b"ssh://") {
            scheme(url)?;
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

pub(super) fn is_ssh(url: &[u8]) -> bool {
    url.starts_with(b"ssh://")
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
        })
    }

    pub(super) fn session<T>(
        &self,
        service: SshService,
        use_stream: impl FnOnce(&mut dyn SshSession) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.options.cancellation.check()?;
        if self.target.executable.is_some() {
            // Refuse invalid overrides before either SSH adapter can dial.
            self.target.command(service)?;
        }
        if let Some(runner) = &self.options.ssh_runner {
            let mut stream = runner.open(
                &self.target,
                service,
                &self.settings,
                &self.options.cancellation,
            )?;
            let value = use_stream(stream.as_mut())?;
            stream.finish()?;
            return Ok(value);
        }
        self.in_process(service, use_stream)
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
        &self,
        service: SshService,
        use_stream: impl FnOnce(&mut dyn SshSession) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let credential = self.options.ssh_credential.as_ref().ok_or(Error::Protocol(
            "SSH requires an explicit identity and known_hosts file",
        ))?;
        let known =
            KnownHosts::from_bytes(&read_credential(&credential.known_hosts, 4 * 1024 * 1024)?);
        let key_bytes = read_credential(&credential.identity_file, 128 * 1024)?;
        let pem =
            std::str::from_utf8(&key_bytes).map_err(|_| Error::Protocol("invalid SSH key file"))?;
        let key = PrivateKey::parse_openssh_pem(pem, None)?;
        let config = Config::with_known_hosts(Arc::new(Mutex::new(known)));
        let mut socket = None;
        let mut failure = None;
        let until = Instant::now() + TIMEOUT;
        let port = self.target.port.unwrap_or(22);
        let user = self
            .target
            .user
            .as_deref()
            .ok_or(Error::Protocol("in-process SSH requires an explicit user"))?;
        for addr in (self.target.host.as_str(), port)
            .to_socket_addrs()?
            .take(16)
        {
            self.options.cancellation.check()?;
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match TcpStream::connect_timeout(&addr, remaining) {
                Ok(stream) => {
                    socket = Some(stream);
                    break;
                }
                Err(error) => failure = Some(error),
            }
        }
        let socket = socket.ok_or_else(|| {
            failure.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "SSH address unavailable")
            })
        })?;
        socket.set_read_timeout(Some(Duration::from_millis(250)))?;
        socket.set_write_timeout(Some(Duration::from_millis(250)))?;
        let transport = CheckedSocket {
            socket,
            cancel: self.options.cancellation.clone(),
            until: Instant::now() + Duration::from_secs(600),
        };
        let mut client = Client::connect_via(Box::new(transport), &self.target.host, port, config)?;
        client.authenticate_publickey(user, key.into_host_key()?)?;
        if matches!(service, SshService::Upload) {
            client.set_session_env(vec![("GIT_PROTOCOL".into(), "version=2".into())]);
        }
        let bytes = self.target.command(service)?;
        let command = std::str::from_utf8(&bytes)
            .map_err(|_| Error::Protocol("in-process SSH command is not UTF-8"))?;
        let channel = client.exec_stream(command)?;
        use_stream(&mut InProcess(channel))
    }
}

struct InProcess<T>(T);

impl<T: Read> Read for InProcess<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl<T: Write> Write for InProcess<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl<T: Read + Write> SshSession for InProcess<T> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        Ok(())
    }
}

fn read_credential(path: &std::path::Path, limit: u64) -> Result<Vec<u8>, Error> {
    let file = std::fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::Protocol(
            "SSH credential path must be a regular file",
        ));
    }
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(Error::Protocol("SSH credential file exceeds size limit"));
    }
    Ok(data)
}

struct CheckedSocket {
    socket: TcpStream,
    cancel: Cancellation,
    until: Instant,
}

impl CheckedSocket {
    fn poll<T>(
        &mut self,
        mut action: impl FnMut(&mut TcpStream) -> io::Result<T>,
    ) -> io::Result<T> {
        let deadline = self.until.min(Instant::now() + TIMEOUT);
        loop {
            if self.cancel.is_cancelled() {
                return Err(io::Error::other("SSH transport cancelled"));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "SSH transport timed out",
                ));
            }
            match action(&mut self.socket) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                result => return result,
            }
        }
    }
}

impl Read for CheckedSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.poll(|socket| socket.read(buffer))
    }
}

impl Write for CheckedSocket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.poll(|socket| socket.write(buffer))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

impl Transport for CheckedSocket {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket.set_read_timeout(Some(
            timeout.unwrap_or(TIMEOUT).min(Duration::from_millis(250)),
        ))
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
    owned: impl Fn(&crate::fsx::Anchor) -> Result<bool, Error>,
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

fn protected_directory(root: &crate::fsx::Anchor, entries: &[PathBuf]) -> bool {
    use std::path::Path;

    if entries.iter().any(|entry| entry == Path::new("*")) {
        return true;
    }
    let mut entries = entries
        .iter()
        .filter(|entry| entry.is_absolute())
        .peekable();
    if entries.peek().is_none() {
        return false;
    }
    let Some(canonical) = canonical_root(root) else {
        return false;
    };
    let path = canonical.as_path();
    entries.any(|entry| safe_directory(entry, path))
}

fn canonical_root(root: &crate::fsx::Anchor) -> Option<PathBuf> {
    // Discovery preserves the caller's spelling, which can use a symlink on
    // Unix or a DOS path on Windows. Canonicalize it like the allowance, then
    // verify the name still identifies the held directory.
    let path = root.display_path().canonicalize().ok()?;
    let reopened = crate::fsx::Anchor::open(&path, crate::fsx::Root::Worktree).ok()?;
    (reopened.id().ok()? == root.id().ok()?).then_some(path)
}

fn safe_directory(entry: &std::path::Path, root: &std::path::Path) -> bool {
    if entry.file_name().is_some_and(|name| name == "*") {
        return entry
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .is_some_and(|parent| root != parent && root.starts_with(parent));
    }
    entry.canonicalize().is_ok_and(|path| path == root)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn owned_by_current_user(anchor: &crate::fsx::Anchor) -> Result<bool, Error> {
    Ok(anchor.owned_by(crate::fsx::current_owner()?)?)
}

#[cfg(windows)]
fn owned_by_current_user(anchor: &crate::fsx::Anchor) -> Result<bool, Error> {
    Ok(anchor.owned_by_current_user()?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn owned_by_current_user(_: &crate::fsx::Anchor) -> Result<bool, Error> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let foreign_process = |anchor: &crate::fsx::Anchor| Ok(anchor.owned_by(foreign)?);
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
