//! Reference spellings accepted by check-ref-format.

use std::path::Path;

use rgit_kernel::refname::validate_refname_pattern;

use crate::{BStr, Error, Repository};

pub fn ref_name(name: &[u8], normalize: bool, onelevel: bool, pattern: bool) -> Option<Vec<u8>> {
    let name = if normalize && !name.ends_with(b"/") {
        name.split(|&byte| byte == b'/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(b"/".as_slice())
    } else {
        name.to_vec()
    };
    validate_refname_pattern(&name, onelevel, pattern)
        .ok()
        .map(|()| name)
}

pub fn branch_name(directory: &Path, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    let previous = name
        .strip_prefix(b"@{-")
        .and_then(|bytes| bytes.strip_suffix(b"}"))
        .and_then(|index| std::str::from_utf8(index).ok()?.parse::<usize>().ok());
    let mut resolved = None;
    if let Some(index) = previous.filter(|&index| index != 0) {
        let repo = match Repository::discover_scripting(directory) {
            Ok(repo) => repo,
            Err(Error::Store(error)) if matches!(*error, crate::store::Error::NotRepository(_)) => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let (_, log) = repo.reflog(BStr::new(b"HEAD"), 100_000)?;
        resolved = log
            .into_iter()
            .filter_map(|entry| {
                let checkout = entry.message.strip_prefix(b"checkout: moving from ")?;
                let at = checkout.windows(4).position(|word| word == b" to ")?;
                Some(checkout[..at].to_vec())
            })
            .nth(index - 1);
    }
    let name = resolved.as_deref().unwrap_or(name);
    let full = [b"refs/heads/".as_slice(), name].concat();
    Ok((!name.starts_with(b"-")
        && name != b"HEAD"
        && validate_refname_pattern(&full, false, false).is_ok())
    .then(|| name.to_vec()))
}
