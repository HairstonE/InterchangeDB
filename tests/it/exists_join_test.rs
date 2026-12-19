//! DB-60: a correlated EXISTS / NOT EXISTS on equality keys runs as a hash
//! semi join / anti join (`tests/slt/exists_join.slt`).
//!
//! - Path 3 (golden) and path 2 (equivalence): the whole slt file under every
//!   planner and both execution models; every expected value in it is
//!   Postgres 18's. A semi or anti join bails the Selinger and memo planners
//!   to the shared textual lowering, so each configuration is checked.
//! - Path 3 (golden): EXPLAIN pins under every planner, so an answer that
//!   stays right while the plan falls back to the per-row subquery still
//!   fails. With the rewrite disabled these pins fail and the slt passes.
//! - Path 2 (equivalence): seeded random tables and EXISTS forms, each run
//!   twice — as written (it must plan a semi or anti join) and wrapped in
//!   `NOT (...)` so the conjunct is no longer an EXISTS and keeps the per-row
//!   path (it must not plan one). The two answers must be equal.

use sqllogictest::{DBOutput, DB};

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];
const MODELS: [&str; 3] = interchangedb::doombench::EXEC_MODEL_NAMES;

#[test]
fn exists_join_slt_runs_under_every_configuration() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/exists_join.slt");
    for planner in PLANNERS {
        for model in MODELS {
            crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("exists_join.slt under {planner}/{model}: {e}"));
        }
    }
}

type Db =
    crate::slt::SltDb<interchangedb::session::Session<interchangedb::engines::btree::BTreeEngine>>;

/// Run `sql` and return its rows, one string per row (cells joined by a
/// space); an EXPLAIN gives one row per plan line.
fn rows(db: &mut Db, sql: &str) -> Vec<String> {
    match db.run(sql) {
        Ok(DBOutput::Rows { rows, .. }) => rows.into_iter().map(|r| r.join(" ")).collect(),
        Ok(DBOutput::StatementComplete(_)) => Vec::new(),
        Ok(_) => panic!("unexpected output for {sql}"),
        Err(e) => panic!("{sql}: {e}"),
    }
}

/// The plan shapes DB-60 adds, pinned under every planner. HOW: each query is
/// EXPLAINed on empty tables and compared line by line. The semi or anti join
/// bails the Selinger and memo planners to the shared textual lowering, so
/// all three give the same plan. The WHERE's other conjuncts run below the
/// join (a Filter over the outer side, or pushed into its scan). The last pin
/// is the control: a non-equality keeps the per-row subquery (a Filter). A
/// `Subquery[i]` plan printed after the outer plan is not part of a pin.
#[test]
fn exists_join_explain_pins() {
    let cases: [(&str, &[&str]); 5] = [
        (
            "SELECT id FROM o WHERE EXISTS (SELECT 1 FROM i WHERE i.a = o.a)",
            &[
                "Projection([0])",
                "HashJoin(semi, outer_key=1, inner_key=1)",
                "SeqScan(o)",
                "SeqScan(i)",
            ],
        ),
        // The DOOMbench form: CAST keys over float8 and an inner-only filter,
        // beside another WHERE conjunct.
        (
            "SELECT id FROM o WHERE o.b > 0 AND NOT EXISTS (SELECT 1 FROM grid m \
             WHERE m.x = CAST(o.fx AS INT) AND m.y = CAST(o.fy AS INT) AND m.tile = '#')",
            &[
                "Projection([0])",
                "HashJoin(anti, outer_keys=[CAST(c3 AS Int32), CAST(c4 AS Int32)], inner_keys=[c0, c1])",
                "Filter",
                "SeqScan(o)",
                "Filter",
                "SeqScan(grid)",
            ],
        ),
        // After a join: the WHERE's cross-table conjunct runs first.
        (
            "SELECT o.id FROM o, i WHERE o.a < i.a \
             AND EXISTS (SELECT 1 FROM grid WHERE grid.x = i.b AND grid.y = o.b)",
            &[
                "Projection([0])",
                "HashJoin(semi, outer_keys=[c7, c2], inner_keys=[c0, c1])",
                "Filter",
                "NestedLoopJoin",
                "SeqScan(o)",
                "SeqScan(i)",
                "SeqScan(grid)",
            ],
        ),
        // In the step of a recursive query.
        (
            "WITH RECURSIVE w AS (SELECT id, fx FROM o UNION ALL SELECT id, fx + 1 FROM w \
             WHERE NOT EXISTS (SELECT 1 FROM grid g WHERE g.x = CAST(w.fx AS INT))) \
             SELECT id FROM w",
            &[
                "Projection([0])",
                "RecursiveUnion(w)",
                "Start",
                "Projection([0, 3])",
                "SeqScan(o)",
                "Step",
                "Compute[c0, (c1 + Float8(Float8(1.0)))]",
                "HashJoin(anti, outer_keys=[CAST(c1 AS Int32)], inner_keys=[c0])",
                "WorkTableScan(w)",
                "SeqScan(grid)",
            ],
        ),
        // The control: the per-row subquery (the memo planner's EXPLAIN
        // prints no `Subquery[0]` plan after it, so the pin is the outer plan).
        (
            "SELECT id FROM o WHERE EXISTS (SELECT 1 FROM i WHERE i.a < o.a)",
            &["Projection([0])", "Filter", "SeqScan(o)"],
        ),
    ];
    for planner in PLANNERS {
        let mut db = crate::slt::slt_db_with(planner, "volcano");
        for sql in [
            "CREATE TABLE o (id INT PRIMARY KEY, a INT, b INT, fx DOUBLE PRECISION, fy DOUBLE PRECISION)",
            "CREATE TABLE i (id INT PRIMARY KEY, a INT, b INT)",
            "CREATE TABLE grid (x INT, y INT, tile VARCHAR(1), PRIMARY KEY (x, y))",
        ] {
            rows(&mut db, sql);
        }
        for (sql, expected) in cases {
            let plan: Vec<String> = rows(&mut db, &format!("EXPLAIN {sql}"))
                .into_iter()
                .map(|line| line.trim().to_string())
                .collect();
            let outer_plan = match plan.iter().position(|line| line == "Subquery[0]:") {
                Some(end) => &plan[..end],
                None => &plan[..],
            };
            assert_eq!(outer_plan, expected, "{planner}: {sql}");
        }
    }
}

/// The one case where the join form keeps the per-row form's answer and
/// Postgres 18's hash anti join does not: an empty inner table, and an outer
/// key whose CAST fails. HOW: the anti join's empty table matches nothing, so
/// it emits every outer row without evaluating the key, as the per-row NOT
/// EXISTS did (an empty subquery reads no row). Postgres 18 raises `integer
/// out of range` there (see the NOTE on `HashJoin`); returning the rows is
/// the decision recorded in that NOTE, pinned here so a change is seen.
#[test]
fn anti_join_with_an_empty_inner_evaluates_no_key() {
    for planner in PLANNERS {
        for model in MODELS {
            let mut db = crate::slt::slt_db_with(planner, model);
            rows(
                &mut db,
                "CREATE TABLE o (id INT PRIMARY KEY, fx DOUBLE PRECISION)",
            );
            rows(&mut db, "CREATE TABLE e (x INT)");
            rows(&mut db, "INSERT INTO o VALUES (1, 1.5), (2, 1e20)");
            let sql = "SELECT id FROM o WHERE NOT EXISTS \
                       (SELECT 1 FROM e WHERE e.x = CAST(o.fx AS INT)) ORDER BY id";
            assert!(rows(&mut db, &format!("EXPLAIN {sql}"))
                .join("\n")
                .contains("anti"));
            assert_eq!(rows(&mut db, sql), ["1", "2"], "{planner}/{model}");
        }
    }
}

/// Seeded xorshift64: the workload is data fixed by its seed, with no
/// dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// One of `choices`, uniformly.
    fn pick<'a>(&mut self, choices: &[&'a str]) -> &'a str {
        choices[(self.next() % choices.len() as u64) as usize]
    }
}

/// The subquery WHEREs the seeded check runs, each a conjunction that
/// qualifies: one or two key parts (mixed int / bigint / numeric types, an
/// expression and a CAST of a float8), with and without an inner-only filter.
const CONDITIONS: [&str; 6] = [
    "t.a = s.a",
    "t.a = s.a AND t.b = s.b",
    "s.c = t.c AND t.id > 2",
    "t.b = s.a + 1 AND t.c = s.c",
    "t.a = CAST(s.f AS INT)",
    "t.f = s.f AND t.a = s.b",
];

/// Fresh tables `s` (outer) and `t` (inner) for one seed: up to 12 rows each
/// (0 rows too, so an empty side is covered), key values drawn from a few
/// small values so keys collide (duplicate matches), and NULL in every key
/// column.
fn seeded_tables(db: &mut Db, rng: &mut Rng) {
    rows(
        db,
        "CREATE TABLE s (id INT PRIMARY KEY, a INT, b INT, c NUMERIC(6,2), f DOUBLE PRECISION)",
    );
    rows(
        db,
        "CREATE TABLE t (id INT PRIMARY KEY, a BIGINT, b INT, c INT, f DOUBLE PRECISION)",
    );
    let int = ["0", "1", "2", "NULL"];
    let numeric = ["0.00", "1", "1.50", "2.00", "NULL"];
    let float = [
        "0.0",
        "CAST('-0' AS DOUBLE PRECISION)",
        "1.0",
        "1.5",
        "2.5",
        "NULL",
    ];
    for table in ["s", "t"] {
        let row_count = rng.next() % 13;
        for id in 0..row_count {
            let (a, b) = (rng.pick(&int), rng.pick(&int));
            let c = if table == "s" {
                rng.pick(&numeric)
            } else {
                rng.pick(&int)
            };
            let f = rng.pick(&float);
            rows(
                db,
                &format!("INSERT INTO {table} VALUES ({id}, {a}, {b}, {c}, {f})"),
            );
        }
    }
}

/// Path 2: for 25 seeds under every planner and both execution models, each
/// condition in `CONDITIONS` under EXISTS and NOT EXISTS plans a semi or anti
/// join, its `NOT (...)`-wrapped twin (`NOT (NOT EXISTS ...)` for EXISTS,
/// `NOT (EXISTS ...)` for NOT EXISTS) plans the per-row subquery, and both
/// return the same rows in the same order.
#[test]
fn exists_join_equals_the_per_row_form_on_seeded_tables() {
    for planner in PLANNERS {
        for model in MODELS {
            for seed in 1..=25u64 {
                let mut db = crate::slt::slt_db_with(planner, model);
                let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                seeded_tables(&mut db, &mut rng);
                for condition in CONDITIONS {
                    let subquery = format!("(SELECT 1 FROM t WHERE {condition})");
                    for (joined, per_row, marker) in [
                        (
                            format!("EXISTS {subquery}"),
                            format!("NOT (NOT EXISTS {subquery})"),
                            "HashJoin(semi",
                        ),
                        (
                            format!("NOT EXISTS {subquery}"),
                            format!("NOT (EXISTS {subquery})"),
                            "HashJoin(anti",
                        ),
                    ] {
                        let query = |filter: &str| {
                            format!("SELECT s.id FROM s WHERE s.id >= 0 AND {filter} ORDER BY 1")
                        };
                        let (joined, per_row) = (query(&joined), query(&per_row));
                        let config = format!("{planner}/{model} seed {seed}");
                        let joined_plan = rows(&mut db, &format!("EXPLAIN {joined}")).join("\n");
                        let per_row_plan = rows(&mut db, &format!("EXPLAIN {per_row}")).join("\n");
                        assert!(
                            joined_plan.contains(marker),
                            "{config}: {joined}\n{joined_plan}"
                        );
                        assert!(
                            !per_row_plan.contains("HashJoin"),
                            "{config}: {per_row}\n{per_row_plan}"
                        );
                        assert_eq!(
                            rows(&mut db, &joined),
                            rows(&mut db, &per_row),
                            "{config}: {joined}"
                        );
                    }
                }
            }
        }
    }
}
