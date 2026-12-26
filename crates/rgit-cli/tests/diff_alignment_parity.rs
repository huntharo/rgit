//! PWR-917. Hunk alignment of the default diff against C Git.
//! Seeded file pairs and the shapes that single out one rule each are
//! committed to a scratch repository and diffed by both programs. Only
//! hunk ranges and bodies are compared: the text after the second `@@`
//! belongs to the function-name tests.
use crate::support::{Result, git, git_command, rgit};
use std::{fmt::Write as _, fs, path::Path};
use tempfile::{TempDir, tempdir};

struct Lcg(u64);

impl Lcg {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % bound
    }
}

/// A repository whose two commits hold the old and new side of each pair.
fn repository(pairs: &[(String, String)]) -> Result<TempDir> {
    let dir = tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    for side in 0..2 {
        for (index, pair) in pairs.iter().enumerate() {
            let text = if side == 0 { &pair.0 } else { &pair.1 };
            fs::write(root.join(format!("f{index:04}")), text)?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-m", "side", "--allow-empty"])?;
    }
    Ok(dir)
}

/// Drop the function name after each hunk range.
fn ranges_and_bodies(patch: &[u8]) -> Vec<&[u8]> {
    patch
        .split(|&byte| byte == b'\n')
        .map(|line| {
            let range = line
                .strip_prefix(b"@@ ")
                .and_then(|rest| rest.windows(2).position(|pair| pair == b"@@"));
            range.map_or(line, |end| &line[..end + 5])
        })
        .collect()
}

fn compare(root: &Path, flags: &[&str]) -> Result {
    let args = [&["diff"], flags, &["HEAD~1", "HEAD"]].concat();
    let expected = git_command(root).args(&args).output()?;
    assert!(expected.status.success(), "git {args:?}: {expected:?}");
    let actual = rgit(root, &args)?;
    assert!(actual.status.success(), "rgit {args:?}: {actual:?}");
    let (expected, actual) = (
        ranges_and_bodies(&expected.stdout),
        ranges_and_bodies(&actual.stdout),
    );
    let differs = expected
        .iter()
        .zip(&actual)
        .position(|(a, b)| a != b)
        .or((expected.len() != actual.len()).then_some(expected.len().min(actual.len())));
    if let Some(at) = differs {
        let show = |lines: &[&[u8]]| {
            let from = lines[..at.min(lines.len())]
                .iter()
                .rposition(|line| line.starts_with(b"diff --git"))
                .unwrap_or(0);
            lines[from..lines.len().min(at + 12)]
                .iter()
                .map(|line| String::from_utf8_lossy(line))
                .collect::<Vec<_>>()
                .join("\n")
        };
        panic!(
            "{args:?} differs at line {at}\ngit:\n{}\nrgit:\n{}",
            show(&expected),
            show(&actual)
        );
    }
    Ok(())
}

fn lines(alphabet: &[&str], r: &mut Lcg, count: usize) -> Vec<String> {
    (0..count)
        .map(|_| alphabet[r.below(alphabet.len())].to_owned())
        .collect()
}

/// Delete, insert, repeat and move a few blocks.
fn edited(alphabet: &[&str], r: &mut Lcg, old: &[String]) -> Vec<String> {
    let mut new = old.to_vec();
    for _ in 0..1 + r.below(old.len() / 8 + 2) {
        let at = r.below(new.len() + 1);
        let end = (at + 1 + r.below(6)).min(new.len());
        match r.below(5) {
            0 => drop(new.drain(at..end)),
            1 => {
                let count = 1 + r.below(4);
                let block = lines(alphabet, r, count);
                new.splice(at..at, block);
            }
            2 | 3 => {
                let block = new[at..end].to_vec();
                new.splice(at..at, block);
            }
            _ => {
                let block: Vec<_> = new.drain(at..end).collect();
                let to = r.below(new.len() + 1);
                new.splice(to..to, block);
            }
        }
    }
    new
}

fn seeded_pairs(alphabet: &[&str], seed: u64, count: usize, max: usize) -> Vec<(String, String)> {
    let mut r = Lcg(seed);
    (0..count)
        .map(|_| {
            let count = 1 + r.below(max);
            let old = lines(alphabet, &mut r, count);
            let new = if r.below(4) == 0 {
                let count = 1 + r.below(max);
                lines(alphabet, &mut r, count)
            } else {
                edited(alphabet, &mut r, &old)
            };
            let pair = (old.concat(), new.concat());
            if r.below(2) == 0 {
                pair
            } else {
                (pair.1, pair.0)
            }
        })
        .collect()
}

const CODE: [&str; 24] = [
    "x\n",
    "}\n",
    " x\n",
    " }\n",
    "  x\n",
    "  }\n",
    "    x\n",
    "    }\n",
    "\tx\n",
    "\t}\n",
    "\t\tx\n",
    "\t\t}\n",
    "\t    x\n",
    "\t    }\n",
    "        x\n",
    "        }\n",
    "\n",
    "\n",
    "\n",
    "\n",
    "\n",
    "\n",
    " \n",
    "\t\n",
];

const WHITESPACE: [&str; 18] = [
    "x\n",
    " x\n",
    "\tx\n",
    " \tx\n",
    "       \tx\n",
    "        \tx\n",
    "\t x\n",
    "\rx\n",
    "\x0cx\n",
    "\x0bx\n",
    " \x0c x\n",
    " \r x\n",
    "x\r\n",
    "\n",
    "\r\n",
    "\x0c\n",
    " \x0b\n",
    "\n",
];

const PATCH_FLAGS: [&[&str]; 6] = [
    &[],
    &["--no-indent-heuristic"],
    &["--minimal"],
    &["-U0"],
    &["-U1", "--inter-hunk-context=1"],
    &["--indent-heuristic", "--diff-algorithm=myers", "-U5"],
];

#[test]
fn seeded_pairs_align_like_git() -> Result {
    let numbered: Vec<_> = (0..50).map(|index| format!("line {index}\n")).collect();
    let numbered: Vec<_> = numbered.iter().map(String::as_str).collect();
    let mut pairs = seeded_pairs(&CODE, 1, 120, 60);
    pairs.extend(seeded_pairs(&WHITESPACE, 2, 60, 40));
    pairs.extend(seeded_pairs(&["a\n", "b\n"], 3, 60, 60));
    pairs.extend(seeded_pairs(&["a\n", "b\n", "c\n"], 4, 80, 30));
    pairs.extend(seeded_pairs(&numbered[..6], 5, 60, 60));
    pairs.extend(seeded_pairs(&numbered[..20], 6, 60, 80));
    pairs.extend(seeded_pairs(&numbered, 7, 20, 400));
    let dir = repository(&pairs)?;
    for flags in PATCH_FLAGS {
        compare(dir.path(), flags)?;
    }
    Ok(())
}

/// `X` occurs `copies` times in the new file and once in the old one,
/// between lines that the new file lacks.
fn frequent(pad: usize, copies: usize, after: usize) -> (String, String) {
    let pad: String = (0..pad).fold(String::new(), |mut text, index| {
        let _ = writeln!(text, "p{index}");
        text
    });
    let after: String = (0..after).map(|index| format!("w{index}\n")).collect();
    (
        format!("{pad}u1\nu2\nu3\nu4\nX\n{after}e\n"),
        format!("{pad}{}v\ne\n", "X\n".repeat(copies)),
    )
}

/// Like `frequent`, with 32 more frequent lines after `X`.
fn frequent_neighbours(before: usize, after: usize) -> (String, String) {
    let before: String = (0..before).map(|index| format!("z{index}\n")).collect();
    let after: String = (0..after).map(|index| format!("w{index}\n")).collect();
    (
        format!("s\n{before}X\n{}{after}e\n", "Y\n".repeat(32)),
        format!("s\n{}{}e\n", "X\n".repeat(40), "Y\n".repeat(40)),
    )
}

/// Four copies of a 110-line block against three. The best place to cut
/// is before the block's only unindented line.
fn repeated_block(head: usize) -> (String, String) {
    let mut block: Vec<_> = (0..110).map(|index| format!("\tp{index}\n")).collect();
    block[head - 1] = "\n".into();
    block[head] = "head\n".into();
    let block = block.concat();
    (
        format!("top\n{}end\n", block.repeat(3)),
        format!("top\n{}end\n", block.repeat(4)),
    )
}

#[test]
fn distilled_shapes_align_like_git() -> Result {
    let text = |old: &str, new: &str| (old.to_owned(), new.to_owned());
    let tokens = |old: &str, new: &str| {
        let lines = |tokens: &str| {
            tokens
                .split(' ')
                .map(|token| format!("{token}\n"))
                .collect()
        };
        (lines(old), lines(new))
    };
    let mut pairs = vec![
        // Search order and ties.
        tokens("a b c a b b a", "c b a b a c"),
        tokens("a b a c a d", "a c a b a d"),
        tokens("b c b a", "b a a"),
        // Sliding, joining and stopping beside the other file's change.
        tokens("a b", "a b b"),
        tokens("x a b a b y", "x a b a b a b y"),
        tokens("a b a b a", "a a"),
        tokens("a c b", "b b"),
        tokens("b b b", "b a c b"),
        tokens("a a c c", "a a a a c"),
        // Placement by indentation.
        text("/*\n * b\n */\nx\n", "/*\n * a\n */\n/*\n * b\n */\nx\n"),
        text(
            "static int\nf(void)\n{\n\treturn 1;\n}\n",
            "static int\ng(void)\n{\n\treturn 2;\n}\n\nstatic int\nf(void)\n{\n\treturn 1;\n}\n",
        ),
        text("\tx;\n}\n", "\tx;\n}\n\tx;\n}\n"),
        text("\tx;\r\n}\r\n", "\tx;\r\n}\r\n\tx;\r\n}\r\n"),
        text("\ta\nb\n", "\ta\nb\n\ta\nb\n"),
        text(
            "items = [\n    1,\n    2,\n]\n",
            "items = [\n    1,\n    1,\n    2,\n]\n",
        ),
        text("one\n\ntwo\n", "one\n\none\n\ntwo\n"),
        // One slider for each weight of the indent heuristic.
        text(
            "\tx\n x\n\n\tx\n\n",
            "\tx\n x\n\tx\n x\n\n\tx\n x\n\n\tx\n\n",
        ),
        text(
            " x\n  x\nx\n\t\t\tx\n\n\t\t\tx\n",
            " x\n  x\nx\n\t\t\tx\n\n x\n  x\nx\n\t\t\tx\n\n\t\t\tx\n",
        ),
        text("  x\ny\n\n\t\tx\n  x\ny\n\n\t\tx\n", "  x\ny\n\n\t\tx\n"),
        text(
            "    x\n\n\t\t\tx\nx\n\n\t\t\tx\n\tx\n\t\t\tx\n\ny\n x\n",
            "    x\n\n\t\t\tx\nx\n\nx\n\n\t\t\tx\n\tx\n\nx\n\n\t\t\tx\n\tx\n\t\t\tx\n\ny\n x\n",
        ),
        text("x\n\n\tx\n", "x\n\n\tx\nx\n\n\tx\n"),
        text(
            "\n\t\tx\n\n\t\tx\n    x\n\t\tx\n x\n",
            "\n\t\tx\n    x\n\t\tx\n x\n",
        ),
        text("x\n\n\n\t\t\tx\n", "x\n\n\n\t\t\tx\n\n\n\t\t\tx\n"),
        text(
            "    x\ny\n    x\n\n\t\t\tx\n    x\n\n\t\t\tx\n",
            "    x\ny\n    x\n\n\t\t\tx\n",
        ),
        text(
            "x\n\n  x\n\n\ny\n\n\n\n    x\n x\ny\n",
            "x\n\n  x\n\n\ny\n\n\n\n    x\n x\n\n\n\n    x\n x\ny\n x\ny\n",
        ),
        text(
            "  x\n\ny\n  x\n\n  x\n\ny\n  x\n\n\n",
            "  x\n\ny\n  x\n\n\n",
        ),
        text(
            "y\n\t\tx\n\n\tx\n\t\t\tx\n\n\t\tx\n\n\t\tx\n\n\tx\n\t\t\tx\n\ny\nx\n\tx\nx\n",
            "y\n\t\tx\n\n\tx\n\t\t\tx\n\ny\nx\n\tx\nx\n",
        ),
        text(
            "  x\n  x\nx\n\t\tx\n\n  x\nx\n\t\tx\n\n\n\t\tx\n",
            "  x\n  x\nx\n\t\tx\n\n\n\t\tx\n",
        ),
        text(
            "\tx\n  x\n\t\tx\n\n\t\tx\n\n\t\t\tx\n x\n\tx\n",
            "\tx\n  x\n\t\tx\n\n\tx\n  x\n\t\tx\n\n\t\tx\n\n\t\t\tx\n x\n\t\t\tx\n x\n\tx\n",
        ),
        // No newline at the end of either side.
        text("a\nb\na\nb", "a\nb\na\nb\na\nb"),
        text("a\nb\na\nb\n", "a\nb\na\nb\na\nb"),
    ];
    // A frequent line among unmatched lines, at each side of the
    // thresholds for 63, 64, 255 and 256 lines.
    for (pad, copies, after) in [
        (0, 3, 3),
        (0, 4, 3),
        (54, 8, 3),
        (54, 8, 2),
        (55, 8, 3),
        (55, 15, 3),
        (55, 16, 3),
        (246, 16, 3),
        (247, 16, 3),
        (247, 32, 3),
    ] {
        pairs.push(frequent(pad, copies, after));
    }
    for (before, after) in [(99, 3), (100, 2), (100, 3), (101, 2), (101, 3)] {
        pairs.push(frequent_neighbours(before, after));
    }
    for head in [9, 10, 11, 60] {
        pairs.push(repeated_block(head));
    }
    // More than 20 blank lines and indentation around 200 columns.
    for blanks in [19, 20, 21, 22] {
        let gap = "\n".repeat(blanks);
        pairs.push((
            format!("a\n{gap}\tb\n{gap}c\n"),
            format!("a\n{gap}\tb\n{gap}\tb\n{gap}c\n"),
        ));
    }
    for width in [198, 199, 200, 201, 202] {
        let (deep, deeper) = (" ".repeat(width), " ".repeat(width + 1));
        pairs.push((
            format!("a\n{deep}x\n{deeper}y\nb\n"),
            format!("a\n{deep}x\n{deeper}y\n{deep}x\n{deeper}y\nb\n"),
        ));
    }
    let dir = repository(&pairs)?;
    for flags in PATCH_FLAGS {
        compare(dir.path(), flags)?;
    }
    Ok(())
}

/// With no context an identical tail is cut in 1024-byte blocks before
/// the search, so a line added to a run of equal lines is reported early.
/// Function context turns that off.
#[test]
fn zero_context_drops_a_common_tail_like_git() -> Result {
    let line = "line of text\n";
    let mut pairs = Vec::new();
    // 1023 bytes are not a block. 1024 bytes are one.
    for count in [93, 94, 186, 187] {
        let line = "0123456789\n";
        pairs.push((line.repeat(count), line.repeat(count + 1)));
    }
    pairs.push((
        "fifteen chars..\n".repeat(64),
        "fifteen chars..\n".repeat(65),
    ));
    for count in [78, 79, 150, 300] {
        pairs.push((line.repeat(count), line.repeat(count + 1)));
        pairs.push((line.repeat(count + 2), line.repeat(count)));
        pairs.push((
            format!("{}x\n", line.repeat(count)),
            format!("{}y\n", line.repeat(count + 1)),
        ));
        pairs.push((
            format!("a\nb\n{}", line.repeat(count)),
            format!("b\na\n{}", line.repeat(count)),
        ));
    }
    let dir = repository(&pairs)?;
    for flags in [
        &["-U0"][..],
        &["-U0", "--inter-hunk-context=2"],
        &["-U0", "--minimal"],
        &["-U1"],
    ] {
        compare(dir.path(), flags)?;
    }
    // One function holds the whole run, so that function context shows
    // where the line was added.
    let body = |count: usize| format!("int f()\n{{\n{}}}\n", "  12 text .\n".repeat(count));
    let pairs: Vec<_> = [79, 150, 300]
        .into_iter()
        .map(|count| (body(count), body(count + 1)))
        .collect();
    let dir = repository(&pairs)?;
    compare(dir.path(), &["-U0"])?;
    compare(dir.path(), &["-U0", "--function-context"])?;
    Ok(())
}

/// Two swapped lines, `bulk` common lines, then two random sequences of
/// three symbols that share planted runs of 21 to 40 lines.
fn planted(seed: u64, bulk: usize, core: usize) -> (String, String) {
    let mut r = Lcg(seed);
    let old: Vec<_> = (0..core).map(|_| r.below(3)).collect();
    let mut new: Vec<_> = (0..core).map(|_| r.below(3)).collect();
    let mut at = 0;
    loop {
        at += 60 + r.below(340);
        if at + 400 >= core {
            break;
        }
        let len = 21 + r.below(20);
        new[at..at + len].copy_from_slice(&old[at..at + len]);
    }
    let file = |head: &str, core: &[usize]| {
        let mut text = head.to_owned();
        for line in 0..bulk {
            let _ = writeln!(text, "common {line}");
        }
        for symbol in core {
            let _ = writeln!(text, "{symbol}");
        }
        text
    };
    (file("p\nq\n", &old), file("q\np\n", &new))
}

/// Random lines of three symbols. The new side deletes or inserts one to
/// three lines at 600 places.
fn scattered(seed: u64) -> (String, String) {
    let mut r = Lcg(seed);
    let old: Vec<_> = (0..35_000).map(|_| r.below(3)).collect();
    let mut new = old.clone();
    for _ in 0..600 {
        let at = r.below(new.len());
        let end = (at + 1 + r.below(3)).min(new.len());
        if r.below(2) == 0 {
            new.drain(at..end);
        } else {
            let block: Vec<_> = (at..end).map(|_| r.below(3)).collect();
            new.splice(at..at, block);
        }
    }
    let text = |symbols: &[usize]| symbols.iter().map(|symbol| format!("{symbol}\n")).collect();
    (text(&old), text(&new))
}

/// A costly search stops at 256 edits, at 512 from 65533 lines, and
/// earlier at a long run of equal lines once it is past 256.
#[test]
fn costly_searches_align_like_git() -> Result {
    let pairs = [
        planted(14, 0, 1200),
        planted(11, 31564, 1200),
        planted(11, 31565, 1200),
        planted(12, 31564, 1200),
        scattered(1),
    ];
    let dir = repository(&pairs)?;
    for flags in [&[][..], &["--no-indent-heuristic"], &["--minimal"]] {
        compare(dir.path(), flags)?;
    }
    Ok(())
}

/// A repeated line outside the edited block still contributes to the
/// frequency of an anchor inside it. In the second pair the two blocks
/// cross and only one of them has two globally unique lines.
#[test]
fn anchor_frequencies_include_the_common_ends() -> Result {
    let dir = repository(&[
        ("c\na\nc\n".into(), "a\nc\na\nb\nc\n".into()),
        (
            "d\np\na\nb\nc\nd\nz\n".into(),
            "d\np\nc\nd\ny\nw\na\nb\nz\n".into(),
        ),
    ])?;
    compare(dir.path(), &["--histogram"])?;
    compare(dir.path(), &["--patience"])
}

/// Moving a change next to one on the other side can expose a smaller
/// replacement. The direction of the search matters when its matches cross.
#[test]
fn histogram_slides_expose_matches() -> Result {
    let pairs = [
        ("a\nb\nc\n", "c\nb\na\nc\n"),
        ("a\nc\nb\na\n", "b\na\nb\na\n"),
        // Git keeps the first 'a' as context. Another compaction pass
        // would instead merge the insertions across it.
        ("y\na\nu\nb\nw\nc\n", "c\na\nx\na\nb\nz\nc\n"),
        // A pure insertion can still move the longest rare run.
        ("c\nb\nb\nb\n", "c\nb\nc\nb\nb\n"),
    ]
    .map(|(old, new)| (old.to_owned(), new.to_owned()));
    let dir = repository(&pairs)?;
    compare(dir.path(), &["--histogram"])?;
    compare(dir.path(), &["--histogram", "--no-indent-heuristic", "-U0"])
}

/// Use a small alphabet so unique lines disappear inside recursive gaps.
/// Each generated pair has a stable file number and the same base seed.
#[test]
fn repeated_block_edits_match_git() -> Result {
    let runs = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(48);
    let mut pairs = seeded_pairs(&["a\n", "b\n", "\n", "  b\n", "\t}\n"], 1007, runs, 75);
    for (index, (old, new)) in pairs.iter_mut().enumerate() {
        if index % 2 == 0 {
            old.pop();
        }
        if index % 3 == 0 {
            new.pop();
        }
    }
    // No unique internal anchors. Each shared key exceeds the histogram
    // occurrence limit, forcing both algorithms through their Myers fallback.
    pairs.push((
        format!("head\nold\n{}tail\n", "\n  x\n}\n".repeat(80)),
        format!("head\nnew\n{}tail\n", "}\n\n  x\n".repeat(81)),
    ));
    let dir = repository(&pairs)?;
    for algorithm in [
        "--histogram",
        "--patience",
        "--minimal",
        "--diff-algorithm=myers",
    ] {
        for flags in [
            &["--indent-heuristic"][..],
            &["--no-indent-heuristic", "-U0"],
            &["-w"],
            &["-b"],
            &["--ignore-space-at-eol"],
        ] {
            compare(dir.path(), &[&[algorithm], flags].concat())?;
        }
    }
    Ok(())
}
