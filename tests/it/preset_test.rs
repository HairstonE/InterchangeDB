//! Tests for `interchangedb::preset`: a preset names an engine, eviction
//! policy, planner, and execution model, and `open` must really apply them.
//!
//! Each test loops over `Preset::all()` so a new preset gets coverage with one
//! registry line; every failure message names the preset.

use interchangedb::buffer::replacer::{
    ArcReplacer, ClockReplacer, EvictionPolicy, FifoReplacer, LruKReplacer, LruReplacer,
    TwoQReplacer,
};
use interchangedb::execution::ExecModel;
use interchangedb::preset::{open_scratch, EngineKind, EvictionKind, PlannerKind, Preset};
use interchangedb::session::QueryResult;
use interchangedb::wal::SyncMode;

use crate::slt::{run_slt_file, slt_over};

fn rows(preset: &str, result: QueryResult) -> Vec<Vec<String>> {
    match result {
        QueryResult::Rows { rows, .. } => rows
            .iter()
            .map(|row| row.iter().map(|v| format!("{v:?}")).collect())
            .collect(),
        other => panic!("{preset}: expected rows, got {other:?}"),
    }
}

fn planner_name(kind: PlannerKind) -> &'static str {
    match kind {
        PlannerKind::RuleBased => "rule-based",
        PlannerKind::Selinger => "selinger",
    }
}

fn engine_name(kind: EngineKind) -> &'static str {
    match kind {
        EngineKind::BTree => "btree",
        EngineKind::Lsm => "lsm",
    }
}

/// The name the pool's policy reports for each kind, read from a fresh policy.
fn eviction_name(kind: EvictionKind) -> &'static str {
    let policy: Box<dyn EvictionPolicy> = match kind {
        EvictionKind::Fifo => Box::new(FifoReplacer::new()),
        EvictionKind::Clock => Box::new(ClockReplacer::new()),
        EvictionKind::Lru => Box::new(LruReplacer::new(64)),
        EvictionKind::LruK => Box::new(LruKReplacer::new(2)),
        EvictionKind::TwoQ => Box::new(TwoQReplacer::new(64)),
        EvictionKind::Arc => Box::new(ArcReplacer::new(64)),
    };
    policy.name()
}

/// Conformance (path 1). Goal: every preset opens and answers SQL, and what
/// the OPEN database reports matches the preset (not merely the input).
/// Method: open, run SQL, then read the preset name, engine, planner,
/// execution model, and eviction policy back from the opened objects.
#[test]
fn every_preset_opens_and_reports_its_choices() {
    for preset in Preset::all() {
        let name = preset.name;
        let db = open_scratch(preset, SyncMode::NoSync).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut session = db.session();
        session
            .execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .unwrap_or_else(|e| panic!("{name}: create: {e}"));
        session
            .execute("INSERT INTO t VALUES (1, 10), (2, 20)")
            .unwrap_or_else(|e| panic!("{name}: insert: {e}"));
        let got = rows(
            name,
            session
                .execute("SELECT id, v FROM t ORDER BY id")
                .unwrap_or_else(|e| panic!("{name}: select: {e}")),
        );
        assert_eq!(
            got,
            vec![
                vec!["Int32(1)".to_string(), "Int32(10)".to_string()],
                vec!["Int32(2)".to_string(), "Int32(20)".to_string()],
            ],
            "{name}: rows"
        );

        assert_eq!(db.preset().name, name, "{name}: preset name");
        assert_eq!(
            db.engine_name(),
            engine_name(preset.engine),
            "{name}: engine"
        );
        assert_eq!(
            session.planner_name(),
            planner_name(preset.planner),
            "{name}: planner"
        );
        assert_eq!(
            session.execution_model_name(),
            preset.execution_model.name(),
            "{name}: execution model"
        );
        match preset.engine {
            EngineKind::BTree => assert_eq!(
                db.eviction_policy_name(),
                Some(eviction_name(preset.eviction)),
                "{name}: eviction policy"
            ),
            EngineKind::Lsm => {
                assert_eq!(db.eviction_policy_name(), None, "{name}: lsm has no pool")
            }
        }

        assert!(
            db.list_tables().contains(&"t".to_string()),
            "{name}: list_tables"
        );
        assert_eq!(
            db.describe_table("t")
                .unwrap_or_else(|e| panic!("{name}: describe: {e}"))
                .columns
                .len(),
            2,
            "{name}: describe"
        );
        assert!(
            db.describe_table("nope").is_err(),
            "{name}: describe missing"
        );
        assert!(!session.in_transaction(), "{name}: no open transaction");

        // A second session shares the same database.
        let mut other = db.session();
        let seen = rows(
            name,
            other
                .execute("SELECT id FROM t ORDER BY id")
                .unwrap_or_else(|e| panic!("{name}: second session: {e}")),
        );
        assert_eq!(seen.len(), 2, "{name}: second session sees the rows");
    }
}

/// Goal: the preset's eviction policy is the one running in the pool, not the
/// pool default. Method: compare the pool's policy name across presets that
/// name different policies.
#[test]
fn eviction_policy_is_applied_to_the_pool() {
    let policy = |preset: &str| {
        let preset = Preset::by_name(preset).unwrap();
        open_scratch(preset, SyncMode::NoSync)
            .unwrap()
            .eviction_policy_name()
    };
    assert_ne!(policy("default"), policy("postgres-like"));
}

/// A small deterministic generator (SplitMix64) so the workload needs no crate.
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// 200 statements from a seed over two tables: inserts (some duplicate keys,
/// which must fail the same way everywhere), updates, deletes, and ordered
/// reads, then a two-table join and aggregates, so planners and execution
/// models have real choices to make.
fn workload(seed: u64) -> Vec<String> {
    let mut state = seed;
    let mut statements = vec![
        "CREATE TABLE w (id INT PRIMARY KEY, v INT)".to_string(),
        "CREATE TABLE j (jid INT PRIMARY KEY, w_id INT, x INT)".to_string(),
    ];
    while statements.len() < 200 {
        let id = next(&mut state) % 40;
        let v = next(&mut state) % 1000;
        let jid = statements.len();
        statements.push(match next(&mut state) % 6 {
            0 | 1 => format!("INSERT INTO w VALUES ({id}, {v})"),
            2 => format!("UPDATE w SET v = {v} WHERE id = {id}"),
            3 => format!("DELETE FROM w WHERE id = {id}"),
            4 => format!("INSERT INTO j VALUES ({jid}, {id}, {v})"),
            _ => format!("SELECT id, v FROM w WHERE id >= {id} ORDER BY id"),
        });
    }
    statements.push("SELECT id, v FROM w ORDER BY id".to_string());
    statements.push("SELECT id, v, x FROM w JOIN j ON id = w_id ORDER BY id, x".to_string());
    statements.push("SELECT COUNT(*), SUM(v) FROM w".to_string());
    statements.push("SELECT w_id, COUNT(*) FROM j GROUP BY w_id ORDER BY w_id".to_string());
    statements
}

/// Equivalence (path 2). Goal: swapping a preset changes performance, never
/// answers. Method: run one seeded workload under every preset and compare
/// each statement's outcome with the first preset's. An outcome is the full
/// `QueryResult` Debug text (schema, every row, every value) or the error text.
/// The last three statements (join, aggregate, group by) must succeed, so the
/// comparison is not vacuous.
#[test]
fn every_preset_gives_identical_results() {
    let statements = workload(0x5EED);
    let mut expected: Option<Vec<String>> = None;
    for preset in Preset::all() {
        let db = open_scratch(preset, SyncMode::NoSync).unwrap();
        let mut session = db.session();
        let outcomes: Vec<String> = statements
            .iter()
            .map(|sql| match session.execute(sql) {
                Ok(result) => format!("{result:?}"),
                Err(e) if sql.starts_with("SELECT") => {
                    panic!("{}: read failed: {sql}: {e}", preset.name)
                }
                // Writes may fail (duplicate key); the error text must match.
                Err(e) => format!("ERR {e}"),
            })
            .collect();
        for outcome in &outcomes[outcomes.len() - 3..] {
            assert!(
                outcome.starts_with("Rows"),
                "{}: join/aggregate failed: {outcome}",
                preset.name
            );
        }
        match &expected {
            None => expected = Some(outcomes),
            Some(first) => {
                for (i, (a, b)) in first.iter().zip(&outcomes).enumerate() {
                    assert_eq!(a, b, "{}: statement {i} ({})", preset.name, statements[i]);
                }
            }
        }
    }
}

/// Goal: a session keeps the scratch directory alive after its `OpenDb` is
/// dropped. Method: on `lsm-rows`, take a session from an `OpenDb` that is
/// dropped at once, then insert about 4.5 MB (1500 rows of 3000 bytes, under the LSM 4 KB block limit) so the
/// default 4 MiB memtable must flush an SSTable into the scratch directory;
/// the inserts must succeed and the rows must read back. No smaller-memtable
/// constructor is reachable through a preset, so the test fills the default.
#[test]
fn session_outlives_its_open_db() {
    let preset = Preset::by_name("lsm-rows").unwrap();
    let mut session = open_scratch(preset, SyncMode::NoSync).unwrap().session();
    session
        .execute("CREATE TABLE big (id INT PRIMARY KEY, pad VARCHAR(3000))")
        .unwrap();
    let pad = "x".repeat(3000);
    for batch in 0..15 {
        let values: Vec<String> = (0..100)
            .map(|i| format!("({}, '{pad}')", batch * 100 + i))
            .collect();
        session
            .execute(&format!("INSERT INTO big VALUES {}", values.join(", ")))
            .unwrap_or_else(|e| panic!("lsm-rows: insert batch {batch}: {e}"));
    }
    let got = rows(
        "lsm-rows",
        session
            .execute("SELECT COUNT(*) FROM big")
            .expect("lsm-rows: count"),
    );
    assert!(
        got.len() == 1 && got[0][0].contains("1500"),
        "lsm-rows: count {got:?}"
    );
}

/// Goal: lookup by name works and names are unique.
#[test]
fn names_resolve_and_are_unique() {
    assert!(Preset::by_name("nope").is_none());
    for preset in Preset::all() {
        assert_eq!(Preset::by_name(preset.name).unwrap().name, preset.name);
    }
    let mut names: Vec<_> = Preset::all().iter().map(|p| p.name).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), Preset::all().len(), "duplicate preset name");
}

/// Goal: `open_scratch` really applies the preset's execution model and
/// planner (all built-in presets use Volcano, so they cannot tell). Method:
/// open a one-off preset that differs from `default` in those two fields and
/// read them back from the session's own getters (`execution_model_name`,
/// `planner_name`).
#[test]
fn opener_applies_execution_model_and_planner() {
    let base = Preset::by_name("default").unwrap();
    let preset: &'static Preset = Box::leak(Box::new(Preset {
        name: "push-selinger-test",
        engine: base.engine,
        eviction: base.eviction,
        planner: PlannerKind::Selinger,
        execution_model: ExecModel::Push,
        reference: base.reference,
    }));
    let session = open_scratch(preset, SyncMode::NoSync).unwrap().session();
    assert_eq!(session.execution_model_name(), ExecModel::Push.name());
    assert_ne!(session.execution_model_name(), base.execution_model.name());
    assert_eq!(session.planner_name(), planner_name(PlannerKind::Selinger));
}

/// Goal: each scratch database has its own private directory. Method: open
/// two of the same preset, compare directories, drop one, and check the other
/// still works; on unix check the mode is 0o700.
#[test]
fn scratch_directories_are_unique_and_private() {
    let preset = Preset::by_name("lsm-rows").unwrap();
    let first = open_scratch(preset, SyncMode::NoSync).unwrap();
    let second = open_scratch(preset, SyncMode::NoSync).unwrap();
    assert_ne!(first.scratch_dir(), second.scratch_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(first.scratch_dir())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    let first_dir = first.scratch_dir().to_path_buf();
    let mut session = second.session();
    drop(first);
    assert!(!first_dir.exists(), "closed scratch directory is removed");
    session
        .execute("CREATE TABLE t (id INT PRIMARY KEY)")
        .unwrap();
    session.execute("INSERT INTO t VALUES (1)").unwrap();
}

/// The shared SQL conformance script (path 1): the whole `tests/slt/` corpus
/// runs through a database opened by `open_scratch` for every preset, via the
/// same runner (`slt::run_slt_file`) the plain corpus tests use.
///
/// Rule for plan pins: `EXPLAIN` records pin operator trees recorded with the
/// default preset's planner (rule-based). For a preset whose planner differs
/// from `default`'s, each `EXPLAIN` record is rewritten in a copy of the file
/// to `statement ok` + its SQL: the statement still runs and must succeed, but
/// its pinned output is not compared. Nothing is deleted; the test asserts the
/// record count is unchanged and that the rewritten count equals an
/// independent count of `EXPLAIN` lines. (The runner has no hook to ignore a
/// result, so the text is rewritten.) Today only `postgres-like` (Selinger)
/// differs.
#[test]
fn slt_corpus_runs_on_every_preset() {
    let default_planner = Preset::by_name("default").unwrap().planner;
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt");
    let mut files: Vec<_> = std::fs::read_dir(&corpus)
        .expect("read tests/slt")
        .map(|entry| entry.expect("read tests/slt entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "slt"))
        .collect();
    files.sort();
    assert!(files.len() >= 20, "corpus not found at {corpus:?}");
    let scratch = tempfile::tempdir().expect("scratch dir for rewritten scripts");
    for preset in Preset::all() {
        for file in &files {
            let file_name = file.file_name().unwrap().to_string_lossy().to_string();
            let label = format!("{file_name} on {}", preset.name);
            let mut path = file.clone();
            if preset.planner != default_planner {
                let script = std::fs::read_to_string(file)
                    .unwrap_or_else(|e| panic!("{label}: read failed: {e}"));
                let (rewritten, rewritten_count) = explain_records_to_statements(&script);
                assert_eq!(
                    record_count(&script),
                    record_count(&rewritten),
                    "{label}: record count changed"
                );
                assert_eq!(
                    rewritten_count,
                    count_explain_query_records(&script),
                    "{label}: EXPLAIN record count"
                );
                path = scratch.path().join(format!("{}-{file_name}", preset.name));
                std::fs::write(&path, rewritten)
                    .unwrap_or_else(|e| panic!("{label}: write failed: {e}"));
            }
            let open_label = label.clone();
            run_slt_file(&path, move || {
                let db = open_scratch(preset, SyncMode::NoSync)
                    .unwrap_or_else(|e| panic!("{open_label}: open failed: {e}"));
                slt_over(db.session())
            })
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        }
    }
}

/// Number of blank-line-separated records (groups of non-blank lines).
fn record_count(script: &str) -> usize {
    let mut count = 0;
    let mut in_record = false;
    for line in script.lines() {
        let blank = line.trim().is_empty();
        if !blank && !in_record {
            count += 1;
        }
        in_record = !blank;
    }
    count
}

/// Turn each `query` record whose first SQL line starts with `EXPLAIN` into
/// `statement ok` + its SQL, dropping the `----` line and the pinned rows.
/// Record-based: the script is normalized to `\n` line endings and split at
/// blank lines; only the directive (first non-comment line) and the SQL lines
/// before `----` are inspected, never the expected rows. Returns the new
/// script and the number of records rewritten.
pub(crate) fn explain_records_to_statements(script: &str) -> (String, usize) {
    let script = script.replace("\r\n", "\n");
    let mut out = String::new();
    let mut rewritten = 0;
    let mut record: Vec<&str> = Vec::new();
    for line in script.lines().chain(std::iter::once("")) {
        if !line.trim().is_empty() {
            record.push(line);
            continue;
        }
        if !record.is_empty() {
            match explain_record_as_statement(&record) {
                Some(lines) => {
                    rewritten += 1;
                    lines.iter().for_each(|l| out.push_str(&format!("{l}\n")));
                }
                None => record.iter().for_each(|l| out.push_str(&format!("{l}\n"))),
            }
            record.clear();
        }
        out.push('\n');
    }
    // The sentinel blank line added one trailing newline too many.
    out.pop();
    (out, rewritten)
}

fn explain_record_as_statement<'a>(record: &[&'a str]) -> Option<Vec<&'a str>> {
    let directive = record
        .iter()
        .position(|l| !l.trim_start().starts_with('#'))?;
    let is_query = record[directive].split_whitespace().next() == Some("query");
    let first_sql = record.get(directive + 1)?;
    if !is_query || !first_sql.trim().to_ascii_uppercase().starts_with("EXPLAIN") {
        return None;
    }
    let mut lines: Vec<&str> = record[..directive].to_vec();
    lines.push("statement ok");
    lines.extend(
        record[directive + 1..]
            .iter()
            .take_while(|l| l.trim() != "----"),
    );
    Some(lines)
}

/// Second, separate pass over the original text: how many `query` records
/// have an `EXPLAIN` first SQL line. Written differently from the rewrite so
/// the two counts check each other.
fn count_explain_query_records(script: &str) -> usize {
    let script = script.replace("\r\n", "\n");
    script
        .split("\n\n")
        .filter(|block| {
            let mut body = block.lines().filter(|l| {
                let t = l.trim();
                !t.is_empty() && !t.starts_with('#')
            });
            let directive = body.next().unwrap_or("");
            let first_sql = body.next().unwrap_or("");
            directive.split_whitespace().next() == Some("query")
                && first_sql.trim().to_ascii_uppercase().starts_with("EXPLAIN")
        })
        .count()
}

/// Goal: the rewrite changes only EXPLAIN `query` records. Method: a small
/// CRLF script with an EXPLAIN query (rewritten), a query whose expected rows
/// are the lines `query` and `EXPLAIN` (must stay byte for byte), and a
/// `statement ok` EXPLAIN (kept as is).
#[test]
fn explain_rewrite_touches_only_explain_query_records() {
    let script = "# plan pin\r\nquery T\r\nEXPLAIN SELECT 1\r\n----\r\nProject\r\n\r\n\
        query T\r\nSELECT word FROM words\r\n----\r\nquery\r\nEXPLAIN\r\n\r\n\
        statement ok\r\nEXPLAIN SELECT 2\r\n";
    let expected = "# plan pin\nstatement ok\nEXPLAIN SELECT 1\n\n\
        query T\nSELECT word FROM words\n----\nquery\nEXPLAIN\n\n\
        statement ok\nEXPLAIN SELECT 2\n";
    let (rewritten, count) = explain_records_to_statements(script);
    assert_eq!(rewritten, expected);
    assert_eq!(count, 1);
    assert_eq!(count_explain_query_records(script), 1);
    assert_eq!(record_count(script), record_count(&rewritten));
}
