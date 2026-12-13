//! Line-oriented column output. Keep input bytes separate from display widths.
use crate::{Result, external_git};
use clap::Args;
use std::{
    ffi::OsString,
    io::{self, BufRead, IsTerminal, Write},
    path::Path,
};

#[derive(Args)]
pub(crate) struct Column {
    #[arg(long)]
    command: Option<String>,
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="always", overrides_with="no_mode")]
    mode: Option<String>,
    #[arg(long)]
    no_mode: bool,
    #[arg(long)]
    width: Option<u32>,
    #[arg(long, default_value = "")]
    indent: String,
    #[arg(long, default_value = "\n")]
    nl: String,
    #[arg(long, default_value_t = 1)]
    padding: u16,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Layout {
    #[default]
    Column,
    Row,
    Plain,
}

#[derive(Default)]
struct Style {
    enabled: bool,
    dense: bool,
    layout: Layout,
}

impl Style {
    fn apply(&mut self, value: &str) -> Result<()> {
        let mut enabled = None;
        for token in value.split([',', ' ']).filter(|s| !s.is_empty()) {
            match token {
                "always" => enabled = Some(true),
                "never" => enabled = Some(false),
                "auto" => enabled = Some(!crate::runner::captured() && io::stdout().is_terminal()),
                "column" => self.layout = Layout::Column,
                "row" => self.layout = Layout::Row,
                "plain" => self.layout = Layout::Plain,
                "dense" => self.dense = true,
                "nodense" => self.dense = false,
                _ => return Err(format!("unsupported option '{token}'").into()),
            }
        }
        self.enabled = enabled.unwrap_or(true);
        Ok(())
    }
}

impl Column {
    pub(crate) fn run(
        &self,
        directory: &Path,
        overrides: &[OsString],
        out: &mut impl Write,
        err: &mut impl Write,
    ) -> Result<u8> {
        let repo = external_git::discover(directory)?;
        let settings = external_git::settings(directory, repo.as_ref(), overrides)?;
        let mut style = Style::default();
        for key in std::iter::once("ui").chain(self.command.as_deref()) {
            if let Some(setting) = external_git::setting(
                &settings,
                b"column",
                None,
                key.to_ascii_lowercase().as_bytes(),
            ) {
                let value = setting
                    .entry
                    .value
                    .as_deref()
                    .ok_or("column style requires a value")?;
                style.apply(std::str::from_utf8(value)?)?;
            }
        }
        if let Some(mode) = &self.mode
            && let Err(error) = style.apply(mode)
        {
            writeln!(err, "error: {error}")?;
            return Ok(129);
        }
        let input = crate::runner::stdin().split(b'\n');
        if self.no_mode || !style.enabled || style.layout == Layout::Plain {
            for line in input {
                let line = line?;
                if self.no_mode || !style.enabled {
                    out.write_all(&line)?;
                    writeln!(out)?;
                } else {
                    out.write_all(self.indent.as_bytes())?;
                    out.write_all(&line)?;
                    out.write_all(self.nl.as_bytes())?;
                }
            }
            return Ok(0);
        }
        let lines = input.collect::<io::Result<Vec<_>>>()?;
        if lines.is_empty() {
            return Ok(0);
        }
        let width = self.width.filter(|&n| n != 0).unwrap_or_else(|| {
            rgit_core::environment::var("COLUMNS")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&n| n > 0)
                .unwrap_or(80)
                - 1
        }) as usize;
        let available = width.saturating_sub(display_width(self.indent.as_bytes()));
        let padding = usize::from(self.padding);
        let widths: Vec<_> = lines.iter().map(|s| display_width(s)).collect();
        let widest = widths.iter().copied().max().unwrap_or(0);
        let mut cols = (available / (widest + padding).max(1)).clamp(1, lines.len());
        let mut rows = lines.len().div_ceil(cols);
        let mut sizes = vec![widest; cols];
        if style.dense {
            // Try only distinct row counts. Each candidate uses the widest
            // item in each column instead of the widest item in the input.
            loop {
                let mut candidate = vec![0; cols];
                for (i, &width) in widths.iter().enumerate() {
                    let col = if style.layout == Layout::Row {
                        i % cols
                    } else {
                        i / rows
                    };
                    candidate[col] = candidate[col].max(width);
                }
                let used = candidate.iter().sum::<usize>() + padding * (cols - 1);
                if used >= available && cols > sizes.len() {
                    break;
                }
                sizes = candidate;
                if rows == 1 {
                    break;
                }
                cols = lines.len().div_ceil(rows - 1);
                rows = lines.len().div_ceil(cols);
            }
            cols = sizes.len();
            rows = lines.len().div_ceil(cols);
        }
        for row in 0..rows {
            out.write_all(self.indent.as_bytes())?;
            let mut gap = 0;
            for (col, size) in sizes.iter().enumerate() {
                let i = if style.layout == Layout::Row {
                    row * cols + col
                } else {
                    col * rows + row
                };
                let Some(line) = lines.get(i) else { break };
                write!(out, "{:gap$}", "")?;
                out.write_all(line)?;
                gap = size - widths[i] + padding;
            }
            out.write_all(self.nl.as_bytes())?;
        }
        Ok(0)
    }
}

fn display_width(line: &[u8]) -> usize {
    let Ok(text) = std::str::from_utf8(line) else {
        return line.len();
    };
    let mut width = 0;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        // SGR sequences affect color, not the column occupied by the text.
        if c == '\x1b'
            && let Some(body) = chars.as_str().strip_prefix('[')
            && let Some(rest) = body
                .trim_start_matches(|c: char| c.is_ascii_digit() || c == ';')
                .strip_prefix('m')
        {
            chars = rest.chars();
            continue;
        }
        width += match c as u32 {
            0x0300..=0x036f | 0x200d | 0xfe00..=0xfe0f => 0,
            0x1100..=0x115f
            | 0x2e80..=0xa4cf
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xff01..=0xff60
            | 0xffe0..=0xffe6
            | 0x20000..=0x3fffd => 2,
            _ => 1,
        };
    }
    width
}
