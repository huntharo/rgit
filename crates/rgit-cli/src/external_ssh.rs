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

use rgit_core::{
    store::config::Config,
    transport::{
        Cancellation, Error, SshConfig, SshRunner, SshService, SshSession, SshSettings, SshTarget,
        SshVariant,
    },
};

pub(super) struct ExternalSsh {
    pub(super) overrides: Vec<OsString>,
}

impl SshRunner for ExternalSsh {
    fn configuration(&self) -> Result<SshConfig, Error> {
        let mut config = SshConfig::default();
        let home = env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let files = if let Some(path) = env::var_os("GIT_CONFIG_GLOBAL") {
            vec![PathBuf::from(path)]
        } else {
            let xdg = env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .or_else(|| home.as_ref().map(|home| home.join(".config")));
            xdg.map(|dir| dir.join("git/config"))
                .into_iter()
                .chain(home.as_ref().map(|home| home.join(".gitconfig")))
                .collect()
        };
        for file in files {
            read_global(&mut config, &file, home.as_deref())?;
        }

        if let Some(count) = env::var_os("GIT_CONFIG_COUNT") {
            let count = count
                .to_str()
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|&count| count <= 1024)
                .ok_or_else(|| invalid("invalid GIT_CONFIG_COUNT"))?;
            for index in 0..count {
                let key = env::var_os(format!("GIT_CONFIG_KEY_{index}"))
                    .ok_or_else(|| invalid("missing GIT_CONFIG_KEY entry"))?;
                let value = env::var_os(format!("GIT_CONFIG_VALUE_{index}"))
                    .ok_or_else(|| invalid("missing GIT_CONFIG_VALUE entry"))?;
                set_config(
                    &mut config.overrides,
                    &mut config.safe_directories,
                    key.as_encoded_bytes(),
                    bytes(&value)?,
                    home.as_deref(),
                )?;
            }
        }
        for pair in &self.overrides {
            let pair = bytes(pair)?;
            let (key, value) = pair
                .iter()
                .position(|&byte| byte == b'=')
                .map_or((pair, b"true".as_slice()), |i| (&pair[..i], &pair[i + 1..]));
            set_config(
                &mut config.overrides,
                &mut config.safe_directories,
                key,
                value,
                home.as_deref(),
            )?;
        }
        Ok(config)
    }

    fn open(
        &self,
        target: &SshTarget,
        service: SshService,
        settings: &SshSettings,
        cancellation: &Cancellation,
    ) -> io::Result<Box<dyn SshSession>> {
        let (program, options) = executable(settings)?;
        let program = find_program(&program)?;
        let variant = match env::var_os("GIT_SSH_VARIANT") {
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
        let upload = service == SshService::Upload;
        let mut command = Command::new(ssh_program(&program)?);
        command
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .env_remove("GIT_PROTOCOL");
        if upload {
            command.env("GIT_PROTOCOL", "version=2");
        }
        match variant {
            SshVariant::Ssh | SshVariant::Riser => {
                if upload {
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
            .arg(native(target.command(service).map_err(io::Error::other)?)?);
        let session = ProcessSession::start(command, cancellation.clone())?;
        Ok(Box::new(session))
    }
}

fn read_global(config: &mut SshConfig, path: &Path, home: Option<&Path>) -> Result<(), Error> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    #[cfg(unix)]
    if path == Path::new("/dev/null") {
        return Ok(());
    }
    let meta = match path.metadata() {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !meta.is_file() {
        return Err(invalid("global Git config must be a regular file").into());
    }
    let file = std::fs::File::open(path)?;
    let mut raw = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > LIMIT {
        return Err(invalid("global Git config exceeds size limit").into());
    }
    for entry in Config::parse(raw)?
        .entries()
        .iter()
        .filter(|entry| entry.subsection.is_none())
    {
        match (entry.section.as_ref(), entry.name.as_slice()) {
            (b"core", b"sshcommand") => {
                config.global.command = Some(entry.value.clone().unwrap_or_default())
            }
            (b"ssh", b"variant") => {
                config.global.variant = Some(entry.value.clone().unwrap_or_default())
            }
            (b"safe", b"directory") => add_safe_directory(
                &mut config.safe_directories,
                entry.value.as_deref().unwrap_or_default(),
                home,
            )?,
            _ => {}
        }
    }
    Ok(())
}

fn set_config(
    settings: &mut SshSettings,
    safe: &mut Vec<PathBuf>,
    key: &[u8],
    value: &[u8],
    home: Option<&Path>,
) -> io::Result<()> {
    if key.eq_ignore_ascii_case(b"core.sshcommand") {
        settings.command = Some(value.to_vec());
    } else if key.eq_ignore_ascii_case(b"ssh.variant") {
        settings.variant = Some(value.to_vec());
    } else if key.eq_ignore_ascii_case(b"safe.directory") {
        add_safe_directory(safe, value, home)?;
    }
    Ok(())
}

fn add_safe_directory(
    safe: &mut Vec<PathBuf>,
    value: &[u8],
    home: Option<&Path>,
) -> io::Result<()> {
    if value.is_empty() {
        safe.clear();
    } else if let Some(tail) = value.strip_prefix(b"~/") {
        if let Some(home) = home {
            safe.push(home.join(native(tail.to_vec())?));
        }
    } else {
        safe.push(native(value.to_vec())?.into());
    }
    Ok(())
}

fn executable(settings: &SshSettings) -> io::Result<(OsString, Vec<OsString>)> {
    if let Some(program) = env::var_os("RGIT_SSH") {
        return Ok((program, Vec::new()));
    }
    if let Some(command) = env::var_os("GIT_SSH_COMMAND") {
        return words(bytes(&command)?);
    }
    if let Some(command) = &settings.command {
        return words(command);
    }
    Ok((
        env::var_os("GIT_SSH").unwrap_or_else(|| OsString::from("ssh")),
        Vec::new(),
    ))
}

/// Parse literal words with POSIX quotes and escapes. Shell operators and
/// expansions outside single quotes (unless escaped) are rejected.
fn words(input: &[u8]) -> io::Result<(OsString, Vec<OsString>)> {
    let mut args = Vec::new();
    let mut word = Vec::new();
    let mut quote = None;
    let mut started = false;
    let mut bytes = input.iter().copied();
    while let Some(byte) = bytes.next() {
        match (quote, byte) {
            (_, 0 | b'\r' | b'\n') => return Err(invalid("invalid SSH command byte")),
            (Some(q), b) if q == b => quote = None,
            (Some(b'\''), b) => word.push(b),
            (None | Some(b'"'), b'\\') => {
                let next = bytes
                    .next()
                    .filter(|b| !matches!(b, 0 | b'\r' | b'\n'))
                    .ok_or_else(|| invalid("incomplete SSH command escape"))?;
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
                return Err(invalid("shell syntax is unsupported in an SSH command"));
            }
            (_, b) => word.push(b),
        }
        started = true;
    }
    if quote.is_some() {
        return Err(invalid("unterminated SSH command quote"));
    }
    if started {
        args.push(native(word)?);
    }
    let mut args = args.into_iter();
    let program = args
        .next()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| invalid("empty SSH command"))?;
    Ok((program, args.collect()))
}

fn find_program(program: &OsStr) -> io::Result<PathBuf> {
    let path = Path::new(program);
    if program.is_empty() || program.as_encoded_bytes().starts_with(b"-") {
        return Err(invalid("invalid SSH executable name"));
    }
    if path.has_root() || path.components().count() != 1 {
        #[cfg(windows)]
        if path.extension().is_none() {
            return std::path::absolute(path.with_extension("exe"));
        }
        return std::path::absolute(path);
    }
    let search = env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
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

struct ProcessSession {
    input: Option<ChildStdin>,
    output: Option<ChildStdout>,
    abort: Sender<()>,
    waiter: Option<JoinHandle<io::Result<ExitStatus>>>,
}

impl ProcessSession {
    fn start(mut command: Command, cancellation: Cancellation) -> io::Result<Self> {
        let (start, child) = mpsc::sync_channel::<Child>(0);
        let (abort, stop) = mpsc::channel();
        let waiter = thread::Builder::new()
            .name("rgit-ssh".into())
            .spawn(move || {
                let mut child = child.recv().map_err(io::Error::other)?;
                loop {
                    if let Some(status) = child.try_wait()? {
                        return Ok(status);
                    }
                    if cancellation.is_cancelled()
                        || stop.recv_timeout(Duration::from_millis(25))
                            != Err(RecvTimeoutError::Timeout)
                    {
                        let _ = child.kill();
                        return child.wait();
                    }
                }
            })?;
        // No SSH process exists before the reaper is ready to take ownership.
        let mut child = command.spawn()?;
        let input = child.stdin.take();
        let output = child.stdout.take();
        if let Err(error) = start.send(child) {
            let mut child = error.0;
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("SSH child reaper stopped"));
        }
        Ok(Self {
            input,
            output,
            abort,
            waiter: Some(waiter),
        })
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        self.waiter
            .take()
            .ok_or_else(|| io::Error::other("SSH session already closed"))?
            .join()
            .map_err(|_| io::Error::other("SSH child reaper panicked"))?
    }
}

impl Read for ProcessSession {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.output
            .as_mut()
            .ok_or_else(|| io::Error::other("SSH stdout closed"))?
            .read(buf)
    }
}

impl Write for ProcessSession {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.input
            .as_mut()
            .ok_or_else(|| io::Error::other("SSH stdin closed"))?
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.input
            .as_mut()
            .ok_or_else(|| io::Error::other("SSH stdin closed"))?
            .flush()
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

impl Drop for ProcessSession {
    fn drop(&mut self) {
        if self.waiter.is_some() {
            let _ = self.abort.send(());
            let _ = self.wait();
        }
    }
}
