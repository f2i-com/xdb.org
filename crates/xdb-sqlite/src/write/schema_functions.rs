//! Rules for the functions that `CHECK` constraints, generated columns and indexes call.
//!
//! They are checked when a statement defines them, but not when a file is opened: it may have been
//! written with functions that are not there now.

use xdb_parser::{expr_children, Expr, FunctionExpr, TableDefinition};
use xdb_sql::FunctionRegistry;

use crate::errors::{SqliteError, SqliteResult};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    IndexExpression,
    PartialIndex,
    Generated,
    Check,
}

impl Place {
    const fn text(self) -> &'static str {
        match self {
            Self::IndexExpression => "index expressions",
            Self::PartialIndex => "partial index WHERE clauses",
            Self::Generated => "generated columns",
            Self::Check => "CHECK constraints",
        }
    }
}

/// Check all functions in `expr`: that they exist, are neither aggregates nor windows, and give
/// the same result every time where that matters.
pub(super) fn check(expr: &Expr, place: Place, functions: &FunctionRegistry) -> SqliteResult<()> {
    check_all(expr, place, functions, false)
}

/// [`check`] the `CHECK` constraints and generated columns of a table.
pub(super) fn check_table(def: &TableDefinition, functions: &FunctionRegistry) -> SqliteResult<()> {
    check_columns(def, functions, false)
}

/// The same for a table that `ALTER TABLE` adds a column to. As in SQLite, functions that do not
/// exist are only noticed when they are called.
pub(super) fn check_altered_table(
    def: &TableDefinition,
    functions: &FunctionRegistry,
) -> SqliteResult<()> {
    check_columns(def, functions, true)
}

fn check_columns(
    def: &TableDefinition,
    functions: &FunctionRegistry,
    unknown_allowed: bool,
) -> SqliteResult<()> {
    for constraint in &def.checks {
        check_all(&constraint.expr, Place::Check, functions, unknown_allowed)?;
    }
    for expr in def.columns.iter().filter_map(|c| c.generated.as_ref()) {
        check_all(expr, Place::Generated, functions, unknown_allowed)?;
    }
    Ok(())
}

fn check_all(
    expr: &Expr,
    place: Place,
    functions: &FunctionRegistry,
    unknown_allowed: bool,
) -> SqliteResult<()> {
    let is_volatile = match expr {
        Expr::CurrentTime { .. } => true,
        Expr::Function(f) => {
            let (name, arity) = (f.name.name.as_str(), f.args.len());
            if !unknown_allowed {
                functions
                    .validate_function_call(name, arity, f.star, false)
                    .map_err(|e| SqliteError::Sql(e.to_string()))?;
            }
            if functions.is_aggregate(name, arity, f.star) {
                return Err(misuse(f));
            }
            is_volatile(f, place)
        }
        _ => false,
    };
    if is_volatile && place != Place::Check {
        return Err(SqliteError::Sql(format!(
            "non-deterministic functions prohibited in {}",
            place.text()
        )));
    }
    expr_children(expr)
        .into_iter()
        .try_for_each(|part| check_all(part, place, functions, unknown_allowed))
}

fn misuse(f: &FunctionExpr) -> SqliteError {
    SqliteError::Sql(format!("misuse of aggregate function {}()", f.name.name))
}

fn is_volatile(f: &FunctionExpr, place: Place) -> bool {
    let is = |names: &[&str]| names.iter().any(|n| f.name.name.eq_ignore_ascii_case(n));
    if is(&[
        "random",
        "randomblob",
        "changes",
        "total_changes",
        "last_insert_rowid",
        "sqlite_version",
        "sqlite_source_id",
    ]) {
        return true;
    }
    // Whether a date depends on the current time is known for some arguments only. The rest, and
    // all in generated columns, are checked when they are evaluated.
    let times = if is(&["strftime"]) {
        f.args.get(1..)
    } else if is(&["date", "time", "datetime", "julianday", "unixepoch"]) {
        Some(f.args.as_slice())
    } else {
        return false;
    };
    let is_now = |e: &Expr| {
        matches!(e, Expr::String(s) if ["now", "localtime", "utc"]
            .iter()
            .any(|n| s.value.eq_ignore_ascii_case(n)))
    };
    place != Place::Generated && times.is_none_or(|t| t.is_empty() || t.iter().any(is_now))
}
