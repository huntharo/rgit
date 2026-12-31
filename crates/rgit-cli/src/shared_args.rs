//! Reusable Clap `#[derive(Args)]` structs for shared Git CLI flags.
//!
//! Every struct uses `#[group(skip)]` so flattening keeps Clap's generated
//! debug `augment_args` frames compact under the 256 KiB parser stack budget.

use clap::{ArgAction, Args};

/// `-q` / `--quiet` (plus `--no-quiet` negation).
#[derive(Args, Clone, Copy, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct QuietArg {
    #[arg(short = 'q', long, overrides_with = "no_quiet")]
    pub quiet: bool,
    #[arg(long, hide = true, overrides_with = "quiet")]
    pub no_quiet: bool,
}

impl QuietArg {
    pub(crate) const fn is_quiet(self) -> bool {
        self.quiet && !self.no_quiet
    }
}

/// `-v` / `--verbose` (plus `--no-verbose` negation).
#[derive(Args, Clone, Copy, Default)]
#[group(skip)]
pub(crate) struct VerboseArg {
    #[arg(short = 'v', long, overrides_with = "no_verbose")]
    pub verbose: bool,
    #[arg(long, hide = true, overrides_with = "verbose")]
    pub no_verbose: bool,
}

impl VerboseArg {
    pub(crate) const fn is_verbose(self) -> bool {
        self.verbose && !self.no_verbose
    }
}

/// Repeatable `-v` / `--verbose` counter (e.g. `status -vv`, `fetch -vv`),
/// with `--no-verbose` resetting the count.
#[derive(Args, Clone, Copy, Default)]
#[group(skip)]
pub(crate) struct VerboseCountArg {
    #[arg(short = 'v', long, action = ArgAction::Count, overrides_with = "no_verbose")]
    pub verbose: u8,
    #[arg(long, hide = true, overrides_with = "verbose")]
    pub no_verbose: bool,
}

impl VerboseCountArg {
    pub(crate) const fn level(self) -> u8 {
        if self.no_verbose { 0 } else { self.verbose }
    }
}

/// `--no-abbrev` overriding an existing `--abbrev` flag on the same command.
#[derive(Args, Clone, Copy, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct NoAbbrevArg {
    #[arg(long, overrides_with = "abbrev")]
    pub no_abbrev: bool,
}

/// Standalone `--abbrev[=<n>]` and `--no-abbrev` pair for commands that did
/// not yet define `--abbrev`.
#[derive(Args, Clone, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct AbbrevArgs {
    #[arg(
        long,
        value_name = "N",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "auto",
        overrides_with = "no_abbrev"
    )]
    pub abbrev: Option<String>,
    #[arg(long, overrides_with = "abbrev")]
    pub no_abbrev: bool,
}

impl AbbrevArgs {
    /// Resolve the requested abbreviation width:
    /// - `Ok(None)`: neither `--abbrev` nor `--no-abbrev` was given
    /// - `Ok(Some(None))`: `--no-abbrev` or `--abbrev=0` / full-width requested
    /// - `Ok(Some(Some(0)))`: `--abbrev` with auto/default width requested
    /// - `Ok(Some(Some(n)))`: explicit width `n` (clamped to >= 4)
    pub(crate) fn requested(&self, full_hex_len: usize) -> crate::Result<Option<Option<usize>>> {
        if self.no_abbrev {
            return Ok(Some(None));
        }
        let Some(raw) = self.abbrev.as_deref() else {
            return Ok(None);
        };
        if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
            return Ok(Some(Some(0)));
        }
        let n = raw
            .parse::<i64>()
            .map_err(|e| format!("invalid --abbrev value '{raw}': {e}"))?;
        if n <= 0 || (n as usize) >= full_hex_len {
            Ok(Some(None))
        } else {
            Ok(Some(Some((n as usize).max(4))))
        }
    }
}

/// `-z` NUL record separator.
#[derive(Args, Clone, Copy, Default)]
#[group(skip)]
pub(crate) struct NulArg {
    #[arg(short = 'z')]
    pub nul: bool,
}

/// `-z` / `--null` NUL record separator.
#[derive(Args, Clone, Copy, Default)]
#[group(skip)]
pub(crate) struct NulLongArg {
    #[arg(short = 'z', long = "null")]
    pub nul: bool,
}

/// `--stat` and `-n` / `--no-stat` overriding each other.
#[derive(Args, Clone, Copy, Default)]
#[group(skip)]
pub(crate) struct StatToggleArgs {
    #[arg(long, overrides_with = "no_stat")]
    pub stat: bool,
    #[arg(short = 'n', long, overrides_with = "stat")]
    pub no_stat: bool,
}

impl StatToggleArgs {
    pub(crate) const fn choice(self) -> Option<bool> {
        if self.no_stat {
            Some(false)
        } else if self.stat {
            Some(true)
        } else {
            None
        }
    }
}

/// `--no-patch` negation for interactive `--patch` commands (`add`, `checkout`,
/// `commit`, `reset`, `restore`).
#[derive(Args, Clone, Copy, Default)]
#[group(skip)]
pub(crate) struct NoPatchToggleArg {
    #[arg(long, overrides_with = "patch")]
    pub no_patch: bool,
}

/// `-s` / `--no-patch` and `-p` / `--patch` for diff-like commands.
#[derive(Args, Clone, Copy, Default)]
#[group(skip)]
pub(crate) struct PatchToggleArgs {
    #[arg(short = 's', long = "no-patch", overrides_with = "patch")]
    pub no_patch: bool,
    #[arg(short = 'p', long = "patch", overrides_with = "no_patch")]
    pub patch: bool,
}

/// `--sparse` / `--no-sparse` toggle.
#[derive(Args, Clone, Copy, Default)]
#[group(skip)]
pub(crate) struct SparseToggleArgs {
    #[arg(long, overrides_with = "no_sparse")]
    pub sparse: bool,
    #[arg(long, overrides_with = "sparse")]
    pub no_sparse: bool,
}

/// `--dry-run` (long-only, for commands where `-n` is already taken).
#[derive(Args, Clone, Copy, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[group(skip)]
pub(crate) struct DryRunLongArg {
    #[arg(long)]
    pub dry_run: bool,
}
