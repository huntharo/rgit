use super::*;

fn parse(raw: &str, prefix: &str) -> Result<Pathspec, PathspecError> {
    Pathspec::parse(raw.as_bytes(), prefix.as_bytes(), &Defaults::default())
}

fn error(raw: &str) -> String {
    match parse(raw, "") {
        Ok(spec) => panic!("{raw} parsed as {spec:?}"),
        Err(error) => error.to_string(),
    }
}

fn canonical(raw: &str, prefix: &str) -> String {
    let spec = parse(raw, prefix).unwrap_or_else(|error| panic!("{raw}: {error}"));
    String::from_utf8(spec.canonical()).unwrap_or_default()
}

fn select(specs: &[&str], paths: &[&str]) -> Vec<String> {
    let specs: Vec<Vec<u8>> = specs.iter().map(|s| s.as_bytes().to_vec()).collect();
    let set = Pathspecs::new(&specs).unwrap_or_else(|error| panic!("{specs:?}: {error}"));
    paths
        .iter()
        .filter(|path| set.is_match(path.as_bytes()).unwrap_or(false))
        .map(|path| (*path).to_owned())
        .collect()
}

const TREE: &[&str] = &[
    ".gitattributes",
    "Dir2/Q.TXT",
    "[x]",
    "a.txt",
    "a[b]/k.c",
    "b.c",
    "dir/file",
    "dir/sub/y.txt",
    "dir/sub/z.c",
    "dir/x.txt",
    "star*",
];

#[test]
fn long_magic_partitions_and_refusals_match_c_git_wording() {
    for (raw, magic) in [
        (
            ":(top)a",
            Magic {
                top: true,
                ..Magic::default()
            },
        ),
        (
            ":(literal)a",
            Magic {
                literal: true,
                ..Magic::default()
            },
        ),
        (
            ":(glob)a",
            Magic {
                glob: true,
                ..Magic::default()
            },
        ),
        (
            ":(icase)a",
            Magic {
                icase: true,
                ..Magic::default()
            },
        ),
        (
            ":(exclude)a",
            Magic {
                exclude: true,
                ..Magic::default()
            },
        ),
        (
            ":(top,top)a",
            Magic {
                top: true,
                ..Magic::default()
            },
        ),
        (
            ":(,top,)a",
            Magic {
                top: true,
                ..Magic::default()
            },
        ),
        (":()a", Magic::default()),
        (
            ":/a",
            Magic {
                top: true,
                ..Magic::default()
            },
        ),
        (
            ":!a",
            Magic {
                exclude: true,
                ..Magic::default()
            },
        ),
        (
            ":^a",
            Magic {
                exclude: true,
                ..Magic::default()
            },
        ),
        (
            ":/!a",
            Magic {
                top: true,
                exclude: true,
                ..Magic::default()
            },
        ),
        (
            ":!/:a",
            Magic {
                top: true,
                exclude: true,
                ..Magic::default()
            },
        ),
        ("::a", Magic::default()),
        (":xa", Magic::default()),
    ] {
        let spec = parse(raw, "").unwrap_or_else(|error| panic!("{raw}: {error}"));
        assert_eq!(spec.magic, magic, "{raw}");
    }
    assert_eq!(parse(":xa", "").map(|s| s.pattern), Ok(b"xa".to_vec()));
    assert_eq!(parse("::a", "").map(|s| s.pattern), Ok(b"a".to_vec()));
    assert_eq!(
        error(":(foo)a"),
        "Invalid pathspec magic 'foo' in ':(foo)a'"
    );
    assert_eq!(
        error(":( top )a"),
        "Invalid pathspec magic ' top ' in ':( top )a'"
    );
    assert_eq!(
        error(":(TOP)a"),
        "Invalid pathspec magic 'TOP' in ':(TOP)a'"
    );
    assert_eq!(
        error(":(top"),
        "Missing ')' at the end of pathspec magic in ':(top'"
    );
    assert_eq!(
        error(":(glob,literal)a"),
        ":(glob,literal)a: 'literal' and 'glob' are incompatible"
    );
    assert_eq!(error(":%a"), "Unimplemented pathspec magic '%' in ':%a'");
    assert_eq!(error(":(attr:)"), "attr spec must not be empty");
    assert_eq!(
        error(":(attr:a,attr:b)"),
        "Only one 'attr:' specification is allowed."
    );
    assert_eq!(error(":(attr:a=b=c)"), "cannot use '=' for value matching");
    assert_eq!(error(":(attr:!a=b)"), "invalid attribute name a=b");
    assert_eq!(
        error(":(attr:a=v\\)x)"),
        "cannot use ')' for value matching"
    );
    assert_eq!(error(":(attr:a=v\\)"), "cannot use ')' for value matching");
    assert_eq!(
        error(":(prefix:x)a"),
        "invalid parameter for pathspec magic 'prefix'"
    );
    assert_eq!(
        error(":(prefix:99)a"),
        "invalid parameter for pathspec magic 'prefix'"
    );
}

#[test]
fn every_short_magic_byte_is_partitioned() {
    for byte in 0x20u8..0x7f {
        let raw = [b':', byte, b'z'];
        let result = Pathspec::parse(&raw, b"", &Defaults::default());
        match byte {
            b'/' | b'!' | b'^' | b':' => assert!(result.is_ok(), "{byte}"),
            b'"' | b'#' | b'%' | b'&' | b'\'' | b',' | b'-' | b';' | b'<' | b'=' | b'>' | b'@'
            | b'_' | b'`' | b'~' => assert_eq!(
                result.map_err(|e| e.to_string()),
                Err(format!(
                    "Unimplemented pathspec magic '{}' in ':{}z'",
                    char::from(byte),
                    char::from(byte)
                ))
            ),
            b'(' => {}
            // Windows spells `\` as a directory separator, so `:\z` names `z`.
            b'\\' if cfg!(windows) => assert_eq!(
                result.map(|spec| (spec.magic, spec.pattern)),
                Ok((Magic::default(), b"z".to_vec())),
            ),
            _ => assert_eq!(
                result.map(|spec| (spec.magic, spec.pattern)),
                Ok((Magic::default(), vec![byte, b'z'])),
                "{byte}"
            ),
        }
    }
}

#[test]
fn global_settings_follow_c_git_precedence() {
    let literal = Defaults {
        literal: true,
        ..Defaults::default()
    };
    let spec = Pathspec::parse(b":(glob)*.c", b"", &literal).ok();
    assert_eq!(spec.as_ref().map(|s| s.magic.literal), Some(true));
    assert_eq!(spec.map(|s| s.pattern), Some(b":(glob)*.c".to_vec()));
    let noglob = Defaults {
        noglob: true,
        ..Defaults::default()
    };
    assert_eq!(
        Pathspec::parse(b"*.c", b"", &noglob).map(|s| s.magic.literal),
        Ok(true)
    );
    assert_eq!(
        Pathspec::parse(b":(glob)*.c", b"", &noglob).map(|s| s.magic.literal),
        Ok(false)
    );
    let glob = Defaults {
        glob: true,
        ..Defaults::default()
    };
    assert_eq!(
        Pathspec::parse(b"*.c", b"", &glob).map(|s| s.magic.glob),
        Ok(true)
    );
    assert_eq!(
        Pathspec::parse(
            b"a",
            b"",
            &Defaults {
                glob: true,
                noglob: true,
                ..Defaults::default()
            }
        )
        .map_err(|e| e.to_string()),
        Err("global 'glob' and 'noglob' pathspec settings are incompatible".into())
    );
    assert_eq!(
        Pathspec::parse(b"a", b"", &Defaults { literal: true, icase: true, ..Defaults::default() })
            .map_err(|e| e.to_string()),
        Err("global 'literal' pathspec setting is incompatible with all other global pathspec settings".into())
    );
}

#[test]
fn prefix_joining_records_literal_prefix_and_refuses_traversal() {
    assert_eq!(canonical("a.txt", ""), "a.txt");
    assert_eq!(canonical(".", ""), ".");
    assert_eq!(canonical(".", "dir"), "dir");
    assert_eq!(canonical("x.txt", "dir"), "dir/x.txt");
    assert_eq!(canonical("../b.c", "dir"), "b.c");
    assert_eq!(canonical("sub/", "dir"), "dir/sub/");
    assert_eq!(canonical("*.c", ""), "*.c");
    assert_eq!(canonical("*.c", "dir"), ":(prefix:4)dir/*.c");
    assert_eq!(canonical(":/*.c", "dir"), "*.c");
    assert_eq!(canonical(":(top)x", "dir"), "x");
    assert_eq!(canonical(":!*.c", "dir"), ":(exclude,prefix:4)dir/*.c");
    assert_eq!(canonical(":(icase)X", "dir"), ":(icase,prefix:4)dir/X");
    assert_eq!(canonical(":(attr:a -b)", ""), ":(attr:a -b,prefix:0)");
    assert_eq!(
        canonical(":(glob)**/*.c", "a/b"),
        ":(glob,prefix:4)a/b/**/*.c"
    );
    let outside = parse("../out", "");
    assert!(outside.as_ref().is_err_and(|e| e.outside), "{outside:?}");
    assert!(parse("../../out", "dir").is_err_and(|e| e.outside));
    assert!(parse(":(top)../out", "dir").is_err_and(|e| e.outside));
    // Canonical items round-trip.
    for (raw, prefix) in [
        ("*.c", "dir"),
        (":!sub", "dir"),
        (":(icase,glob)**/X*", "d"),
        (":(attr:a=b\\,c !d)x", ""),
    ] {
        let spec = parse(raw, prefix).unwrap_or_else(|e| panic!("{raw}: {e}"));
        let again = Pathspec::parse(&spec.canonical(), b"", &Defaults::default())
            .unwrap_or_else(|e| panic!("{raw}: {e}"));
        assert_eq!(
            (
                again.magic.exclude,
                again.magic.icase,
                again.magic.glob,
                &again.attrs
            ),
            (
                spec.magic.exclude,
                spec.magic.icase,
                spec.magic.glob,
                &spec.attrs
            ),
            "{raw}"
        );
        assert_eq!(
            (again.pattern, again.prefix_len),
            (spec.pattern, spec.prefix_len)
        );
    }
}

#[test]
fn selection_matches_c_git_black_box_observations() {
    // Each expectation was observed with C Git on the same tree.
    assert_eq!(select(&["d*r"], TREE), Vec::<String>::new());
    assert_eq!(select(&["d*e"], TREE), ["dir/file"]);
    assert_eq!(select(&[":(glob)d*"], TREE), Vec::<String>::new());
    assert_eq!(select(&[":(glob)dir/*"], TREE), ["dir/file", "dir/x.txt"]);
    assert_eq!(
        select(&[":(glob)**/*.c"], TREE),
        ["a[b]/k.c", "b.c", "dir/sub/z.c"]
    );
    assert_eq!(select(&["*.c"], TREE), ["a[b]/k.c", "b.c", "dir/sub/z.c"]);
    assert_eq!(select(&[":(glob)*.c"], TREE), ["b.c"]);
    assert_eq!(
        select(&[":(exclude)*.c"], TREE),
        [
            ".gitattributes",
            "Dir2/Q.TXT",
            "[x]",
            "a.txt",
            "dir/file",
            "dir/sub/y.txt",
            "dir/x.txt",
            "star*"
        ]
    );
    assert_eq!(select(&[":(icase)dir2"], TREE), ["Dir2/Q.TXT"]);
    assert_eq!(select(&[":(literal)star*"], TREE), ["star*"]);
    assert_eq!(select(&["star*"], TREE), ["star*"]);
    assert_eq!(select(&["[x]"], TREE), ["[x]"]);
    assert_eq!(select(&["a[b]"], TREE), ["a[b]/k.c"]);
    assert_eq!(select(&["a[b]/*"], TREE), Vec::<String>::new());
    assert_eq!(select(&[":(glob)a[b]"], TREE), ["a[b]/k.c"]);
    assert_eq!(
        select(&[":(glob)dir/**"], TREE),
        ["dir/file", "dir/sub/y.txt", "dir/sub/z.c", "dir/x.txt"]
    );
    assert_eq!(select(&[":(glob)dir/**/z.c"], TREE), ["dir/sub/z.c"]);
    assert_eq!(select(&[":(glob)**/sub"], TREE), Vec::<String>::new());
    // A backslash escapes the next byte, except on Windows where it
    // separates directories before matching.
    if !cfg!(windows) {
        assert_eq!(select(&["d\\ir/file"], TREE), ["dir/file"]);
    }
    assert_eq!(select(&[":(icase,glob)*.TXT"], TREE), ["a.txt"]);
    assert_eq!(select(&[":(icase)A[.]TXT"], TREE), ["a.txt"]);
    assert_eq!(select(&["dir/x.txt/"], TREE), Vec::<String>::new());
    assert_eq!(select(&[":(exclude)"], TREE), Vec::<String>::new());
    assert_eq!(select(&["."], TREE).len(), TREE.len());
    // From `dir`: the prefix stays case-sensitive and literal.
    let item =
        |raw: &str| String::from_utf8(canonical(raw, "dir").into_bytes()).unwrap_or_default();
    assert_eq!(
        select(&[&item(":(icase)X.TXT"), &item(":(icase)SUB/Y.txt")], TREE),
        ["dir/sub/y.txt", "dir/x.txt"]
    );
    assert_eq!(
        select(&[&item(":(icase)X.TXT")], &["DIR/x.txt", "dir/x.txt"]),
        ["dir/x.txt"]
    );
    assert_eq!(select(&[&canonical("*.c", "a[b]")], TREE), ["a[b]/k.c"]);
}

#[test]
fn directory_selection_follows_untracked_collapse_rules() -> Result<(), Error> {
    let set = |spec: &str| Pathspecs::new(&[spec.as_bytes().to_vec()]);
    assert!(set("u*")?.matches_directory(b"unt")?);
    assert!(set("unt")?.matches_directory(b"unt")?);
    assert!(set("unt/")?.matches_directory(b"unt")?);
    assert!(!set("un*/")?.matches_directory(b"unt")?);
    assert!(set(":(glob)unt")?.matches_directory(b"unt")?);
    assert!(!set(":(glob)un?")?.matches_directory(b"unt")?);
    assert!(set("*")?.matches_directory(b"unt")?);
    assert!(set(":(icase)UNT")?.matches_directory(b"unt")?);
    assert!(!set("*.c")?.matches_directory(b"unt")?);
    assert!(set("unt/d")?.matches_directory(b"unt/d")?);
    assert!(!set("unt/d")?.matches_directory(b"unt")?);
    assert!(set("unt/d")?.may_match_below(b"unt"));
    assert!(!set("unt/d")?.may_match_below(b"other"));
    assert!(set("*.c")?.may_match_below(b"any/where"));
    Ok(())
}

#[test]
fn wildmatch_is_bounded_on_pathological_patterns() {
    // A backtracking matcher needs exponential time here; the DP matcher is
    // O(pattern x path) per item.
    let pattern = [&b"a*".repeat(200)[..], b"b"].concat();
    let path = b"a".repeat(4000);
    let spec = [b":(glob)".as_slice(), &pattern].concat();
    let start = std::time::Instant::now();
    let set = Pathspecs::new(&[spec, pattern.clone()]);
    let set = match set {
        Ok(set) => set,
        Err(error) => panic!("{error}"),
    };
    for _ in 0..10 {
        assert!(!set.is_match(&path).unwrap_or(true));
    }
    let star = [b"*".repeat(500).as_slice(), b"?".repeat(500).as_slice()].concat();
    assert!(store::glob::wild(&star, &b"x".repeat(3000), false, true));
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "wildmatch took {:?}",
        start.elapsed()
    );
}

#[test]
fn bytes_are_preserved_and_unsafe_components_refused() -> Result<(), Error> {
    let raw = b"caf\xc3\xa9/\xff\xfe*.bin".to_vec();
    let spec = Pathspec::parse(&raw, b"d\x80", &Defaults::default()).map_err(Error::from)?;
    assert_eq!(spec.pattern, b"d\x80/caf\xc3\xa9/\xff\xfe*.bin");
    let set = Pathspecs::new(&[spec.canonical()])?;
    assert!(set.is_match(b"d\x80/caf\xc3\xa9/\xff\xfeX.bin")?);
    assert!(!set.is_match(b"d\x80/cafe/\xff\xfeX.bin")?);
    for bad in [
        &b".git/config"[..],
        b".GIT/config",
        b":(icase).git/x",
        b"dir/.git/x",
    ] {
        let bad = if bad.starts_with(b":") {
            Pathspec::parse(bad, b"", &Defaults::default())?.canonical()
        } else {
            bad.to_vec()
        };
        assert!(
            Pathspecs::new(std::slice::from_ref(&bad)).is_err(),
            "{}",
            String::from_utf8_lossy(&bad)
        );
    }
    assert!(Pathspec::parse(b"a\0b", b"", &Defaults::default()).is_err());
    assert!(Pathspec::parse(&b"a".repeat(PATTERN_LIMIT + 1), b"", &Defaults::default()).is_err());
    Ok(())
}

#[test]
fn attr_requirements_partition_values() {
    let values: BTreeMap<Vec<u8>, Attribute> = [
        (b"set".to_vec(), Attribute::Set),
        (b"unset".to_vec(), Attribute::Unset),
        (b"unspecified".to_vec(), Attribute::Unspecified),
        (b"value".to_vec(), Attribute::Value(b"v".to_vec())),
    ]
    .into_iter()
    .collect();
    let holds = |spec: &str| -> Vec<bool> {
        let parsed = parse(spec, "").unwrap_or_else(|e| panic!("{spec}: {e}"));
        ["set", "unset", "unspecified", "value", "absent"]
            .iter()
            .map(|name| {
                let requirement = match &parsed.attrs[0] {
                    AttrRequirement::Set(_) => AttrRequirement::Set(name.as_bytes().to_vec()),
                    AttrRequirement::Unset(_) => AttrRequirement::Unset(name.as_bytes().to_vec()),
                    AttrRequirement::Unspecified(_) => {
                        AttrRequirement::Unspecified(name.as_bytes().to_vec())
                    }
                    AttrRequirement::Value(_, v) => {
                        AttrRequirement::Value(name.as_bytes().to_vec(), v.clone())
                    }
                };
                requirement.holds(&values)
            })
            .collect()
    };
    assert_eq!(holds(":(attr:x)"), [true, false, false, false, false]);
    assert_eq!(holds(":(attr:-x)"), [false, true, false, false, false]);
    assert_eq!(holds(":(attr:!x)"), [false, false, true, false, true]);
    assert_eq!(holds(":(attr:x=v)"), [false, false, false, true, false]);
    assert_eq!(
        parse(":(attr:a=b\\,c)", "").map(|s| s.attrs),
        Ok(vec![AttrRequirement::Value(b"a".to_vec(), b"b,c".to_vec())])
    );
    assert_eq!(
        parse(":(attr:  a  -b )", "").map(|s| s.attrs),
        Ok(vec![
            AttrRequirement::Set(b"a".to_vec()),
            AttrRequirement::Unset(b"b".to_vec())
        ])
    );
    assert!(Pathspecs::new(&[canonical(":(attr:a)", "").into_bytes()]).is_err());
}
