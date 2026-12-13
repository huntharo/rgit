//! PWR-692. Clean-room fixtures for object plumbing and maintenance.
//! Compare observable object sets, not compression choices or pack IDs.
use crate::{
    odb_pack_gc_p0_matrix::{
        HASHES, PACK, commit, compare, digest, inspect, native, packs, pipe, reference, reject,
        replace, repo, success, verify,
    },
    support::{Result, git, git_command, rgit, same},
};
use std::{fs, path::Path};
use tempfile::tempdir;

fn equal_input(root: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let expected = success(pipe(root, false, args, input)?, args)?;
    let actual = success(pipe(root, true, args, input)?, args)?;
    assert_eq!(actual, expected, "{args:?}");
    Ok(actual)
}

fn blob(root: &Path, data: &[u8]) -> Result<String> {
    let args = ["hash-object", "-w", "--stdin"];
    Ok(
        String::from_utf8(success(pipe(root, false, &args, data)?, &args)?)?
            .trim()
            .to_owned(),
    )
}

fn loose(root: &Path, id: &str) -> std::path::PathBuf {
    root.join(".git/objects").join(&id[..2]).join(&id[2..])
}

const ALL: &[&str] = &["cat-file", "--batch-all-objects", "--batch-check"];

// upstream=t1006
#[test]
fn cat_file_batch_framing_selection_and_misses() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        git(root, &["tag", "-am", "annotated", "v1"])?;
        let missing = "1".repeat(reference(root, &["rev-parse", "HEAD"])?.len());
        let help = git_command(root).args(["cat-file", "-h"]).output()?;
        let filter_supported = String::from_utf8_lossy(&help.stdout).contains("filter <args>");
        for packed in [false, true] {
            if packed {
                git(root, &["repack", "-ad"])?;
            }
            for name in ["HEAD", "HEAD:tiny", "v1", &missing, "no-such-name"] {
                same(root, &["cat-file", "-e", name])?;
            }
            equal_input(
                root,
                &[
                    "cat-file",
                    "--batch-check=%%(objectname) %(objecttype) [%(rest)]",
                ],
                b"HEAD  note here\nunknown extra\nHEAD:tiny\titem\n",
            )?;
            for flag in ["-z", "-Z"] {
                equal_input(
                    root,
                    &["cat-file", "--batch", flag],
                    b"HEAD:tiny\0HEAD:dir/data\0missing\0",
                )?;
            }
            for filter in [
                "--filter=blob:none",
                "--filter=blob:limit=4",
                "--filter=object:type=tree",
            ] {
                let all = ["cat-file", "--batch-all-objects", "--batch-check", filter];
                if !filter_supported {
                    let records = reference(root, ALL)?;
                    let mut expected = String::new();
                    for line in records.lines() {
                        let mut fields = line.split_whitespace().skip(1);
                        let kind = fields.next().ok_or("type")?;
                        let size = fields.next().ok_or("size")?.parse::<u64>()?;
                        let keep = match filter {
                            "--filter=blob:none" => kind != "blob",
                            "--filter=blob:limit=4" => kind != "blob" || size < 4,
                            _ => kind == "tree",
                        };
                        if keep {
                            expected.push_str(line);
                            expected.push('\n');
                        }
                    }
                    assert_eq!(native(root, &all)?, expected.as_bytes());
                    continue;
                }
                same(root, &all)?;
                equal_input(
                    root,
                    &["cat-file", "--batch-check", filter],
                    b"v1\nHEAD\nHEAD:tiny\nHEAD:dir\nHEAD:dir/data\n",
                )?;
            }
        }
        same(root, &["cat-file", "-e", "-p", "HEAD"])?;
        same(root, &["cat-file", "--buffer", "commit", "HEAD"])?;
    }
    Ok(())
}

// upstream=t1017
#[test]
fn remote_info_at_local_peer_never_imports_objects() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        let peer = root.join("peer");
        git(root, &["init", "-q", "--object-format", hash, "peer"])?;
        git(root, &["remote", "add", "origin", "./peer"])?;
        let remote = blob(&peer, b"only the peer has this")?;
        let missing = "2".repeat(remote.len());
        let query = format!("remote-object-info origin {remote} {missing}");
        let args = ["cat-file", "--batch-command"];
        reject(root, &args, format!("{query}\n").as_bytes())?;
        git(&peer, &["config", "transfer.advertiseObjectInfo", "true"])?;
        reject(
            root,
            &["-c", "protocol.version=0", "cat-file", "--batch-command"],
            format!("{query}\n").as_bytes(),
        )?;
        // Some Git versions lack the batch command. In that case the
        // same peer's ordinary batch-check is an independent metadata oracle.
        let request = format!("{query}\n");
        let c_git = pipe(root, false, &args, request.as_bytes())?;
        let expected = if !c_git.status.success()
            && String::from_utf8_lossy(&c_git.stderr).contains("unknown command")
        {
            eprintln!("C Git lacks remote-object-info, checking the peer directly");
            let local = ["cat-file", "--batch-check"];
            success(
                pipe(
                    &peer,
                    false,
                    &local,
                    format!("{remote}\n{missing}\n").as_bytes(),
                )?,
                &local,
            )?
        } else {
            success(c_git, &args)?
        };
        let unbuffered = ["cat-file", "--batch-command", "--no-buffer"];
        assert_eq!(
            success(
                pipe(root, true, &unbuffered, request.as_bytes())?,
                &unbuffered
            )?,
            expected
        );
        let buffered = [
            "cat-file",
            "--batch-command=%(objectname) %(objecttype) %(objectsize)",
            "--buffer",
            "-Z",
        ];
        let input = format!("info HEAD\0{query}\0flush\0info {remote}\0");
        let mut replies = success(pipe(root, false, &args, b"info HEAD\n")?, &args)?;
        replies.extend(expected);
        replies.extend(format!("{remote} missing\n").as_bytes());
        for byte in &mut replies {
            if *byte == b'\n' {
                *byte = 0;
            }
        }
        assert_eq!(
            success(pipe(root, true, &buffered, input.as_bytes())?, &buffered)?,
            replies
        );
        reject(root, &args, b"remote-object-info origin HEAD\n")?;
        assert!(!loose(root, &remote).exists());
    }
    Ok(())
}

// upstream=t1007
#[test]
fn hash_object_conversions_and_path_streams() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        fs::write(root.join(".gitattributes"), b"*.txt text\n")?;
        let bytes = b"two\r\nlines\r\n";
        fs::write(root.join("two words.txt"), bytes)?;
        let filtered = equal_input(root, &["hash-object", "--path=alias.txt", "--stdin"], bytes)?;
        let raw = equal_input(root, &["hash-object", "--stdin", "--no-filters"], bytes)?;
        assert_ne!(filtered, raw);
        assert_eq!(
            equal_input(root, &["hash-object", "--stdin", "two words.txt"], bytes)?,
            [raw, filtered].concat()
        );
        let paths = b"\"two words.txt\"\ntiny\n";
        equal_input(
            root,
            &["hash-object", "--stdin-paths", "--no-filters"],
            paths,
        )?;
        let ids = equal_input(root, &["hash-object", "--stdin-paths"], paths)?;
        let write = ["hash-object", "--stdin-paths", "-w"];
        assert_eq!(success(pipe(root, true, &write, paths)?, &write)?, ids);
        let id = std::str::from_utf8(&ids)?.lines().next().ok_or("blob")?;
        assert_eq!(
            git(root, &["cat-file", "blob", id])?.stdout,
            b"two\nlines\n"
        );
        reject(root, &["hash-object", "--stdin-paths", "--stdin"], b"")?;
        reject(
            root,
            &["hash-object", "--path=tiny", "--no-filters", "tiny"],
            b"",
        )?;
        for kind in ["tree", "tag", "commit"] {
            reject(
                root,
                &["hash-object", "-t", kind, "--stdin"],
                b"malformed\n",
            )?;
        }
    }
    Ok(())
}

// upstream=t1010
#[test]
fn mktree_batch_with_packed_inputs_and_empty_trees() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        git(root, &["repack", "-ad"])?;
        git(root, &["multi-pack-index", "write"])?;
        let id = reference(root, &["rev-parse", "HEAD:tiny"])?;
        let row = format!("100644 blob {id}\tentry");
        let missing = format!("100644 blob {}\tmissing\n", "1".repeat(id.len()));
        reject(root, &["mktree"], missing.as_bytes())?;
        equal_input(root, &["mktree", "--missing"], missing.as_bytes())?;
        reject(
            root,
            &["mktree"],
            format!("040000 tree {id}\tbad\n").as_bytes(),
        )?;
        for (args, sep) in [
            (&["mktree", "--batch"][..], '\n'),
            (&["mktree", "--batch", "-z"][..], '\0'),
        ] {
            let records = format!("{row}2{sep}{row}{sep}{sep}{sep}{row}{sep}");
            let ids = equal_input(root, args, records.as_bytes())?;
            assert_eq!(std::str::from_utf8(&ids)?.lines().count(), 3);
            assert!(equal_input(root, args, b"")?.is_empty());
        }
        same(root, ALL)?;
    }
    Ok(())
}

// upstream=t3800
#[test]
fn mktag_validates_identity_and_target_before_publication() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "reftable")?;
        let root = dir.path();
        let id = reference(root, &["rev-parse", "HEAD"])?;
        let header = format!("object {id}\ntype commit\ntag release\n");
        let tagger = "tagger T <t@example.invalid> 1700000000 +0130\n";
        let valid = format!("{header}{tagger}\nrelease\n");
        let before = git(root, ALL)?.stdout;
        for bad in [
            valid.replace("type commit", "type tree"),
            valid.replace(&id, &"2".repeat(id.len())),
            valid.replace("+0130", "+0"),
            valid.replace("1700000000", "01700000000"),
            valid.replace("T <", "T<"),
            format!("{header}{tagger}extra data\n\nmessage"),
            header.clone(),
        ] {
            reject(root, &["mktag"], bad.as_bytes())?;
        }
        assert_eq!(git(root, ALL)?.stdout, before);
        let expected = equal_input(
            root,
            &["hash-object", "-t", "tag", "--stdin"],
            valid.as_bytes(),
        )?;
        let args = ["mktag", "--end-of-options"];
        assert_eq!(
            success(pipe(root, true, &args, valid.as_bytes())?, &args)?,
            expected
        );
        assert_eq!(
            git(
                root,
                &["cat-file", "tag", std::str::from_utf8(&expected)?.trim()]
            )?
            .stdout,
            valid.as_bytes()
        );
        equal_input(root, &["mktag"], valid.as_bytes())?;
        git(root, &["fsck", "--strict"])?;
        for relaxed in [
            header.clone(),
            format!("{header}{tagger}extra data\n\nmessage"),
        ] {
            equal_input(root, &["mktag", "--no-strict"], relaxed.as_bytes())?;
        }
        same(root, &["mktag", "--unknown-option"])?;
    }
    Ok(())
}

// upstream=t5301
#[test]
fn pack_reads_across_small_windows() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        let data = noise(160_000);
        fs::write(root.join("wide.bin"), &data)?;
        git(root, &["add", "wide.bin"])?;
        git(root, &["commit", "-qm", "wide"])?;
        git(root, &["config", "core.packedGitWindowSize", "16k"])?;
        git(root, &["config", "core.packedGitLimit", "32k"])?;
        native(root, &["repack", "-ad"])?;
        let idx = packs(root, "idx")?.remove(0);
        assert!(fs::metadata(root.join(idx.with_extension("pack")))?.len() > 32_768);
        same(root, &["verify-pack", "-v", idx.to_str().ok_or("index")?])?;
        same(root, &["cat-file", "blob", "HEAD:wide.bin"])?;
        verify(root)?;
    }
    Ok(())
}

fn noise(len: usize) -> Vec<u8> {
    let mut seed = 0x8245_32abu32;
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect()
}

fn singleton(root: &Path) -> Result<(Vec<u8>, usize)> {
    let id = blob(root, b"small")?;
    let args = ["pack-objects", "--stdout"];
    let data = success(
        pipe(root, false, &args, format!("{id}\n").as_bytes())?,
        &args,
    )?;
    assert_eq!(data[12], 0x35);
    Ok((data, id.len() / 2))
}

// upstream=t5306
#[test]
fn ref_delta_without_base_does_not_install_a_pack() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        let (full, width) = singleton(root)?;
        let mut pack = full[..12].to_vec();
        // Turn a five-byte record into a REF_DELTA referring to an absent ID.
        pack.push(0x75);
        pack.extend(vec![0x41; width]);
        pack.extend_from_slice(&full[13..full.len() - width]);
        pack.extend(digest(&pack, width));
        for args in [
            &["index-pack", "--stdin"][..],
            &["index-pack", "--stdin", "--fix-thin"],
        ] {
            reject(root, args, &pack)?;
            assert!(packs(root, "pack")?.is_empty() && packs(root, "idx")?.is_empty());
        }
        verify(root)?;
    }
    Ok(())
}

// upstream=t5308
#[test]
fn duplicate_input_is_coalesced_but_duplicate_records_fail() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        let (mut pack, width) = singleton(root)?;
        let id = reference(root, &["rev-parse", "HEAD:tiny"])?;
        assert_eq!(
            compare(
                root,
                &["pack-objects", "--stdout"],
                format!("{id}\n{id}\n").as_bytes()
            )?,
            1
        );
        pack.truncate(pack.len() - width);
        pack.extend_from_within(12..);
        pack[11] = 2;
        pack.extend(digest(&pack, width));
        let dest = tempdir()?;
        git(dest.path(), &["init", "-q", "--object-format", hash])?;
        reject(dest.path(), &["index-pack", "--stdin", "--strict"], &pack)?;
        assert!(packs(dest.path(), "idx")?.is_empty());
        assert!(git(dest.path(), ALL)?.stdout.is_empty());
    }
    Ok(())
}

// upstream=t5311
#[test]
fn bitmap_walk_stops_at_shallow_tip() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        commit(root, 2)?;
        git(root, &["repack", "-adb"])?;
        assert_eq!(packs(root, "bitmap")?.len(), 1);
        let shallow = tempdir()?;
        let dest = shallow.path();
        git(dest, &["init", "-qb", "main", "--object-format", hash])?;
        let fetch = git_command(dest)
            .args(["fetch", "--depth=1"])
            .arg(root)
            .arg("HEAD:refs/remotes/origin/main")
            .output()?;
        success(fetch, &["fetch", "--depth=1"])?;
        git(dest, &["reset", "--hard", "refs/remotes/origin/main"])?;
        assert_eq!(reference(dest, &["rev-list", "--count", "HEAD"])?, "1");
        same(dest, &["rev-list", "--count", "HEAD"])?;
        native(dest, &["repack", "-adb"])?;
        same(
            dest,
            &[
                "rev-list",
                "--use-bitmap-index",
                "--objects",
                "--count",
                "HEAD",
            ],
        )?;
        verify(dest)?;
    }
    Ok(())
}

// upstream=t5316
#[test]
fn delta_limits_apply_to_new_and_reused_records() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        let mut data = noise(16_384);
        let mut input = String::new();
        for n in 0..8 {
            data[n * 400] ^= 77;
            input.push_str(&blob(root, &data)?);
            input.push('\n');
        }
        let args = ["pack-objects", "--delta-base-offset", "--stdout"];
        let stream = success(pipe(root, true, &args, input.as_bytes())?, &args)?;
        let index = ["index-pack", "--stdin"];
        success(pipe(root, true, &index, &stream)?, &index)?;
        git(root, &["prune-packed"])?;
        for (flag, limit) in [
            ("--depth=1", 1),
            ("--depth=0", 0),
            ("--window=0", 0),
            ("--depth=-1", 0),
        ] {
            let args = ["pack-objects", "--delta-base-offset", flag, "--stdout"];
            assert_eq!(compare(root, &args, input.as_bytes())?, 8);
            let packed = success(pipe(root, true, &args, input.as_bytes())?, &args)?;
            fs::write(root.join("bounded.pack"), packed)?;
            git(root, &["index-pack", "bounded.pack"])?;
            let stats = reference(root, &["verify-pack", "-v", "bounded.idx"])?;
            let depth = stats
                .lines()
                .filter_map(|line| line.split_whitespace().nth(5)?.parse::<usize>().ok())
                .max()
                .unwrap_or_default();
            if flag == "--window=0" {
                // A zero search window still allows reuse of existing chains.
                assert!(depth > 1, "{stats}");
            } else {
                assert_eq!(depth, limit, "{flag}: {stats}");
            }
            same(root, &["index-pack", "--verify-stat-only", "bounded.pack"])?;
        }
    }
    Ok(())
}

// upstream=t5321
#[test]
fn large_binary_pack_round_trips_to_an_empty_store() -> Result {
    for hash in HASHES {
        let source = repo(hash, "files")?;
        let root = source.path();
        let data = noise(1_048_597);
        let id = blob(root, &data)?;
        let args = ["pack-objects", "--stdout"];
        let pack = success(
            pipe(root, true, &args, format!("{id}\n").as_bytes())?,
            &args,
        )?;
        assert_eq!(inspect(root, &pack)?, [id.clone()].into());
        for args in [
            &["index-pack", "--stdin", "--strict"][..],
            &["unpack-objects", "-q", "--strict"],
        ] {
            let dest = tempdir()?;
            git(dest.path(), &["init", "--bare", "--object-format", hash])?;
            success(pipe(dest.path(), true, args, &pack)?, args)?;
            assert_eq!(git(dest.path(), &["cat-file", "blob", &id])?.stdout, data);
            same(dest.path(), &["cat-file", "-s", &id])?;
        }
    }
    Ok(())
}

// upstream=t5322
#[test]
fn sparse_revision_exclusions_preserve_the_object_set() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        commit(root, 2)?;
        for mode in ["--sparse", "--no-sparse"] {
            let args = ["pack-objects", "--revs", "--stdout", mode];
            assert_eq!(compare(root, &args, b"HEAD\n^HEAD~1\n")?, 4);
        }
        git(root, &["config", "pack.useSparse", "false"])?;
        assert_eq!(
            compare(
                root,
                &["pack-objects", "--revs", "--stdout"],
                b"HEAD\n^HEAD~1\n"
            )?,
            4
        );
    }
    Ok(())
}

// upstream=t5325
#[test]
fn reverse_index_order_is_checked_even_with_a_valid_digest() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        git(root, &["config", "pack.writeReverseIndex", "true"])?;
        git(root, &["repack", "-ad"])?;
        let rev = packs(root, "rev")?.remove(0);
        let pack = rev.with_extension("pack");
        let args = [
            "index-pack",
            "--rev-index",
            "--verify",
            pack.to_str().ok_or("pack")?,
        ];
        same(root, &args)?;
        let path = root.join(rev);
        let mut raw = fs::read(&path)?;
        raw[12..20].rotate_left(4);
        let width = reference(root, &["rev-parse", "HEAD"])?.len() / 2;
        for rehash in [false, true] {
            if rehash {
                raw.truncate(raw.len() - width);
                raw.extend(digest(&raw, width));
            }
            replace(&path, &raw)?;
            reject(root, &args, b"")?;
            let file = pack.to_str().ok_or("pack")?;
            reject(root, &["index-pack", "--verify", file], b"")?;
            same(root, &["index-pack", "--verify", "--no-rev-index", file])?;
            same(
                root,
                &[
                    "-c",
                    "pack.writeReverseIndex=false",
                    "index-pack",
                    "--verify",
                    file,
                ],
            )?;
            same(root, &["fsck", "--connectivity-only"])?;
            for ours in [false, true] {
                let out = pipe(root, ours, &["fsck"], b"")?;
                assert!(!out.status.success() && !out.stderr.is_empty(), "{out:?}");
            }
        }
    }
    Ok(())
}

// upstream=t5329
#[test]
fn cruft_stream_distinguishes_retiring_and_surviving_packs() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        git(root, &["repack", "-ad"])?;
        let name = packs(root, "pack")?.remove(0);
        let name = name.file_name().and_then(|n| n.to_str()).ok_or("pack")?;
        let extra = blob(root, b"orphan")?;
        let args = ["pack-objects", "--cruft", "--stdout"];
        for input in [String::new(), format!("{name}\n")] {
            assert_eq!(compare(root, &args, input.as_bytes())?, 1);
            let data = success(pipe(root, true, &args, input.as_bytes())?, &args)?;
            assert_eq!(inspect(root, &data)?, [extra.clone()].into());
        }
        assert_eq!(compare(root, &args, format!("-{name}\n").as_bytes())?, 6);
        reject(root, &args, b"no-such.pack\n")?;
    }
    Ok(())
}

// upstream=t5335
#[test]
fn compacted_midx_layer_is_bound_to_its_chain_name() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        let help = git_command(root)
            .args(["multi-pack-index", "compact", "-h"])
            .output()?;
        let compact = String::from_utf8_lossy(&help.stdout).contains("--base");
        for step in [1, 2] {
            if step == 2 {
                commit(root, step)?;
            }
            git(root, &["repack", "-d"])?;
            if compact {
                git(root, &["multi-pack-index", "write", "--incremental"])?;
            }
        }
        let chain = root
            .join(PACK)
            .join("multi-pack-index.d/multi-pack-index-chain");
        if compact {
            let layers = fs::read_to_string(&chain)?;
            let layers = layers.lines().collect::<Vec<_>>();
            assert_eq!(layers.len(), 2);
            git(
                root,
                &[
                    "multi-pack-index",
                    "compact",
                    "--incremental",
                    layers[0],
                    layers[1],
                ],
            )?;
        } else {
            eprintln!("C Git lacks compact, using a standalone MIDX as a self-contained layer");
            git(root, &["multi-pack-index", "write"])?;
            let original = root.join(PACK).join("multi-pack-index");
            let data = fs::read(&original)?;
            let width = reference(root, &["rev-parse", "HEAD"])?.len() / 2;
            let checksum = crate::lifecycle_support::sha::hex(&data[data.len() - width..]);
            fs::create_dir_all(chain.parent().ok_or("chain directory")?)?;
            fs::rename(
                original,
                chain.with_file_name(format!("multi-pack-index-{checksum}.midx")),
            )?;
            fs::write(&chain, format!("{checksum}\n"))?;
        }
        let one = fs::read_to_string(&chain)?;
        assert_eq!(one.lines().count(), 1);
        if compact {
            same(root, &["multi-pack-index", "verify"])?;
        } else {
            native(root, &["multi-pack-index", "verify"])?;
        }
        same(root, ALL)?;
        same(root, &["cat-file", "blob", "HEAD~1:dir/data"])?;
        same(root, &["fsck", "--strict"])?;
        let layer = chain.with_file_name(format!("multi-pack-index-{}.midx", one.trim()));
        let mut bytes = fs::read(&layer)?;
        let width = one.trim().len() / 2;
        bytes.truncate(bytes.len() - width);
        bytes[4] = if bytes[4] == 1 { 2 } else { 1 };
        bytes.extend(digest(&bytes, width));
        replace(&layer, &bytes)?;
        let out = rgit(root, &["multi-pack-index", "verify"])?;
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("chain"));
    }
    Ok(())
}

// upstream=t7700
#[test]
fn repack_keeps_protected_pack_and_refreshes_midx() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "reftable")?;
        let root = dir.path();
        git(root, &["repack", "-ad"])?;
        let first = root.join(packs(root, "pack")?.remove(0));
        let before = fs::read(&first)?;
        fs::write(first.with_extension("keep"), b"held\n")?;
        commit(root, 2)?;
        let wanted = git(root, ALL)?.stdout;
        native(root, &["repack", "-adqm"])?;
        assert!(root.join(PACK).join("multi-pack-index").is_file());
        assert_eq!(fs::read(&first)?, before);
        assert_eq!(native(root, ALL)?, wanted);
        let args = [
            "pack-objects",
            "--all",
            "--incremental",
            "--non-empty",
            "--stdout",
        ];
        assert!(equal_input(root, &args, b"")?.is_empty());
        verify(root)?;
    }
    Ok(())
}

// upstream=t7702
#[test]
fn cyclic_alternates_do_not_copy_borrowed_blobs() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        git(root, &["init", "--bare", "--object-format", hash, "borrow"])?;
        let borrowed = blob(&root.join("borrow"), b"only in the alternate")?;
        fs::write(
            root.join(".git/objects/info/alternates"),
            b"../../borrow/objects\n",
        )?;
        fs::write(
            root.join("borrow/objects/info/alternates"),
            b"../../.git/objects\n",
        )?;
        git(root, &["update-ref", "refs/tags/borrowed", &borrowed])?;
        same(root, &["cat-file", "blob", &borrowed])?;
        native(root, &["repack", "-adl"])?;
        same(root, &["cat-file", "blob", &borrowed])?;
        for pack in packs(root, "pack")? {
            assert!(!inspect(root, &fs::read(root.join(pack))?)?.contains(&borrowed));
        }
        verify(root)?;
    }
    Ok(())
}

// upstream=t7703
#[test]
fn geometric_rollup_combines_similar_packs_and_loose_objects() -> Result {
    for hash in HASHES {
        for ours in [false, true] {
            let dir = repo(hash, "files")?;
            let root = dir.path();
            git(root, &["repack", "-ad"])?;
            commit(root, 2)?;
            git(root, &["repack", "-d"])?;
            assert_eq!(packs(root, "pack")?.len(), 2);
            let spare = blob(root, b"unreachable loose data")?;
            let wanted = git(root, ALL)?.stdout;
            let args = ["repack", "--geometric=2", "-dm"];
            success(pipe(root, ours, &args, b"")?, &args)?;
            assert_eq!(packs(root, "pack")?.len(), 1);
            assert!(!loose(root, &spare).exists());
            assert_eq!(git(root, ALL)?.stdout, wanted);
            same(root, &["cat-file", "blob", &spare])?;
            verify(root)?;
        }
    }
    Ok(())
}

// upstream=t7704
#[test]
fn ordinary_repack_and_gc_preserve_cruft_and_mtimes() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        let spare = blob(root, b"recent unreferenced blob")?;
        git(root, &["repack", "--cruft", "-d"])?;
        let sidecar = root.join(packs(root, "mtimes")?.remove(0));
        let before = fs::read(&sidecar)?;
        let data = fs::read(sidecar.with_extension("pack"))?;
        assert!(!loose(root, &spare).exists());
        commit(root, 2)?;
        for args in [["repack", "-ad"], ["gc", "--prune=never"]] {
            native(root, &args)?;
            assert_eq!(fs::read(&sidecar)?, before);
            assert_eq!(fs::read(sidecar.with_extension("pack"))?, data);
            same(root, &["cat-file", "blob", &spare])?;
            same(root, &["fsck", "--strict"])?;
            verify(root)?;
        }
    }
    Ok(())
}

// upstream=t7706
#[test]
fn drop_filtered_preview_protects_index_and_only_lists_promisor_blobs() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        let old = reference(root, &["rev-parse", "HEAD:dir/data"])?;
        fs::write(root.join("dir/data"), b"x")?;
        git(root, &["commit", "-qam", "shrink"])?;
        git(root, &["repack", "-ad"])?;
        let args = [
            "repack",
            "-a",
            "--drop-filtered",
            "--filter=blob:limit=64",
            "--dry-run",
        ];
        let help = git_command(root).args(["repack", "-h"]).output()?;
        let supported = String::from_utf8_lossy(&help.stdout).contains("drop-filtered");
        assert!(!rgit(root, &args)?.status.success());
        if supported {
            same(root, &args)?;
        }
        git(root, &["config", "remote.origin.promisor", "true"])?;
        git(root, &["config", "remote.origin.url", "./offline"])?;
        assert!(native(root, &args)?.is_empty());
        let pack = root.join(packs(root, "pack")?.remove(0));
        fs::write(pack.with_extension("promisor"), b"")?;
        let before = fs::read(&pack)?;
        assert_eq!(native(root, &args)?, format!("{old}\n").as_bytes());
        if supported {
            same(root, &args)?;
        }
        let unsafe_args = [
            "repack",
            "-a",
            "--drop-filtered",
            "--filter=blob:limit=1",
            "--dry-run",
        ];
        assert!(!rgit(root, &unsafe_args)?.status.success());
        if supported {
            same(root, &unsafe_args)?;
        }
        assert_eq!(fs::read(&pack)?, before);
        same(root, &["cat-file", "-e", &old])?;
    }
    Ok(())
}

// upstream=t5330
#[test]
fn commit_graph_does_not_fetch_promised_blob() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        git(root, &["init", "--bare", "--object-format", hash, "server"])?;
        git(root, &["push", "./server", "HEAD:refs/heads/main"])?;
        git(root, &["config", "remote.origin.url", "./server"])?;
        git(root, &["config", "remote.origin.promisor", "true"])?;
        git(
            root,
            &["config", "remote.origin.partialclonefilter", "blob:none"],
        )?;
        let id = reference(root, &["rev-parse", "HEAD:tiny"])?;
        let path = loose(root, &id);
        replace(&path, b"")?;
        fs::remove_file(&path)?;
        native(root, &["commit-graph", "write", "--reachable"])?;
        assert!(root.join(".git/objects/info/commit-graph").is_file());
        same(root, &["commit-graph", "verify"])?;
        assert!(!path.exists() && packs(root, "pack")?.is_empty());
        // Positive control. The configured peer really can supply this blob.
        native(root, &["cat-file", "-e", &id])?;
        assert_eq!(
            fs::read(root.join("tiny"))?,
            git(root, &["cat-file", "blob", &id])?.stdout
        );
        assert!(path.is_file() || !packs(root, "pack")?.is_empty());
    }
    Ok(())
}

// upstream=t5312
#[test]
fn broken_tree_aborts_prune_before_deleting_unrelated_objects() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        git(root, &["reflog", "expire", "--expire=all", "--all"])?;
        let id = blob(root, b"unreferenced but must survive")?;
        let tree = loose(root, &reference(root, &["rev-parse", "HEAD^{tree}"])?);
        let saved = fs::read(&tree)?;
        replace(&tree, b"")?;
        fs::remove_file(&tree)?;
        let args = ["prune", "--expire=now"];
        for ours in [false, true] {
            let out = pipe(root, ours, &args, b"")?;
            assert!(!out.status.success() && !out.stderr.is_empty());
            assert!(loose(root, &id).is_file());
        }
        fs::write(tree, saved)?;
        same(root, &["cat-file", "-e", &id])?;
        verify(root)?;
    }
    Ok(())
}
