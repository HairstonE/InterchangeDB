//! Item A: subqueries in any expression position (`tests/slt/subquery_expr.slt`).
//!
//! - Path 2 (equivalence): the whole `subquery_expr.slt` under every planner
//!   and both execution models. A correlated subquery's outer columns index
//!   the row its operator reads (a `Compute`, a `Filter`, an `Update`'s
//!   input), which a reordering planner permutes, and each execution model
//!   builds those operators itself; every expected value in the file is
//!   Postgres 18's, so each configuration is checked against it.

#[test]
fn subquery_expr_slt_runs_under_every_configuration() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/subquery_expr.slt");
    for planner in ["rule-based", "selinger", "memo"] {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("subquery_expr.slt under {planner}/{model}: {e}"));
        }
    }
}
