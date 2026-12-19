//! DB-01b D5: a differential test of the number type rule. Path 2
//! (equivalence) against an oracle, with generated workloads (path 4).
//!
//! HOW: a proptest generates small statements over one fixed table
//! `d (id INT, a INT, b BIGINT, c DECIMAL(10,2), f DOUBLE PRECISION)`:
//! operands drawn from the columns, int4, int8, decimal and float8 literals
//! (DB-01a: `CAST('…' AS DOUBLE PRECISION)`), quoted numbers and NULL; the
//! operators `+ - * /`, unary minus, comparisons, IN lists, BETWEEN and CASE;
//! inside a SELECT list, a WHERE, an uncorrelated EXISTS, a correlated EXISTS
//! over outer columns, an UPDATE SET and a DELETE WHERE. An oracle written
//! here computes what Postgres 18 returns, with exact i128 arithmetic: the
//! same rows (number family and exact value per cell), or the same error class
//! (overflow, division by zero, invalid). Every case runs on both execution
//! models. DML runs inside BEGIN / ROLLBACK, and a failed DML must leave the
//! table as it was (DB-01b D3).
//!
//! WHY: the review rounds found typing bugs one query at a time. A machine
//! reading the cross product of operand kinds, operators and positions finds
//! the next one.
//!
//! The oracle's limits (cases outside them are skipped, never guessed):
//! - Decimal division scale and results past 18 digits are DB-01c, not this
//!   rule: a numeric division with a nonzero divisor, and any numeric value
//!   with more than 18 digits or 18 fraction digits, skips the case.
//! - Postgres folds a column-free subexpression at plan time and raises its
//!   error even where no row reaches it; this engine evaluates it lazily. A
//!   case whose column-free subexpression faults is skipped (a laziness
//!   difference, listed in the DB-01b report).
//! - Numeric results are compared by family and exact value, not by scale
//!   (Postgres keeps per-value scale in a CASE; the scale rules are DB-01c).
//! - Text compares bytewise (the local Postgres database is `C.UTF-8`).
//! - A quoted numeric with more than 38 digits is refused by this engine
//!   with an error that says so (DB-01b design D1), where Postgres compares
//!   it exactly; the oracle expects that refusal (class `Invalid`). One with
//!   19 to 38 digits the engine holds (DB-46) but the oracle does not model,
//!   so the case is skipped.
//! - A CASE with no typed branch, or a bare quoted literal or NULL in the
//!   select list, is text in Postgres;
//!   this engine cannot infer its type. That old gap is not number typing,
//!   so the case is skipped.
//! - `%` is not generated: the engine has no modulo operator (`mod()` only).
//! - Column g is a bare `NUMERIC` (DB-04, Postgres' unconstrained numeric):
//!   each value keeps its scale, so its cells compare mantissa AND scale
//!   (`Cell::NumExact`), where a constrained numeric's compare by value. It
//!   sits between numeric(p, s) and float8 in the promotion order. Division
//!   is skipped as for every numeric (Postgres gives at least 16 fraction
//!   digits), and so is a value past the engine's 18 digits.
//! - float8 (DB-01a) follows Postgres' `float.c`: IEEE results; division by
//!   zero, overflow to infinity from finite operands, and underflow to zero
//!   from nonzero operands are errors; an integer or numeric beside a float
//!   converts to float8 (the nearest double). A float NaN assigned to the
//!   numeric column is skipped (a Postgres numeric holds NaN, this engine's
//!   does not). A float constant SET into a column it does not fit is
//!   skipped: Postgres folds it at plan time, this engine casts it lazily.
//!
//! The case count and the RNG are fixed, so a run is reproducible; a failure
//! is shrunk by proptest to a minimal statement.

use interchangedb::catalog::Schema;
use interchangedb::common::Error;
use interchangedb::doombench::exec_model_by_name;
use interchangedb::preset::{open_scratch, AnySession, OpenDb, Preset};
use interchangedb::session::QueryResult;
use interchangedb::types::{ColumnType, Float8, Value};
use interchangedb::wal::SyncMode;
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestRng, TestRunner};

/// Statements per run. Each runs on both models; the run takes seconds.
const CASES: u32 = 1200;

/// The fixed rows: (id, a, b, c in hundredths). Row 2 holds the int4 maximum,
/// row 6 the int4 minimum and the largest DECIMAL(10,2); row 4 holds zeros.
/// One fixed row: id, a, b, c in hundredths, and f.
type Fixed = (i32, Option<i32>, Option<i64>, Option<i64>, Option<f64>);

/// Column f: row 2 is near the float maximum (so `*` overflows), row 4
/// is -0, row 6 is NaN.
/// Column g, bare NUMERIC, as (mantissa, scale): 1.5, 1.50, -3, 0.000, NULL,
/// 12345.6789: equal values at different scales, and scales 0 to 4.
const G_ROWS: [Option<(i64, u32)>; 6] = [
    Some((15, 1)),
    Some((150, 2)),
    Some((-3, 0)),
    Some((0, 3)),
    None,
    Some((123_456_789, 4)),
];

const ROWS: [Fixed; 6] = [
    (1, Some(7), Some(7), Some(750), Some(1.5)),
    (
        2,
        Some(2_147_483_647),
        Some(2_147_483_648),
        Some(-125),
        Some(1e300),
    ),
    (3, Some(-5), Some(-5), Some(0), Some(-2.5)),
    (4, Some(0), Some(0), Some(200), Some(-0.0)),
    (5, None, None, None, None),
    (
        6,
        Some(-2_147_483_648),
        Some(999_999_999_999),
        Some(9_999_999_999),
        Some(f64::NAN),
    ),
];

// ---------------------------------------------------------------------------
// The generated statement
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Col {
    Id,
    A,
    B,
    C,
    F,
    G,
}

#[derive(Clone, Debug)]
enum Atom {
    Col(Col),
    Int4(i32),
    Int8(i64),
    Dec(&'static str),
    /// A float8 constant, written `CAST('text' AS DOUBLE PRECISION)`.
    Float(&'static str),
    Quoted(&'static str),
    Null,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Debug)]
enum E {
    Atom(Atom),
    Bin(Op, Box<E>, Box<E>),
    Neg(Box<E>),
    Case(Box<Cmp>, Box<E>, Box<E>),
}

#[derive(Clone, Debug)]
struct Cmp {
    op: CmpOp,
    l: E,
    r: E,
}

#[derive(Clone, Debug)]
enum P {
    Cmp(Cmp),
    /// Items are atoms: Postgres evaluates every array element, this engine's
    /// OR chain stops at the first match, so an item must not fault.
    In(E, Vec<Atom>, bool),
    /// Bounds are atoms for the same reason (AND stops at the first false).
    Between(E, Atom, Atom, bool),
}

#[derive(Clone, Debug)]
enum Stmt {
    Select(E),
    Where(P),
    Exists(E, P, bool),
    Correlated(P),
    Update(Col, E, P),
    Delete(P),
}

fn atom() -> impl Strategy<Value = Atom> {
    prop_oneof![
        3 => prop::sample::select(vec![Col::A, Col::B, Col::C, Col::Id, Col::F, Col::G])
            .prop_map(Atom::Col),
        2 => prop::sample::select(vec![
            "1.5", "-0", "0", "0.1", "-2.5", "1e300", "1e-300", "NaN", "Infinity",
        ])
        .prop_map(Atom::Float),
        2 => prop::sample::select(vec![0, 1, -1, 2, 7, -5, 2_147_483_647, -2_147_483_648])
            .prop_map(Atom::Int4),
        1 => prop::sample::select(vec![2_147_483_648_i64, -2_147_483_649, 4_294_967_296, 9_223_372_036_854_775_807])
            .prop_map(Atom::Int8),
        2 => prop::sample::select(vec!["7.50", "1.255", "-0.5", "0.00", "2.0", "99999999.99", "-1.25"])
            .prop_map(Atom::Dec),
        2 => prop::sample::select(vec![
            "7", "-3", "0", "2147483648", "1.5", "7.50", "-1.25", "x", " 5 ",
            "0.33333333333333333333",
        ])
        .prop_map(Atom::Quoted),
        1 => Just(Atom::Null),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop::sample::select(vec![Op::Add, Op::Sub, Op::Mul, Op::Div])
}

fn cmp_op() -> impl Strategy<Value = CmpOp> {
    prop::sample::select(vec![
        CmpOp::Eq,
        CmpOp::Ne,
        CmpOp::Lt,
        CmpOp::Le,
        CmpOp::Gt,
        CmpOp::Ge,
    ])
}

fn expr() -> BoxedStrategy<E> {
    atom()
        .prop_map(E::Atom)
        .prop_recursive(2, 10, 3, |inner| {
            prop_oneof![
                3 => (op(), inner.clone(), inner.clone())
                    .prop_map(|(o, l, r)| E::Bin(o, Box::new(l), Box::new(r))),
                1 => inner.clone().prop_map(|e| E::Neg(Box::new(e))),
                1 => (cmp_op(), inner.clone(), inner.clone(), inner.clone(), inner)
                    .prop_map(|(op, l, r, t, e)| {
                        E::Case(Box::new(Cmp { op, l, r }), Box::new(t), Box::new(e))
                    }),
            ]
        })
        .boxed()
}

fn pred() -> impl Strategy<Value = P> {
    prop_oneof![
        2 => (cmp_op(), expr(), expr()).prop_map(|(op, l, r)| P::Cmp(Cmp { op, l, r })),
        1 => (expr(), prop::collection::vec(atom(), 1..4), any::<bool>())
            .prop_map(|(probe, items, negated)| P::In(probe, items, negated)),
        1 => (expr(), atom(), atom(), any::<bool>())
            .prop_map(|(x, lo, hi, negated)| P::Between(x, lo, hi, negated)),
    ]
}

fn stmt() -> impl Strategy<Value = Stmt> {
    prop_oneof![
        expr().prop_map(Stmt::Select),
        pred().prop_map(Stmt::Where),
        (expr(), pred(), any::<bool>()).prop_map(|(e, p, n)| Stmt::Exists(e, p, n)),
        pred().prop_map(Stmt::Correlated),
        (
            prop::sample::select(vec![Col::A, Col::B, Col::C, Col::F, Col::G]),
            expr(),
            pred()
        )
            .prop_map(|(c, e, p)| Stmt::Update(c, e, p)),
        pred().prop_map(Stmt::Delete),
    ]
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn col_name(c: Col) -> &'static str {
    match c {
        Col::Id => "id",
        Col::A => "a",
        Col::B => "b",
        Col::C => "c",
        Col::F => "f",
        Col::G => "g",
    }
}

thread_local! {
    /// While `render_prepared` runs: the values lifted out of the statement,
    /// in `$n` order. `None` renders every literal in place.
    static LIFTED: std::cell::RefCell<Option<Vec<Value>>> = const { std::cell::RefCell::new(None) };
}

/// The parameter value a literal atom lifts to: the type it has written in
/// (an int8 literal is an `Int64`, a decimal keeps its own scale, a quoted
/// literal is untyped text, NULL is an untyped NULL).
fn lifted_value(a: &Atom) -> Option<Value> {
    Some(match a {
        Atom::Col(_) => return None,
        Atom::Int4(v) => Value::Int32(*v),
        Atom::Int8(v) => Value::Int64(*v),
        Atom::Dec(s) => {
            let (int_part, frac) = s.split_once('.').unwrap_or((s, ""));
            let mantissa: i64 = format!("{int_part}{frac}").parse().unwrap();
            Value::Decimal(interchangedb::types::Decimal::from_i64_with_scale(
                mantissa,
                frac.len() as u8,
            ))
        }
        Atom::Float(s) => Value::Float8(Float8(s.parse().unwrap())),
        Atom::Quoted(s) => Value::Varchar(s.to_string()),
        Atom::Null => Value::Null,
    })
}

/// `render` with every literal lifted to a `$n` parameter, and the values.
fn render_prepared(stmt: &Stmt) -> (String, Vec<Value>) {
    LIFTED.with(|l| *l.borrow_mut() = Some(Vec::new()));
    let sql = render(stmt);
    let values = LIFTED.with(|l| l.borrow_mut().take()).expect("set above");
    (sql, values)
}

fn render_atom(a: &Atom, q: &str) -> String {
    let lifted = LIFTED.with(|l| {
        let mut l = l.borrow_mut();
        let values = l.as_mut()?;
        values.push(lifted_value(a)?);
        Some(format!("${}", values.len()))
    });
    if let Some(placeholder) = lifted {
        return placeholder;
    }
    match a {
        Atom::Col(c) => format!("{q}{}", col_name(*c)),
        Atom::Int4(v) => v.to_string(),
        Atom::Int8(v) => v.to_string(),
        Atom::Dec(s) => s.to_string(),
        Atom::Float(s) => format!("CAST('{s}' AS DOUBLE PRECISION)"),
        Atom::Quoted(s) => format!("'{s}'"),
        Atom::Null => "NULL".into(),
    }
}

fn render_e(e: &E, q: &str) -> String {
    match e {
        E::Atom(a) => render_atom(a, q),
        E::Bin(op, l, r) => {
            let symbol = match op {
                Op::Add => "+",
                Op::Sub => "-",
                Op::Mul => "*",
                Op::Div => "/",
            };
            format!("({} {symbol} {})", render_e(l, q), render_e(r, q))
        }
        E::Neg(x) => format!("(- {})", render_e(x, q)),
        E::Case(c, t, f) => format!(
            "CASE WHEN {} THEN {} ELSE {} END",
            render_cmp(c, q),
            render_e(t, q),
            render_e(f, q)
        ),
    }
}

fn cmp_symbol(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Eq => "=",
        CmpOp::Ne => "<>",
        CmpOp::Lt => "<",
        CmpOp::Le => "<=",
        CmpOp::Gt => ">",
        CmpOp::Ge => ">=",
    }
}

fn render_cmp(c: &Cmp, q: &str) -> String {
    format!(
        "{} {} {}",
        render_e(&c.l, q),
        cmp_symbol(c.op),
        render_e(&c.r, q)
    )
}

fn render_p(p: &P, q: &str) -> String {
    let not = |negated: bool| if negated { "NOT " } else { "" };
    match p {
        P::Cmp(c) => render_cmp(c, q),
        P::In(probe, items, negated) => {
            let items: Vec<String> = items.iter().map(|a| render_atom(a, q)).collect();
            format!(
                "{} {}IN ({})",
                render_e(probe, q),
                not(*negated),
                items.join(", ")
            )
        }
        P::Between(x, lo, hi, negated) => format!(
            "{} {}BETWEEN {} AND {}",
            render_e(x, q),
            not(*negated),
            render_atom(lo, q),
            render_atom(hi, q)
        ),
    }
}

/// The statement and, for DML, the follow-up read of the table.
fn render(stmt: &Stmt) -> String {
    match stmt {
        Stmt::Select(e) => format!("SELECT id, {} FROM d ORDER BY id", render_e(e, "")),
        Stmt::Where(p) => format!("SELECT id FROM d WHERE {} ORDER BY id", render_p(p, "")),
        Stmt::Exists(e, p, negated) => format!(
            "SELECT id FROM d WHERE {}EXISTS (SELECT {} FROM d WHERE {}) ORDER BY id",
            if *negated { "NOT " } else { "" },
            render_e(e, ""),
            render_p(p, "")
        ),
        Stmt::Correlated(p) => format!(
            "SELECT o.id FROM d o WHERE EXISTS \
             (SELECT 1 FROM d i WHERE i.id = o.id AND {}) ORDER BY o.id",
            render_p(p, "o.")
        ),
        Stmt::Update(c, e, p) => format!(
            "UPDATE d SET {} = {} WHERE {}",
            col_name(*c),
            render_e(e, ""),
            render_p(p, "")
        ),
        Stmt::Delete(p) => format!("DELETE FROM d WHERE {}", render_p(p, "")),
    }
}

// ---------------------------------------------------------------------------
// The oracle: Postgres 18's rules over exact arithmetic
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Overflow,
    DivZero,
    Invalid,
}

/// Why the oracle gives up on a case (see the module doc).
#[derive(Debug)]
struct Skip;

/// A failure while evaluating: an error class, or a skip.
#[derive(Debug)]
enum Fault {
    Error(Class),
    Skip,
}

/// The static type of an expression. `Unknown` is a quoted literal and
/// `Null` a bare NULL (both untyped); `Text` is a resolved text value.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ty {
    I4,
    I8,
    Num,
    /// The unconstrained numeric (bare NUMERIC, DB-04).
    NumU,
    F8,
    Text,
    Unknown,
    Null,
}

/// A value: integers in i128, numerics as mantissa and scale, floats as f64.
#[derive(Clone, Debug, PartialEq)]
enum V {
    Null,
    Int(i128),
    Num(i128, u32),
    Float(f64),
    Text(String),
}

/// A resolved expression: untyped literals have their types, every node knows
/// its result type.
#[derive(Clone, Debug)]
enum R {
    Const(V, Ty),
    Col(Col),
    Neg(Box<R>, Ty),
    Bin(Op, Box<R>, Box<R>, Ty),
    Case(Box<RCmp>, Box<R>, Box<R>, Ty),
}

#[derive(Clone, Debug)]
struct RCmp {
    op: CmpOp,
    l: R,
    r: R,
}

#[derive(Clone, Debug)]
enum RP {
    Cmp(RCmp),
    In(R, Vec<R>, bool),
    And(Box<RP>, Box<RP>),
    Not(Box<RP>),
}

fn ty_of(r: &R) -> Ty {
    match r {
        R::Const(_, ty) | R::Neg(_, ty) | R::Bin(.., ty) | R::Case(.., ty) => *ty,
        R::Col(c) => col_ty(*c),
    }
}

fn col_ty(c: Col) -> Ty {
    match c {
        Col::Id | Col::A => Ty::I4,
        Col::B => Ty::I8,
        Col::C => Ty::Num,
        Col::F => Ty::F8,
        Col::G => Ty::NumU,
    }
}

fn is_number(ty: Ty) -> bool {
    matches!(ty, Ty::I4 | Ty::I8 | Ty::Num | Ty::NumU | Ty::F8)
}

fn is_numeric(ty: Ty) -> bool {
    matches!(ty, Ty::Num | Ty::NumU)
}

/// The promotion order int4 < int8 < numeric(p, s) < numeric < float8.
fn rank(ty: Ty) -> u8 {
    match ty {
        Ty::I4 => 0,
        Ty::I8 => 1,
        Ty::NumU => 3,
        Ty::F8 => 4,
        _ => 2,
    }
}

fn max_number(a: Ty, b: Ty) -> Ty {
    if rank(a) >= rank(b) {
        a
    } else {
        b
    }
}

/// Static errors are collected, not stopped at: Postgres and this engine may
/// analyze clauses in different orders, so any collected class is accepted.
struct Resolver {
    errors: Vec<Class>,
    /// Set when the statement is outside the oracle's limits.
    skip: bool,
}

impl Resolver {
    fn fail<T>(&mut self, class: Class) -> Result<T, ()> {
        self.errors.push(class);
        Err(())
    }

    fn atom(&mut self, a: &Atom) -> R {
        match a {
            Atom::Col(c) => R::Col(*c),
            Atom::Int4(v) => R::Const(V::Int(i128::from(*v)), Ty::I4),
            Atom::Int8(v) => R::Const(V::Int(i128::from(*v)), Ty::I8),
            Atom::Dec(s) => R::Const(parse_numeric(s).expect("generated decimals parse"), Ty::Num),
            Atom::Float(s) => {
                R::Const(V::Float(s.parse().expect("generated floats parse")), Ty::F8)
            }
            Atom::Quoted(s) => R::Const(V::Text(s.to_string()), Ty::Unknown),
            Atom::Null => R::Const(V::Null, Ty::Null),
        }
    }

    /// Give an untyped operand the type `to` (Postgres: the unknown literal is
    /// read by `to`'s input function; a NULL just takes the type).
    fn adopt(&mut self, r: R, to: Ty) -> Result<R, ()> {
        match (&r, ty_of(&r)) {
            (R::Const(V::Null, _), Ty::Null) => Ok(R::Const(V::Null, to)),
            (R::Const(V::Text(s), _), Ty::Unknown) => {
                let value = match to {
                    Ty::I4 => parse_int(s, i128::from(i32::MIN), i128::from(i32::MAX)),
                    Ty::I8 => parse_int(s, i128::from(i64::MIN), i128::from(i64::MAX)),
                    Ty::Num | Ty::NumU => parse_numeric(s),
                    Ty::F8 => parse_float(s),
                    Ty::Text | Ty::Unknown | Ty::Null => Ok(V::Text(s.clone())),
                };
                match value {
                    Ok(V::Num(m, s)) if s > 18 || m.unsigned_abs() >= 10_u128.pow(18) => {
                        self.skip = true;
                        Ok(R::Const(V::Num(m, s), to))
                    }
                    Ok(v) => Ok(R::Const(v, to)),
                    Err(class) => self.fail(class),
                }
            }
            _ => Ok(r),
        }
    }

    fn expr(&mut self, e: &E) -> Result<R, ()> {
        match e {
            E::Atom(a) => Ok(self.atom(a)),
            E::Neg(x) => {
                // Postgres negates a number literal as text, then types it.
                if let E::Atom(Atom::Int4(_) | Atom::Int8(_) | Atom::Dec(_)) = &**x {
                    return Ok(
                        match self.atom(match &**x {
                            E::Atom(a) => a,
                            _ => unreachable!(),
                        }) {
                            R::Const(V::Int(v), _) => {
                                let ty = if i32::try_from(-v).is_ok() {
                                    Ty::I4
                                } else {
                                    Ty::I8
                                };
                                R::Const(V::Int(-v), ty)
                            }
                            R::Const(V::Num(m, s), _) => R::Const(V::Num(-m, s), Ty::Num),
                            other => unreachable!("{other:?}"),
                        },
                    );
                }
                let inner = self.expr(x)?;
                match ty_of(&inner) {
                    ty if is_number(ty) => Ok(R::Neg(Box::new(inner), ty)),
                    // `- unknown` is not unique; `- text` does not exist.
                    _ => self.fail(Class::Invalid),
                }
            }
            E::Bin(op, l, r) => {
                let (l, r) = (self.expr(l), self.expr(r));
                let (l, r) = (l?, r?);
                let (lt, rt) = (ty_of(&l), ty_of(&r));
                let untyped = |t: Ty| matches!(t, Ty::Unknown | Ty::Null);
                if untyped(lt) && untyped(rt) {
                    return self.fail(Class::Invalid);
                }
                let (l, r) = if untyped(lt) {
                    (self.adopt(l, rt)?, r)
                } else if untyped(rt) {
                    let r = self.adopt(r, lt)?;
                    (l, r)
                } else {
                    (l, r)
                };
                let (lt, rt) = (ty_of(&l), ty_of(&r));
                if !is_number(lt) || !is_number(rt) {
                    return self.fail(Class::Invalid);
                }
                if is_numeric(max_number(lt, rt)) && (wide_constant(&l) || wide_constant(&r)) {
                    self.skip = true;
                }
                Ok(R::Bin(*op, Box::new(l), Box::new(r), max_number(lt, rt)))
            }
            E::Case(c, t, f) => {
                let (c, t, f) = (self.cmp(c), self.expr(t), self.expr(f));
                let (c, t, f) = (c?, t?, f?);
                let (tt, ft) = (ty_of(&t), ty_of(&f));
                let typed: Vec<Ty> = [tt, ft]
                    .into_iter()
                    .filter(|t| !matches!(t, Ty::Unknown | Ty::Null))
                    .collect();
                let common = match typed.as_slice() {
                    // No typed branch: Postgres gives text, this engine
                    // cannot infer a type (an old gap outside number typing,
                    // listed in the DB-01b report).
                    [] => {
                        self.skip = true;
                        Ty::Text
                    }
                    [one] => *one,
                    [x, y] if is_number(*x) && is_number(*y) => max_number(*x, *y),
                    [x, y] if x == y => *x,
                    _ => return self.fail(Class::Invalid),
                };
                if is_numeric(common) && (wide_constant(&t) || wide_constant(&f)) {
                    self.skip = true;
                }
                let (t, f) = (self.adopt(t, common), self.adopt(f, common));
                Ok(R::Case(Box::new(c), Box::new(t?), Box::new(f?), common))
            }
        }
    }

    /// Type both sides of a comparison against each other.
    fn pair(&mut self, l: R, r: R) -> Result<(R, R), ()> {
        let (lt, rt) = (ty_of(&l), ty_of(&r));
        let untyped = |t: Ty| matches!(t, Ty::Unknown | Ty::Null);
        let (l, r) = match (untyped(lt), untyped(rt)) {
            // unknown = unknown resolves as text.
            (true, true) => (self.adopt(l, Ty::Text)?, self.adopt(r, Ty::Text)?),
            (true, false) => (self.adopt(l, rt)?, r),
            (false, true) => {
                let r = self.adopt(r, lt)?;
                (l, r)
            }
            (false, false) => (l, r),
        };
        let (lt, rt) = (ty_of(&l), ty_of(&r));
        if (is_number(lt) && is_number(rt)) || (lt == Ty::Text && rt == Ty::Text) {
            Ok((l, r))
        } else {
            self.fail(Class::Invalid)
        }
    }

    fn cmp(&mut self, c: &Cmp) -> Result<RCmp, ()> {
        let (l, r) = (self.expr(&c.l), self.expr(&c.r));
        let (l, r) = self.pair(l?, r?)?;
        Ok(RCmp { op: c.op, l, r })
    }

    fn pred(&mut self, p: &P) -> Result<RP, ()> {
        match p {
            P::Cmp(c) => Ok(RP::Cmp(self.cmp(c)?)),
            P::Between(x, lo, hi, negated) => {
                // Postgres rewrites BETWEEN as two comparisons, each typed alone.
                let x = self.expr(x)?;
                let (lo, hi) = (self.atom(lo), self.atom(hi));
                let lower = self.pair(x.clone(), lo);
                let upper = self.pair(x, hi);
                let (lower, upper) = (lower?, upper?);
                let both = RP::And(
                    Box::new(RP::Cmp(RCmp {
                        op: CmpOp::Ge,
                        l: lower.0,
                        r: lower.1,
                    })),
                    Box::new(RP::Cmp(RCmp {
                        op: CmpOp::Le,
                        l: upper.0,
                        r: upper.1,
                    })),
                );
                Ok(if *negated {
                    RP::Not(Box::new(both))
                } else {
                    both
                })
            }
            P::In(probe, items, negated) => {
                // One common type over the probe and the typed items; the
                // untyped ones are read as it (all untyped: text).
                let probe = self.expr(probe)?;
                let items: Vec<R> = items.iter().map(|a| self.atom(a)).collect();
                let mut common: Option<Ty> = None;
                for ty in std::iter::once(&probe).chain(&items).map(ty_of) {
                    if matches!(ty, Ty::Unknown | Ty::Null) {
                        continue;
                    }
                    common = Some(match common {
                        None => ty,
                        Some(c) if is_number(c) && is_number(ty) => max_number(c, ty),
                        Some(c) if c == ty => c,
                        Some(_) => return self.fail(Class::Invalid),
                    });
                }
                let common = common.unwrap_or(Ty::Text);
                let probe = self.adopt(probe, common);
                let items: Vec<Result<R, ()>> =
                    items.into_iter().map(|i| self.adopt(i, common)).collect();
                let probe = probe?;
                let items = items.into_iter().collect::<Result<Vec<_>, ()>>()?;
                Ok(RP::In(probe, items, *negated))
            }
        }
    }
}

fn parse_int(text: &str, min: i128, max: i128) -> Result<V, Class> {
    let t = text.trim();
    let digits = t.strip_prefix(['-', '+']).unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Class::Invalid);
    }
    let v: i128 = t.parse().map_err(|_| Class::Overflow)?;
    if v < min || v > max {
        return Err(Class::Overflow);
    }
    Ok(V::Int(v))
}

/// A numeric literal or quoted text read exactly (its own scale). More than
/// 38 digits is this engine's documented refusal (see the module doc).
fn parse_numeric(text: &str) -> Result<V, Class> {
    let t = text.trim();
    let (negative, body) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let (int_part, frac) = body.split_once('.').unwrap_or((body, ""));
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if !all_digits(int_part) || !all_digits(frac) || int_part.len() + frac.len() == 0 {
        return Err(Class::Invalid);
    }
    let digits = format!("{}{frac}", int_part.trim_start_matches('0'));
    if digits.len() > 38 || frac.len() > 38 {
        return Err(Class::Invalid);
    }
    let m: i128 = if digits.is_empty() {
        0
    } else {
        digits.parse().unwrap()
    };
    Ok(V::Num(if negative { -m } else { m }, frac.len() as u32))
}

/// Postgres `float8in` over the generated quoted texts: trimmed, a decimal
/// number (Rust's parser reads the same forms), a finite text that
/// overflows to infinity is out of range.
fn parse_float(text: &str) -> Result<V, Class> {
    let value: f64 = text.trim().parse().map_err(|_| Class::Invalid)?;
    if value.is_infinite() {
        return Err(Class::Overflow);
    }
    Ok(V::Float(value))
}

/// A number as Postgres converts it to float8: the nearest double.
fn to_f64(v: &V) -> f64 {
    match v {
        V::Int(i) => *i as f64,
        V::Num(m, s) => format!("{m}e-{s}").parse().unwrap(),
        V::Float(f) => *f,
        other => unreachable!("not a number: {other:?}"),
    }
}

/// `float.c`: `/` by zero (unless the dividend is NaN), overflow to infinity
/// from finite operands, `*` or `/` underflow to zero from nonzero ones.
fn float_arith(op: Op, a: f64, b: f64) -> Result<V, Fault> {
    if op == Op::Div && b == 0.0 && !a.is_nan() {
        return Err(Fault::Error(Class::DivZero));
    }
    let v = match op {
        Op::Add => a + b,
        Op::Sub => a - b,
        Op::Mul => a * b,
        Op::Div => a / b,
    };
    let overflow = v.is_infinite() && !a.is_infinite() && (op == Op::Div || !b.is_infinite());
    let underflow = v == 0.0
        && a != 0.0
        && match op {
            Op::Mul => b != 0.0,
            Op::Div => !b.is_infinite(),
            Op::Add | Op::Sub => false,
        };
    if overflow || underflow {
        return Err(Fault::Error(Class::Overflow));
    }
    Ok(V::Float(v))
}

/// The float SQL order: NaN above everything and equal to itself.
fn float_order(a: f64, b: f64) -> std::cmp::Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => a.partial_cmp(&b).unwrap(),
    }
}

fn pow10(n: u32) -> i128 {
    10_i128.pow(n)
}

/// A value as a numeric (an integer is scale 0).
fn as_num(v: &V) -> (i128, u32) {
    match v {
        V::Int(i) => (*i, 0),
        V::Num(m, s) => (*m, *s),
        other => unreachable!("not a number: {other:?}"),
    }
}

/// A numeric this engine's decimal can hold (18 digits, 18 after the point);
/// anything wider is DB-01c's territory and skips the case.
fn checked_num(m: i128, s: u32) -> Result<V, Fault> {
    if s > 18 || m.unsigned_abs() >= 10_u128.pow(18) {
        return Err(Fault::Skip);
    }
    Ok(V::Num(m, s))
}

fn int_in(v: i128, ty: Ty) -> Result<V, Fault> {
    let (min, max) = match ty {
        Ty::I4 => (i128::from(i32::MIN), i128::from(i32::MAX)),
        _ => (i128::from(i64::MIN), i128::from(i64::MAX)),
    };
    if v < min || v > max {
        Err(Fault::Error(Class::Overflow))
    } else {
        Ok(V::Int(v))
    }
}

fn arith(op: Op, l: &V, r: &V, ty: Ty) -> Result<V, Fault> {
    if matches!(l, V::Null) || matches!(r, V::Null) {
        return Ok(V::Null);
    }
    if ty == Ty::F8 {
        return float_arith(op, to_f64(l), to_f64(r));
    }
    if !is_numeric(ty) {
        let (a, b) = match (l, r) {
            (V::Int(a), V::Int(b)) => (*a, *b),
            other => unreachable!("{other:?}"),
        };
        let v = match op {
            Op::Add => a + b,
            Op::Sub => a - b,
            Op::Mul => a * b,
            Op::Div if b == 0 => return Err(Fault::Error(Class::DivZero)),
            // i128 division truncates toward zero, as Postgres does.
            Op::Div => a / b,
        };
        return int_in(v, ty);
    }
    let ((m1, s1), (m2, s2)) = (as_num(l), as_num(r));
    match op {
        Op::Add | Op::Sub => {
            let s = s1.max(s2);
            let (a, b) = (m1 * pow10(s - s1), m2 * pow10(s - s2));
            checked_num(if op == Op::Add { a + b } else { a - b }, s)
        }
        Op::Mul => checked_num(m1 * m2, s1 + s2),
        Op::Div if m2 == 0 => Err(Fault::Error(Class::DivZero)),
        // Numeric division's scale is DB-01c.
        Op::Div => Err(Fault::Skip),
    }
}

/// Convert a number to the type `ty` (an operand, a CASE branch). An integer
/// of 19 digits does not fit this engine's numeric (DB-01c): skip.
fn widen(v: V, ty: Ty) -> Result<V, Fault> {
    match (v, ty) {
        (V::Int(i), Ty::Num | Ty::NumU) => checked_num(i, 0),
        (v @ (V::Int(_) | V::Num(..)), Ty::F8) => Ok(V::Float(to_f64(&v))),
        (v, _) => Ok(v),
    }
}

/// An integer constant that `widen` would refuse, found statically: the
/// engine converts a constant operand at bind time, even where the other
/// side is NULL.
fn wide_constant(r: &R) -> bool {
    matches!(r, R::Const(V::Int(i), _) if i.unsigned_abs() >= 10_u128.pow(18))
}

/// Order two values of one comparable family, or `None` for NULL.
fn compare(l: &V, r: &V) -> Option<std::cmp::Ordering> {
    match (l, r) {
        (V::Null, _) | (_, V::Null) => None,
        (V::Text(a), V::Text(b)) => Some(a.as_bytes().cmp(b.as_bytes())),
        // A float beside any number compares as float8.
        (l, r) if matches!(l, V::Float(_)) || matches!(r, V::Float(_)) => {
            Some(float_order(to_f64(l), to_f64(r)))
        }
        (l, r) => {
            let ((m1, s1), (m2, s2)) = (as_num(l), as_num(r));
            Some((m1 * pow10(s2)).cmp(&(m2 * pow10(s1))))
        }
    }
}

type Row = [V; 6];

fn row_values(row: &Fixed) -> Row {
    let int = |v: Option<i64>| v.map_or(V::Null, |v| V::Int(i128::from(v)));
    [
        V::Int(i128::from(row.0)),
        int(row.1.map(i64::from)),
        int(row.2),
        row.3.map_or(V::Null, |c| V::Num(i128::from(c), 2)),
        row.4.map_or(V::Null, V::Float),
        G_ROWS[usize::try_from(row.0 - 1).unwrap()]
            .map_or(V::Null, |(m, s)| V::Num(i128::from(m), s)),
    ]
}

fn col_index(c: Col) -> usize {
    match c {
        Col::Id => 0,
        Col::A => 1,
        Col::B => 2,
        Col::C => 3,
        Col::F => 4,
        Col::G => 5,
    }
}

fn has_column(r: &R) -> bool {
    match r {
        R::Const(..) => false,
        R::Col(_) => true,
        R::Neg(x, _) => has_column(x),
        R::Bin(_, l, r, _) => has_column(l) || has_column(r),
        R::Case(c, t, f, _) => {
            has_column(&c.l) || has_column(&c.r) || has_column(t) || has_column(f)
        }
    }
}

/// Postgres folds a column-free subexpression at plan time: if it faults, the
/// statement fails even where no row reaches it. That is not this engine's
/// rule (it evaluates lazily), so such a case is skipped.
fn constant_fault(r: &R) -> bool {
    let empty = row_values(&ROWS[0]);
    let here = !has_column(r) && matches!(eval(r, &empty), Err(Fault::Error(_)));
    here || match r {
        R::Const(..) | R::Col(_) => false,
        R::Neg(x, _) => constant_fault(x),
        R::Bin(_, l, r, _) => constant_fault(l) || constant_fault(r),
        R::Case(c, t, f, _) => {
            constant_fault(&c.l) || constant_fault(&c.r) || constant_fault(t) || constant_fault(f)
        }
    }
}

fn constant_fault_p(p: &RP) -> bool {
    match p {
        RP::Cmp(c) => constant_fault(&c.l) || constant_fault(&c.r),
        RP::In(x, items, _) => constant_fault(x) || items.iter().any(constant_fault),
        RP::And(a, b) => constant_fault_p(a) || constant_fault_p(b),
        RP::Not(a) => constant_fault_p(a),
    }
}

/// Evaluate left to right; both operands of an operator are evaluated (a
/// strict Postgres function evaluates its arguments first).
fn eval(r: &R, row: &Row) -> Result<V, Fault> {
    match r {
        R::Const(v, _) => Ok(v.clone()),
        R::Col(c) => Ok(row[col_index(*c)].clone()),
        R::Neg(x, ty) => {
            let v = eval(x, row)?;
            // Postgres negates a float (`-0` of `0`), not `0 - x`.
            if let V::Float(f) = v {
                return Ok(V::Float(-f));
            }
            arith(Op::Sub, &widen(V::Int(0), *ty)?, &widen(v, *ty)?, *ty)
        }
        R::Bin(op, l, r, ty) => {
            let (lv, rv) = (eval(l, row)?, eval(r, row)?);
            arith(*op, &widen(lv, *ty)?, &widen(rv, *ty)?, *ty)
        }
        R::Case(c, t, f, ty) => {
            let taken = if eval_cmp(c, row)? == Some(true) {
                t
            } else {
                f
            };
            widen(eval(taken, row)?, *ty)
        }
    }
}

fn eval_cmp(c: &RCmp, row: &Row) -> Result<Option<bool>, Fault> {
    let (l, r) = (eval(&c.l, row)?, eval(&c.r, row)?);
    Ok(compare(&l, &r).map(|o| {
        use std::cmp::Ordering::*;
        match c.op {
            CmpOp::Eq => o == Equal,
            CmpOp::Ne => o != Equal,
            CmpOp::Lt => o == Less,
            CmpOp::Le => o != Greater,
            CmpOp::Gt => o == Greater,
            CmpOp::Ge => o != Less,
        }
    }))
}

fn eval_p(p: &RP, row: &Row) -> Result<Option<bool>, Fault> {
    match p {
        RP::Cmp(c) => eval_cmp(c, row),
        RP::Not(a) => Ok(eval_p(a, row)?.map(|b| !b)),
        // Kleene AND; a false left side stops (the bounds never fault).
        RP::And(a, b) => match eval_p(a, row)? {
            Some(false) => Ok(Some(false)),
            left => Ok(match (left, eval_p(b, row)?) {
                (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            }),
        },
        RP::In(x, items, negated) => {
            let x = eval(x, row)?;
            let mut result = Some(false);
            for item in items {
                match compare(&x, &eval(item, row)?) {
                    Some(std::cmp::Ordering::Equal) => {
                        result = Some(true);
                        break;
                    }
                    Some(_) => {}
                    None => result = None,
                }
            }
            Ok(if *negated { result.map(|b| !b) } else { result })
        }
    }
}

/// A cell as both sides report it: family and exact value.
#[derive(Clone, Debug, PartialEq)]
enum Cell {
    Null,
    I4(i128),
    I8(i128),
    /// Mantissa and scale, trailing zeros removed.
    Num(i128, u32),
    /// An unconstrained numeric: mantissa and scale as they are (1.50 is
    /// not 1.5).
    NumExact(i128, u32),
    /// The IEEE bits (-0 kept), every NaN as one pattern.
    F8(u64),
    Text(String),
}

fn float_cell(f: f64) -> Cell {
    Cell::F8(if f.is_nan() {
        f64::NAN.to_bits()
    } else {
        f.to_bits()
    })
}

fn reduce(mut m: i128, mut s: u32) -> Cell {
    while s > 0 && m % 10 == 0 {
        m /= 10;
        s -= 1;
    }
    Cell::Num(m, s)
}

fn cell(v: &V, ty: Ty) -> Cell {
    match (v, ty) {
        (V::Null, _) => Cell::Null,
        (V::Int(i), Ty::I4) => Cell::I4(*i),
        (V::Int(i), Ty::I8) => Cell::I8(*i),
        (V::Int(i), Ty::NumU) => Cell::NumExact(*i, 0),
        (V::Num(m, s), Ty::NumU) => Cell::NumExact(*m, *s),
        (V::Int(i), _) => reduce(*i, 0),
        (V::Num(m, s), _) => reduce(*m, *s),
        (V::Float(f), _) => float_cell(*f),
        (V::Text(t), _) => Cell::Text(t.clone()),
    }
}

fn row_cells(row: &Row) -> Vec<Cell> {
    vec![
        cell(&row[0], Ty::I4),
        cell(&row[1], Ty::I4),
        cell(&row[2], Ty::I8),
        cell(&row[3], Ty::Num),
        cell(&row[4], Ty::F8),
        cell(&row[5], Ty::NumU),
    ]
}

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Rows(Vec<Vec<Cell>>),
    /// Rows changed, then the table read back in id order.
    Dml(u64, Vec<Vec<Cell>>),
}

/// What Postgres returns: an outcome, or one of these error classes.
#[derive(Debug)]
enum Expect {
    Ok(Outcome),
    Err(Vec<Class>),
}

/// Assignment to a column (Postgres assignment cast): numeric to integer
/// rounds half away from zero; DECIMAL(10,2) rounds to 2 places, half away
/// from zero, and refuses 8 integer digits or more.
fn assign(v: V, col: Col) -> Result<V, Fault> {
    if matches!(v, V::Null) {
        return Ok(V::Null);
    }
    if col == Col::F {
        return Ok(V::Float(to_f64(&v)));
    }
    // An unconstrained numeric keeps the value as it is (a float as its 15
    // significant digits, trailing zeros dropped).
    if col == Col::G {
        let (m, s) = match v {
            V::Float(f) => float_to_numeric(f)?,
            other => as_num(&other),
        };
        return checked_num(m, s);
    }
    let v = match v {
        V::Float(f) => float_to_exact(f, col)?,
        other => other,
    };
    let (m, s) = as_num(&v);
    let round_to = |target: u32| -> i128 {
        if s <= target {
            m * pow10(target - s)
        } else {
            let d = pow10(s - target);
            let (q, rem) = (m / d, m % d);
            if 2 * rem.abs() >= d {
                q + m.signum()
            } else {
                q
            }
        }
    };
    match col {
        Col::C => {
            let hundredths = round_to(2);
            if hundredths.abs() >= pow10(10) {
                return Err(Fault::Error(Class::Overflow));
            }
            Ok(V::Num(hundredths, 2))
        }
        Col::A => int_in(round_to(0), Ty::I4),
        Col::B | Col::Id => int_in(round_to(0), Ty::I8),
        Col::F | Col::G => unreachable!("assigned above"),
    }
}

/// A float on its way into an integer or numeric column, as an exact value
/// `assign` then rounds: into an integer column it is rounded half to even
/// (`rint`) first; into the numeric column it is the float's 15 significant
/// digits (Postgres' `float8_numeric`).
fn float_to_exact(f: f64, col: Col) -> Result<V, Fault> {
    if f.is_nan() && col == Col::C {
        return Err(Fault::Skip);
    }
    if !f.is_finite() || f.abs() >= 1e19 {
        return Err(Fault::Error(Class::Overflow));
    }
    if col != Col::C {
        return Ok(V::Int(f.round_ties_even() as i128));
    }
    if f.abs() < 1e-4 {
        return Ok(V::Int(0));
    }
    let text = format!("{f:.14e}");
    let (mantissa, exponent) = text.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    let digits: i128 = mantissa.replace(['.', '-'], "").parse().unwrap();
    let digits = if f < 0.0 { -digits } else { digits };
    // digits * 10^(exponent - 14)
    let shift = exponent - 14;
    Ok(if shift >= 0 {
        V::Num(digits * pow10(shift as u32), 0)
    } else {
        V::Num(digits, (-shift) as u32)
    })
}

/// Postgres' `float8_numeric` into an unconstrained numeric: 15 significant
/// digits, trailing zeros dropped. NaN and the infinities are numerics in
/// Postgres but not in this engine, and more than 18 digits do not fit it:
/// all skipped.
fn float_to_numeric(f: f64) -> Result<(i128, u32), Fault> {
    if !f.is_finite() {
        return Err(Fault::Skip);
    }
    if f == 0.0 {
        return Ok((0, 0));
    }
    let text = format!("{f:.14e}");
    let (mantissa, exponent) = text.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    let digits: i128 = mantissa.replace(['.', '-'], "").parse().unwrap();
    let digits = if f < 0.0 { -digits } else { digits };
    // digits * 10^(exponent - 14), as (mantissa, scale), trailing zeros dropped.
    let (mut m, mut s) = match exponent - 14 {
        shift if shift >= 0 => {
            if shift > 18 {
                return Err(Fault::Skip);
            }
            (digits * pow10(shift as u32), 0)
        }
        shift => ((digits), (-shift) as u32),
    };
    while s > 0 && m % 10 == 0 {
        m /= 10;
        s -= 1;
    }
    Ok((m, s))
}

fn oracle(stmt: &Stmt) -> Result<Expect, Skip> {
    let rows: Vec<Row> = ROWS.iter().map(row_values).collect();
    let mut resolver = Resolver {
        errors: Vec::new(),
        skip: false,
    };
    // Each clause resolves even when another failed, so every static error
    // is collected.
    let fault = |f: Fault| match f {
        Fault::Error(class) => Ok(Expect::Err(vec![class])),
        Fault::Skip => Err(Skip),
    };
    macro_rules! resolved {
        ($($x:expr),+) => {{
            let all = ($($x,)+);
            if resolver.skip {
                return Err(Skip);
            }
            if !resolver.errors.is_empty() {
                return Ok(Expect::Err(resolver.errors));
            }
            all
        }};
    }
    match stmt {
        Stmt::Select(e) => {
            let (e,) = resolved!(resolver.expr(e));
            let e = e.expect("no error recorded");
            let ty = ty_of(&e);
            // A bare untyped output column is the same old gap as above.
            if constant_fault(&e) || matches!(ty, Ty::Unknown | Ty::Null) {
                return Err(Skip);
            }
            let mut out = Vec::new();
            for row in &rows {
                match eval(&e, row) {
                    Ok(v) => out.push(vec![cell(&row[0], Ty::I4), cell(&v, ty)]),
                    Err(f) => return fault(f),
                }
            }
            Ok(Expect::Ok(Outcome::Rows(out)))
        }
        Stmt::Where(p) | Stmt::Correlated(p) | Stmt::Delete(p) => {
            let (p,) = resolved!(resolver.pred(p));
            let p = p.expect("no error recorded");
            if constant_fault_p(&p) {
                return Err(Skip);
            }
            let mut kept = Vec::new();
            let mut left = Vec::new();
            for row in &rows {
                match eval_p(&p, row) {
                    Ok(Some(true)) => kept.push(row),
                    Ok(_) => left.push(row),
                    Err(f) => return fault(f),
                }
            }
            Ok(Expect::Ok(match stmt {
                Stmt::Delete(_) => Outcome::Dml(
                    kept.len() as u64,
                    left.iter().map(|r| row_cells(r)).collect(),
                ),
                _ => Outcome::Rows(kept.iter().map(|r| vec![cell(&r[0], Ty::I4)]).collect()),
            }))
        }
        Stmt::Exists(e, p, negated) => {
            let (e, p) = resolved!(resolver.expr(e), resolver.pred(p));
            let (e, p) = (e.expect("no error recorded"), p.expect("no error recorded"));
            if constant_fault(&e) || constant_fault_p(&p) {
                return Err(Skip);
            }
            // The inner scan stops at its first row; the select list is never
            // evaluated.
            let mut exists = false;
            for row in &rows {
                match eval_p(&p, row) {
                    Ok(Some(true)) => {
                        exists = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(f) => return fault(f),
                }
            }
            let ids = if exists != *negated {
                rows.iter().map(|r| vec![cell(&r[0], Ty::I4)]).collect()
            } else {
                Vec::new()
            };
            Ok(Expect::Ok(Outcome::Rows(ids)))
        }
        Stmt::Update(col, e, p) => {
            // A bare number constant that does not fit the column is a static
            // error too (see below), reported in any order with the others.
            let mut scratch = Resolver {
                errors: Vec::new(),
                skip: false,
            };
            if let Ok(R::Const(v @ (V::Int(_) | V::Num(..)), _)) = scratch.expr(e) {
                if let Err(Fault::Error(class)) = assign(v, *col) {
                    resolver.errors.push(class);
                }
            }
            let (e, p) = resolved!(resolver.expr(e), resolver.pred(p));
            let (e, p) = (e.expect("no error recorded"), p.expect("no error recorded"));
            // A bare quoted literal or NULL is read as the column's type.
            let e = match ty_of(&e) {
                Ty::Unknown => match resolver.adopt(e, col_ty(*col)) {
                    Ok(e) => e,
                    Err(()) => return Ok(Expect::Err(resolver.errors)),
                },
                _ => e,
            };
            if !matches!(
                ty_of(&e),
                Ty::I4 | Ty::I8 | Ty::Num | Ty::NumU | Ty::F8 | Ty::Null
            ) {
                return Ok(Expect::Err(vec![Class::Invalid]));
            }
            if constant_fault(&e) || constant_fault_p(&p) {
                return Err(Skip);
            }
            // Postgres folds a column-free SET value and its assignment at
            // plan time: one that does not fit fails the statement even when
            // no row matches (psql: `UPDATE t SET c = 2147483647 WHERE a =
            // 2147483648` on a DECIMAL(10,2) is numeric field overflow).
            // This engine converts a bare constant at bind time, but evaluates
            // a computed one lazily (the folding gap above): that is skipped.
            if !has_column(&e) {
                if let Err(f) = eval(&e, &rows[0]).and_then(|v| assign(v, *col)) {
                    return match e {
                        R::Const(V::Float(_), _) => Err(Skip),
                        R::Const(..) => fault(f),
                        _ => Err(Skip),
                    };
                }
            }
            let mut out = Vec::new();
            let mut changed = 0;
            for row in &rows {
                let mut row = row.clone();
                match eval_p(&p, &row) {
                    Ok(Some(true)) => {
                        let v = match eval(&e, &row).and_then(|v| assign(v, *col)) {
                            Ok(v) => v,
                            Err(f) => return fault(f),
                        };
                        row[col_index(*col)] = v;
                        changed += 1;
                    }
                    Ok(_) => {}
                    Err(f) => return fault(f),
                }
                out.push(row_cells(&row));
            }
            Ok(Expect::Ok(Outcome::Dml(changed, out)))
        }
    }
}

// ---------------------------------------------------------------------------
// The engine side
// ---------------------------------------------------------------------------

/// One engine value as a cell; `ty` is its result column's type, which says
/// whether a decimal's scale is part of the answer (bare NUMERIC).
fn engine_cell(v: &Value, ty: ColumnType) -> Cell {
    match v {
        Value::Null => Cell::Null,
        Value::Decimal(d) if ty == ColumnType::Numeric => {
            Cell::NumExact(d.mantissa(), u32::from(d.scale()))
        }
        Value::Int32(i) => Cell::I4(i128::from(*i)),
        Value::Int64(i) => Cell::I8(i128::from(*i)),
        Value::Decimal(d) => reduce(d.mantissa(), u32::from(d.scale())),
        Value::Float8(f) => float_cell(f.0),
        Value::Varchar(s) | Value::Char(s) => Cell::Text(s.clone()),
        other => panic!("unexpected value {other:?}"),
    }
}

fn engine_cells(rows: &[Vec<Value>], schema: &Schema) -> Vec<Vec<Cell>> {
    rows.iter()
        .map(|r| {
            r.iter()
                .zip(&schema.columns)
                .map(|(v, column)| engine_cell(v, column.ty))
                .collect()
        })
        .collect()
}

fn classify(err: &Error) -> Class {
    if let Error::Internal(why) = err {
        panic!("internal error: {why}");
    }
    let message = err.to_string();
    // The engine's refusal of a numeric it cannot hold exactly (D1).
    if message.contains("exactly") {
        return Class::Invalid;
    }
    if message.contains("division by zero") {
        Class::DivZero
    } else if message.contains("out of range") || message.contains("overflow") {
        Class::Overflow
    } else {
        Class::Invalid
    }
}

fn read_table(s: &mut AnySession) -> Vec<Vec<Cell>> {
    match s
        .execute("SELECT id, a, b, c, f, g FROM d ORDER BY id")
        .unwrap()
    {
        QueryResult::Rows { rows, schema } => engine_cells(&rows, &schema),
        other => panic!("expected rows, got {other:?}"),
    }
}

/// The engine's outcome, or its error class with the message (for the report).
/// The engine's outcome for `sql`, inlined (`params` is `None`) or prepared
/// and executed with `params`.
fn run_engine(
    s: &mut AnySession,
    stmt: &Stmt,
    sql: &str,
    params: Option<&[Value]>,
) -> Result<Outcome, (Class, String)> {
    let run = |s: &mut AnySession| {
        let result = match params {
            None => s.execute(sql),
            Some(params) => s
                .prepare(sql)
                .and_then(|prepared| s.execute_prepared(&prepared, params)),
        };
        if let Err(Error::Internal(why)) = &result {
            panic!("{sql} {params:?}: internal error: {why}");
        }
        result
    };
    let dml = matches!(stmt, Stmt::Update(..) | Stmt::Delete(..));
    if !dml {
        return match run(s) {
            Ok(QueryResult::Rows { rows, schema }) => {
                Ok(Outcome::Rows(engine_cells(&rows, &schema)))
            }
            Ok(other) => panic!("{sql}: expected rows, got {other:?}"),
            Err(e) => Err((classify(&e), e.to_string())),
        };
    }
    let before = read_table(s);
    s.execute("BEGIN").unwrap();
    let result = match run(s) {
        Ok(QueryResult::Affected(n)) => Ok(Outcome::Dml(n, read_table(s))),
        Ok(other) => panic!("{sql}: expected a count, got {other:?}"),
        Err(e) => {
            // D3: a failed statement wrote nothing.
            assert_eq!(
                read_table(s),
                before,
                "{sql}: a failed DML changed the table"
            );
            Err((classify(&e), e.to_string()))
        }
    };
    s.execute("ROLLBACK").unwrap();
    assert_eq!(
        read_table(s),
        before,
        "{sql}: ROLLBACK did not restore the table"
    );
    result
}

fn session(preset: &'static Preset, model: &str) -> (AnySession, OpenDb) {
    let db = open_scratch(preset, SyncMode::NoSync).unwrap();
    let mut s = db.session();
    s.set_execution_model(exec_model_by_name(model).unwrap());
    s.execute(
        "CREATE TABLE d (id INT PRIMARY KEY, a INT, b BIGINT, c DECIMAL(10,2), f DOUBLE PRECISION, g NUMERIC)",
    )
    .unwrap();
    for (id, a, b, c, f) in ROWS {
        let text = |v: Option<i64>| v.map_or("NULL".to_string(), |v| v.to_string());
        let c = c.map_or("NULL".to_string(), |c| {
            format!("{}.{:02}", c / 100, c.abs() % 100)
        });
        let f = f.map_or("NULL".to_string(), |f| format!("'{f:?}'"));
        // The exact text, so the scale is the one written: `1.50`, `0.000`.
        let g = G_ROWS[usize::try_from(id - 1).unwrap()].map_or("NULL".to_string(), |(m, s)| {
            let digits = format!("{:0>width$}", m.unsigned_abs(), width = s as usize + 1);
            let (whole, fraction) = digits.split_at(digits.len() - s as usize);
            let sign = if m < 0 { "-" } else { "" };
            let point = if s == 0 { "" } else { "." };
            format!("{sign}{whole}{point}{fraction}")
        });
        s.execute(&format!(
            "INSERT INTO d VALUES ({id}, {}, {}, {c}, {f}, {g})",
            text(a.map(i64::from)),
            text(b)
        ))
        .unwrap();
    }
    (s, db)
}

/// What a run covered, so the test cannot go quiet: checked statements per
/// kind (in `Stmt` order), agreed errors per class, and skipped statements.
#[derive(Debug, Default)]
struct Coverage {
    kinds: [u32; 6],
    classes: [u32; 3],
    rejected: u32,
    /// Prepared runs that agreed with the inlined run, and those where the
    /// prepare itself refused an untyped parameter (Postgres: could not
    /// determine data type of parameter), which are not compared.
    prepared_agreed: u32,
    prepare_refused: u32,
    /// Checked statements with a float8 operand or target (DB-01a).
    float_statements: u32,
    /// Checked statements reading or writing the bare NUMERIC column (DB-04).
    numeric_statements: u32,
}

fn kind_index(stmt: &Stmt) -> usize {
    match stmt {
        Stmt::Select(_) => 0,
        Stmt::Where(_) => 1,
        Stmt::Exists(..) => 2,
        Stmt::Correlated(_) => 3,
        Stmt::Update(..) => 4,
        Stmt::Delete(_) => 5,
    }
}

fn class_index(class: Class) -> usize {
    match class {
        Class::Overflow => 0,
        Class::DivZero => 1,
        Class::Invalid => 2,
    }
}

/// Run `cases` generated statements on every preset (the SQL registry,
/// `Preset::all()`) under both execution models. Each is compared with the
/// oracle (skipped statements are not run; proptest fails the run past
/// `cases` skips), and runs a second time prepared, every literal lifted to a
/// `$n`, which must give the inlined answer.
fn differential(cases: u32) -> Coverage {
    let mut sessions: Vec<(String, AnySession, OpenDb)> = Vec::new();
    for preset in Preset::all() {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            let (s, db) = session(preset, model);
            sessions.push((format!("{} x {model}", preset.name), s, db));
        }
    }
    let config = Config {
        cases,
        failure_persistence: None,
        max_global_rejects: cases,
        ..Config::default()
    };
    let mut runner =
        TestRunner::new_with_rng(config, TestRng::deterministic_rng(RngAlgorithm::ChaCha));
    let sessions = std::cell::RefCell::new(&mut sessions);
    let coverage = std::cell::RefCell::new(Coverage::default());
    let result = runner.run(&stmt(), |stmt| {
        // NOTE: statements outside the oracle are not run at all, prepared or
        // not: some reach old gaps outside number typing (a unary minus over
        // a CASE of quoted branches only is an internal error).
        let Ok(expect) = oracle(&stmt) else {
            coverage.borrow_mut().rejected += 1;
            return Err(TestCaseError::reject("outside the oracle"));
        };
        let sql = render(&stmt);
        let (prepared_sql, params) = render_prepared(&stmt);
        let mut inlined_results = Vec::new();
        for (config, s, _) in sessions.borrow_mut().iter_mut() {
            let inlined = run_engine(s, &stmt, &sql, None);
            inlined_results.push(inlined.clone());
            let refused_at_prepare = s.prepare(&prepared_sql).is_err();
            if refused_at_prepare {
                coverage.borrow_mut().prepare_refused += 1;
                continue;
            }
            let prepared = run_engine(s, &stmt, &prepared_sql, Some(&params));
            let same = match (&inlined, &prepared) {
                (Ok(a), Ok(b)) => a == b,
                (Err((a, _)), Err((b, _))) => a == b,
                _ => false,
            };
            prop_assert!(
                same,
                "{config}: prepared differs from inlined\n  inlined:  {sql}\n            {inlined:?}\n  prepared: {prepared_sql} {params:?}\n            {prepared:?}"
            );
            coverage.borrow_mut().prepared_agreed += 1;
        }
        for ((config, _, _), got) in sessions.borrow().iter().zip(inlined_results) {
            let agrees = match (&expect, &got) {
                (Expect::Ok(want), Ok(got)) => want == got,
                (Expect::Err(classes), Err((class, _))) => classes.contains(class),
                _ => false,
            };
            prop_assert!(
                agrees,
                "{config}: {sql}\n  postgres rules: {expect:?}\n  engine:         {got:?}"
            );
            if let Err((class, _)) = got {
                coverage.borrow_mut().classes[class_index(class)] += 1;
            }
        }
        coverage.borrow_mut().kinds[kind_index(&stmt)] += 1;
        let debug = format!("{stmt:?}");
        if debug.contains("Float(") || debug.contains("Col(F)") || debug.contains("Update(F") {
            coverage.borrow_mut().float_statements += 1;
        }
        if debug.contains("Col(G)") || debug.contains("Update(G") {
            coverage.borrow_mut().numeric_statements += 1;
        }
        Ok(())
    });
    if let Err(failure) = result {
        panic!("{failure}");
    }
    coverage.into_inner()
}

/// Rejected statements as a share of all generated, at most. The seeded run
/// rejects 0.145 (204 of 1404); the ceiling leaves room for a generator
/// change but fails a run whose skips grow by more than half again.
const REJECT_SHARE_MAX: f64 = 0.25;

#[test]
fn number_types_match_the_postgres_rules() {
    let coverage = differential(CASES);
    let generated = CASES + coverage.rejected;
    let share = f64::from(coverage.rejected) / f64::from(generated);
    println!("differential coverage: {coverage:?}, reject share {share:.3}");
    // The prepared mode ran: most statements prepare (only all-untyped
    // parameter positions are refused at prepare, as in Postgres).
    assert!(
        coverage.prepared_agreed > coverage.prepare_refused,
        "{coverage:?}"
    );
    assert!(
        share <= REJECT_SHARE_MAX,
        "reject share {share:.3}: {coverage:?}"
    );
    // Every statement kind ran, and every error class came back agreed.
    assert!(coverage.kinds.iter().all(|&n| n > 0), "{coverage:?}");
    assert!(coverage.classes.iter().all(|&n| n > 0), "{coverage:?}");
    assert!(coverage.float_statements > 0, "{coverage:?}");
    assert!(coverage.numeric_statements > 0, "{coverage:?}");
}
