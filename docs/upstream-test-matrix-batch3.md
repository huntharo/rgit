# Upstream test matrix batch 3 (PWR-615)

Cases 101–140 extend the [first two batches](upstream-test-matrix.md).
The clean-room family catalog describes revision
`acba8bf9753134d9bde89f94369f775838a8c5fe`. Selection prioritizes loss of
work or refs, incomplete publication, missing objects and ambiguous byte
boundaries. The suite IDs identify behavioral families. The combinations,
operands and fixture bytes are independent.

Each row names a test in
[`t_matrix_batch3.rs`](../crates/rgit-cli/tests/t_matrix_batch3.rs).
Installed Git and rgit operate on separate temporary repositories. Git
reads the resulting refs, trees, indexes and objects. Archive checks compare
members and error output boundaries. `added` denotes a new comparison and
`fixed+added` a comparison that failed before the change.

## Stash

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 101 | `t3903` | added | `stash_unborn_and_clean_do_not_create_entries` | An unborn push fails with the staged file intact. A clean push creates no entry. |
| 102 | `t3905` | fixed+added | `stash_extra_parent_separates_ignored_files` | The third parent of a stash made with `-u` excludes ignored files. `-a` now captures, cleans and restores them. |
| 103 | `t3903`, `t3905` | added | `stash_keep_index_and_path_selection_preserve_unselected_edits` | A tracked pathspec with `-k -u` preserves the index and unrelated edits. See the explicit untracked path exception below. |
| 104 | `t3903` | added | `stash_pop_overlap_keeps_work_and_entry` | A local edit blocks pop and preserves both the edit and the stash ref. |
| 105 | `t3903` | added | `stash_apply_index_rejects_overlapping_staged_bytes` | Conflicting staged bytes block `apply --index` before an index change. |
| 106 | `t3903` | added | `stash_branch_restores_index_at_original_base` | A new branch starts at the old base and restores staged and unstaged bytes before dropping the entry. |

## Tags

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 107 | `t7004` | added | `tag_contains_filters_peel_annotated_tips` | Lightweight and annotated targets straddle the cutoff for `--contains` and `--no-contains`. |
| 108 | `t7004` | added | `tag_merge_and_reverse_sort_keep_distinct_targets` | An older merge cutoff excludes the tip. Reverse refname order sorts v2 and v10 lexically. |
| 109 | `t7004` | added | `tag_force_replaces_annotation_only_when_requested` | Replacing an annotation with a lightweight ref requires force and removes the peeled row. |
| 110 | `t7004` | added | `tag_invalid_names_publish_nothing` | Double dots, a lock suffix and a space in a ref operand publish no tags. |
| 111 | `t7004` | fixed+added | `tag_cleanup_modes_preserve_message_boundaries` | Strip, whitespace and verbatim modes now produce C Git’s tag object bytes for repeated message paragraphs. |

## Notes

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 112 | `t3301` | added | `notes_append_isolated_by_ref` | An explicit review ref isolates add, duplicate refusal and append from the default note. |
| 113 | `t3301` | added | `notes_copy_refuses_overwrite_then_remove_keeps_source` | Forced copy replaces a destination after ordinary copy fails. Removing the copy keeps its source. |
| 114 | `t3305` | fixed+added | `notes_fanout_expands_and_collapses` | A flat tree with two targets per leading hex digit expands on add. Pruning missing targets collapses the surviving note. |
| 115 | `t3306` | added | `notes_prune_preview_preserves_missing_targets` | Dry-run lists a missing target without deleting it. Prune retains the live note. |
| 116 | `t3308`, `t3309` | added | `notes_merge_strategies_resolve_divergent_edits` | Ours, theirs, union and cat_sort_uniq resolve divergent edits with a shared line. |

## Sparse checkout

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 117 | `t1091` | added | `sparse_cone_add_keeps_ancestors_and_siblings_distinct` | Cone add grows the visible set without exposing a sibling directory. |
| 118 | `t1091` | added | `sparse_non_cone_negation_then_disable` | An inverted non-cone pattern excludes a subtree until disable restores it. |
| 119 | `t1091`, `t1092` | fixed+added | `sparse_reapply_distinguishes_refreshed_outside_file` | Reapply preserves a newly present skipped file. After an index refresh a clean file can be pruned and its directory collapsed. |
| 120 | `t1091`, `t1092` | fixed+added | `sparse_outside_edit_survives_disable` | Disable preserves edits in a recreated out-of-cone regular file. |

## Recorded resolutions

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 121 | `t4200` | added | `rerere_status_and_remaining_track_unresolved_paths` | Status and remaining distinguish recorded resolutions from unresolved paths. |
| 122 | `t4200` | added | `rerere_replay_without_autoupdate_leaves_stages` | Replay restores resolved content without staging when autoupdate is off. |
| 123 | `t4200` | added | `rerere_forget_prevents_reuse` | Forgetting the path prevents reuse on the recreated conflict. |
| 124 | `t4200` | fixed+added | `rerere_gc_retains_fresh_preimage_until_clear` | GC retains a fresh preimage. Clear now removes its empty cache directory. |

## Archives

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 125 | `t5000`, `t5001`, `t5002` | added | `archive_tar_uses_committed_attributes_for_selected_subtree` | A prefixed tar of a subtree obeys committed export-ignore and export-subst despite edited attributes. |
| 126 | `t5000` | added | `archive_tree_does_not_expand_commit_placeholders` | A raw tree leaves the commit placeholder literal. |
| 127 | `t5003`, `t5002` | added | `archive_zip_prefix_and_attribute_projection` | ZIP names, order and decompressed bytes agree under a prefix, selection and attributes. |
| 128 | `t5004` | added | `archive_empty_tree_missing_path_emits_no_partial_output` | An unmatched path on an empty commit fails for tar and ZIP without emitting a partial archive. |

## Bundles

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 129 | `t6020` | added | `bundle_create_and_filter_full_refnames` | Git verifies both writers’ bundles. Full names filter advertisements across SHA-1 and SHA-256. |
| 130 | `t6020` | added | `bundle_empty_revision_range_does_not_publish` | An empty revision range publishes no file. |
| 131 | `t6020` | added | `bundle_missing_prerequisite_prevents_installation` | Without the base, verification and unbundle fail before installing the tip or a pack in either hash format. |
| 132 | `t6020` | added | `bundle_thin_delta_installs_after_base_without_refs` | After base installation a thin incremental bundle reconstructs the tip blob without moving refs in either format. |

## Pruning and garbage collection

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 133 | `t5304` | added | `prune_expiration_distinguishes_fresh_and_unreachable` | A historical cutoff keeps a fresh loose object. Immediate expiry removes its loose name. See the retention policy below. |
| 134 | `t5304` | added | `prune_keeps_stash_and_tag_only_blobs` | Immediate GC preserves bytes reachable only through the stash or an annotated blob tag. |
| 135 | `t5304` | added | `prune_keeps_linked_worktree_index_only_blob` | A linked worktree index protects its staged blob during main-worktree GC. |

## Configuration

| # | Upstream | Status | rgit tests | Notes |
| --- | --- | --- | --- | --- |
| 136 | `t1300`, `t1305` | added | `config_conditional_include_tracks_branch_prefix` | A branch-prefix include becomes active on a matching checkout in read order. |
| 137 | `t1300` | fixed+added | `config_unset_all_removes_only_matching_duplicates` | An invalid pattern leaves all values intact. Anchored removal preserves near matches and multiline values. Negation and a repeated miss match Git. |
| 138 | `t1300` | added | `config_regexp_multiline_nul_framing` | Embedded newlines, tabs and a comment character survive a write and a NUL-framed case-sensitive subsection query. |
| 139 | `t1300` | added | `config_typed_boolean_and_integer_boundaries` | Typed reads normalize empty and numeric booleans, signed hexadecimal units and octal integers. |
| 140 | `t1300` | added | `config_path_preserves_relative_and_embedded_tilde` | Path conversion preserves relative components, spaces and a non-leading tilde. |

## Compatibility boundaries

- In case 103, adding an explicit untracked filename to the selection can
  cause Git 2.56.1-dev-pwrgit.2 to report a pathspec failure after saving
  the entry and resetting the staged file. The test compares the three saved
  trees and requires rgit to keep the staged bytes as requested by `-k`.
- Case 114 covers the first fanout level. Existing deeper paths retain
  their layout. The fixture uses distinct first bytes within each pair.
  The installed Git aborted during prune with synthetic IDs differing
  only in the last digit.
- In case 133 the Git oracle uses standalone `prune --expire`. rgit exposes
  expiry through `gc --prune`. As specified in the [maintenance
  contract](compatibility.md#repository-maintenance-experimental), rgit
  packs expired objects before unlinking loose copies to protect concurrent
  writers. The test checks loose names and continued object readability
  separately. Standalone prune remains deferred.
