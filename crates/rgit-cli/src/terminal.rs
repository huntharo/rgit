use std::{
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::Path,
};

use clap::{Args, ValueEnum};
use rgit_core::Repository;

use crate::{Result, external_git};

#[derive(Args, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct ColorArgs {
    #[arg(long, num_args = 0..=1, default_missing_value = "always", require_equals = true, overrides_with = "no_color")]
    color: Option<Color>,
    #[arg(long, overrides_with = "color")]
    no_color: bool,
}

#[derive(Clone, Copy, ValueEnum, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub(crate) enum Color {
    Never,
    Auto,
    Always,
}

impl ColorArgs {
    pub(crate) fn fast_parse_flag(&mut self, s: &str) -> bool {
        match s {
            "--no-color" => {
                self.no_color = true;
                self.color = None;
                true
            }
            "--color" | "--color=always" => {
                self.color = Some(Color::Always);
                self.no_color = false;
                true
            }
            "--color=auto" => {
                self.color = Some(Color::Auto);
                self.no_color = false;
                true
            }
            "--color=never" => {
                self.color = Some(Color::Never);
                self.no_color = false;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn mode(
        &self,
        command: &[u8],
        directory: &Path,
        repo: Option<&Repository>,
        overrides: &[OsString],
    ) -> Result<Color> {
        if self.no_color || self.color.is_some() {
            return self.mode_from_settings(command, &[]);
        }
        let settings = external_git::settings(directory, repo, overrides)?;
        self.mode_from_settings(command, &settings)
    }

    pub(crate) fn mode_from_settings(
        &self,
        command: &[u8],
        settings: &[rgit_core::store::config_stack::Setting],
    ) -> Result<Color> {
        if self.no_color {
            return Ok(Color::Never);
        }
        if let Some(color) = self.color {
            return Ok(color);
        }
        let configured = external_git::setting(settings, b"color", None, command)
            .or_else(|| external_git::setting(settings, b"color", None, b"ui"));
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
    !crate::runner::captured()
        && io::stdout().is_terminal()
        && rgit_core::environment::var_os("TERM").is_none_or(|term| term != "dumb")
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
    patch_moved(out, bytes, rgit_core::diff_options::moved::ColorMoved::No)
}

/// Paint a patch, coloring moved lines with Git's default moved-line colors.
pub(crate) fn patch_moved(
    out: &mut impl Write,
    bytes: &[u8],
    mode: rgit_core::diff_options::moved::ColorMoved,
) -> io::Result<()> {
    let moved = rgit_core::diff_options::moved::classify(bytes, mode);
    for (line, moved) in bytes.split_inclusive(|&byte| byte == b'\n').zip(moved) {
        let style: &[u8] = if let Some(moved) = moved {
            moved_color(moved)
        } else if line.starts_with(b"diff ")
            || line.starts_with(b"index ")
            || line.starts_with(b"--- ")
            || line.starts_with(b"+++ ")
            || line.starts_with(b"old mode ")
            || line.starts_with(b"new mode ")
            || line.starts_with(b"new file mode ")
            || line.starts_with(b"deleted file mode ")
            || line.starts_with(b"similarity index ")
            || line.starts_with(b"dissimilarity index ")
            || line.starts_with(b"rename from ")
            || line.starts_with(b"rename to ")
            || line.starts_with(b"copy from ")
            || line.starts_with(b"copy to ")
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

pub(crate) fn moved_color(moved: rgit_core::diff_options::moved::MovedLine) -> &'static [u8] {
    match (moved.added, moved.alternative, moved.dimmed) {
        (_, false, true) => b"\x1b[2m",
        (_, true, true) => b"\x1b[2;3m",
        (false, false, false) => b"\x1b[1;35m",
        (false, true, false) => b"\x1b[1;34m",
        (true, false, false) => b"\x1b[1;36m",
        (true, true, false) => b"\x1b[1;33m",
    }
}
