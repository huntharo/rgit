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

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

#[test]
fn leading_colon_patterns_survive_canonical_round_trip() -> Result<(), Error> {
    for (raw, prefix, expected_pattern, match_yes, match_no) in [
        (":::foo", "", ":foo", ":foo", "foo"),
        (":::!bar", "", ":!bar", ":!bar", "bar"),
        (":::(glob)*.c", "", ":(glob)*.c", ":(glob)*.c", "b.c"),
        (":(literal):foo", "", ":foo", ":foo", "foo"),
        (":(literal):!bar", "", ":!bar", ":!bar", "bar"),
        (":::foo", "dir", "dir/:foo", "dir/:foo", "dir/foo"),
        (":(top):foo", "dir", ":foo", ":foo", "foo"),
    ] {
        let parsed = parse(raw, prefix).map_err(Error::from)?;
        assert_eq!(parsed.pattern, expected_pattern.as_bytes(), "{raw}");
        assert!(!parsed.magic.exclude, "{raw} must not turn into exclude");
        let canon = parsed.canonical();
        let reparsed = Pathspec::parse(&canon, b"", &Defaults::default()).map_err(Error::from)?;
        assert_eq!(reparsed.pattern, parsed.pattern, "{raw} -> {canon:?}");
        assert_eq!(reparsed.magic.exclude, parsed.magic.exclude, "{raw}");
        if !parsed.is_plain() {
            assert_eq!(reparsed.prefix_len, parsed.prefix_len, "{raw}");
        }
        // Windows refuses `:` in plain literal repository paths (such as `dir/:foo`),
        // whereas non-plain magic items (such as `:(literal):foo`) compile as unmatchable.
        if cfg!(windows) && parsed.is_plain() && parsed.pattern.contains(&b':') {
            assert!(
                matches!(Pathspecs::new(&[canon]), Err(Error::InvalidPath(_))),
                "{raw} plain colon path must be refused on Windows"
            );
            continue;
        }
        let set = Pathspecs::new(&[canon])?;
        if !cfg!(windows) {
            assert!(
                set.is_match(match_yes.as_bytes())?,
                "{raw} should match {match_yes}"
            );
            assert!(
                !set.is_match(match_no.as_bytes())?,
                "{raw} should not match {match_no}"
            );
        }
    }
    Ok(())
}

#[test]
fn tree_walk_matching_honors_icase_on_leading_wildcard_dirs() -> Result<(), Error> {
    let spec = parse(":(icase)A[B]/*", "").map_err(Error::from)?;
    let set = Pathspecs::new(&[spec.canonical()])?;
    assert!(set.matches_in_tree(b"a[b]/k.c")?);
    assert!(set.matches_in_tree(b"A[B]/K.C")?);
    assert!(!set.matches_in_tree(b"other/k.c")?);

    // Prefix bytes contributed by `-C` must remain case-sensitive even under icase.
    let sub = parse(":(icase)B[C]/*.C", "Dir").map_err(Error::from)?;
    let sub_set = Pathspecs::new(&[sub.canonical()])?;
    assert!(sub_set.matches_in_tree(b"Dir/b[c]/file.c")?);
    assert!(!sub_set.matches_in_tree(b"dir/b[c]/file.c")?);
    Ok(())
}

#[test]
fn property_canonical_roundtrip_exclude_dominance_and_pruning_soundness() -> Result<(), Error> {
    let prefixes = ["", "dir", "dir/sub", "a[b]", "Dir2", "café"];
    let magics = [
        "",
        ":(top)",
        ":(icase)",
        ":(glob)",
        ":(literal)",
        ":(exclude)",
        ":!",
        ":^",
        ":/",
        ":/!",
        ":(top,icase)",
        ":(icase,glob)",
        ":(icase,literal)",
        ":(glob,exclude)",
        ":(literal,exclude)",
        ":(top,icase,glob)",
        ":(top,icase,exclude)",
    ];
    let bodies = [
        "a.txt",
        "*.c",
        "*.TXT",
        "dir/*",
        "dir/**",
        "dir/",
        "sub/z.c",
        "**/z.c",
        "a[b]/k.c",
        "star*",
        ":foo",
        ":!bar",
        "café/naïve.txt",
        "x?",
        ".",
        "../a.txt",
    ];
    let universe: &[&[u8]] = &[
        b"a.txt",
        b"b.c",
        b"dir/x.txt",
        b"dir/file",
        b"dir/sub/y.txt",
        b"dir/sub/z.c",
        b"dir/sub/deep/leaf.c",
        b"Dir2/Q.TXT",
        b"a[b]/k.c",
        b"star*",
        b"[x]",
        b":foo",
        b":!bar",
        b"caf\xc3\xa9/na\xc3\xafve.txt",
    ];

    let mut rng = SplitMix64(0x9890_CAFE_BABE_0001);
    for case in 0..400 {
        let prefix = *rng.pick(&prefixes);
        let magic = *rng.pick(&magics);
        let body = *rng.pick(&bodies);
        // Escape leading `:` in raw syntax if magic is empty and body starts with `:`.
        let raw = if magic.is_empty() && body.starts_with(':') {
            format!("::{body}")
        } else {
            format!("{magic}{body}")
        };
        let Ok(parsed) = parse(&raw, prefix) else {
            continue;
        };
        let canon = parsed.canonical();
        let reparsed = Pathspec::parse(&canon, b"", &Defaults::default()).map_err(Error::from)?;
        let expected_prefix_len = if parsed.is_plain() {
            0
        } else {
            parsed.prefix_len
        };
        assert_eq!(
            (
                reparsed.magic.literal,
                reparsed.magic.glob,
                reparsed.magic.icase,
                reparsed.magic.exclude,
                &reparsed.pattern,
                reparsed.prefix_len,
            ),
            (
                parsed.magic.literal,
                parsed.magic.glob,
                parsed.magic.icase,
                parsed.magic.exclude,
                &parsed.pattern,
                expected_prefix_len,
            ),
            "case={case} raw={raw:?} prefix={prefix:?} canon={:?}",
            String::from_utf8_lossy(&canon)
        );

        // Windows refuses `:` in plain literal repository paths (such as `dir/:foo`
        // and `dir/:!bar`); non-plain magic items containing `:` still compile as
        // unmatchable.
        if cfg!(windows) && parsed.is_plain() && parsed.pattern.contains(&b':') {
            assert!(
                matches!(
                    Pathspecs::new(std::slice::from_ref(&canon)),
                    Err(Error::InvalidPath(_))
                ),
                "case={case} raw={raw:?} plain colon path must be refused on Windows"
            );
            continue;
        }

        let set = Pathspecs::new(std::slice::from_ref(&canon))?;
        for &path in universe {
            let matched = set.is_match(path)?;
            if matched {
                // Soundness of tree-walk pruning: every strict ancestor dir of a
                // matched path MUST be allowed by `may_select_within`.
                for (i, &b) in path.iter().enumerate() {
                    if b == b'/' {
                        let dir = &path[..i];
                        assert!(
                            set.may_select_within(dir),
                            "case={case} raw={raw:?} matched {:?} but pruned dir {:?}",
                            String::from_utf8_lossy(path),
                            String::from_utf8_lossy(dir),
                        );
                    }
                }
                // `matches_in_tree` is always a superset of `is_match`.
                assert!(
                    set.matches_in_tree(path)?,
                    "case={case} raw={raw:?} matched path {:?} but not in tree",
                    String::from_utf8_lossy(path),
                );
            }
        }

        // Exclude dominance: adding `:(exclude)` of a positive item yields empty set.
        if !parsed.magic.exclude {
            let mut excl = parsed.clone();
            excl.magic.exclude = true;
            let paired = Pathspecs::new(&[canon, excl.canonical()])?;
            for &path in universe {
                assert!(
                    !paired.is_match(path)?,
                    "case={case} raw={raw:?}: include + identical exclude matched {:?}",
                    String::from_utf8_lossy(path),
                );
            }
        }
    }
    Ok(())
}

#[test]
fn defaults_validate_exhaustive_16_states() {
    for mask in 0u8..16 {
        let d = Defaults {
            literal: (mask & 1) != 0,
            glob: (mask & 2) != 0,
            noglob: (mask & 4) != 0,
            icase: (mask & 8) != 0,
        };
        let invalid = (d.glob && d.noglob) || (d.literal && (d.glob || d.noglob || d.icase));
        assert_eq!(d.validate().is_err(), invalid, "{d:?}");
    }
}

#[test]
fn scaling_pathspec_matching_stays_linear() -> Result<(), Error> {
    let measure = |count: usize| -> Result<(usize, usize), Error> {
        let specs = vec![
            b":(glob)dir/**/*.c".to_vec(),
            b":(icase)DIR/SUB/*.TXT".to_vec(),
            b":(exclude)dir/sub/skip_*.c".to_vec(),
        ];
        let compiled = Pathspecs::new(&specs)?;
        reset_match_work();
        let mut hits = 0usize;
        for i in 0..count {
            let path = format!("dir/sub/mod_{i:04}/file_{i:04}.c");
            if compiled.is_match(path.as_bytes())? {
                hits += 1;
            }
        }
        Ok((hits, take_match_work()))
    };
    let (n1, w1) = measure(50)?;
    let (n2, w2) = measure(100)?;
    let (n4, w4) = measure(200)?;
    assert_eq!(n1, 50);
    assert_eq!(n2, 100);
    assert_eq!(n4, 200);
    assert!(w1 > 0, "expected non-zero deterministic work count");
    // Doubling input count must double (not quadruple) matching work.
    assert!(
        w2 * 2 <= w1 * 5,
        "2x path count took super-linear work: {w1} -> {w2}"
    );
    assert!(
        w4 * 2 <= w2 * 5,
        "4x path count took super-linear work: {w2} -> {w4}"
    );
    Ok(())
}

#[test]
fn admits_untracked_directory_ignores_unrelated_include_items() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let repo = crate::write::init(root, &crate::write::InitOptions::default())?;
    std::fs::write(root.join(".gitattributes"), b"*.c attr1\n")?;
    let specs = Pathspecs::with_attributes(
        &repo.inner,
        &[
            b"dir/sub/deep".to_vec(),
            b":(attr:attr1,prefix:0)unt2/*".to_vec(),
        ],
    )?;
    assert!(!specs.admits_untracked_directory(b"unt2")?);
    assert!(specs.admits_untracked_directory(b"dir")?);
    assert!(specs.admits_untracked_directory(b"dir/sub")?);
    assert!(specs.admits_untracked_directory(b"dir/sub/deep")?);
    Ok(())
}
