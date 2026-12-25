# Upstream test matrix coverage

This ledger maps the clean-room priority matrix of C Git's `t0000`–`t9999`
suites to rgit tests. The matrix describes each case as an independent
black-box check; no upstream test source was read. Each rgit test that
covers a case carries a `// upstream=tXXXX` comment above it.

Statuses:

- `covered`: an existing rgit test already proves the boundary.
- `added`: a new black-box comparison with C Git proves it.
- `fixed+added`: the new test failed against rgit before the fix in the
  same change, and passes after it.
- `out-of-scope`: rgit deliberately does not provide the capability. The
  test, if any, pins rgit's refusal.
- `deferred`: the capability is not implemented yet. rgit refuses it
  explicitly.

Unless a batch says otherwise, new tests are in
`crates/rgit-cli/tests/t_matrix_batch1.rs`. Other paths are relative to
`crates/rgit-cli/tests/`.

## Batch 1 (cases 1–50, PWR-580)

### Discovery, configuration and input normalization

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 1 | `t0001` | added | `separate_git_dir_pointer_resolves_and_reinit_is_refused_unchanged` | Discovery through a separate Git directory's pointer matches C Git. `init` never reinitializes an existing repository (see [compatibility](compatibility.md) and [ADR-0003](decisions/0003-local-write-lifecycle.md)). It refuses and leaves the pointer and storage unchanged. |
| 2 | `t0002` | added | `malformed_gitfile_pointers_are_refused_before_discovery_continues` | Garbage, empty, valueless and non-repository `gitdir:` pointers exit 128 in both tools. An empty `.git` *directory* also fails closed in rgit, where C Git continues to the parent repository. |
| 3 | `t0033` | out-of-scope | — | In [ADR-0007](decisions/0007-hardened-external-execution.md), `safe.directory` decides whether repository configuration may launch programs. It does not decide whether a repository can be opened. Protected-scope behavior is covered by `filter_drivers.rs::protected_safe_directory_is_required_for_filter_execution_from_a_pointer`, `config_execution.rs::repository_settings_cannot_grant_execution_trust_to_a_git_pointer` and `transport_external_ssh.rs::ownership_and_protected_config_scopes_control_ssh_selection`. |
| 4 | `t0035` | fixed+added | `safe_bare_repository_explicit_admission_matches_c_git` | rgit ignored `safe.bareRepository=explicit`. It now refuses a bare repository found by discovery when protected configuration sets the value. `.git`, `.git/worktrees/<id>` and `.git/modules/<name>` directories stay admitted, and the repository's own setting is ignored, as in C Git. rgit has no `--git-dir`, so every discovery is implicit. |
| 5 | `t1305` | added | `nested_includes_resolve_relative_paths_in_read_order` | |
| 6 | `t1308` | covered | `config_branch_worktree_diff.rs::config_queries_types_and_url_matching_match_c_git` | Also covered in core: `rgit-core/tests/store_conformance.rs::config_retains_bytes_and_refuses_unsupported_extensions`. |
| 7 | `t0025` | fixed+added | `add_renormalize_restages_tracked_text_like_c_git` | `add --renormalize` was missing. It now restages CRLF text that `-u` keeps under `text=auto`. Like C Git, it needs a pathspec unless `-u` is also given. |
| 8 | `t0028` | added | `working_tree_encoding_bom_acceptance_matches_c_git` | |
| 9 | `t0067` | fixed+added | `pathspec_from_file_line_and_nul_framing_match_c_git` | `--pathspec-from-file` and `--pathspec-file-nul` were missing. They are now implemented for `add`. |
| 10 | `t0055` | added | `add_through_a_symlinked_leading_component_is_refused` | Also covered in core: `rgit-core/tests/init_add.rs::add_refuses_ignored_symlinked_nested_and_special_paths`. |

### Refs, reflogs and locking

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 11 | `t0031` | added | `held_ref_lock_refuses_competing_writers_and_survives` | Also covered in core: `rgit-core/tests/commit_refs.rs::held_locks_refuse_and_are_left_alone`. |
| 12 | `t0602` | fixed+added | `fsck_classifies_inconsistent_loose_refs_without_losing_roots` | Three bugs, fixed. One malformed loose ref dropped every ref root, so commits that other refs kept reachable were reported as dangling. Invalid loose names were skipped silently. A ref naming an absent object was printed as `missing`. `refs verify` is deferred. |
| 13 | `t0614` | added | `damaged_reftable_is_a_refs_corruption` | rgit exits 8 and names the reftable. On this fixture, C Git's ref checker crashes, but its fsck still fails. |
| 14 | `t1400` | fixed+added | `stale_expected_old_ids_refuse_update_and_delete` | A refused single `update-ref -d` exited 128. It now exits 1, as in C Git. |
| 15 | `t1404` | fixed+added | `update_ref_transactions_refuse_file_directory_overlaps` | On reftable, rgit accepted D/F-overlapping transactions and created or renamed a branch under an existing one. The files backend failed with raw I/O errors. Both backends now apply C Git's name-availability rule with its diagnostics. Renaming a branch into its own directory on the files backend is refused before any write. |
| 16 | `t1415` | added | `per_worktree_and_shared_ref_namespaces_match_c_git` | The `main-worktree/` and `worktrees/<id>/` ref syntax is deferred and resolves as a missing ref. Linked worktrees on reftable are refused explicitly. |
| 17 | `t1416` | out-of-scope | `reference_transaction_hook_is_never_executed_locally` | rgit never runs a `reference-transaction` hook for local ref writes (see the hook list in [compatibility](compatibility.md) and [ADR-0007](decisions/0007-hardened-external-execution.md)). The test pins that the hook is never executed. |
| 18 | `t1422` | added | `show_ref_exists_distinguishes_stored_refs_from_names` | |
| 19 | `t1460` | covered | `reftable_parity_porcelain_v2.rs::migration_preserves_refs_reflogs_and_symrefs` | |
| 20 | `t1465` | deferred | — | The `git refs update` subcommand is not implemented (`rgit refs` has only `migrate`). The equivalent stale-ID behavior of `update-ref` is in case 14. `update-ref` refuses a symbolic target explicitly instead of offering `--no-deref`. |

### Index, pathspec, checkout and worktrees

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 21 | `t0010` | covered | `lifecycle.rs::racy_same_second_edit` | |
| 22 | `t0093` | added | `write_tree_refuses_nonadjacent_gitlink_child_conflicts` | |
| 23 | `t1701` | added | `split_index_racily_clean_rewrite_is_detected` | |
| 24 | `t2005` | deferred | — | `checkout-index` is not implemented and is refused with exit 128. Restoring a path below a symlinked parent is covered by `daily_workflows.rs::worktree_edits_refuse_symlink_parents_fifos_and_untracked_obstructions` and `status.rs::tracked_paths_with_symlinked_parents_are_refused`. |
| 25 | `t2015` | deferred | — | `checkout --orphan` and `switch --orphan` are not implemented. `conformance.rs::unsupported_commands_options_and_missing_objects_fail` pins the refusal. |
| 26 | `t2081` | out-of-scope | `case_colliding_checkout_is_refused_before_writing` | rgit has no parallel checkout. It refuses case-fold spelling collisions before writing (see [compatibility](compatibility.md)), where C Git checks out one survivor. |
| 27 | `t2401` | covered | `config_branch_worktree_diff.rs::worktree_prune_expire_matches_c_git`, `signing_worktree.rs::worktree_lifecycle_matches_independent_git` | |
| 28 | `t2406` | covered | `signing_worktree.rs::worktree_lifecycle_matches_independent_git` | |
| 29 | `t3704` | fixed+added | `add_pathspec_from_file_stages_the_exact_set` | See case 9. |
| 30 | `t6137` | added | `wildcard_and_literal_pathspecs_select_the_same_paths` | `pathspec_magic.rs` covers the other commands. The global `--literal-pathspecs` option is not provided; `GIT_LITERAL_PATHSPECS` is. |

### History rewriting and patch application

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 31 | `t3404` | added | `interactive_rebase_invalid_todo_and_edit_stop` | rgit refuses an unknown todo command before any write (documented). C Git stops so the todo can be edited. |
| 32 | `t3407` | covered | `wave20b_audit.rs::update_refs_conflict_then_continue_skip_or_abort_matches_git`, `history.rs::stopped_replay_can_skip_abort_or_continue` | |
| 33 | `t3424` | covered | `pack_plumbing.rs::rebase_onto_omits_patches_already_applied_upstream`, `interactive_workflows.rs::interactive_rebase_matches_git_across_storage_formats` | `rebase --empty` is deferred. |
| 34 | `t3505` | fixed+added | `cherry_pick_empty_modes_match_or_refuse_before_writing` | `cherry-pick --empty=drop` is now accepted and matches C Git. `keep` and `stop` are deferred and refused before any write. By default rgit drops a redundant pick (documented), where C Git stops. |
| 35 | `t3507` | added | `conflicted_cherry_pick_refuses_until_resolved` | |
| 36 | `t3906` | out-of-scope | `stash_with_submodule_changes_is_refused_before_writing` | `stash` refuses any index that holds a gitlink before it writes anything. |
| 37 | `t4108` | deferred | — | `apply --3way` is not implemented. `am -3` is covered by `patch_conflict_status.rs::am_options_and_three_way_match_git_on_both_backends`. |
| 38 | `t4122` | added | `apply_refuses_paths_beyond_a_symbolic_link` | rgit exits 128 where C Git exits 1 (documented). Under `--index`, C Git writes through an untracked symlink to the outside; rgit refuses. |
| 39 | `t4135` | added | `apply_decodes_quoted_and_unusual_path_bytes` | |
| 40 | `t4151` | covered | `patch_grep_notes_plumbing.rs::am_abort_skip_and_manual_resolution_handle_a_stopped_series`, `patch_conflict_status.rs::am_three_way_abort_restores_the_original_branch` | |

### Object storage, packs and graph integrity

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 41 | `t0410` | fixed+added | `filtered_clone_missing_objects_match_c_git` | In a blob-filtered clone, `fsck` accepts promised gaps and `rev-list --objects` matches C Git for `--missing=print`, `allow-any` and `allow-promisor`. |
| 42 | `t1450` | fixed+added | `fsck_distinguishes_missing_dependencies_from_dangling_objects` | Objects named only by unreachable objects were reported as missing (exit 2). |
| 43 | `t5303` | added | `damaged_pack_data_fails_verification_and_reads` | |
| 44 | `t5309` | added | `cyclic_delta_packs_are_refused_without_publication` | |
| 45 | `t5313` | added | `out_of_range_pack_index_offsets_are_rejected` | `cat-file` and `verify-pack` match. For fsck, C Git aborts with 128 and rgit reports 3. |
| 46 | `t5318` | covered | `gdat_midx_bitmap_fsck.rs::corrupt_generation_data_fails_verify_and_fsck` | |
| 47 | `t5319` | added | `midx_over_overlapping_packs_and_a_removed_pack` | Lookups through a MIDX that names a deleted pack fail closed in rgit. C Git may serve a surviving duplicate instead. |
| 48 | `t5324` | added | `split_commit_graph_with_a_missing_layer_fails_verification` | |
| 49 | `t5330` | deferred | — | The case counts lazy-fetch invocations through trace output. rgit emits no trace2 events, and promisor packs are outside maintenance's write boundary (see [compatibility](compatibility.md)). |
| 50 | `t7705` | covered | `maintenance.rs::maintenance_round_trips_both_hashes_and_ref_backends`, `gdat_midx_bitmap_fsck.rs::midx_bitmaps_round_trip_and_answer_rev_list_like_c_git` | `repack --geometric` is deferred. |

## Batch 2 (cases 51–100, PWR-598)

Unless noted otherwise, new tests are in
`crates/rgit-cli/tests/t_matrix_batch2.rs`. Behavior changes and recorded
differences are summarized in
[compatibility](compatibility.md#upstream-matrix-batch-2-pwr-598).

### Transport and protocol

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 51 | `t5516` | fixed+added | `push_refspec_forms_update_receiver_refs_and_reflogs_like_c_git` | Plain, forced, renamed, deleted, tag and non-fast-forward refspecs leave the same receiver refs. A local push wrote no receiver reflogs; it now records Git's `push` line for each update. `push --porcelain` is not provided. |
| 52 | `t5537` | covered | `transport_local.rs::local_shallow_transport_matches_c_git`, `alternates_atomic_push_shallow.rs::extended_shallow_fetch_matches_git_over_the_wire` | |
| 53 | `t5538` | added | `shallow_client_pushes_to_full_and_empty_receivers_like_c_git` | Both tools push across the shallow boundary to a full receiver, and both refuse an empty receiver without writing refs or `shallow`. The refusal printed the missing object ID as escaped raw bytes; it now prints hexadecimal. |
| 54 | `t5543` | added | `atomic_push_rejection_keeps_valid_siblings_unchanged_like_c_git`, `alternates_atomic_push_shallow.rs::push_atomic_is_all_or_nothing_against_every_receiver` | A rejected update withholds the valid fast-forward and the new branch; without `--atomic` both tools publish them. |
| 55 | `t5616` | covered | `partial_clone_bundle_uri.rs::partial_clones_interoperate_with_git_across_hashes_and_ref_backends`, `partial_clone_bundle_uri.rs::filtered_fetch_updates_tracking_and_checkout_batches_blobs` | |
| 56 | `t5702` | added | `protocol_v2_commands_capabilities_and_malformed_records_match_c_git`, `transport_http.rs::smart_http_c_git_oracle`, `server_services.rs::git_and_rgit_clients_transfer_across_versions_hashes_and_ref_backends` | `ls-refs` responses are byte-identical; `fetch` returns a packfile section. |
| 57 | `t5703` | fixed+added | `protocol_v2_push_porcelain_history.rs::wanted_refs_precede_the_pack_for_both_hashes`, `w53_fsck_and_ref_in_want.rs::protocol_v2_ref_in_want_and_hide_refs_differential_oracle` | `upload-pack` advertises `ref-in-want` when `uploadpack.allowRefInWant` is true, resolves `want-ref` against visible refs honoring `uploadpack.hideRefs`/`transfer.hideRefs` (`!` negations and fail-closed refname checks), emits sorted `wanted-refs` before `packfile`, and rejects disabled, hidden, unknown or duplicate `want-ref` before any packfile section across SHA-1/SHA-256 and files/reftable. |
| 58 | `t5704` | added | `protocol_v2_commands_capabilities_and_malformed_records_match_c_git`, `alternates_atomic_push_shallow.rs::adversarial_service_input_is_refused_without_side_effects` | Bad lengths, unknown commands and arguments, a missing delimiter, a client response-end packet and unknown wants fail before any response. |
| 59 | `t5710` | deferred | `protocol_v2_commands_capabilities_and_malformed_records_match_c_git` | The `promisor-remote` capability is not implemented. `upload-pack` never advertises it, so it never exposes promisor metadata. |
| 60 | `t5750` | covered | `rgit-core/src/transport/bundle_uri.rs::list_validates_every_uri_before_selection_and_orders_tokens` | rgit rejects a whole bundle list with a malformed entry, where C Git discards the entry (documented under bundle seeding). |

### Revision walking and merge

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 61 | `t6002` | added | `bisect_start_selects_the_commit_rev_list_bisect_selects` | On a merge history with distinct dates, `rev-list --bisect` and `bisect start` select the same commit as C Git. The test also compares active bisection refs. With equal dates, ties can differ (documented). |
| 62 | `t6012` | added | `default_history_simplification_keeps_surviving_changes_like_c_git` | Default simplification, `--first-parent` and `--ancestry-path` match. `--full-history`, `--simplify-merges`, `--simplify-by-decoration` and `--show-pulls` are refused. |
| 63 | `t6112` | fixed+added | `rev_list_object_filters_and_their_composition_match_c_git` | Repeated `--filter` options were refused; they now combine. `object:type=` and `--filter-print-omitted` remain refused. |
| 64 | `t6401` | fixed+added | `t_matrix_batch2.rs::criss_cross_merges_list_both_bases_and_refuse_before_writing`, `recursive_merge_base.rs`, `virtual_merge_base_mbt.rs` | `merge-base --all` reports all best bases in C Git's date and discovery order. `merge`, `merge-tree --write-tree`, multi-head octopus `merge`, `-s resolve`, and linear `rebase` handle multiple best merge bases without refusing, folding recursive virtual merge bases in memory (with bounded depth/nodes/bytes, dead-blob pruning, `-X` option propagation, `merge.conflictStyle`, binary/mode/symlink/D/F/rename semantics, failpoint DST recovery, and native APFS write gates). |
| 65 | `t6415` | added | `directory_replaced_by_a_symlink_merges_like_c_git` | Index stages, the `d~HEAD` sibling and the worktree match in both directions; nothing is written through the link. Unix only. |
| 66 | `t6423` | fixed+added | `directory_rename_merges_follow_the_configured_policy_like_c_git` | `merge-tree` ignored directory renames; it now follows `merge.directoryRenames` (default `conflict`, `true`, `false`) with C Git's tree, stages and messages. |
| 67 | `t6424` | added | `staged_and_unstaged_changes_around_a_merge_are_protected` | Every refusal keeps the index and worktree. rgit also refuses the fast-forward C Git makes over an unrelated staged change, since merges require an index matching HEAD (documented). |
| 68 | `t6428` | added | `conflicts_outside_the_sparse_cone_are_materialized_like_c_git` | |
| 69 | `t6436` | added | `local_files_an_incoming_merge_would_overwrite_are_protected` | Untracked obstructions are refused by both. C Git overwrites an ignored file; rgit refuses (documented). |
| 70 | `t7602` | added | `octopus_merges_reduce_parents_by_reachability_like_c_git` | Up to 32 heads match, including reduction of an ancestor head. More heads are refused (documented limit). |

### Status, commit, reset and submodule lifecycle

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 71 | `t7063` | added | `untracked_cache_invalidation_matches_a_fresh_scan`, `status_trust.rs::untracked_cache_follows_git_as_it_goes_stale` | |
| 72 | `t7064` | added | `porcelain_v2_records_match_c_git_for_renames_conflicts_and_submodules` | |
| 73 | `t7106` | fixed+added | `reset_on_an_unborn_branch_empties_the_index_and_keeps_it_unborn`, `interrupted_unborn_resets_keep_head_unborn_and_converge_on_retry` | Every mode failed with `missing reference`. Mixed and hard resets now empty the index (and tracked files), leaving the branch unborn on both backends; an interruption at any reset failpoint leaves the index wholly old or new and HEAD unborn, and a retry converges. rgit leaves an emptied directory behind, as all its checkout projections do. |
| 74 | `t7112` | deferred | `resets_across_gitlink_changes_are_refused_before_writing` | Resets across gitlinks and `reset --keep` are not implemented; each is refused with the superproject and submodule unchanged. |
| 75 | `t7423` | added | `symlinks_in_submodule_and_module_paths_are_refused` | rgit also refuses a symlinked `.git/modules`, which C Git follows. Unix only. |
| 76 | `t7424` | fixed+added | `superproject_and_submodule_keep_their_own_reference_backends` | rgit refused every command inside a submodule created by C Git (`core.worktree`). It now admits a `core.worktree` that names the checkout discovery entered through. |
| 77 | `t7450` | fixed+added | `malformed_gitmodules_fail_fsck_and_incoming_object_checks`, `w53_fsck_and_ref_in_want.rs::incoming_fsck_adversarial_corpus_matches_c_git_across_transports_hashes_and_backends` | fsck reports Git's `gitmodules*` findings, and `fetch`, `pull` and `clone` run incoming object fsck in quarantine under `fetch.fsckObjects`/`transfer.fsckObjects` and `fetch.fsck.<msg-id>` before publishing any pack, ref or `FETCH_HEAD`. |
| 78 | `t7516` | covered | `lifecycle_concurrency.rs::concurrent_commits_one_winner`, `lifecycle_concurrency.rs::preexisting_ref_lock_refuses_commit` | |
| 79 | `t7527` | covered | `status_trust.rs::precise_monitor_replies_are_trusted_like_git`, `fsmonitor.rs::daemon_framing_timeouts_and_unavailability_keep_status_and_diff_complete` | |
| 80 | `t7611` | fixed+added | `merge_abort_keeps_unrelated_edits_and_refuses_to_lose_touched_ones` | `merge --abort` discarded unstaged edits to unrelated tracked files and to paths the merge changed. It now keeps the former and refuses the latter before writing, as C Git does. rgit still refuses to start a merge over local changes (documented). |

### Attribution and content projection

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 81 | `t8001` | added | `blame_of_an_older_revision_counts_each_author_like_c_git` | |
| 82 | `t8002` | added | `blame_boundaries_and_unusual_requests_match_c_git` | A bounding revision range (`A..B`) is refused. |
| 83 | `t8004` | deferred | `blame_with_unmerged_index_entries_is_refused` | C Git blames a conflicted worktree file against HEAD and MERGE_HEAD; rgit refuses it. |
| 84 | `t8006` | out-of-scope | `text_conversion_and_filter_projections_are_refused_or_skipped` | rgit never runs textconv programs. `blame --no-textconv` was missing; it now blames raw bytes like C Git. |
| 85 | `t8007` | out-of-scope | `text_conversion_and_filter_projections_are_refused_or_skipped` | `cat-file --textconv` is not provided. |
| 86 | `t8008` | added | `line_porcelain_repeats_metadata_that_porcelain_groups` | |
| 87 | `t8010` | deferred | `text_conversion_and_filter_projections_are_refused_or_skipped` | `cat-file --filters` is not implemented. |
| 88 | `t8011` | fixed+added | `blame_copy_detection_attributes_split_content_to_its_source` | Attribution matched; the human format omitted the file name column C Git adds when a line came from another path. |
| 89 | `t8013` | added | `ignored_revisions_reassign_or_mark_lines_like_c_git`, `rerere_and_blame.rs::blame_ignored_revisions_match_c_git` | |
| 90 | `t8015` | fixed+added | `blame_diff_algorithm_follows_option_then_configuration` | Blame always used Myers and rejected `--diff-algorithm`. It now follows `--diff-algorithm`, `--minimal` and `diff.algorithm` with C Git's precedence. |

### Interchange and import stream integrity

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 91 | `t5004` | added | `archives_of_an_empty_tree_and_a_zip64_tree_match_c_git` | An empty tree has no members, a prefix is one directory member, and 65,540 entries use ZIP64 records with the same members and size. |
| 92 | `t5100` | added | `encoded_mail_headers_and_bodies_are_decoded_like_c_git` | Encoded words, folded subjects and quoted-printable bodies match. Multipart mail is refused before anything is applied (documented). |
| 93 | `t9300` | fixed+added | `fast_import_publishes_only_accepted_states` | Malformed streams publish only checkpointed refs in both. `from` with the null ID was rejected; it now starts a root commit or deletes a reset branch. |
| 94 | `t9301` | added | `fast_import_note_records_match_c_git` | Inline `N` records produce the same refs and `git notes show` output as C Git. |
| 95 | `t9302` | added | `fast_import_storage_settings_keep_objects_readable_and_reachable` | Objects stay readable and reachable. rgit always keeps one pack, where C Git unpacks small imports (documented). |
| 96 | `t9303` | added | `fast_import_storage_settings_keep_objects_readable_and_reachable` | Compression settings leave the objects readable and `fsck --strict` clean. |
| 97 | `t9304` | added | `fast_import_marks_round_trip_and_malformed_marks_are_refused`, `fast_io_notes_anonymize_revlist.rs::optional_marks_validate_and_reuse` | `--import-marks-if-exists` accepts an absent file and validates existing marks. |
| 98 | `t9305` | fixed+added | `fast_import_signed_commit_modes_match_c_git` | `gpgsig` headers were refused and `--signed-commits` was missing. All five modes now match C Git's commits, refs and warnings. |
| 99 | `t9350` | added | `exported_histories_reimport_to_the_same_refs_across_tools` | Every exporter/importer pairing yields the same refs. rgit always marks annotated tags (documented). |
| 100 | `t9351` | added | `anonymized_exports_reimport_like_c_git` | Both exporters redact the fixture’s private data and produce identical refs after C Git imports the single-commit streams. |
