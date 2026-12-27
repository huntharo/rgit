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
    Ada,
    Bash,
    Bibtex,
    Cpp,
    Csharp,
    Css,
    Dts,
    Elixir,
    Fortran,
    Fountain,
    Golang,
    Html,
    Java,
    Kotlin,
    Markdown,
    Matlab,
    Objc,
    Pascal,
    Perl,
    Php,
    Python,
    Ruby,
    Rust,
    Scheme,
    Swift,
    Tex,
}

impl Builtin {
    /// Driver names are case-sensitive.
    pub(crate) fn named(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"ada" => Self::Ada,
            b"bash" => Self::Bash,
            b"bibtex" => Self::Bibtex,
            b"cpp" => Self::Cpp,
            b"csharp" => Self::Csharp,
            b"css" => Self::Css,
            b"dts" => Self::Dts,
            b"elixir" => Self::Elixir,
            b"fortran" => Self::Fortran,
            b"fountain" => Self::Fountain,
            b"golang" => Self::Golang,
            b"html" => Self::Html,
            b"java" => Self::Java,
            b"kotlin" => Self::Kotlin,
            b"markdown" => Self::Markdown,
            b"matlab" => Self::Matlab,
            b"objc" => Self::Objc,
            b"pascal" => Self::Pascal,
            b"perl" => Self::Perl,
            b"php" => Self::Php,
            b"python" => Self::Python,
            b"ruby" => Self::Ruby,
            b"rust" => Self::Rust,
            b"scheme" => Self::Scheme,
            b"swift" => Self::Swift,
            b"tex" => Self::Tex,
            _ => return None,
        })
    }

    /// Return the heading text when `line` starts a section. The text may
    /// be empty. `line` carries no terminator (see [`body`]).
    pub(crate) fn select(self, line: &[u8]) -> Option<&[u8]> {
        match self {
            Self::Ada => ada(line),
            Self::Bash => bash(line),
            Self::Bibtex => bibtex(line),
            Self::Cpp => cpp(line),
            Self::Csharp => csharp(line),
            Self::Css => css(line),
            Self::Dts => dts(line),
            Self::Elixir => elixir(line),
            Self::Fortran => fortran(line),
            Self::Fountain => fountain(line),
            Self::Golang => golang(line),
            Self::Html => html(line),
            Self::Java => java(line),
            Self::Kotlin => kotlin(line),
            Self::Markdown => markdown(line),
            Self::Matlab => matlab(line),
            Self::Objc => objc(line),
            Self::Pascal => pascal(line),
            Self::Perl => perl(line),
            Self::Php => php(line),
            Self::Python => python(line),
            Self::Ruby => ruby(line),
            Self::Rust => rust(line),
            Self::Scheme => scheme(line),
            Self::Swift => swift(line),
            Self::Tex => tex(line),
        }
    }
}

/// The bytes a heading rule sees: the line without its LF and without one
/// CR before it.
pub(crate) fn body(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// The text that a hunk header shows for a selected heading: at most 80
/// bytes, without trailing blanks, ending before the first byte sequence
/// that is not a UTF-8 scalar value. U+FFFE and U+FFFF also end the text.
/// `None` means that the cut and the trim left nothing, so the header
/// has no separating space either. Malformed text can still leave the
/// space with nothing after it.
pub(crate) fn clip(text: &[u8]) -> Option<&[u8]> {
    let text = &text[..text.len().min(80)];
    let end = text
        .iter()
        .rposition(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))?;
    let text = &text[..=end];
    let mut at = 0;
    while at < text.len() {
        match scalar_len(&text[at..]) {
            Some(len) => at += len,
            None => break,
        }
    }
    Some(&text[..at])
}

/// The length of the well-formed UTF-8 sequence that starts `text`.
pub(super) fn scalar_len(text: &[u8]) -> Option<usize> {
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

/// A type or `namespace` declaration, a method header, or a member
/// declaration without an initializer. A statement keyword that stands
/// alone anywhere in the line rules all of them out.
fn csharp(line: &[u8]) -> Option<&[u8]> {
    let statements: [&[u8]; 16] = [
        b"case", b"catch", b"default", b"do", b"else", b"fixed", b"for", b"foreach", b"if",
        b"lock", b"new", b"return", b"switch", b"throw", b"using", b"while",
    ];
    // Standing alone means a blank or the line start before the keyword,
    // and a blank, `(` or the line end after it.
    let alone = |rest: &[u8]| {
        statements.iter().any(|keyword| {
            rest.strip_prefix(*keyword).is_some_and(|after| {
                after
                    .first()
                    .is_none_or(|&byte| blank(byte) || byte == b'(')
            })
        })
    };
    let starts_word = |at: usize| at == 0 || blank(line[at - 1]);
    if (0..line.len()).any(|at| starts_word(at) && alone(&line[at..])) {
        return None;
    }
    let text = skip(line, blank);
    let mut rest = text;
    while let Some(after) = any(
        rest,
        &[
            b"static",
            b"public",
            b"internal",
            b"private",
            b"protected",
            b"sealed",
            b"unsafe",
            b"abstract",
            b"partial",
        ],
    )
    .and_then(|after| some(after, blank))
    {
        rest = after;
    }
    let kind = any(
        rest,
        &[b"class", b"enum", b"interface", b"struct", b"record"],
    )
    .or_else(|| text.strip_prefix(b"namespace"));
    if kind.is_some_and(|after| starts(after, blank)) {
        return Some(text);
    }

    // Type words and the member name share one shape: name bytes with
    // `<...>` argument lists inside, and blanks between the words. The
    // lists may hold blanks, so several readings of a line are followed
    // at once. A set bit means some reading is in that position:
    const START: u8 = 1; // before the first word
    const FIRST: u8 = 1 << 1; // in the first word, where it may end
    const FIRST_OPEN: u8 = 1 << 2; // after its `<`
    const FIRST_LIST: u8 = 1 << 3; // in its argument list
    const GAP: u8 = 1 << 4; // in the blanks after the first word
    const LATER: u8 = 1 << 5; // in a later word, where it may end
    const LATER_OPEN: u8 = 1 << 6;
    const LATER_LIST: u8 = 1 << 7;
    let named = |byte: u8| ident(byte) || matches!(byte, b'[' | b']' | b'@' | b'.');
    let listed = |byte: u8| {
        ident(byte) || blank(byte) || matches!(byte, b'[' | b']' | b'@' | b',' | b'<' | b'>')
    };
    let last = |bytes: &[u8]| text.iter().rposition(|byte| bytes.contains(byte));
    // A method's `(` comes after every `;`. A member's name ends after
    // every byte that an initializer, a base list or a call would hold.
    let (statement, initializer) = (last(b";"), last(b";=:,()"));
    let past = |at: usize, index: Option<usize>| index.is_none_or(|index| at > index);
    let mut states = START;
    // Blanks after a later word, which may be the member name.
    let mut spaced = false;
    for (at, &byte) in text.iter().enumerate() {
        let on = |mask: u8| states & mask != 0;
        if byte == b'(' && (on(LATER) || spaced) && past(at, statement) {
            return Some(text);
        }
        let mut next = 0;
        let mut later = false;
        if named(byte) {
            if on(START | FIRST) {
                next |= FIRST;
            }
            if on(GAP | LATER) || spaced {
                next |= LATER;
            }
        }
        if byte == b'<' {
            if on(FIRST) {
                next |= FIRST_OPEN;
            }
            if on(LATER) {
                next |= LATER_OPEN;
            }
        }
        if blank(byte) {
            if on(FIRST | GAP) {
                next |= GAP;
            }
            later = on(LATER) || spaced;
        }
        if listed(byte) {
            if on(FIRST_OPEN | FIRST_LIST) {
                next |= FIRST_LIST;
            }
            if on(LATER_OPEN | LATER_LIST) {
                next |= LATER_LIST;
            }
        }
        if byte == b'>' {
            if on(FIRST_LIST) {
                next |= FIRST;
            }
            if on(LATER_LIST) {
                next |= LATER;
            }
        }
        // A later word that may end here names a member.
        if next & LATER != 0 && past(at + 1, initializer) {
            return Some(text);
        }
        if next == 0 && !later {
            return None;
        }
        states = next;
        spaced = later;
    }
    None
}

/// A `fun`, `class` or `interface` after any lowercase modifiers.
fn kotlin(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let mut rest = text;
    loop {
        let kind = any(rest, &[b"fun", b"class", b"interface"]);
        if kind.is_some_and(|after| starts(after, blank)) {
            return Some(text);
        }
        rest = some(some(rest, |byte| byte.is_ascii_lowercase())?, blank)?;
    }
}

/// A declaration keyword after any `@attribute` words, each with an
/// optional argument list, and then any lowercase modifiers.
fn swift(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let kinds: [&[u8]; 10] = [
        b"actor",
        b"class",
        b"deinit",
        b"enum",
        b"extension",
        b"func",
        b"init",
        b"protocol",
        b"struct",
        b"subscript",
    ];
    let follows = |byte: u8| blank(byte) || matches!(byte, b'!' | b'(' | b'<' | b'?');
    fn attribute(rest: &[u8]) -> Option<&[u8]> {
        let name = rest
            .strip_prefix(b"@")
            .filter(|name| starts(name, ident_start))?;
        let after = skip(name, ident);
        let arguments = after
            .strip_prefix(b"(")
            .map(|inner| skip(inner, |byte| byte != b'(' && byte != b')'))
            .and_then(|inner| inner.strip_prefix(b")"));
        some(arguments.unwrap_or(after), blank)
    }
    let mut rest = text;
    while let Some(after) = attribute(rest) {
        rest = after;
    }
    loop {
        if any(rest, &kinds).is_some_and(|after| starts(after, follows)) {
            return Some(text);
        }
        rest = some(some(rest, |byte| byte.is_ascii_lowercase())?, blank)?;
    }
}

/// A `def` form or a `test`, followed by a blank.
fn elixir(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let forms: [&[u8]; 7] = [
        b"defmacro",
        b"defmodule",
        b"defimpl",
        b"defprotocol",
        b"defp",
        b"def",
        b"test",
    ];
    let after = any(text, &forms)?;
    starts(after, blank).then_some(text)
}

/// An unindented sectioning command: `\part`, `\chapter`, or `\section`
/// under any number of `sub` prefixes, then an optional `*` and `{`.
fn tex(line: &[u8]) -> Option<&[u8]> {
    let command = line.strip_prefix(b"\\")?;
    let mut section = command;
    while let Some(deeper) = section.strip_prefix(b"sub") {
        section = deeper;
    }
    let after = section
        .strip_prefix(b"section")
        .or_else(|| any(command, &[b"chapter", b"part"]))?;
    let after = after.strip_prefix(b"*").unwrap_or(after);
    after.starts_with(b"{").then_some(line)
}

/// A `classdef` or `function` line, or an unindented cell title (`%%`,
/// `%%%` or `##`). White space must follow each of them.
fn matlab(line: &[u8]) -> Option<&[u8]> {
    let spaced = |after: &[u8]| starts(after, space);
    if any(line, &[b"%%%", b"%%", b"##"]).is_some_and(spaced) {
        return Some(line);
    }
    let text = skip(line, space);
    any(text, &[b"classdef", b"function"])
        .is_some_and(spaced)
        .then_some(text)
}

/// A forced scene heading (`.` before anything but another `.`), or a
/// scene keyword before `.` or a space. Letter case does not matter.
fn fountain(line: &[u8]) -> Option<&[u8]> {
    if let [b'.', next, ..] = line
        && *next != b'.'
    {
        return Some(line);
    }
    let keywords: [&[u8]; 5] = [b"int/ext", b"int", b"ext", b"est", b"i/e"];
    keywords
        .iter()
        .any(|keyword| {
            line.split_at_checked(keyword.len())
                .is_some_and(|(head, tail)| {
                    head.eq_ignore_ascii_case(keyword) && matches!(tail.first(), Some(b'.' | b' '))
                })
        })
        .then_some(line)
}

/// The first entry opener in the line: `@` and the letters of the entry
/// type, an optional `{` between optional blanks, then the citation key.
/// Only that much of the line is the heading.
fn bibtex(line: &[u8]) -> Option<&[u8]> {
    let opener = line
        .windows(2)
        .position(|pair| pair[0] == b'@' && pair[1].is_ascii_alphabetic())?;
    let key = |byte: u8| {
        !blank(byte)
            && !matches!(
                byte,
                b'"' | b'#' | b'%' | b'\'' | b',' | b'@' | b'\\' | b'{' | b'}' | b'~'
            )
    };
    let text = &line[opener..];
    let rest = skip(&text[1..], |byte| byte.is_ascii_alphabetic());
    let rest = skip(rest, blank);
    let rest = skip(rest.strip_prefix(b"{").unwrap_or(rest), blank);
    let rest = skip(rest, key);
    Some(&text[..text.len() - rest.len()])
}

/// Any form that opens in the first column, a `(def...` form (in either
/// letter case) indented by one or two spaces, or at any depth a
/// definition or module form whose name ends at a separator.
fn scheme(line: &[u8]) -> Option<&[u8]> {
    if line.starts_with(b"(") {
        return Some(line);
    }
    let text = skip(line, blank);
    let form = text.strip_prefix(b"(")?;
    let indent = &line[..line.len() - text.len()];
    let shallow = indent.len() <= 2 && !indent.contains(&b'\t');
    if shallow
        && form
            .get(..3)
            .is_some_and(|head| head.eq_ignore_ascii_case(b"def"))
    {
        return Some(text);
    }
    let kinds: [&[u8]; 8] = [
        b"struct", b"syntax", b"class", b"method", b"rules", b"record", b"proto", b"alias",
    ];
    let definition = form.strip_prefix(b"define").or_else(|| {
        let after = form.strip_prefix(b"def")?;
        Some(any(after, &kinds).unwrap_or(after))
    });
    let module = any(form, &[b"library", b"module", b"struct", b"class"]);
    let ends = |after: Option<&[u8]>, separators: &[u8]| {
        after.is_some_and(|after| starts(after, |byte| blank(byte) || separators.contains(&byte)))
    };
    (ends(definition, b"-*/") || ends(module, b"*+")).then_some(text)
}

/// Drop `word` from the start of `text`, in either letter case.
fn word<'a>(text: &'a [u8], word: &[u8]) -> Option<&'a [u8]> {
    let (head, rest) = text.split_at_checked(word.len())?;
    head.eq_ignore_ascii_case(word).then_some(rest)
}

/// Whether `found` holds at the line start or after any blank.
fn at_a_word(line: &[u8], found: impl Fn(&[u8]) -> bool) -> bool {
    (0..line.len()).any(|at| (at == 0 || blank(line[at - 1])) && found(&line[at..]))
}

/// A subprogram, package, task or protected unit, in either letter case.
/// An instantiation (`is new`), a `renames` and an `is separate` stub
/// are not headings.
fn ada(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    let units: [&[u8]; 5] = [b"procedure", b"function", b"package", b"task", b"protected"];
    let unit = units
        .iter()
        .any(|unit| word(text, unit).is_some_and(|after| starts(after, blank)));
    // Each phrase counts only as whole words.
    let excluded = |rest: &[u8]| {
        let is = word(rest, b"is").and_then(|after| some(after, blank));
        let phrases = [
            is.and_then(|after| word(after, b"new")),
            is.and_then(|after| word(after, b"separate")),
            word(rest, b"renames"),
        ];
        phrases
            .iter()
            .flatten()
            .any(|after| after.first().is_none_or(|&byte| blank(byte)))
    };
    (unit && !at_a_word(line, excluded)).then_some(text)
}

/// A named program unit, in either letter case: `program`, `module` or
/// `block data` (each may follow `end`), or a `subroutine` or `function`
/// after any prefix that holds no quote or comment. Comment lines and
/// `module procedure` statements are not headings.
fn fortran(line: &[u8]) -> Option<&[u8]> {
    let text = skip(line, blank);
    if matches!(line.first(), Some(b'c' | b'C' | b'*')) || text.starts_with(b"!") {
        return None;
    }
    fn spaced(after: &[u8]) -> Option<&[u8]> {
        some(after, blank)
    }
    let named = |after: &[u8]| {
        spaced(after).is_some_and(|name| starts(name, |byte| byte.is_ascii_alphabetic()))
    };
    let procedure = word(text, b"module")
        .and_then(spaced)
        .and_then(|after| word(after, b"procedure"));
    if procedure.is_some_and(|after| starts(after, blank)) {
        return None;
    }
    let unit = word(text, b"end").and_then(spaced).unwrap_or(text);
    let block = word(unit, b"block")
        .and_then(spaced)
        .and_then(|after| word(after, b"data"));
    let units = [word(unit, b"program"), word(unit, b"module"), block];
    if units.iter().flatten().any(|after| named(after)) {
        return Some(text);
    }
    let quiet = text
        .iter()
        .position(|byte| matches!(byte, b'!' | b'\'' | b'"'))
        .unwrap_or(text.len());
    let routine = |rest: &[u8]| {
        [word(rest, b"subroutine"), word(rest, b"function")]
            .iter()
            .flatten()
            .any(|after| named(after))
    };
    (0..quiet)
        .any(|at| (at == 0 || blank(text[at - 1])) && routine(&text[at..]))
        .then_some(text)
}

/// An unindented routine or unit section keyword (a routine may follow
/// `class`), or any line that assigns a `class` or `record` type.
fn pascal(line: &[u8]) -> Option<&[u8]> {
    let routine = line
        .strip_prefix(b"class")
        .and_then(|after| some(after, blank))
        .unwrap_or(line);
    let sections: [&[u8]; 6] = [
        b"constructor",
        b"destructor",
        b"interface",
        b"implementation",
        b"initialization",
        b"finalization",
    ];
    let opens =
        any(routine, &[b"procedure", b"function"]).is_some() || any(line, &sections).is_some();
    let declares = || {
        line.iter().enumerate().any(|(at, &byte)| {
            byte == b'=' && any(skip(&line[at + 1..], blank), &[b"class", b"record"]).is_some()
        })
    };
    (opens || declares()).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::{Builtin, body, clip};

    /// One probe per line: the candidate line, then a tab and the heading
    /// when Git selects it. `\\`, `\t`, `\r`, `\s` (a space) and `\xNN` are
    /// escapes, which keep the files ASCII and free of trailing blanks.
    const CORPUS: [(&str, &str); 26] = [
        ("ada", include_str!("funcname_corpus/ada.txt")),
        ("bash", include_str!("funcname_corpus/bash.txt")),
        ("bibtex", include_str!("funcname_corpus/bibtex.txt")),
        ("cpp", include_str!("funcname_corpus/cpp.txt")),
        ("csharp", include_str!("funcname_corpus/csharp.txt")),
        ("css", include_str!("funcname_corpus/css.txt")),
        ("dts", include_str!("funcname_corpus/dts.txt")),
        ("elixir", include_str!("funcname_corpus/elixir.txt")),
        ("fortran", include_str!("funcname_corpus/fortran.txt")),
        ("fountain", include_str!("funcname_corpus/fountain.txt")),
        ("golang", include_str!("funcname_corpus/golang.txt")),
        ("html", include_str!("funcname_corpus/html.txt")),
        ("java", include_str!("funcname_corpus/java.txt")),
        ("kotlin", include_str!("funcname_corpus/kotlin.txt")),
        ("markdown", include_str!("funcname_corpus/markdown.txt")),
        ("matlab", include_str!("funcname_corpus/matlab.txt")),
        ("objc", include_str!("funcname_corpus/objc.txt")),
        ("pascal", include_str!("funcname_corpus/pascal.txt")),
        ("perl", include_str!("funcname_corpus/perl.txt")),
        ("php", include_str!("funcname_corpus/php.txt")),
        ("python", include_str!("funcname_corpus/python.txt")),
        ("ruby", include_str!("funcname_corpus/ruby.txt")),
        ("rust", include_str!("funcname_corpus/rust.txt")),
        ("scheme", include_str!("funcname_corpus/scheme.txt")),
        ("swift", include_str!("funcname_corpus/swift.txt")),
        ("tex", include_str!("funcname_corpus/tex.txt")),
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
                let heading = language.select(body(&line)).and_then(clip);
                assert_eq!(
                    heading.map(<[u8]>::to_vec),
                    expected,
                    "{name}: {candidate:?}"
                );
                selected += usize::from(heading.is_some());
            }
        }
        // Guard against an empty or one-sided corpus.
        assert!(selected > 2000, "{selected}");
    }

    #[test]
    fn names_are_exact() {
        for (name, _) in CORPUS {
            assert!(Builtin::named(name.as_bytes()).is_some(), "{name}");
            let upper = name.to_ascii_uppercase();
            assert_eq!(Builtin::named(upper.as_bytes()), None, "{upper}");
        }
        assert_eq!(Builtin::named(b"cpp"), Some(Builtin::Cpp));
        for name in [&b"Rust"[..], b"c", b"cpp ", b"", b"default", b"c++"] {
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
        assert_eq!(clip(&long), Some(&long[..80]));
        // The cut comes first, so blanks before it are trimmed.
        let mut spaced = [b' '; 100];
        spaced[..70].fill(b'a');
        spaced[90] = b'b';
        assert_eq!(clip(&spaced), Some(&spaced[..70]));
        assert_eq!(clip(b"name \t\r\n \r"), Some(&b"name"[..]));
        assert_eq!(clip(b"name\x0b"), Some(&b"name\x0b"[..]));
        assert_eq!(clip(b"name\x0c "), Some(&b"name\x0c"[..]));
        // Nothing but blanks shows nothing. Malformed text still counts.
        assert_eq!(clip(b" \t"), None);
        assert_eq!(clip(b""), None);
        assert_eq!(clip(b"\xe9 name"), Some(&b""[..]));
        // A sequence that the cut splits is malformed.
        let mut split = [b'a'; 79].to_vec();
        split.extend_from_slice("\u{e9}".as_bytes());
        assert_eq!(clip(&split), Some(&split[..79]));
        split.remove(0);
        assert_eq!(clip(&split), Some(&split[..]));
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
            assert_eq!(clip(text), Some(&text[..kept]), "{text:?}");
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
        assert_eq!(
            pick(b"bibtex", b"  @book{knuth84, title"),
            Some(&b"@book{knuth84"[..])
        );
        assert_eq!(pick(b"csharp", b"int Count { get; }"), None);
        assert_eq!(pick(b"csharp", b"  int Count"), Some(&b"int Count"[..]));
        assert_eq!(pick(b"fortran", b"C function f(x)"), None);
        assert_eq!(pick(b"ada", b"package P is new Q;"), None);
    }
}
