//! Looking for something anywhere in an expression or query, subqueries included.

use xdb_parser::{Expr, FromSource, ResultColumn, ResultStar, SelectBody, SelectStmt, WindowSpec};

/// A part of a query to look at.
#[derive(Debug, Clone, Copy)]
pub enum Part<'q> {
    Expr(&'q Expr),
    From(&'q FromSource),
    Star(&'q ResultStar),
}

type Test<'t> = &'t dyn Fn(Part<'_>) -> bool;

/// Is `test` true for `expr` or any part of it?
pub fn any_in_expr(expr: &Expr, test: Test<'_>) -> bool {
    let any = |e: &Expr| any_in_expr(e, test);
    if test(Part::Expr(expr)) {
        return true;
    }
    match expr {
        Expr::InSelect {
            operand, select, ..
        } => any(operand) || any_in_select(select, test),
        Expr::Subquery { select, .. } | Expr::Exists { select, .. } => any_in_select(select, test),
        _ => xdb_parser::expr_children(expr).into_iter().any(any),
    }
}

fn any_in_window(window: &WindowSpec, test: Test<'_>) -> bool {
    let any = |e: &Expr| any_in_expr(e, test);
    let partition_by = window.partition_by.as_deref().unwrap_or_default();
    let order_by = window.order_by.as_deref().unwrap_or_default();
    partition_by.iter().any(any)
        || order_by.iter().any(|o| any(&o.expr))
        || window.frame.as_ref().is_some_and(|frame| {
            let mut bounds = std::iter::once(&frame.from).chain(&frame.to);
            bounds.any(|b| b.expr.as_deref().is_some_and(any))
        })
}

/// Is `test` true for any part of `stmt`?
pub fn any_in_select(stmt: &SelectStmt, test: Test<'_>) -> bool {
    let any = |e: &Expr| any_in_expr(e, test);
    let order_by = stmt.order_by.as_deref().unwrap_or_default();
    let mut ctes = stmt.with.iter().flat_map(|with| &with.ctes);
    ctes.any(|cte| any_in_select(&cte.select, test))
        || any_in_body(&stmt.body, test)
        || order_by.iter().any(|o| any(&o.expr))
        || stmt
            .limit
            .as_ref()
            .is_some_and(|l| any(&l.count) || l.offset.as_deref().is_some_and(any))
}

fn any_in_body(body: &SelectBody, test: Test<'_>) -> bool {
    let any = |e: &Expr| any_in_expr(e, test);
    match body {
        SelectBody::Core(core) => {
            let in_column = |column: &ResultColumn| match column {
                ResultColumn::Expr(e) => any(&e.expr),
                ResultColumn::Star(star) => {
                    let replaced = star.replace.as_deref().unwrap_or_default();
                    test(Part::Star(star)) || replaced.iter().any(|r| any(&r.expr))
                }
            };
            let windows = core.windows.as_deref().unwrap_or_default();
            core.columns.iter().any(in_column)
                || core.from.as_ref().is_some_and(|f| any_in_from(f, test))
                || core.where_clause.as_ref().is_some_and(any)
                || core.group_by.iter().flatten().any(any)
                || core.having.as_ref().is_some_and(any)
                || windows.iter().any(|w| any_in_window(&w.window, test))
        }
        SelectBody::Values(values) => values.rows.iter().any(|row| row.items.iter().any(any)),
        SelectBody::Compound { left, right, .. } => {
            any_in_body(left, test) || any_in_body(right, test)
        }
    }
}

/// Is `test` true for `from` or any part of it?
pub fn any_in_from(from: &FromSource, test: Test<'_>) -> bool {
    if test(Part::From(from)) {
        return true;
    }
    match from {
        FromSource::Table(_) => false,
        FromSource::Function(f) => f.args.iter().any(|a| any_in_expr(a, test)),
        FromSource::Subquery(s) => any_in_select(&s.select, test),
        FromSource::Group(g) => any_in_from(&g.source, test),
        FromSource::Join {
            left, right, on, ..
        } => {
            any_in_from(left, test)
                || any_in_from(right, test)
                || on.as_deref().is_some_and(|e| any_in_expr(e, test))
        }
    }
}
