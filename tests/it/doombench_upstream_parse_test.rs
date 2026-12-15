//! DB-42: every upstream DOOMbench SQL file goes through `frontend::parse`.
//! The files under `tests/doombench_upstream/sql/` are unmodified copies of
//! CedarDB's MIT-licensed benchmark (see that directory's README). They are
//! data: this test only parses them, it never runs them from there.
//!
//! The golden list pins today's state per file: how many statements there
//! are and which ones the parser refuses, with the parser's error text. A
//! parser dialect change shrinks the list; update `GOLDEN` in the same
//! change. The `#[ignore]`d report below is the measuring tool for the next
//! step (binding): it prints the first bind error per statement, grouped.
//!
//! Path 3 (golden pins): parse drift cannot happen without a diff.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::Catalog;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::Session;
use interchangedb::sql::frontend;
use interchangedb::storage::MemoryDiskManager;
use interchangedb::wal::SyncMode;
use interchangedb::Database;

/// Schema first: the bind report runs the files in this order on one database.
const FILES: [&str; 8] = [
    "schema.sql",
    "sprites/player.sql",
    "sprites/slug.sql",
    "seeds/complex_map.sql",
    "seeds/static_players.sql",
    "seeds/replay_players.sql",
    "tick.sql",
    "renderer.sql",
];

/// Per file: statement count, and the statements the parser refuses as
/// (zero-based statement index, parser error text).
type GoldenRow = (&'static str, usize, &'static [(usize, &'static str)]);
const GOLDEN: [GoldenRow; 8] = [
    ("schema.sql", 15, &[]),
    ("sprites/player.sql", 6, &[]),
    ("sprites/slug.sql", 4, &[]),
    ("seeds/complex_map.sql", 2, &[]),
    ("seeds/static_players.sql", 2, &[]),
    ("seeds/replay_players.sql", 2, &[]),
    (
        "tick.sql",
        19,
        &[
            (2, "SQL parse error: sql parser error: Expected: end of statement, found: , at Line: 7, Column: 14"),
            (3, "SQL parse error: sql parser error: Expected: end of statement, found: , at Line: 6, Column: 14"),
            (5, "SQL parse error: sql parser error: Expected: end of statement, found: , at Line: 7, Column: 14"),
            (17, "SQL parse error: sql parser error: Expected: end of statement, found: , at Line: 16, Column: 7"),
        ],
    ),
    ("renderer.sql", 6, &[]),
];

fn read(file: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/doombench_upstream/sql")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Split on top-level `;`, skipping `;` inside '…' and "…" literals and
/// inside `--` and `/* */` comments. A parse error aborts a whole-file parse,
/// so each statement must be tried alone to see every failure.
fn split_statements(sql: &str) -> Vec<&str> {
    let bytes = sql.as_bytes();
    let mut parts = Vec::new();
    let (mut start, mut i) = (0, 0);
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'\'' | b'"') => {
                i += 1;
                // A doubled quote is an escape; the loop sees it as close+open.
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b';' => {
                parts.push(&sql[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&sql[start..]);
    assert!(
        !sql.is_empty() && parts.len() < 10_000,
        "splitter bound: one file, far fewer than 10k statements"
    );
    parts
}

/// The statements of one file as (source text, parse result). Chunks that hold
/// only comments parse to zero statements and are not statements.
fn parse_file(file: &str) -> Vec<(String, Result<(), String>)> {
    let sql = read(file);
    let mut out = Vec::new();
    for chunk in split_statements(&sql) {
        match frontend::parse(chunk) {
            Ok(statements) if statements.is_empty() => {}
            Ok(statements) => {
                assert_eq!(statements.len(), 1, "one chunk, one statement: {chunk}");
                out.push((chunk.to_string(), Ok(())));
            }
            Err(e) => out.push((chunk.to_string(), Err(e.to_string()))),
        }
    }
    out
}

#[test]
fn upstream_files_parse_as_pinned() {
    assert_eq!(GOLDEN.len(), FILES.len(), "every file has a golden row");
    for (file, count, failures) in GOLDEN {
        let parsed = parse_file(file);
        let actual: Vec<(usize, String)> = parsed
            .iter()
            .enumerate()
            .filter_map(|(i, (_, r))| r.as_ref().err().map(|e| (i, e.clone())))
            .collect();
        let expected: Vec<(usize, String)> =
            failures.iter().map(|(i, e)| (*i, e.to_string())).collect();
        assert_eq!(parsed.len(), count, "{file}: statement count");
        assert_eq!(actual, expected, "{file}: parse failures");
    }
}

/// Prints (does not pin) what happens when each parsed statement runs on a
/// fresh scratch database in file order: the first error per statement,
/// grouped by text. Run with
/// `cargo test --release --test it doombench_upstream_bind_report -- --ignored --nocapture`.
#[test]
#[ignore = "report, not a check"]
fn doombench_upstream_bind_report() {
    let dir = tempfile::tempdir().unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(512, MemoryDiskManager::new())).unwrap();
    let database =
        Arc::new(Database::open_with_sync_mode(dir.path(), engine, SyncMode::NoSync).unwrap());
    let catalog = Arc::new(
        Catalog::open_persistent(
            database.engine_arc().clone(),
            dir.path().join("indexes"),
            interchangedb::default_index_opener(),
        )
        .unwrap(),
    );
    let mut session = Session::new(database, catalog);

    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let (mut total, mut ok) = (0, 0);
    for file in FILES {
        let statements = parse_file(file);
        println!("{file}: {} statements", statements.len());
        for (i, (_, parsed)) in statements.iter().enumerate() {
            if let Err(e) = parsed {
                println!("  parse failure #{i}: {e}");
            }
        }
        for (i, (text, parsed)) in statements.into_iter().enumerate() {
            total += 1;
            let outcome = match parsed {
                Err(e) => Err(format!("PARSE: {e}")),
                Ok(()) => session
                    .execute(&text)
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            };
            match outcome {
                Ok(()) => ok += 1,
                // Cut long text (a refused statement is echoed whole).
                Err(e) => groups
                    .entry(e.chars().take(90).collect())
                    .or_default()
                    .push(format!("{file}#{i}")),
            }
        }
    }
    println!("statements: {total}, ran ok: {ok}, failed: {}", total - ok);
    let mut sorted: Vec<_> = groups.into_iter().collect();
    sorted.sort_by_key(|(_, at)| std::cmp::Reverse(at.len()));
    for (error, at) in sorted {
        println!("{:>3}x {error}\n       at {}", at.len(), at.join(", "));
    }
}
