//! Core library, property, and boundary tests for PWR-778 (W42-3):
//! - Ref-format `%(describe)` & mailmap atoms
//! - Combined merge diffs & unmerged/gitlink diffstats
//! - `--color-moved-ws` whitespace normalization & indentation-change blocks
//! - `rev-list --filter-print-omitted` & `--objects-edge-aggressive`
//! - Deterministic approxidate & RFC 2822 parsing (`parse_approxidate_at`)

use std::fs;

use crate::common::{Result, git};
use rgit_core::{
    Repository,
    date_format::Date,
    dates::{history_date_at, parse_approxidate_at, parse_date, parse_rfc2822},
    diff_options::moved::{ColorMoved, ColorMovedWs, classify_with_ws},
    log_show::Person,
    ref_format::{Format, RefQuery, RefSource, SortKey},
};

/// REQ-DAG-827: Deterministic approxidate and RFC 2822 parsing with injected `now`,
/// calendar month/year clamping, round-trip formatting, and seeded property checks.
#[test]
fn approxidate_and_rfc2822_property_and_boundary_invariants() -> Result {
    // Anchor: Mon, 14 Dec 2026 17:34:56 UTC == 1797269696
    let anchor = 1_797_269_696_i64;

    // RFC 2822 dates with weekday, without weekday, numeric and named zones.
    assert_eq!(
        parse_date("Mon, 14 Dec 2026 12:34:56 -0500"),
        Some((anchor, -300))
    );
    assert_eq!(
        parse_rfc2822("14 Dec 2026 17:34:56 +0000"),
        Some((anchor, 0))
    );
    assert_eq!(
        parse_rfc2822("Mon, 14 Dec 2026 17:34:56 GMT"),
        Some((anchor, 0))
    );
    assert_eq!(
        parse_rfc2822("Mon, 14 Dec 2026 12:34:56 EST"),
        Some((anchor, -300))
    );
    assert_eq!(
        parse_rfc2822("Thu, 1 Jan 1970 00:00:00 +0000"),
        Some((0, 0))
    );
    assert_eq!(
        parse_approxidate_at("Mon, 14 Dec 2026 12:34:56 -0500", 0),
        Some(anchor)
    );

    // Standard YYYY-MM-DD, YYYY-MM-DD HH:MM:SS, YYYY/MM/DD forms.
    assert_eq!(history_date_at("2026-01-01", anchor), Some(1_767_225_600));
    assert_eq!(history_date_at("2026/01/01", anchor), Some(1_767_225_600));
    assert_eq!(
        history_date_at("2026-01-01 03:04:05", anchor),
        Some(1_767_225_600 + 3 * 3600 + 4 * 60 + 5)
    );
    assert_eq!(
        history_date_at("2026/01/01 03:04:05 -0500", anchor),
        Some(1_767_225_600 + 8 * 3600 + 4 * 60 + 5)
    );
    assert_eq!(history_date_at("2024-02-29", anchor), Some(1_709_164_800));
    assert_eq!(history_date_at("2025-02-29", anchor), None);
    assert_eq!(history_date_at("2026/02/30", anchor), None);

    // Relative & natural phrases against injected `now`.
    assert_eq!(parse_approxidate_at("now", anchor), Some(anchor));
    assert_eq!(
        parse_approxidate_at("today", anchor),
        Some(anchor.div_euclid(86_400) * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("yesterday", anchor),
        Some(anchor - 86_400)
    );
    assert_eq!(
        parse_approxidate_at("15 seconds ago", anchor),
        Some(anchor - 15)
    );
    assert_eq!(
        parse_approxidate_at("10 minutes ago", anchor),
        Some(anchor - 600)
    );
    assert_eq!(
        parse_approxidate_at("3 hours ago", anchor),
        Some(anchor - 3 * 3600)
    );
    assert_eq!(
        parse_approxidate_at("5 days ago", anchor),
        Some(anchor - 5 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("5.days.ago", anchor),
        Some(anchor - 5 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("2 weeks ago", anchor),
        Some(anchor - 14 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("2.weeks.ago", anchor),
        Some(anchor - 14 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("last week", anchor),
        Some(anchor - 7 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("last month", anchor),
        Some(anchor - 30 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("last year", anchor),
        Some(anchor - 365 * 86_400)
    );
    assert_eq!(
        parse_approxidate_at("1 hour 30 minutes ago", anchor),
        Some(anchor - 5400)
    );
    assert_eq!(
        parse_approxidate_at("1 hour and 30 minutes ago", anchor),
        Some(anchor - 5400)
    );
    assert_eq!(
        parse_approxidate_at("2 days 4 hours 5 minutes 6 seconds ago", anchor),
        Some(anchor - (2 * 86_400 + 4 * 3600 + 5 * 60 + 6))
    );

    // Calendar clamping: 2024-03-31 12:00:00Z - 1 month == 2024-02-29 12:00:00Z
    let mar31_leap = parse_date("2024-03-31T12:00:00Z").ok_or("parse mar31")?.0;
    let feb29_leap = parse_date("2024-02-29T12:00:00Z").ok_or("parse feb29")?.0;
    assert_eq!(
        parse_approxidate_at("1 month ago", mar31_leap),
        Some(feb29_leap)
    );
    // 2024-02-29 12:00:00Z - 1 year == 2023-02-28 12:00:00Z
    let feb28_nonleap = parse_date("2023-02-28T12:00:00Z").ok_or("parse feb28")?.0;
    assert_eq!(
        parse_approxidate_at("1 year ago", feb29_leap),
        Some(feb28_nonleap)
    );

    // Invalid and overflow inputs return None cleanly.
    for invalid in [
        "",
        "not a date",
        "ago",
        "last fortnight",
        "-5 days ago",
        "1000000000000000000 years ago",
        "Foo, 14 Dec 2026 12:34:56 +0000",
        "Mon, 32 Dec 2026 12:34:56 +0000",
        "2026-13-01",
        "1 hour and ago",
    ] {
        assert_eq!(parse_approxidate_at(invalid, anchor), None, "{invalid}");
    }

    // Seeded property test: RFC 2822 format -> parse round-trip & relative monotonicity.
    let mut seed = 0x517c_c1b7_2722_0a95_u64;
    let mut next = || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        seed
    };
    let zones = ["+0000", "-0500", "+0530", "+0900", "-0800"];
    for _ in 0..200 {
        // Range: 1975-01-01 .. 2050-01-01
        let ts = 157_766_400_i64 + (next() % 2_366_755_200) as i64;
        let zone = zones[(next() as usize) % zones.len()];
        let person = Person {
            raw: b"",
            name: b"Test",
            email: b"test@example.invalid",
            seconds: ts,
            zone,
        };
        let rendered = Date::Rfc.render_at(&person, ts);
        let parsed = parse_date(&rendered).ok_or("RFC 2822 round-trip must parse")?;
        assert_eq!(parsed.0, ts, "round-trip mismatch for {rendered}");
        assert_eq!(parse_approxidate_at(&rendered, ts + 12345), Some(ts));

        // Relative monotonicity across units.
        let a = parse_approxidate_at("3 hours ago", ts).ok_or("3 hours ago")?;
        let b = parse_approxidate_at("2 days ago", ts).ok_or("2 days ago")?;
        let c = parse_approxidate_at("1 week ago", ts).ok_or("1 week ago")?;
        let d = parse_approxidate_at("2 months ago", ts).ok_or("2 months ago")?;
        let e = parse_approxidate_at("1 year ago", ts).ok_or("1 year ago")?;
        assert!(ts > a && a > b && b > c && c > d && d > e);
    }
    Ok(())
}

#[test]
fn color_moved_ws_modes_and_indentation_block_boundaries() -> Result {
    let eol_patch = "\
diff --git a/f b/f
--- a/f
+++ b/f
@@ -1,4 +1,4 @@
 head
-alpha line number one here   
-alpha line number two here\t
 mid
+alpha line number one here
+alpha line number two here
";
    // Exact mode misses trailing whitespace difference; ignore-space-at-eol detects it.
    let exact = classify_with_ws(
        eol_patch.as_bytes(),
        ColorMoved::Zebra,
        ColorMovedWs::default(),
    );
    assert_eq!(exact[5], None);
    let at_eol = classify_with_ws(
        eol_patch.as_bytes(),
        ColorMoved::Zebra,
        ColorMovedWs::parse(b"ignore-space-at-eol")?,
    );
    assert!(at_eol[5].is_some_and(|m| !m.added));
    assert!(at_eol[8].is_some_and(|m| m.added));

    // ignore-all-space matches internal space removal while ignore-space-change does not.
    let space_patch = "\
@@ -1,3 +1,3 @@
 head
-alpha_beta_gamma_delta_epsilon(a, b)
 mid
+alpha_beta_gamma_delta_epsilon(a,b)
";
    let change = classify_with_ws(
        space_patch.as_bytes(),
        ColorMoved::Zebra,
        ColorMovedWs::parse(b"ignore-space-change")?,
    );
    assert_eq!(change[2], None);
    let all_space = classify_with_ws(
        space_patch.as_bytes(),
        ColorMoved::Zebra,
        ColorMovedWs::parse(b"ignore-all-space")?,
    );
    assert!(all_space[2].is_some());
    assert!(all_space[4].is_some());

    // allow-indentation-change groups uniform indent shift, splits on different indent delta.
    let indent_patch = "\
@@ -1,7 +1,7 @@
 head
-    alpha_block_first_line_here
-    alpha_block_second_line_here
-    beta_block_first_line_here
-    beta_block_second_line_here
 mid
+        alpha_block_first_line_here
+        alpha_block_second_line_here
+  beta_block_first_line_here
+  beta_block_second_line_here
";
    let indent = classify_with_ws(
        indent_patch.as_bytes(),
        ColorMoved::Zebra,
        ColorMovedWs::parse(b"allow-indentation-change")?,
    );
    // Both blocks are moved, and zebra alternates color at the indent-delta boundary.
    assert_eq!(indent[2].map(|m| m.alternative), Some(false));
    assert_eq!(indent[3].map(|m| m.alternative), Some(false));
    assert_eq!(indent[4].map(|m| m.alternative), Some(true));
    assert_eq!(indent[5].map(|m| m.alternative), Some(true));

    // Invalid combinations rejected.
    assert!(ColorMovedWs::parse(b"ignore-space-at-eol,allow-indentation-change").is_err());
    assert!(ColorMovedWs::parse(b"bogus-mode").is_err());
    // `no` resets earlier tokens before setting allow-indentation-change.
    let reset = ColorMovedWs::parse(b"ignore-space-at-eol,no,allow-indentation-change")?;
    assert!(reset.allow_indentation_change && !reset.ignore_space_at_eol);
    Ok(())
}

#[test]
fn ref_format_describe_and_mailmap_core_api_and_sorting() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;
    fs::write(
        root.join(".mailmap"),
        "Canonical Author <canon@example.invalid> <test@example.invalid>\n",
    )?;
    fs::write(root.join("file.txt"), "v1\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "first"])?;
    git(root, &["tag", "-a", "v1.0", "-m", "release 1.0"])?;
    fs::write(root.join("file.txt"), "v2\n")?;
    git(root, &["add", "file.txt"])?;
    git(root, &["commit", "-m", "second"])?;
    git(root, &["tag", "light-v2"])?;

    let repo = Repository::discover_queries(root)?;
    let fmt = Format::parse(
        "%(refname:short)|%(describe)|%(describe:tags)|%(describe:abbrev=0)|%(authorname:mailmap)|%(authoremail:mailmap,trim)|%(authoremail:mailmap,localpart)",
    )?;
    let sort = [SortKey::parse("refname")?];
    let rows = repo.ref_rows(&RefQuery {
        source: RefSource::All,
        patterns: &[],
        include_root: false,
        exclude: &[],
        start_after: None,
        quote: None,
        merged: &[],
        no_merged: &[],
        contains: &[],
        no_contains: &[],
        points_at: &[],
        ignore_case: false,
        sort: &sort,
        count: None,
        format: &fmt,
        config_directory: Some(root),
        config_overrides: &[],
    })?;
    let lines: Vec<String> = rows
        .into_iter()
        .map(String::from_utf8)
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("main|v1.0-1-g"));
    assert!(lines[0].ends_with("|light-v2|v1.0|Canonical Author|canon@example.invalid|canon"));
    assert!(lines[1].starts_with("light-v2|v1.0-1-g"));
    assert_eq!(lines[2], "v1.0|v1.0|v1.0|v1.0|||");
    Ok(())
}
