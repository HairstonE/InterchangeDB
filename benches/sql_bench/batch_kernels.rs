//! DB-80: the batch expression kernels against the row evaluator on one
//! 1024-row batch, for an integer add, a comparison, and an AND.
//!
//! Rough numbers only: the kernels are not yet used by any operator.
//! Run: `cargo bench --bench sql_bench -- batch_kernels`

use criterion::{black_box, criterion_group, Criterion};
use interchangedb::execution::batch::{Batch, BATCH_ROW_COUNT_MAX};
use interchangedb::execution::kernel::ColumnExpression;
use interchangedb::sql::ir::expr::{BinaryOp, CompareOp, Expression, Predicate};
use interchangedb::types::Value;

fn bench_batch_kernels(c: &mut Criterion) {
    let rows: Vec<Vec<Value>> = (0..BATCH_ROW_COUNT_MAX as i32)
        .map(|i| vec![Value::Int32(i), Value::Int32(i % 7)])
        .collect();
    let batch = Batch::from_rows(&rows);
    let add = Expression::BinaryOp {
        op: BinaryOp::Add,
        left: Box::new(Expression::Column(0)),
        right: Box::new(Expression::Column(1)),
    };
    let less = |column: usize, bound: i32| Predicate::Compare {
        op: CompareOp::Lt,
        left: Expression::Column(column),
        right: Expression::Literal(Value::Int32(bound)),
    };
    let compare = Expression::Predicate(Box::new(less(0, 512)));
    let and = Expression::Predicate(Box::new(Predicate::And(
        Box::new(less(0, 512)),
        Box::new(less(1, 3)),
    )));
    let mut group = c.benchmark_group("batch_kernels");
    for (name, expression) in [("int_add", add), ("compare", compare), ("and", and)] {
        let kernel = ColumnExpression::new(expression.clone(), &[], &[]);
        group.bench_function(format!("{name}/kernel"), |b| {
            b.iter(|| black_box(kernel.evaluate(&batch)))
        });
        let row = expression.compile();
        group.bench_function(format!("{name}/row"), |b| {
            b.iter(|| black_box(rows.iter().map(&row).collect::<Vec<Value>>()))
        });
    }
    group.finish();
}

criterion_group!(benches, bench_batch_kernels);
