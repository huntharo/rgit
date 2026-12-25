//! Repository-independent text plumbing: `merge-file` and `stripspace`.

use std::io::Read;
use std::path::Path;

pub use rgit_kernel::merge::{ConflictStyle, Favor, FileMerge, FileOptions};

use crate::fsx::{Anchor, Meta, Root};
use crate::write::LockFile;
use crate::{Error, store};

/// Each `merge-file` input is read whole; this bounds memory use.
pub const MERGE_INPUT_LIMIT: u64 = 64 * 1024 * 1024;

/// Why a file merge was refused before any output was produced.
#[derive(Debug)]
#[non_exhaustive]
pub enum MergeFileError {
    Binary,
    TooLarge,
    /// The current file changed after it was read.
    Changed,
}

impl std::fmt::Display for MergeFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Binary => f.write_str("Cannot merge binary files"),
            Self::TooLarge => f.write_str("merge exceeds the line comparison limit"),
            Self::Changed => f.write_str("the current file changed during the merge"),
        }
    }
}

impl std::error::Error for MergeFileError {}

/// One input file and the metadata observed while reading it.
pub struct MergeInput {
    pub data: Vec<u8>,
    meta: Meta,
    permissions: std::fs::Permissions,
}

fn split(path: &Path) -> Result<(Anchor, &[u8]), Error> {
    let leaf = path
        .file_name()
        .ok_or_else(|| Error::InvalidPath(path.as_os_str().as_encoded_bytes().to_vec()))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok((
        Anchor::open(parent, Root::ExplicitDiff)?,
        leaf.as_encoded_bytes(),
    ))
}

/// Read a regular file through a no-follow anchor, refusing oversize input.
pub fn read_merge_input(path: &Path) -> Result<MergeInput, Error> {
    let (dir, name) = split(path)?;
    let (file, meta) = dir.open_read(name)?;
    let permissions = file.metadata()?.permissions();
    let mut data = Vec::new();
    if file.take(MERGE_INPUT_LIMIT + 1).read_to_end(&mut data)? as u64 > MERGE_INPUT_LIMIT {
        return Err(store::Error::Limit("merge-file input").into());
    }
    Ok(MergeInput {
        data,
        meta,
        permissions,
    })
}

/// Merge three texts, refusing binary input like Git's text merge.
pub fn merge_text(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    options: &FileOptions<'_>,
) -> Result<FileMerge, Error> {
    if [base, ours, theirs].iter().any(|data| {
        data.iter()
            .take(8000)
            .any(|&byte| rgit_kernel::merge::binary_byte(byte))
    }) {
        return Err(Error::Other(Box::new(MergeFileError::Binary)));
    }
    rgit_kernel::merge::merge_file(base, ours, theirs, options)
        .map_err(|_| Error::Other(Box::new(MergeFileError::TooLarge)))
}

/// Replace `path` with `data` through `<path>.lock` and an atomic rename,
/// keeping its permissions. The file must still be the one that was read.
pub fn replace_merged_file(path: &Path, input: &MergeInput, data: &[u8]) -> Result<(), Error> {
    let (dir, name) = split(path)?;
    let mut lock = LockFile::acquire_at(&dir, name, crate::fsx::FsyncComponent::Worktree)?;
    lock.write_all(data)?;
    lock.set_permissions(input.permissions.clone())?;
    lock.sync_content()?;
    crate::write::failpoint("merge-file.before-publish")?;
    if dir.lstat(name)? != Some(input.meta) {
        return Err(Error::Other(Box::new(MergeFileError::Changed)));
    }
    lock.confirm_ownership()?;
    lock.publish_synced()
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Git's message cleanup: drop trailing whitespace, optional comment lines,
/// and leading, trailing and repeated blank lines; end each line with `\n`.
pub fn stripspace(text: &[u8], comment: Option<&[u8]>) -> Vec<u8> {
    let mut output = Vec::with_capacity(text.len() + 1);
    let mut blank_pending = false;
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        if comment.is_some_and(|prefix| !prefix.is_empty() && line.starts_with(prefix)) {
            continue;
        }
        let end = line
            .iter()
            .rposition(|&byte| !is_space(byte))
            .map_or(0, |index| index + 1);
        if end == 0 {
            blank_pending = !output.is_empty();
            continue;
        }
        if blank_pending {
            output.push(b'\n');
            blank_pending = false;
        }
        output.extend_from_slice(&line[..end]);
        output.push(b'\n');
    }
    output
}

/// Prefix every line with the comment string, adding a space before text
/// that does not start with a tab, and end each line with `\n`.
pub fn comment_lines(text: &[u8], comment: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(text.len() + text.len() / 8 + 2);
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        output.extend_from_slice(comment);
        if !body.is_empty() && !body.starts_with(b"\t") {
            output.push(b' ');
        }
        output.extend_from_slice(body);
        output.push(b'\n');
    }
    output
}

#[cfg(test)]
mod tests {
    use super::{comment_lines, stripspace};

    /// Outputs recorded from C Git 2.56 `stripspace` on the same input.
    const INPUT: &[u8] = b"\n\n  \nfoo  \n\n\n# comment\n\tbar\t\n #notcomment\n\n\nlast";

    #[test]
    fn default_strip_and_comment_modes_match_recorded_git_output() {
        assert_eq!(
            stripspace(INPUT, None),
            b"foo\n\n# comment\n\tbar\n #notcomment\n\nlast\n"
        );
        assert_eq!(
            stripspace(INPUT, Some(b"#")),
            b"foo\n\n\tbar\n #notcomment\n\nlast\n"
        );
        assert_eq!(
            comment_lines(INPUT, b"#"),
            b"#\n#\n#   \n# foo  \n#\n#\n# # comment\n#\tbar\t\n#  #notcomment\n#\n#\n# last\n"
        );
        assert_eq!(
            stripspace(b"a\n;x\n#y\n\tz\n\n", Some(b";")),
            b"a\n#y\n\tz\n"
        );
        assert_eq!(comment_lines(b"a\n\n\tz\n", b";"), b"; a\n;\n;\tz\n");
        assert_eq!(stripspace(b"a\n//x\n", Some(b"//")), b"a\n");
        assert_eq!(stripspace(b"", None), b"");
        assert_eq!(comment_lines(b"", b"#"), b"");
        assert_eq!(stripspace(b"x\0y\n", None), b"x\0y\n");
    }

    /// Seeded property sweep: cleanup is idempotent, never leaves blank
    /// edges, repeated blank lines or trailing whitespace, and keeps text.
    #[test]
    fn stripspace_is_idempotent_and_normalized() {
        let alphabet = b"a #\t\n\r\n\0";
        let mut state = 0x460_u64;
        for _ in 0..2_000 {
            let mut input = Vec::new();
            for _ in 0..(state % 40) {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                input.push(alphabet[(state >> 33) as usize % alphabet.len()]);
            }
            state = state.wrapping_add(0x9e37_79b9);
            for comment in [None, Some(&b"#"[..])] {
                let once = stripspace(&input, comment);
                assert_eq!(stripspace(&once, comment), once, "{input:?}");
                assert!(once.is_empty() || once.ends_with(b"\n"));
                assert!(!once.starts_with(b"\n"));
                assert!(!once.ends_with(b"\n\n"));
                assert!(!once.windows(3).any(|w| w == b"\n\n\n"));
                for line in once.split(|&byte| byte == b'\n') {
                    assert!(!line.last().is_some_and(|&byte| super::is_space(byte)));
                }
                let kept =
                    |data: &[u8]| data.iter().filter(|&&byte| !super::is_space(byte)).count();
                if comment.is_none() {
                    assert_eq!(kept(&once), kept(&input));
                }
            }
        }
    }
}
