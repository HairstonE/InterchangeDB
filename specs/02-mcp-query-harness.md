# IDB MCP Query Harness

2026-12-06 · Erich Hairston

## Revision 2026-12-06 (after review)

- Library: use the official Rust library `rmcp`. The harness is its own crate, so core crates gain no `tokio`.
- Startup takes a named preset, for example `--preset postgres-like`. The preset definition is shared by tests, benchmarks, and the harness.
- Write mode: read-only by default. `--allow-writes` allows writes. No chat message can change the mode. There is no per-write approval.
- The mode is always visible: server description, a new `status` tool, and every write result.
- Added a time limit per query.
- Added a section on how data gets in.
- Work breakdown: the "First pass: Erich" column is gone. Agents write all files. Erich approves the design and the tool surface.
- Repo anchors: the 10 code locations were verified correct on `main` at commit 6520d64, so they stay.
- Open decisions 1 and 3 are now closed. Decision 2 (engine flag) stays open.
- Dependencies: small or non-core dependencies are fine. A new one in a core crate is still Erich's decision.

## Goal and decision

IDB gets an MCP server (Model Context Protocol, a standard way for chat clients to call tools) so any MCP client (Claude Desktop, Claude Code, Droid) can explore and query a database in plain English. The LLM writes the SQL; IDB stays deterministic and has no LLM code inside it.

| | MCP server (chosen) | In-process loop calling an LLM API |
| --- | --- | --- |
| LLM vendor in the engine | None | API key and SDK in the repo |
| Clients | Any MCP client | Only a UI you build |
| Fits "config not fork" | Yes, mounts on `Session` | Adds network and async code to the workspace |
| Chat UI to build | None | Yes |

The harness is a client surface, not a seam. It does not touch the research thesis, and it changes no code in `crates/idb-*`.

The harness lands at milestone 5 of the factory order of work (`specs/01-software-factory-additions.md`). Agents write all of it. Erich approves the design and the tool surface before work starts. Gates decide the merge.

## Repo anchors

The harness uses only these existing APIs. The 10 code locations below were checked against `main` at commit 6520d64 and are correct. Recheck them if `main` moves.

| API | Location | Use in the harness |
| --- | --- | --- |
| `Session::prepare` | `src/session.rs:167` | Parse and bind without running; returns `PreparedStatement { logical }` |
| `Session::execute_prepared` | `src/session.rs:184` | Run the bound plan; pass `&[]` for params |
| `QueryResult` | `src/session.rs:67` | `Rows { schema, rows }`, `Affected`, `Ack`, `Explain(String)` |
| `Session::set_planner` | `src/session.rs:106` | Switch planner per session |
| `Planner` enum | `crates/idb-sql/src/sql/planner.rs:126` | `RuleBased`, `Selinger`, `VolcanoMemo` |
| `Catalog::list_tables` | `crates/idb-sql/src/catalog/manager.rs:292` | `list_tables` tool |
| `Catalog::get_table` | `crates/idb-sql/src/catalog/manager.rs:225` | `describe_table` tool |
| `Catalog::indexes_for_table` | `crates/idb-sql/src/catalog/manager.rs:361` | Index list in `describe_table` |
| `LogicalPlan` | `crates/idb-sql/src/sql/ir/logical.rs:35` | Read-only gate matches on its variants |
| `default_index_opener` | `crates/idb-storage/src/engines/mod.rs:23` | File-backed index engines on open |
| DB setup example | `src/bin/tpch.rs:1095-1131` | Copy the shape; swap the in-memory disk and opener for file-backed ones |

## Presets

A preset is a named set of config choices: engine, eviction policy, planner, execution model. Examples: `postgres-like`, `duckdb-like`.

- The harness starts with `--preset <name>`.
- The preset definition lives in one place and is the single source of truth. Tests, benchmarks, and the harness all read it. A preset added there is available in all three.
- The preset also names the reference database for answer checks (Postgres or DuckDB), per the factory spec.
- `set_planner` can still change the planner inside a session. The status tool reports the current value.

## Modes and visibility

The harness is read-only by default.

- A startup switch, `--allow-writes`, allows writes. Nothing else can.
- No message in a chat can change the mode. The LLM cannot ask for it and the user cannot type it into the chat.
- There is no per-write approval requirement. The mode is set once at startup by whoever starts the server.

The mode must always be visible, in three places:

1. The server description at connect, for example "InterchangeDB, preset postgres-like, READ-WRITE" or "... READ-ONLY".
2. A small `status` tool that returns the mode, the preset, and the data directory.
3. Every write result repeats the mode and the preset.

## How data gets in

Read-only mode needs a database that already has data. Two ways:

1. Start the server with `--allow-writes` on a scratch database and load data through `query`. Restart without the switch to read it safely.
2. Use the existing benchmark loaders (`src/bin/tpch.rs`, `src/bin/tpcc.rs`) to build a file-backed data directory, then point the harness at it.

Scratch databases are cheap. Never point `--allow-writes` at a database you want to keep.

## Tool surface

Six tools. Each returns JSON. Errors come back as tool results with `is_error: true` and the binder's message, so the LLM can fix its SQL and retry.

| Tool | Input | Output |
| --- | --- | --- |
| `status` | none | Mode (read-only or read-write), preset, data directory, active planner |
| `list_tables` | none | `["customer", "orders", ...]` |
| `describe_table` | `table` | Columns (name, type, nullable), primary key, indexes |
| `query` | `sql` | `{ columns, rows, row_count, truncated }`. In read-only mode, reads only. With `--allow-writes`, writes run and the result repeats the mode and preset. |
| `explain` | `sql` | The `QueryResult::Explain` tree as text |
| `set_planner` | `rule_based` \| `selinger` \| `volcano_memo` | Active planner name |

`set_planner` plus `explain` lets the LLM run one question under all three planners and compare plan shapes. That ties the harness to the research goal: a user can ask "why is this query slow under Selinger?" in plain English.

The binder's error text is the only feedback the LLM gets when IDB rejects SQL that DuckDB or Postgres accepts. Clear binder errors matter more here than anywhere else. The `unsupported` rows in `tests/oracle/DIVERGENCES.md` (factory spec, Addition 1) list exactly where those errors fire.

## Work breakdown

Agents write every file. Erich approves the design and the tool surface before work starts. Gates decide the merge.

| # | File | Content |
| --- | --- | --- |
| 1 | `Cargo.toml:6` | Add `"crates/idb-mcp"` to `members` |
| 2 | `crates/idb-mcp/Cargo.toml` | Depends on `interchangedb`, `serde`, `serde_json`, `rmcp`, and `tokio`. The harness is its own crate, so core crates do not gain `tokio`. |
| 3 | `crates/idb-mcp/src/main.rs` | Parse `--data-dir`, `--preset`, `--allow-writes`; open `Database` with `FileDiskManager`, `Catalog::open_persistent` with `default_index_opener()`; build one `Session`; start the stdio server with `rmcp` |
| 4 | `crates/idb-mcp/src/preset.rs` | Read the shared preset definition and build the config |
| 5 | `crates/idb-mcp/src/gate.rs` | `fn is_read_only(&LogicalPlan) -> bool`: `Select` and `Explain(Select)` return true; every other variant returns false |
| 6 | `crates/idb-mcp/src/render.rs` | `QueryResult` to JSON: column names from `schema`, rows as JSON values, cap at 200 rows, set `truncated` |
| 7 | `crates/idb-mcp/src/tools.rs` | One handler per tool. `query`: `prepare`, then mode check with `gate`, then `execute_prepared(&ps, &[])` under the time limit, then `render` |
| 8 | `crates/idb-mcp/tests/` | Tests in the next section |
| 9 | `crates/idb-mcp/README.md` | Client config snippet for Claude Desktop, Claude Code, and Droid |

The shared preset definition (row 4) may live in `testkit/` or a small shared module. Choose the place in the design approval.

## Safety rules and tests

In read-only mode the harness never writes, never opens a transaction, and never returns an unbounded result.

**Rules**

- The gate checks the bound plan, not the SQL text. String checks miss `EXPLAIN` wrappers and comments.
- In read-only mode, `BeginTxn`, `CommitTxn`, `AbortTxn`, `Analyze`, all DDL, and all DML are rejected with a fixed message naming the variant.
- With `--allow-writes`, the gate allows those variants. The mode comes only from the startup switch.
- Row cap of 200 per result. The LLM sees `truncated: true` and adds a `LIMIT` or an aggregate.
- Time limit per query. A cross join can return few rows and run for hours, so the row cap does not help. The default limit is set in the design approval. A query that hits it returns `is_error: true` and a message that names the limit.
- One statement per call. `prepare` already rejects more than one.
- The data dir is opened by this process only. Do not point the harness at a DB that another process has open.

**Tests** (`crates/idb-mcp/tests/`)

- [ ] Gate rejects `INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE`, `CREATE INDEX`, `BEGIN`, `ANALYZE` in read-only mode
- [ ] Gate accepts `SELECT` and `EXPLAIN SELECT`
- [ ] Gate rejects `EXPLAIN INSERT` in read-only mode
- [ ] With `--allow-writes`, an `INSERT` succeeds and the result states READ-WRITE and the preset
- [ ] No tool input changes the mode
- [ ] `status` returns the mode, preset, and data directory; the server description at connect states the mode
- [ ] A 500-row result returns 200 rows with `truncated: true`
- [ ] A cross join that would run for hours stops at the time limit with `is_error: true`
- [ ] A bind error returns `is_error: true` with the binder's message unchanged
- [ ] `set_planner` then `explain` returns a different plan tree for a 3-table join under `rule_based` and `selinger`
- [ ] Same query returns the same rows under all three planners (uses the `testkit` matrix)
- [ ] Each named preset starts and reports itself through `status`

## Open decisions

Closed on 2026-12-06:

1. Protocol library: `rmcp`. It accepts the `tokio` dependency because the harness is its own crate.
3. Write mode: read-only by default, `--allow-writes` at startup, no approval per write.

Still open:

2. **Engine choice at startup.** B+Tree only at first, or a `--engine btree|lsm` flag. The preset may already cover this, since a preset names the engine. Decide in the design approval.
