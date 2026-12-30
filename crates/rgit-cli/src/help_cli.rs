//! Native `rgit help` CLI handler.
//!
//! Renders built-in top-level usage, categorized command listings, concept
//! guides, configuration key vocabularies, and per-command help without ever
//! spawning external viewers (`man`, `info`, browsers) per ADR-0007.

use std::{collections::BTreeMap, ffi::OsString, io::Write, path::Path};

use clap::{Args, CommandFactory};

use crate::{Cli, Result, external_git, global};

// Split into sibling flattened groups so clap's debug augment_args frames
// stay well within the 256 KiB parser stack budget on x86_64 Linux.
#[derive(Args)]
#[command(
    args_override_self = true,
    about = "Display help information about rgit."
)]
pub(crate) struct HelpArgs {
    #[command(flatten)]
    listing: HelpListing,
    #[command(flatten)]
    display: HelpDisplay,
    #[command(flatten)]
    viewer: HelpViewer,
}

#[derive(Args)]
#[group(skip)]
struct HelpListing {
    /// Print all available built-in commands.
    #[arg(short = 'a', long = "all")]
    all: bool,
    /// Print list of useful built-in concept guides.
    #[arg(short = 'g', long = "guides")]
    guides: bool,
    /// Print all supported configuration variable names.
    #[arg(short = 'c', long = "config")]
    config: bool,
    /// Print configuration variable names for shell completion.
    #[arg(long = "config-for-completion", hide = true)]
    config_for_completion: bool,
    /// Print configuration section names for shell completion.
    #[arg(long = "config-sections-for-completion", hide = true)]
    config_sections_for_completion: bool,
    /// Print list of user-facing repository, command, and file interfaces.
    #[arg(long = "user-interfaces")]
    user_interfaces: bool,
    /// Print list of file formats, protocols, and other developer interfaces.
    #[arg(long = "developer-interfaces")]
    developer_interfaces: bool,
}

#[derive(Args)]
#[group(skip)]
struct HelpDisplay {
    /// Print command descriptions with --all (default).
    #[arg(short = 'v', long = "verbose", overrides_with = "no_verbose")]
    verbose: bool,
    /// Omit command descriptions with --all.
    #[arg(long = "no-verbose", overrides_with = "verbose")]
    no_verbose: bool,
    /// Include configured Git aliases with --all (default).
    #[arg(long = "aliases", overrides_with = "no_aliases")]
    aliases: bool,
    /// Exclude configured Git aliases with --all.
    #[arg(long = "no-aliases", overrides_with = "aliases")]
    no_aliases: bool,
    /// Accepted for compatibility; rgit does not enumerate PATH executables.
    #[arg(long = "external-commands", overrides_with = "no_external_commands")]
    external_commands: bool,
    /// Exclude external commands from --all output.
    #[arg(long = "no-external-commands", overrides_with = "external_commands")]
    no_external_commands: bool,
    /// Exclude guides when listing commands.
    #[arg(long = "exclude-guides", hide = true)]
    exclude_guides: bool,
}

#[derive(Args)]
#[group(skip)]
struct HelpViewer {
    /// Refused per ADR-0007 (never invokes external `man`).
    #[arg(short = 'm', long = "man")]
    man: bool,
    /// Refused per ADR-0007 (never invokes an external browser).
    #[arg(short = 'w', long = "web")]
    web: bool,
    /// Refused per ADR-0007 (never invokes external `info`).
    #[arg(short = 'i', long = "info")]
    info: bool,
    /// Command or concept guide name.
    #[arg(value_name = "command")]
    topic: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum Category {
    MainPorcelain,
    AncillaryManipulators,
    AncillaryInterrogators,
    PlumbingManipulators,
    PlumbingInterrogators,
    SyncingRepositories,
    InternalHelpers,
}

impl Category {
    const fn heading(self) -> &'static str {
        match self {
            Self::MainPorcelain => "Main Porcelain Commands",
            Self::AncillaryManipulators => "Ancillary Commands / Manipulators",
            Self::AncillaryInterrogators => "Ancillary Commands / Interrogators",
            Self::PlumbingManipulators => "Low-level Commands / Manipulators",
            Self::PlumbingInterrogators => "Low-level Commands / Interrogators",
            Self::SyncingRepositories => "Low-level Commands / Syncing Repositories",
            Self::InternalHelpers => "Low-level Commands / Internal Helpers",
        }
    }
}

fn classify_command(name: &str) -> Category {
    match name {
        "add" | "am" | "archive" | "backfill" | "bisect" | "branch" | "bundle" | "checkout"
        | "cherry-pick" | "clean" | "clone" | "commit" | "describe" | "diff" | "fetch"
        | "format-patch" | "gc" | "grep" | "history" | "init" | "log" | "maintenance" | "merge"
        | "mv" | "notes" | "pull" | "push" | "range-diff" | "rebase" | "reset" | "restore"
        | "revert" | "rm" | "scalar" | "shortlog" | "show" | "sparse-checkout" | "stage"
        | "stash" | "status" | "submodule" | "switch" | "tag" | "worktree" => {
            Category::MainPorcelain
        }

        "config" | "fast-export" | "fast-import" | "mergetool" | "pack-refs" | "prune"
        | "reflog" | "refs" | "remote" | "repack" | "replace" | "replay" => {
            Category::AncillaryManipulators
        }

        "annotate" | "blame" | "bugreport" | "count-objects" | "diagnose" | "for-each-repo"
        | "fsck" | "help" | "last-modified" | "merge-tree" | "repo" | "request-pull" | "rerere"
        | "show-branch" | "verify-commit" | "verify-tag" | "version" | "whatchanged" => {
            Category::AncillaryInterrogators
        }

        "apply" | "checkout-index" | "commit-graph" | "commit-tree" | "hash-object"
        | "index-pack" | "merge-file" | "merge-index" | "mktag" | "mktree" | "multi-pack-index"
        | "pack-objects" | "prune-packed" | "read-tree" | "symbolic-ref" | "unpack-objects"
        | "update-index" | "update-ref" | "write-tree" => Category::PlumbingManipulators,

        "cat-file" | "check-attr" | "check-ignore" | "check-mailmap" | "check-ref-format"
        | "cherry" | "diff-files" | "diff-index" | "diff-pairs" | "diff-tree" | "for-each-ref"
        | "get-tar-commit-id" | "ls-files" | "ls-remote" | "ls-tree" | "merge-base"
        | "name-rev" | "pack-redundant" | "rev-list" | "rev-parse" | "show-index" | "show-ref"
        | "unpack-file" | "url-parse" | "var" | "verify-pack" => Category::PlumbingInterrogators,

        "receive-pack" | "upload-archive" | "upload-pack" => Category::SyncingRepositories,

        _ => Category::InternalHelpers,
    }
}

struct Guide {
    name: &'static str,
    summary: &'static str,
    body: &'static str,
}

const GUIDES: &[Guide] = &[
    Guide {
        name: "attributes",
        summary: "Defining attributes per path (EOL conversion, diff, merge, clean/smudge filters)",
        body: "\
rgit guide: attributes

Path attributes are read from .gitattributes files in the working tree,
$GIT_DIR/info/attributes, and core.attributesFile.

Common attributes:
  text, -text, text=auto     Control line-ending normalization
  eol=lf, eol=crlf           Force working-tree line endings
  binary                     Equivalent to -diff -merge -text
  diff=<driver>              Select built-in hunk header patterns
  merge=binary|text|union    Select 3-way merge behavior
  filter=<driver>            Configure clean/smudge filter driver (trust-gated)

Inspect active attributes with: rgit check-attr --all -- <path>",
    },
    Guide {
        name: "glossary",
        summary: "Core Git vocabulary (blob, tree, commit, tag, index, ref, pack, worktree)",
        body: "\
rgit guide: glossary

  blob        Content-addressed file payload stored in the object database.
  tree        Sorted directory listing mapping names and modes to blob/tree/gitlink OIDs.
  commit      Snapshot pointing to a root tree, zero or more parents, author, and committer.
  tag         Lightweight ref under refs/tags/ or an annotated/signed tag object.
  index       Staging area recording tracked paths, modes, OIDs, and conflict stages (1-3).
  ref         Named pointer to an OID or symbolic ref (files backend or reftable stack).
  HEAD        Current branch symref or detached commit OID.
  packfile    Compressed delta-encoded archive of objects indexed by .idx and optional MIDX.
  worktree    Checked-out working directory linked to a common Git object/ref store.",
    },
    Guide {
        name: "ignore",
        summary: "Specifies intentionally untracked files to ignore",
        body: "\
rgit guide: ignore

Ignore rules are evaluated from:
  1. Command-line exclusions (e.g. clean -e, ls-files -x)
  2. .gitignore files from the path's directory upward to the worktree root
  3. $GIT_DIR/info/exclude
  4. Global excludes (core.excludesFile or XDG git/ignore)

Pattern basics:
  # comment                  Blank lines and '#' comments are ignored
  !pattern                   Negates an earlier matching rule (unless parent dir is ignored)
  dir/                       Matches directories only
  /name or a/b               Anchored relative to the directory containing the rules file
  **                         Matches across directory boundaries

Diagnose rules with: rgit check-ignore -v <path>...",
    },
    Guide {
        name: "pathspec",
        summary: "Pattern syntax and magic signatures used to limit commands to paths",
        body: "\
rgit guide: pathspec

Pathspecs limit commands such as add, diff, log, status, ls-files, and restore.

Magic signatures:
  :(top) / :/                Anchor pattern to the repository worktree root
  :(icase)                   Case-insensitive matching
  :(literal)                 Treat wildcards literally
  :(glob)                    Treat '*' as single-segment and '**' as recursive
  :(exclude) / :! / :^       Exclude matching paths
  :(attr:k=v)                Match paths with the requested gitattributes

Global flags (--glob-pathspecs, --literal-pathspecs, --icase-pathspecs) adjust defaults.",
    },
    Guide {
        name: "revisions",
        summary: "Specifying revisions, commit ranges, and object expressions",
        body: "\
rgit guide: revisions

Single revisions:
  <oid>                      Full or unambiguous abbreviated SHA-1/SHA-256 object ID
  <ref>                      Branch, tag, or full ref name (e.g. HEAD, main, v1.0)
  <rev>^, <rev>^2            First or N-th parent commit
  <rev>~<n>                  N-th first-parent ancestor
  <rev>^{tree|commit|tag}    Peel to the requested object type
  <rev>:<path>               Blob or tree at <path> in <rev>
  <ref>@{n}, <ref>@{u}       Reflog entry or configured upstream branch

Revision ranges:
  A..B                       Commits reachable from B excluding A (^A B)
  A...B                      Symmetric difference (reachable from A or B, not both)

Test expressions with: rgit rev-parse --verify <rev>",
    },
    Guide {
        name: "rgit-compatibility",
        summary: "rgit clean-room architecture, trust boundaries, and compatibility limits",
        body: "\
rgit guide: rgit-compatibility

rgit is an experimental clean-room rewrite of Git in Rust:
  - Runtime code never invokes C Git or implicit shells (ADR-0007).
  - Supports SHA-1 and SHA-256 object formats and files and reftable ref backends.
  - Repository mutations follow ADR-0003: capability preflight before first write,
    objects durable before names, lock-then-rename CAS publication, and core.fsync.
  - Filesystem access is handle-anchored (ADR-0004) with zero unsafe code in rgit-kernel/rgit-core.
  - External viewers (--man/--web/--info) and OS background schedulers are refused explicitly.

See docs/compatibility.md and docs/decisions/ for the full contract.",
    },
    Guide {
        name: "workflows",
        summary: "Common local, branching, history-editing, and monorepo workflows",
        body: "\
rgit guide: workflows

Daily local workflow:
  rgit init / rgit clone <url>
  rgit status && rgit diff
  rgit add <paths> && rgit commit -m '<message>'

Branching & integration:
  rgit switch -c <topic>
  rgit merge <branch> | rgit rebase <upstream> | rgit cherry-pick <commit>
  rgit stash push / pop

Large repository / Scalar workflow:
  rgit scalar clone <url> [<enlistment>]
  rgit sparse-checkout set <dir>...
  rgit scalar run all / rgit scalar reconfigure -a",
    },
];

const USER_INTERFACES: &[(&str, &str)] = &[
    ("attributes", "Defining attributes per path"),
    ("cli", "Git command-line interface and conventions"),
    ("hooks", "Hooks used by Git (trust-gated in rgit)"),
    (
        "ignore",
        "Specifies intentionally untracked files to ignore",
    ),
    (
        "mailmap",
        "Map author/committer names and/or email addresses",
    ),
    ("modules", "Defining submodule properties"),
    ("repository-layout", "Git repository layout"),
    ("revisions", "Specifying revisions and ranges for Git"),
];

const DEVELOPER_INTERFACES: &[(&str, &str)] = &[
    ("bundle-format", "The bundle file format (v2/v3)"),
    (
        "commit-graph-format",
        "Git commit-graph format (with GDA2/GDO2 and Bloom filters)",
    ),
    ("index-format", "Git index format (v2/v3/v4, sparse, split)"),
    (
        "pack-format",
        "Git pack, .idx, .rev, .bitmap, and multi-pack-index formats",
    ),
    ("protocol-v2", "Git wire protocol, version 2"),
    ("reftable-format", "Git reftable reference storage format"),
    ("signature-format", "Git cryptographic signature format"),
];

pub(crate) fn run(
    args: &HelpArgs,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    if args.viewer.man || args.viewer.web || args.viewer.info {
        let flag = if args.viewer.man {
            "--man"
        } else if args.viewer.web {
            "--web"
        } else {
            "--info"
        };
        return Err(format!(
            "external help viewer '{flag}' is unsupported in rgit (ADR-0007); use built-in 'rgit help <command>'"
        )
        .into());
    }

    let list_modes = usize::from(args.listing.all)
        + usize::from(args.listing.guides)
        + usize::from(args.listing.config)
        + usize::from(args.listing.config_for_completion)
        + usize::from(args.listing.config_sections_for_completion)
        + usize::from(args.listing.user_interfaces)
        + usize::from(args.listing.developer_interfaces);

    if list_modes > 1 || (list_modes > 0 && args.viewer.topic.is_some()) {
        diagnostic!("error: incompatible options for 'rgit help'");
        diagnostic!(
            "usage: rgit help [-a|--all] [--[no-]verbose] [--[no-]aliases] [--[no-]external-commands]\n   or: rgit help [-g|--guides] | [-c|--config] | [--user-interfaces] | [--developer-interfaces]\n   or: rgit help [<command>|<guide>]"
        );
        return Ok(129);
    }

    if args.listing.all {
        return print_all(args, directory, overrides, out);
    }
    if args.listing.guides {
        return print_guides(out);
    }
    if args.listing.config || args.listing.config_for_completion {
        for key in global::CONFIG_KEYS {
            writeln!(out, "{key}")?;
        }
        return Ok(0);
    }
    if args.listing.config_sections_for_completion {
        let mut last = "";
        for key in global::CONFIG_KEYS {
            if let Some((section, _)) = key.split_once('.')
                && section != last
            {
                writeln!(out, "{section}")?;
                last = section;
            }
        }
        return Ok(0);
    }
    if args.listing.user_interfaces {
        writeln!(out, "User-facing repository, command and file interfaces:")?;
        for (name, summary) in USER_INTERFACES {
            writeln!(out, "   {name:<24} {summary}")?;
        }
        return Ok(0);
    }
    if args.listing.developer_interfaces {
        writeln!(
            out,
            "File formats, protocols and other developer interfaces:"
        )?;
        for (name, summary) in DEVELOPER_INTERFACES {
            writeln!(out, "   {name:<24} {summary}")?;
        }
        return Ok(0);
    }

    if let Some(topic) = &args.viewer.topic {
        return print_topic(topic, out);
    }

    // Default `rgit help`: concise top-level usage summary matching `rgit --help`.
    let mut root = Cli::command();
    writeln!(out, "{}", root.render_help())?;
    writeln!(
        out,
        "See 'rgit help -a' to list all built-in commands, 'rgit help -g' for concept guides,\n\
         'rgit help -c' for configuration keys, or 'rgit help <command>' for a specific command."
    )?;
    Ok(0)
}

fn print_all(
    args: &HelpArgs,
    directory: &Path,
    overrides: &[OsString],
    out: &mut impl Write,
) -> Result<u8> {
    let cli = Cli::command();
    let verbose = !args.display.no_verbose;
    let include_aliases = !args.display.no_aliases;

    // Collect every non-hidden subcommand in a single O(N) pass.
    let mut grouped: BTreeMap<Category, Vec<(&str, String)>> = BTreeMap::new();
    let mut flat: Vec<&str> = Vec::new();
    for sub in cli.get_subcommands() {
        if sub.is_hide_set() {
            continue;
        }
        let name = sub.get_name();
        if verbose {
            let about = sub.get_about().map(|s| s.to_string()).unwrap_or_default();
            grouped
                .entry(classify_command(name))
                .or_default()
                .push((name, about));
        } else {
            flat.push(name);
        }
    }

    if verbose {
        writeln!(
            out,
            "See 'rgit help <command>' to read about a specific subcommand\n"
        )?;
        for (category, mut commands) in grouped {
            commands.sort_unstable_by_key(|(name, _)| *name);
            writeln!(out, "{}", category.heading())?;
            for (name, about) in commands {
                if about.is_empty() {
                    writeln!(out, "   {name}")?;
                } else {
                    writeln!(out, "   {name:<24} {about}")?;
                }
            }
            writeln!(out)?;
        }
    } else {
        flat.sort_unstable();
        for name in flat {
            writeln!(out, "{name}")?;
        }
    }

    if include_aliases {
        let repo = external_git::discover(directory)?;
        let settings = external_git::settings(directory, repo.as_ref(), overrides)?;
        let mut aliases: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        for setting in &settings {
            if let Some(name) = global::alias_name(setting) {
                let value = setting.entry.value.clone().unwrap_or_default();
                aliases.insert(name.to_vec(), value);
            }
        }
        if !aliases.is_empty() {
            if verbose {
                writeln!(out, "Command aliases")?;
                for (name, value) in &aliases {
                    write!(out, "   ")?;
                    out.write_all(name)?;
                    let pad = 25usize.saturating_sub(name.len()).max(1);
                    for _ in 0..pad {
                        out.write_all(b" ")?;
                    }
                    out.write_all(b"is aliased to '")?;
                    out.write_all(value)?;
                    writeln!(out, "'")?;
                }
            } else {
                for name in aliases.keys() {
                    out.write_all(name)?;
                    writeln!(out)?;
                }
            }
        }
    }
    Ok(0)
}

fn print_guides(out: &mut impl Write) -> Result<u8> {
    writeln!(out, "The common Git guides are:")?;
    for guide in GUIDES {
        writeln!(out, "   {:<24} {}", guide.name, guide.summary)?;
    }
    writeln!(
        out,
        "\nrgit documentation:\n   docs/compatibility.md    Commands, options and compatibility limits\n   docs/decisions/          Repository formats and write lifecycle\n   docs/formal-verification.md    Verification workflow"
    )?;
    Ok(0)
}

fn print_topic(topic: &str, out: &mut impl Write) -> Result<u8> {
    let mut cli = Cli::command();
    cli.build();
    if let Some(sub) = cli.find_subcommand_mut(topic) {
        writeln!(out, "{}", sub.render_long_help())?;
        return Ok(0);
    }

    let guide_key = topic.strip_prefix("git").unwrap_or(topic);
    if let Some(guide) = GUIDES.iter().find(|g| g.name == guide_key) {
        writeln!(out, "{}", guide.body)?;
        return Ok(0);
    }

    diagnostic!("error: no manual entry for '{topic}'");
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_keys_are_sorted_and_nonempty() {
        assert!(!global::CONFIG_KEYS.is_empty());
        for pair in global::CONFIG_KEYS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "CONFIG_KEYS out of order: {} vs {}",
                pair[0],
                pair[1]
            );
        }
    }
}
