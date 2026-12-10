//! Filesystem monitor responses are hints; inspection retains anchored scanning.

use std::{
    cell::RefCell,
    collections::BTreeSet,
    ffi::OsString,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use rgit_kernel::pktline::{self, Header};

use crate::{
    Repository,
    fsx::Anchor,
    inspection::validate_path,
    store::config_stack::{Setting, safe_directories},
};

pub const MAX_RESPONSE: usize = 4 * 1024 * 1024;
const MAX_TOKEN: usize = 4096;
const DEADLINE: Duration = Duration::from_millis(350);

pub trait HookRunner {
    fn query(
        &self,
        repo: &Repository,
        path: &[u8],
        version: u8,
        token: &[u8],
    ) -> io::Result<Vec<u8>>;
}

struct Invocation {
    directory: PathBuf,
    overrides: Vec<OsString>,
    hook: Box<dyn HookRunner>,
}

thread_local! {
    static INVOCATION: RefCell<Option<Invocation>> = const { RefCell::new(None) };
}

/// Supply a CLI launcher for repository-local hooks. The core checks trust
/// before invoking it, and embedders can omit this scope to disable hook mode.
pub fn with_hook<T>(
    directory: PathBuf,
    overrides: Vec<OsString>,
    hook: impl HookRunner + 'static,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Invocation>);
    impl Drop for Restore {
        fn drop(&mut self) {
            INVOCATION.replace(self.0.take());
        }
    }
    let _restore = Restore(INVOCATION.replace(Some(Invocation {
        directory,
        overrides,
        hook: Box::new(hook),
    })));
    run()
}

#[derive(Clone)]
pub(crate) struct Token {
    version: u8,
    value: Vec<u8>,
    /// EWAH bitmap: bit n set means index entry n is not monitor-valid.
    dirty_entries: Option<Vec<u8>>,
}

impl Token {
    /// Entry flags no longer correspond to the stored rows.
    pub(crate) fn forget_entry_flags(&mut self) {
        self.dirty_entries = None;
    }

    /// Entries the index records as not monitor-valid, or `None` when the
    /// bitmap is absent or malformed (every entry must then be checked).
    pub(crate) fn dirty_entries(&self, count: usize) -> Option<crate::store::bitmap::ewah::Bits> {
        let mut bytes = self.dirty_entries.as_deref()?;
        let bits = crate::store::bitmap::index_bits(&mut bytes, count).ok()?;
        bytes.is_empty().then_some(bits)
    }
}

pub(crate) fn index_token(mut extensions: &[u8]) -> Option<Token> {
    let mut token = None;
    while !extensions.is_empty() {
        let (head, rest) = extensions.split_at_checked(8)?;
        let len = u32::from_be_bytes(head[4..].try_into().ok()?) as usize;
        let (data, rest) = rest.split_at_checked(len)?;
        extensions = rest;
        if &head[..4] != b"FSMN" {
            continue;
        }
        if token.is_some() {
            return None;
        }
        let (version, data) = data.split_at_checked(4)?;
        let (version, value, bitmap) = match version {
            [0, 0, 0, 1] => {
                let (time, bitmap) = data.split_at_checked(8)?;
                (
                    1,
                    u64::from_be_bytes(time.try_into().ok()?)
                        .to_string()
                        .into_bytes(),
                    bitmap,
                )
            }
            [0, 0, 0, 2] => {
                let stop = data
                    .iter()
                    .take(MAX_TOKEN + 1)
                    .position(|&byte| byte == 0)?;
                if stop == 0 {
                    return None;
                }
                (2, data[..stop].to_vec(), &data[stop + 1..])
            }
            _ => return None,
        };
        let (len, bitmap) = bitmap.split_at_checked(4)?;
        if u32::from_be_bytes(len.try_into().ok()?) as usize != bitmap.len() {
            return None;
        }
        token = Some(Token {
            version,
            value,
            dirty_entries: Some(bitmap.to_vec()),
        });
    }
    token
}

#[derive(Clone, Default)]
pub(crate) struct Dirty {
    paths: BTreeSet<Vec<u8>>,
}

impl Dirty {
    pub(crate) fn paths(&self) -> impl Iterator<Item = &[u8]> {
        self.paths.iter().map(Vec::as_slice)
    }

    pub(crate) fn contains(&self, path: &[u8]) -> bool {
        if self.paths.contains(path) {
            return true;
        }
        path.iter()
            .enumerate()
            .any(|(offset, &byte)| byte == b'/' && self.paths.contains(&path[..offset]))
    }
}

fn response(bytes: &[u8], version: u8) -> Option<Dirty> {
    if bytes.len() > MAX_RESPONSE {
        return None;
    }
    let payload = if version == 2 {
        let position = bytes.iter().take(MAX_TOKEN + 1).position(|&b| b == 0)?;
        if position == 0 {
            return None;
        }
        &bytes[position + 1..]
    } else {
        bytes
    };
    if payload.is_empty() {
        return Some(Dirty::default());
    }
    let payload = payload.strip_suffix(b"\0")?;
    let mut paths = BTreeSet::new();
    for path in payload.split(|&byte| byte == 0) {
        if path == b"/" {
            return None;
        }
        let path = path.strip_suffix(b"/").unwrap_or(path);
        if path.len() > MAX_TOKEN || validate_path(path).is_err() {
            return None;
        }
        paths.insert(path.to_vec());
    }
    Some(Dirty { paths })
}

pub(crate) fn refresh(repo: &Repository, git: &Anchor, token: Option<&Token>) -> Dirty {
    precise(repo, git, token).unwrap_or_default()
}

/// The monitor's changed paths since `token`, or `None` when no monitor is
/// configured, it is unavailable or untrusted, or it requests a full scan.
pub(crate) fn precise(repo: &Repository, git: &Anchor, token: Option<&Token>) -> Option<Dirty> {
    INVOCATION.with_borrow(|invocation| query(repo, git, token, invocation.as_ref()))
}

fn query(
    repo: &Repository,
    git: &Anchor,
    token: Option<&Token>,
    invocation: Option<&Invocation>,
) -> Option<Dirty> {
    let directory = invocation.map_or(repo.work_dir()?, |invocation| {
        invocation.directory.as_path()
    });
    let overrides = invocation.map_or(&[][..], |invocation| invocation.overrides.as_slice());
    let settings = repo.config_stack(directory, None, true, overrides).ok()?;
    let entry = setting(&settings, b"core", b"fsmonitor")?;
    if !repo
        .execution_trusted(&safe_directories(&settings).ok()?)
        .ok()?
    {
        return None;
    }
    match entry.entry.boolean() {
        Ok(false) => None,
        Ok(true) => {
            let token = token
                .filter(|token| token.version == 2 && token.value.starts_with(b"builtin:"))
                .map_or(b"0".as_slice(), |token| &token.value);
            response(&daemon(repo.git_dir(), git, token).ok()?, 2)
        }
        Err(_) => {
            let runner = &invocation?.hook;
            let path = entry.entry.value.as_deref()?;
            let version = setting(&settings, b"core", b"fsmonitorhookversion")
                .and_then(|setting| setting.entry.value.as_deref());
            let from_v2 = || {
                let token = token
                    .filter(|token| token.version == 2)
                    .map_or(b"0".as_slice(), |token| &token.value);
                runner.query(repo, path, 2, token)
            };
            if version != Some(b"1") {
                match from_v2() {
                    Ok(bytes) => return response(&bytes, 2),
                    Err(_) if version == Some(b"2") => return None,
                    Err(_) => {}
                }
            }
            let token = token
                .filter(|token| token.version == 1)
                .map_or(b"0".as_slice(), |token| &token.value);
            response(&runner.query(repo, path, 1, token).ok()?, 1)
        }
    }
}

fn setting<'a>(settings: &'a [Setting], section: &[u8], name: &[u8]) -> Option<&'a Setting> {
    settings.iter().rev().find(|setting| {
        let entry = &setting.entry;
        entry.section.as_ref() == section && entry.subsection.is_none() && entry.name == name
    })
}

fn request(token: &[u8]) -> io::Result<Vec<u8>> {
    if token.is_empty() || token.len() > MAX_TOKEN || token.contains(&0) {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    pktline::append(&mut bytes, token).map_err(|_| invalid())?;
    bytes.extend_from_slice(b"0000");
    Ok(bytes)
}

fn read_packets(mut stream: impl Read) -> io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    for _ in 0..=MAX_RESPONSE / 4 {
        let mut prefix = [0; 4];
        stream.read_exact(&mut prefix)?;
        match pktline::header(prefix).map_err(|_| invalid())? {
            Header::Flush => return Ok(buffer),
            Header::Data(size) if size > 0 && size <= MAX_RESPONSE - buffer.len() => {
                let start = buffer.len();
                buffer.resize(start + size, 0);
                stream.read_exact(&mut buffer[start..])?;
            }
            _ => return Err(invalid()),
        }
    }
    Err(invalid())
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid fsmonitor IPC message")
}

#[cfg(unix)]
fn daemon(git_dir: &Path, git: &Anchor, token: &[u8]) -> io::Result<Vec<u8>> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, connect, socket};
    use std::{
        os::unix::{ffi::OsStrExt, net::UnixStream},
        time::Instant,
    };

    struct Timed(UnixStream, Instant);

    impl Read for Timed {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let left = self
                .1
                .checked_duration_since(Instant::now())
                .filter(|duration| !duration.is_zero())
                .ok_or(io::ErrorKind::TimedOut)?;
            match self.0.set_read_timeout(Some(left)) {
                Ok(()) => {}
                // macOS rejects socket options once the peer has shut down,
                // which the daemon does right after writing its reply. A
                // shut-down peer cannot block a read: it returns buffered
                // bytes or end of file, so the deadline still holds.
                Err(error)
                    if error.raw_os_error() == Some(rustix::io::Errno::INVAL.raw_os_error()) => {}
                Err(error) => return Err(error),
            }
            self.0.read(buf)
        }
    }

    let flat = b"fsmonitor--daemon.ipc".as_slice();
    let nested = b"fsmonitor--daemon/ipc".as_slice();
    let path = if git
        .lstat(flat)
        .ok()
        .flatten()
        .is_some_and(|meta| meta.kind == crate::fsx::Kind::Other)
    {
        flat
    } else if git
        .lstat(nested)
        .ok()
        .flatten()
        .is_some_and(|meta| meta.kind == crate::fsx::Kind::Other)
    {
        nested
    } else {
        return Err(io::ErrorKind::NotFound.into());
    };
    let opened = Anchor::open(git_dir, crate::fsx::Root::GitDir).map_err(io::Error::other)?;
    if opened.id().map_err(io::Error::other)? != git.id().map_err(io::Error::other)? {
        return Err(invalid());
    }
    let socket_path = git_dir.join(std::ffi::OsStr::from_bytes(path));
    let address = SocketAddrUnix::new(&socket_path)?;
    let socket = socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    rustix::io::fcntl_setfd(&socket, rustix::io::FdFlags::CLOEXEC)?;
    rustix::fs::fcntl_setfl(&socket, rustix::fs::OFlags::NONBLOCK)?;
    connect(&socket, &address)?;
    let mut stream = UnixStream::from(socket);
    let opened = Anchor::open(git_dir, crate::fsx::Root::GitDir).map_err(io::Error::other)?;
    if opened.id().map_err(io::Error::other)? != git.id().map_err(io::Error::other)? {
        return Err(invalid());
    }
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(DEADLINE))?;
    let end = Instant::now() + DEADLINE;
    stream.write_all(&request(token)?)?;
    read_packets(Timed(stream, end))
}

#[cfg(windows)]
fn daemon(git_dir: &Path, git: &Anchor, token: &[u8]) -> io::Result<Vec<u8>> {
    let opened = Anchor::open(git_dir, crate::fsx::Root::GitDir).map_err(io::Error::other)?;
    if opened.id().map_err(io::Error::other)? != git.id().map_err(io::Error::other)? {
        return Err(invalid());
    }
    let mut stream = rgit_fs_win::MonitorPipe::open(git_dir, DEADLINE)?;
    stream.write_all(&request(token)?)?;
    read_packets(stream)
}

#[cfg(not(any(unix, windows)))]
fn daemon(_: &Path, _: &Anchor, _: &[u8]) -> io::Result<Vec<u8>> {
    Err(io::ErrorKind::Unsupported.into())
}
