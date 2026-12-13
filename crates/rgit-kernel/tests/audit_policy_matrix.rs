#![forbid(unsafe_code)]

use rgit_kernel::{
    KernelError,
    merge::{BlobPlan, Entry, EntryPlan, Stages, merge_blob, resolve_entry},
    oid::Oid,
    path::{validate_component, validate_path},
    refname::validate_refname,
    transport::{
        ProtocolPolicy, Refusal, Rewrite, Scheme, config_refusal, default_protocol_policy,
        may_push, protocol_name, protocol_permits, protocol_policy, rewrite, scheme,
    },
};

#[derive(Clone, Copy, Debug)]
enum Leaf {
    Absent,
    FileA,
    FileB,
    Executable,
    Symlink,
    Directory,
    Binary,
    Gitlink,
}

impl Leaf {
    const ALL: [Self; 8] = [
        Self::Absent,
        Self::FileA,
        Self::FileB,
        Self::Executable,
        Self::Symlink,
        Self::Directory,
        Self::Binary,
        Self::Gitlink,
    ];

    fn bytes(self) -> &'static [u8] {
        match self {
            Self::Absent => b"",
            Self::FileA | Self::Executable => b"a\n",
            Self::FileB => b"b\n",
            Self::Binary => b"a\0b",
            Self::Symlink | Self::Directory | Self::Gitlink => panic!("non-file content merge"),
        }
    }

    fn entry(self) -> Option<Entry> {
        let (mode, byte) = match self {
            Self::Absent => return None,
            Self::FileA => (0o100644, 1),
            Self::FileB => (0o100644, 2),
            Self::Executable => (0o100755, 1),
            Self::Symlink => (0o120000, 3),
            Self::Directory => (0o040000, 4),
            Self::Binary => (0o100644, 5),
            Self::Gitlink => (0o160000, 6),
        };
        Some(Entry {
            mode,
            oid: Oid::Sha1([byte; 20]),
        })
    }
}

fn regular(entry: Entry) -> bool {
    matches!(entry.mode, 0o100644 | 0o100755)
}

/// A deliberately direct state model. Trivial three-way identities are
/// handled first. A nontrivial content merge is possible only for regular
/// files whose mode changes do not disagree.
fn entry_oracle(stages: Stages) -> EntryPlan {
    if stages.ours == stages.theirs {
        return EntryPlan::Resolved(stages.ours);
    }
    if stages.base == stages.ours {
        return EntryPlan::Resolved(stages.theirs);
    }
    if stages.base == stages.theirs {
        return EntryPlan::Resolved(stages.ours);
    }
    let (Some(ours), Some(theirs)) = (stages.ours, stages.theirs) else {
        return EntryPlan::Unmerged(stages);
    };
    if !regular(ours) || !regular(theirs) || stages.base.is_some_and(|base| !regular(base)) {
        return EntryPlan::Unmerged(stages);
    }
    let mode = match stages.base {
        _ if ours.mode == theirs.mode => ours.mode,
        Some(base) if base.mode == ours.mode => theirs.mode,
        Some(base) if base.mode == theirs.mode => ours.mode,
        _ => return EntryPlan::Unmerged(stages),
    };
    let oid = match stages.base {
        _ if ours.oid == theirs.oid => ours.oid,
        Some(base) if base.oid == ours.oid => theirs.oid,
        Some(base) if base.oid == theirs.oid => ours.oid,
        _ => return EntryPlan::MergeBlob { mode, stages },
    };
    EntryPlan::Resolved(Some(Entry { mode, oid }))
}

#[test]
fn every_three_way_entry_combination_matches_the_state_model() {
    for base in Leaf::ALL {
        for ours in Leaf::ALL {
            for theirs in Leaf::ALL {
                let stages = Stages {
                    base: base.entry(),
                    ours: ours.entry(),
                    theirs: theirs.entry(),
                };
                let plan = resolve_entry(stages);
                assert_eq!(
                    plan,
                    entry_oracle(stages),
                    "base={base:?}, ours={ours:?}, theirs={theirs:?}"
                );
                if let EntryPlan::MergeBlob { .. } = plan {
                    let merged = merge_blob(base.bytes(), ours.bytes(), theirs.bytes(), b"L", b"R");
                    if [base, ours, theirs]
                        .iter()
                        .any(|leaf| matches!(leaf, Leaf::Binary))
                    {
                        assert_eq!(merged, Ok(BlobPlan::BinaryConflict));
                    } else {
                        assert!(matches!(merged, Ok(BlobPlan::Conflict(_))));
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct UrlCase {
    raw: &'static [u8],
    expected: Result<Scheme, Refusal>,
}

#[test]
fn url_schemes_rewrites_and_smuggled_bytes_are_exhaustive() {
    let cases = [
        UrlCase {
            raw: b"http://host/repo",
            expected: Ok(Scheme::Http),
        },
        UrlCase {
            raw: b"https://host/repo",
            expected: Ok(Scheme::Https),
        },
        UrlCase {
            raw: b"ssh://host/repo",
            expected: Ok(Scheme::Ssh),
        },
        UrlCase {
            raw: b"git://host/repo",
            expected: Ok(Scheme::Git),
        },
        UrlCase {
            raw: b"file:///repo",
            expected: Err(Refusal::UnsupportedScheme),
        },
        UrlCase {
            raw: b"ext::command",
            expected: Err(Refusal::RemoteHelper),
        },
        UrlCase {
            raw: b"fd::3",
            expected: Err(Refusal::RemoteHelper),
        },
        UrlCase {
            raw: b"unknown://host/repo",
            expected: Err(Refusal::UnsupportedScheme),
        },
        UrlCase {
            raw: b"host:path",
            expected: Err(Refusal::UnsupportedScheme),
        },
        UrlCase {
            raw: b"https:/host/repo",
            expected: Err(Refusal::UnsupportedScheme),
        },
        UrlCase {
            raw: b"",
            expected: Err(Refusal::InvalidUrl),
        },
        UrlCase {
            raw: b"https://host/white space",
            expected: Err(Refusal::InvalidUrl),
        },
        UrlCase {
            raw: b"https://host/tab\tpath",
            expected: Err(Refusal::InvalidUrl),
        },
        UrlCase {
            raw: b"https://host/newline\npath",
            expected: Err(Refusal::InvalidUrl),
        },
        UrlCase {
            raw: b"https://host/back\\slash",
            expected: Err(Refusal::InvalidUrl),
        },
        UrlCase {
            raw: b"https://host/del\x7fpath",
            expected: Err(Refusal::InvalidUrl),
        },
    ];
    let replacements: [&[u8]; 5] = [
        b"https://safe/",
        b"ssh://safe/",
        b"ext::blocked/",
        b"file:///blocked/",
        b"https://safe/white space/",
    ];

    for case in cases {
        assert_eq!(
            scheme(case.raw),
            case.expected,
            "direct URL: {:?}",
            case.raw
        );
        for replacement in replacements {
            let rules = [
                Rewrite {
                    prefix: b"alias:",
                    replacement: b"https://tie-wins/",
                },
                Rewrite {
                    prefix: b"alias:",
                    replacement: b"ssh://tie-loses/",
                },
                Rewrite {
                    prefix: b"alias:deep/",
                    replacement,
                },
            ];
            let Ok(Some(rewritten)) = rewrite(b"alias:deep/repo", &rules) else {
                panic!("longest prefix rewrite must fit the allocation budget");
            };
            let expected = [replacement, b"repo"].concat();
            assert_eq!(rewritten, expected);
            assert_eq!(scheme(&rewritten), scheme(&expected));
        }
    }
}

#[test]
fn forbidden_config_policy_is_a_complete_cartesian_matrix() {
    let sections: [&[u8]; 13] = [
        b"include",
        b"includeif",
        b"core",
        b"filter",
        b"lfs",
        b"credential",
        b"gpg",
        b"commit",
        b"tag",
        b"push",
        b"remote",
        b"http",
        b"protocol",
    ];
    let names: [&[u8]; 28] = [
        b"path",
        b"hookspath",
        b"fsmonitor",
        b"sshcommand",
        b"askpass",
        b"clean",
        b"smudge",
        b"process",
        b"required",
        b"helper",
        b"program",
        b"defaultkeycommand",
        b"gpgsign",
        b"vcs",
        b"uploadpack",
        b"receivepack",
        b"proxy",
        b"extraheader",
        b"sslcert",
        b"sslkey",
        b"cookiefile",
        b"sslcainfo",
        b"sslcapath",
        b"allow",
        b"sslverify",
        b"url",
        b"fetch",
        b"benign",
    ];
    for section in sections {
        for name in names {
            for disabled in [false, true] {
                let expected = match (section, name, disabled) {
                    (b"include" | b"includeif", _, _) => Some(Refusal::ConfigInclude),
                    (b"core", b"hookspath", _) => Some(Refusal::Hooks),
                    (b"core", b"fsmonitor", false) => Some(Refusal::FsMonitor),
                    (b"core", b"askpass", _) => Some(Refusal::AskPass),
                    (b"core", b"sshcommand", _) => Some(Refusal::ExternalSsh),
                    (b"filter", b"clean" | b"smudge" | b"process" | b"required", _) => {
                        Some(Refusal::Filter)
                    }
                    (b"lfs", _, _) => Some(Refusal::Filter),
                    (b"credential", b"helper", _) => Some(Refusal::CredentialHelper),
                    (b"gpg", b"program" | b"defaultkeycommand", _) => Some(Refusal::Signing),
                    (b"commit" | b"tag" | b"push", b"gpgsign", false) => Some(Refusal::Signing),
                    (b"remote", b"vcs" | b"uploadpack" | b"receivepack", _) => {
                        Some(Refusal::RemoteHelper)
                    }
                    (
                        b"http",
                        b"proxy" | b"extraheader" | b"sslcert" | b"sslkey" | b"cookiefile"
                        | b"sslcainfo" | b"sslcapath",
                        _,
                    )
                    | (b"remote", b"proxy", _) => Some(Refusal::NetworkOverride),
                    (b"http", b"sslverify", true) => Some(Refusal::NetworkOverride),
                    _ => None,
                };
                assert_eq!(
                    config_refusal(section, name, disabled),
                    expected,
                    "section={section:?}, name={name:?}, disabled={disabled}"
                );
            }
        }
    }
}

#[test]
fn path_and_refname_boundary_matrix_is_fail_closed() {
    let rejected_components: [&[u8]; 18] = [
        b"",
        b".",
        b"..",
        b".git",
        b".GIT",
        b"git~1",
        b"GIT~1",
        b"name.",
        b"name ",
        b"a/b",
        b"a\\b",
        b"a:b",
        b"a\0b",
        b".g\xe2\x80\x8cit",
        b".git\xe2\x81\xaa",
        b"\xef\xbb\xbf.git",
        b".\xef\xbb\xbfGit",
        b"git\xe2\x80\x8c~1",
    ];
    for component in rejected_components {
        assert_eq!(
            validate_component(component),
            Err(KernelError::InvalidPath),
            "component={component:?}"
        );
    }
    for component in [
        b"ordinary".as_slice(),
        b".gitx",
        b"git~2",
        b"control\x01byte",
        b"non-utf8-\xff",
    ] {
        assert_eq!(validate_component(component), Ok(()), "{component:?}");
    }
    for path in [b"/a".as_slice(), b"a/", b"a//b", b"a/../b", b"a/.git/b"] {
        assert_eq!(
            validate_path(path),
            Err(KernelError::InvalidPath),
            "{path:?}"
        );
    }
    assert_eq!(validate_path(b"a/control\x01byte"), Ok(()));

    let invalid_refs: [&[u8]; 20] = [
        b"main",
        b"/main",
        b"refs/",
        b"refs//main",
        b"refs/.main",
        b"refs/main.",
        b"refs/main.lock",
        b"refs/a..b",
        b"refs/a@{b",
        b"refs/a b",
        b"refs/a\tb",
        b"refs/a\nb",
        b"refs/a\x7fb",
        b"refs/a~b",
        b"refs/a^b",
        b"refs/a:b",
        b"refs/a?b",
        b"refs/a*b",
        b"refs/a[b",
        b"refs/a\\b",
    ];
    for name in invalid_refs {
        assert_eq!(
            validate_refname(name),
            Err(KernelError::InvalidRefName),
            "ref={name:?}"
        );
    }
    for name in [
        b"refs/heads/main".as_slice(),
        b"refs/tags/@",
        b"refs/heads/non-utf8-\xff",
    ] {
        assert_eq!(validate_refname(name), Ok(()), "ref={name:?}");
    }
}

#[test]
fn protocol_policy_matrix_is_exhaustive_and_daemon_is_read_only() {
    let classes = [
        Some(Scheme::Http),
        Some(Scheme::Https),
        Some(Scheme::Ssh),
        Some(Scheme::Git),
        None,
    ];
    let names: [&[u8]; 5] = [b"http", b"https", b"ssh", b"git", b"file"];
    for (class, name) in classes.into_iter().zip(names) {
        assert_eq!(protocol_name(class), name);
        let expected = if class.is_some() {
            ProtocolPolicy::Always
        } else {
            ProtocolPolicy::User
        };
        assert_eq!(default_protocol_policy(class), expected);
        if let Some(scheme) = class {
            assert_eq!(may_push(scheme), scheme != Scheme::Git, "{scheme:?}");
        }
    }
    for policy in [
        ProtocolPolicy::Always,
        ProtocolPolicy::Never,
        ProtocolPolicy::User,
    ] {
        for from_user in [false, true] {
            let oracle = match policy {
                ProtocolPolicy::Always => true,
                ProtocolPolicy::Never => false,
                ProtocolPolicy::User => from_user,
            };
            assert_eq!(
                protocol_permits(policy, from_user),
                oracle,
                "{policy:?} {from_user}"
            );
        }
    }
    for (value, expected) in [
        (b"always".as_slice(), Some(ProtocolPolicy::Always)),
        (b"never", Some(ProtocolPolicy::Never)),
        (b"user", Some(ProtocolPolicy::User)),
        (b"Always", None),
        (b"", None),
        (b"sometimes", None),
        (b"never ", None),
    ] {
        assert_eq!(protocol_policy(value), expected, "{value:?}");
    }
    // `protocol.*.allow` is interpreted as policy, never as a blanket refusal.
    assert_eq!(config_refusal(b"protocol", b"allow", false), None);
    assert_eq!(config_refusal(b"protocol", b"allow", true), None);
}

#[test]
fn every_byte_and_reserved_sequence_in_ref_and_path_components() {
    for byte in 0..=255 {
        let part = [b'a', byte, b'b'];
        let forbidden = byte <= 32 || byte == 127 || b"~^:?*[\\".contains(&byte);
        assert_eq!(
            validate_component(&part).is_err(),
            b"\0/\\:".contains(&byte),
            "{byte}"
        );
        for suffix in [b"".as_slice(), b"/end"] {
            let path = [b"refs/", part.as_slice(), suffix].concat();
            assert_eq!(validate_refname(&path).is_err(), forbidden, "{path:?}");
            assert_eq!(
                validate_path(&path).is_err(),
                b"\0\\:".contains(&byte),
                "{path:?}"
            );
        }
    }
    for part in [b"a..b".as_slice(), b"a@{b", b"a.lock", b".a", b""] {
        for suffix in [b"".as_slice(), b"/end"] {
            let name = [b"refs/", part, suffix].concat();
            assert_eq!(
                validate_refname(&name),
                Err(KernelError::InvalidRefName),
                "{name:?}"
            );
        }
    }
}

#[test]
fn metadata_aliases_fold_at_every_component_position() {
    let ignored = ('\u{200c}'..='\u{200f}')
        .chain('\u{202a}'..='\u{202e}')
        .chain('\u{206a}'..='\u{206f}')
        .chain(['\u{feff}'])
        .map(String::from)
        .collect::<Vec<_>>();
    for name in [".git", "git~1"] {
        for case in 0..8 {
            let mut alias = name.as_bytes().to_vec();
            for (bit, byte) in alias
                .iter_mut()
                .filter(|b| b.is_ascii_lowercase())
                .enumerate()
            {
                if case & (1 << bit) != 0 {
                    byte.make_ascii_uppercase();
                }
            }
            for pos in 0..=alias.len() {
                for skip in std::iter::once("").chain(ignored.iter().map(String::as_str)) {
                    for tail in [b"".as_slice(), b".", b" ", b". . "] {
                        let part = [&alias[..pos], skip.as_bytes(), &alias[pos..], tail].concat();
                        for (prefix, suffix) in [
                            (b"".as_slice(), b"/b".as_slice()),
                            (b"a/", b"/b"),
                            (b"a/", b""),
                        ] {
                            let path = [prefix, &part, suffix].concat();
                            assert_eq!(
                                validate_path(&path),
                                Err(KernelError::InvalidPath),
                                "{path:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}
