//! Bounded credential-cache socket exchange and daemon state.

use std::{
    collections::VecDeque,
    fs::{self, DirBuilder, Permissions},
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use super::{CREDENTIAL_LIMIT, CredentialOperation, Error, plumbing::Credential};
use crate::{
    fsx::{Anchor, Root},
    store::config_stack::home,
    write::{LockFile, native_bytes},
};

const MAX_ENTRIES: usize = 1024;
const MAX_TIMEOUT: u32 = 7 * 24 * 3600;
const STREAM_TIMEOUT: Duration = Duration::from_secs(2);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

pub fn default_socket() -> Result<PathBuf, Error> {
    let home = home();
    let legacy = home.as_ref().map(|home| home.join(".git-credential-cache"));
    if let Some(legacy) = legacy.filter(|dir| dir.is_dir()) {
        return Ok(legacy.join("socket"));
    }
    crate::environment::var_os("XDG_CACHE_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".cache")))
        .map(|dir| dir.join("git/credential/socket"))
        .ok_or(Error::Protocol("no credential-cache location"))
}

/// Exchange one command. Only store may start an absent daemon.
pub fn request(
    socket: &Path,
    operation: Option<CredentialOperation>,
    timeout: u32,
    input: &[u8],
    start: impl FnOnce() -> io::Result<()>,
) -> Result<Vec<u8>, Error> {
    let record = Credential::parse(input)?;
    if let Some(operation) = operation {
        if matches!(operation, CredentialOperation::Store) && !record.complete() {
            return Ok(Vec::new());
        }
        if !record.has_selector() {
            return Ok(Vec::new());
        }
    }
    if timeout > MAX_TIMEOUT {
        return Err(Error::Protocol("credential-cache timeout exceeds limit"));
    }
    let mut stream = match connect(socket)? {
        Some(stream) => stream,
        None if matches!(operation, Some(CredentialOperation::Store)) => {
            let startup = start();
            match connect(socket)? {
                Some(stream) => stream,
                None => {
                    startup?;
                    return Err(Error::Protocol("credential-cache daemon did not start"));
                }
            }
        }
        None => return Ok(Vec::new()),
    };
    prepare(&stream)?;
    let deadline = Instant::now() + EXCHANGE_DEADLINE;
    let action = operation.map_or("exit", CredentialOperation::as_str);
    let mut request = format!("action={action}\ntimeout={timeout}\n").into_bytes();
    request.extend_from_slice(input);
    write_all_until(&mut stream, &request, deadline)?;
    stream.shutdown(Shutdown::Write)?;
    let result = read_until_eof(&mut stream, CREDENTIAL_LIMIT + 1, deadline)?;
    Credential::parse(&result)?;
    Ok(result)
}

/// Total time one client or daemon exchange may take, including retries.
const EXCHANGE_DEADLINE: Duration = Duration::from_secs(10);
const CONNECT_ATTEMPTS: u32 = 8;
const MAX_BACKOFF: Duration = Duration::from_millis(250);

/// Blocking mode with per-call timeouts. On BSD-derived systems an accepted
/// socket inherits the listener's `O_NONBLOCK`, so set it explicitly.
fn prepare(stream: &UnixStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(STREAM_TIMEOUT))?;
    stream.set_write_timeout(Some(STREAM_TIMEOUT))
}

/// Transient socket conditions: `EAGAIN`/`EWOULDBLOCK`, `EINTR` and a
/// per-call timeout. Each retry is bounded by the exchange deadline.
fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted | io::ErrorKind::TimedOut
    )
}

fn backoff(delay: &mut Duration, deadline: Instant, error: io::Error) -> io::Result<()> {
    let now = Instant::now();
    if now >= deadline {
        return Err(error);
    }
    std::thread::sleep((*delay).min(deadline - now));
    *delay = (*delay * 2).min(MAX_BACKOFF);
    Ok(())
}

fn write_all_until(stream: &mut UnixStream, bytes: &[u8], deadline: Instant) -> io::Result<()> {
    let mut written = 0;
    let mut delay = Duration::from_millis(1);
    while written < bytes.len() {
        match stream.write(&bytes[written..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => written += count,
            Err(error) if transient(&error) => backoff(&mut delay, deadline, error)?,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Read to EOF, returning at most `limit` bytes (callers reject the excess).
fn read_until_eof(stream: &mut UnixStream, limit: usize, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let mut delay = Duration::from_millis(1);
    while bytes.len() < limit {
        let room = (limit - bytes.len()).min(buffer.len());
        match stream.read(&mut buffer[..room]) {
            Ok(0) => break,
            Ok(count) => bytes.extend_from_slice(&buffer[..count]),
            Err(error) if transient(&error) => backoff(&mut delay, deadline, error)?,
            Err(error) => return Err(error),
        }
    }
    Ok(bytes)
}

fn connect(socket: &Path) -> Result<Option<UnixStream>, Error> {
    match fs::symlink_metadata(socket) {
        Ok(meta) if meta.file_type().is_socket() && meta.mode() & 0o022 == 0 => {
            let parent = check_parent(socket, false)?;
            if fs::symlink_metadata(parent)?.uid() != meta.uid() {
                return Err(Error::Protocol(
                    "credential-cache socket owner differs from its directory",
                ));
            }
        }
        Ok(_) => return Err(Error::Protocol("unsafe credential-cache socket")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    // A full listen backlog reports `EAGAIN`; retry with bounded backoff.
    let deadline = Instant::now() + EXCHANGE_DEADLINE;
    let mut delay = Duration::from_millis(2);
    for attempt in 1..=CONNECT_ATTEMPTS {
        match UnixStream::connect(socket) {
            Ok(stream) => return Ok(Some(stream)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                ) =>
            {
                return Ok(None);
            }
            Err(error) if transient(&error) && attempt < CONNECT_ATTEMPTS => {
                backoff(&mut delay, deadline, error)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(Error::Protocol(
        "credential-cache daemon is not accepting connections",
    ))
}

fn check_parent(socket: &Path, create: bool) -> Result<&Path, Error> {
    let parent = socket
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or(Error::Protocol(
            "credential-cache requires an absolute socket path",
        ))?;
    if create && !parent.exists() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let meta = fs::symlink_metadata(parent)?;
    if !meta.is_dir() || meta.mode() & 0o777 != 0o700 {
        return Err(Error::Protocol(
            "credential-cache socket directory must have mode 0700",
        ));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if meta.uid() != crate::fsx::current_owner()? {
        return Err(Error::Protocol(
            "credential-cache socket directory belongs to another user",
        ));
    }
    Ok(parent)
}

struct SocketFile<'a> {
    path: &'a Path,
    device: u64,
    inode: u64,
}

impl Drop for SocketFile<'_> {
    fn drop(&mut self) {
        if fs::symlink_metadata(self.path).is_ok_and(|meta| {
            meta.file_type().is_socket() && meta.dev() == self.device && meta.ino() == self.inode
        }) {
            let _ = fs::remove_file(self.path);
        }
    }
}

/// Run a single user's credential-cache daemon and signal readiness on output.
pub fn serve(socket: &Path, output: &mut impl Write) -> Result<(), Error> {
    let parent = check_parent(socket, true)?;
    let file = socket
        .file_name()
        .ok_or(Error::Protocol("invalid credential-cache socket path"))?;
    let anchor = Anchor::open(parent, Root::Worktree)?;
    let bind = LockFile::acquire_at(&anchor, &native_bytes(file)?)?;
    if connect(socket)?.is_some() {
        output.write_all(b"ok\n")?;
        output.flush()?;
        return Ok(());
    }
    if fs::symlink_metadata(socket).is_ok_and(|meta| meta.file_type().is_socket()) {
        anchor.unlink(&native_bytes(file)?)?;
    }
    let listener = UnixListener::bind(socket)?;
    let meta = fs::symlink_metadata(socket)?;
    let _cleanup = SocketFile {
        path: socket,
        device: meta.dev(),
        inode: meta.ino(),
    };
    fs::set_permissions(socket, Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    drop(bind);
    output.write_all(b"ok\n")?;
    output.flush()?;
    let mut cache = VecDeque::new();
    let mut activity = Instant::now();
    loop {
        let now = Instant::now();
        cache.retain(|(expiry, _)| now < *expiry);
        if cache.is_empty() && now.duration_since(activity) >= IDLE_TIMEOUT {
            return Ok(());
        }
        match listener.accept() {
            Ok((stream, _)) => {
                activity = now;
                if matches!(handle(stream, &mut cache, now), Ok(true)) {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
}

fn handle(
    mut stream: UnixStream,
    cache: &mut VecDeque<(Instant, Credential)>,
    now: Instant,
) -> Result<bool, Error> {
    prepare(&stream)?;
    let deadline = Instant::now() + EXCHANGE_DEADLINE;
    let input = read_until_eof(&mut stream, CREDENTIAL_LIMIT + 64, deadline)?;
    let mut lines = input.splitn(3, |&byte| byte == b'\n');
    let action = lines
        .next()
        .and_then(|line| line.strip_prefix(b"action="))
        .ok_or(Error::Protocol("invalid cache action"))?;
    let timeout: u32 = lines
        .next()
        .and_then(|line| line.strip_prefix(b"timeout="))
        .and_then(|number| std::str::from_utf8(number).ok())
        .and_then(|number| number.parse().ok())
        .filter(|timeout| *timeout <= MAX_TIMEOUT)
        .ok_or(Error::Protocol("invalid cache timeout"))?;
    let record = Credential::parse(lines.next().unwrap_or_default())?;
    match action {
        b"get" if record.has_selector() => {
            if let Some((_, matched)) = cache.iter().find(|(_, entry)| record.matches(entry)) {
                write_all_until(&mut stream, &matched.reply(), deadline)?;
            }
        }
        b"erase" if record.has_selector() => cache.retain(|(_, entry)| !record.matches(entry)),
        b"store" if record.complete() => {
            let scope = record.scope();
            cache.retain(|(_, entry)| !scope.matches(entry));
            if cache.len() == MAX_ENTRIES {
                cache.pop_back();
            }
            if timeout != 0 {
                cache.push_front((now + Duration::from_secs(u64::from(timeout)), record));
            }
        }
        b"exit" => return Ok(true),
        _ => {}
    }
    Ok(false)
}
