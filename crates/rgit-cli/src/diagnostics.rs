//! User-requested local diagnostics. No editor is launched. Only the
//! explicit full archive includes repository config and hook files.
use crate::{Result, external_git};
use clap::Args;
use rgit_core::store::config_stack::{Scope, Setting};
use rgit_core::{date_format::Date, log_show::Person};
use std::{
    env,
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Args)]
pub struct Output {
    #[arg(short = 'o', long, default_value = ".")]
    output_directory: PathBuf,
    #[arg(short = 's', long, conflicts_with = "no_suffix")]
    suffix: Option<String>,
    #[arg(long)]
    no_suffix: bool,
}
#[derive(Args)]
pub struct Bugreport {
    #[command(flatten)]
    output: Output,
    #[arg(long,num_args=0..=1,require_equals=true,default_missing_value="stats",value_parser=["stats","all"])]
    diagnose: Option<String>,
}
#[derive(Args)]
pub struct Diagnose {
    #[command(flatten)]
    output: Output,
    #[arg(long,default_value="stats",value_parser=["stats","all"])]
    mode: String,
}

impl Diagnose {
    pub(crate) fn for_scalar(output_directory: PathBuf) -> Self {
        Self {
            output: Output {
                output_directory,
                suffix: None,
                no_suffix: false,
            },
            mode: "stats".to_owned(),
        }
    }
}

pub fn run(
    directory: &Path,
    report: Option<&Bugreport>,
    diagnose: Option<&Diagnose>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8> {
    let (output, mode) = match (report, diagnose) {
        (Some(args), _) => (&args.output, args.diagnose.as_deref()),
        (_, Some(args)) => (&args.output, Some(args.mode.as_str())),
        _ => return Err("expected diagnostic options".into()),
    };
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    let suffix = if output.no_suffix {
        String::new()
    } else {
        let format = output.suffix.as_deref().unwrap_or("%Y-%m-%d-%H%M");
        let value = Date::Custom(format).render(&Person {
            seconds,
            zone: "+0000",
            raw: b"",
            name: b"",
            email: b"",
        });
        if value.contains(['/', '\\', ':']) || value.chars().any(char::is_control) {
            return Err("invalid diagnostic suffix".into());
        }
        format!("-{value}")
    };
    let root = directory.join(&output.output_directory);
    let repo = external_git::discover(directory)?;
    let system = format!(
        "rgit version {}\ncpu: {}\nOS: {}\n",
        env!("CARGO_PKG_VERSION"),
        env::consts::ARCH,
        env::consts::OS
    );
    let archive = mode.map(|mode| {
        let all = mode == "all";
        if all {
            writeln!(err, "warning: full diagnostics include private repository metadata, configuration and hooks")?;
        }
        rgit_core::archive::diagnostic_archive(all, repo.as_ref(), seconds, &system)
    }).transpose()?;
    if report.is_some() {
        let mut text = format!(
            "What did you do before the bug happened?\n\nWhat did you expect to happen?\n\nWhat happened instead?\n\n[System Info]\n{system}\n[Enabled Hooks]\n"
        );
        if let Some(repo) = &repo {
            for hook in repo.diagnostic_hooks()? {
                text.push_str(&hook);
                text.push('\n');
            }
        } else {
            text.push_str("Not in a repository\n");
        }
        let name = format!("git-bugreport{suffix}.txt");
        rgit_core::write::publish_report(&root, &name, text.as_bytes())?;
        writeln!(
            err,
            "Created new report at '{}'.",
            root.join(name).display()
        )?;
    }
    if let Some(data) = archive {
        let name = format!("git-diagnostics{suffix}.zip");
        rgit_core::write::publish_report(&root, &name, &data)?;
        writeln!(out, "Collecting diagnostic info\n\n{system}")?;
        writeln!(
            err,
            "Diagnostics complete.\nAll of the gathered info is captured in '{}'",
            root.join(name).display()
        )?;
    }
    Ok(0)
}

// Only emit known built-in command names. Raw argv and config values can
// contain private data even for a command that fails to parse.
pub(super) struct Trace {
    normal: Option<Box<dyn Write>>,
    event: Option<Box<dyn Write>>,
    perf: Option<Box<dyn Write>>,
    start: Instant,
}

fn trace_target(key: &str, option: &[u8], settings: &[Setting]) -> (Option<Box<dyn Write>>, bool) {
    let value = rgit_core::environment::var_os(key).or_else(|| {
        // Never let repository settings or command overrides select a trace target.
        let raw = settings
            .iter()
            .rev()
            .find(|s| {
                s.protected()
                    && matches!(s.scope, Scope::System | Scope::Global)
                    && s.entry.section.as_ref() == b"trace2"
                    && s.entry.subsection.is_none()
                    && s.entry.name == option
            })?
            .entry
            .value
            .as_deref()?;
        Some(crate::native_path(raw).ok()?.into_os_string())
    });
    let Some(value) = value else {
        return (None, false);
    };
    if matches!(
        value.to_ascii_lowercase().as_encoded_bytes(),
        b"1" | b"2" | b"true"
    ) {
        return (Some(Box::new(crate::runner::Stderr)), false);
    }
    let path = Path::new(&value);
    if !path.is_absolute() {
        return (None, false);
    }
    let max_files = rgit_core::environment::var("GIT_TRACE2_MAX_FILES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    match rgit_core::write::open_trace(path, max_files) {
        Ok(Some((file, full))) => (Some(Box::new(file)), full),
        Ok(None) => (None, false),
        Err(error) => {
            diagnostic!("warning: cannot open {key}: {error}");
            (None, false)
        }
    }
}

// Read only process names and parent IDs. Never expose the command line
// or environment. A short bound also handles PID reuse during traversal.
fn ancestry() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let mut names = Vec::new();
        let mut pid = std::process::id();
        for depth in 0..=16 {
            let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
                break;
            };
            if depth > 0 {
                let Some(name) = status
                    .lines()
                    .next()
                    .and_then(|line| line.strip_prefix("Name:"))
                else {
                    break;
                };
                let name = name.trim();
                if name.is_empty()
                    || name.contains(['"', '\\'])
                    || name.chars().any(char::is_control)
                {
                    break;
                }
                names.push(name.to_owned());
            }
            let Some(parent) = status
                .lines()
                .find_map(|s| s.strip_prefix("PPid:"))
                .and_then(|s| s.trim().parse::<u32>().ok())
            else {
                break;
            };
            if parent == 0 || parent == pid {
                break;
            }
            pid = parent;
        }
        names
    }
    #[cfg(not(target_os = "linux"))]
    Vec::new()
}

impl Trace {
    pub(super) fn start(argv: &[OsString], settings: &[Setting]) -> Self {
        use clap::CommandFactory;
        let (normal, normal_full) = trace_target("GIT_TRACE2", b"normaltarget", settings);
        let (event, event_full) = trace_target("GIT_TRACE2_EVENT", b"eventtarget", settings);
        let (perf, perf_full) = trace_target("GIT_TRACE2_PERF", b"perftarget", settings);
        let mut trace = Self {
            normal,
            event,
            perf,
            start: Instant::now(),
        };
        if trace.normal.is_none() && trace.event.is_none() && trace.perf.is_none() {
            return trace;
        }
        let name = crate::subcommand_index(argv)
            .and_then(|i| argv[i].to_str())
            .filter(|name| crate::Cli::command().find_subcommand(name).is_some())
            .unwrap_or("unknown");
        let parents = ancestry();
        let version = env!("CARGO_PKG_VERSION");
        if let Some(out) = &mut trace.normal {
            let _ = writeln!(out, "version {version}");
            if normal_full {
                let _ = writeln!(out, "too_many_files");
            }
            let _ = writeln!(out, "start rgit {name}");
            let _ = writeln!(out, "cmd_ancestry {}", parents.join(" <- "));
            let _ = writeln!(out, "cmd_name {name} ({name})");
        }
        if let Some(out) = &mut trace.event {
            trace_event(out, "version", &format!(r#""evt":"4","exe":"{version}""#));
            if event_full {
                trace_event(out, "too_many_files", r#""target":"directory""#);
            }
            trace_event(out, "start", &format!(r#""argv":["rgit","{name}"]"#));
            let names = parents
                .iter()
                .map(|name| format!(r#""{name}""#))
                .collect::<Vec<_>>()
                .join(",");
            trace_event(out, "cmd_ancestry", &format!(r#""ancestry":[{names}]"#));
            trace_event(
                out,
                "cmd_name",
                &format!(r#""name":"{name}","hierarchy":"{name}""#),
            );
        }
        if trace.perf.is_some() {
            trace.performance("version", version);
            if perf_full {
                trace.performance("too_many_files", "directory");
            }
            trace.performance("start", &format!("rgit {name}"));
            trace.performance("cmd_ancestry", &format!("ancestry:[{}]", parents.join(" ")));
            trace.performance("cmd_name", &format!("{name} ({name})"));
        }
        trace
    }

    // Trace2 perf fields: depth, thread, event, repository, elapsed,
    // relative time, category, and detail. Omit user-provided arguments.
    fn performance(&mut self, kind: &str, detail: &str) {
        if let Some(out) = &mut self.perf {
            let elapsed = self.start.elapsed().as_secs_f64();
            let _ = writeln!(out, "d0 | main | {kind} | | {elapsed:.6} | | | {detail}");
        }
    }

    pub(super) fn finish(mut self, result: &Result<u8>) {
        let code = result.as_ref().copied().unwrap_or(128);
        for kind in ["exit", "atexit"] {
            if self.perf.is_some() {
                self.performance(kind, &format!("code:{code}"));
            }
            if let Some(out) = &mut self.normal {
                let _ = writeln!(out, "{kind} code:{code}");
            }
            if let Some(out) = &mut self.event {
                trace_event(out, kind, &format!(r#""code":{code}"#));
            }
        }
    }
}

// Emit each complete event in one append. A trace sink failure must never
// change the command result, particularly after a successful publication.
fn trace_event(out: &mut dyn Write, kind: &str, details: &str) {
    let pid = std::process::id();
    let line = format!(
        "{{\"event\":\"{kind}\",\"sid\":\"rgit-P{pid:08x}\",\"thread\":\"main\",{details}}}\n"
    );
    let _ = out.write_all(line.as_bytes());
}
