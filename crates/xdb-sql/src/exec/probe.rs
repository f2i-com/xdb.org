//! Correlated subqueries on one table, prepared for the many rows of the enclosing query.
//!
//! `EXISTS (SELECT ... FROM t WHERE t.k = outer.k ...)` and `(SELECT sum(x) FROM t WHERE ...)` run
//! once per row. Names, affinities, collations and the index to use are the same every time, so a
//! [`TableProbe`] works them out once and then only takes the values of the current outer row.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::Arc;

use super::aliases::rewrite_columns;
use super::ordered::hint_in_order;
use super::planner::{
    coerce_seek_value, expr_is_seek_const, narrow_bounds, rowid_equal_to, FixedSeek,
};
use super::{
    compare_ordered_val, expr_collation, expr_contains_aggregate, expr_contains_window,
    is_rowid_column_ref, is_valid_schema_name, match_table_col_ref, split_column_meta, Affinity,
    BinaryOp, Bound, Collation, CompiledRowPred, EvalEnv, EvalScope, Expr,
    FromSource, LimitClause, NullsOrder, OrderingTerm, QueryExec, ResultColumn, RowOrder,
    ScopeColumn, SelectBody, SelectCore, SelectStmt, SortOrder, SqlResult, SqlValue, TableScanHint,
};
use crate::catalog::{PreparedLookup, TableMeta, VisitRow};
use crate::eval::{eval_expr, find_column, is_row_local, OuterRef, Probe, Probed};

/// What the subquery returns for the rows that pass its `WHERE`.
enum Answer<'x> {
    /// Rows whose values nobody has asked for.
    Any,
    /// The value of an expression in the first row.
    First(Term),
    CountRows,
    Aggregate {
        name: String,
        arg: Term,
        collation: Option<&'x Collation>,
        /// The rows come in the order of `arg`, so that the first value is the result.
        first_value: bool,
    },
}

enum Term {
    Column(usize),
    Expr(Expr),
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
        let term = |e: &Expr| match e {
            Expr::Column(c) => find_column(c, &columns, &[], &[])
                .map_or_else(|| Term::Expr(e.clone()), Term::Column),
            _ => Term::Expr(e.clone()),
        };
        let mut answer = match core.columns.as_slice() {
            [ResultColumn::Expr(re)] if is_row_local(&re.expr, self.options) => {
                Answer::First(term(&re.expr))
            }
            [ResultColumn::Expr(re)] if expr_contains_aggregate(&re.expr, self.options) => {
                let Expr::Function(f) = &re.expr else {
                    return Ok(None);
                };
                let name = f.name.name.to_ascii_lowercase();
                if f.over.is_some()
                    || f.filter.is_some()
                    || f.order_by.is_some()
                    || f.quantifier.is_some()
                {
                    return Ok(None);
                }
                match (name.as_str(), f.args.as_slice()) {
                    ("count", []) => Answer::CountRows,
                    ("count" | "sum" | "total" | "avg" | "min" | "max", [arg])
                        if !f.star && is_row_local(arg, self.options) =>
                    {
                        let mut scopes = outer_scopes.to_vec();
                        scopes.push(EvalScope::simple(&columns, &[]));
                        let collation = expr_collation(arg, &scopes).name;
                        Answer::Aggregate {
                            name,
                            arg: term(arg),
                            collation: env.lookup_opt_collation(collation.as_deref())?,
                            first_value: false,
                        }
                    }
                    _ => return Ok(None),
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
        if let Answer::First(Term::Expr(e)) | Answer::Aggregate { arg: Term::Expr(e), .. } = &answer
        {
            note(e)?;
        }
        if let Answer::First(Term::Column(i))
        | Answer::Aggregate {
            arg: Term::Column(i),
            ..
        } = &answer
        {
            if !needed.contains(i) {
                needed.push(*i);
            }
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
                if let Answer::Aggregate {
                    name,
                    arg: Term::Column(i),
                    collation,
                    first_value,
                } = &mut answer
                {
                    let by_value = RowOrder {
                        column: Some(*i),
                        collation: match collation {
                            Some(Collation::Builtin { kind, .. }) => kind.name(),
                            Some(_) => "",
                            None => "BINARY",
                        },
                        desc: name == "max",
                    };
                    if name == "min" || name == "max" {
                        to_first_value = hint_in_order(&tmeta, &seek.hint, &by_value)
                            .and_then(|hint| Some((prepare(&hint, Some(&by_value))?, hint)));
                        *first_value = to_first_value.is_some();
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
        match term {
            Term::Column(i) => Ok(row[*i].clone()),
            Term::Expr(e) => {
                let mut scopes = outer_scopes.to_vec();
                scopes.push(EvalScope::simple(&self.columns, row));
                eval_expr(e, &scopes, &self.env)
            }
        }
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
        let is_aggregate = matches!(self.answer, Answer::CountRows | Answer::Aggregate { .. });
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
            Answer::Aggregate {
                name,
                arg,
                collation,
                first_value,
            } => {
                let functions = &self.exec.options.functions;
                let mut acc = functions.create_aggregate(name, 1, false)?;
                let ctx = self.env.fn_ctx.with_collation_and_json_mask(*collation, 0);
                let usable = self.for_each_row(outer_scopes, &mut state, &mut |_, row| {
                    match arg {
                        Term::Column(i) => {
                            acc.step(std::slice::from_ref(&row[*i]), &ctx)?;
                            // The smallest values are NULL, which do not count.
                            return Ok(!first_value || row[*i].is_null());
                        }
                        Term::Expr(_) => acc.step(&[self.value(arg, row, outer_scopes)?], &ctx)?,
                    }
                    Ok(true)
                })?;
                if !usable {
                    return Ok(Probed::Unsuited);
                }
                Ok(Probed::Row(acc.finalize(&ctx)?))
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
