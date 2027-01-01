//! Wave 23 Lane 4 deterministic scaling, work-count, and dual-hash Git-parity tests:
//! - Packed-refs head/tail bounds & `%(refname:short)` bounded prefix/count queries (n/2n/4n)
//! - Fast tag peeling (`resolve`, `for-each-ref %(*objectname)`, `tag --format`, `--points-at`,
//!   `refs/replace` invalidation) across SHA-1/SHA-256 and files/reftable
//! - Parallel pack-ordered `shortlog` with mailmap caching, trailer deduplication (>16 contacts),
//!   and exact commit-order subject preservation
//! - Commit-graph Bloom-filtered & parallel `cherry` / `rev-list --cherry-mark` (including
//!   n/2n/4n disjoint-path tree-read bounds, empty commits, merges, and corrupt-graph fail-closed)
//! - `PointIndex::mark_present` windowed lookup and clustered offset lookup parity

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, ObjectId, Repository,
    mailmap::Mailmap,
    ref_format::{Format, RefQuery, RefSource},
    rev_list::{PatchEquivalence, RevListOptions},
    shortlog::{Group, ShortlogOptions},
    store::{hotpath_counters, reset_hotpath_counters},
    trailers,
};
use std::{fs, io::Write, path::Path, process::Stdio};

fn bulk_refs(root: &Path, lines: &str) -> Result {
    let mut child = git_command(root)
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(lines.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

fn fast_import(root: &Path, stream: &str) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(stream.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

fn rows_as_output(rows: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        out.extend_from_slice(row);
        out.push(b'\n');
    }
    out
}

fn ref_query<'a>(
    source: RefSource,
    patterns: &'a [Vec<u8>],
    count: Option<usize>,
    format: &'a Format,
    points_at: &'a [&'a BStr],
) -> RefQuery<'a> {
    RefQuery {
        source,
        patterns,
        include_root: false,
        exclude: &[],
        start_after: None,
        quote: None,
        merged: &[],
        no_merged: &[],
        contains: &[],
        no_contains: &[],
        points_at,
        ignore_case: false,
        sort: &[],
        count,
        format,
        config_directory: None,
        config_overrides: &[],
    }
}

#[test]
fn packed_refs_count_short_and_tag_peel_scale_sublinearly_n_2n_4n_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut count_short_bytes = Vec::new();
        let mut single_tag_bytes = Vec::new();
        let mut resolve_peel_bytes = Vec::new();

        for n in [200usize, 400, 800] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
            git(root, &["config", "user.name", "Wave23"])?;
            git(root, &["config", "user.email", "wave23@example.invalid"])?;
            git(root, &["commit", "--allow-empty", "-qm", "root"])?;
            let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_owned();

            // Create an annotated tag and a colliding branch+tag pair to verify
            // exact `%(refname:short)` ambiguity disambiguation under bounded queries.
            git(root, &["tag", "-a", "-m", "release", "v1.0"])?;
            let tag_oid = String::from_utf8(git(root, &["rev-parse", "refs/tags/v1.0"])?.stdout)?
                .trim()
                .to_owned();
            let mut batch = String::new();
            batch.push_str(&format!("create refs/heads/aa_dup {head}\n"));
            batch.push_str(&format!("create refs/tags/aa_dup {tag_oid}\n"));
            for i in 0..n {
                batch.push_str(&format!("create refs/heads/b_{i:05} {head}\n"));
                batch.push_str(&format!("create refs/tags/t_{i:05} {tag_oid}\n"));
            }
            bulk_refs(root, &batch)?;
            git(root, &["pack-refs", "--all"])?;
            let packed_len = fs::metadata(root.join(".git/packed-refs"))?.len() as usize;

            let repo = Repository::discover_history(root)?;

            // 1) `for-each-ref --count=16 --format="%(refname:short) %(objectname)"`
            //    must stay bounded (never read full packed-refs) and match Git exactly.
            let fmt_short = Format::parse("%(refname:short) %(objectname)")?;
            reset_hotpath_counters();
            let rows = repo.ref_rows(&ref_query(RefSource::All, &[], Some(16), &fmt_short, &[]))?;
            let hp = hotpath_counters();
            let expected = git(
                root,
                &[
                    "for-each-ref",
                    "--count=16",
                    "--format=%(refname:short) %(objectname)",
                ],
            )?
            .stdout;
            assert_eq!(
                rows_as_output(&rows),
                expected,
                "{hash} n={n}: count+short parity"
            );
            let cap = if n >= 400 { packed_len / 2 } else { packed_len };
            assert!(
                hp.packed_refs_bytes < cap,
                "{hash} n={n}: count+short read {} bytes of {packed_len} (cap {cap})",
                hp.packed_refs_bytes
            );
            count_short_bytes.push(hp.packed_refs_bytes);

            // 2) `tag -l --format="%(refname:short) %(*objectname)" v1.0`
            //    must stay O(log n) on packed-refs and read 0 ODB objects.
            let fmt_tag = Format::parse("%(refname:short) %(*objectname)")?;
            let pats = vec![b"v1.0".to_vec()];
            reset_hotpath_counters();
            let tag_rows =
                repo.ref_rows(&ref_query(RefSource::Tags, &pats, None, &fmt_tag, &[]))?;
            let hp_tag = hotpath_counters();
            let expected_tag = git(
                root,
                &[
                    "tag",
                    "-l",
                    "--format=%(refname:short) %(*objectname)",
                    "v1.0",
                ],
            )?
            .stdout;
            assert_eq!(
                rows_as_output(&tag_rows),
                expected_tag,
                "{hash} n={n}: single tag short+peel parity"
            );
            assert_eq!(
                hp_tag.object_reads, 0,
                "{hash} n={n}: peeled annotated tag should not read ODB objects"
            );
            assert_eq!(
                hp_tag.odb_opens, 0,
                "{hash} n={n}: peeled annotated tag should not eagerly open ODB"
            );
            single_tag_bytes.push(hp_tag.packed_refs_bytes);

            // 3) `rev-parse v1.0^{commit}` must not scan full packed-refs.
            reset_hotpath_counters();
            let resolved = repo.resolve(BStr::new("v1.0^{commit}"))?;
            let hp_res = hotpath_counters();
            assert_eq!(resolved.to_string(), head, "{hash} n={n}: v1.0^{{commit}}");
            if n >= 800 {
                assert!(
                    hp_res.packed_refs_bytes < packed_len / 2,
                    "{hash} n={n}: resolve v1.0^{{commit}} read {} bytes of {packed_len}",
                    hp_res.packed_refs_bytes
                );
            }
            resolve_peel_bytes.push(hp_res.packed_refs_bytes);
        }

        // Verify sub-linear growth from n -> 4n (4x refs must NOT cause 3x+ packed-refs bytes).
        assert!(
            count_short_bytes[2] <= count_short_bytes[0].saturating_mul(2).max(16 * 1024),
            "{hash}: count+short bytes grew super-logarithmically: {count_short_bytes:?}"
        );
        assert!(
            single_tag_bytes[2] <= single_tag_bytes[0].saturating_mul(2).max(32 * 1024),
            "{hash}: single tag peel bytes grew super-logarithmically: {single_tag_bytes:?}"
        );
        assert!(
            resolve_peel_bytes[2] <= resolve_peel_bytes[0].saturating_mul(2).max(32 * 1024),
            "{hash}: resolve peel bytes grew super-logarithmically: {resolve_peel_bytes:?}"
        );
    }
    Ok(())
}

#[test]
fn tag_peeling_parity_files_reftable_replace_and_non_commit_targets_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let mut init = vec!["init", "-q", "-b", "main", "--object-format", hash];
            if backend == "reftable" {
                init.extend(["--ref-format", "reftable"]);
            }
            git(root, &init)?;
            git(root, &["config", "user.name", "Wave23"])?;
            git(root, &["config", "user.email", "wave23@example.invalid"])?;
            fs::write(root.join("a.txt"), b"hello\n")?;
            git(root, &["add", "a.txt"])?;
            git(root, &["commit", "-qm", "c1"])?;
            fs::write(root.join("a.txt"), b"hello world\n")?;
            git(root, &["add", "a.txt"])?;
            git(root, &["commit", "-qm", "c2"])?;

            let c1 = String::from_utf8(git(root, &["rev-parse", "HEAD~1"])?.stdout)?
                .trim()
                .to_owned();
            let c2 = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_owned();
            let tree = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout)?
                .trim()
                .to_owned();
            let blob = String::from_utf8(git(root, &["rev-parse", "HEAD:a.txt"])?.stdout)?
                .trim()
                .to_owned();

            // Annotated tag -> commit, nested tag -> tag -> commit, tag -> tree, tag -> blob, lightweight tag.
            git(root, &["tag", "-a", "-m", "t1", "ann-c2", &c2])?;
            git(root, &["tag", "-a", "-m", "nested", "nested-tag", "ann-c2"])?;
            git(root, &["tag", "-a", "-m", "tree-tag", "tag-tree", &tree])?;
            git(root, &["tag", "-a", "-m", "blob-tag", "tag-blob", &blob])?;
            git(root, &["tag", "light-c1", &c1])?;
            if backend == "files" {
                git(root, &["pack-refs", "--all"])?;
            }
            // Add one loose annotated tag after pack-refs to test mixed loose+packed peeling.
            git(root, &["tag", "-a", "-m", "loose", "loose-c1", &c1])?;

            let repo = Repository::discover_history(root)?;

            // Verify `resolve` across all peel suffixes against black-box C Git.
            for expr in [
                "ann-c2^{}",
                "ann-c2^{commit}",
                "ann-c2^{tree}",
                "ann-c2^{tag}",
                "ann-c2^0",
                "ann-c2~1",
                "nested-tag^{}",
                "nested-tag^{commit}",
                "nested-tag~1",
                "tag-tree^{}",
                "tag-tree^{tree}",
                "tag-blob^{}",
                "tag-blob^{blob}",
                "light-c1^{commit}",
                "loose-c1^{commit}",
            ] {
                let got = repo.resolve(BStr::new(expr))?.to_string();
                let exp = String::from_utf8(git(root, &["rev-parse", expr])?.stdout)?
                    .trim()
                    .to_owned();
                assert_eq!(got, exp, "{hash}/{backend}: rev-parse {expr}");
            }

            // Invalid peel suffixes must still fail closed.
            assert!(
                repo.resolve(BStr::new("tag-tree^{commit}")).is_err(),
                "{hash}/{backend}: tag-tree^{{commit}} must fail"
            );
            assert!(
                repo.resolve(BStr::new("tag-blob^{commit}")).is_err(),
                "{hash}/{backend}: tag-blob^{{commit}} must fail"
            );

            // `for-each-ref` + `tag -l --points-at` parity.
            let fmt = Format::parse("%(objectname) %(*objectname) %(refname:short)")?;
            let rows = repo.ref_rows(&ref_query(RefSource::Tags, &[], None, &fmt, &[]))?;
            let exp = git(
                root,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(*objectname) %(refname:short)",
                    "refs/tags",
                ],
            )?
            .stdout;
            assert_eq!(
                rows_as_output(&rows),
                exp,
                "{hash}/{backend}: for-each-ref tag peel parity"
            );

            let target = [BStr::new(c2.as_bytes())];
            let pts_fmt = Format::parse("%(refname:short)")?;
            let pts = repo.ref_rows(&ref_query(RefSource::Tags, &[], None, &pts_fmt, &target))?;
            let exp_pts = git(root, &["tag", "-l", "--points-at", &c2])?.stdout;
            assert_eq!(
                rows_as_output(&pts),
                exp_pts,
                "{hash}/{backend}: --points-at parity"
            );

            // Replace ref overriding `ann-c2` must invalidate the cached packed-refs peel!
            let ann_oid = String::from_utf8(git(root, &["rev-parse", "refs/tags/ann-c2"])?.stdout)?
                .trim()
                .to_owned();
            let repl_tag =
                String::from_utf8(git(root, &["rev-parse", "refs/tags/loose-c1"])?.stdout)?
                    .trim()
                    .to_owned();
            git(
                root,
                &["update-ref", &format!("refs/replace/{ann_oid}"), &repl_tag],
            )?;
            let repo2 = Repository::discover_history(root)?;
            let got_repl = repo2.resolve(BStr::new("ann-c2^{commit}"))?.to_string();
            let exp_repl = String::from_utf8(git(root, &["rev-parse", "ann-c2^{commit}"])?.stdout)?
                .trim()
                .to_owned();
            assert_eq!(
                got_repl, exp_repl,
                "{hash}/{backend}: replace ref must override packed-refs peel on resolve"
            );
            assert_eq!(got_repl, c1);

            let rows2 = repo2.ref_rows(&ref_query(RefSource::Tags, &[], None, &fmt, &[]))?;
            let ann_row = rows2
                .iter()
                .find(|row| row.ends_with(b" ann-c2"))
                .ok_or("missing ann-c2 row")?;
            assert_eq!(
                String::from_utf8_lossy(ann_row),
                format!("{ann_oid} {c1} ann-c2"),
                "{hash}/{backend}: replace ref must override cached peel on for-each-ref"
            );
        }
    }
    Ok(())
}

#[test]
fn shortlog_parallel_pack_order_mailmap_and_trailers_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;

        // Build 180 packed commits (> 128 parallel threshold) with multiple authors,
        // mailmap remappings, duplicate trailers, and >16 trailers on one commit.
        let mut stream = String::new();
        let mailmap_text = concat!(
            "Canonical Alice <alice@kernel.example> <a.old@example.com>\n",
            "Canonical Bob <bob@kernel.example> Old Bob <b.old@example.com>\n",
        );
        stream.push_str(&format!(
            "blob\nmark :1\ndata {}\n{mailmap_text}\n",
            mailmap_text.len()
        ));
        let authors = [
            ("Alice Old", "a.old@example.com"),
            ("Canonical Alice", "alice@kernel.example"),
            ("Old Bob", "b.old@example.com"),
            ("Carol Dev", "carol@example.org"),
            ("Dave Ops", "dave@example.net"),
        ];
        for i in 0..180usize {
            let (aname, aemail) = authors[i % authors.len()];
            let (cname, cemail) = authors[(i + 1) % authors.len()];
            let ts = 1_700_000_000 + i * 60;
            let mut msg = format!("subject {i:03}\n\nBody line {i}.\n\n");
            msg.push_str(&format!("Signed-off-by: {aname} <{aemail}>\n"));
            msg.push_str(&format!("Signed-off-by: {aname} <{aemail}>\n")); // duplicate in same commit
            if i == 77 {
                // > 16 distinct contacts in one commit to exercise seen_small -> seen_large switch.
                for k in 0..22 {
                    msg.push_str(&format!(
                        "Signed-off-by: Reviewer {k:02} <r{k:02}@example.test>\n"
                    ));
                }
                msg.push_str("Signed-off-by: plain-non-contact-value\n");
            } else if i % 3 == 0 {
                msg.push_str("Signed-off-by: Old Bob <b.old@example.com>\n");
            }
            stream.push_str(&format!(
                "commit refs/heads/main\nauthor {aname} <{aemail}> {ts} +0000\ncommitter {cname} <{cemail}> {ts} +0000\ndata {}\n{msg}",
                msg.len()
            ));
            if i == 0 {
                stream.push_str("M 100644 :1 .mailmap\n");
            }
            stream.push('\n');
        }
        fast_import(root, &stream)?;
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["repack", "-adq"])?;

        let repo = Repository::discover_history(root)?;
        let mailmap = Mailmap::from_config(&repo, root, &[], None, None)?;
        let tcfg = trailers::Config::default();

        // 1) Author summary (`shortlog -sne`)
        let got = repo.shortlog_grouped(
            &[BStr::new("HEAD")],
            &ShortlogOptions {
                include_email: true,
                by_count: true,
                summary_only: true,
                groups: &[],
            },
            &mailmap,
            &tcfg,
        )?;
        let exp = String::from_utf8(git(root, &["shortlog", "-sne", "HEAD"])?.stdout)?;
        let got_fmt: String = got
            .iter()
            .map(|a| format!("{:6}\t{}\n", a.count, String::from_utf8_lossy(&a.author)))
            .collect();
        assert_eq!(got_fmt, exp, "{hash}: shortlog -sne parity");

        // 2) Trailer group (`shortlog -sn --group=trailer:Signed-off-by`)
        let sob_groups = [Group::Trailer(b"Signed-off-by")];
        let got_sob = repo.shortlog_grouped(
            &[BStr::new("HEAD")],
            &ShortlogOptions {
                include_email: false,
                by_count: true,
                summary_only: true,
                groups: &sob_groups,
            },
            &mailmap,
            &tcfg,
        )?;
        let exp_sob = String::from_utf8(
            git(
                root,
                &["shortlog", "-sn", "--group=trailer:Signed-off-by", "HEAD"],
            )?
            .stdout,
        )?;
        let got_sob_fmt: String = got_sob
            .iter()
            .map(|a| format!("{:6}\t{}\n", a.count, String::from_utf8_lossy(&a.author)))
            .collect();
        assert_eq!(
            got_sob_fmt, exp_sob,
            "{hash}: shortlog -sn --group=trailer:Signed-off-by"
        );

        // 3) Non-summary with subjects (exact commit order under parallel pack-ordered reading!)
        let got_full = repo.shortlog_grouped(
            &[BStr::new("HEAD")],
            &ShortlogOptions {
                include_email: false,
                by_count: false,
                summary_only: false,
                groups: &[],
            },
            &mailmap,
            &tcfg,
        )?;
        let exp_full = String::from_utf8(git(root, &["shortlog", "HEAD"])?.stdout)?;
        let mut rendered = String::new();
        for group in &got_full {
            rendered.push_str(&format!(
                "{} ({}):\n",
                String::from_utf8_lossy(&group.author),
                group.count
            ));
            for subj in &group.subjects {
                rendered.push_str(&format!("      {}\n", String::from_utf8_lossy(subj)));
            }
            rendered.push('\n');
        }
        assert_eq!(rendered, exp_full, "{hash}: shortlog subject order parity");
    }
    Ok(())
}

#[test]
fn cherry_bloom_disjoint_scaling_empty_commits_and_corrupt_graph_fail_closed_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut tree_reads_by_n = Vec::new();
        for n in [40usize, 80, 160] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
            git(root, &["config", "user.name", "Wave23"])?;
            git(root, &["config", "user.email", "wave23@example.invalid"])?;
            fs::write(root.join("shared.txt"), b"base\n")?;
            fs::write(root.join("other.txt"), b"base\n")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "base"])?;
            git(root, &["checkout", "-qb", "topic"])?;

            // Topic has 2 commits touching `shared.txt`: one will be cherry-picked to main, one unique.
            fs::write(root.join("shared.txt"), b"base\npick1\n")?;
            git(root, &["add", "shared.txt"])?;
            git(root, &["commit", "-qm", "topic pick 1"])?;
            let pick1 = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_owned();

            fs::write(root.join("shared.txt"), b"base\npick1\nunique2\n")?;
            git(root, &["add", "shared.txt"])?;
            git(root, &["commit", "-qm", "topic unique 2"])?;

            // Main gets `n` commits touching ONLY `other.txt` + cherry-pick of `pick1`.
            git(root, &["checkout", "-q", "main"])?;
            for i in 0..n {
                fs::write(root.join("other.txt"), format!("line {i}\n"))?;
                git(root, &["add", "other.txt"])?;
                git(root, &["commit", "-qm", &format!("main other {i}")])?;
            }
            git(root, &["cherry-pick", "-x", &pick1])?;
            git(root, &["repack", "-adq"])?;
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;

            let repo = Repository::discover_history(root)?;
            reset_hotpath_counters();
            let (rows, perf) = rgit_core::measure_status_perf(|| {
                repo.cherry(
                    Some(BStr::new("main")),
                    Some(BStr::new("topic")),
                    None,
                    false,
                )
            });
            let rows = rows?;
            let hp = hotpath_counters();
            let healthy_pack_reads = hp.pack_record_reads;
            let got: String = rows
                .iter()
                .map(|r| format!("{} {}\n", if r.equivalent { '-' } else { '+' }, r.id))
                .collect();
            let exp = String::from_utf8(git(root, &["cherry", "main", "topic"])?.stdout)?;
            assert_eq!(got, exp, "{hash} n={n}: cherry parity");
            assert!(
                perf.tree_reads > 0 && healthy_pack_reads > 0,
                "{hash} n={n}: expected nonzero reads: perf={perf:?} hp={hp:?}"
            );
            tree_reads_by_n.push(perf.tree_reads);

            // Also verify `rev-list --cherry-mark` parity.
            let rl = repo.rev_list(
                &[BStr::new("main...topic")],
                &RevListOptions {
                    cherry: PatchEquivalence::Mark,
                    ..Default::default()
                },
                GraphLimits::default(),
            )?;
            let got_rl: String = rl
                .commits
                .iter()
                .map(|c| {
                    let prefix = if c.equivalent { '=' } else { '+' };
                    format!("{prefix}{}\n", c.id)
                })
                .collect();
            let exp_rl = String::from_utf8(
                git(root, &["rev-list", "--cherry-mark", "main...topic"])?.stdout,
            )?;
            assert_eq!(
                got_rl, exp_rl,
                "{hash} n={n}: rev-list --cherry-mark parity"
            );

            // At n=40, also verify corrupt BIDX Bloom lookup fallback, replacement/
            // core.commitGraph=false disabling, and empty commits.
            if n == 40 {
                // Corrupt every BIDX offset entry to 0xFFFF_FFFF so a referenced
                // Bloom lookup is guaranteed to fail closed and re-diff skipped trees.
                let graph_path = root.join(".git/objects/info/commit-graph");
                let good_cg = fs::read(&graph_path)?;
                let mut bad_cg = good_cg.clone();
                let chunks = bad_cg[6] as usize;
                let mut bidx_span = None;
                for c in 0..chunks {
                    let off = 8 + c * 12;
                    let next_off = off + 12;
                    if &bad_cg[off..off + 4] == b"BIDX" {
                        let start =
                            u64::from_be_bytes(bad_cg[off + 4..off + 12].try_into()?) as usize;
                        let end =
                            u64::from_be_bytes(bad_cg[next_off + 4..next_off + 12].try_into()?)
                                as usize;
                        bidx_span = Some((start, end));
                        break;
                    }
                }
                let (bidx_start, bidx_end) = bidx_span.ok_or("missing BIDX chunk")?;
                bad_cg[bidx_start..bidx_end].fill(0xff);
                fs::remove_file(&graph_path)?;
                fs::write(&graph_path, &bad_cg)?;
                reset_hotpath_counters();
                let repo_corrupt = Repository::discover_history(root)?;
                let rows_corrupt = repo_corrupt.cherry(
                    Some(BStr::new("main")),
                    Some(BStr::new("topic")),
                    None,
                    false,
                )?;
                let corrupt_reads = hotpath_counters().pack_record_reads;
                let got_corrupt: String = rows_corrupt
                    .iter()
                    .map(|r| format!("{} {}\n", if r.equivalent { '-' } else { '+' }, r.id))
                    .collect();
                assert_eq!(
                    got_corrupt, exp,
                    "{hash}: corrupt BIDX Bloom offset must fail closed to full parity"
                );
                assert!(
                    corrupt_reads > healthy_pack_reads + 20,
                    "{hash}: corrupt BIDX must trigger full tree fallback (corrupt={corrupt_reads}, healthy={healthy_pack_reads})"
                );

                // Restore valid graph and verify `core.commitGraph=false` disables
                // Bloom pruning cleanly (reading trees directly with exact parity).
                fs::remove_file(&graph_path)?;
                fs::write(&graph_path, &good_cg)?;
                git(root, &["config", "core.commitGraph", "false"])?;
                reset_hotpath_counters();
                let repo_nocg = Repository::discover_history(root)?;
                let rows_nocg = repo_nocg.cherry(
                    Some(BStr::new("main")),
                    Some(BStr::new("topic")),
                    None,
                    false,
                )?;
                let nocg_reads = hotpath_counters().pack_record_reads;
                let got_nocg: String = rows_nocg
                    .iter()
                    .map(|r| format!("{} {}\n", if r.equivalent { '-' } else { '+' }, r.id))
                    .collect();
                assert_eq!(
                    got_nocg, exp,
                    "{hash}: core.commitGraph=false cherry parity"
                );
                assert!(
                    nocg_reads > healthy_pack_reads + 20,
                    "{hash}: core.commitGraph=false must bypass Bloom pruning (nocg={nocg_reads}, healthy={healthy_pack_reads})"
                );
                git(root, &["config", "--unset", "core.commitGraph"])?;
                let _ = fs::remove_file(&graph_path);

                // Empty commits on both sides must match Git (Bloom disables cleanly).
                git(root, &["checkout", "-q", "topic"])?;
                git(root, &["commit", "--allow-empty", "-qm", "empty-topic"])?;
                git(root, &["checkout", "-q", "main"])?;
                git(root, &["commit", "--allow-empty", "-qm", "empty-main"])?;
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--changed-paths"],
                )?;
                let repo_empty = Repository::discover_history(root)?;
                let rows_empty = repo_empty.cherry(
                    Some(BStr::new("main")),
                    Some(BStr::new("topic")),
                    None,
                    false,
                )?;
                let got_empty: String = rows_empty
                    .iter()
                    .map(|r| format!("{} {}\n", if r.equivalent { '-' } else { '+' }, r.id))
                    .collect();
                let exp_empty = String::from_utf8(git(root, &["cherry", "main", "topic"])?.stdout)?;
                assert_eq!(got_empty, exp_empty, "{hash}: empty commit cherry parity");
            }
        }

        // Bloom filter must keep tree reads flat/bounded as unrelated upstream commits grow 4x!
        assert!(
            tree_reads_by_n[2] <= tree_reads_by_n[0].saturating_add(30),
            "{hash}: cherry Bloom filter failed to skip disjoint upstream trees: {tree_reads_by_n:?}"
        );
    }
    Ok(())
}

#[test]
fn point_index_windowed_mark_present_and_clustered_read_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;

        // Build a sparse pack with ~20,000 unique blobs in a base commit plus
        // 80 packed commits so `pending.len() == 80 > 64` AND
        // `80 * 2048 < count * width / 2`, genuinely executing the
        // `mark_present_windowed_slice` branch for both SHA-1 and SHA-256.
        let mut stream = String::with_capacity(1024 * 1024);
        stream.push_str(
            "commit refs/heads/main\nmark :1\ncommitter Wave23 <w23@example.invalid> 1700000000 +0000\ndata 4\nseed\n",
        );
        for b in 0..20_000usize {
            let payload = format!("b{b:05}");
            stream.push_str(&format!(
                "M 100644 inline d{:02}/f{b:05}\ndata {}\n{payload}\n",
                b % 50,
                payload.len(),
            ));
        }
        for i in 1..=80usize {
            let body = format!("payload-{i:04}\n");
            let msg = format!("commit {i:04}\n");
            let from_line = if i == 1 { "from :1\n" } else { "" };
            stream.push_str(&format!(
                "commit refs/heads/main\ncommitter Wave23 <w23@example.invalid> {} +0000\ndata {}\n{msg}{from_line}M 100644 inline hot.txt\ndata {}\n{body}\n",
                1_700_000_000 + i,
                msg.len(),
                body.len(),
            ));
        }
        fast_import(root, &stream)?;
        git(root, &["repack", "-adq"])?;

        // Add 2 loose commits on top (still indexed by commit-graph) so the
        // windowed pack coverage pass exercises BOTH pack hits (81) and pack
        // misses (2, resolved via loose objects).
        let mut loose_stream = String::new();
        for i in 81..=82usize {
            let body = format!("loose-{i:04}\n");
            let msg = format!("loose {i:04}\n");
            let from_line = if i == 81 {
                "from refs/heads/main^0\n"
            } else {
                ""
            };
            loose_stream.push_str(&format!(
                "commit refs/heads/main\ncommitter Wave23 <w23@example.invalid> {} +0000\ndata {}\n{msg}{from_line}M 100644 inline hot.txt\ndata {}\n{body}\n",
                1_700_000_000 + i,
                msg.len(),
                body.len(),
            ));
        }
        fast_import(root, &loose_stream)?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let repo = Repository::discover_history(root)?;
        let listed = repo.rev_list(
            &[BStr::new("HEAD")],
            &RevListOptions::default(),
            GraphLimits::default(),
        )?;
        let exp: Vec<ObjectId> = String::from_utf8(git(root, &["rev-list", "HEAD"])?.stdout)?
            .lines()
            .map(|l| ObjectId::from_hex(l.as_bytes()).map_err(Into::into))
            .collect::<Result<_>>()?;
        let got: Vec<ObjectId> = listed.commits.iter().map(|c| c.id).collect();
        assert_eq!(
            got, exp,
            "{hash}: sparse windowed mark_present rev-list parity"
        );
        assert_eq!(got.len(), 83);

        // Shortlog exercises `batch_locate_packed_for_read` + clustered offset reads.
        let summary = repo.shortlog(BStr::new("HEAD"), false, true, true)?;
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].count, 83, "{hash}: 83 commits summarized");
    }
    Ok(())
}
