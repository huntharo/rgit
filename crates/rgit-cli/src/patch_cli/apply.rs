use super::*;
use rgit_core::diff_options::{WhitespaceError, WhitespaceRules};

pub(super) struct Filters(Vec<(bool, OsString)>);

impl clap::Args for Filters {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        cmd.args(["include", "exclude"].map(|name| {
            clap::Arg::new(name)
                .long(name)
                .value_name("PATTERN")
                .value_parser(clap::value_parser!(OsString))
                .allow_hyphen_values(true)
                .action(clap::ArgAction::Append)
        }))
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        Self::augment_args(cmd)
    }
}

impl clap::FromArgMatches for Filters {
    fn from_arg_matches(args: &clap::ArgMatches) -> std::result::Result<Self, clap::Error> {
        // Clap groups repeated options by name. Recover their interleaving
        // before consuming the matches because the first matching rule wins.
        let mut rules = Vec::new();
        for (name, include) in [("include", true), ("exclude", false)] {
            if let (Some(indices), Some(values)) = (args.indices_of(name), args.get_raw(name)) {
                rules.extend(indices.zip(values.map(|value| (include, value.to_owned()))));
            }
        }
        rules.sort_unstable_by_key(|&(index, _)| index);
        Ok(Self(rules.into_iter().map(|(_, rule)| rule).collect()))
    }

    fn update_from_arg_matches(
        &mut self,
        args: &clap::ArgMatches,
    ) -> std::result::Result<(), clap::Error> {
        *self = Self::from_arg_matches(args)?;
        Ok(())
    }
}

pub(super) fn run_apply(
    directory: &Path,
    args: &Apply,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    if args.reject && args.target.three_way {
        return Err("options '--reject' and '--3way' cannot be used together".into());
    }
    let report = args.stat || args.numstat || args.summary;
    let write =
        args.input.apply || (!args.check && !report && args.input.build_fake_ancestor.is_none());
    let repo = if write || args.check || args.input.build_fake_ancestor.is_some() {
        Some(Repository::discover_scripting(directory)?)
    } else {
        crate::external_git::discover(directory)?
    };
    let settings = crate::external_git::settings(directory, repo.as_ref(), overrides)?;
    let config = |section: &[u8], key: &[u8]| {
        crate::external_git::setting(&settings, section, None, key)
            .and_then(|setting| setting.entry.value.as_deref())
    };
    let ignore_space = if args.matching.no_ignore_whitespace {
        false
    } else if args.matching.ignore_whitespace {
        true
    } else {
        match config(b"apply", b"ignorewhitespace")
            .map(<[u8]>::to_ascii_lowercase)
            .as_deref()
        {
            Some(b"change") => true,
            None | Some(b"no" | b"false" | b"never" | b"none") => false,
            _ => return Err("invalid apply.ignoreWhitespace".into()),
        }
    };
    let mode = args
        .matching
        .whitespace
        .as_deref()
        .map(str::as_bytes)
        .or_else(|| config(b"apply", b"whitespace"))
        .unwrap_or(if write { b"warn" } else { b"nowarn" });
    let fix = matches!(mode, b"strip" | b"fix");
    let error = matches!(mode, b"error" | b"error-all");
    if !fix && !error && !matches!(mode, b"warn" | b"nowarn") {
        return Err("invalid whitespace option".into());
    }
    let rules = WhitespaceRules::parse(config(b"core", b"whitespace").unwrap_or_default())?;
    if let Some(repo) = &repo
        && write
        && repo.recover_apply()?
    {
        return Ok(0);
    }
    let mut input = patch_exchange::ApplyInput::default();
    let stdin = [PathBuf::from("-")];
    let files = &args.target.files;
    for file in if files.is_empty() { &stdin[..] } else { files } {
        let reader: Box<dyn std::io::BufRead> = if file == Path::new("-") {
            input.reserve(crate::runner::stdin_size());
            crate::runner::stdin()
        } else {
            let file = fs::File::open(directory.join(file))?;
            input.reserve(file.metadata()?.len());
            Box::new(std::io::BufReader::new(file))
        };
        input.read(
            reader,
            args.target.strip,
            args.target.reverse,
            patch_exchange::ParseOptions {
                ignore_space,
                allow_empty: args.input.allow_empty,
                recount: args.input.recount,
                inaccurate_eof: args.input.inaccurate_eof,
                anchor: !args.input.unidiff_zero,
            },
        )?;
    }
    let mut patches = input.finish();
    if let Some(prefix) = &args.matching.patch_directory {
        let prefix = os_bytes(prefix)?;
        if prefix.starts_with(b"/") {
            return Err("absolute patch directory".into());
        }
        for patch in &mut patches {
            patch.prepend_directory(prefix)?;
        }
    }
    if !args.matching.filters.0.is_empty() {
        let rules = args
            .matching
            .filters
            .0
            .iter()
            .map(|(include, value)| Ok((*include, os_bytes(value)?.as_ref())))
            .collect::<Result<Vec<_>>>()?;
        patches.retain(|patch| patch.matches_apply_patterns(&rules));
    }
    if let Some(repo) = &repo
        && repo.work_dir().is_some()
    {
        let root = worktree_prefix(repo, directory)?;
        if !root.is_empty() {
            let contains = |path: &[u8]| {
                path.strip_prefix(root.as_slice())
                    .is_some_and(|rest| rest.starts_with(b"/"))
            };
            patches.retain(|p| p.old.as_deref().or(p.new.as_deref()).is_some_and(contains));
            if patches
                .iter()
                .any(|p| p.new.as_deref().is_some_and(|p| !contains(p)))
            {
                return Err("patch destination leaves the current directory".into());
            }
        }
    }
    let mut issues = 0;
    if mode != b"nowarn" {
        for patch in &mut patches {
            for issue in patch.whitespace(rules, fix)? {
                issues += 1;
                if issues <= 5 || mode == b"error-all" {
                    let file = args
                        .target
                        .files
                        .first()
                        .filter(|p| p.as_path() != Path::new("-"))
                        .map(|p| p.to_string_lossy())
                        .unwrap_or_else(|| "<stdin>".into());
                    diagnostic(&file, &issue)?;
                }
            }
        }
    }
    let ancestor = if let (Some(path), Some(repo)) = (&args.input.build_fake_ancestor, &repo)
        && (!error || issues == 0)
    {
        Some((directory.join(path), repo.patch_ancestor_index(&patches)?))
    } else {
        None
    };
    if (write || args.check)
        && (!error || issues == 0)
        && let Some(repo) = &repo
        && !patches.is_empty()
    {
        let code = publish(repo, &patches, args, !write)?;
        if code != 0 {
            return Ok(code);
        }
    }
    if let Some((path, index)) = ancestor {
        publish_interchange_file(&path, &index)?;
    }
    if args.stat {
        stat(out, &patches)?;
    }
    if args.numstat {
        for patch in &patches {
            let stat = patch.stat();
            if stat.binary {
                out.write_all(b"-\t-\t")?;
            } else {
                write!(out, "{}\t{}\t", stat.added, stat.removed)?;
            }
            write_entry_path(out, &display_path(patch), args.nul, false)?;
        }
    }
    if args.summary {
        for patch in &patches {
            summary_line(out, patch)?;
        }
    }
    if issues > 0 {
        let label = if error { "error" } else { "warning" };
        let noun = if issues == 1 { "line" } else { "lines" };
        let verb = if fix && write {
            "applied after fixing"
        } else if issues == 1 {
            "adds"
        } else {
            "add"
        };
        diagnostic!("{label}: {issues} {noun} {verb} whitespace errors.");
        if error {
            return Ok(128);
        }
    }
    Ok(0)
}

pub(super) fn diagnostic(file: &str, issue: &patch_exchange::WhitespaceIssue) -> Result<()> {
    let mut err = crate::runner::Stderr;
    let descriptions = issue
        .errors
        .iter()
        .map(|error| match error {
            WhitespaceError::Trailing => "trailing whitespace",
            WhitespaceError::Indent => "space before tab in indent",
            WhitespaceError::IndentWithSpaces => "indent with spaces",
            WhitespaceError::TabInIndent => "tab in indent",
            WhitespaceError::BlankEof => "new blank line at EOF",
            WhitespaceError::Conflict => "leftover conflict marker",
        })
        .collect::<Vec<_>>();
    writeln!(err, "{file}:{}: {}.", issue.number, descriptions.join(", "))?;
    if issue.errors.contains(&WhitespaceError::BlankEof) {
        err.write_all(b"+")?;
    }
    err.write_all(&issue.content)?;
    err.write_all(b"\n")?;
    Ok(())
}

fn summary_line(out: &mut impl Write, patch: &FilePatch) -> Result<()> {
    match (&patch.old, &patch.new) {
        (Some(from), Some(to)) => {
            if from != to {
                out.write_all(if patch.copy { b" copy " } else { b" rename " })?;
                out.write_all(&rgit_core::rename_stat_path(from, to))?;
                writeln!(out, " ({}%)", patch.similarity.unwrap_or(0))?;
            }
            if let (Some(old), Some(new)) = (patch.old_mode, patch.new_mode)
                && old != new
            {
                write!(out, " mode change {old:o} => {new:o}")?;
                if from == to {
                    out.write_all(b" ")?;
                    out.write_all(to)?;
                }
                out.write_all(b"\n")?;
            }
        }
        _ => {
            let (action, mode) = if patch.old.is_none() {
                ("create", patch.new_mode)
            } else {
                ("delete", patch.old_mode)
            };
            write!(out, " {action} ")?;
            if let Some(mode) = mode {
                write!(out, "mode {mode:o} ")?;
            }
            out.write_all(&display_path(patch))?;
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

fn stat(out: &mut impl Write, patches: &[FilePatch]) -> Result<()> {
    if patches.is_empty() {
        writeln!(out, " 0 files changed")?;
        return Ok(());
    }
    let stats = patches
        .iter()
        .map(|patch| {
            let stat = patch.stat();
            let mut path = Vec::new();
            crate::write_quoted_path(&mut path, &display_path(patch), false, false)?;
            Ok(rgit_core::log_show::FileStat {
                path,
                insertions: stat.added,
                deletions: stat.removed,
                binary_sizes: None,
                unchanged_binary: false,
                from: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    // A rename prints its destination, but either name can set the width.
    let width = stats
        .iter()
        .map(|s| s.path.len())
        .chain(
            patches
                .iter()
                .filter_map(|patch| patch.old.as_ref().map(Vec::len)),
        )
        .max()
        .unwrap_or(0)
        .min(50);
    let max = stats
        .iter()
        .map(|s| s.insertions + s.deletions)
        .max()
        .unwrap_or(0);
    let available = 70 - width;
    for (patch, row) in patches.iter().zip(&stats) {
        out.write_all(b" ")?;
        let path = &row.path;
        if path.len() > width {
            out.write_all(b"...")?;
            out.write_all(&path[path.len() - width + 3..])?;
        } else {
            out.write_all(path)?;
            write!(out, "{:padding$}", "", padding = width - path.len())?;
        }
        if patch.stat().binary {
            writeln!(out, " |  Bin")?;
        } else {
            let scale = |n: usize| {
                if max <= available || n == 0 {
                    n
                } else {
                    1 + n * (available - 1) / max
                }
            };
            writeln!(
                out,
                " | {:4} {}{}",
                row.insertions + row.deletions,
                "+".repeat(scale(row.insertions)),
                "-".repeat(scale(row.deletions))
            )?;
        }
    }
    pretty::shortstat(out, &stats)
}

fn publish(repo: &Repository, patches: &[FilePatch], args: &Apply, check: bool) -> Result<u8> {
    let target = if args.target.cached {
        ApplyTarget::Index
    } else if args.target.index || args.target.three_way {
        ApplyTarget::Both
    } else if args.intent_to_add {
        ApplyTarget::Intent
    } else {
        ApplyTarget::Worktree
    };
    // Like Git, a relative `GIT_INDEX_FILE` is taken from the top of the
    // worktree. Every mode but a plain worktree patch reads or writes the
    // index, so none of them may fall back to the repository's own.
    if !matches!(target, ApplyTarget::Worktree)
        && let Some(index) = rgit_core::environment::var_os("GIT_INDEX_FILE")
    {
        let index = repo.work_dir().unwrap_or(repo.git_dir()).join(index);
        if !matches!(target, ApplyTarget::Index) || args.target.three_way || args.reject {
            // The repository's own index, however it is named, is no alternate.
            let own = repo.git_dir().join("index");
            let same = match (dunce::canonicalize(&index), dunce::canonicalize(&own)) {
                (Ok(named), Ok(own)) => named == own,
                _ => index == own,
            };
            if !same {
                return Err(rgit_core::Error::UnsupportedCapability(
                    "GIT_INDEX_FILE with apply --index, --3way, --intent-to-add or --reject",
                )
                .into());
            }
        } else {
            return match repo.apply_to_index_file(patches, &index, check) {
                Ok(()) => Ok(0),
                Err(rgit_core::Error::Other(error))
                    if error.is::<patch_exchange::PatchMismatch>() =>
                {
                    diagnostic!("error: {error}");
                    Ok(1)
                }
                Err(error) => Err(error.into()),
            };
        }
    }
    if args.target.three_way {
        match repo.apply_three_way(patches, args.target.cached, check)? {
            ThreeWayApply::Recovered => return Ok(0),
            ThreeWayApply::Merged { conflicts, modes } => {
                let mut err = crate::runner::Stderr;
                for (patch, mode) in patches.iter().zip(modes) {
                    if mode == PatchMode::MissingBlob {
                        err.write_all(
                            b"error: repository lacks the necessary blob to perform 3-way merge.\n",
                        )?;
                    }
                    if mode != PatchMode::Merged {
                        err.write_all(b"Falling back to direct application...\n")?;
                        continue;
                    }
                    let path = display_path(patch);
                    err.write_all(b"Applied patch to '")?;
                    err.write_all(&path)?;
                    err.write_all(if conflicts.contains(&path) {
                        b"' with conflicts.\n".as_slice()
                    } else {
                        b"' cleanly.\n"
                    })?;
                }
                if !check && !conflicts.is_empty() {
                    for path in &conflicts {
                        err.write_all(b"U ")?;
                        err.write_all(path)?;
                        err.write_all(b"\n")?;
                    }
                    return Ok(1);
                }
            }
        }
    } else {
        match repo.apply_with_rejects(patches, target, check, args.reject) {
            Ok(rejected) if !rejected.is_empty() => {
                for path in rejected {
                    diagnostic!(
                        "Rejected hunks written to {}",
                        String::from_utf8_lossy(&path)
                    );
                }
                return Ok(1);
            }
            Ok(_) => {
                if args.input.verbose.is_verbose() && !args.input.quiet.is_quiet() {
                    let mut err = crate::runner::Stderr;
                    for patch in patches {
                        let path = display_path(patch);
                        err.write_all(b"Checking patch ")?;
                        err.write_all(&path)?;
                        err.write_all(b"...\n")?;
                        if !check {
                            err.write_all(b"Applied patch ")?;
                            err.write_all(&path)?;
                            err.write_all(b" cleanly.\n")?;
                        }
                    }
                }
            }
            Err(rgit_core::Error::Other(error))
                if error.is::<patch_exchange::PatchMismatch>()
                    || error.is::<patch_exchange::IndexMismatch>() =>
            {
                diagnostic!("error: {error}");
                return Ok(1);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(0)
}
