//! Aggregates that were moved out of a subquery into the query they belong to.
//!
//! `(SELECT name FROM u WHERE u.id = max(p.uid))` becomes `lifted(max(p.uid), (SELECT name FROM u
//! WHERE u.id = "1"))`: a function that gives its last argument, in which the values of the others
//! can be used as columns. No name in a statement starts like that of the function and columns.

use xdb_parser::{ColumnRef, Expr, FunctionExpr, Name, QuoteStyle, Span};

use super::{EvalScope, ScopeColumn};
use crate::errors::SqlResult;
use crate::shared_str::SharedStr;
use xdb_core::{Affinity, SqlValue};

const FUNCTION: &str = "\0lifted";

fn name(name: String, span: Span) -> Name {
    Name {
        span,
        name,
        quote: QuoteStyle::None,
    }
}

fn column_name(call: Span) -> String {
    format!("\0{}", call.start)
}

/// Stands for the value of the aggregate that was at `call`.
pub(crate) fn lifted_column(call: Span) -> Expr {
    Expr::Column(ColumnRef {
        span: call,
        schema: None,
        table: None,
        column: name(column_name(call), call),
    })
}

/// `expr`, in which [`lifted_column`]s stand for the values of `calls`.
pub(crate) fn with_lifted(calls: Vec<Expr>, expr: Expr) -> Expr {
    let span = expr.span();
    let mut args = calls;
    args.push(expr);
    Expr::Function(Box::new(FunctionExpr {
        span,
        name: name(FUNCTION.to_string(), span),
        quantifier: None,
        star: false,
        args,
        order_by: None,
        filter: None,
        over: None,
    }))
}

/// The aggregates and the expression that uses them, if that is what `f` is.
#[inline]
pub(crate) fn lifted_parts(f: &FunctionExpr) -> Option<(&[Expr], &Expr)> {
    if f.name.name != FUNCTION {
        return None;
    }
    let (expr, calls) = f.args.split_last()?;
    Some((calls, expr))
}

/// Calls `run` with scopes that have the values of `calls`, which `value` finds out. They are next
/// to last: the last one is still the row of the query itself.
#[inline(never)]
pub(crate) fn with_values_of<T>(
    calls: &[Expr],
    scopes: &[EvalScope<'_>],
    mut value: impl FnMut(&Expr) -> SqlResult<(SqlValue, bool)>,
    run: impl FnOnce(&[EvalScope<'_>]) -> SqlResult<T>,
) -> SqlResult<T> {
    let mut columns = Vec::with_capacity(calls.len() * 2);
    let mut values = Vec::with_capacity(calls.len() * 2);
    for call in calls {
        let (v, is_json) = value(call)?;
        let kind = if is_json {
            SqlValue::text("array")
        } else {
            SqlValue::Null
        };
        for (name, value, holds_json) in [
            (column_name(call.span()), v, true),
            ("\0type".to_string(), kind, false),
        ] {
            columns.push(ScopeColumn {
                table: None,
                name: name.into(),
                affinity: Affinity::None,
                collation: SharedStr::EMPTY,
                is_rowid_alias: false,
                holds_json,
            });
            values.push(value);
        }
    }
    let mut all = scopes.to_vec();
    let at = all.len().saturating_sub(1);
    all.insert(at, EvalScope::simple(&columns, &values));
    run(&all)
}
