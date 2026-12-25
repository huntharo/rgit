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
    start: impl FnMut() -> io::Result<()>,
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
    let action = operation.map_or("exit", CredentialOperation::as_str);
    let mut request = format!("action={action}\ntimeout={timeout}\n").into_bytes();
    request.extend_from_slice(input);
    let store = matches!(operation, Some(CredentialOperation::Store));
    deliver(socket, store, &request, start, exchange)
}

/// Send `request` with `exchange`. Only a store starts an absent daemon or
/// tries again after one that retired without answering.
fn deliver(
    socket: &Path,
    store: bool,
    request: &[u8],
    mut start: impl FnMut() -> io::Result<()>,
    mut exchange: impl FnMut(UnixStream, &[u8]) -> io::Result<Vec<u8>>,
) -> Result<Vec<u8>, Error> {
    let mut attempts = 0;
    loop {
        let stream = match connect(socket)? {
            Some(stream) => stream,
            None if store => started(socket, start())?,
            None => return Ok(Vec::new()),
        };
        attempts += 1;
        match exchange(stream, request) {
            Ok(result) => {
                Credential::parse(&result)?;
                return Ok(result);
            }
            // The daemon retired without answering. Its cache went with it,
            // so only a store has anything left to do, and repeating one
            // replaces the same record.
            Err(error) if disconnected(&error) => {
                if !store {
                    return Ok(Vec::new());
                }
                if attempts == STORE_ATTEMPTS {
                    return Err(error.into());
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Wait for the daemon that `startup` launched. A concurrent client's daemon
/// may hold the bind lock, so a failed start is final only if no daemon
/// appears.
fn started(socket: &Path, startup: io::Result<()>) -> Result<UnixStream, Error> {
    let deadline = Instant::now() + STARTUP_DEADLINE;
    let mut delay = Duration::from_millis(1);
    loop {
        if let Some(stream) = connect(socket)? {
            return Ok(stream);
        }
        if Instant::now() >= deadline {
            startup?;
            return Err(Error::Protocol("credential-cache daemon did not start"));
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(MAX_BACKOFF);
    }
}

fn exchange(mut stream: UnixStream, request: &[u8]) -> io::Result<Vec<u8>> {
    prepare(&stream)?;
    let deadline = Instant::now() + EXCHANGE_DEADLINE;
    write_all_until(&mut stream, request, deadline)?;
    finish(&mut stream, deadline)
}

/// Close the request side and collect the reply. C Git's daemon stops reading
/// at the blank line and may already have replied and closed. macOS then
/// fails the shutdown with `ENOTCONN` although the reply is still buffered.
fn finish(stream: &mut UnixStream, deadline: Instant) -> io::Result<Vec<u8>> {
    match stream.shutdown(Shutdown::Write) {
        Err(error) if error.kind() != io::ErrorKind::NotConnected => return Err(error),
        _ => {}
    }
    read_until_eof(stream, CREDENTIAL_LIMIT + 1, deadline)
}

/// The peer closed the connection before the exchange completed.
fn disconnected(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::NotConnected
    )
}

/// Total time one client or daemon exchange may take, including retries.
const EXCHANGE_DEADLINE: Duration = Duration::from_secs(10);
const STARTUP_DEADLINE: Duration = Duration::from_secs(1);
const STORE_ATTEMPTS: u32 = 3;
const CONNECT_ATTEMPTS: u32 = 8;
const MODE_ATTEMPTS: u32 = 10;
const MAX_BACKOFF: Duration = Duration::from_millis(250);

/// Blocking mode with per-call timeouts. On BSD-derived systems an accepted
/// socket inherits the listener's `O_NONBLOCK`, so set it explicitly. macOS
/// rejects timeouts with `EINVAL` once the peer has closed. Calls on that
/// socket cannot block, and its buffered bytes must still be read.
fn prepare(stream: &UnixStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    for result in [
        stream.set_read_timeout(Some(STREAM_TIMEOUT)),
        stream.set_write_timeout(Some(STREAM_TIMEOUT)),
    ] {
        match result {
            Err(error) if error.kind() != io::ErrorKind::InvalidInput => return Err(error),
            _ => {}
        }
    }
    Ok(())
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
            // A peer that closes with unread input resets the connection
            // after its reply. Keep a reply that ends on a whole line.
            Err(error) if disconnected(&error) && bytes.ends_with(b"\n") => break,
            Err(error) => return Err(error),
        }
    }
    Ok(bytes)
}

fn connect(socket: &Path) -> Result<Option<UnixStream>, Error> {
    let mut found = fs::symlink_metadata(socket);
    // A starting daemon binds with the umask and then restricts the mode.
    for _ in 0..MODE_ATTEMPTS {
        if !matches!(&found, Ok(meta) if meta.file_type().is_socket() && meta.mode() & 0o022 != 0) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
        found = fs::symlink_metadata(socket);
    }
    match found {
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
                if disconnected(&error)
                    || matches!(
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
    let bind = LockFile::acquire_at(
        &anchor,
        &native_bytes(file)?,
        crate::fsx::FsyncComponent::Reference,
    )?;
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
        match listener.accept() {
            Ok((stream, _)) => {
                activity = now;
                if matches!(handle(stream, &mut cache, now), Ok(true)) {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                // Serve a client that is already queued before retiring.
                if cache.is_empty() && now.duration_since(activity) >= IDLE_TIMEOUT {
                    return Ok(());
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: &[u8] = b"action=get\ntimeout=9\nprotocol=https\nhost=h\n\n";
    const REPLY: &[u8] = b"username=u\npassword=p\n";

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    /// Read like C Git's daemon, which stops at the blank line, not at EOF.
    fn read_request(peer: &mut UnixStream) -> io::Result<()> {
        let mut seen = Vec::new();
        while !seen.ends_with(b"\n\n") {
            let mut byte = [0];
            peer.read_exact(&mut byte)?;
            seen.push(byte[0]);
        }
        Ok(())
    }

    /// The reported macOS failure as one fixed interleaving: the daemon
    /// replies and closes before the client shuts its write side.
    #[test]
    fn a_reply_survives_a_peer_that_closed_before_the_shutdown() -> io::Result<()> {
        let (mut client, mut peer) = UnixStream::pair()?;
        prepare(&client)?;
        write_all_until(&mut client, REQUEST, deadline())?;
        read_request(&mut peer)?;
        peer.write_all(REPLY)?;
        drop(peer);
        #[cfg(target_os = "macos")]
        assert_eq!(
            client
                .try_clone()?
                .shutdown(Shutdown::Write)
                .map_err(|e| e.kind()),
            Err(io::ErrorKind::NotConnected),
            "the schedule no longer reaches the ENOTCONN case"
        );
        assert_eq!(finish(&mut client, deadline())?, REPLY);
        Ok(())
    }

    /// Close the peer at every step of an exchange. The client returns the
    /// whole reply, an empty one, or an error it classifies as a disconnect.
    #[test]
    fn every_peer_close_point_yields_a_reply_or_a_disconnect() -> io::Result<()> {
        for close in [
            "accepted",
            "partly read",
            "read",
            "replied",
            "after shutdown",
        ] {
            let (mut client, mut peer) = UnixStream::pair()?;
            if close == "accepted" {
                drop(peer);
                prepare(&client)?;
                let result = write_all_until(&mut client, REQUEST, deadline())
                    .and_then(|()| finish(&mut client, deadline()));
                assert!(matches!(&result, Err(e) if disconnected(e)), "{result:?}");
                continue;
            }
            prepare(&client)?;
            write_all_until(&mut client, REQUEST, deadline())?;
            if close == "partly read" {
                peer.read_exact(&mut [0; 4])?;
            } else {
                read_request(&mut peer)?;
            }
            let replied = close != "read";
            if replied {
                peer.write_all(REPLY)?;
            }
            if close == "after shutdown" {
                client.shutdown(Shutdown::Write)?;
                assert_eq!(peer.read(&mut [0])?, 0);
            }
            drop(peer);
            let expected: &[u8] = if replied { REPLY } else { b"" };
            assert_eq!(finish(&mut client, deadline())?, expected, "{close}");
        }
        Ok(())
    }

    fn socket_dir() -> io::Result<(tempfile::TempDir, PathBuf)> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700))?;
        let socket = dir.path().canonicalize()?.join("s");
        Ok((dir, socket))
    }

    const RECORD: &[u8] = b"protocol=https\nhost=h\nusername=u\npassword=p\n";
    const QUERY: &[u8] = b"protocol=https\nhost=h\n";

    /// Accept one client, drop it unserved and retire, like a daemon that
    /// exits with a queued connection.
    fn retiring(socket: &Path) -> io::Result<std::thread::JoinHandle<io::Result<()>>> {
        let listener = UnixListener::bind(socket)?;
        fs::set_permissions(socket, Permissions::from_mode(0o600))?;
        let path = socket.to_owned();
        Ok(std::thread::spawn(move || {
            let (stream, _) = listener.accept()?;
            fs::remove_file(path)?;
            drop((stream, listener));
            Ok(())
        }))
    }

    fn joined(thread: std::thread::JoinHandle<io::Result<()>>) -> io::Result<()> {
        thread
            .join()
            .map_err(|_| io::Error::other("daemon panicked"))?
    }

    #[test]
    fn a_retiring_daemon_is_a_miss_for_reads() -> Result<(), Error> {
        for operation in [
            Some(CredentialOperation::Get),
            Some(CredentialOperation::Erase),
            None,
        ] {
            let (_dir, socket) = socket_dir()?;
            let daemon = retiring(&socket)?;
            let reply = request(&socket, operation, 60, QUERY, || {
                Err(io::Error::other("only store may start a daemon"))
            })?;
            assert!(reply.is_empty());
            joined(daemon)?;
        }
        Ok(())
    }

    fn daemon(socket: &Path) -> io::Result<std::thread::JoinHandle<Result<(), Error>>> {
        struct Ready(std::sync::mpsc::Sender<()>);
        impl Write for Ready {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let _ = self.0.send(());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (ready, wait) = std::sync::mpsc::channel();
        let path = socket.to_owned();
        let thread = std::thread::spawn(move || serve(&path, &mut Ready(ready)));
        wait.recv()
            .map_err(|_| io::Error::other("credential-cache daemon failed to start"))?;
        Ok(thread)
    }

    /// Racing stores launch competing daemons. Exactly one binds, and every
    /// client's record reaches it.
    #[test]
    fn concurrent_first_stores_share_one_daemon() -> Result<(), Error> {
        for _ in 0..8 {
            let (_dir, socket) = socket_dir()?;
            let gate = std::sync::Barrier::new(6);
            let results: Vec<_> = std::thread::scope(|scope| {
                let clients: Vec<_> = (0..6)
                    .map(|i| {
                        let (gate, socket) = (&gate, &socket);
                        scope.spawn(move || {
                            let record =
                                format!("protocol=https\nhost=h{i}\nusername=u\npassword=p\n");
                            gate.wait();
                            request(
                                socket,
                                Some(CredentialOperation::Store),
                                60,
                                record.as_bytes(),
                                || daemon(socket).map(drop),
                            )
                        })
                    })
                    .collect();
                clients.into_iter().map(|client| client.join()).collect()
            });
            for result in results {
                assert!(matches!(&result, Ok(Ok(_))), "{result:?}");
            }
            let absent = || Err(io::Error::other("the daemon disappeared"));
            for i in 0..6 {
                let query = format!("protocol=https\nhost=h{i}\n");
                let get = Some(CredentialOperation::Get);
                let reply = request(&socket, get, 60, query.as_bytes(), absent)?;
                assert_eq!(reply, REPLY, "client {i}");
            }
            request(&socket, None, 60, b"", absent)?;
        }
        Ok(())
    }

    /// Whether an unread request ends in a reset or a clean EOF depends on the
    /// system, so the first exchange reports the disconnect itself.
    #[test]
    fn a_store_restarts_a_daemon_that_retired_under_it() -> Result<(), Error> {
        let (_dir, socket) = socket_dir()?;
        let mut old = Some(retiring(&socket)?);
        let (mut starts, mut exchanges) = (0, 0);
        let store = [b"action=store\ntimeout=60\n", RECORD].concat();
        deliver(
            &socket,
            true,
            &store,
            || {
                starts += 1;
                daemon(&socket).map(drop)
            },
            |stream, request| {
                exchanges += 1;
                match old.take() {
                    Some(old) => {
                        joined(old)?;
                        Err(io::ErrorKind::BrokenPipe.into())
                    }
                    None => exchange(stream, request),
                }
            },
        )?;
        assert_eq!((starts, exchanges), (1, 2));
        let absent = || Err(io::Error::other("the daemon disappeared"));
        let get = Some(CredentialOperation::Get);
        assert_eq!(request(&socket, get, 60, QUERY, absent)?, REPLY);
        request(&socket, None, 60, b"", absent)?;
        Ok(())
    }

    #[test]
    fn a_store_gives_up_after_repeated_disconnects() -> Result<(), Error> {
        let (_dir, socket) = socket_dir()?;
        daemon(&socket)?;
        let present = || Err(io::Error::other("the daemon is running"));
        let mut exchanges = 0;
        let result = deliver(&socket, true, b"", present, |_, _| {
            exchanges += 1;
            Err(io::ErrorKind::ConnectionReset.into())
        });
        assert!(result.is_err());
        assert_eq!(exchanges, STORE_ATTEMPTS);
        request(&socket, None, 60, b"", present)?;
        Ok(())
    }
}
