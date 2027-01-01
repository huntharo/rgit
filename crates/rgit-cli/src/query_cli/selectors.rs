//! Preserve operand order across repeated pseudo-ref options. Clap groups
//! values by flag, but --exclude and --not apply at their original position.
use super::{OsString, Path, Repository, Result, os_bytes};
use rgit_core::{Reference, rev_list::RefSelection};

pub(crate) fn ordered_inputs(matches: &clap::ArgMatches) -> Result<Vec<Vec<u8>>> {
    let mut inputs = Vec::new();
    for key in [
        "revisions",
        "all",
        "branches",
        "tags",
        "remotes",
        "alternate_refs",
        "glob",
        "exclude",
        "exclude_hidden",
        "not",
        "stdin",
    ] {
        if let Some(indices) = matches.indices_of(key) {
            for (index, value) in indices.zip(matches.get_raw(key).into_iter().flatten()) {
                let mut arg = Vec::new();
                if key != "revisions" {
                    arg = format!("--{}", key.replace('_', "-")).into_bytes();
                    if !value.is_empty() || matches!(key, "glob" | "exclude" | "exclude_hidden") {
                        arg.push(b'=');
                    }
                }
                arg.extend_from_slice(os_bytes(value)?.as_ref());
                inputs.push((index, arg));
            }
        }
    }
    inputs.sort_unstable_by_key(|(i, _)| *i);
    Ok(inputs.into_iter().map(|(_, arg)| arg).collect())
}

pub(super) enum Expansion {
    Refs(Vec<Reference>),
    Incompatible,
    Operand,
}

#[derive(Default)]
pub(super) struct Selectors {
    pending: RefSelection,
    has_excludes: bool,
    pub negative: bool,
}

impl Selectors {
    pub fn has_pending_excludes(&self) -> bool {
        self.has_excludes
    }

    pub fn expand(
        &mut self,
        repo: &Repository,
        directory: &Path,
        overrides: &[OsString],
        raw: &[u8],
        list: bool,
    ) -> Result<Expansion> {
        let mut parts = raw.splitn(2, |&c| c == b'=');
        let flag = parts.next().unwrap_or_default();
        let pattern = parts.next().unwrap_or_default();
        let namespace: &[u8] = match flag {
            b"--all" | b"--glob" => b"",
            b"--branches" => b"refs/heads/",
            b"--tags" => b"refs/tags/",
            b"--remotes" => b"refs/remotes/",
            b"--exclude" | b"--exclude-hidden" | b"--not" => {
                match flag {
                    b"--not" => self.negative = !self.negative,
                    b"--exclude" => {
                        self.has_excludes = true;
                        self.pending.exclude(pattern);
                    }
                    _ => {
                        self.has_excludes = true;
                        self.pending.exclude_hidden(
                            pattern,
                            &repo.config_stack(directory, None, true, overrides)?,
                        )?;
                    }
                }
                return Ok(Expansion::Refs(Vec::new()));
            }
            _ => return Ok(Expansion::Operand),
        };
        if !namespace.is_empty() && self.pending.has_hidden() {
            diagnostic!(
                "error: options '--exclude-hidden' and '{}' cannot be used together",
                String::from_utf8_lossy(flag)
            );
            return Ok(Expansion::Incompatible);
        }
        self.has_excludes = false;
        Ok(Expansion::Refs(self.pending.select(
            repo,
            namespace,
            pattern,
            list && flag == b"--all",
        )?))
    }
}

pub fn invert(name: &[u8]) -> Vec<u8> {
    name.strip_prefix(b"^")
        .map_or_else(|| [b"^".as_slice(), name].concat(), <[u8]>::to_vec)
}

pub(super) fn roots(
    repo: &Repository,
    directory: &Path,
    overrides: &[OsString],
    args: &crate::history_cli::RevList,
    mut revisions: usize,
) -> Result<Option<Vec<Vec<u8>>>> {
    let mut selectors = Selectors::default();
    let mut roots = Vec::new();
    let mut seen_ref_tips = std::collections::HashSet::new();
    let mut push_ref_tip = |roots: &mut Vec<Vec<u8>>, negative: bool, id: rgit_core::ObjectId| {
        if seen_ref_tips.insert((negative, id)) {
            let value = id.to_string().into_bytes();
            roots.push(if negative { invert(&value) } else { value });
        }
    };
    for arg in &args.inputs {
        if arg == b"--all" && !selectors.has_pending_excludes() {
            for id in repo.all_ref_tips(true)? {
                push_ref_tip(&mut roots, selectors.negative, id);
            }
            continue;
        }
        if arg == b"--alternate-refs" {
            for tip in repo.alternate_ref_tips(directory, overrides)? {
                push_ref_tip(&mut roots, selectors.negative, tip);
            }
            continue;
        }
        if arg == b"--stdin" {
            use std::io::Read;
            let mut bytes = Vec::new();
            const LIMIT: u64 = 16 * 1024 * 1024;
            crate::runner::stdin()
                .take(LIMIT + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 > LIMIT {
                return Err("revision input too large".into());
            }
            for line in bytes.split(|&b| b == b'\n') {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if line.is_empty() {
                    break;
                }
                if line.starts_with(b"-") {
                    return Err("unexpected option in --stdin".into());
                }
                add_operand(&mut roots, repo, line, false)?;
            }
            continue;
        }
        match selectors.expand(repo, directory, overrides, arg, true)? {
            Expansion::Incompatible => return Ok(None),
            Expansion::Refs(refs) => {
                for reference in refs {
                    push_ref_tip(&mut roots, selectors.negative, reference.id);
                }
                continue;
            }
            Expansion::Operand => {
                if revisions == 0 {
                    continue;
                }
                revisions -= 1;
            }
        }
        add_operand(&mut roots, repo, arg, selectors.negative)?;
    }
    Ok(Some(roots))
}

// Keep ordinary ranges intact so the walk can mark their left and right
// sides. Under --not each term changes sign, including the excluded bases.
fn add_operand(
    roots: &mut Vec<Vec<u8>>,
    repo: &Repository,
    arg: &[u8],
    negative: bool,
) -> Result<()> {
    let range = if negative { repo.range_set(arg)? } else { None };
    let set = match range {
        Some(set) => Some(set),
        None => repo.parent_set(arg)?,
    };
    if let Some(set) = set {
        for term in set {
            let value = term.id.to_string().into_bytes();
            roots.push(if negative ^ term.exclude {
                invert(&value)
            } else {
                value
            });
        }
    } else {
        roots.push(if negative { invert(arg) } else { arg.to_vec() });
    }
    Ok(())
}
