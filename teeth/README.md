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
| Q-40 | same patch | `cargo test --features shuttle --test it btree_scan_shuttle -j 2` (scan models only, before F-10) | NOT caught | 101 |
| Q-40 | same patch | `GUARD="cargo test --features shuttle --test it shuttle_get_vs_root_split_pct -j 3" teeth/run.sh Q-40` (F-10 model; passes on clean in 29 s) | caught (`MISS: live key ts=1 read as absent during a root split`) | 0 |
| Q-40 | same patch | `cargo test --test stress q37 -j 2` (all q37 probes) | HANG (18+ min, 35 threads asleep, killed by hand) | n/a |
| Q-40 | same patch | `q37_probe_8t_4k_longrun` alone, no time limit | intermittent HANG (2 of 4 runs; clean: 0 of 2, finishes in ~80 s) | n/a |
| Q-37 | left guard dropped before the leaf guard is taken in `redistribute_leaf_from_left_ctx` | `cargo test --test stress q37_probe_4t_4k_del -j 2` | caught | 6 |
| Q-37 | same patch | `cargo test --test stress q37_minimal_repro_2w1r_1sentinel -j 2` | NOT caught | 8 |
| Q-37 | same patch | `cargo test --features shuttle --test it btree_scan_shuttle -j 2` | caught (`shuttle_scan_vs_merge_pct`) | 38 |
| Q-42 | the `table_id` prefix in `row_lock_key` | `cargo test --test it txn_engine -j 2` | caught (2 tests, debug_assert in `TxnEngine::put`) | 0 |
| Q-30 | flush moved after unmap, outside `pt.write` (`evict_page`) | `cargo test --features shuttle --test it bpm_swap_shuttle -j 2` | caught (swap_vs_eviction_pct, three_writer_storm_pct) | 109 |
| Q-30 | same patch | `cargo test --features shuttle --test it shuttle_same_page_miss -j 2` | NOT caught | 44 |
| Q-35 | the replacer restore in the phase 3 abandon branch of `evict_page` | `cargo test --features shuttle --test it shuttle_three_writer_storm_pct -j 2` | caught | 10 |
| Q-36 | the byte bound in `LeafNode::needs_split` | `cargo test --test it btree_byte_overflow -j 2` | caught (3 tests) | 1 |
| Q-46 | `handle_cache_miss` reads the disk first with no latch and no mapping, then publishes (old order) | `cargo test --features shuttle --test it shuttle_q46_stale_publish_pct -j 2` | caught (`stale publish: write lost`) | 1 |
| Q-47 | the public flush (`flush_page`) clears the dirty flag after the latch is dropped | `cargo test --features shuttle --test it shuttle_q47_dirty_cleared_pct -j 2` | caught (`PageId(1) lost an update`) | 0 |
| Q-48 | `flush_page` uses the frame with no pin and no page-id check | `cargo test --features shuttle --test it shuttle_q48_flush_without_pin_pct -j 2` | caught (`PageId(1) holds another page's bytes`, wrong bytes, not an assert) | 1 |
| Q-51 | eviction phase 2 blocks on the victim's read latch (`frame.page()` for `frame.try_page()`) | `cargo test --features shuttle --test it shuttle_q51_evict_vs_latch_holder_pct -j 2` (400 s limit) | caught 3 of 3 runs (exit 0): shuttle `deadlock!`, all three tasks blocked | 0 (test), 7 with build |
| Q-51 | same patch | `cargo test --test stress q37_probe_8t_4k_longrun -j 2` (240 s limit; the old guard) | intermittent HANG: 1 of 6 runs hung (exit 3 under `run.sh`), 5 of 6 passed in 70-101 s | 244 on the hang |
| Q-49 | the flush error in `evict_page` returns early with `?` and leaves the reservation pin | `cargo test --test it failed_flush_in_eviction_leaves_no_pin_and_loses_no_write -j 2` | caught (pin count 1, expected 0) | 0 (test), 23 with build |
| Q-50 | `delete_page` drops `pt` before the unmap cleanup (set id, clear dirty, replacer remove, free-list push) | `cargo test --features shuttle --test it bpm_delete_shuttle -j 2` | caught (3 of 3 tests; `frame double-owned or leaked`); the clean run takes 131 s | 0 (test), 7 with build |

## Findings

- Intended (F-10 gap 3): `shuttle_same_page_miss` does not catch the Q-30 patch. Q-30 had two root causes. The patch plants the first one (flush after unmap in `evict_page`, with the abandon check no longer looking at `is_dirty`). `same_page_miss_scenario` was written for the second one (two threads missing one page and creating a ghost frame), and it says so in its doc comment. No eviction races a dirty flush in that model. The other BPM models catch the patch.
- Closed (F-10 gap 1): the scan models in `btree_scan_shuttle` never read through `get`/`contains`, so they could not see Q-40. `shuttle_get_vs_root_split_pct` now does: a reader does `get` on two live keys while a writer splits the root leaf. It passes on clean code and fails under the Q-40 patch. Only the split shape was needed. A collapse shape was not tried, because the split shape already catches it.
- Intended (F-10 gap 4): `q37_minimal_repro_2w1r_1sentinel` does not catch the Q-37 patch. Its file header says it was opened for Q-37 and found Q-40 instead. It drives `get` on one sentinel key, and the file records that `scan` never missed there. The Q-37 patch breaks the leaf redistribute handoff, which only a scan sees. `q37_probe_4t_4k_del` and `shuttle_scan_vs_merge_pct` catch it.
- Open (F-10 gap 2): with Q-40 planted, the hang is in `q37_raw_btree_scan_freshness_probe::q37_probe_8t_4k_longrun`. Run one at a time with the patch applied and a 120 s limit, 10 of the other 11 freshness configs finished with no miss, each in under 25 s (`4t_4k` was not run). The minimal repro fails as designed. The 56 s raw probe is `#[ignore]`d. The hang is intermittent: 2 of 4 runs with the patch, 0 of 2 on clean code. In the hung state the process has all 18 threads asleep in `futex_wait` and zero CPU, and prints no panic. Every writer thread is still alive (a prober only exits after its writer drops its channel sender), and a writer never waits on the channel, so the writers are asleep inside the engine, not in the test. This points at a lock or latch wait in `crates/`, reachable only after a reader lands on a stale root page. Stacks could not be taken (`ptrace_scope` is 1; two runs under gdb both passed). So whether it is a real deadlock in the engine, or a wait on a freed and reused page that only the planted fault reaches, is not known. It is not fixed. The test now has a watchdog in `run_probe`: if one run takes longer than 600 s it prints `Q-37 probe HANG` and aborts, so a hang fails in 10 minutes instead of blocking the suite.
- The Q-37 patch is one of several ways to break the fix. The full Q-37 fix has other parts (steal-from-right, internal redistributes, stale-chain validation). Only the left-steal handoff is planted here.
- The Q-40 patch matches the original bug (root id read, latch dropped, root locked later). With the other fixes in place it shows up as missed reads in the minimal repro. The wide `q37` filter hangs instead.
- Q-36 is planted only in the leaf `needs_split`. Internal-node and merge byte checks are not planted.
- Q-51: the stress probe is probabilistic (1 hang in 6 runs with the patch), so `shuttle_q51_evict_vs_latch_holder_pct` is now the guard. Interleaving: B holds the write latch on page 1 and misses on page 0, so its only victim is page 2's frame, which phase 1 reserves. C then hits page 2, write-latches it, and asks for page 1. B's blocking flush waits for C, C waits for B. Shuttle reports the deadlock. The stress probe stays as a second, slower check (`GUARD=... teeth/run.sh Q-51`).
