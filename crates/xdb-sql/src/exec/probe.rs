//! Correlated subqueries on one table, prepared for the many rows of the enclosing query.
//!
//! `EXISTS (SELECT ... FROM t WHERE t.k = outer.k ...)` and `(SELECT sum(x) FROM t WHERE ...)` run
//! once per row. Names, affinities, collations and the index to use are the same every time, so a
//! [`TableProbe`] works them out once and then only takes the values of the current outer row.

use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::Arc;

use super::aliases::rewrite_columns;
use super::distinct::RowDedup;
use super::ordered::hint_in_order;
use super::planner::{
    coerce_seek_value, expr_is_seek_const, narrow_bounds, rowid_equal_to, FixedSeek,
};
use super::*;
use xdb_core::value::boolean_value_enc;
use xdb_parser::ColumnRef;

use crate::catalog::{PreparedLookup, TableMeta, VisitRow};
use crate::eval::{
    eval_expr, eval_expr_tagged, find_column, is_row_local, OuterRef, Probe, Probed,
};
use crate::functions::FunctionContext;

/// What the subquery returns for the rows that pass its `WHERE`.
enum Answer<'x> {
    /// Rows whose values nobody has asked for.
    Any,
    /// The value of an expression in the first row.
    First(Term),
    CountRows,
    Aggregates(Aggregates<'x>),
}

/// An expression with aggregates, and no other use of the table's columns.
struct Aggregates<'x> {
    calls: Vec<Call<'x>>,
    /// `None` if it is the only call.
    result: Option<Expr>,
    /// The rows come in the order of this column, the argument of the only call, which is a `min()`
    /// or `max()`. Its first value is the result.
    first_of: Option<usize>,
}

struct Call<'x> {
    call: FunctionExpr,
    args: Vec<Term>,
    /// Of the first argument.
    collation: Option<&'x Collation>,
    /// For arguments that are not JSON.
    ctx: FunctionContext<'x>,
}

/// The state of a [`Call`].
struct Running<'x> {
    acc: Box<dyn AggregateAcc>,
    /// For `DISTINCT`.
    seen: Option<Box<RowDedup<'x>>>,
}

enum Term {
    Column(usize),
    Expr(Expr),
}

impl Term {
    fn new(e: &Expr, columns: &[ScopeColumn]) -> Self {
        let column = match e {
            Expr::Column(c) => find_column(c, columns, &[], &[]),
            _ => None,
        };
        column.map_or_else(|| Self::Expr(e.clone()), Self::Column)
    }
}

/// Where a value of a [`Seek`] comes from.
enum Source {
    Outer(OuterRef),
    Constant(SqlValue),
    /// An expression of columns of the enclosing queries.
    Expr(Expr),
}

/// A scan hint with other values for each row of the enclosing query.
struct Seek<'x> {
    hint: TableScanHint,
    /// See [`FixedSeek`].
    keys: Vec<(usize, Source, Affinity)>,
    bounds: Vec<(BinaryOp, Source, Affinity)>,
    collation: Option<&'x Collation>,
}

enum Ready {
    Yes,
    /// No row can pass.
    NoRows,
    /// A value cannot be computed.
    Failed,
}

/// How to find the rows.
enum Access<'x> {
    Seek(Seek<'x>),
    /// The same with cursors that stay open.
    Lookup(Box<dyn PreparedLookup + 'x>, Seek<'x>),
    /// Ask the planner every time.
    Plan,
}

impl Seek<'_> {
    /// Put the values for the current outer row in the hint.
    fn renew(&mut self, scopes: &[EvalScope<'_>], env: &EvalEnv<'_>) -> Ready {
        let value = |source: &Source| match source {
            Source::Outer(at) => Some(at.value(scopes).clone()),
            Source::Constant(v) => Some(v.clone()),
            Source::Expr(e) => eval_expr(e, scopes, env).ok(),
        };
        for (i, source, aff) in &self.keys {
            let Some(v) = value(source) else {
                return Ready::Failed;
            };
            if v.is_null() {
                return Ready::NoRows;
            }
            match &mut self.hint {
                TableScanHint::IndexEq { values, .. }
                | TableScanHint::IndexEqRange { values, .. } => {
                    values[*i] = coerce_seek_value(v, *aff);
                }
                TableScanHint::RowidRange { low, high } => {
                    let Some(rowid) = rowid_equal_to(&v) else {
                        return Ready::NoRows;
                    };
                    *low = Bound::Included(SqlValue::Int(rowid));
                    *high = Bound::Included(SqlValue::Int(rowid));
                }
                _ => {}
            }
        }
        if self.bounds.is_empty() {
            return Ready::Yes;
        }
        let (mut from, mut to) = (Bound::Unbounded, Bound::Unbounded);
        for (op, source, aff) in &self.bounds {
            let Some(v) = value(source) else {
                return Ready::Failed;
            };
            if v.is_null() {
                return Ready::NoRows;
            }
            let v = coerce_seek_value(v, *aff);
            narrow_bounds(&mut from, &mut to, *op, v, self.collation);
        }
        if let TableScanHint::IndexEqRange { low, high, .. }
        | TableScanHint::IndexRange { low, high, .. }
        | TableScanHint::RowidRange { low, high } = &mut self.hint
        {
            (*low, *high) = (from, to);
        }
        Ready::Yes
    }
}

/// A term of `ORDER BY`.
struct SortKey<'x> {
    /// The column, or `None` for the rowid.
    column: Option<usize>,
    dir: SortOrder,
    nulls: Option<NullsOrder>,
    collation: &'x Collation,
}

/// `ORDER BY`, of which only the first row counts.
struct Order<'x> {
    keys: Vec<SortKey<'x>>,
    /// The rows come sorted by the first key.
    walked: bool,
    /// That is all there is to the order.
    exact: bool,
}

/// The first row so far.
#[derive(Default)]
struct Best {
    keys: Vec<SqlValue>,
    /// The first key of the first row found.
    first_key: Option<SqlValue>,
    value: Option<SqlValue>,
}

impl Order<'_> {
    fn key<'r>(&self, i: usize, rowid: &'r SqlValue, row: &'r [SqlValue]) -> &'r SqlValue {
        self.keys[i].column.map_or(rowid, |c| &row[c])
    }

    fn compare(&self, i: usize, a: &SqlValue, b: &SqlValue) -> Ordering {
        let k = &self.keys[i];
        compare_ordered_val(a, b, k.dir, k.nulls, k.collation)
    }

    /// Take the row if it comes before the best one, with the value that `value` works out.
    /// Returns false when no later row can.
    fn offer(
        &self,
        best: &mut Best,
        rowid: Option<i64>,
        row: &[SqlValue],
        value: impl FnOnce() -> SqlResult<SqlValue>,
    ) -> SqlResult<bool> {
        let rowid = rowid.map_or(SqlValue::Null, SqlValue::Int);
        let n = self.keys.len();
        if best.value.is_none() {
            best.value = Some(value()?);
            if self.exact {
                return Ok(false);
            }
            best.keys.extend((0..n).map(|i| self.key(i, &rowid, row).clone()));
            best.first_key = best.keys.first().cloned();
            return Ok(true);
        }
        let is_past = |first| self.compare(0, self.key(0, &rowid, row), first).is_ne();
        if self.walked && best.first_key.as_ref().is_some_and(is_past) {
            return Ok(false);
        }
        // Computed even if the row is not taken: that may be an error.
        let value = value()?;
        let order = (0..n)
            .map(|i| self.compare(i, self.key(i, &rowid, row), &best.keys[i]))
            .find(|o| o.is_ne());
        if order == Some(Ordering::Less) {
            best.value = Some(value);
            for (i, key) in best.keys.iter_mut().enumerate() {
                key.clone_from(self.key(i, &rowid, row));
            }
        }
        Ok(true)
    }
}

struct State<'x> {
    filter: CompiledRowPred<'static, 'x>,
    access: Access<'x>,
}

/// Something the subquery takes from an enclosing query, with what is needed to recognise it.
struct OuterColumn {
    at: OuterRef,
    column: ScopeColumn,
    width: usize,
}

pub(super) struct TableProbe<'x, 'a> {
    exec: &'x QueryExec<'a>,
    env: EvalEnv<'x>,
    schema: Option<String>,
    table: String,
    alias: String,
    tmeta: Arc<TableMeta>,
    condition: Expr,
    needed: Vec<usize>,
    columns: Vec<ScopeColumn>,
    outer: Vec<OuterColumn>,
    depth: usize,
    answer: Answer<'x>,
    order: Option<Order<'x>>,
    affinity: Option<Affinity>,
    state: RefCell<State<'x>>,
}

fn has_aliases(scope: &EvalScope<'_>) -> bool {
    scope.aliases.is_some_and(|a| !a.is_empty())
}

/// `LIMIT n` with a literal `n` above 0, which leaves the first row alone.
fn keeps_first_row(limit: &LimitClause) -> bool {
    limit.offset.is_none()
        && matches!(limit.count.as_ref(), Expr::Number(n)
            if !n.is_float && n.text.parse::<u32>().is_ok_and(|n| n > 0))
}

impl<'a> QueryExec<'a> {
    /// `None` if a term is anything but a column of the table.
    fn sort_keys<'x>(
        &'x self,
        core: &SelectCore,
        terms: &[OrderingTerm],
        tmeta: &TableMeta,
        alias: &str,
    ) -> Option<Vec<SortKey<'x>>> {
        let key = |t: &OrderingTerm| {
            let term = self.order_term(core, t)?;
            let (column, own) = if tmeta.has_rowid && is_rowid_column_ref(term.expr, tmeta, alias) {
                (tmeta.ipk_column, "BINARY")
            } else {
                let cid = match_table_col_ref(term.expr, tmeta, alias)?;
                (Some(cid), tmeta.columns[cid].collation.as_str())
            };
            Some(SortKey {
                column,
                dir: t.order.unwrap_or(SortOrder::Asc),
                nulls: t.nulls,
                collation: self.options.collations.find(term.collation.unwrap_or(own))?,
            })
        };
        terms.iter().map(key).collect()
    }

    fn seek_of<'x>(
        &'x self,
        fixed: FixedSeek,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'x>,
    ) -> Option<Seek<'x>> {
        let source = |e: Expr| {
            Some(match e {
                Expr::Column(c) => Source::Outer(OuterRef::resolve(&c, outer_scopes)?),
                e if expr_is_seek_const(&e, self.options, &|_| false) => {
                    Source::Constant(eval_expr(&e, &[], env).ok()?)
                }
                e => Source::Expr(e),
            })
        };
        let keys = fixed.keys.into_iter();
        let bounds = fixed.bounds.into_iter();
        Some(Seek {
            hint: fixed.hint,
            keys: keys
                .map(|(i, e, aff)| Some((i, source(e)?, aff)))
                .collect::<Option<_>>()?,
            bounds: bounds
                .map(|(op, e, aff)| Some((op, source(e)?, aff)))
                .collect::<Option<_>>()?,
            collation: match fixed.collation {
                Some(name) => Some(self.options.collations.find(&name)?),
                None => None,
            },
        })
    }

    /// `None` if `e` uses columns of the table outside of the aggregates, or an aggregate is not of
    /// the simple kind.
    fn aggregates_in<'x>(
        &'x self,
        e: &Expr,
        columns: &[ScopeColumn],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'x>,
    ) -> SqlResult<Option<Aggregates<'x>>> {
        let is_call = |e: &Expr| match e {
            Expr::Function(f) => {
                let functions = &self.options.functions;
                f.over.is_none() && functions.is_aggregate(&f.name.name, f.args.len(), f.star)
            }
            _ => false,
        };
        fn is_plain(
            e: &Expr,
            is_call: &dyn Fn(&Expr) -> bool,
            is_column: &dyn Fn(&ColumnRef) -> bool,
        ) -> bool {
            match e {
                Expr::Column(c) => !is_column(c),
                Expr::Subquery { .. }
                | Expr::Exists { .. }
                | Expr::InSelect { .. }
                | Expr::InTable { .. } => false,
                e if is_call(e) => true,
                e => xdb_parser::expr_children(e)
                    .into_iter()
                    .all(|c| is_plain(c, is_call, is_column)),
            }
        }
        let is_column = |c: &ColumnRef| find_column(c, columns, &[], &[]).is_some();
        if expr_contains_window(e) || !is_plain(e, &is_call, &is_column) {
            return Ok(None);
        }
        let mut found = Vec::new();
        collect_aggregates(e, self.options, &mut found);
        let mut scopes = outer_scopes.to_vec();
        scopes.push(EvalScope::simple(columns, &[]));
        let mut calls = Vec::with_capacity(found.len());
        for call in found {
            let is_distinct = call.quantifier == Some(DistinctKind::Distinct);
            let mut parts = call.args.iter().chain(call.filter.as_deref());
            if call.order_by.is_some()
                || !parts.all(|e| is_row_local(e, self.options))
                || (is_distinct && call.args.len() != 1)
                || self
                    .options
                    .functions
                    .create_aggregate(&call.name.name, call.args.len(), call.star)
                    .is_err()
            {
                return Ok(None);
            }
            let collation = match call.args.first() {
                Some(e) => expr_collation(e, &scopes).name,
                None => None,
            };
            let collation = env.lookup_opt_collation(collation.as_deref())?;
            calls.push(Call {
                args: call.args.iter().map(|e| Term::new(e, columns)).collect(),
                collation,
                ctx: env.fn_ctx.with_collation_and_json_mask(collation, 0),
                call: call.clone(),
            });
        }
        Ok(Some(Aggregates {
            calls,
            result: (!is_call(e)).then(|| e.clone()),
            first_of: None,
        }))
    }

    /// `None` if `stmt` is not of the simple kind.
    pub(super) fn table_probe<'x>(
        &'x self,
        stmt: &SelectStmt,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<Option<TableProbe<'x, 'a>>> {
        let SelectBody::Core(core) = &stmt.body else {
            return Ok(None);
        };
        if self.validate_only
            || stmt.with.is_some()
            || stmt.order_by_all.is_some()
            || !stmt.limit.as_ref().is_none_or(keeps_first_row)
            || core.distinct.is_some()
            || core.group_by.is_some()
            || core.group_by_all
            || core.having.is_some()
            || core.windows.is_some()
            || core.from_first
            || outer_scopes.iter().any(has_aliases)
        {
            return Ok(None);
        }
        let (Some(FromSource::Table(ft)), Some(condition)) = (&core.from, &core.where_clause)
        else {
            return Ok(None);
        };
        let schema = ft.schema.as_ref().map(|n| n.name.as_str());
        if ft.not_indexed
            || ft.indexed_by.is_some()
            || (schema.is_none() && self.ctes.contains_key(&ft.name.name.to_ascii_lowercase()))
            || !is_valid_schema_name(schema)
            || !is_row_local(condition, self.options)
            || self.expand_aliases(core, None, outer_scopes)?.is_some()
        {
            return Ok(None);
        }
        let Some(tmeta) = self.catalog.get_table_arc(schema, &ft.name.name)? else {
            return Ok(None);
        };
        let alias = ft.alias.as_ref().unwrap_or(&ft.name).name.clone();
        let columns = Self::build_table_rel_meta(&tmeta, &alias).columns;

        let env = self.make_env();
        let mut answer = match core.columns.as_slice() {
            [ResultColumn::Expr(re)] if is_row_local(&re.expr, self.options) => {
                Answer::First(Term::new(&re.expr, &columns))
            }
            [ResultColumn::Expr(re)] if expr_contains_aggregate(&re.expr, self.options) => {
                let counts_rows = matches!(&re.expr, Expr::Function(f)
                    if f.name.name.eq_ignore_ascii_case("count")
                        && f.args.is_empty()
                        && f.quantifier.is_none()
                        && f.filter.is_none()
                        && f.order_by.is_none()
                        && f.over.is_none());
                if counts_rows {
                    Answer::CountRows
                } else {
                    match self.aggregates_in(&re.expr, &columns, outer_scopes, &env)? {
                        Some(aggregates) => Answer::Aggregates(aggregates),
                        None => return Ok(None),
                    }
                }
            }
            items => {
                let plain = items.iter().all(|rc| match rc {
                    ResultColumn::Expr(re) => {
                        !expr_contains_aggregate(&re.expr, self.options)
                            && !expr_contains_window(&re.expr)
                    }
                    ResultColumn::Star(rs) => rs.replace.is_none(),
                });
                if !plain {
                    return Ok(None);
                }
                Answer::Any
            }
        };

        // Every name has to be a column, of the table or of an enclosing query.
        let mut needed = Vec::new();
        let terms = stmt.order_by.as_deref().unwrap_or(&[]);
        let mut order = None;
        if !terms.is_empty() {
            let (Answer::First(_), Some(keys)) =
                (&answer, self.sort_keys(core, terms, &tmeta, &alias))
            else {
                return Ok(None);
            };
            for i in keys.iter().filter_map(|k| k.column) {
                if !needed.contains(&i) {
                    needed.push(i);
                }
            }
            order = Some(Order {
                keys,
                walked: false,
                exact: false,
            });
        }
        let mut outer: Vec<OuterColumn> = Vec::new();
        let mut all_known = true;
        let mut note = |e: &Expr| {
            rewrite_columns(&mut e.clone(), &mut |c| {
                if let Some(i) = find_column(c, &columns, &[], &[]) {
                    if !needed.contains(&i) {
                        needed.push(i);
                    }
                    return Ok(None);
                }
                let is_rowid = ["rowid", "_rowid_", "oid"]
                    .iter()
                    .any(|r| c.column.name.eq_ignore_ascii_case(r));
                match OuterRef::resolve(c, outer_scopes) {
                    Some(at) if !is_rowid && c.schema.is_none() => {
                        if !outer.iter().any(|o| o.at == at) {
                            let columns = outer_scopes[at.scope].columns;
                            outer.push(OuterColumn {
                                at,
                                column: columns[at.col].clone(),
                                width: columns.len(),
                            });
                        }
                    }
                    _ => all_known = false,
                }
                Ok(None)
            })
        };
        note(condition)?;
        if let (Answer::First(_) | Answer::Aggregates(_), [ResultColumn::Expr(re)]) =
            (&answer, core.columns.as_slice())
        {
            note(&re.expr)?;
        }
        if !all_known {
            return Ok(None);
        }
        needed.sort_unstable();

        let Some(filter) =
            CompiledRowPred::try_compile_correlated(condition, &columns, outer_scopes, &env)?
        else {
            return Ok(None);
        };
        let seek = self
            .fixed_seek(schema, &tmeta, &alias, condition, outer_scopes, &env)
            .and_then(|fixed| self.seek_of(fixed, outer_scopes, &env));
        let access = match seek {
            Some(mut seek) => {
                // The same index as without a probe, so that rows with equal keys come in the
                // same order.
                let first = self.first_rows_of_table(core, terms, 1, &tmeta, &alias);
                let sorted = first.as_ref().and_then(|first| {
                    seek.hint = hint_in_order(&tmeta, &seek.hint, &first.order)?;
                    Some(first)
                });
                if let (Some(first), Some(order)) = (sorted, &mut order) {
                    order.walked = true;
                    order.exact = first.exact;
                }
                let by = sorted.map(|first| &first.order);
                let prepare = |hint: &TableScanHint, order: Option<&RowOrder<'_>>| {
                    self.catalog
                        .prepare_lookup(schema, &tmeta.name, hint, order, &needed)
                };
                // `min` and `max` of a column that the rows can be sorted by.
                let mut to_first_value = None;
                if let Answer::Aggregates(aggregates) = &mut answer {
                    let extreme = match aggregates.calls.as_slice() {
                        [Call {
                            call,
                            args,
                            collation,
                            ..
                        }] if call.filter.is_none() => {
                            let is = |name: &str| call.name.name.eq_ignore_ascii_case(name);
                            match args.as_slice() {
                                [Term::Column(i)] if is("min") || is("max") => {
                                    Some((*i, *collation, is("max")))
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some((column, collation, desc)) = extreme {
                        let by_value = RowOrder {
                            column: Some(column),
                            collation: match collation {
                                Some(Collation::Builtin { kind, .. }) => kind.name(),
                                Some(_) => "",
                                None => "BINARY",
                            },
                            desc,
                        };
                        to_first_value = hint_in_order(&tmeta, &seek.hint, &by_value)
                            .and_then(|hint| Some((prepare(&hint, Some(&by_value))?, hint)));
                        aggregates.first_of = to_first_value.is_some().then_some(column);
                    }
                }
                if let Some((lookup, hint)) = to_first_value {
                    seek.hint = hint;
                    Access::Lookup(lookup, seek)
                } else {
                    match prepare(&seek.hint, by) {
                        Some(lookup) => Access::Lookup(lookup, seek),
                        None => Access::Seek(seek),
                    }
                }
            }
            None => Access::Plan,
        };
        if order.is_some() && !matches!(access, Access::Lookup(..)) {
            return Ok(None);
        }
        let affinity = if matches!(answer, Answer::Any) {
            None
        } else {
            let checker = self.child_with_ctes(self.ctes.clone()).with_validate_only();
            let meta = checker.execute_select_stmt_meta(stmt, outer_scopes)?;
            split_column_meta(meta).1.first().copied().flatten()
        };
        Ok(Some(TableProbe {
            exec: self,
            env,
            schema: schema.map(str::to_string),
            table: ft.name.name.clone(),
            alias,
            tmeta,
            condition: condition.clone(),
            needed,
            columns,
            outer,
            depth: outer_scopes.len(),
            answer,
            order,
            affinity,
            state: RefCell::new(State { filter, access }),
        }))
    }
}

impl<'x> TableProbe<'x, '_> {
    /// Are these the scopes the probe was made for, with other values?
    fn suits(&self, scopes: &[EvalScope<'_>]) -> bool {
        scopes.len() == self.depth
            && !scopes.iter().any(has_aliases)
            && self.outer.iter().all(|o| {
                let scope = &scopes[o.at.scope];
                scope.columns.len() == o.width
                    && scope.values.len() > o.at.col
                    && scope.columns[o.at.col].name == o.column.name
                    && scope.columns[o.at.col].table == o.column.table
                    && scope.columns[o.at.col].affinity == o.column.affinity
            })
    }

    fn value(
        &self,
        term: &Term,
        row: &[SqlValue],
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<SqlValue> {
        Ok(self.tagged_value(term, row, outer_scopes)?.0.into_owned())
    }

    /// The value, and whether it is JSON.
    fn tagged_value<'r>(
        &self,
        term: &Term,
        row: &'r [SqlValue],
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<(Cow<'r, SqlValue>, bool)> {
        match term {
            Term::Column(i) => Ok((Cow::Borrowed(&row[*i]), false)),
            Term::Expr(e) => {
                let mut scopes = outer_scopes.to_vec();
                scopes.push(EvalScope::simple(&self.columns, row));
                let (v, is_json) = eval_expr_tagged(e, &scopes, &self.env)?;
                Ok((Cow::Owned(v), is_json))
            }
        }
    }

    fn start(&self, call: &Call<'x>) -> SqlResult<Running<'x>> {
        let Call {
            call, collation, ..
        } = call;
        let options = self.exec.options;
        let seen = match (call.quantifier, collation) {
            (Some(DistinctKind::Distinct), Some(c)) => Some(*c),
            (Some(DistinctKind::Distinct), None) => Some(self.env.lookup_collation("BINARY")?),
            _ => None,
        };
        Ok(Running {
            acc: options.functions.create_aggregate(
                &call.name.name,
                call.args.len(),
                call.star,
            )?,
            seen: seen.map(|c| Box::new(RowDedup::new(&[c], options.meter.as_deref()))),
        })
    }

    /// Pass a row to an aggregate.
    fn step(
        &self,
        call: &Call<'x>,
        running: &mut Running<'x>,
        mem: &mut MemoryGuard<'_>,
        row: &[SqlValue],
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<()> {
        let options = self.exec.options;
        if let Some(filter) = &call.call.filter {
            let mut scopes = outer_scopes.to_vec();
            scopes.push(EvalScope::simple(&self.columns, row));
            let v = eval_expr(filter, &scopes, &self.env)?;
            if !boolean_value_enc(&v, false, options.collations.encoding()) {
                return Ok(());
            }
        }
        let mut json = 0u64;
        let one;
        let mut many = Vec::new();
        let args: &[SqlValue] = match call.args.as_slice() {
            [] => &[],
            [arg] => {
                let (v, is_json) = self.tagged_value(arg, row, outer_scopes)?;
                json = u64::from(is_json);
                one = v;
                std::slice::from_ref(&*one)
            }
            args => {
                for (n, arg) in args.iter().enumerate() {
                    let (v, is_json) = self.tagged_value(arg, row, outer_scopes)?;
                    if is_json && n < 64 {
                        json |= 1 << n;
                    }
                    many.push(v.into_owned());
                }
                &many
            }
        };
        if let Some(seen) = &mut running.seen {
            if !seen.insert(args, options)? {
                return Ok(());
            }
        }
        let before = running.acc.heap_bytes();
        if json == 0 {
            running.acc.step(args, &call.ctx)?;
        } else {
            let ctx = call.ctx.with_collation_and_json_mask(call.collation, json);
            running.acc.step(args, &ctx)?;
        }
        mem.reserve(running.acc.heap_bytes().saturating_sub(before))
    }

    /// The value of the subquery from the finished aggregates.
    fn finish(
        &self,
        aggregates: &Aggregates<'x>,
        running: Vec<Running<'x>>,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<SqlValue> {
        let mut results = PrecomputedRow::with_capacity(running.len());
        for (Call { call, ctx, .. }, state) in aggregates.calls.iter().zip(running) {
            let is_json = state.acc.is_json();
            let v = state.acc.finalize(ctx)?;
            if aggregates.result.is_none() {
                return Ok(v);
            }
            results.push(call.span.start, call.span.end, v, is_json);
        }
        let Some(result) = &aggregates.result else {
            return Ok(SqlValue::Null);
        };
        let mut scope = EvalScope::simple(&self.columns, &[]);
        scope.precomputed = Some(&results.slots);
        scope.precomputed_json = Some(&results.is_json);
        let mut scopes = outer_scopes.to_vec();
        scopes.push(scope);
        eval_expr(result, &scopes, &self.env)
    }

    /// Call `f` for the rows that pass the condition until it returns false. The result is false if
    /// the probe cannot be used for this outer row.
    fn for_each_row(
        &self,
        outer_scopes: &[EvalScope<'_>],
        state: &mut State<'x>,
        f: &mut VisitRow<'_>,
    ) -> SqlResult<bool> {
        let State { filter, access } = state;
        if let Access::Seek(seek) | Access::Lookup(_, seek) = access {
            match seek.renew(outer_scopes, &self.env) {
                Ready::Yes => {}
                Ready::NoRows => return Ok(true),
                Ready::Failed => return Ok(false),
            }
        }
        filter.bind(outer_scopes);
        let mut visit = |rowid: Option<i64>, row: &[SqlValue]| {
            self.exec.charge_steps(1)?;
            if !filter.eval_correlated(row, outer_scopes, &self.env)? {
                return Ok(true);
            }
            f(rowid, row)
        };
        let meter = self.exec.options.meter.as_deref();
        let planned;
        let hint = match access {
            Access::Lookup(lookup, seek) => {
                lookup.visit(&seek.hint, meter, &mut visit)?;
                return Ok(true);
            }
            Access::Seek(seek) => &seek.hint,
            Access::Plan => {
                planned = self.exec.extract_scan_hint(
                    self.schema.as_deref(),
                    &self.tmeta,
                    &self.alias,
                    &self.condition,
                    true,
                    outer_scopes,
                    &self.env,
                );
                &planned
            }
        };
        self.exec.catalog.visit_table(
            self.schema.as_deref(),
            &self.table,
            hint,
            Some(&self.needed),
            meter,
            &mut visit,
        )?;
        Ok(true)
    }
}

impl Probe for TableProbe<'_, '_> {
    fn affinity(&self) -> Option<Affinity> {
        self.affinity
    }

    fn first_row(&self, outer_scopes: &[EvalScope<'_>], exists: bool) -> SqlResult<Probed> {
        let is_aggregate = matches!(self.answer, Answer::CountRows | Answer::Aggregates(_));
        if !self.suits(outer_scopes)
            || (exists && is_aggregate)
            || (!exists && matches!(self.answer, Answer::Any))
        {
            return Ok(Probed::Unsuited);
        }
        let Ok(mut state) = self.state.try_borrow_mut() else {
            return Ok(Probed::Unsuited);
        };
        self.exec.charge_steps(1)?;
        match &self.answer {
            Answer::First(term) if self.order.is_some() && !exists => {
                let mut best = Best::default();
                let order = self.order.as_ref().expect("there is an order");
                let usable = self.for_each_row(outer_scopes, &mut state, &mut |rowid, row| {
                    order.offer(&mut best, rowid, row, || self.value(term, row, outer_scopes))
                })?;
                if !usable {
                    return Ok(Probed::Unsuited);
                }
                Ok(best.value.map_or(Probed::NoRow, Probed::Row))
            }
            Answer::Any | Answer::First(_) => {
                let mut found = Probed::NoRow;
                let usable = self.for_each_row(outer_scopes, &mut state, &mut |_, row| {
                    found = Probed::Row(match &self.answer {
                        Answer::First(term) if !exists => self.value(term, row, outer_scopes)?,
                        _ => SqlValue::Null,
                    });
                    Ok(false)
                })?;
                Ok(if usable { found } else { Probed::Unsuited })
            }
            Answer::CountRows => {
                let mut n = 0;
                let usable = self.for_each_row(outer_scopes, &mut state, &mut |_, _| {
                    n += 1;
                    Ok(true)
                })?;
                Ok(match usable {
                    true => Probed::Row(SqlValue::Int(n)),
                    false => Probed::Unsuited,
                })
            }
            Answer::Aggregates(aggregates) => {
                let calls = &aggregates.calls;
                let mut running = calls
                    .iter()
                    .map(|call| self.start(call))
                    .collect::<SqlResult<Vec<_>>>()?;
                let mut mem = self.exec.make_mem_guard();
                let usable = self.for_each_row(outer_scopes, &mut state, &mut |_, row| {
                    for (call, state) in calls.iter().zip(&mut running) {
                        self.step(call, state, &mut mem, row, outer_scopes)?;
                    }
                    // The smallest values are NULL, which do not count.
                    Ok(aggregates.first_of.is_none_or(|i| row[i].is_null()))
                })?;
                if !usable {
                    return Ok(Probed::Unsuited);
                }
                Ok(Probed::Row(self.finish(aggregates, running, outer_scopes)?))
            }
        }
    }
}

impl QueryExec<'_> {
    pub(super) fn probe_for(
        &self,
        stmt: &SelectStmt,
        outer_scopes: &[EvalScope<'_>],
    ) -> Option<Rc<dyn Probe + '_>> {
        let probe = self.table_probe(stmt, outer_scopes).ok()??;
        Some(Rc::new(probe))
    }
}
