//! `SELECT` statements whose rows go to a reader one after the other, without collecting them.

use std::cell::{Cell, RefCell};

use xdb_core::SqlValue;
use xdb_parser::{Expr, FromSource, ResultColumn, SelectBody, SelectCore, SelectStmt, WithClause};

use super::{
    collect_core_referenced_col_names, expand_result_columns, QueryExec, Relation, TableScanHint,
};
use crate::catalog::{QueryOptions, QueryParams, SqlCatalog};
use crate::errors::{SqlError, SqlResult};
use crate::eval::{
    any_in_expr, expr_contains_aggregate, expr_contains_window, is_valid_schema_name,
    select_contains_raise, EvalScope, Part, RowExpr, ScopeColumn,
};

/// Takes the values of a row. The rows after it are only read if it returns `true`.
pub type TakeRow<'a> = dyn FnMut(&[SqlValue]) -> SqlResult<bool> + 'a;

/// What became of [`stream_select_rows`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Streamed {
    /// The reader got every row that it wanted.
    Done,
    /// The statement has to be run as usual, even if there were some rows. That also finds its
    /// errors.
    No,
}

/// Gets each row of a query.
pub type FeedRow<'a> = dyn FnMut(&[SqlValue]) -> SqlResult<()> + 'a;

/// Takes the rows of a query while it runs.
pub(super) struct RowSink<'t> {
    width: usize,
    take: RefCell<&'t mut FeedRow<'t>>,
    is_used: Cell<bool>,
}

impl RowSink<'_> {
    /// Does it take rows with this many values? If so, it has to get all of them.
    pub fn accepts(&self, width: usize) -> bool {
        self.is_used.set(width == self.width);
        width == self.width
    }

    pub fn take(&self, row: &[SqlValue]) -> SqlResult<()> {
        (self.take.borrow_mut())(row)
    }
}

/// What the reader of a query wants from it.
#[derive(Clone, Copy, Default)]
pub(super) struct Wanted<'r> {
    /// Only this many rows.
    pub cap: Option<usize>,
    /// The rows can go here, if the query has them one by one.
    pub sink: Option<&'r RowSink<'r>>,
}

/// Run `stmt` and hand its rows to `take` while it runs, if that is possible and there are `width`
/// columns. Then the result is `None`, and otherwise the columns and the rows.
#[allow(clippy::type_complexity)]
pub fn feed_select_rows<'t>(
    catalog: &dyn SqlCatalog,
    stmt: &SelectStmt,
    params: &QueryParams,
    options: &QueryOptions,
    outer_with: Option<&WithClause>,
    width: usize,
    take: &'t mut FeedRow<'t>,
) -> SqlResult<Option<(Vec<ScopeColumn>, Vec<Vec<SqlValue>>)>> {
    let base = QueryExec::new(catalog, options, params);
    let exec = match outer_with {
        Some(with) => base.materialize_with(with, None, &[])?,
        None => base,
    };
    let sink = RowSink {
        width,
        take: RefCell::new(take),
        is_used: Cell::new(false),
    };
    let wanted = Wanted {
        cap: None,
        sink: Some(&sink),
    };
    let (columns, _, rows) = exec.execute_select_stmt_for(stmt, &[], wanted)?;
    Ok((!sink.is_used.get()).then_some((columns, rows)))
}

/// Where a result comes from.
enum Output<'ast, 'env> {
    Column(usize),
    Expr(RowExpr<'ast, 'env>),
}

/// Hand the rows of `stmt` to `take` if it reads a single table and has `width` columns.
pub fn stream_select_rows(
    catalog: &dyn SqlCatalog,
    stmt: &SelectStmt,
    params: &QueryParams,
    options: &QueryOptions,
    width: usize,
    take: &mut TakeRow<'_>,
) -> SqlResult<Streamed> {
    let SelectBody::Core(core) = &stmt.body else {
        return Ok(Streamed::No);
    };
    if stmt.with.is_some()
        || stmt.order_by_all.is_some()
        || stmt.limit.is_some()
        || select_contains_raise(stmt)
    {
        return Ok(Streamed::No);
    }
    let exec = QueryExec::new(catalog, options, params);
    match exec.stream_core(core, stmt, width, take) {
        Err(e @ SqlError::ResourceLimit(_)) => Err(e),
        Err(_) => Ok(Streamed::No),
        streamed => streamed,
    }
}

impl QueryExec<'_> {
    fn stream_core(
        &self,
        core: &SelectCore,
        stmt: &SelectStmt,
        width: usize,
        take: &mut TakeRow<'_>,
    ) -> SqlResult<Streamed> {
        if core.group_by.is_some()
            || core.group_by_all
            || core.having.is_some()
            || core.distinct.is_some()
            || core.windows.is_some()
            || core.from_first
        {
            return Ok(Streamed::No);
        }
        let Some(FromSource::Table(ft)) = &core.from else {
            return Ok(Streamed::No);
        };
        let is_simple = |e: &Expr| {
            !any_in_expr(e, &is_subquery)
                && !expr_contains_aggregate(e, self.options)
                && !expr_contains_window(e)
        };
        let columns_are_simple = core.columns.iter().all(|column| match column {
            ResultColumn::Star(star) => star.replace.is_none(),
            ResultColumn::Expr(column) => is_simple(&column.expr),
        });
        let condition = core.where_clause.as_ref();
        let schema = ft.schema.as_ref().map(|n| n.name.as_str());
        if !columns_are_simple || !condition.is_none_or(is_simple) || !is_valid_schema_name(schema)
        {
            return Ok(Streamed::No);
        }
        let terms = stmt.order_by.as_deref();
        if self.expand_aliases(core, terms, &[])?.is_some() {
            return Ok(Streamed::No);
        }
        let name = ft.name.name.as_str();
        let Some(tmeta) = self.catalog.get_table_arc(schema, name)? else {
            return Ok(Streamed::No);
        };
        let alias = ft.alias.as_ref().unwrap_or(&ft.name).name.as_str();
        Self::validate_table_indexed_by(&tmeta, ft.indexed_by.as_ref(), condition, alias)?;

        let env = self.make_env();
        let hint = match condition {
            Some(e) if !ft.not_indexed => {
                self.extract_scan_hint(schema, &tmeta, alias, e, true, &[], &env)
            }
            _ => TableScanHint::FullScan,
        };
        if let Some(terms) = terms {
            let in_table_order = matches!(
                hint,
                TableScanHint::FullScan | TableScanHint::Empty | TableScanHint::RowidRange { .. }
            );
            let order = self.order_by_column(core, terms, &tmeta, alias);
            let by_rowid = order.is_some_and(|(order, _)| order.column.is_none() && !order.desc);
            if !in_table_order || !by_rowid {
                return Ok(Streamed::No);
            }
        }

        let named = collect_core_referenced_col_names(core, terms);
        let needed = Self::needed_column_indices(&tmeta, named.as_deref());
        let (rel, slots) = Self::table_relation(&tmeta, alias, named.as_deref());
        let results = expand_result_columns(self, core, &rel)?;
        if results.len() != width {
            return Ok(Streamed::No);
        }
        let mut filter = match condition {
            Some(e) => self.row_filter(&rel, e, &[], &env)?,
            None => None,
        };
        let scope = [scope_of(&rel, &[])];
        let mut outputs = Vec::with_capacity(width);
        for result in &results {
            outputs.push(match result.direct_col {
                Some(column) => Output::Column(column),
                None => {
                    self.validate_expr_and_subqueries(&result.expr, &scope)?;
                    Output::Expr(RowExpr::new(&result.expr, &scope, &env))
                }
            });
        }

        let tests = filter
            .as_ref()
            .map(|f| f.column_tests(tmeta.columns.len()))
            .unwrap_or_default();
        let is_metered = self.options.meter.is_some();
        let mut with_rowid = Vec::new();
        let mut large = self.large_values();
        let mut out = vec![SqlValue::Null; width];
        self.catalog.visit_table_where(
            schema,
            name,
            &hint,
            &tests,
            needed.as_deref(),
            self.options.meter.as_deref(),
            &mut |rowid, values| {
                if is_metered {
                    self.charge_steps(1)?;
                }
                let row = if slots == 0 {
                    values
                } else {
                    with_rowid.clear();
                    with_rowid.extend_from_slice(values);
                    let rowid = rowid.map_or(SqlValue::Null, SqlValue::Int);
                    with_rowid.extend(std::iter::repeat_n(rowid, slots));
                    &with_rowid
                };
                if let Some(e) = condition {
                    if !self.keep_row(&rel, &mut filter, e, row, &[], &env)? {
                        return Ok(true);
                    }
                }
                for (out, output) in out.iter_mut().zip(&outputs) {
                    match output {
                        Output::Column(column) => {
                            large.add(&row[*column])?;
                            out.clone_from(&row[*column]);
                        }
                        Output::Expr(e) => {
                            *out = e.eval(&[scope_of(&rel, row)], &env)?;
                            large.add(out)?;
                        }
                    }
                }
                let result = take(&out);
                large.clear();
                result
            },
        )?;
        Ok(Streamed::Done)
    }
}

fn is_subquery(part: Part<'_>) -> bool {
    use Expr::{Exists, InSelect, InTable, Subquery};
    matches!(
        part,
        Part::Expr(Subquery { .. } | Exists { .. } | InSelect { .. } | InTable { .. })
    )
}

fn scope_of<'r>(rel: &'r Relation, row: &'r [SqlValue]) -> EvalScope<'r> {
    let mut scope = EvalScope::simple(&rel.columns, row);
    scope.hidden_unqualified = Some(&rel.using_hidden);
    scope.source_ids = Some(&rel.source_ids);
    scope
}
