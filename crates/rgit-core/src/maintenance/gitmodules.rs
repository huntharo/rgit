//! `fsck` checks for `.gitmodules` metadata, following the classifications
//! documented for Git's fsck message IDs (`gitmodulesName`, `gitmodulesPath`,
//! `gitmodulesUrl`, `gitmodulesUpdate`, `gitmodulesParse`, `gitmodulesBlob`
//! and `gitmodulesSymlink`).

use crate::store::config::Config;

/// One finding about a `.gitmodules` object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitmodulesProblem {
    /// Errors fail fsck; warnings (`gitmodulesParse`) are only reported.
    pub error: bool,
    /// Git's fsck message ID, such as `gitmodulesUrl`.
    pub id: &'static str,
    pub message: Vec<u8>,
}

impl GitmodulesProblem {
    fn error(id: &'static str, what: &str, value: &[u8]) -> Self {
        Self {
            error: true,
            id,
            message: [format!("disallowed submodule {what}: ").as_bytes(), value].concat(),
        }
    }
}

/// Whether a tree entry name denotes `.gitmodules`. Git compares the name
/// without regard to ASCII case.
pub(crate) fn is_gitmodules(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b".gitmodules")
}

/// A `.gitmodules` tree entry that names an object other than a blob.
pub(crate) fn non_blob() -> GitmodulesProblem {
    GitmodulesProblem {
        error: true,
        id: "gitmodulesBlob",
        message: b"non-blob found at .gitmodules".to_vec(),
    }
}

/// A `.gitmodules` tree entry that is a symbolic link.
pub(crate) fn symlink() -> GitmodulesProblem {
    GitmodulesProblem {
        error: true,
        id: "gitmodulesSymlink",
        message: b".gitmodules is a symbolic link".to_vec(),
    }
}

/// Check the contents of a blob that some tree names `.gitmodules`.
pub(crate) fn check_blob(data: &[u8]) -> Vec<GitmodulesProblem> {
    let Ok(config) = Config::parse(data.to_vec()) else {
        return vec![GitmodulesProblem {
            error: false,
            id: "gitmodulesParse",
            message: b"could not parse gitmodules blob".to_vec(),
        }];
    };
    let mut problems = Vec::new();
    for entry in config.entries() {
        if entry.section.as_ref() != b"submodule" {
            continue;
        }
        let Some(name) = entry.subsection.as_deref() else {
            continue;
        };
        if !valid_name(name) {
            let problem = GitmodulesProblem::error("gitmodulesName", "name", name);
            if !problems.contains(&problem) {
                problems.push(problem);
            }
        }
        let Some(value) = entry.value.as_deref() else {
            continue;
        };
        match entry.name.as_slice() {
            b"url" if !valid_url(value) => {
                problems.push(GitmodulesProblem::error("gitmodulesUrl", "url", value));
            }
            b"path" if value.starts_with(b"-") => {
                problems.push(GitmodulesProblem::error("gitmodulesPath", "path", value));
            }
            b"update" if value.starts_with(b"!") => problems.push(GitmodulesProblem::error(
                "gitmodulesUpdate",
                "update setting",
                value,
            )),
            _ => {}
        }
    }
    problems
}

/// A submodule name is a path below `.git/modules`, so it may be neither
/// empty nor contain a `..` component under either separator.
fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && !name
            .split(|&byte| byte == b'/' || byte == b'\\')
            .any(|part| part == b"..")
}

/// An URL may not look like an option, and a relative or HTTP(S)/FTP(S) URL
/// may not decode to one containing a line break.
fn valid_url(url: &[u8]) -> bool {
    if url.starts_with(b"-") {
        return false;
    }
    let decoded_by_transport = url.starts_with(b"./")
        || url.starts_with(b"../")
        || [b"http://".as_slice(), b"https://", b"ftp://", b"ftps://"]
            .iter()
            .any(|scheme| {
                url.get(..scheme.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
            });
    !decoded_by_transport || !percent_decode(url).contains(&b'\n')
}

fn percent_decode(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let digit = |offset: usize| {
            text.get(index + offset)
                .and_then(|&byte| char::from(byte).to_digit(16))
        };
        if text[index] == b'%'
            && let (Some(high), Some(low)) = (digit(1), digit(2))
        {
            out.push(u8::try_from(high * 16 + low).unwrap_or_default());
            index += 3;
        } else {
            out.push(text[index]);
            index += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(text: &str) -> Vec<&'static str> {
        check_blob(text.as_bytes())
            .into_iter()
            .map(|problem| problem.id)
            .collect()
    }

    #[test]
    fn classifies_unsafe_submodule_metadata() {
        assert_eq!(
            ids("[submodule \"s\"]\n\tpath = a\n\turl = ../x\n"),
            [""; 0]
        );
        assert_eq!(ids("[submodule \"..\"]\n\tpath = a\n"), ["gitmodulesName"]);
        assert_eq!(
            ids("[submodule \"a/../b\"]\n\tpath = a\n"),
            ["gitmodulesName"]
        );
        assert_eq!(
            ids("[submodule \"a\\\\..\"]\n\tpath = a\n"),
            ["gitmodulesName"]
        );
        assert_eq!(ids("[submodule \"..a\"]\n\tpath = a\n"), [""; 0]);
        assert_eq!(ids("[submodule \"s\"]\n\tpath = -x\n"), ["gitmodulesPath"]);
        assert_eq!(ids("[submodule \"s\"]\n\turl = -u\n"), ["gitmodulesUrl"]);
        assert_eq!(ids("[submodule \"s\"]\n\turl = ./%0a\n"), ["gitmodulesUrl"]);
        assert_eq!(
            ids("[submodule \"s\"]\n\turl = HTTPS://h/%0A\n"),
            ["gitmodulesUrl"]
        );
        assert_eq!(ids("[submodule \"s\"]\n\turl = file:///%0a\n"), [""; 0]);
        assert_eq!(
            ids("[submodule \"s\"]\n\tupdate = !x\n"),
            ["gitmodulesUpdate"]
        );
        assert_eq!(ids("[submodule \"s\"]\n\tupdate = bogus\n"), [""; 0]);
        assert_eq!(ids("[submodule \"s\"\n"), ["gitmodulesParse"]);
        assert!(!check_blob(b"[submodule \"s\"\n")[0].error);
    }
}
