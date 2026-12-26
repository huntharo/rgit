//! The integration suite runs synchronous built-ins with piped streams.
//! Commands requiring a terminal, child process, signal or process-specific
//! state belong in a real binary test. Never retry a partially executed write.
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    io::{self, BufRead, Read, Write},
    path::PathBuf,
    rc::Rc,
};

/// Arguments exclude argv[0]. Environment entries overlay the inherited
/// environment in order, with None removing a variable for this invocation.
#[derive(Default)]
pub struct RunRequest {
    pub cwd: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, Option<OsString>)>,
    pub stdin: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RunOutput {
    pub status_code: u8,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

struct Capture {
    cwd: PathBuf,
    args: Vec<OsString>,
    input: Rc<Input>,
    stderr: Vec<u8>,
}

thread_local! {
    static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

/// Run a local built-in using the same parser, command handlers and exit
/// mapping as the binary. External launchers are unavailable in this mode.
pub fn run_in_process(request: RunRequest) -> RunOutput {
    struct Restore(Option<Capture>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CAPTURE.replace(self.0.take());
        }
    }
    // The failpoint harness deliberately pauses or aborts the *process*.
    if std::env::var_os("RGIT_FAILPOINT").is_some()
        || request
            .env
            .iter()
            .any(|(name, value)| name == "RGIT_FAILPOINT" && value.is_some())
    {
        return RunOutput {
            status_code: 128,
            stdout: Vec::new(),
            stderr: b"fatal: failpoints require a subprocess\n".to_vec(),
        };
    }
    let capture = Capture {
        cwd: request.cwd.clone(),
        args: request.args.clone(),
        input: Rc::new(Input {
            bytes: request.stdin,
            position: Cell::new(0),
        }),
        stderr: Vec::new(),
    };
    let _restore = Restore(CAPTURE.replace(Some(capture)));
    let mut stdout = Vec::new();
    let status_code = rgit_core::environment::with_overrides(request.env, || {
        // Clap uses argv[0] verbatim in help and usage messages.
        let program = if cfg!(windows) { "rgit.exe" } else { "rgit" };
        let args = std::iter::once(OsString::from(program)).chain(request.args);
        crate::execute(&request.cwd, args, &mut stdout)
    });
    let Some(capture) = CAPTURE.take() else {
        unreachable!("invocation installed")
    };
    RunOutput {
        status_code,
        stdout,
        stderr: capture.stderr,
    }
}

pub(crate) fn captured() -> bool {
    CAPTURE.with_borrow(Option::is_some)
}

pub(crate) fn current_dir() -> io::Result<PathBuf> {
    CAPTURE.with_borrow(|context| {
        if let Some(capture) = context {
            Ok(capture.cwd.clone())
        } else {
            std::env::current_dir()
        }
    })
}

pub(crate) fn require_process() -> io::Result<()> {
    if captured() {
        return Err(io::Error::other("command requires a subprocess"));
    }
    Ok(())
}

pub(crate) fn args() -> Vec<OsString> {
    CAPTURE.with_borrow(|context| {
        context
            .as_ref()
            .map_or_else(|| std::env::args_os().skip(1).collect(), |c| c.args.clone())
    })
}

// Distinct handles (e.g. pathspec input followed by a prompt) share a
// position without holding a borrow across a command or its callbacks.
struct Input {
    bytes: Vec<u8>,
    position: Cell<usize>,
}

struct Reader(Rc<Input>);

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.fill_buf()?.read(buf)?;
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for Reader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        Ok(&self.0.bytes[self.0.position.get()..])
    }

    fn consume(&mut self, count: usize) {
        self.0.position.set(self.0.position.get() + count);
    }
}

pub(crate) fn stdin() -> Box<dyn BufRead> {
    CAPTURE.with_borrow(|context| match context {
        Some(c) => Box::new(Reader(c.input.clone())) as Box<dyn BufRead>,
        None => Box::new(io::stdin().lock()),
    })
}

/// The size of a regular file given as standard input, or zero.
pub(crate) fn stdin_size() -> u64 {
    #[cfg(unix)]
    if CAPTURE.with_borrow(Option::is_none) {
        use std::os::fd::AsFd;
        return io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .and_then(|fd| std::fs::File::from(fd).metadata())
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map_or(0, |meta| meta.len());
    }
    0
}

pub(crate) struct Stderr;

impl Write for Stderr {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        CAPTURE.with_borrow_mut(|context| match context {
            Some(c) => c.stderr.write(bytes),
            None => io::stderr().write(bytes),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        if captured() {
            Ok(())
        } else {
            io::stderr().flush()
        }
    }
}

pub(crate) fn print_error(error: &clap::Error, out: &mut impl Write) -> io::Result<()> {
    if !captured() {
        return error.print();
    }
    if error.use_stderr() {
        write!(Stderr, "{error}")
    } else {
        write!(out, "{error}")
    }
}
