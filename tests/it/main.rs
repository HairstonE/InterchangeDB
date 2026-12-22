//! The `it` integration-test harness (build-times P2).
//!
//! Every module below was a standalone tests/*.rs binary; each one
//! statically linked the whole lib, so a one-line src/ edit relinked 88
//! binaries. One harness links once. Slow suites live in the sibling
//! `stress` harness.

mod common;

#[cfg(feature = "shuttle")]
mod bpm_delete_shuttle;
#[cfg(feature = "shuttle")]
mod bpm_flush_shuttle;
#[cfg(feature = "shuttle")]
mod bpm_swap_shuttle;
#[cfg(feature = "shuttle")]
mod btree_scan_shuttle;
#[cfg(feature = "shuttle")]
mod gc_commit_prune_shuttle;
#[cfg(feature = "shuttle")]
mod gc_interval_shuttle;
#[cfg(feature = "shuttle")]
mod gc_registry_shuttle;
#[cfg(feature = "shuttle")]
mod txn_checkpoint_shuttle;

mod acid_test;
mod aggregates_more_equivalence_test;
mod analyze_table_test;
mod batch_bridge_proptest;
mod batch_rerun_test;
mod batch_scan_decoder_test;
mod binder_predicate_coercion_test;
mod binder_proptest;
mod boolean_expressions_equivalence_test;
mod btree_byte_overflow_test;
mod btree_concurrent_test;
mod btree_delete_test;
mod btree_engine_test;
mod btree_insert_test;
mod btree_iter_bounds_test;
mod btree_large_scan_test;
mod btree_overwrite_growth_test;
mod btree_reopen_test;
mod btree_scan_test;
mod btree_tombstone_test;
mod buffer_pool_integration;
mod buffer_pool_manager_test;
mod cast_equivalence_test;
mod catalog_index_engine_test;
mod catalog_table_test;
mod checkpoint_prune_test;
mod common_smoke;
mod config_equivalence;
mod config_proptest;
mod correlated_plan_once_test;
mod crash_recovery_test;
mod cross_engine_differential;
mod cte_equivalence_test;
mod cte_recursive_test;
mod database_test;
mod db46_test;
#[cfg(unix)]
mod ddl_durability_test;
mod deadlock_test;
mod decode_fuzz_test;
mod derived_once_test;
mod derived_table_test;
mod deterministic_test;
mod disk_manager_conformance;
mod doombench_forms_test;
mod doombench_test;
mod doombench_upstream_parse_test;
mod drop_table_reopen_test;
mod dst_recovery_test;
mod elle_history_test;
mod engine_conformance;
mod exists_join_test;
mod explain_goldens;
mod fault_injection_test;
mod filter_pushdown_test;
mod float_test;
mod function_equivalence_test;
mod gc_commit_prune_fault_test;
mod gc_commit_prune_test;
mod gc_prune_test;
mod gc_snapshot_test;
mod gc_test;
mod gc_tombstone_crash_test;
mod generated_keys_test;
mod goldenscript_bpm;
mod goldenscript_btree;
mod goldenscript_lsm;
mod hash_aggregate_test;
mod hash_join_keys_test;
mod hash_join_test;
mod hermitage_si_test;
mod index_engine_reopen_test;
mod index_maintenance_test;
mod index_mvcc_recheck_test;
mod index_nested_loop_join_test;
mod index_persistence_test;
mod index_scan_test;
mod isolation_conformance;
mod join_strategy_equivalence_test;
mod joined_write_test;
mod kept_scans_test;
mod lock_manager_test;
mod lsm_atomic_flush_test;
mod lsm_engine_test;
mod lsm_lazy_scan_test;
mod merge_order_consumption_test;
mod mvcc_isolation_test;
mod mvcc_si_conflict_test;
mod near_limit_sizes_test;
mod nested_loop_join_test;
mod now_default_test;
mod number_types_differential_test;
mod number_types_test;
mod numeric_bare_test;
mod open_lock_test;
mod operator_tree_test;
mod oracle_peek_read_test;
mod plan_cache_scalars_test;
mod plan_cache_test;
mod planner_comparison_test;
mod planner_determinism_test;
mod planner_index_scan_test;
mod planner_three_way_test;
mod predicate_pushdown_test;
mod prepared_statement_test;
mod preset_test;
mod proptest_test;
mod push_equivalence_test;
mod q37_lost_write_probe;
mod q43_index_lock_probe;
mod replacer_conformance;
mod schema_columns_reopen_test;
mod select_shapes_equivalence_test;
mod selinger_reorder_test;
mod session_planner_test;
mod simfs_power_loss_test;
mod slt;
mod sort_operator_test;
mod sql_e2e_test;
mod stats_persistence_test;
mod subquery_expr_test;
mod table_function_test;
mod torn_page_recovery_test;
mod tpcc_transactions_test;
mod tpch_harness_test;
mod txn_database_test;
mod txn_engine_test;
mod txn_isolation_test;
mod views_test;
// Unix only: the tests assert death by SIGABRT.
#[cfg(unix)]
mod page_journal_test;
// Unix only: the tests assert death by SIGABRT (`ExitStatusExt::signal`).
#[cfg(unix)]
mod page_journal_wal_rule_test;
mod recovery_writer_state_test;
// Unix only: the tests assert death by SIGABRT.
#[cfg(unix)]
mod wal_commit_failure_test;
mod wal_group_commit_test;
mod wal_test;
