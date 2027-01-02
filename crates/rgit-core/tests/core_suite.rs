//! The single `rgit-core` integration-test binary (PWR-536).
//!
//! `Cargo.toml` sets `autotests = false`, so Cargo builds only this target.
//! Every top-level `tests/*.rs` file is one module below; the shared `common`
//! fixtures are mounted once here and imported by each test module.
//! `scripts/check-policy.py` fails when a test file is not declared below, and
//! tests that re-run this binary must filter on `<module>::<test>`.

// Shared fixtures (`common` allows its own dead code).
mod common;

// Test modules, one per former integration-test binary.
mod add_syscall_bloom_perf;
mod add_write_perf;
mod anchored_readonly;
mod blame_revwalk_perf;
mod blame_symlink_core;
mod commit_refs;
mod diff_attr_tree_scaling;
mod fs_hardening_selection;
mod fsx_unix;
mod fsx_unix_worktree;
mod fsx_windows_lock;
mod fsync_policy_audit;
mod g1_reftable;
mod grep_syscall_perf;
mod hotpath_graph_blame_fsck_perf;
mod http_congestion_control;
mod init_add;
mod init_add_failpoints;
mod merge_identity_gating;
mod odb_pack_window_perf;
mod pack_auto_bloat;
mod pack_auto_bloat_audit;
mod pack_repack_engine;
mod pack_repack_engine_audit;
mod read_path_merge_base_audit;
mod reftable_interop;
mod reftable_lifecycle;
mod status_diff_parallel_bloom_perf;
mod status_diff_syscall_perf;
mod store_conformance;
mod symlinks_false;
mod transport_have_closure_and_shallow_pull;
mod transport_have_closure_shallow_audit;
mod virtual_merge_base_scaling;
mod w19_clone_transfer_limits_and_perf;
mod w20_clone_reference_transfer_perf;
mod w20_dag_reftable_ahead_behind_perf;
mod w20_odb_pack_window_perf;
mod w20_status_diff_checkout_perf;
mod w42_cruft_rev_midx;
mod w42_history_merge_depth;
mod w42_inspection_formats;
mod w42_plumbing_commands;
mod w50_read_hotspot_scaling;
mod w53_fsck_ref_in_want;
mod w53_maintenance_push_parity;
mod w54_scalar_url_parse;
mod w54_transport_dst_mbt;
mod w55_log_scaling;
mod wave10_cli_fuzzer_parity;
mod wave10_gitmodules_octopus_pack;
mod wave10_merge_apply_followups;
mod wave11_apply_write_tree_perf;
mod wave11_lazy_graph_lca_topo_bloom;
mod wave11_log_e_rename_limit;
mod wave12_dag_history;
mod wave12_hardening_mbt;
mod wave12_hardening_scaling;
mod wave12_odb_pack;
mod wave12_stash_histogram_apply;
mod wave13_dag_bisect_lstree;
mod wave13_pack_midx_transport;
mod wave13_refs_reftable;
mod wave13_worktree_diff_sparse;
mod wave14_dag_describe_ere;
mod wave14_history_bloom_log;
mod wave14_mega_renames;
mod wave14_odb_packed_refs;
mod wave15_midx_bitmap_pack;
mod wave15_worktree_renames_myers;
mod wave16_promisor_fsck_repack;
mod wave16_sparse_worktree_shallow;
mod wave17_branch_worktree;
mod wave17_checkout_status_stash;
mod wave17_grep_log_shortlog_rangediff;
mod wave18_history_plumbing_scaling;
mod wave19_checkout_worktree_perf;
mod wave19_dag_history_merge_scaling;
mod wave19_refs_midx_bloom;
mod wave21_checkout_status_diff_perf;
mod wave21_history_dag_merge_perf;
mod wave21_pack_odb_midx_perf;
mod wave21_reftable_ref_format_perf;
#[path = "core_suite/wave22_fastio_pack.rs"]
mod wave22_fastio_pack;
#[path = "core_suite/wave22_history_dag.rs"]
mod wave22_history_dag;
#[path = "core_suite/wave22_refs_rss.rs"]
mod wave22_refs_rss;
#[path = "core_suite/wave22_worktree_blame.rs"]
mod wave22_worktree_blame;
#[path = "core_suite/wave23_bisect_octopus_describe_log.rs"]
mod wave23_bisect_octopus_describe_log;
#[path = "core_suite/wave23_blame_dirstat_rename.rs"]
mod wave23_blame_dirstat_rename;
#[path = "core_suite/wave23_patch_requestpull_mergetree.rs"]
mod wave23_patch_requestpull_mergetree;
#[path = "core_suite/wave23_shortlog_refs_pack_floor.rs"]
mod wave23_shortlog_refs_pack_floor;
#[path = "core_suite/wave24_blame_ignore_revs.rs"]
mod wave24_blame_ignore_revs;
#[path = "core_suite/wave24_pathlog_combined.rs"]
mod wave24_pathlog_combined;
#[path = "core_suite/wave24_status_checkout_diff.rs"]
mod wave24_status_checkout_diff;
#[path = "core_suite/wave24_unindexed_walk_pack_idx.rs"]
mod wave24_unindexed_walk_pack_idx;
#[path = "core_suite/wave25_pack_midx_blame_synth.rs"]
mod wave25_pack_midx_blame_synth;
#[path = "core_suite/wave25_pathlog_merge_show.rs"]
mod wave25_pathlog_merge_show;
#[path = "core_suite/wave25_startup_short_cmds.rs"]
mod wave25_startup_short_cmds;
#[path = "core_suite/wave25_worktree_daily.rs"]
mod wave25_worktree_daily;
mod wave26_28_mbt;
mod wave3_attr_source_worktree;
mod wave3_dag_log;
mod wave3_diff_patch;
mod wave3_grep_blame;
mod wave4_bundle_archive_tag_stash;
mod wave4_read_perf;
mod wave4_sequencer_worktree;
mod wave5_carryovers_cli_flags;
mod wave5_index_submodules;
mod wave5_perf_cliffs;
mod wave6_config_diff_rev_parse;
mod wave6_history_pretty;
mod wave6_status_restore_worktree;
mod wave7_dag_perf_log;
mod wave7_grep_diff_flags;
mod wave7_worktree_apply;
mod wave8_dag_merge_base_log_perf;
mod wave8_merge_tree_apply_cache;
mod wave8_show_m_rename_similarity;
mod wave9_historic_modes_timezones;
mod wave9_merge_conflict_binary_apply;
mod wave9_pack_archive_limits;
