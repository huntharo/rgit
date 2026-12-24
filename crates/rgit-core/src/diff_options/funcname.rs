//! Built-in hunk-heading rules for the driver names gitattributes(5) lists.
//!
//! Each rule set is a hand-written matcher. Its behavior was derived from
//! black-box probes of an installed Git. `funcname_corpus/` keeps those
//! probes with the answers Git 2.56.0 gave. The unit tests below check the
//! matchers against the answers, and `rgit-cli/tests/diff_builtin_funcname.rs`
//! replays the probes against the Git on `PATH`.

/// A language whose heading rules need no configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Builtin {
    Bash,
    Cpp,
    Css,
    Dts,
    Golang,
    Html,
    Java,
    Markdown,
    Objc,
    Perl,
    Php,
    Python,
    Ruby,
    Rust,
}

impl Builtin {
    /// Driver names are case-sensitive.
    pub(crate) fn named(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"bash" => Self::Bash,
            b"cpp" => Self::Cpp,
            b"css" => Self::Css,
            b"dts" => Self::Dts,
            b"golang" => Self::Golang,
            b"html" => Self::Html,
            b"java" => Self::Java,
            b"markdown" => Self::Markdown,
            b"objc" => Self::Objc,
            b"perl" => Self::Perl,
            b"php" => Self::Php,
            b"python" => Self::Python,
            b"ruby" => Self::Ruby,
            b"rust" => Self::Rust,
            _ => return None,
        })
    }

    /// Return the heading text when `line` starts a section. The text may
    /// be empty. `line` carries no terminator (see [`body`]).
    pub(crate) fn select(self, line: &[u8]) -> Option<&[u8]> {
        match self {
            Self::Bash => bash(line),
            Self::Cpp => cpp(line),
            Self::Css => css(line),
            Self::Dts => dts(line),
            Self::Golang => golang(line),
            Self::Html => html(line),
            Self::Java => java(line),
            Self::Markdown => markdown(line),
            Self::Objc => objc(line),
            Self::Perl => perl(line),
            Self::Php => php(line),
            Self::Python => python(line),
            Self::Ruby => ruby(line),
            Self::Rust => rust(line),
        }
    }
}

/// The bytes a heading rule sees: the line without its LF and without one
/// CR before it.
pub(crate) fn body(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// The part of a selected heading that a hunk header shows: at most 80
/// bytes, without trailing blanks, ending before the first byte sequence
/// that is not a UTF-8 scalar value. U+FFFE and U+FFFF also end the text.
pub(crate) fn clip(text: &[u8]) -> &[u8] {
    let text = &text[..text.len().min(80)];
    let end = text
        .iter()
        .rposition(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        .map_or(0, |last| last + 1);
    let text = &text[..end];
    let mut at = 0;
    while at < text.len() {
        match scalar_len(&text[at..]) {
            Some(len) => at += len,
            None => break,
        }
    }
    &text[..at]
}

/// The length of the well-formed UTF-8 sequence that starts `text`.
fn scalar_len(text: &[u8]) -> Option<usize> {
    let continuation = |index: usize, low: u8, high: u8| {
        text.get(index)
            .is_some_and(|byte| (low..=high).contains(byte))
    };
    let len = match *text.first()? {
        0x00..=0x7f => 1,
        0xc2..=0xdf if continuation(1, 0x80, 0xbf) => 2,
        0xe0 if continuation(1, 0xa0, 0xbf) && continuation(2, 0x80, 0xbf) => 3,
        0xed if continuation(1, 0x80, 0x9f) && continuation(2, 0x80, 0xbf) => 3,
        0xef if text.get(1) == Some(&0xbf) && continuation(2, 0xbe, 0xbf) => return None,
        0xe1..=0xec | 0xee..=0xef if continuation(1, 0x80, 0xbf) && continuation(2, 0x80, 0xbf) => {
            3
        }
        0xf0 if continuation(1, 0x90, 0xbf) => 4,
        0xf1..=0xf3 if continuation(1, 0x80, 0xbf) => 4,
        0xf4 if continuation(1, 0x80, 0x8f) => 4,
        _ => return None,
    };
    (len < 4 || (continuation(2, 0x80, 0xbf) && continuation(3, 0x80, 0xbf))).then_some(len)
}

fn blank(byte: u8) -> bool {
    byte == b' ' || byte == b'\t'
}

/// The C locale's `space` class.
fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t'..=b'\r')
}

fn ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Drop the longest prefix whose bytes all satisfy `class`.
fn skip(text: &[u8], class: impl Fn(u8) -> bool) -> &[u8] {
    let len = text.iter().take_while(|&&byte| class(byte)).count();
    &text[len..]
}

/// Drop a non-empty prefix whose bytes all satisfy `class`.
fn some(text: &[u8], class: impl Fn(u8) -> bool) -> Option<&[u8]> {
    let rest = skip(text, class);
    (rest.len() < text.len()).then_some(rest)
}

/// Drop the first of `words` that starts `text`. List a word before any
/// of its own prefixes.
fn any<'a>(text: &'a [u8], words: &[&[u8]]) -> Option<&'a [u8]> {
    words.iter().find_map(|word| text.strip_prefix(*word))
}

fn starts(text: &[u8], class: impl Fn(u8) -> bool) -> bool {
    text.first().is_some_and(|&byte| class(byte))
}

/// A C-like function header: one or more type words, each followed by
/// blanks, then a name and `(`. A `;` after the parenthesis makes it a
/// statement. `first` and `part` are the type words' byte classes.
fn function(text: &[u8], first: fn(u8) -> bool, part: fn(u8) -> bool) -> bool {
    let Some(open) = text.iter().position(|&byte| byte == b'(') else {
        return false;
    };
    if text[open..].contains(&b';') {
        return false;
    }
    let head = &text[..open];
    let head = &head[..head.len() - head.iter().rev().take_while(|&&byte| blank(byte)).count()];
    let Some(name) = head.iter().rposition(|&byte| blank(byte)) else {
        return false;
    };
    if !starts(&head[name + 1..], ident_start) || !head[name + 1..].iter().all(|&byte| ident(byte))
    {
        return false;
    }
    let mut words = &head[..=name];
    while !words.is_empty() {
        if !starts(words, first) {
            return false;
        }
        match some(skip(&words[1..], part), blank) {
            Some(rest) => words = rest,
            None => return false,
        }
    }
    true
}

/// Any line that starts with an identifier or a `::` qualified one,
/// except a lone label such as `out:`, `default:` or `public:` (a comment
/// may follow it).
fn cpp(line: &[u8]) -> Option<&[u8]> {
    let global = line.strip_prefix(b"::").map(|rest| skip(rest, space));
    if !starts(global.unwrap_or(line), ident_start) {
        return None;
    }
    if let Some(after) = skip(line, ident).strip_prefix(b":") {
        let after = skip(after, space);
        if after.is_empty() || after.starts_with(b"//") || after.starts_with(b"/*") {
            return None;
        }
    }
    Some(line)
}

/// A node line: the root `/ {`, or a name or `&reference`. Property
/// assignments and statements (`=` or `;` anywhere) are not headings.
fn dts(line: &[u8]) -> Option<&[u8]> {
    if line.iter().any(|byte| matches!(byte, b';' | b'=')) {
        return None;
    }
    let text = skip(line, blank);
    let node = match text.strip_prefix(b"/") {
        Some(root) => skip(root, blank).starts_with(b"{"),
        None => starts(text.strip_prefix(b"&").unwrap_or(text), ident_start),
    };
    node.then_some(text)
}

/// An item declaration: optional `pub` or `pub(...)`, at most one of
/// `async`, `const`, `unsafe` or `extern "abi"`, then an item keyword that
/// a blank or `<` follows. A `;` after the keyword makes it a statement.
fn rust(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let mut rest = text;
    if let Some(after) = rest.strip_prefix(b"pub") {
        let after = match after.strip_prefix(b"(") {
            Some(scope) => {
                some(scope, |byte| byte != b')').and_then(|scope| scope.strip_prefix(b")"))
            }
            None => Some(after),
        };
        if let Some(after) = after.and_then(|after| some(after, blank)) {
            rest = after;
        }
    }
    let qualifier = match any(rest, &[b"async", b"const", b"unsafe"]) {
        Some(after) => Some(after),
        None => rest
            .strip_prefix(b"extern")
            .and_then(|after| some(after, blank))
            .and_then(|after| after.strip_prefix(b"\""))
            .and_then(|abi| some(abi, |byte| byte != b'"'))
            .and_then(|after| after.strip_prefix(b"\"")),
    };
    if let Some(after) = qualifier.and_then(|after| some(after, blank)) {
        rest = after;
    }
    let item = any(
        rest,
        &[
            b"struct",
            b"enum",
            b"union",
            b"mod",
            b"trait",
            b"fn",
            b"impl",
            b"macro_rules!",
        ],
    )?;
    (starts(item, |byte| blank(byte) || byte == b'<') && !item.contains(&b';')).then_some(text)
}

/// `name()` or `function name`, indented or not. The keyword form needs
/// the parentheses or a blank after the name.
fn bash(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let name = |text| starts(text, ident_start).then(|| skip(text, ident));
    let parens = |text| {
        skip(text, blank)
            .strip_prefix(b"(")
            .is_some_and(|inner| skip(inner, blank).starts_with(b")"))
    };
    let keyword = text
        .strip_prefix(b"function")
        .and_then(|after| some(after, blank))
        .and_then(name)
        .is_some_and(|after| starts(after, blank) || parens(after));
    (keyword || name(text).is_some_and(parens)).then_some(text)
}

/// An unindented selector or at-rule line. A line that ends in `:` or `;`
/// is a declaration.
fn css(line: &[u8]) -> Option<&[u8]> {
    let end = line.len() - line.iter().rev().take_while(|&&byte| space(byte)).count();
    if matches!(line[..end].last(), Some(b':' | b';')) {
        return None;
    }
    let name = match line.first() {
        Some(b':' | b'[' | b'@' | b'.' | b'#') => &line[1..],
        _ => line,
    };
    starts(name, ident).then_some(line)
}

/// A `func` line, or a `type` line up to its last `struct` or `interface`
/// and the brace that opens it.
fn golang(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    if text.starts_with(b"func") {
        return Some(text);
    }
    let body = some(text.strip_prefix(b"type")?, blank)?;
    let offset = text.len() - body.len();
    let end = (0..body.len())
        .rev()
        .find_map(|at| any(&body[at..], &[b"struct", b"interface"]))
        .map(|after| text.len() - after.len())?;
    debug_assert!(end > offset);
    let brace = skip(&text[end..], blank);
    Some(match brace.strip_prefix(b"{") {
        Some(after) => &text[..text.len() - after.len()],
        None => &text[..end],
    })
}

/// An opening `<h1>` to `<h6>` tag, with or without attributes.
fn html(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let tag = any(text, &[b"<h", b"<H"])?;
    let rest = match tag {
        [b'1'..=b'6', rest @ ..] => rest,
        _ => return None,
    };
    (rest.starts_with(b">") || (starts(rest, blank) && rest.contains(&b'>'))).then_some(text)
}

/// An ATX heading of level one to six, indented by at most three spaces.
fn markdown(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, |byte| byte == b' ');
    let title = skip(text, |byte| byte == b'#');
    let level = text.len() - title.len();
    (line.len() - text.len() <= 3 && (1..=6).contains(&level) && starts(title, blank))
        .then_some(line)
}

/// `package`, a named `sub`, a special block such as `BEGIN`, or a POD
/// `=head` line. Nothing here may be indented. A `sub` with a prototype
/// shows only the prototype, and a special block only its name.
fn perl(line: &[u8]) -> Option<&[u8]> {
    if line.starts_with(b"package ") {
        return Some(line);
    }
    if let [b'=', b'h', b'e', b'a', b'd', b'0'..=b'9', b' ', ..] = line {
        return Some(line);
    }
    // What may follow a declaration: an opening brace, then a comment.
    let opens = |rest: &[u8]| {
        let rest = skip(rest, blank);
        let rest = skip(rest.strip_prefix(b"{").unwrap_or(rest), blank);
        rest.is_empty() || rest.starts_with(b"#")
    };
    let blocks: [&[u8]; 7] = [
        b"BEGIN",
        b"END",
        b"INIT",
        b"CHECK",
        b"UNITCHECK",
        b"AUTOLOAD",
        b"DESTROY",
    ];
    for block in blocks {
        if line.strip_prefix(block).is_some_and(opens) {
            return Some(&line[..block.len()]);
        }
    }
    let name = line.strip_prefix(b"sub ")?;
    let rest = some(name, |byte| ident(byte) || byte == b'\'' || byte == b':')?;
    fn attributes(rest: &[u8]) -> &[u8] {
        skip(rest, |byte| byte != b';' && byte != b'#')
    }
    let declared = || {
        let rest = skip(rest, blank);
        let (prototype, rest) = match rest.strip_prefix(b"(") {
            Some(inner) => {
                let close = inner.iter().position(|&byte| byte == b')')?;
                (Some(&rest[..close + 2]), &inner[close + 1..])
            }
            None => (None, rest),
        };
        let rest = skip(rest, blank);
        let rest = rest.strip_prefix(b":").map_or(rest, attributes);
        opens(rest).then_some(prototype.unwrap_or(line))
    };
    // Otherwise a colon inside the name may start the attributes instead.
    let split = || {
        let inner = &name[1..name.len() - rest.len()];
        (inner.contains(&b':') && opens(attributes(rest))).then_some(line)
    };
    declared().or_else(split)
}

/// A `function` after any run of visibility and binding modifiers, or a
/// `class` (optionally `final` or `abstract`), `enum`, `interface` or
/// `trait`.
fn php(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let mut rest = text;
    while let Some(after) = any(
        rest,
        &[
            b"public",
            b"private",
            b"protected",
            b"static",
            b"final",
            b"abstract",
        ],
    )
    .and_then(|after| some(after, blank))
    {
        rest = after;
    }
    if rest.starts_with(b"function") {
        return Some(text);
    }
    let class = any(text, &[b"final", b"abstract"])
        .and_then(|after| some(after, blank))
        .unwrap_or(text);
    (class.starts_with(b"class") || any(text, &[b"enum", b"interface", b"trait"]).is_some())
        .then_some(text)
}

/// `class`, `def` or `async def`, followed by a blank.
fn python(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let def = text
        .strip_prefix(b"async")
        .and_then(|after| some(after, blank))
        .unwrap_or(text);
    let after = text
        .strip_prefix(b"class")
        .or_else(|| def.strip_prefix(b"def"))?;
    starts(after, blank).then_some(text)
}

/// `class`, `module` or `def`, followed by a blank.
fn ruby(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let after = any(text, &[b"class", b"module", b"def"])?;
    starts(after, blank).then_some(text)
}

/// A `class`, `enum`, `interface` or `record` after lowercase modifiers,
/// or a method header. A line that starts like a statement is neither.
fn java(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let statements: [&[u8]; 10] = [
        b"catch",
        b"do",
        b"for",
        b"if",
        b"instanceof",
        b"new",
        b"return",
        b"switch",
        b"throw",
        b"while",
    ];
    if any(text, &statements).is_some() {
        return None;
    }
    let mut rest = text;
    loop {
        let kind = any(rest, &[b"class", b"enum", b"interface", b"record"]);
        if kind.is_some_and(|after| starts(after, blank)) {
            return Some(text);
        }
        let modifier = some(rest, |byte| byte.is_ascii_lowercase() || byte == b'-');
        match modifier.and_then(|after| some(after, blank)) {
            Some(next) => rest = next,
            None => break,
        }
    }
    let first = |byte: u8| ident_start(byte) || matches!(byte, b'<' | b'>' | b'&');
    let part = |byte: u8| {
        ident(byte) || matches!(byte, b'[' | b']' | b'?' | b'&' | b'<' | b'>' | b'.' | b',')
    };
    function(text, first, part).then_some(text)
}

/// A method (`-` or `+`, a parenthesized type, a name), a C function
/// header, or an unindented `@implementation`, `@interface` or
/// `@protocol`. A line that starts like a statement is none of these.
fn objc(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let statements: [&[u8]; 7] = [
        b"do", b"else", b"for", b"if", b"return", b"switch", b"while",
    ];
    if any(text, &statements).is_some() {
        return None;
    }
    if let [b'-' | b'+', rest @ ..] = text {
        let method = skip(rest, blank)
            .strip_prefix(b"(")
            .map(|kind| skip(kind, blank))
            .filter(|kind| starts(kind, ident_start))
            .map(|kind| skip(kind, |byte| ident(byte) || blank(byte) || byte == b'*'))
            .and_then(|kind| kind.strip_prefix(b")"))
            .is_some_and(|name| starts(skip(name, blank), ident_start));
        if method {
            return Some(text);
        }
    }
    if function(text, ident_start, ident) {
        return Some(text);
    }
    any(line, &[b"@implementation", b"@interface", b"@protocol"])
        .is_some_and(|after| starts(after, blank))
        .then_some(line)
}

#[cfg(test)]
mod tests {
    use super::{Builtin, body, clip};

    /// One probe per line: the candidate line, then a tab and the heading
    /// when Git selects it. `\\`, `\t`, `\r`, `\s` (a space) and `\xNN` are
    /// escapes, which keep the files ASCII and free of trailing blanks.
    const CORPUS: [(&str, &str); 14] = [
        ("bash", include_str!("funcname_corpus/bash.txt")),
        ("cpp", include_str!("funcname_corpus/cpp.txt")),
        ("css", include_str!("funcname_corpus/css.txt")),
        ("dts", include_str!("funcname_corpus/dts.txt")),
        ("golang", include_str!("funcname_corpus/golang.txt")),
        ("html", include_str!("funcname_corpus/html.txt")),
        ("java", include_str!("funcname_corpus/java.txt")),
        ("markdown", include_str!("funcname_corpus/markdown.txt")),
        ("objc", include_str!("funcname_corpus/objc.txt")),
        ("perl", include_str!("funcname_corpus/perl.txt")),
        ("php", include_str!("funcname_corpus/php.txt")),
        ("python", include_str!("funcname_corpus/python.txt")),
        ("ruby", include_str!("funcname_corpus/ruby.txt")),
        ("rust", include_str!("funcname_corpus/rust.txt")),
    ];

    fn unescape(text: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut rest = text.as_bytes();
        while let [first, tail @ ..] = rest {
            rest = tail;
            if *first != b'\\' {
                bytes.push(*first);
                continue;
            }
            let (byte, tail) = match rest {
                [b'\\', tail @ ..] => (b'\\', tail),
                [b't', tail @ ..] => (b'\t', tail),
                [b'r', tail @ ..] => (b'\r', tail),
                [b's', tail @ ..] => (b' ', tail),
                [b'x', high, low, tail @ ..] => {
                    let digit = |byte: &u8| match byte {
                        b'0'..=b'9' => byte - b'0',
                        b'a'..=b'f' => byte - b'a' + 10,
                        _ => panic!("bad escape in {text:?}"),
                    };
                    (digit(high) << 4 | digit(low), tail)
                }
                _ => panic!("bad escape in {text:?}"),
            };
            bytes.push(byte);
            rest = tail;
        }
        bytes
    }

    #[test]
    fn matchers_agree_with_the_recorded_oracle() {
        let mut selected = 0;
        for (name, corpus) in CORPUS {
            let Some(language) = Builtin::named(name.as_bytes()) else {
                panic!("{name} is not built in");
            };
            for row in corpus.lines() {
                let (candidate, expected) = match row.split_once('\t') {
                    Some((candidate, heading)) => (candidate, Some(unescape(heading))),
                    None => (row, None),
                };
                let mut line = unescape(candidate);
                line.push(b'\n');
                let heading = language.select(body(&line)).map(clip);
                assert_eq!(
                    heading.map(<[u8]>::to_vec),
                    expected,
                    "{name}: {candidate:?}"
                );
                selected += usize::from(heading.is_some());
            }
        }
        // Guard against an empty or one-sided corpus.
        assert!(selected > 1000, "{selected}");
    }

    #[test]
    fn names_are_exact() {
        assert_eq!(Builtin::named(b"cpp"), Some(Builtin::Cpp));
        assert_eq!(Builtin::named(b"dts"), Some(Builtin::Dts));
        assert_eq!(Builtin::named(b"rust"), Some(Builtin::Rust));
        for name in [
            &b"CPP"[..],
            b"Rust",
            b"c",
            b"cpp ",
            b"",
            b"csharp",
            b"default",
        ] {
            assert_eq!(Builtin::named(name), None, "{name:?}");
        }
    }

    #[test]
    fn body_drops_the_terminator_and_one_carriage_return() {
        assert_eq!(body(b"text\n"), b"text");
        assert_eq!(body(b"text\r\n"), b"text");
        assert_eq!(body(b"text\r\r\n"), b"text\r");
        assert_eq!(body(b"text"), b"text");
        assert_eq!(body(b"\n"), b"");
    }

    #[test]
    fn clip_bounds_trims_and_stops_at_malformed_text() {
        let long = [b'a'; 100];
        assert_eq!(clip(&long), &long[..80]);
        // The cut comes first, so blanks before it are trimmed.
        let mut spaced = [b' '; 100];
        spaced[..70].fill(b'a');
        spaced[90] = b'b';
        assert_eq!(clip(&spaced), &spaced[..70]);
        assert_eq!(clip(b"name \t\r\n \r"), b"name");
        assert_eq!(clip(b"name\x0b"), b"name\x0b");
        assert_eq!(clip(b"name\x0c "), b"name\x0c");
        assert_eq!(clip(b" \t"), b"");
        // A sequence that the cut splits is malformed.
        let mut split = [b'a'; 79].to_vec();
        split.extend_from_slice("\u{e9}".as_bytes());
        assert_eq!(clip(&split), &split[..79]);
        split.remove(0);
        assert_eq!(clip(&split), &split[..]);
        for (text, kept) in [
            (&b"ok\xe9 tail"[..], 2),
            (b"ok\xc3\xa9 tail", 9),
            (b"ok\xc0\xaf", 2),
            (b"ok\xe0\x80\xaf", 2),
            (b"ok\xed\xa0\x80", 2),
            (b"ok\xf4\x90\x80\x80", 2),
            (b"ok\xf8\x88\x80\x80\x80", 2),
            (b"ok\xf0\x9f\x98", 2),
            (b"ok\xef\xbf\xbe", 2),
            (b"ok\xef\xbf\xbf", 2),
            (b"ok\xef\xbf\xbd", 5),
            (b"ok\xef\xb7\x90", 5),
            (b"ok\xf0\x9f\xbf\xbe", 6),
            (b"ok\xf4\x8f\xbf\xbf", 6),
            (b"ok\xf0\x9f\x98\x80", 6),
        ] {
            assert_eq!(clip(text), &text[..kept], "{text:?}");
        }
    }

    #[test]
    fn headings_keep_only_the_named_part() {
        let pick = |name: &[u8], line: &'static [u8]| {
            Builtin::named(name).and_then(|language| language.select(line))
        };
        assert_eq!(pick(b"cpp", b"out:"), None);
        assert_eq!(pick(b"cpp", b"out: x"), Some(&b"out: x"[..]));
        assert_eq!(pick(b"dts", b"\t&uart0 {"), Some(&b"&uart0 {"[..]));
        assert_eq!(pick(b"dts", b"\treg = <0>;"), None);
        assert_eq!(
            pick(b"rust", b"    pub(crate) fn f() {"),
            Some(&b"pub(crate) fn f() {"[..])
        );
        assert_eq!(pick(b"rust", b"fn f();"), None);
        assert_eq!(pick(b"perl", b"sub name($$) {"), Some(&b"($$)"[..]));
        assert_eq!(pick(b"perl", b"BEGIN {"), Some(&b"BEGIN"[..]));
        assert_eq!(
            pick(b"golang", b"type T struct { // note"),
            Some(&b"type T struct {"[..])
        );
        assert_eq!(pick(b"markdown", b"  ## Title"), Some(&b"  ## Title"[..]));
    }
}
