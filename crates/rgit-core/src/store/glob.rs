//! Shared byte-oriented gitignore and gitattributes pattern matcher.
use super::Error;

const PATH_LIMIT: usize = 4096;
const MATCH_BUDGET: usize = 32 * 1024 * 1024;

#[derive(Debug)]
pub(super) struct Pattern<'a> {
    bytes: &'a [u8],
    anchored: bool,
    directory: bool,
}

impl<'a> Pattern<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        let directory = bytes.ends_with(b"/");
        let bytes = bytes.strip_suffix(b"/").unwrap_or(bytes);
        let anchored = bytes.contains(&b'/');
        let bytes = bytes.strip_prefix(b"/").unwrap_or(bytes);
        Self {
            bytes,
            anchored,
            directory,
        }
    }

    pub(super) fn matches(
        &self,
        path: &[u8],
        directory: bool,
        fold: bool,
        budget: &mut usize,
    ) -> Result<bool, Error> {
        if self.bytes.is_empty() || (self.directory && !directory) {
            return Ok(false);
        }
        let path = if self.anchored {
            path
        } else {
            path.rsplit(|&b| b == b'/').next().unwrap_or(path)
        };
        let cost = (path.len() + 1).saturating_mul(self.bytes.len());
        *budget = budget
            .checked_sub(cost)
            .ok_or(Error::Limit("pattern matching work"))?;
        if !self.bytes.contains(&b'*')
            && !self.bytes.contains(&b'?')
            && !self.bytes.contains(&b'[')
            && !self.bytes.contains(&b'\\')
        {
            return Ok(if fold {
                self.bytes.eq_ignore_ascii_case(path)
            } else {
                self.bytes == path
            });
        }
        Ok(wild(self.bytes, path, fold, true))
    }
}

pub(crate) fn budget() -> usize {
    MATCH_BUDGET
}

pub(super) fn validate_path(path: &[u8]) -> Result<(), Error> {
    if path.len() > PATH_LIMIT || path.split(|&b| b == b'/').count() > 128 {
        return Err(Error::Limit("worktree metadata path"));
    }
    for part in path.split(|&b| b == b'/') {
        if part.is_empty() || matches!(part, b"." | b"..") || part.contains(&0) {
            return Err(Error::Malformed("worktree metadata path"));
        }
        #[cfg(unix)]
        let mapped = if part.ends_with(b" ")
            || part.ends_with(b".")
            || part.contains(&b':')
            || part.contains(&b'\\')
        {
            // The kernel's portable tree-path policy also rejects characters
            // that are valid in Unix filenames. Substitute them solely for
            // the metadata-alias check, retaining the original bytes for I/O.
            Some(
                part.iter()
                    .enumerate()
                    .map(|(i, &b)| {
                        if matches!(b, b':' | b'\\')
                            || (i + 1 == part.len() && matches!(b, b' ' | b'.'))
                        {
                            b'_'
                        } else {
                            b
                        }
                    })
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        #[cfg(unix)]
        let part = mapped.as_deref().unwrap_or(part);
        rgit_kernel::path::validate_component(part)?;
    }
    Ok(())
}

fn equal(a: u8, b: u8, fold: bool) -> bool {
    a == b || (fold && a.eq_ignore_ascii_case(&b))
}

pub(crate) fn wild(pattern: &[u8], text: &[u8], fold: bool, pathname: bool) -> bool {
    let mut current = vec![false; text.len() + 1];
    let mut next = current.clone();
    current[0] = true;
    let mut offset = 0;
    while offset < pattern.len() {
        next.fill(false);
        let token = pattern[offset];
        offset += 1;
        match token {
            b'*' => {
                let start = offset - 1;
                while pattern.get(offset) == Some(&b'*') {
                    offset += 1;
                }
                let recursive = pathname
                    && offset - start >= 2
                    && (start == 0 || pattern[start - 1] == b'/')
                    && (offset == pattern.len() || pattern[offset] == b'/');
                next.copy_from_slice(&current);
                if recursive && pattern.get(offset) == Some(&b'/') {
                    offset += 1;
                    let mut reachable = false;
                    for (i, &b) in text.iter().enumerate() {
                        reachable |= current[i];
                        if b == b'/' && reachable {
                            next[i + 1] = true;
                        }
                    }
                } else {
                    for (i, &b) in text.iter().enumerate() {
                        if next[i] && (!pathname || recursive || b != b'/') {
                            next[i + 1] = true;
                        }
                    }
                }
            }
            b'?' => {
                for (i, &b) in text.iter().enumerate() {
                    next[i + 1] = current[i] && (!pathname || b != b'/');
                }
            }
            b'[' => {
                let Some((class, length)) = Class::parse(&pattern[offset..]) else {
                    return false;
                };
                offset += length;
                for (i, &b) in text.iter().enumerate() {
                    next[i + 1] = current[i] && (!pathname || b != b'/') && class.matches(b, fold);
                }
            }
            mut literal => {
                if literal == b'\\' {
                    let Some(&escaped) = pattern.get(offset) else {
                        return false;
                    };
                    literal = escaped;
                    offset += 1;
                }
                for (i, &b) in text.iter().enumerate() {
                    next[i + 1] = current[i] && equal(b, literal, fold);
                }
            }
        }
        if !next.contains(&true) {
            return false;
        }
        std::mem::swap(&mut current, &mut next);
    }
    current[text.len()]
}

struct Class<'a> {
    negated: bool,
    items: Vec<Item<'a>>,
}

enum Item<'a> {
    Byte(u8),
    Range(u8, u8),
    Named(&'a [u8]),
}

impl<'a> Class<'a> {
    fn parse(bytes: &'a [u8]) -> Option<(Self, usize)> {
        let negated = matches!(bytes.first(), Some(b'!' | b'^'));
        let mut rest = &bytes[usize::from(negated)..];
        let mut items = Vec::new();
        loop {
            match rest {
                [b']', tail @ ..] if !items.is_empty() => {
                    return Some((Self { negated, items }, bytes.len() - tail.len()));
                }
                [b'[', b':', tail @ ..] => {
                    let end = tail.windows(2).position(|w| w == b":]")?;
                    let name = &tail[..end];
                    named(name, 0, false)?;
                    items.push(Item::Named(name));
                    rest = &tail[end + 2..];
                }
                _ => {
                    let (start, tail) = class_byte(rest)?;
                    if let [b'-', next, ..] = tail
                        && *next != b']'
                    {
                        let (end, remaining) = class_byte(&tail[1..])?;
                        items.push(Item::Range(start, end));
                        rest = remaining;
                    } else {
                        items.push(Item::Byte(start));
                        rest = tail;
                    }
                }
            }
        }
    }

    fn matches(&self, b: u8, fold: bool) -> bool {
        self.items.iter().any(|item| match *item {
            Item::Byte(c) => equal(c, b, fold),
            Item::Range(start, end) => {
                (start..=end).contains(&b)
                    || (fold
                        && ((start..=end).contains(&b.to_ascii_lowercase())
                            || (start..=end).contains(&b.to_ascii_uppercase())))
            }
            Item::Named(name) => named(name, b, fold) == Some(true),
        }) != self.negated
    }
}

fn class_byte(bytes: &[u8]) -> Option<(u8, &[u8])> {
    match bytes {
        [b'\\', b, tail @ ..] => Some((*b, tail)),
        [b'\\'] | [] => None,
        [b, tail @ ..] => Some((*b, tail)),
    }
}

fn named(name: &[u8], b: u8, fold: bool) -> Option<bool> {
    Some(match name {
        b"alnum" => b.is_ascii_alphanumeric(),
        b"alpha" => b.is_ascii_alphabetic(),
        b"blank" => matches!(b, b' ' | b'\t'),
        b"cntrl" => b.is_ascii_control(),
        b"digit" => b.is_ascii_digit(),
        b"graph" => b.is_ascii_graphic(),
        b"lower" => b.is_ascii_lowercase() || (fold && b.is_ascii_uppercase()),
        b"print" => b.is_ascii_graphic() || b == b' ',
        b"punct" => b.is_ascii_punctuation(),
        b"space" => b.is_ascii_whitespace() || b == 11,
        b"upper" => b.is_ascii_uppercase() || (fold && b.is_ascii_lowercase()),
        b"xdigit" => b.is_ascii_hexdigit(),
        _ => return None,
    })
}

pub(super) fn strip_bom(data: &[u8]) -> &[u8] {
    data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data)
}

/// Prefix lengths of the relative path's strict parent directories.
pub(super) fn parents(path: &[u8]) -> impl Iterator<Item = usize> + '_ {
    path.iter()
        .enumerate()
        .filter_map(|(i, &b)| (b == b'/').then_some(i))
}

pub(super) fn metadata_path(parent: &[u8], name: &[u8]) -> Vec<u8> {
    if parent.is_empty() {
        name.to_vec()
    } else {
        [parent, b"/", name].concat()
    }
}
