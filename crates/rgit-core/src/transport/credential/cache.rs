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
    exchange_stream(&mut stream, operation, timeout, input, deadline)
}

fn peer_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotConnected | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    )
}

fn exchange_stream(
    stream: &mut UnixStream,
    operation: Option<CredentialOperation>,
    timeout: u32,
    input: &[u8],
    deadline: Instant,
) -> Result<Vec<u8>, Error> {
    exchange_stream_with_hook(stream, operation, timeout, input, deadline, || {})
}

fn exchange_stream_with_hook(
    stream: &mut UnixStream,
    operation: Option<CredentialOperation>,
    timeout: u32,
    input: &[u8],
    deadline: Instant,
    post_write: impl FnOnce(),
) -> Result<Vec<u8>, Error> {
    let action = operation.map_or("exit", CredentialOperation::as_str);
    let mut request = format!("action={action}\ntimeout={timeout}\n").into_bytes();
    request.extend_from_slice(input);
    let written = write_all_until(stream, &request, deadline);
    match written {
        Ok(()) => {}
        // A daemon processing `exit` can close its socket right after reading
        // `action=exit\n` before draining the trailing `timeout=` line.
        Err((count, error))
            if operation.is_none() && count >= b"action=exit\n".len() && peer_closed(&error) => {}
        Err((_, error)) => return Err(error.into()),
    }
    post_write();
    // On BSD/macOS, `shutdown(SHUT_WR)` returns `ENOTCONN` once the peer has
    // closed its end, even when the request was delivered and a reply is
    // buffered for reading.
    if let Err(error) = stream.shutdown(Shutdown::Write)
        && !peer_closed(&error)
    {
        return Err(error.into());
    }
    let result = match read_until_eof(stream, CREDENTIAL_LIMIT + 1, deadline) {
        Ok(bytes) => bytes,
        // On `exit`, closing with the unread `timeout=` line can surface
        // `ECONNRESET`/`ENOTCONN` instead of EOF.
        Err(error) if operation.is_none() && peer_closed(&error) => Vec::new(),
        Err(error) => return Err(error.into()),
    };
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

fn write_all_until(
    stream: &mut UnixStream,
    bytes: &[u8],
    deadline: Instant,
) -> Result<(), (usize, io::Error)> {
    let mut written = 0;
    let mut delay = Duration::from_millis(1);
    while written < bytes.len() {
        match stream.write(&bytes[written..]) {
            Ok(0) => return Err((written, io::ErrorKind::WriteZero.into())),
            Ok(count) => written += count,
            Err(error) if transient(&error) => {
                backoff(&mut delay, deadline, error).map_err(|err| (written, err))?;
            }
            Err(error) => return Err((written, error)),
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
    let listener = bind_private_socket(parent, socket)?;
    let meta = fs::symlink_metadata(socket)?;
    let _cleanup = SocketFile {
        path: socket,
        device: meta.dev(),
        inode: meta.ino(),
    };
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
    if action == b"exit" {
        return Ok(true);
    }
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
                write_all_until(&mut stream, &matched.reply(), deadline).map_err(|(_, e)| e)?;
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
        _ => {}
    }
    Ok(false)
}

/// Bind a socket at mode 0600 before publishing its final name when the
/// temporary path fits within Unix `sun_path`, avoiding a mode-0755 race for
/// concurrent clients.
fn bind_private_socket(parent: &Path, socket: &Path) -> io::Result<UnixListener> {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(".tmp-{}-{seq}.sock", std::process::id()));
    // macOS `sun_path` is 104 bytes including NUL; leave room safely below it.
    if tmp.as_os_str().as_encoded_bytes().len() < 96 {
        let _ = fs::remove_file(&tmp);
        let listener = UnixListener::bind(&tmp)?;
        let publish = (|| -> io::Result<()> {
            fs::set_permissions(&tmp, Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;
            fs::rename(&tmp, socket)?;
            Ok(())
        })();
        if let Err(error) = publish {
            let _ = fs::remove_file(&tmp);
            return Err(error);
        }
        return Ok(listener);
    }
    let listener = UnixListener::bind(socket)?;
    fs::set_permissions(socket, Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn early_peer_close_before_shutdown_preserves_exit_store_and_get() -> Result<(), Error> {
        let deadline = Instant::now() + Duration::from_secs(5);

        // 1. Peer closes right after reading `action=exit\n` (leaving `timeout=` unread).
        // Without ignoring `ENOTCONN` on `shutdown(Shutdown::Write)`, macOS fails with os error 57.
        for _ in 0..32 {
            let (mut client, mut server) = UnixStream::pair()?;
            prepare(&client)?;
            prepare(&server)?;
            let peer = std::thread::spawn(move || -> io::Result<()> {
                let mut line = [0u8; b"action=exit\n".len()];
                server.read_exact(&mut line)?;
                assert_eq!(&line, b"action=exit\n");
                drop(server);
                Ok(())
            });
            let reply = exchange_stream(&mut client, None, 900, b"", deadline)?;
            assert!(reply.is_empty());
            peer.join()
                .map_err(|_| Error::Protocol("peer panicked"))??;
        }

        // 2. Peer reads `get` up to `\n\n`, sends reply, and closes immediately before client shutdown.
        let query = b"protocol=https\nhost=example.test\n\n";
        let expected = b"username=alice\npassword=secret\n";
        for _ in 0..32 {
            let (mut client, mut server) = UnixStream::pair()?;
            prepare(&client)?;
            prepare(&server)?;
            let peer = std::thread::spawn(move || -> io::Result<()> {
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\n\n") {
                    server.read_exact(&mut byte)?;
                    buf.push(byte[0]);
                }
                server.write_all(expected)?;
                drop(server);
                Ok(())
            });
            let reply = exchange_stream(
                &mut client,
                Some(CredentialOperation::Get),
                900,
                query,
                deadline,
            )?;
            assert_eq!(reply, expected);
            peer.join()
                .map_err(|_| Error::Protocol("peer panicked"))??;
        }

        // 3. Peer reads `store` up to `\n\n` and closes immediately before client shutdown.
        let record = b"protocol=https\nhost=example.test\nusername=alice\npassword=secret\n\n";
        for _ in 0..32 {
            let (mut client, mut server) = UnixStream::pair()?;
            prepare(&client)?;
            prepare(&server)?;
            let peer = std::thread::spawn(move || -> io::Result<()> {
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\n\n") {
                    server.read_exact(&mut byte)?;
                    buf.push(byte[0]);
                }
                drop(server);
                Ok(())
            });
            let reply = exchange_stream(
                &mut client,
                Some(CredentialOperation::Store),
                900,
                record,
                deadline,
            )?;
            assert!(reply.is_empty());
            peer.join()
                .map_err(|_| Error::Protocol("peer panicked"))??;
        }

        // 4. Deterministic post-write barrier exercising `exchange_stream_with_hook` directly:
        // force peer close strictly BEFORE `shutdown(SHUT_WR)` for both `exit` and `get`.
        {
            let (mut client, mut server) = UnixStream::pair()?;
            prepare(&client)?;
            prepare(&server)?;
            let closed = Arc::new(Barrier::new(2));
            let closed_peer = Arc::clone(&closed);
            let peer = std::thread::spawn(move || -> io::Result<()> {
                let mut line = [0u8; b"action=exit\n".len()];
                server.read_exact(&mut line)?;
                drop(server);
                closed_peer.wait();
                Ok(())
            });
            let reply = exchange_stream_with_hook(&mut client, None, 900, b"", deadline, || {
                closed.wait();
            })?;
            assert!(reply.is_empty());
            peer.join()
                .map_err(|_| Error::Protocol("peer panicked"))??;
        }
        {
            let (mut client, mut server) = UnixStream::pair()?;
            prepare(&client)?;
            prepare(&server)?;
            let closed = Arc::new(Barrier::new(2));
            let closed_peer = Arc::clone(&closed);
            let peer = std::thread::spawn(move || -> io::Result<()> {
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\n\n") {
                    server.read_exact(&mut byte)?;
                    buf.push(byte[0]);
                }
                server.write_all(expected)?;
                drop(server);
                closed_peer.wait();
                Ok(())
            });
            let reply = exchange_stream_with_hook(
                &mut client,
                Some(CredentialOperation::Get),
                900,
                query,
                deadline,
                || {
                    closed.wait();
                },
            )?;
            assert_eq!(reply, expected);
            peer.join()
                .map_err(|_| Error::Protocol("peer panicked"))??;
        }

        // 5. Real write failure (peer closed BEFORE any bytes written on `store`) still errors.
        {
            let (mut client, server) = UnixStream::pair()?;
            prepare(&client)?;
            drop(server);
            let err = exchange_stream(
                &mut client,
                Some(CredentialOperation::Store),
                900,
                record,
                deadline,
            );
            assert!(err.is_err(), "write to dead peer must still fail");
        }

        Ok(())
    }

    #[test]
    fn seeded_mbt_credential_cache_daemon_and_concurrent_clients() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let cache_dir = dir.path().join("cache");
        DirBuilder::new().mode(0o700).create(&cache_dir)?;
        let socket = cache_dir.join("socket");

        let socket_srv = socket.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        struct SignalWriter(Option<std::sync::mpsc::Sender<()>>);
        impl Write for SignalWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if buf.contains(&b'\n')
                    && let Some(tx) = self.0.take()
                {
                    let _ = tx.send(());
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let server = std::thread::spawn(move || serve(&socket_srv, &mut SignalWriter(Some(tx))));
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| Error::Protocol("daemon did not become ready"))?;
        assert_eq!(
            fs::symlink_metadata(&socket)?.mode() & 0o777,
            0o600,
            "published socket must be mode 0600"
        );

        // Seeded MBT model: Vec<(host, user, pass)> in MRU order (newest first).
        let mut model: Vec<(String, String, String)> = Vec::new();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let hosts = ["alpha.test", "beta.test", "gamma.test", "delta.test"];
        let users = ["u1", "u2", "u3"];

        let steps = std::env::var("RGIT_MBT_RUNS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(64);
        for step in 0..steps {
            let host = hosts[(next() as usize) % hosts.len()];
            let user = users[(next() as usize) % users.len()];
            let op = next() % 3;
            match op {
                0 => {
                    let pass = format!("p-{step}-{}", next() % 1000);
                    let input = format!(
                        "protocol=https\nhost={host}\nusername={user}\npassword={pass}\n\n"
                    );
                    let out = request(
                        &socket,
                        Some(CredentialOperation::Store),
                        300,
                        input.as_bytes(),
                        || Ok(()),
                    )?;
                    assert!(out.is_empty());
                    model.retain(|(h, u, _)| !(h == host && u == user));
                    model.insert(0, (host.to_owned(), user.to_owned(), pass));
                }
                1 => {
                    let with_user = next() & 1 == 0;
                    let input = if with_user {
                        format!("protocol=https\nhost={host}\nusername={user}\n\n")
                    } else {
                        format!("protocol=https\nhost={host}\n\n")
                    };
                    let out = request(
                        &socket,
                        Some(CredentialOperation::Get),
                        300,
                        input.as_bytes(),
                        || Ok(()),
                    )?;
                    let expected = model
                        .iter()
                        .find(|(h, u, _)| h == host && (!with_user || u == user))
                        .map(|(_, u, p)| format!("username={u}\npassword={p}\n").into_bytes())
                        .unwrap_or_default();
                    assert_eq!(out, expected, "mismatch at step {step}");
                }
                _ => {
                    let with_user = next() & 1 == 0;
                    let input = if with_user {
                        format!("protocol=https\nhost={host}\nusername={user}\n\n")
                    } else {
                        format!("protocol=https\nhost={host}\n\n")
                    };
                    let out = request(
                        &socket,
                        Some(CredentialOperation::Erase),
                        300,
                        input.as_bytes(),
                        || Ok(()),
                    )?;
                    assert!(out.is_empty());
                    model.retain(|(h, u, _)| !(h == host && (!with_user || u == user)));
                }
            }
        }

        // Concurrent readers & writers hammering the daemon before clean exit.
        std::thread::scope(|scope| -> Result<(), Error> {
            let mut handles = Vec::new();
            for tid in 0..4usize {
                let sock = socket.clone();
                handles.push(scope.spawn(move || -> Result<(), Error> {
                    for iter in 0..16usize {
                        let rec = format!(
                            "protocol=https\nhost=conc-{tid}.test\nusername=u{tid}\npassword=p{iter}\n\n"
                        );
                        request(
                            &sock,
                            Some(CredentialOperation::Store),
                            300,
                            rec.as_bytes(),
                            || Ok(()),
                        )?;
                        let q = format!("protocol=https\nhost=conc-{tid}.test\n\n");
                        let reply = request(
                            &sock,
                            Some(CredentialOperation::Get),
                            300,
                            q.as_bytes(),
                            || Ok(()),
                        )?;
                        assert_eq!(
                            reply,
                            format!("username=u{tid}\npassword=p{iter}\n").as_bytes()
                        );
                    }
                    Ok(())
                }));
            }
            for h in handles {
                h.join().map_err(|_| Error::Protocol("worker panicked"))??;
            }
            Ok(())
        })?;

        let exit = request(&socket, None, 300, b"", || Ok(()))?;
        assert!(exit.is_empty());
        server
            .join()
            .map_err(|_| Error::Protocol("daemon panicked"))??;
        Ok(())
    }
}
