//! DB-55: hash joins on several keys and on expression keys
//! (`tests/slt/hash_join_keys.slt`).
//!
//! - Path 2 (equivalence) and path 3 (golden): the whole slt file under every
//!   planner and both execution models; every expected value in it is
//!   Postgres 18's. The composite and expression ONs bail the Selinger and
//!   memo planners to the shared textual lowering, which each planner drives
//!   with its own join selection, so each configuration is checked.
//! - Path 3 (golden): EXPLAIN pins under each planner, so an answer that
//!   stays right while the plan falls back to a nested loop still fails.
//! - Path 2 (equivalence): seeded random two-table joins with composite,
//!   mixed-type and expression keys, each run twice — as written (it must
//!   plan a HashJoin) and with its ON rewritten `NOT (x <> y OR ...)`, the
//!   same condition under three-valued logic that no key extraction matches
//!   (it must plan a NestedLoopJoin). The two answers must be equal.

use sqllogictest::{DBOutput, DB};

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];

#[test]
fn hash_join_keys_slt_runs_under_every_configuration() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/hash_join_keys.slt");
    for planner in PLANNERS {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("hash_join_keys.slt under {planner}/{model}: {e}"));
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

/// The tables the EXPLAIN pins plan over: the slt file's `l`/`r` (two INT
/// keys) and `rt`/`m` (the raytrace's float8 coordinates against INT tiles).
fn pin_db(planner: &str) -> Db {
    let mut db = crate::slt::slt_db_with(planner, "volcano");
    for sql in [
        "CREATE TABLE l (id INT PRIMARY KEY, a INT, b INT)",
        "CREATE TABLE r (id INT PRIMARY KEY, a INT, b INT)",
        "CREATE TABLE rt (id INT PRIMARY KEY, fx DOUBLE PRECISION, fy DOUBLE PRECISION)",
        "CREATE TABLE m (x INT, y INT, tile VARCHAR(1))",
    ] {
        rows(&mut db, sql);
    }
    db
}

/// The plan shapes DB-55 adds, each pinned under every planner. HOW: each
/// query is EXPLAINed on empty tables (no statistics, so the cost-based
/// planners see their default row counts) and compared line by line. A
/// composite or expression ON bails the Selinger and memo planners to the
/// shared textual lowering, so all three give the same plan; the one
/// difference is the comma join, whose WHERE keys the memo planner takes as
/// its own join edges (one hashed key, the other a Filter above, as before
/// DB-55). The last two pins are the controls: no equality stays a nested
/// loop, and one `Column = Column` keeps its original form.
#[test]
fn hash_join_keys_explain_pins() {
    let comma_textual: &[&str] = &[
        "Projection([0, 3])",
        "HashJoin(outer_keys=[c2, c1], inner_keys=[c2, c1])",
        "SeqScan(l)",
        "Filter",
        "SeqScan(r)",
    ];
    let comma_memo: &[&str] = &[
        "Projection([0, 3])",
        "Filter",
        "HashJoin(outer_key=2, inner_key=2)",
        "SeqScan(l)",
        "Filter",
        "SeqScan(r)",
    ];
    for planner in PLANNERS {
        let comma = if planner == "memo" {
            comma_memo
        } else {
            comma_textual
        };
        let cases: [(&str, &[&str]); 7] = [
            (
                "SELECT l.id, r.id FROM l JOIN r ON l.a = r.a AND l.b = r.b",
                &[
                    "Projection([0, 3])",
                    "HashJoin(outer_keys=[c1, c2], inner_keys=[c1, c2])",
                    "SeqScan(l)",
                    "SeqScan(r)",
                ],
            ),
            (
                "SELECT l.id, r.id FROM l JOIN r ON r.b = l.b AND l.a = r.a AND l.id < r.id",
                &[
                    "Projection([0, 3])",
                    "HashJoin(outer_keys=[c2, c1], inner_keys=[c2, c1])",
                    "SeqScan(l)",
                    "SeqScan(r)",
                ],
            ),
            (
                "SELECT l.id, r.id FROM l, r WHERE l.b = r.b AND l.a = r.a AND r.id <> 11",
                comma,
            ),
            (
                "SELECT l.id, r.id FROM l LEFT JOIN r ON l.a = r.a AND l.b = r.b AND r.id > 10",
                &[
                    "Projection([0, 3])",
                    "HashJoin(left_outer, outer_keys=[c1, c2], inner_keys=[c1, c2])",
                    "SeqScan(l)",
                    "SeqScan(r)",
                ],
            ),
            (
                "SELECT rt.id, m.tile FROM rt JOIN m \
                 ON m.x = CAST(rt.fx AS INT) AND m.y = CAST(rt.fy AS INT)",
                &[
                    "Projection([0, 5])",
                    "HashJoin(outer_keys=[CAST(c1 AS Int32), CAST(c2 AS Int32)], inner_keys=[c0, c1])",
                    "SeqScan(rt)",
                    "SeqScan(m)",
                ],
            ),
            (
                "SELECT l.id, r.id FROM l JOIN r ON l.a < r.a AND l.b <= r.b",
                &[
                    "Projection([0, 3])",
                    "NestedLoopJoin",
                    "SeqScan(l)",
                    "SeqScan(r)",
                ],
            ),
            (
                "SELECT l.id, r.id FROM l JOIN r ON l.a = r.a",
                &[
                    "Projection([0, 3])",
                    "HashJoin(outer_key=1, inner_key=1)",
                    "SeqScan(l)",
                    "SeqScan(r)",
                ],
            ),
        ];
        let mut db = pin_db(planner);
        for (sql, expected) in cases {
            let plan = rows(&mut db, &format!("EXPLAIN {sql}"));
            assert_eq!(plan, expected, "{planner}: {sql}");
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

/// Each join: the ON's conjuncts as `(as written, the same conjunct negated)`.
/// The reference ON is `NOT (neg1 OR neg2 ...)`, which is TRUE exactly when
/// every conjunct is TRUE (De Morgan holds in three-valued logic, and `x <> y`
/// is UNKNOWN exactly when `x = y` is), so it keeps the same pairs.
const JOINS: [(&str, &[(&str, &str)]); 7] = [
    (
        "JOIN",
        &[("s.a = t.a", "s.a <> t.a"), ("s.b = t.b", "s.b <> t.b")],
    ),
    // Mixed number types per key part: int = bigint, numeric(6,2) = int.
    (
        "JOIN",
        &[("t.b = s.a", "t.b <> s.a"), ("s.c = t.c", "s.c <> t.c")],
    ),
    // Expression keys, one with a CAST of a float8 as in the raytrace.
    (
        "JOIN",
        &[
            ("CAST(s.f AS INT) = t.a", "CAST(s.f AS INT) <> t.a"),
            ("s.b + 1 = t.b + 1", "s.b + 1 <> t.b + 1"),
        ],
    ),
    // A key beside a residual over both sides.
    (
        "JOIN",
        &[("s.a = t.a", "s.a <> t.a"), ("s.id < t.id", "s.id >= t.id")],
    ),
    // float8 = float8 (-0 against 0) and numeric = float8.
    (
        "JOIN",
        &[("s.f = t.f", "s.f <> t.f"), ("s.c = t.f", "s.c <> t.f")],
    ),
    // LEFT JOIN on composite keys, then with a residual on the right.
    (
        "LEFT JOIN",
        &[("s.a = t.a", "s.a <> t.a"), ("s.c = t.c", "s.c <> t.c")],
    ),
    (
        "LEFT JOIN",
        &[("s.b = t.b", "s.b <> t.b"), ("t.id > 3", "t.id <= 3")],
    ),
];

/// Fresh tables `s` and `t` for one seed: up to 12 rows each (0 rows too, so an
/// empty side is covered), key values drawn from a few small values so keys
/// collide (duplicates on both sides), and NULL in every key column.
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
/// join in `JOINS` as written plans a HashJoin, its rewritten twin plans a
/// NestedLoopJoin, and both return the same rows in the same order.
#[test]
fn hash_join_keys_equal_nested_loop_on_seeded_tables() {
    for planner in PLANNERS {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            for seed in 1..=25u64 {
                let mut db = crate::slt::slt_db_with(planner, model);
                let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                seeded_tables(&mut db, &mut rng);
                for (kind, conjuncts) in JOINS {
                    let on: Vec<&str> = conjuncts.iter().map(|c| c.0).collect();
                    let negated: Vec<&str> = conjuncts.iter().map(|c| c.1).collect();
                    let query = |on: &str| {
                        format!("SELECT s.id, t.id FROM s {kind} t ON {on} ORDER BY 1, 2")
                    };
                    let hashed = query(&on.join(" AND "));
                    let looped = query(&format!("NOT ({})", negated.join(" OR ")));
                    let config = format!("{planner}/{model} seed {seed}");
                    let hashed_plan = rows(&mut db, &format!("EXPLAIN {hashed}")).join("\n");
                    let looped_plan = rows(&mut db, &format!("EXPLAIN {looped}")).join("\n");
                    assert!(
                        hashed_plan.contains("HashJoin"),
                        "{config}: {hashed}\n{hashed_plan}"
                    );
                    assert!(
                        looped_plan.contains("NestedLoopJoin") && !looped_plan.contains("HashJoin"),
                        "{config}: {looped}\n{looped_plan}"
                    );
                    assert_eq!(
                        rows(&mut db, &hashed),
                        rows(&mut db, &looped),
                        "{config}: {hashed}"
                    );
                }
            }
        }
    }
}
