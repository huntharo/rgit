//! Pretty-format trailer options. Parsing the message and rendering its
//! final paragraph are shared with for-each-ref and interpret-trailers.
use rgit_core::trailers;

// A separator can encode delimiters (%x2c and %x29) or arbitrary bytes.
fn expand(mut value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len());
    while let Some((&byte, rest)) = value.split_first() {
        if let [b'%', code @ (b'n' | b'%'), tail @ ..] = value {
            out.push(if *code == b'n' { b'\n' } else { b'%' });
            value = tail;
        } else if let [b'%', b'x', high, low, tail @ ..] = value
            && let Some(hi) = char::from(*high).to_digit(16)
            && let Some(lo) = char::from(*low).to_digit(16)
        {
            out.push((hi * 16 + lo) as u8);
            value = tail;
        } else {
            out.push(byte);
            value = rest;
        }
    }
    out
}

fn flag(value: Option<&str>) -> Option<bool> {
    match value.map(str::to_ascii_lowercase).as_deref() {
        None | Some("yes" | "on" | "1" | "true") => Some(true),
        Some("no" | "off" | "0" | "false") => Some(false),
        _ => None,
    }
}

/// Leave unrecognized placeholders to the template's literal fallback.
pub(super) fn parse(token: &[u8]) -> Option<(usize, trailers::Display)> {
    let rest = token.strip_prefix(b"(trailers")?;
    let end = rest.iter().position(|&byte| byte == b')')?;
    let length = token.len() - rest.len() + end + 1;
    let mut display = trailers::Display::default();
    if end != 0 {
        let params = std::str::from_utf8(rest[..end].strip_prefix(b":")?).ok()?;
        for part in params.split(',').filter(|part| !part.is_empty()) {
            let (key, value) = part
                .split_once('=')
                .map_or((part, None), |(k, v)| (k, Some(v)));
            match key {
                "only" => display.only = flag(value)?,
                "unfold" => display.unfold = flag(value)?,
                "keyonly" => display.key_only = flag(value)?,
                "valueonly" => display.value_only = flag(value)?,
                "key" => display.keys.push(value?.as_bytes().to_vec()),
                "separator" => display.separator = Some(expand(value?.as_bytes())),
                "key_value_separator" => {
                    display.key_value_separator = Some(expand(value?.as_bytes()))
                }
                _ => return None,
            }
        }
    }
    Some((length, display))
}

/// The raw placeholder preserves an unterminated last line. The shared
/// reference formatter always appends a line ending to the block.
pub(super) fn render(
    message: &[u8],
    config: &trailers::Config,
    options: &trailers::Display,
) -> Vec<u8> {
    let mut bytes = trailers::display(message, config, options);
    if !message.ends_with(b"\n")
        && *options == trailers::Display::default()
        && let Some(raw) = bytes.strip_suffix(b"\n")
        && message.ends_with(raw)
    {
        bytes.pop();
    }
    bytes
}
