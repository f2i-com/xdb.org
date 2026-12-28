//! `SELECT` aliases used in `WHERE` (`SELECT price * qty AS total ... WHERE total > 100`) or by the
//! aggregates of `HAVING` and `ORDER BY` (`... HAVING sum(total) > 100`).
//!
//! SQLite resolves an unqualified name there to a table column first, then to a result alias, and
//! only then to an enclosing query. Replacing alias references with the expression they stand for
//! gives every later stage (index selection included) a plain expression.

use super::{
    collect_aggregates, expr_contains_window, EvalScope, Expr, FunctionExpr, OrderingTerm,
    QueryExec, QueryOptions, ResultColumn, SelectCore, SqlError, SqlResult,
};
use xdb_parser::{expr_children, ColumnRef, WindowRef};

/// Visit every column reference outside nested subqueries, replacing it if `f` returns something.
pub(super) fn rewrite_columns(
    expr: &mut Expr,
    f: &mut dyn FnMut(&ColumnRef) -> SqlResult<Option<Expr>>,
) -> SqlResult<()> {
    rewrite(expr, &mut |e| {
        let Expr::Column(c) = e else {
            return Ok(false);
        };
        if let Some(new) = f(c)? {
            *e = new;
        }
        Ok(true)
    })
}

/// Visit every part outside nested subqueries. `f` says whether it is done with a part, whose own
/// parts are visited otherwise.
pub(super) fn rewrite(
    expr: &mut Expr,
    f: &mut dyn FnMut(&mut Expr) -> SqlResult<bool>,
) -> SqlResult<()> {
    if f(expr)? {
        return Ok(());
    }
    match expr {
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. }
        | Expr::InSelect { operand, .. } => rewrite(operand, f)?,
        Expr::InTable { operand, args, .. } => {
            rewrite(operand, f)?;
            for a in args.iter_mut().flatten() {
                rewrite(a, f)?;
            }
        }
        Expr::Binary { left, right, .. } => {
            rewrite(left, f)?;
            rewrite(right, f)?;
        }
        Expr::Like {
            left,
            right,
            escape,
            ..
        } => {
            rewrite(left, f)?;
            rewrite(right, f)?;
            if let Some(e) = escape {
                rewrite(e, f)?;
            }
        }
        Expr::Between {
            operand, low, high, ..
        } => {
            for e in [operand, low, high] {
                rewrite(e, f)?;
            }
        }
        Expr::InList { operand, items, .. } => {
            rewrite(operand, f)?;
            for e in items {
                rewrite(e, f)?;
            }
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            for e in operand.iter_mut().chain(else_expr) {
                rewrite(e, f)?;
            }
            for w in whens {
                rewrite(&mut w.when, f)?;
                rewrite(&mut w.then, f)?;
            }
        }
        Expr::Vector { items, .. } => {
            for e in items {
                rewrite(e, f)?;
            }
        }
        Expr::Function(func) => {
            let order_by = func.order_by.iter_mut().flatten().map(|t| &mut t.expr);
            for e in func.args.iter_mut().chain(func.filter.as_deref_mut()).chain(order_by) {
                rewrite(e, f)?;
            }
            if let Some(WindowRef::Spec(spec)) = &mut func.over {
                let order_by = spec.order_by.iter_mut().flatten().map(|t| &mut t.expr);
                for e in spec.partition_by.iter_mut().flatten().chain(order_by) {
                    rewrite(e, f)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn aliased<'q>(core: &'q SelectCore, name: &str) -> Option<&'q Expr> {
    core.columns.iter().find_map(|rc| match rc {
        ResultColumn::Expr(re)
            if re
                .alias
                .as_ref()
                .is_some_and(|a| a.name.eq_ignore_ascii_case(name)) =>
        {
            Some(&re.expr)
        }
        _ => None,
    })
}

/// Are results used by name in `e`, or, with `in_calls`, in the aggregates of `e`?
fn uses_alias(core: &SelectCore, e: &Expr, in_calls: Option<&QueryOptions>) -> bool {
    let in_calls = match (e, in_calls) {
        (Expr::Column(c), None) => {
            return c.table.is_none() && aliased(core, &c.column.name).is_some();
        }
        (Expr::Function(f), Some(options)) if is_call(f, options) => None,
        _ => in_calls,
    };
    expr_children(e)
        .into_iter()
        .any(|part| uses_alias(core, part, in_calls))
}

fn is_call(f: &FunctionExpr, options: &QueryOptions) -> bool {
    f.over.is_some()
        || options
            .functions
            .is_aggregate(&f.name.name, f.args.len(), f.star)
}

impl QueryExec<'_> {
    /// Copy of `core` and `order_by` with result aliases expanded; `None` if there are none to
    /// expand.
    #[allow(clippy::type_complexity)]
    pub(super) fn expand_aliases(
        &self,
        core: &SelectCore,
        order_by: Option<&[OrderingTerm]>,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<Option<(SelectCore, Option<Vec<OrderingTerm>>)>> {
        let Some(from) = &core.from else {
            return Ok(None);
        };
        let has_alias = core
            .columns
            .iter()
            .any(|rc| matches!(rc, ResultColumn::Expr(re) if re.alias.is_some()));
        if !has_alias {
            return Ok(None);
        }
        let terms = order_by.unwrap_or(&[]).iter().map(|t| &t.expr);
        let mut after_grouping = core.having.iter().chain(terms);
        let in_where = core
            .where_clause
            .as_ref()
            .is_some_and(|e| uses_alias(core, e, None));
        if !in_where && !after_grouping.any(|e| uses_alias(core, e, Some(self.options))) {
            return Ok(None);
        }

        // Table columns win over aliases, so find out which names the FROM clause defines.
        let mut probe = self
            .child_with_ctes(self.ctes.clone())
            .with_validate_only();
        probe.query_depth = self.query_depth;
        let rel = probe.eval_from_depth(
            from,
            None,
            true,
            None,
            None,
            outer_scopes,
            self.query_depth,
        )?;
        let target = |c: &ColumnRef| {
            let name = c.column.name.as_str();
            let is_alias = c.table.is_none() && !rel.columns.iter().any(|col| col.is_named(name));
            let target = aliased(core, name).filter(|_| is_alias)?;
            let mut aggregates = Vec::new();
            collect_aggregates(target, self.options, &mut aggregates);
            Some((name.to_string(), target, aggregates))
        };
        let misused = |name: &str| {
            Err(SqlError::runtime(format!(
                "misuse of aliased window function {name}"
            )))
        };
        let mut changed = false;
        let mut core_copy = core.clone();
        if let Some(e) = &mut core_copy.where_clause {
            rewrite_columns(e, &mut |c| {
                let Some((name, target, aggregates)) = target(c) else {
                    return Ok(None);
                };
                if let Some(call) = aggregates.first() {
                    return Err(SqlError::runtime(format!(
                        "misuse of aggregate: {}()",
                        call.name.name
                    )));
                }
                if expr_contains_window(target) {
                    return misused(&name);
                }
                changed = true;
                Ok(Some(target.clone()))
            })?;
        }
        let mut in_calls = |e: &mut Expr| {
            rewrite(e, &mut |part| {
                let Expr::Function(call) = part else {
                    return Ok(false);
                };
                if !is_call(call, self.options) {
                    return Ok(false);
                }
                rewrite_columns(part, &mut |c| {
                    let Some((name, target, aggregates)) = target(c) else {
                        return Ok(None);
                    };
                    if !aggregates.is_empty() {
                        return Err(SqlError::runtime(format!(
                            "misuse of aliased aggregate {name}"
                        )));
                    }
                    if expr_contains_window(target) {
                        return misused(&name);
                    }
                    changed = true;
                    Ok(Some(target.clone()))
                })?;
                Ok(true)
            })
        };
        if let Some(e) = &mut core_copy.having {
            in_calls(e)?;
        }
        let mut terms = order_by.map(<[OrderingTerm]>::to_vec);
        for term in terms.iter_mut().flatten() {
            in_calls(&mut term.expr)?;
        }
        Ok(changed.then_some((core_copy, terms)))
    }
}
