//! The only runtime subprocess boundary. Each session starts one SSH client.

use std::{
    env,
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::Duration,
};

use rgit_core::transport::{
    Cancellation, SshRunner, SshService, SshSession, SshSettings, SshTarget, SshVariant,
};

pub(super) struct ExternalSsh;

impl SshRunner for ExternalSsh {
    fn open(
        &self,
        target: &SshTarget,
        service: SshService,
        settings: &SshSettings,
        cancellation: &Cancellation,
    ) -> io::Result<Box<dyn SshSession>> {
        open_session(target, service, None, settings, cancellation)
    }

    fn open_archive(
        &self,
        target: &SshTarget,
        executable: Option<&[u8]>,
        settings: &SshSettings,
        cancellation: &Cancellation,
    ) -> io::Result<Box<dyn SshSession>> {
        open_session(
            target,
            SshService::Archive,
            executable,
            settings,
            cancellation,
        )
    }
}

fn open_session(
    target: &SshTarget,
    service: SshService,
    remote_executable: Option<&[u8]>,
    settings: &SshSettings,
    cancellation: &Cancellation,
) -> io::Result<Box<dyn SshSession>> {
    let remote_command = target
        .command_with_executable(service, remote_executable)
        .map_err(io::Error::other)?;
    let (program, options) = executable(settings)?;
    let program = find_program(&program)?;
    let variant = match rgit_core::environment::var_os("GIT_SSH_VARIANT") {
        Some(value) => SshVariant::parse(bytes(&value)?),
        None => settings.variant(),
    }
    .ok_or_else(|| invalid("unknown SSH variant"))?;
    let variant = if variant == SshVariant::Auto {
        let mut name = program.file_name().unwrap_or_default().as_encoded_bytes();
        if name
            .last_chunk::<4>()
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".exe"))
        {
            name = &name[..name.len() - 4];
        }
        SshVariant::detect(name)
    } else {
        variant
    };
    let protocol = target.protocol_parameter(service);
    crate::runner::require_process()?;
    let mut command = Command::new(ssh_program(&program)?);
    command
        .args(options)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .env_remove("GIT_PROTOCOL");
    if let Some(version) = protocol {
        command.env("GIT_PROTOCOL", version);
    }
    match variant {
        SshVariant::Ssh | SshVariant::Riser => {
            if protocol.is_some() {
                command.args(["-o", "SendEnv=GIT_PROTOCOL"]);
            }
            if let Some(port) = target.port() {
                command.args(["-p", &port.to_string()]);
            }
            command.args(["-T", "--"]);
        }
        SshVariant::Plink | SshVariant::Putty | SshVariant::TortoisePlink => {
            if variant == SshVariant::TortoisePlink {
                command.arg("-batch");
            }
            if let Some(port) = target.port() {
                command.args(["-P", &port.to_string()]);
            }
        }
        SshVariant::Simple | SshVariant::Auto => {
            if target.port().is_some() {
                return Err(invalid(
                    "simple SSH variant does not support specifying a port",
                ));
            }
        }
    }
    command
        .arg(target.destination())
        .arg(native(remote_command)?);
    let session = ProcessSession::start(command, cancellation.clone())?;
    Ok(Box::new(session))
}

fn executable(settings: &SshSettings) -> io::Result<(OsString, Vec<OsString>)> {
    if let Some(program) = rgit_core::environment::var_os("RGIT_SSH") {
        return Ok((program, Vec::new()));
    }
    if let Some(command) = rgit_core::environment::var_os("GIT_SSH_COMMAND") {
        return words(bytes(&command)?);
    }
    if let Some(command) = &settings.command {
        return words(command);
    }
    Ok((
        rgit_core::environment::var_os("GIT_SSH").unwrap_or_else(|| OsString::from("ssh")),
        Vec::new(),
    ))
}

/// Parse literal words with POSIX quotes and escapes. Shell operators and
/// expansions outside single quotes (unless escaped) are rejected.
pub(crate) fn words(input: &[u8]) -> io::Result<(OsString, Vec<OsString>)> {
    let mut args = Vec::new();
    let mut word = Vec::new();
    let mut quote = None;
    let mut started = false;
    let mut bytes = input.iter().copied();
    while let Some(byte) = bytes.next() {
        match (quote, byte) {
            (_, b) if b == 127 || b.is_ascii_control() && !(quote.is_none() && b == b'\t') => {
                return Err(invalid("invalid external command byte"));
            }
            (Some(q), b) if q == b => quote = None,
            (Some(b'\''), b) => word.push(b),
            (None | Some(b'"'), b'\\') => {
                let next = bytes
                    .next()
                    .filter(|b| !b.is_ascii_control() && *b != 127)
                    .ok_or_else(|| invalid("incomplete external command escape"))?;
                if quote.is_some() && !matches!(next, b'\\' | b'"' | b'`' | b'$') {
                    word.push(b'\\');
                }
                word.push(next);
            }
            (None, b'\'' | b'"') => quote = Some(byte),
            (None, b' ' | b'\t') => {
                if started {
                    args.push(native(std::mem::take(&mut word))?);
                }
                started = false;
                continue;
            }
            (_, b'$' | b'`')
            | (
                None,
                b'|' | b'&' | b';' | b'<' | b'>' | b'(' | b')' | b'*' | b'?' | b'[' | b'#' | b'~',
            ) => {
                return Err(invalid("shell syntax is unsupported in a literal command"));
            }
            (_, b) => word.push(b),
        }
        started = true;
    }
    if quote.is_some() {
        return Err(invalid("unterminated external command quote"));
    }
    if started {
        args.push(native(word)?);
    }
    let mut args = args.into_iter();
    let program = args
        .next()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| invalid("empty external command"))?;
    Ok((program, args.collect()))
}

fn find_program(program: &OsStr) -> io::Result<PathBuf> {
    let path = Path::new(program);
    if program.is_empty()
        || program.as_encoded_bytes().starts_with(b"-")
        || program
            .as_encoded_bytes()
            .iter()
            .any(|byte| byte.is_ascii_control() || *byte == 127)
    {
        return Err(invalid("invalid SSH executable name"));
    }
    if path.has_root() || path.components().count() != 1 {
        #[cfg(windows)]
        if path.extension().is_none() {
            return std::path::absolute(path.with_extension("exe"));
        }
        return std::path::absolute(path);
    }
    let search =
        rgit_core::environment::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    for entry in env::split_paths(&search).filter(|entry| entry.is_absolute()) {
        let candidate = entry.join(program);
        #[cfg(windows)]
        let candidate = if candidate.extension().is_none() {
            candidate.with_extension("exe")
        } else {
            candidate
        };
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "SSH executable not found on PATH",
    ))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Check the requested basename and resolved target, including Windows' implicit
/// batch-file execution boundary. SSH wrappers are operator-owned programs.
fn ssh_program(program: &Path) -> io::Result<&OsStr> {
    let resolved = program.canonicalize()?;
    for path in [program, resolved.as_path()] {
        #[cfg(windows)]
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(invalid("SSH executable must be an .exe"));
        }
        let name = path
            .file_stem()
            .unwrap_or_default()
            .as_encoded_bytes()
            .to_ascii_lowercase();
        if name == b"git"
            || name.starts_with(b"git-")
            || matches!(
                name.as_slice(),
                b"sh"
                    | b"bash"
                    | b"dash"
                    | b"zsh"
                    | b"ksh"
                    | b"fish"
                    | b"cmd"
                    | b"powershell"
                    | b"pwsh"
                    | b"env"
                    | b"busybox"
            )
        {
            return Err(invalid(
                "SSH executable names a shell, launcher, or Git program",
            ));
        }
    }
    Ok(program.as_os_str())
}

fn bytes(value: &OsStr) -> io::Result<&[u8]> {
    #[cfg(unix)]
    {
        Ok(value.as_encoded_bytes())
    }
    #[cfg(not(unix))]
    {
        value
            .to_str()
            .map(str::as_bytes)
            .ok_or_else(|| invalid("SSH setting is not UTF-8"))
    }
}

fn native(value: Vec<u8>) -> io::Result<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(OsString::from_vec(value))
    }
    #[cfg(not(unix))]
    String::from_utf8(value)
        .map(Into::into)
        .map_err(|_| invalid("SSH argument is not UTF-8"))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn retry_interrupted<T>(
    cancel: Option<&Cancellation>,
    mut action: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    loop {
        if cancel.is_some_and(Cancellation::is_cancelled) {
            return Err(io::Error::other("SSH transport cancelled"));
        }
        match action() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

fn abort_child(child: &mut Child) -> io::Result<ExitStatus> {
    // Cancellation must never interrupt cleanup or leave the child unreaped.
    let _ = retry_interrupted(None, || child.kill());
    retry_interrupted(None, || child.wait())
}

struct ProcessSession<I = ChildStdin, O = ChildStdout> {
    input: Option<I>,
    output: Option<O>,
    cancel: Cancellation,
    abort: Sender<()>,
    waiter: Option<JoinHandle<io::Result<ExitStatus>>>,
}

impl ProcessSession {
    fn start(mut command: Command, cancellation: Cancellation) -> io::Result<Self> {
        let (start, child) = mpsc::sync_channel::<Child>(0);
        let (abort, stop) = mpsc::channel();
        let cancel = cancellation.clone();
        let waiter = thread::Builder::new()
            .name("rgit-ssh".into())
            .spawn(move || {
                let mut child = child.recv().map_err(io::Error::other)?;
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => return Ok(status),
                        Ok(None) => {}
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(error),
                    }
                    if cancellation.is_cancelled()
                        || stop.recv_timeout(Duration::from_millis(25))
                            != Err(RecvTimeoutError::Timeout)
                    {
                        return abort_child(&mut child);
                    }
                }
            })?;
        // No SSH process exists before the reaper is ready to take ownership.
        let mut child = command.spawn()?;
        let input = child.stdin.take();
        let output = child.stdout.take();
        if let Err(error) = start.send(child) {
            let mut child = error.0;
            let _ = abort_child(&mut child);
            return Err(io::Error::other("SSH child reaper stopped"));
        }
        Ok(Self {
            input,
            output,
            cancel,
            abort,
            waiter: Some(waiter),
        })
    }
}

impl<I, O> ProcessSession<I, O> {
    fn wait(&mut self) -> io::Result<ExitStatus> {
        self.waiter
            .take()
            .ok_or_else(|| io::Error::other("SSH session already closed"))?
            .join()
            .map_err(|_| io::Error::other("SSH child reaper panicked"))?
    }
}

impl<I, O: Read> Read for ProcessSession<I, O> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let output = self
            .output
            .as_mut()
            .ok_or_else(|| io::Error::other("SSH stdout closed"))?;
        retry_interrupted(Some(&self.cancel), || output.read(buf))
    }
}

impl<I: Write, O> Write for ProcessSession<I, O> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::other("SSH stdin closed"))?;
        retry_interrupted(Some(&self.cancel), || input.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::other("SSH stdin closed"))?;
        retry_interrupted(Some(&self.cancel), || input.flush())
    }
}

impl SshSession for ProcessSession {
    fn finish(mut self: Box<Self>) -> io::Result<()> {
        drop(self.input.take());
        drop(self.output.take());
        let status = self.wait()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("SSH client exited with {status}")))
        }
    }
}

impl<I, O> Drop for ProcessSession<I, O> {
    fn drop(&mut self) {
        if self.waiter.is_some() {
            let _ = self.abort.send(());
            let _ = self.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Pipe {
        attempts: usize,
        cancel: Option<Cancellation>,
    }

    impl Pipe {
        fn attempt(&mut self) -> io::Result<()> {
            self.attempts += 1;
            if self.attempts == 2
                && let Some(cancel) = &self.cancel
            {
                cancel.cancel();
            }
            if self.attempts.is_multiple_of(3) {
                Ok(())
            } else {
                Err(io::ErrorKind::Interrupted.into())
            }
        }
    }

    impl Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.attempt()?;
            b"x".as_slice().read(buf)
        }
    }

    impl Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.attempt()?;
            assert_eq!(buf, b"ab");
            Ok(1)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.attempt()
        }
    }

    fn pipe_session() -> ProcessSession<Pipe, Pipe> {
        ProcessSession {
            input: Some(Pipe::default()),
            output: Some(Pipe::default()),
            cancel: Cancellation::default(),
            abort: mpsc::channel().0,
            waiter: None,
        }
    }

    #[test]
    fn pipes_retry_interrupted_io() {
        let mut session = pipe_session();
        let mut buf = [0];
        let read = session.read(&mut buf);
        let write = session.write(b"ab");
        let flush = session.flush();
        assert!(
            matches!(read, Ok(1)) && matches!(write, Ok(1)) && flush.is_ok(),
            "read {read:?}, write {write:?}, flush {flush:?}"
        );
        assert_eq!(&buf, b"x");
    }

    #[test]
    fn cancellation_stops_pipe_retries_but_allows_reaping() {
        let mut session = pipe_session();
        let input = session.input.get_or_insert_default();
        input.cancel = Some(session.cancel.clone());
        let result = session.flush();
        assert!(result.is_err_and(|e| e.kind() == io::ErrorKind::Other));
        assert_eq!(session.input.as_ref().map(|p| p.attempts), Some(2));

        let mut wait = Pipe::default();
        assert!(retry_interrupted(None, || wait.attempt()).is_ok());
        assert_eq!(wait.attempts, 3);
    }

    #[test]
    fn literal_commands_reject_control_bytes_and_del() {
        for byte in (0..=31).chain(std::iter::once(127)) {
            let quoted = [b"ssh '".as_slice(), &[byte], b"'"].concat();
            assert!(words(&quoted).is_err(), "quoted byte {byte}");

            let escaped = [b"ssh \\".as_slice(), &[byte]].concat();
            assert!(words(&escaped).is_err(), "escaped byte {byte}");
        }
        assert!(words(b"ssh\t-F\tconfig").is_ok());
    }

    #[test]
    fn executable_names_reject_leading_hyphens_and_control_bytes() -> io::Result<()> {
        assert!(find_program(OsStr::new("-ssh")).is_err());
        let temp = tempfile::tempdir()?;
        for byte in (0..=31).chain(std::iter::once(127)) {
            let name = native([b"ssh".as_slice(), &[byte]].concat())?;
            let absolute = temp.path().join(name);
            assert!(
                find_program(absolute.as_os_str()).is_err(),
                "executable byte {byte}"
            );
        }
        Ok(())
    }
}
