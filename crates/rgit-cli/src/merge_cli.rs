//! Apply merge defaults before explicit command-line options.
use rgit_core::{Repository, store::config_stack::Setting, write::MergePolicy};

use crate::{MergeArgs, Result, external_git::setting, os_bytes, rename_threshold};

pub(super) fn configure(
    repo: &Repository,
    settings: &[Setting],
    args: &mut MergeArgs,
) -> Result<(MergePolicy, Option<u8>)> {
    use MergePolicy::{FastForward, FastForwardOnly, NoFastForward};
    if args.action.target.is_empty() {
        return Ok((FastForward, None));
    }
    let mut policy = match setting(settings, b"merge", None, b"ff") {
        None => FastForward,
        Some(s)
            if s.entry
                .value
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case(b"only")) =>
        {
            FastForwardOnly
        }
        Some(s) if s.entry.boolean()? => FastForward,
        Some(_) => NoFastForward,
    };
    let mut options = Vec::new();
    if let Some(s) = setting(settings, b"merge", None, b"renormalize")
        && s.entry.boolean()?
    {
        options.push("renormalize".into());
    }
    if let Some(branch) = repo.current_branch()?
        && let Some(value) = setting(settings, b"branch", Some(&branch), b"mergeoptions")
            .and_then(|s| s.entry.value.as_deref())
    {
        // These switches take no quoted arguments. Never interpret a
        // repository's options as additional heads or an external command.
        let mut words = std::str::from_utf8(value)?.split_ascii_whitespace();
        let mut no_commit = false;
        let mut log = None;
        while let Some(word) = words.next() {
            match word {
                "--ff" => policy = FastForward,
                "--ff-only" => policy = FastForwardOnly,
                "--no-ff" => policy = NoFastForward,
                "--no-commit" => no_commit = true,
                "--commit" => no_commit = false,
                "--no-stat" | "--stat" => {}
                "--log" => log = Some(20),
                "--no-log" => log = Some(0),
                "-X" => options.push(
                    words
                        .next()
                        .ok_or("missing branch merge strategy option")?
                        .into(),
                ),
                _ if word.starts_with("-X") => options.push(word[2..].into()),
                _ if word.starts_with("--log=") => log = Some(word[6..].parse()?),
                _ => return Err(format!("unsupported branch merge option: {word}").into()),
            }
        }
        args.options.no_commit |= no_commit && !args.policy.commit;
        if !args.message.no_log && args.message.log.is_none() {
            args.message.log = log;
        }
    }
    if args.policy.ff_only {
        policy = FastForwardOnly;
    } else if args.policy.no_ff {
        policy = NoFastForward;
    } else if args.policy.ff {
        policy = FastForward;
    }
    let mut threshold = None;
    options.append(&mut args.strategy.options.values);
    for option in options {
        let bytes: &[u8] = os_bytes(&option)?.as_ref();
        match bytes {
            b"no-renames" => threshold = Some(0),
            b"find-renames" => threshold = Some(50),
            _ => {
                if let Some(value) = bytes
                    .strip_prefix(b"rename-threshold=")
                    .or_else(|| bytes.strip_prefix(b"find-renames="))
                {
                    let n = rename_threshold(std::str::from_utf8(value)?)?;
                    threshold = Some(if n == 0 { 50 } else { n });
                } else {
                    args.strategy.options.values.push(option);
                }
            }
        }
    }
    Ok((policy, threshold))
}
