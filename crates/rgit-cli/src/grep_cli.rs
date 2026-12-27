//! Preserve the order of grep terms across clap option groups.
use std::ffi::OsString;

use clap::Args;
use rgit_core::grep::Token;

#[derive(Args)]
#[group(skip)]
pub(super) struct Expression {
    #[arg(short = 'o', long)]
    pub only_matching: bool,
    #[arg(long)]
    pub column: bool,
    #[arg(long)]
    pub all_match: bool,
    #[arg(long, num_args = 0, default_missing_value = "")]
    and: Vec<OsString>,
    #[arg(long, num_args = 0, default_missing_value = "")]
    or: Vec<OsString>,
    #[arg(long, num_args = 0, default_missing_value = "")]
    not: Vec<OsString>,
    #[arg(long, hide = true, num_args = 0, default_missing_value = "")]
    open_group: Vec<OsString>,
    #[arg(long, hide = true, num_args = 0, default_missing_value = "")]
    close_group: Vec<OsString>,
}

pub(crate) fn ordered_terms(args: &clap::ArgMatches) -> Vec<Token> {
    let mut terms = Vec::new();
    for (id, token) in [
        ("patterns", Token::Pattern),
        ("and", Token::And),
        ("or", Token::Or),
        ("not", Token::Not),
        ("open_group", Token::Open),
        ("close_group", Token::Close),
    ] {
        if let Some(indices) = args.indices_of(id) {
            terms.extend(indices.map(|idx| (idx, token)));
        }
    }
    terms.sort_unstable_by_key(|&(idx, _)| idx);
    terms.into_iter().map(|(_, t)| t).collect()
}

/// Every LF-separated subpattern is its own term at the same point in
/// the expression. A positional pattern has no -e index.
pub(super) fn expand(patterns: &[Vec<u8>], terms: &[Token]) -> (Vec<Vec<u8>>, Vec<Token>) {
    let mut split = Vec::new();
    let mut tokens = Vec::new();
    let mut input = patterns.iter();
    let positional = (!terms.contains(&Token::Pattern)).then_some(Token::Pattern);
    for term in terms.iter().copied().chain(positional) {
        if term == Token::Pattern
            && let Some(raw) = input.next()
        {
            for sub in raw.split(|&b| b == b'\n') {
                split.push(sub.to_vec());
                tokens.push(Token::Pattern);
            }
        } else {
            tokens.push(term);
        }
    }
    (split, tokens)
}

pub(crate) fn utf8_locale() -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(rgit_core::environment::var_os)
        .find(|value| !value.is_empty())
        .is_some_and(|value| {
            let name = value.to_string_lossy().to_ascii_lowercase();
            name.contains("utf-8") || name.contains("utf8")
        })
}
