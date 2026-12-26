//! `SELECT` aliases used in `WHERE` (`SELECT price * qty AS total ... WHERE total > 100`).
//!
//! SQLite resolves an unqualified name in `WHERE` to a table column first, then to a result
//! alias, and only then to an enclosing query. Replacing alias references with the expression
//! they stand for gives every later stage (index selection included) a plain predicate.

use super::{
    collect_aggregates, expr_contains_window, Expr, EvalScope, QueryExec, ResultColumn,
    SelectCore, SqlError, SqlResult,
};
use xdb_parser::ColumnRef;

/// Visit every column reference outside nested subqueries, replacing it if `f` returns something.
pub(super) fn rewrite_columns(expr: &mut Expr, f: &mut dyn FnMut(&ColumnRef) -> SqlResult<Option<Expr>>) -> SqlResult<()> {
    match expr {
        Expr::Column(c) => {
            if let Some(new) = f(c)? {
                *expr = new;
            }
        }
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. }
        | Expr::InSelect { operand, .. } => rewrite_columns(operand, f)?,
        Expr::InTable { operand, args, .. } => {
            rewrite_columns(operand, f)?;
            for a in args.iter_mut().flatten() {
                rewrite_columns(a, f)?;
            }
        }
        Expr::Binary { left, right, .. } => {
            rewrite_columns(left, f)?;
            rewrite_columns(right, f)?;
        }
        Expr::Like {
            left,
            right,
            escape,
            ..
        } => {
            rewrite_columns(left, f)?;
            rewrite_columns(right, f)?;
            if let Some(e) = escape {
                rewrite_columns(e, f)?;
            }
        }
        Expr::Between {
            operand, low, high, ..
        } => {
            for e in [operand, low, high] {
                rewrite_columns(e, f)?;
            }
        }
        Expr::InList { operand, items, .. } => {
            rewrite_columns(operand, f)?;
            for e in items {
                rewrite_columns(e, f)?;
            }
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            for e in operand.iter_mut().chain(else_expr) {
                rewrite_columns(e, f)?;
            }
            for w in whens {
                rewrite_columns(&mut w.when, f)?;
                rewrite_columns(&mut w.then, f)?;
            }
        }
        Expr::Vector { items, .. } => {
            for e in items {
                rewrite_columns(e, f)?;
            }
        }
        Expr::Function(func) => {
            for e in &mut func.args {
                rewrite_columns(e, f)?;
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

impl QueryExec<'_> {
    /// Copy of `core` with result aliases in `WHERE` expanded; `None` if it uses none.
    pub(super) fn expand_where_aliases(
        &self,
        core: &SelectCore,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<Option<SelectCore>> {
        let (Some(from), Some(where_expr)) = (&core.from, &core.where_clause) else {
            return Ok(None);
        };
        let has_alias = core
            .columns
            .iter()
            .any(|rc| matches!(rc, ResultColumn::Expr(re) if re.alias.is_some()));
        if !has_alias {
            return Ok(None);
        }
        let mut where_expr = where_expr.clone();
        let mut mentions_alias = false;
        rewrite_columns(&mut where_expr, &mut |c| {
            mentions_alias |= c.table.is_none() && aliased(core, &c.column.name).is_some();
            Ok(None)
        })?;
        if !mentions_alias {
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
        let mut changed = false;
        rewrite_columns(&mut where_expr, &mut |c| {
            let name = c.column.name.as_str();
            if c.table.is_some()
                || rel
                    .columns
                    .iter()
                    .any(|col| col.name.eq_ignore_ascii_case(name))
            {
                return Ok(None);
            }
            let Some(target) = aliased(core, name) else {
                return Ok(None);
            };
            let mut aggregates = Vec::new();
            collect_aggregates(target, self.options, &mut aggregates);
            if let Some(call) = aggregates.first() {
                return Err(SqlError::runtime(format!(
                    "misuse of aggregate: {}()",
                    call.name.name
                )));
            }
            if expr_contains_window(target) {
                return Err(SqlError::runtime(format!(
                    "misuse of aliased window function {name}"
                )));
            }
            changed = true;
            Ok(Some(target.clone()))
        })?;
        Ok(changed.then(|| SelectCore {
            where_clause: Some(where_expr),
            ..core.clone()
        }))
    }
}
