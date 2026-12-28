//! Aggregates in a subquery that belong to the query around it.
//!
//! An aggregate is one of the innermost query that has a column used in its arguments
//! (`sqlite3ReferencesSrcList`): in `SELECT org, (SELECT count(*) FROM p WHERE p.n < max(u.id)) FROM
//! u GROUP BY org` there is one maximum for each `org`. Such calls are moved to where they belong
//! before the query runs, see [`crate::eval::with_lifted`].

use std::sync::Arc;

use xdb_parser::{
    ColumnRef, Expr, FromSource, FunctionExpr, OrderingTerm, ResultColumn, SelectBody, SelectCore,
    SelectStmt, Span, WindowRef,
};

use super::aliases::rewrite;
use super::QueryExec;
use crate::errors::SqlResult;
use crate::eval::{
    any_in_expr, any_in_select, expr_contains_window, lifted_column, with_lifted, Part,
};

type RewritePart<'f> = &'f mut dyn FnMut(&mut Expr) -> SqlResult<bool>;

/// Like [`rewrite`], also of what is in subqueries.
fn rewrite_all(expr: &mut Expr, f: RewritePart<'_>) -> SqlResult<()> {
    rewrite(expr, &mut |part| {
        if f(part)? {
            return Ok(true);
        }
        if let Expr::Subquery { select, .. }
        | Expr::Exists { select, .. }
        | Expr::InSelect { select, .. } = part
        {
            rewrite_select(select, f)?;
        }
        Ok(false)
    })
}

fn rewrite_select(select: &mut SelectStmt, f: RewritePart<'_>) -> SqlResult<()> {
    for cte in select.with.iter_mut().flat_map(|with| &mut with.ctes) {
        rewrite_select(Arc::make_mut(&mut cte.select), f)?;
    }
    rewrite_body(&mut select.body, f)?;
    for term in select.order_by.iter_mut().flatten() {
        rewrite_all(&mut term.expr, f)?;
    }
    if let Some(limit) = &mut select.limit {
        rewrite_all(&mut limit.count, f)?;
        if let Some(offset) = &mut limit.offset {
            rewrite_all(offset, f)?;
        }
    }
    Ok(())
}

fn rewrite_body(body: &mut SelectBody, f: RewritePart<'_>) -> SqlResult<()> {
    match body {
        SelectBody::Core(core) => {
            for column in &mut core.columns {
                match column {
                    ResultColumn::Expr(e) => rewrite_all(&mut e.expr, f)?,
                    ResultColumn::Star(star) => {
                        for replaced in star.replace.iter_mut().flatten() {
                            rewrite_all(&mut replaced.expr, f)?;
                        }
                    }
                }
            }
            if let Some(from) = &mut core.from {
                rewrite_from(from, f)?;
            }
            let group_by = core.group_by.iter_mut().flatten();
            for e in (core.where_clause.iter_mut())
                .chain(group_by)
                .chain(&mut core.having)
            {
                rewrite_all(e, f)?;
            }
            Ok(())
        }
        SelectBody::Values(values) => {
            let mut items = values.rows.iter_mut().flat_map(|row| &mut row.items);
            items.try_for_each(|e| rewrite_all(e, f))
        }
        SelectBody::Compound { left, right, .. } => {
            rewrite_body(left, f)?;
            rewrite_body(right, f)
        }
    }
}

fn rewrite_from(from: &mut FromSource, f: RewritePart<'_>) -> SqlResult<()> {
    match from {
        FromSource::Table(_) => Ok(()),
        FromSource::Function(t) => t.args.iter_mut().try_for_each(|e| rewrite_all(e, f)),
        FromSource::Subquery(s) => rewrite_select(&mut s.select, f),
        FromSource::Group(g) => rewrite_from(&mut g.source, f),
        FromSource::Join {
            left, right, on, ..
        } => {
            rewrite_from(left, f)?;
            rewrite_from(right, f)?;
            on.iter_mut().try_for_each(|e| rewrite_all(e, f))
        }
    }
}

/// Calls `f` with the parts of `expr` that are evaluated by themselves: all of it, or what its window
/// functions use.
fn for_each_part(expr: &mut Expr, f: &mut dyn FnMut(&mut Expr) -> SqlResult<()>) -> SqlResult<()> {
    if !expr_contains_window(expr) {
        return f(expr);
    }
    rewrite(expr, &mut |part| {
        let Expr::Function(call) = part else {
            return Ok(false);
        };
        let Some(over) = &mut call.over else {
            return Ok(false);
        };
        call.args.iter_mut().try_for_each(&mut *f)?;
        if let Some(filter) = &mut call.filter {
            f(filter)?;
        }
        if let WindowRef::Spec(spec) = over {
            spec.partition_by
                .iter_mut()
                .flatten()
                .try_for_each(&mut *f)?;
            let mut terms = spec.order_by.iter_mut().flatten();
            terms.try_for_each(|term| f(&mut term.expr))?;
        }
        Ok(true)
    })
}

/// The columns that a call uses. `None` if it has a subquery.
pub(super) fn columns_of(call: &FunctionExpr) -> Option<Vec<&ColumnRef>> {
    fn add<'e>(e: &'e Expr, columns: &mut Vec<&'e ColumnRef>) -> bool {
        match e {
            Expr::Column(c) => columns.push(c),
            Expr::Subquery { .. } | Expr::Exists { .. } | Expr::InSelect { .. } => return false,
            _ => {
                let mut parts = xdb_parser::expr_children(e).into_iter();
                return parts.all(|part| add(part, columns));
            }
        }
        true
    }
    let mut columns = Vec::new();
    let order_by = call.order_by.iter().flatten().map(|term| &term.expr);
    let mut parts = call
        .args
        .iter()
        .chain(call.filter.as_deref())
        .chain(order_by);
    parts.all(|e| add(e, &mut columns)).then_some(columns)
}

impl QueryExec<'_> {
    fn is_aggregate(&self, call: &FunctionExpr) -> bool {
        let functions = &self.options.functions;
        call.over.is_none() && functions.is_aggregate(&call.name.name, call.args.len(), call.star)
    }

    /// Is there a subquery with an aggregate in `expr`?
    fn has_inner_aggregate(&self, expr: &Expr) -> bool {
        if matches!(expr, Expr::Column(_) | Expr::Number(_) | Expr::String(_)) {
            return false;
        }
        any_in_expr(expr, &|part| {
            let (Part::Expr(Expr::Subquery { select, .. })
            | Part::Expr(Expr::Exists { select, .. })
            | Part::Expr(Expr::InSelect { select, .. })) = part
            else {
                return false;
            };
            any_in_select(select, &|part| {
                matches!(part, Part::Expr(Expr::Function(f))
                    if !f.args.is_empty() && self.is_aggregate(f))
            })
        })
    }

    /// `expr`, a result of `core` or the like, with the aggregates of `core` moved out of its
    /// subqueries. `None` if there are none.
    fn lift(&self, core: &SelectCore, expr: &Expr) -> SqlResult<Option<Expr>> {
        if !self.has_inner_aggregate(expr) {
            return Ok(None);
        }
        let sources = self.sources(core);
        let find = |c: &ColumnRef| {
            let table = c.table.as_ref().map(|t| t.name.as_str());
            sources.find(self, table, &c.column.name)
        };
        let mut is_changed = false;
        let mut expr = expr.clone();
        for_each_part(&mut expr, &mut |part| {
            let calls = self.calls_with_columns(part, &|f| self.is_aggregate(f), &find);
            if calls.is_empty() {
                return Ok(());
            }
            is_changed = true;
            let mut lifted: Vec<Expr> = Vec::with_capacity(calls.len());
            rewrite_all(part, &mut |e| {
                let span = e.span();
                if !matches!(e, Expr::Function(_)) || !calls.contains(&span) {
                    return Ok(false);
                }
                let call = std::mem::replace(e, lifted_column(span));
                if !lifted.iter().any(|other| other.span() == span) {
                    lifted.push(call);
                }
                Ok(true)
            })?;
            let whole = std::mem::replace(part, lifted_column(Span::default()));
            *part = with_lifted(lifted, whole);
            Ok(())
        })?;
        Ok(is_changed.then_some(expr))
    }

    /// Does a subquery of `core` have an aggregate that belongs to `core`, which makes that an
    /// aggregate query?
    pub(super) fn has_aggregates_to_lift(&self, core: &SelectCore) -> bool {
        core.from.is_some()
            && core.columns.iter().any(|column| match column {
                ResultColumn::Expr(e) => !matches!(self.lift(core, &e.expr), Ok(None)),
                ResultColumn::Star(_) => false,
            })
    }

    /// Copy of `core` and `order_by` with the aggregates of `core` moved out of subqueries. `None`
    /// if there are none.
    #[allow(clippy::type_complexity)]
    pub(super) fn lift_aggregates(
        &self,
        core: &SelectCore,
        order_by: Option<&[OrderingTerm]>,
    ) -> SqlResult<Option<(SelectCore, Option<Vec<OrderingTerm>>)>> {
        if core.from.is_none() {
            return Ok(None);
        }
        let mut changed: Option<(SelectCore, Option<Vec<OrderingTerm>>)> = None;
        let copy = || (core.clone(), order_by.map(<[OrderingTerm]>::to_vec));
        for (i, column) in core.columns.iter().enumerate() {
            let ResultColumn::Expr(result) = column else {
                continue;
            };
            if let Some(lifted) = self.lift(core, &result.expr)? {
                let (core, _) = changed.get_or_insert_with(copy);
                if let ResultColumn::Expr(result) = &mut core.columns[i] {
                    result.expr = lifted;
                }
            }
        }
        if let Some(having) = &core.having {
            if let Some(lifted) = self.lift(core, having)? {
                changed.get_or_insert_with(copy).0.having = Some(lifted);
            }
        }
        for (i, term) in order_by.unwrap_or(&[]).iter().enumerate() {
            if let Some(lifted) = self.lift(core, &term.expr)? {
                if let (_, Some(terms)) = changed.get_or_insert_with(copy) {
                    terms[i].expr = lifted;
                }
            }
        }
        Ok(changed)
    }
}
