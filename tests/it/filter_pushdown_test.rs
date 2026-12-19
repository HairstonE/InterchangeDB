//! DB-68: a filter on a derived table is pushed into its plan
//! (`tests/slt/filter_pushdown.slt`).
//!
//! - Path 3 (golden) and path 2 (equivalence): the whole slt file under every
//!   planner and both execution models; every expected row in it is Postgres
//!   18's, and its EXPLAIN pins show where each filter ends up.
//! - Path 2 (equivalence): seeded random tables, each query over views (joins,
//!   aggregates, a recursive CTE, UNION ALL, a window, LIMIT, a table
//!   function) run with the push on and with it off (the session's test
//!   switch); the answers must be equal, row for row and in order.
//! - Path 2 (the frame claim): a statement shaped like the DOOMbench frame (a
//!   per-player recursive walk under grouped and joined views, filtered on one
//!   player at the top) runs the walk once either way, and with the push on
//!   the walk emits only that player's rows. With one more use of the walk
//!   that takes no filter, the walk still runs once (over every player).

use interchangedb::execution::{recursive_union_executions, recursive_union_rows};
use interchangedb::session::QueryResult;
use interchangedb::types::Value;

use crate::slt::{run_slt_file, slt_db_with};

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];
const MODELS: [&str; 3] = interchangedb::doombench::EXEC_MODEL_NAMES;

type Session = interchangedb::session::Session<interchangedb::engines::btree::BTreeEngine>;

#[test]
fn filter_pushdown_slt_runs_under_every_configuration() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/filter_pushdown.slt");
    for planner in PLANNERS {
        for model in MODELS {
            run_slt_file(&path, move || slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("filter_pushdown.slt under {planner}/{model}: {e}"));
        }
    }
}

fn rows(session: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match session.execute(sql) {
        Ok(QueryResult::Rows { rows, .. }) => rows,
        Ok(_) => Vec::new(),
        Err(e) => panic!("{sql}: {e}"),
    }
}

/// The recursive unions `sql` ran, the rows they emitted, and its rows.
fn counted(session: &mut Session, sql: &str) -> (u64, u64, Vec<Vec<Value>>) {
    let (executions, emitted) = (recursive_union_executions(), recursive_union_rows());
    let result = rows(session, sql);
    (
        recursive_union_executions() - executions,
        recursive_union_rows() - emitted,
        result,
    )
}

// HOW: four players, each with a position; a view casts one ray per player
// and column, a recursive view walks each ray (the step passes the player
// through, joins the players table on it, and stops at a wall with NOT
// EXISTS, as the upstream ray walk does), a grouped view keeps the nearest
// hit per player and column, and the screen view joins that grouped view to
// itself and LEFT JOINs it again, so the walk has three uses. The frame
// filters one player at the top. With the push off the walk runs once over
// every player (DB-62 shares the uses); with it on it runs once over player
// 1's rays only, so it emits exactly the rows `walk` has for player 1.
#[test]
fn the_frame_shape_walks_one_player_once() {
    for planner in PLANNERS {
        for model in MODELS {
            let mut db = slt_db_with(planner, model);
            let session = &mut db.session;
            for sql in [
                "CREATE TABLE players (id INT PRIMARY KEY, x INT)",
                "INSERT INTO players VALUES (1, 0), (2, 3), (3, 5), (4, 1)",
                "CREATE TABLE walls (x INT PRIMARY KEY)",
                "INSERT INTO walls VALUES (4), (9), (12)",
                "CREATE VIEW rays AS SELECT p.id AS player_id, c.col, p.x AS x0 \
                 FROM players p CROSS JOIN generate_series(0, 2) AS c(col)",
                "CREATE VIEW walk AS WITH RECURSIVE w(player_id, col, x, step) AS ( \
                 SELECT r.player_id, r.col, r.x0, 0 FROM rays r \
                 UNION ALL \
                 SELECT w.player_id AS player_id, w.col AS col, w.x + w.col + 1, w.step + 1 \
                 FROM w JOIN players p ON p.id = w.player_id \
                 WHERE w.step < 6 AND NOT EXISTS (SELECT 1 FROM walls m WHERE m.x = w.x)) \
                 SELECT player_id, col, x, step FROM w",
                "CREATE VIEW hits AS SELECT player_id, col, MAX(step) AS dist \
                 FROM walk GROUP BY player_id, col",
                "CREATE VIEW screen AS SELECT a.player_id, a.col, a.dist + b.dist AS d, c.dist AS e \
                 FROM hits a JOIN hits b ON a.player_id = b.player_id AND a.col = b.col \
                 LEFT JOIN hits c ON c.player_id = a.player_id AND c.col = a.col",
            ] {
                rows(session, sql);
            }
            let config = format!("{planner}/{model}");
            let frame = "SELECT col, d, e FROM screen WHERE player_id = 1 ORDER BY col";
            session.set_filter_pushdown(false);
            let player_rows = rows(session, "SELECT * FROM walk WHERE player_id = 1").len() as u64;
            let all_rows = rows(session, "SELECT * FROM walk").len() as u64;
            let (off_runs, off_rows, off_result) = counted(session, frame);
            session.set_filter_pushdown(true);
            let (on_runs, on_rows, on_result) = counted(session, frame);
            assert_eq!(on_result, off_result, "{config}");
            assert_eq!(on_result.len(), 3, "{config}");
            assert_eq!((off_runs, on_runs), (1, 1), "{config}");
            assert_eq!(off_rows, all_rows, "{config}");
            assert_eq!(on_rows, player_rows, "{config}");
            assert!(on_rows < off_rows, "{config}: {on_rows} vs {off_rows}");

            // One more use of the walk that takes no filter (a global
            // aggregate, as DOOMbench's `mm_dims` over the minimap): the
            // uses no longer agree, so none takes the filter and the walk
            // still runs once, over every player.
            let frame = "SELECT a.col, a.d, m.top FROM screen a \
                         CROSS JOIN (SELECT MAX(dist) AS top FROM hits) m \
                         WHERE a.player_id = 1 ORDER BY a.col";
            session.set_filter_pushdown(false);
            let (off_runs, _, off_result) = counted(session, frame);
            session.set_filter_pushdown(true);
            let (on_runs, on_rows, on_result) = counted(session, frame);
            assert_eq!(on_result, off_result, "{config}");
            assert_eq!((off_runs, on_runs), (1, 1), "{config}");
            assert_eq!(on_rows, all_rows, "{config}");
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
}

/// Queries with a filter on a derived table, one or more per rule: pushed
/// (group key, pass-through recursion, UNION ALL, partitioned window, join
/// keys, LEFT JOIN preserved side, table function) and not pushed (LIMIT,
/// aggregate output, row number, padded side, a conjunct with a subquery).
const QUERIES: [&str; 18] = [
    "SELECT g, s, n FROM sa WHERE g = 1 ORDER BY 1",
    "SELECT g, s FROM sa WHERE s > 2 ORDER BY 1",
    "SELECT id, g, n FROM sr WHERE g = 2 ORDER BY 1, 2, 3",
    "SELECT id, n FROM sr WHERE id = 3 AND n > 1 ORDER BY 1, 2",
    "SELECT g, x FROM sun WHERE g = 1 ORDER BY 1, 2",
    "SELECT id, rn FROM sw WHERE g = 2 ORDER BY 1, 2",
    "SELECT id, g FROM sw WHERE rn = 1 ORDER BY 1, 2",
    "SELECT id, w FROM sl WHERE g = 1 ORDER BY 1, 2",
    "SELECT id, w FROM sl WHERE w IS NULL ORDER BY 1, 2",
    "SELECT g, s, n FROM sj WHERE g = 0 ORDER BY 1",
    "SELECT a.g, b.w FROM sa a LEFT JOIN su b ON a.g = b.g WHERE a.g = 2 ORDER BY 1, 2",
    "SELECT a.g, b.n FROM sa a LEFT JOIN sa b ON a.g = b.g AND b.s > 1 WHERE a.g = 2 ORDER BY 1, 2",
    "SELECT a.g, c.id, c.n FROM sa a JOIN sr c ON a.g = c.g WHERE a.g = 1 ORDER BY 1, 2, 3",
    "SELECT id FROM slim WHERE g = 1 ORDER BY 1",
    "SELECT g, n FROM (SELECT g, COUNT(*) AS n FROM st GROUP BY g) d WHERE g IS NULL",
    "SELECT a.g, a.s FROM sa a WHERE NOT EXISTS (SELECT 1 FROM su WHERE su.g = a.g) AND a.g >= 1 \
     ORDER BY 1",
    "SELECT d.id, d.k FROM (SELECT st.id, gs.k FROM st JOIN LATERAL generate_series(1, st.g) AS gs(k) \
     ON TRUE) d WHERE d.id = 2 ORDER BY 1, 2",
    "SELECT g, s FROM sa WHERE s >= (SELECT MAX(w) FROM su) AND g < 3 ORDER BY 1",
];

/// Fresh tables for one seed: `st` and `su` with up to 15 rows each (0 too)
/// whose group and value columns draw from a few small values and NULL, and
/// views over them.
fn seeded_tables(session: &mut Session, rng: &mut Rng) {
    for sql in [
        "CREATE TABLE st (id INT PRIMARY KEY, g INT, v INT)",
        "CREATE TABLE su (id INT PRIMARY KEY, g INT, w INT)",
        "CREATE VIEW sa AS SELECT g, SUM(v) AS s, COUNT(*) AS n FROM st GROUP BY g",
        "CREATE VIEW sr AS WITH RECURSIVE r(id, g, n) AS (SELECT id, g, v FROM st WHERE v IS NOT NULL \
         UNION ALL SELECT r.id, r.g, r.n + 1 FROM r JOIN su ON su.id = r.id WHERE r.n < 4) \
         SELECT id, g, n FROM r",
        "CREATE VIEW sun AS SELECT g, v AS x FROM st UNION ALL SELECT g, w FROM su",
        "CREATE VIEW sw AS SELECT id, g, row_number() OVER (PARTITION BY g ORDER BY id) AS rn FROM st",
        "CREATE VIEW sl AS SELECT a.id, a.g, b.w FROM st a LEFT JOIN su b ON a.g = b.g",
        "CREATE VIEW sj AS SELECT x.g, x.s, y.n FROM sa x JOIN sa y ON x.g = y.g",
        "CREATE VIEW slim AS SELECT id, g FROM st ORDER BY id LIMIT 3",
    ] {
        rows(session, sql);
    }
    let small = ["0", "1", "2", "3", "NULL"];
    for table in ["st", "su"] {
        let row_count = rng.next() % 16;
        for id in 0..row_count {
            let g = small[(rng.next() % 5) as usize];
            let v = small[(rng.next() % 5) as usize];
            rows(
                session,
                &format!("INSERT INTO {table} VALUES ({id}, {g}, {v})"),
            );
        }
    }
}

/// Path 2: for 20 seeds under every planner and both execution models, each
/// query in `QUERIES` gives the same rows, in the same order, with the push
/// on and with it off.
#[test]
fn pushdown_on_equals_pushdown_off_on_seeded_tables() {
    for planner in PLANNERS {
        for model in MODELS {
            for seed in 1..=20u64 {
                let mut db = slt_db_with(planner, model);
                let session = &mut db.session;
                let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                seeded_tables(session, &mut rng);
                for sql in QUERIES {
                    session.set_filter_pushdown(true);
                    let pushed = rows(session, sql);
                    session.set_filter_pushdown(false);
                    let kept = rows(session, sql);
                    assert_eq!(pushed, kept, "{planner}/{model} seed {seed}: {sql}");
                }
            }
        }
    }
}
