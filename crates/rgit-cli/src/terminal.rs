use std::{
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::Path,
};

use clap::{Args, ValueEnum};
use rgit_core::Repository;

use crate::{Result, external_git};

#[derive(Args, Default)]
#[group(skip)]
pub(crate) struct ColorArgs {
    #[arg(long, num_args = 0..=1, default_missing_value = "always", require_equals = true, overrides_with = "no_color")]
    color: Option<Color>,
    #[arg(long, overrides_with = "color")]
    no_color: bool,
}

#[derive(Clone, Copy, ValueEnum, PartialEq, Eq)]
pub(crate) enum Color {
    Never,
    Auto,
    Always,
}

impl ColorArgs {
    pub(crate) fn mode(
        &self,
        command: &[u8],
        directory: &Path,
        repo: Option<&Repository>,
        overrides: &[OsString],
    ) -> Result<Color> {
        if self.no_color {
            return Ok(Color::Never);
        }
        if let Some(color) = self.color {
            return Ok(color);
        }
        let settings = external_git::settings(directory, repo, overrides)?;
        let configured = external_git::setting(&settings, b"color", None, command)
            .or_else(|| external_git::setting(&settings, b"color", None, b"ui"));
        Ok(match configured {
            None => Color::Auto,
            Some(setting) => match setting
                .entry
                .value
                .as_deref()
                .map(<[u8]>::to_ascii_lowercase)
                .as_deref()
            {
                Some(b"auto") => Color::Auto,
                Some(b"always") => Color::Always,
                Some(b"never") => Color::Never,
                _ if setting.entry.boolean()? => Color::Auto,
                _ => Color::Never,
            },
        })
    }
}

impl Color {
    pub(crate) fn enabled(self) -> bool {
        match self {
            Self::Never => false,
            Self::Auto => is_terminal(),
            Self::Always => true,
        }
    }
}

pub(crate) fn is_terminal() -> bool {
    io::stdout().is_terminal() && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
}

pub(crate) fn paint(out: &mut impl Write, style: Option<&[u8]>, bytes: &[u8]) -> io::Result<()> {
    if let Some(style) = style {
        out.write_all(style)?;
    }
    out.write_all(bytes)?;
    if style.is_some() {
        out.write_all(b"\x1b[m")?;
    }
    Ok(())
}

pub(crate) fn patch(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        let style: &[u8] = if line.starts_with(b"diff ")
            || line.starts_with(b"index ")
            || line.starts_with(b"--- ")
            || line.starts_with(b"+++ ")
            || line.starts_with(b"old mode ")
            || line.starts_with(b"new mode ")
        {
            b"\x1b[1m"
        } else if line.starts_with(b"@@") {
            b"\x1b[36m"
        } else if line.starts_with(b"+") {
            b"\x1b[32m"
        } else if line.starts_with(b"-") {
            b"\x1b[31m"
        } else {
            out.write_all(line)?;
            continue;
        };
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        paint(out, Some(style), content)?;
        if content.len() != line.len() {
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}
