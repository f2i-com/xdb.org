//! What a statement that changes the rows of one table evaluates for each of them, compiled.

use std::cell::RefCell;

use xdb_core::SqlValue;
use xdb_parser::Expr;

use super::CatalogSubqueryRunner;
use crate::catalog::TableScanHint;
use crate::column_tests::ColumnTest;
use crate::errors::SqlResult;
use crate::eval::{any_in_expr, CompiledRowPred, EvalEnv, EvalScope, Part, RowExpr, ScopeColumn};
use crate::utf8::LargeValues;

/// The condition and the new values of an `UPDATE`.
pub struct RowUpdate<'ast, 'env> {
    condition: Condition<'ast, 'env>,
    values: Vec<RowExpr<'ast, 'env>>,
}

enum Condition<'ast, 'env> {
    None,
    Compiled(CompiledRowPred<'ast, 'env>),
    Expr(RowExpr<'ast, 'env>),
}

impl std::fmt::Debug for RowUpdate<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowUpdate").finish_non_exhaustive()
    }
}

impl<'ast, 'env> RowUpdate<'ast, 'env> {
    /// `row` has the columns of the rows, like those the rest is called with. Nothing may have a
    /// subquery.
    pub fn new(
        condition: Option<&'ast Expr>,
        values: &[&'ast Expr],
        row: &EvalScope<'_>,
        env: &EvalEnv<'env>,
    ) -> SqlResult<Self> {
        let scope = std::slice::from_ref(row);
        let (columns, hidden) = (row.columns, row.hidden_unqualified.unwrap_or(&[]));
        let condition = match condition {
            None => Condition::None,
            Some(e) => match CompiledRowPred::try_compile(e, columns, hidden, &[], env)? {
                Some(compiled) => Condition::Compiled(compiled),
                None => Condition::Expr(RowExpr::new(e, scope, env)),
            },
        };
        let values = values.iter().map(|e| RowExpr::new(e, scope, env));
        Ok(Self {
            condition,
            values: values.collect(),
        })
    }

    /// The names in the condition have not all been looked up; the caller has to.
    pub fn needs_validation(&self) -> bool {
        match &self.condition {
            Condition::Compiled(compiled) => compiled.needs_validation(),
            Condition::None | Condition::Expr(_) => false,
        }
    }

    /// The part of the condition that storage can check, for a table with `width` columns.
    pub fn column_tests(&self, width: usize) -> Vec<ColumnTest> {
        match &self.condition {
            Condition::Compiled(compiled) => compiled.column_tests(width),
            Condition::None | Condition::Expr(_) => Vec::new(),
        }
    }

    /// Does the condition hold for a row?
    #[inline]
    pub fn accepts(&mut self, row: &EvalScope<'_>, env: &EvalEnv<'env>) -> SqlResult<bool> {
        match &mut self.condition {
            Condition::None => Ok(true),
            Condition::Compiled(compiled) => compiled.eval_row(row.values, env),
            Condition::Expr(expr) => expr.is_true(std::slice::from_ref(row), env),
        }
    }

    /// Put the new values for a row into `out`.
    #[inline]
    pub fn values(
        &self,
        row: &EvalScope<'_>,
        env: &EvalEnv<'env>,
        out: &mut Vec<SqlValue>,
    ) -> SqlResult<()> {
        out.clear();
        let mut large = LargeValues::new(env.fn_ctx.meter);
        for value in &self.values {
            let v = value.eval(std::slice::from_ref(row), env)?;
            large.add(&v)?;
            out.push(v);
        }
        Ok(())
    }
}

/// Which of `columns` have a name that `expr` uses? A subquery in it may use others, too.
pub fn columns_named(expr: &Expr, columns: &[ScopeColumn]) -> Vec<bool> {
    let named = RefCell::new(vec![false; columns.len()]);
    any_in_expr(expr, &|part| {
        if let Part::Expr(Expr::Column(c)) = part {
            let is_named = |column: &ScopeColumn| column.is_named(&c.column.name);
            let mut named = named.borrow_mut();
            for (named, column) in named.iter_mut().zip(columns) {
                *named |= is_named(column);
            }
        }
        false
    });
    named.into_inner()
}

impl CatalogSubqueryRunner<'_> {
    /// How to find the rows of `table` that can satisfy `condition`, in table order.
    pub fn scan_hint(
        &self,
        table: &str,
        alias: &str,
        condition: &Expr,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> SqlResult<TableScanHint> {
        let exec = &self.exec;
        let Some(tmeta) = exec.catalog.get_table_arc(None, table)? else {
            return Ok(TableScanHint::FullScan);
        };
        let hint = exec.extract_scan_hint(None, &tmeta, alias, condition, true, outer_scopes, env);
        Ok(match hint {
            whole @ (TableScanHint::FullScan
            | TableScanHint::Empty
            | TableScanHint::RowidRange { .. }
            | TableScanHint::Union { .. }) => whole,
            by_index => TableScanHint::Union {
                hints: vec![by_index],
            },
        })
    }
}
