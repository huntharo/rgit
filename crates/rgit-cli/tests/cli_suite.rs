//! The single `rgit-cli` integration-test binary (PWR-536).
//!
//! `Cargo.toml` sets `autotests = false`, so Cargo builds only this target.
//! Every top-level `tests/*.rs` file is one module below; the shared fixture
//! modules are mounted once here and imported by each test module.
//! `scripts/check-policy.py` fails when a test file is not declared below, and
//! tests that re-run this binary must filter on `<module>::<test>`.

// Shared fixtures.
#[allow(dead_code)]
mod fs_hardening_support;
#[allow(dead_code)]
mod lifecycle_support;
#[allow(dead_code)]
mod support;
#[allow(dead_code)]
#[path = "support/tar.rs"]
mod tar;
#[allow(dead_code)]
mod wave6_support;

// Test modules, one per former integration-test binary.
mod advanced_diff_merge_attributes;
mod alternates_atomic_push_shallow;
mod apfs_generation_cache;
mod apfs_mmap_detection;
mod apply_p1_matrix;
mod cache_tree;

mod apply_commit_worktree_p2_matrix;
mod apply_merge_rebase_stash_p3_matrix;
mod audit_dst;
mod audit_mbt;
mod audit_parity;
mod audit_parity_layout;
mod audit_parity_local;
mod audit_policy_matrix;
mod bisect_filters_branch_base;
mod blame_compaction_parity;
mod blame_rename_parity;
mod blame_symlink_and_grep_exit_parity;
mod bomb_guard;
mod boundary_policy_matrix_audit;
mod cgit_disk_lock_interop;
mod checkout_index_refs_geometric;
mod checkout_p1_matrix;
mod cli_config_policy_p2_matrix;
mod commit_add_reset_p1_matrix;
mod config_branch_worktree_diff;
mod config_cli_discovery_p1_matrix;
mod config_execution;
mod conformance;
mod core_fsync_cli_parity;
#[cfg(unix)]
mod cow_lfs_filter_sharing;
#[cfg(unix)]
mod cow_multivolume_donors;
#[cfg(unix)]
mod cow_reflink_worktree;
#[cfg(unix)]
mod cow_sampled_repair;
mod daily_workflows;
mod diff;
mod diff_alignment_parity;
mod diff_attr_source;
mod diff_cli;

mod diff_blame_grep_encoding_p3_matrix;
mod diff_blame_grep_p2_matrix;
mod diff_builtin_funcname;
mod diff_p1_batch1;
mod diff_p1_batch2;
mod diff_ranges_and_filter_transport;
mod diff_rename_ties;
#[cfg(debug_assertions)]
mod dst_crash_quarantine_audit;
mod eol_encoding_fuzz_matrix;
mod fast_io;
mod fast_io_notes_anonymize_revlist;
mod filter_drivers;
mod fmt_merge_p1_matrix;
mod fs_hardening;
mod fsmonitor;
mod g1_local;
mod gdat_midx_bitmap_fsck;
mod graph;
mod grep_attrs_and_parallel;
mod header_lookup_scaling;
mod history;
mod history_diff_ergonomics;
mod history_search_autosquash;
mod in_process_runner;
mod index_checkout_commit_cli_p3_matrix;
mod index_p0_matrix;
mod index_p1_matrix;

mod index_odb_tree_p2_matrix;
mod inspection;
mod interactive_workflows;
mod investigation_interchange;
mod lifecycle;
mod lifecycle_bare_init;
mod lifecycle_concurrency;
mod lifecycle_failpoints;
mod lifecycle_scaling;
mod lifecycle_write_gates;
mod log_status_p1_matrix;
mod ls_files_mainline_graph;
mod maintenance;
mod mega_repo_scale;
mod merge_identity_gating;
mod merge_p0_matrix;
mod merge_rebase_p2_matrix;
mod merge_strategies_and_power_cmds;
mod metadata_porcelain;
mod misc_workflows_p1_matrix;
mod multi_axis_parity_audit;
mod notes_replace;
mod odb_pack_gc_p0_matrix;
mod odb_pack_gc_p1_matrix;
mod operational_parity;
#[path = "cli_suite/orca_perf_regression.rs"]
mod orca_perf_regression;
mod orphan_apply3way_empty;
mod p0_transport_matrix;
#[cfg(debug_assertions)]
mod pack_auto_bloat_dst;
mod pack_plumbing;
mod pack_repack_engine_cli;
#[cfg(debug_assertions)]
mod pack_repack_engine_dst;
#[path = "cli_suite/pack_transfer_perf.rs"]
mod pack_transfer_perf;
mod pack_write;
mod partial_clone_bundle_uri;
mod patch_conflict_status;
mod patch_exchange_mbt_oracle;
mod patch_grep_notes_plumbing;
mod patch_merge_scaling;
mod pathspec_magic;
mod pathspec_mbt_oracle;
mod pathspec_p1_matrix;
mod perf_bitmap_clone_diff;
mod perf_mega_clone_checkout;
mod perf_pack_reuse_and_apfs_diff;
mod perf_parallel_diff_and_walk;
mod perf_rev_list_commit_graph;
mod perf_worktree_fd_cache_and_clean;
mod plumbing_and_reuc;
mod protocol_v2_push_porcelain_history;
mod prune_show_pulls_shortlog_describe;
mod queries_sparse;
mod read_path_merge_base_mbt;
mod real_world_lfs_and_global_excludes;
mod real_world_parity;
mod rebase_p1_matrix;
mod recursive_merge_base;
mod ref_format_rev_list_cat_file;
mod refs_p0_matrix;
mod refs_p1_matrix;
mod reftable_linked_worktrees;
mod reftable_parity_porcelain_v2;
mod rerere_and_blame;
mod reset_keep_blame_filters;
mod revision_p1_batch1;
mod revision_p1_batch2;

mod revision_log_refs_p2_matrix;
mod scaling_and_fanout_budgets;
mod server_services;
mod shallow_graft_parity;
mod signing_worktree;
mod split_index_untr_attrs_stash;
mod ssh_agent_signing;
mod ssh_v0_fallback_and_pack_exec;
mod status;
mod status_trust;
mod submodule_mbt_oracle;
mod submodule_p1_batch1;
mod submodule_p1_batch2;
mod submodule_zip_bundle;
mod submodules;
mod submodules_fs_security_p0_matrix;
mod t_matrix_batch1;
mod t_matrix_batch2;
mod t_matrix_batch3;
mod transport_external_ssh;
mod transport_http;
mod transport_local;
mod transport_p1_batch1;
mod transport_p1_batch2;
mod transport_p1_batch3;
mod transport_remote_fetch_head;
mod transport_ssh;
mod transport_submodule_p2_matrix;
mod transport_submodule_refs_p3_matrix;
mod tree_plumbing;
mod virtual_merge_base_mbt;

#[path = "cli_suite/merge_base_unindexed.rs"]
mod merge_base_unindexed;
#[path = "cli_suite/stat_cache_parity.rs"]
mod stat_cache_parity;
mod tree_attrs_policy_p1_matrix;
mod w20_cat_file_count_objects_perf;
mod w20_clone_shootout_perf;
mod w20_dag_refs_cli_perf;
mod w20_status_diff_cli_perf;
mod w42_history_merge_depth;
mod w42_inspection_formats;
mod w42_plumbing_commands;
mod w42_storage_maintenance;
mod w43_plumbing_porcelain_parity;
mod w50_read_hotspot_audit;
mod w52_read_hotspot_mbt;
mod w52_read_parity;
mod w53_fsck_and_ref_in_want;
mod w53_maintenance_push_parity;
mod w54_http_backend_fetch_pack;
mod w54_scalar_help_url_parse;
mod w55_log_scale_mbt;
mod wave10_cli_fuzzer_parity;
mod wave10_gitmodules_octopus_pack;
mod wave10_merge_apply_followups;
mod wave11_apply_write_tree_perf;
mod wave11_lazy_graph_lca_topo_bloom;
mod wave11_log_e_rename_limit;
mod wave12_catfile_pack_clean;
mod wave12_dag_revparse;
mod wave12_hardening_dst;
mod wave12_hardening_mbt;
mod wave12_hardening_scaling;
mod wave12_stash_histogram_apply;
mod wave13_dag_bisect_lstree;
mod wave13_pack_midx_transport;
mod wave13_refs_reftable;
mod wave13_worktree_diff_sparse;
mod wave14_dag_describe_ere;
mod wave14_history_bloom_log;
mod wave14_mega_renames;
mod wave14_odb_packed_refs;
mod wave15_history_dag_grep;
mod wave15_midx_bitmap_pack;
mod wave15_ref_merged_structure;
mod wave15_worktree_renames_myers;
mod wave16_promisor_fsck_repack;
mod wave16_refs_alternates_blame;
mod wave16_sparse_worktree_shallow;
mod wave16_transport_partial_push;
mod wave17_branch_worktree;
mod wave17_checkout_status_stash;
mod wave17_count_transport_emfile;
mod wave17_grep_log_shortlog_rangediff;
#[path = "cli_suite/wave18_cli_flags.rs"]
mod wave18_cli_flags;
#[path = "cli_suite/wave18_history_plumbing.rs"]
mod wave18_history_plumbing;
#[path = "cli_suite/wave18_repo_mode_matrix.rs"]
mod wave18_repo_mode_matrix;
#[path = "cli_suite/wave18_scaling_gate.rs"]
mod wave18_scaling_gate;
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "cli_suite/wave18_storage_scaling.rs"]
mod wave18_storage_scaling;
mod wave19_blame_parity_and_dag_perf;
mod wave19_cli_fast_dispatch_perf;
mod wave19_cli_parity;
mod wave20b_audit;
mod wave21_audit;
#[path = "cli_suite/wave21_checkout_status_diff.rs"]
mod wave21_checkout_status_diff;
#[path = "cli_suite/wave21_history_dag_merge.rs"]
mod wave21_history_dag_merge;
#[path = "cli_suite/wave21_pack_odb_midx.rs"]
mod wave21_pack_odb_midx;
#[path = "cli_suite/wave21_reftable_ref_format.rs"]
mod wave21_reftable_ref_format;
mod wave22_24_audit;
#[path = "cli_suite/wave22_fastio_pack.rs"]
mod wave22_fastio_pack;
#[path = "cli_suite/wave22_history_dag.rs"]
mod wave22_history_dag;
#[path = "cli_suite/wave22_refs_rss.rs"]
mod wave22_refs_rss;
#[path = "cli_suite/wave22_worktree_blame.rs"]
mod wave22_worktree_blame;
#[path = "cli_suite/wave23_bisect_octopus_describe_log.rs"]
mod wave23_bisect_octopus_describe_log;
#[path = "cli_suite/wave23_blame_dirstat_rename.rs"]
mod wave23_blame_dirstat_rename;
#[path = "cli_suite/wave23_patch_requestpull_mergetree.rs"]
mod wave23_patch_requestpull_mergetree;
#[path = "cli_suite/wave23_shortlog_refs_pack_floor.rs"]
mod wave23_shortlog_refs_pack_floor;
#[path = "cli_suite/wave24_blame_ignore_revs.rs"]
mod wave24_blame_ignore_revs;
#[path = "cli_suite/wave24_pathlog_combined.rs"]
mod wave24_pathlog_combined;
#[path = "cli_suite/wave24_status_checkout_diff.rs"]
mod wave24_status_checkout_diff;
#[path = "cli_suite/wave24_unindexed_walk_pack_idx.rs"]
mod wave24_unindexed_walk_pack_idx;
#[path = "cli_suite/wave25_pack_midx_blame_synth.rs"]
mod wave25_pack_midx_blame_synth;
#[path = "cli_suite/wave25_pathlog_merge_show.rs"]
mod wave25_pathlog_merge_show;
#[path = "cli_suite/wave25_startup_short_cmds.rs"]
mod wave25_startup_short_cmds;
#[path = "cli_suite/wave25_worktree_daily.rs"]
mod wave25_worktree_daily;
mod wave26_28_dst_scaling_audit;
mod wave3_attr_source_worktree;
mod wave3_dag_log_cli;
mod wave3_diff_patch;
mod wave3_grep_blame;
mod wave4_bundle_archive_tag_stash;
mod wave4_read_perf;
mod wave4_sequencer_worktree;
mod wave5_carryovers_cli_flags;
mod wave5_index_submodules;
mod wave5_perf_cliffs;
mod wave6_config_diff_rev_parse;
mod wave6_dst;
mod wave6_history_pretty;
mod wave6_linux_hunt;
mod wave6_mbt;
mod wave6_parity;
mod wave6_parsers;
mod wave6_review;
mod wave6_scaling;
mod wave6_status_restore_worktree;
mod wave6c_audit;
mod wave7_dag_perf_log;
mod wave7_grep_diff_flags;
mod wave7_worktree_apply;
mod wave7b_audit;
mod wave8_dag_merge_base_log_perf;
mod wave8_merge_tree_apply_cache;
mod wave8_show_m_rename_similarity;
mod wave8b_audit;
mod wave9_historic_modes_timezones;
mod wave9_merge_conflict_binary_apply;
mod wave9_pack_archive_limits;
mod workflow_ergonomics;
mod worktree_checkout_p0_matrix;
mod write_cli;
#[path = "cli_suite/write_crash_cuts.rs"]
mod write_crash_cuts;
#[path = "cli_suite/write_lock_budget.rs"]
mod write_lock_budget;
#[path = "cli_suite/write_state_mbt.rs"]
mod write_state_mbt;
#[path = "cli_suite/write_workflow_perf.rs"]
mod write_workflow_perf;
mod write_workflows_dst_mbt;
