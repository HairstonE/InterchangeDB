# teeth: planted-bug corpus

This corpus checks that the test gates go red on bugs we already fixed.
Each patch in `patches/` puts one closed bug back, in source files only.
`run.sh` applies the patch, runs the guard test command, and restores the tree.

## Run

    teeth/run.sh Q-NN

The tracked tree must be clean. The script builds first, outside the timeout.
It then runs the guard under `timeout -k 10` (default 300 s; a third column in
`guards.tsv` overrides it). Set `GUARD="..."` to try another command.

Exit codes: 0 = caught (guard failed), 1 = NOT caught (guard passed),
2 = setup error or patch does not compile, 3 = HANG (timeout).

## Results (run on 1584df5)

Times exclude the patched rebuild, which can take several minutes.

| Bug | Patch removes | Guard | Result | Seconds |
|-----|---------------|-------|--------|---------|
| Q-43 | the `lock_for_write` on the unique-index value | `cargo test --test it q43 -j 2` | caught | 0 (test), rebuild ~500 |
| Q-40 | header latch dropped before the root is locked (`get_root_read_guard`) | `cargo test --test stress q37_minimal_repro_2w1r_1sentinel -j 2` | caught (180 missed reads) | 8 |
| Q-40 | same patch | `cargo test --features shuttle --test it btree_scan_shuttle -j 2` | NOT caught | 101 |
| Q-40 | same patch | `cargo test --test stress q37 -j 2` (all q37 probes) | HANG (18+ min, 35 threads asleep, killed by hand) | n/a |
| Q-37 | left guard dropped before the leaf guard is taken in `redistribute_leaf_from_left_ctx` | `cargo test --test stress q37_probe_4t_4k_del -j 2` | caught | 6 |
| Q-37 | same patch | `cargo test --test stress q37_minimal_repro_2w1r_1sentinel -j 2` | NOT caught | 8 |
| Q-37 | same patch | `cargo test --features shuttle --test it btree_scan_shuttle -j 2` | caught (`shuttle_scan_vs_merge_pct`) | 38 |
| Q-42 | the `table_id` prefix in `row_lock_key` | `cargo test --test it txn_engine -j 2` | caught (2 tests, debug_assert in `TxnEngine::put`) | 0 |
| Q-30 | flush moved after unmap, outside `pt.write` (`evict_page`) | `cargo test --features shuttle --test it bpm_swap_shuttle -j 2` | caught (swap_vs_eviction_pct, three_writer_storm_pct) | 109 |
| Q-30 | same patch | `cargo test --features shuttle --test it shuttle_same_page_miss -j 2` | NOT caught | 44 |
| Q-35 | the replacer restore in the phase 3 abandon branch of `evict_page` | `cargo test --features shuttle --test it shuttle_three_writer_storm_pct -j 2` | caught | 10 |
| Q-36 | the byte bound in `LeafNode::needs_split` | `cargo test --test it btree_byte_overflow -j 2` | caught (3 tests) | 1 |

## Findings

- The shuttle model named for Q-30 (`same_page_miss`) does not catch the Q-30 patch. Other BPM models do.
- The un-ignored `btree_scan_shuttle` models do not catch the Q-40 patch.
- The Q-37 patch is one of several ways to break the fix. The full Q-37 fix has other parts (steal-from-right, internal redistributes, stale-chain validation). Only the left-steal handoff is planted here.
- The Q-40 patch matches the original bug (root id read, latch dropped, root locked later). With the other fixes in place it shows up as missed reads in the minimal repro. The wide `q37` filter hangs instead.
- Q-36 is planted only in the leaf `needs_split`. Internal-node and merge byte checks are not planted.
