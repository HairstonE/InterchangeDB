//! Scalar function registry: `abs`, `mod` / `%`, `sign`, `power`, `greatest`,
//! `least`, `coalesce`, `nullif`, `length`, `lower`, `upper`, `concat` / `||`,
//! `repeat`, `substr`, `btrim` / `ltrim` / `rtrim`, `position`, and the float
//! ones DOOMbench calls: `pi`, `cos`, `sin`, `tan`, `floor`, `round`, and
//! `EXTRACT(EPOCH FROM x)`.
//!
//! ONE table ([`FUNCTIONS`]) holds, per function: its names, how many
//! arguments it takes, what kind of value each argument must be, its result
//! type rule, whether NULL in means NULL out, and its evaluator. Adding a
//! function (the float ones, once the float type exists) is one table entry
//! plus one evaluator, and a `FunctionId` variant at the END of the enum.
//!
//! The binder resolves a call by name ([`bind_call`]) and rejects an unknown
//! name, a wrong argument count or a wrong argument type there, naming the
//! function. `Expression::Function` carries only the id and the arguments;
//! its result type is recomputed from the argument types by [`result_type`].
//!
//! ## Errors
//!
//! Compiled closures are infallible, so a run-time error (integer overflow,
//! division by zero, a result string over [`STRING_CHARS_MAX`]) is parked with
//! `record_cast_fault`, the same cell CAST uses, and the closure yields NULL.
//! `ExecModel::execute` raises it after the statement, so it is never a silent
//! wrong value.
//!
//! ## Differences from Postgres (no float type yet)
//!
//! - `power` takes two integers and returns a BIGINT; Postgres returns a
//!   float. A negative exponent, or a result past the BIGINT range, is an
//!   error here.
//! - `sign` always returns INT (Postgres: float for integers, numeric for
//!   decimals); the printed value is the same.
//! - A text comparison (`greatest`, `least`, `nullif`) is bytewise, like
//!   Postgres in the C collation.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::common::{Error, Result};
use crate::sql::binder::{adopt, align_target, read_quoted_numbers};
use crate::sql::ir::cast::cast_value;
use crate::sql::ir::cast::Context;
use crate::sql::ir::expr::{expr_contains_correlated, BinaryOp, Expression};
use crate::types::decimal::{align_scales, div_i128_round_half_away};
use crate::types::{ColumnType, Decimal, Value};

/// Longest string a function may return, in characters. Equals the longest
/// VARCHAR column; `repeat('x', 2000000000)` fails against it before any
/// allocation.
pub const STRING_CHARS_MAX: usize = 65_535;

/// Most arguments one call may carry (Postgres' own limit is 100).
pub const FUNCTION_ARGS_MAX: usize = 100;

/// Which function an `Expression::Function` calls. The plan encoding depends
/// on variant order: append new ids at the END.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FunctionId {
    Abs,
    Mod,
    Sign,
    Power,
    Greatest,
    Least,
    Coalesce,
    Nullif,
    Length,
    Lower,
    Upper,
    Concat,
    ConcatOp,
    Repeat,
    // DB-22: the upstream screen view pads its rows.
    Rpad,
    Substr,
    Btrim,
    Ltrim,
    Rtrim,
    Position,
    Version,
    Now,
    NextValue,
    // DB-02: the float functions DOOMbench calls.
    Pi,
    Cos,
    Sin,
    Tan,
    Floor,
    Round,
    // DB-02: `EXTRACT(EPOCH FROM <timestamp>)`.
    ExtractEpoch,
}

/// What an argument must be. A NULL literal or a parameter has no static
/// type and passes every kind.
#[derive(Clone, Copy)]
enum Kind {
    /// Anything.
    Any,
    /// Anything with a text form (not BYTEA).
    Printable,
    Text,
    Integer,
    Numeric,
    /// An integer, a numeric or a float8.
    Number,
    Timestamp,
}

/// How the result type follows from the argument types.
#[derive(Clone, Copy)]
enum Returns {
    Int32,
    Int64,
    Text,
    Timestamp,
    /// The common type of all arguments (see [`unify`]).
    Unified,
    /// The first argument's type; the arguments must still unify.
    First,
    Float8,
    /// The unconstrained numeric.
    Numeric,
    /// numeric for a numeric argument, else float8: Postgres resolves
    /// `floor(int)` / `round(int)` to the float8 version.
    NumericOrFloat8,
}

type Evaluator = fn(&[Value]) -> Result<Value>;

pub struct FunctionDef {
    pub id: FunctionId,
    /// The first name is the display name; the rest are aliases.
    names: &'static [&'static str],
    args_min: usize,
    args_max: usize,
    /// Kind of argument `i` is `kinds[min(i, kinds.len() - 1)]`.
    kinds: &'static [Kind],
    returns: Returns,
    /// NULL in gives NULL out, without calling the evaluator.
    strict: bool,
    eval: Evaluator,
}

const fn def(
    id: FunctionId,
    names: &'static [&'static str],
    arity: (usize, usize),
    kinds: &'static [Kind],
    returns: Returns,
    strict: bool,
    eval: Evaluator,
) -> FunctionDef {
    FunctionDef {
        id,
        names,
        args_min: arity.0,
        args_max: arity.1,
        kinds,
        returns,
        strict,
        eval,
    }
}

use FunctionId as F;
use Kind::{Any, Integer, Number, Numeric, Printable, Text};

static FUNCTIONS: &[FunctionDef] = &[
    def(
        F::Abs,
        &["abs"],
        (1, 1),
        &[Numeric],
        Returns::Unified,
        true,
        eval_abs,
    ),
    def(
        F::Mod,
        &["mod"],
        (2, 2),
        &[Numeric],
        Returns::Unified,
        true,
        eval_mod,
    ),
    def(
        F::Sign,
        &["sign"],
        (1, 1),
        &[Numeric],
        Returns::Int32,
        true,
        eval_sign,
    ),
    def(
        F::Power,
        &["power", "pow"],
        (2, 2),
        &[Integer],
        Returns::Int64,
        true,
        eval_power,
    ),
    def(
        F::Greatest,
        &["greatest"],
        (1, FUNCTION_ARGS_MAX),
        &[Any],
        Returns::Unified,
        false,
        eval_greatest,
    ),
    def(
        F::Least,
        &["least"],
        (1, FUNCTION_ARGS_MAX),
        &[Any],
        Returns::Unified,
        false,
        eval_least,
    ),
    def(
        F::Coalesce,
        &["coalesce"],
        (1, FUNCTION_ARGS_MAX),
        &[Any],
        Returns::Unified,
        false,
        eval_coalesce,
    ),
    def(
        F::Nullif,
        &["nullif"],
        (2, 2),
        &[Any],
        Returns::First,
        false,
        eval_nullif,
    ),
    def(
        F::Length,
        &["length", "char_length"],
        (1, 1),
        &[Text],
        Returns::Int32,
        true,
        eval_length,
    ),
    def(
        F::Lower,
        &["lower"],
        (1, 1),
        &[Text],
        Returns::Text,
        true,
        eval_lower,
    ),
    def(
        F::Upper,
        &["upper"],
        (1, 1),
        &[Text],
        Returns::Text,
        true,
        eval_upper,
    ),
    def(
        F::Concat,
        &["concat"],
        (1, FUNCTION_ARGS_MAX),
        &[Printable],
        Returns::Text,
        false,
        eval_concat,
    ),
    def(
        F::ConcatOp,
        &["||"],
        (2, 2),
        &[Printable],
        Returns::Text,
        true,
        eval_concat_op,
    ),
    def(
        F::Repeat,
        &["repeat"],
        (2, 2),
        &[Text, Integer],
        Returns::Text,
        true,
        eval_repeat,
    ),
    def(
        F::Rpad,
        &["rpad"],
        (2, 3),
        &[Text, Integer, Text],
        Returns::Text,
        true,
        eval_rpad,
    ),
    def(
        F::Substr,
        &["substr", "substring"],
        (2, 3),
        &[Text, Integer],
        Returns::Text,
        true,
        eval_substr,
    ),
    def(
        F::Btrim,
        &["btrim", "trim"],
        (1, 2),
        &[Text],
        Returns::Text,
        true,
        eval_btrim,
    ),
    def(
        F::Ltrim,
        &["ltrim"],
        (1, 2),
        &[Text],
        Returns::Text,
        true,
        eval_ltrim,
    ),
    def(
        F::Rtrim,
        &["rtrim"],
        (1, 2),
        &[Text],
        Returns::Text,
        true,
        eval_rtrim,
    ),
    def(
        F::Position,
        &["position"],
        (2, 2),
        &[Text],
        Returns::Int32,
        true,
        eval_position,
    ),
    def(
        F::Version,
        &["version"],
        (0, 0),
        &[Any],
        Returns::Text,
        false,
        eval_version,
    ),
    def(
        F::Now,
        &["now"],
        (0, 0),
        &[Any],
        Returns::Timestamp,
        false,
        eval_now,
    ),
    // Not callable from SQL (no unquoted identifier is `?next_value`): the
    // binder puts it into an INSERT for each counter column the INSERT omits.
    // Arguments: table id, column index, column width in bytes (4 or 8).
    def(
        F::NextValue,
        &["?next_value"],
        (3, 3),
        &[Integer],
        Returns::Int64,
        false,
        eval_next_value,
    ),
    def(
        F::Pi,
        &["pi"],
        (0, 0),
        &[Any],
        Returns::Float8,
        false,
        eval_pi,
    ),
    def(
        F::Cos,
        &["cos"],
        (1, 1),
        &[Number],
        Returns::Float8,
        true,
        eval_cos,
    ),
    def(
        F::Sin,
        &["sin"],
        (1, 1),
        &[Number],
        Returns::Float8,
        true,
        eval_sin,
    ),
    def(
        F::Tan,
        &["tan"],
        (1, 1),
        &[Number],
        Returns::Float8,
        true,
        eval_tan,
    ),
    def(
        F::Floor,
        &["floor"],
        (1, 1),
        &[Number],
        Returns::NumericOrFloat8,
        true,
        eval_floor,
    ),
    // NOTE: `round(x, n)` is not built (DOOMbench calls only `round(x)`); for
    // a float8 it does not exist in Postgres either.
    def(
        F::Round,
        &["round"],
        (1, 1),
        &[Number],
        Returns::NumericOrFloat8,
        true,
        eval_round,
    ),
    // Not callable by name: the binder builds it from `EXTRACT(EPOCH FROM x)`.
    // Postgres 14+ returns numeric with 6 fraction digits (micro-seconds), so
    // `::int` rounds half away from zero and the arithmetic stays exact.
    def(
        F::ExtractEpoch,
        &["?extract_epoch"],
        (1, 1),
        &[Kind::Timestamp],
        Returns::Numeric,
        true,
        eval_extract_epoch,
    ),
];

/// The table entry for `id`. Every id has one (a unit test checks).
pub fn def_of(id: FunctionId) -> &'static FunctionDef {
    FUNCTIONS
        .iter()
        .find(|d| d.id == id)
        .expect("every FunctionId has a table entry")
}

impl FunctionDef {
    pub fn name(&self) -> &'static str {
        self.names[0]
    }
}

fn lookup(name: &str) -> Option<&'static FunctionDef> {
    FUNCTIONS
        .iter()
        .find(|d| d.names.iter().any(|n| n.eq_ignore_ascii_case(name)))
}

/// Bind `name(args)`: resolve the name, check the argument count and types
/// against the table, and build the expression. `column_types` types the
/// column references inside `args` (an outer column carries its own type).
pub fn bind_call(
    name: &str,
    args: Vec<Expression>,
    column_types: &[ColumnType],
) -> Result<Expression> {
    let Some(def) = lookup(name) else {
        return Err(Error::SqlParse(format!(
            "binder: function {name} does not exist"
        )));
    };
    let fail = |why: &str| Error::SqlParse(format!("binder: function {}: {why}", def.name()));
    let unified = matches!(def.returns, Returns::Unified);
    let mut args = args;
    if unified {
        let mut operands: Vec<&mut Expression> = args.iter_mut().collect();
        read_quoted_numbers(column_types, &mut operands)?;
    }
    // A quoted literal or a parameter beside typed arguments of a unifying
    // function (`COALESCE(a, '5')`, `COALESCE(a, $1)`) has no type of its own:
    // it takes the common type below (DB-01b, `cast::type_untyped`). Without a
    // typed argument a quoted literal stays text, as in Postgres.
    let untyped = |arg: &Expression| {
        matches!(
            arg,
            Expression::Literal(Value::Varchar(_)) | Expression::Parameter(_)
        )
    };
    let any_typed = args
        .iter()
        .any(|arg| !untyped(arg) && arg.column_type(column_types).is_some());
    let is_untyped = |arg: &Expression| unified && any_typed && untyped(arg);
    let mut types: Vec<Option<ColumnType>> = args
        .iter()
        .map(|arg| match is_untyped(arg) {
            true => None,
            false => arg.column_type(column_types),
        })
        .collect();
    // A correlated expression whose type is unknown must not be cast to a type
    // derived from the other arguments (that would convert it wrongly).
    for (arg, ty) in args.iter().zip(&types) {
        if ty.is_none() && expr_contains_correlated(arg) {
            return Err(fail("an argument from an outer query has no known type"));
        }
    }
    // Only a value that arrives later may have no type (a NULL literal, a
    // parameter, a subquery result). A COMPUTED argument with no type is an
    // invalid expression (a CASE over two decimal scales, arithmetic over an
    // outer column): casting it to a type taken from the other arguments
    // would hide that and round it, so refuse it.
    for (arg, ty) in args.iter().zip(&types) {
        let arrives_later = matches!(
            arg,
            Expression::Literal(_)
                | Expression::Parameter(_)
                | Expression::TypedParameter { .. }
                | Expression::SubqueryResult(_)
        );
        if ty.is_none() && !arrives_later {
            return Err(fail(
                "an argument has no known type (mismatched operand types?); add a CAST",
            ));
        }
    }
    if unified {
        // An integer literal takes the type of the typed arguments when the
        // value fits, as it does beside an operator.
        let anchor = args
            .iter()
            .zip(&types)
            .find(|(a, ty)| {
                ty.is_some() && !matches!(a, Expression::Literal(Value::Int32(_) | Value::Int64(_)))
            })
            .and_then(|(_, ty)| *ty);
        if let Some(target) = align_target(BinaryOp::Add, anchor) {
            for (arg, ty) in args.iter_mut().zip(types.iter_mut()) {
                if let Expression::Literal(v @ (Value::Int32(_) | Value::Int64(_))) = arg {
                    if let Some(coerced) = v.coerce_exact(&target) {
                        *arg = Expression::Literal(coerced);
                        *ty = Some(target);
                    }
                }
            }
        }
    }
    let result = result_type(def, &types).map_err(|why| fail(&why))?;
    // Only argument types known now make the result type; an argument with no
    // type (a parameter, a subquery) is cast to it, and so is every argument
    // of another type, HERE, so the value a call returns has exactly the bound
    // type at run time, also when another argument is NULL, and a CHAR and a
    // VARCHAR become one text type. A cast of NULL is NULL. A quoted literal
    // or a parameter takes the type through `adopt` instead, which converts
    // exactly or fails rather than rounding as a cast does.
    let Some(to) = result.filter(|_| unified) else {
        if unified && matches!(def.kinds[0], Kind::Numeric) {
            return Err(fail("no argument has a known type; add a CAST"));
        }
        return Ok(Expression::Function { id: def.id, args });
    };
    let args = args
        .into_iter()
        .zip(&types)
        .map(|(arg, ty)| match ty {
            _ if is_untyped(&arg) => adopt(arg, to, Context::Unify),
            Some(ty) if *ty == to => Ok(arg),
            _ => Ok(Expression::Cast {
                input: Box::new(arg),
                to,
            }),
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Expression::Function { id: def.id, args })
}

fn kind_accepts(kind: Kind, ty: &ColumnType) -> bool {
    match kind {
        Kind::Any => true,
        Kind::Printable => !matches!(ty, ColumnType::Bytes(_)),
        Kind::Text => matches!(ty, ColumnType::Varchar(_) | ColumnType::Char(_)),
        Kind::Timestamp => matches!(ty, ColumnType::Timestamp),
        Kind::Integer => matches!(ty, ColumnType::Int32 | ColumnType::Int64),
        Kind::Numeric => matches!(
            ty,
            ColumnType::Int32
                | ColumnType::Int64
                | ColumnType::Decimal { .. }
                | ColumnType::Numeric
        ),
        Kind::Number => matches!(
            ty,
            ColumnType::Int32
                | ColumnType::Int64
                | ColumnType::Decimal { .. }
                | ColumnType::Float8
                | ColumnType::Numeric
        ),
    }
}

/// The result type of a call over `types` (`None` = no static type: a NULL
/// literal or parameter), or why the call is not valid.
pub fn result_type(
    def: &FunctionDef,
    types: &[Option<ColumnType>],
) -> std::result::Result<Option<ColumnType>, String> {
    let n = types.len();
    if n < def.args_min || n > def.args_max {
        return Err(format!(
            "takes {} to {} arguments, got {n}",
            def.args_min, def.args_max
        ));
    }
    for (i, ty) in types.iter().enumerate() {
        let kind = def.kinds[i.min(def.kinds.len() - 1)];
        if let Some(ty) = ty {
            if !kind_accepts(kind, ty) {
                return Err(format!("argument {} cannot be {ty:?}", i + 1));
            }
        }
    }
    // `||` is text-only unless one side is text, as in Postgres (`1 || 2`
    // has no operator).
    if def.id == FunctionId::ConcatOp
        && types
            .iter()
            .all(|t| matches!(t, Some(t) if !kind_accepts(Kind::Text, t)))
    {
        return Err("needs a text operand".into());
    }
    // Only these results need the arguments to share one type (`repeat`,
    // `concat`, `position` take unrelated arguments).
    let mut common: Option<ColumnType> = None;
    let must_unify = matches!(def.returns, Returns::Unified | Returns::First);
    for ty in types.iter().flatten().filter(|_| must_unify) {
        common = Some(match common {
            None => *ty,
            Some(c) => {
                unify(c, *ty).ok_or_else(|| format!("types {c:?} and {ty:?} cannot be matched"))?
            }
        });
    }
    Ok(match def.returns {
        Returns::Int32 => Some(ColumnType::Int32),
        Returns::Int64 => Some(ColumnType::Int64),
        Returns::Text => Some(ColumnType::Varchar(u16::MAX)),
        Returns::Timestamp => Some(ColumnType::Timestamp),
        // Text is the unbounded type, never one argument's declared length:
        // a cast to a shorter length would cut a longer value.
        Returns::Unified => match common {
            Some(ColumnType::Varchar(_) | ColumnType::Char(_)) => {
                Some(ColumnType::Varchar(u16::MAX))
            }
            other => other,
        },
        Returns::First => types[0],
        Returns::Float8 => Some(ColumnType::Float8),
        Returns::Numeric => Some(ColumnType::Numeric),
        Returns::NumericOrFloat8 => types[0].map(|ty| match ty {
            ColumnType::Decimal { .. } | ColumnType::Numeric => decimal_type(0),
            _ => ColumnType::Float8,
        }),
    })
}

/// The type two values of types `a` and `b` meet in: integers widen to
/// BIGINT, integers and decimals to a decimal of the larger scale, text to
/// VARCHAR; other types only match themselves.
pub(crate) fn unify(a: ColumnType, b: ColumnType) -> Option<ColumnType> {
    use ColumnType::*;
    match (a, b) {
        (x, y) if x == y => Some(x),
        (Int32 | Int64, Int32 | Int64) => Some(Int64),
        (Int32 | Int64, Decimal { scale, .. }) | (Decimal { scale, .. }, Int32 | Int64) => {
            Some(decimal_type(scale))
        }
        (Decimal { scale: s1, .. }, Decimal { scale: s2, .. }) => Some(decimal_type(s1.max(s2))),
        // float8 tops the number order (DB-01a), then the unconstrained
        // numeric (DB-04), whose values keep their scales.
        (Float8, Int32 | Int64 | Decimal { .. } | Numeric)
        | (Int32 | Int64 | Decimal { .. } | Numeric, Float8) => Some(Float8),
        (Numeric, Int32 | Int64 | Decimal { .. }) | (Int32 | Int64 | Decimal { .. }, Numeric) => {
            Some(Numeric)
        }
        (Varchar(x) | Char(x), Varchar(y) | Char(y)) => Some(Varchar(x.max(y))),
        _ => None,
    }
}

fn decimal_type(scale: u8) -> ColumnType {
    ColumnType::Decimal {
        precision: Decimal::MAX_PRECISION,
        scale,
    }
}

/// Run a function over evaluated arguments.
pub fn call(def: &FunctionDef, args: &[Value]) -> Result<Value> {
    debug_assert!((def.args_min..=def.args_max).contains(&args.len()));
    if def.strict && args.iter().any(|a| matches!(a, Value::Null)) {
        return Ok(Value::Null);
    }
    let result = (def.eval)(args)?;
    // Positive space: every function's string result is within the limit.
    if let Value::Varchar(s) = &result {
        // Bytes bound the characters from above, so the count runs only for
        // a long string.
        if s.len() > STRING_CHARS_MAX && s.chars().count() > STRING_CHARS_MAX {
            return Err(too_long(def.name()));
        }
    }
    Ok(result)
}

fn too_long(name: &str) -> Error {
    Error::SqlParse(format!(
        "function {name}: result is longer than {STRING_CHARS_MAX} characters"
    ))
}

pub(crate) fn out_of_range(type_name: &str) -> Error {
    Error::NumericOverflow(format!("{type_name} out of range"))
}

pub(crate) fn division_by_zero() -> Error {
    Error::DecimalArithmetic("division by zero".into())
}

/// An argument the static check did not catch (a parameter of the wrong type).
fn bad_argument(name: &str, value: &Value) -> Error {
    Error::SqlParse(format!(
        "function {name}: argument of type {:?} is not allowed",
        value.type_of()
    ))
}

/// The text of a value; a CHAR loses its padding, as in a Postgres cast to
/// text.
fn text_of<'a>(value: &'a Value) -> Result<Cow<'a, str>> {
    match value {
        Value::Varchar(s) => Ok(Cow::Borrowed(s)),
        Value::Char(s) => Ok(Cow::Borrowed(s.trim_end_matches(' '))),
        other => match cast_value(other.clone(), &ColumnType::Varchar(u16::MAX))? {
            Value::Varchar(s) => Ok(Cow::Owned(s)),
            _ => Err(Error::Internal("cast to VARCHAR gave a non-string".into())),
        },
    }
}

fn integer_of(name: &str, value: &Value) -> Result<i64> {
    match value {
        Value::Int32(n) => Ok(i64::from(*n)),
        Value::Int64(n) => Ok(*n),
        other => Err(bad_argument(name, other)),
    }
}

fn text_value(s: String) -> Result<Value> {
    Ok(Value::Varchar(s))
}

// ---- numeric ---------------------------------------------------------------

fn eval_abs(args: &[Value]) -> Result<Value> {
    match &args[0] {
        Value::Int32(n) => n
            .checked_abs()
            .map(Value::Int32)
            .ok_or_else(|| out_of_range("integer")),
        Value::Int64(n) => n
            .checked_abs()
            .map(Value::Int64)
            .ok_or_else(|| out_of_range("bigint")),
        Value::Decimal(d) => d
            .mantissa()
            .checked_abs()
            .map(|m| Value::Decimal(Decimal::from_i64_with_scale(m, d.scale())))
            .ok_or_else(|| out_of_range("numeric")),
        other => Err(bad_argument("abs", other)),
    }
}

fn eval_sign(args: &[Value]) -> Result<Value> {
    match &args[0] {
        Value::Int32(n) => Ok(Value::Int32(n.signum())),
        Value::Int64(n) => Ok(Value::Int32(n.signum() as i32)),
        Value::Decimal(d) => Ok(Value::Int32(d.mantissa().signum() as i32)),
        other => Err(bad_argument("sign", other)),
    }
}

fn eval_mod(args: &[Value]) -> Result<Value> {
    match (&args[0], &args[1]) {
        (Value::Int32(a), Value::Int32(b)) if *b != 0 => {
            // `MIN % -1` overflows in hardware; the answer is 0.
            Ok(Value::Int32(a.checked_rem(*b).unwrap_or(0)))
        }
        (Value::Int64(a), Value::Int64(b)) if *b != 0 => {
            Ok(Value::Int64(a.checked_rem(*b).unwrap_or(0)))
        }
        (Value::Decimal(a), Value::Decimal(b)) if b.mantissa() != 0 => {
            // One constrained type shares a scale (the binder casts both);
            // an unconstrained numeric's values are aligned here (DB-04).
            let (a, b) = align_scales(a, b)?;
            let m = a.mantissa().checked_rem(b.mantissa()).unwrap_or(0);
            Ok(Value::Decimal(Decimal::from_i64_with_scale(m, a.scale())))
        }
        (Value::Int32(_), Value::Int32(_))
        | (Value::Int64(_), Value::Int64(_))
        | (Value::Decimal(_), Value::Decimal(_)) => Err(division_by_zero()),
        (other, _) => Err(bad_argument("mod", other)),
    }
}

fn eval_power(args: &[Value]) -> Result<Value> {
    let base = integer_of("power", &args[0])?;
    let exponent = integer_of("power", &args[1])?;
    if exponent < 0 {
        return Err(Error::SqlParse(
            "function power: a negative exponent needs the float type, which does not exist yet"
                .into(),
        ));
    }
    // 0, 1 and -1 stay small for any exponent; every other base overflows a
    // BIGINT before the exponent reaches 64, so the loop inside `checked_pow`
    // is short.
    let result = match base {
        0 => i64::from(exponent == 0),
        1 => 1,
        -1 => {
            if exponent % 2 == 0 {
                1
            } else {
                -1
            }
        }
        _ => u32::try_from(exponent)
            .ok()
            .and_then(|e| base.checked_pow(e))
            .ok_or_else(|| out_of_range("bigint"))?,
    };
    Ok(Value::Int64(result))
}

fn extreme(args: &[Value], keep: std::cmp::Ordering, name: &str) -> Result<Value> {
    let mut best: Option<&Value> = None;
    for v in args.iter().filter(|v| !matches!(v, Value::Null)) {
        best = match best {
            None => Some(v),
            Some(b) => match v.compare_sql(b) {
                Some(order) if order == keep => Some(v),
                Some(_) => Some(b),
                None => return Err(bad_argument(name, v)),
            },
        };
    }
    Ok(best.cloned().unwrap_or(Value::Null))
}

fn eval_greatest(args: &[Value]) -> Result<Value> {
    extreme(args, std::cmp::Ordering::Greater, "greatest")
}

fn eval_least(args: &[Value]) -> Result<Value> {
    extreme(args, std::cmp::Ordering::Less, "least")
}

fn eval_coalesce(args: &[Value]) -> Result<Value> {
    // `Expression::compile` stops at the first non-NULL argument before
    // calling this; the table entry serves the other callers.
    Ok(args
        .iter()
        .find(|v| !matches!(v, Value::Null))
        .cloned()
        .unwrap_or(Value::Null))
}

fn eval_nullif(args: &[Value]) -> Result<Value> {
    Ok(match args[0].compare_sql(&args[1]) {
        Some(std::cmp::Ordering::Equal) => Value::Null,
        _ => args[0].clone(),
    })
}

// ---- text ------------------------------------------------------------------

fn eval_length(args: &[Value]) -> Result<Value> {
    let n = text_of(&args[0])?.chars().count();
    i32::try_from(n)
        .map(Value::Int32)
        .map_err(|_| out_of_range("integer"))
}

fn eval_lower(args: &[Value]) -> Result<Value> {
    text_value(text_of(&args[0])?.to_lowercase())
}

fn eval_upper(args: &[Value]) -> Result<Value> {
    text_value(text_of(&args[0])?.to_uppercase())
}

/// `concat(...)` skips NULLs; `a || b` is strict (the table's `strict` flag
/// returns NULL before this runs).
fn eval_concat(args: &[Value]) -> Result<Value> {
    concat_values(args, true)
}

fn eval_concat_op(args: &[Value]) -> Result<Value> {
    concat_values(args, false)
}

/// Postgres renders a boolean as `t` / `f` in `concat()` (its output
/// function) but as `true` / `false` in `a || b` (a cast to text).
fn concat_values(args: &[Value], boolean_short: bool) -> Result<Value> {
    let mut out = String::new();
    for v in args.iter().filter(|v| !matches!(v, Value::Null)) {
        match v {
            Value::Boolean(b) if boolean_short => out.push(if *b { 't' } else { 'f' }),
            _ => out.push_str(&text_of(v)?),
        }
        // Stop growing early: no argument list can make a result bigger than
        // the limit useful.
        if out.len() > 4 * STRING_CHARS_MAX {
            return Err(too_long("concat"));
        }
    }
    text_value(out)
}

fn eval_repeat(args: &[Value]) -> Result<Value> {
    let text = text_of(&args[0])?;
    let count = integer_of("repeat", &args[1])?;
    // Postgres: a count below 1 gives the empty string.
    if count < 1 {
        return text_value(String::new());
    }
    // Check the size before allocating anything.
    let chars = text.chars().count() as u128;
    if chars * count as u128 > STRING_CHARS_MAX as u128 {
        return Err(too_long("repeat"));
    }
    text_value(text.repeat(count as usize))
}

/// `rpad(text, length [, fill])`, as Postgres: pad on the right with `fill`
/// (a space by default), repeated and cut, to `length` characters; a longer
/// text is cut to `length`; a length below 1 gives the empty string; an empty
/// `fill` leaves a shorter text as it is.
fn eval_rpad(args: &[Value]) -> Result<Value> {
    let text = text_of(&args[0])?;
    let length = integer_of("rpad", &args[1])?;
    let fill = match args.get(2) {
        Some(f) => text_of(f)?,
        None => " ".into(),
    };
    if length < 1 {
        return text_value(String::new());
    }
    // Check the size before allocating anything.
    if length as u128 > STRING_CHARS_MAX as u128 {
        return Err(too_long("rpad"));
    }
    let length = length as usize;
    let mut out: String = text.chars().take(length).collect();
    let missing = length - out.chars().count();
    out.extend(
        fill.chars()
            .cycle()
            .take(if fill.is_empty() { 0 } else { missing }),
    );
    text_value(out)
}

/// `substr(text, start [, count])`, 1-based; positions before 1 use up the
/// count, as in Postgres.
fn eval_substr(args: &[Value]) -> Result<Value> {
    let text = text_of(&args[0])?;
    let start = i128::from(integer_of("substr", &args[1])?);
    let count = match args.get(2) {
        Some(c) => {
            let c = integer_of("substr", c)?;
            if c < 0 {
                return Err(Error::SqlParse(
                    "negative substring length not allowed".into(),
                ));
            }
            Some(i128::from(c))
        }
        None => None,
    };
    let first = start.max(1);
    let end = count.map(|c| start + c); // exclusive
    let skip = usize::try_from(first - 1).unwrap_or(usize::MAX);
    let take = match end {
        Some(e) => usize::try_from((e - first).max(0)).unwrap_or(usize::MAX),
        None => usize::MAX,
    };
    text_value(text.chars().skip(skip).take(take).collect())
}

fn trim_set<'a>(args: &'a [Value]) -> Result<Cow<'a, str>> {
    match args.get(1) {
        Some(set) => text_of(set),
        None => Ok(Cow::Borrowed(" ")),
    }
}

fn eval_btrim(args: &[Value]) -> Result<Value> {
    let (text, set) = (text_of(&args[0])?, trim_set(args)?);
    text_value(text.trim_matches(|c| set.contains(c)).to_string())
}

fn eval_ltrim(args: &[Value]) -> Result<Value> {
    let (text, set) = (text_of(&args[0])?, trim_set(args)?);
    text_value(text.trim_start_matches(|c| set.contains(c)).to_string())
}

fn eval_rtrim(args: &[Value]) -> Result<Value> {
    let (text, set) = (text_of(&args[0])?, trim_set(args)?);
    text_value(text.trim_end_matches(|c| set.contains(c)).to_string())
}

/// `position(sub IN text)`: the 1-based character index of the first match,
/// 0 when absent, 1 for an empty `sub`.
fn eval_position(args: &[Value]) -> Result<Value> {
    let (sub, text) = (text_of(&args[0])?, text_of(&args[1])?);
    let index = match text.find(sub.as_ref()) {
        Some(byte) => text[..byte].chars().count() + 1,
        None => 0,
    };
    i32::try_from(index)
        .map(Value::Int32)
        .map_err(|_| out_of_range("integer"))
}

// ---- float (DB-02) -----------------------------------------------------------

fn float_of(name: &str, value: &Value) -> Result<f64> {
    match value {
        Value::Float8(_) | Value::Int32(_) | Value::Int64(_) | Value::Decimal(_) => {
            Ok(value.as_f64().expect("a number"))
        }
        other => Err(bad_argument(name, other)),
    }
}

fn float_value(f: f64) -> Result<Value> {
    Ok(Value::Float8(crate::types::Float8(f)))
}

fn eval_pi(_args: &[Value]) -> Result<Value> {
    float_value(std::f64::consts::PI)
}

/// Postgres' `dcos` / `dsin` / `dtan`: NaN gives NaN, an infinite input is
/// `input is out of range`.
fn trigonometric(name: &str, value: &Value, f: fn(f64) -> f64) -> Result<Value> {
    let x = float_of(name, value)?;
    if x.is_infinite() {
        return Err(Error::NumericOverflow("input is out of range".into()));
    }
    float_value(f(x))
}

fn eval_cos(args: &[Value]) -> Result<Value> {
    trigonometric("cos", &args[0], f64::cos)
}

fn eval_sin(args: &[Value]) -> Result<Value> {
    trigonometric("sin", &args[0], f64::sin)
}

fn eval_tan(args: &[Value]) -> Result<Value> {
    trigonometric("tan", &args[0], f64::tan)
}

/// `floor`: a numeric keeps numeric (scale 0, toward minus infinity); any
/// other number is float8.
fn eval_floor(args: &[Value]) -> Result<Value> {
    match &args[0] {
        Value::Decimal(d) => {
            let unit = 10i64.pow(u32::from(d.scale()));
            Ok(Value::Decimal(Decimal::from_i64_with_scale(
                d.mantissa().div_euclid(unit),
                0,
            )))
        }
        other => float_value(float_of("floor", other)?.floor()),
    }
}

/// `round`: a numeric rounds half away from zero (Postgres `numeric_round`),
/// a float8 half to even (`rint`).
fn eval_round(args: &[Value]) -> Result<Value> {
    match &args[0] {
        Value::Decimal(d) => {
            let unit = 10i128.pow(u32::from(d.scale()));
            let whole = div_i128_round_half_away(i128::from(d.mantissa()), unit);
            let whole = i64::try_from(whole).expect("|rounded| <= |mantissa| + 1 fits i64");
            Ok(Value::Decimal(Decimal::from_i64_with_scale(whole, 0)))
        }
        other => float_value(float_of("round", other)?.round_ties_even()),
    }
}

/// What a driver shows after connecting (`SELECT version()`).
fn eval_version(_args: &[Value]) -> Result<Value> {
    text_value(concat!("InterchangeDB ", env!("CARGO_PKG_VERSION")).to_string())
}

thread_local! {
    static TRANSACTION_START_MICROS: std::cell::Cell<Option<i64>> =
        const { std::cell::Cell::new(None) };
}

/// The session sets the start time of the running statement's transaction
/// (microseconds since the Unix epoch, UTC) before it runs the statement.
pub fn set_transaction_start_micros(micros: i64) {
    TRANSACTION_START_MICROS.with(|cell| cell.set(Some(micros)));
}

/// `now()`: the start time of the current transaction, the same value for
/// every call in it (Postgres).
// NOTE: Postgres returns timestamptz; this engine has only TIMESTAMP (UTC
// microseconds), so `now()` returns TIMESTAMP.
fn eval_extract_epoch(args: &[Value]) -> Result<Value> {
    let Value::Timestamp(micros) = args[0] else {
        return Err(Error::Internal(format!(
            "?extract_epoch: bad argument {:?}",
            args[0]
        )));
    };
    Ok(Value::Decimal(Decimal::from_i64_with_scale(micros, 6)))
}

fn eval_now(_args: &[Value]) -> Result<Value> {
    let micros = TRANSACTION_START_MICROS
        .with(|cell| cell.get())
        .ok_or_else(|| Error::Internal("now() ran outside a statement".into()))?;
    Ok(Value::Timestamp(micros))
}

/// Where `?next_value` takes counter values from; the session sets it before
/// each statement (it holds the catalog).
pub type CounterSource = std::rc::Rc<dyn Fn(u32, usize) -> Result<i64>>;

thread_local! {
    static COUNTER_SOURCE: std::cell::RefCell<Option<CounterSource>> =
        const { std::cell::RefCell::new(None) };
}

pub fn set_counter_source(source: CounterSource) {
    COUNTER_SOURCE.with(|cell| *cell.borrow_mut() = Some(source));
}

fn eval_next_value(args: &[Value]) -> Result<Value> {
    let int = |v: &Value| match v {
        Value::Int32(n) => Ok(i64::from(*n)),
        Value::Int64(n) => Ok(*n),
        other => Err(Error::Internal(format!(
            "?next_value: bad argument {other:?}"
        ))),
    };
    let [table_id, column, width] = args else {
        return Err(Error::Internal("?next_value takes 3 arguments".into()));
    };
    let (table_id, column, width) = (int(table_id)?, int(column)?, int(width)?);
    let source = COUNTER_SOURCE
        .with(|cell| cell.borrow().clone())
        .ok_or_else(|| Error::Internal("?next_value ran outside a statement".into()))?;
    let value = source(
        u32::try_from(table_id).map_err(|_| Error::Internal("bad table id".into()))?,
        usize::try_from(column).map_err(|_| Error::Internal("bad column index".into()))?,
    )?;
    if width == 4 {
        return i32::try_from(value)
            .map(Value::Int32)
            .map_err(|_| Error::NumericOverflow("integer out of range".into()));
    }
    Ok(Value::Int64(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_id_has_one_entry_and_names_are_unique() {
        for d in FUNCTIONS {
            assert_eq!(
                FUNCTIONS.iter().filter(|o| o.id == d.id).count(),
                1,
                "{:?} listed twice",
                d.id
            );
            for name in d.names {
                let hits = FUNCTIONS.iter().filter(|o| o.names.contains(name)).count();
                assert_eq!(hits, 1, "name {name} in two entries");
            }
            assert!(d.args_min <= d.args_max && d.args_max <= FUNCTION_ARGS_MAX);
            assert!(!d.kinds.is_empty());
        }
    }

    #[test]
    fn repeat_checks_size_before_allocating() {
        let args = [Value::Varchar("x".into()), Value::Int64(2_000_000_000)];
        let err = call(def_of(FunctionId::Repeat), &args).unwrap_err();
        assert!(err.to_string().contains("65535"), "{err}");
    }

    #[test]
    fn power_edges() {
        let p = |a, b| {
            call(
                def_of(FunctionId::Power),
                &[Value::Int64(a), Value::Int64(b)],
            )
        };
        assert_eq!(p(2, 62).unwrap(), Value::Int64(1 << 62));
        assert!(p(2, 63).is_err());
        assert_eq!(p(-1, i64::MAX).unwrap(), Value::Int64(-1));
        assert_eq!(p(0, 0).unwrap(), Value::Int64(1));
        assert!(p(3, i64::MAX).is_err());
        assert!(p(2, -1).is_err());
    }

    /// Values read from Postgres 18: `round(float8)` rounds half to even,
    /// `round(numeric)` half away from zero; `floor` of a numeric stays
    /// numeric, of an integer is float8; cos of an infinity is an error.
    #[test]
    fn float_functions_match_postgres() {
        let f = |x: f64| Value::Float8(crate::types::Float8(x));
        let dec = |m: i64, s: u8| Value::Decimal(Decimal::from_i64_with_scale(m, s));
        let run = |id, arg: Value| call(def_of(id), &[arg]);
        for (x, rounded) in [
            (2.5, 2.0),
            (3.5, 4.0),
            (-2.5, -2.0),
            (0.5, 0.0),
            (-0.4, -0.0),
        ] {
            let Value::Float8(got) = run(FunctionId::Round, f(x)).unwrap() else {
                panic!()
            };
            assert_eq!(got.0.to_bits(), f64::to_bits(rounded), "round({x})");
        }
        assert_eq!(run(FunctionId::Round, dec(25, 1)).unwrap(), dec(3, 0));
        assert_eq!(run(FunctionId::Round, dec(-25, 1)).unwrap(), dec(-3, 0));
        assert_eq!(run(FunctionId::Floor, dec(-55, 1)).unwrap(), dec(-6, 0));
        assert_eq!(run(FunctionId::Floor, Value::Int32(7)).unwrap(), f(7.0));
        assert_eq!(run(FunctionId::Floor, f(-2.5)).unwrap(), f(-3.0));
        assert_eq!(run(FunctionId::Cos, Value::Int32(0)).unwrap(), f(1.0));
        assert!(run(FunctionId::Cos, f(f64::INFINITY)).is_err());
        assert_eq!(run(FunctionId::Sin, f(f64::NAN)).unwrap(), f(f64::NAN));
        assert_eq!(
            call(def_of(FunctionId::Pi), &[]).unwrap(),
            f(std::f64::consts::PI)
        );
        let types = [Some(ColumnType::Int32)];
        assert_eq!(
            result_type(def_of(FunctionId::Round), &types).unwrap(),
            Some(ColumnType::Float8)
        );
        assert!(result_type(def_of(FunctionId::Round), &[types[0], types[0]]).is_err());
        assert!(result_type(def_of(FunctionId::Abs), &[Some(ColumnType::Float8)]).is_err());
    }
}
