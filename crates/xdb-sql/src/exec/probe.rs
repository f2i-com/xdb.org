//! Correlated subqueries on one table or a join, prepared for the many rows of the enclosing query.
//!
//! `EXISTS (SELECT ... FROM t WHERE t.k = outer.k ...)` and `(SELECT sum(x) FROM t WHERE ...)` run
//! once per row. Names, affinities, collations and the index to use are the same every time, so a
//! [`Prepared`] works them out once and then only takes the values of the current outer row.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::Arc;

use super::aliases::rewrite_columns;
use super::distinct::RowDedup;
use super::joins::{NestedJoin, NestedLookups};
use super::memo::{Memo, ROWS_PER_RUN};
use super::ordered::hint_in_order;
use super::planner::{
    coerce_seek_value, expr_is_seek_const, narrow_bounds, rowid_equal_to, FixedSeek,
};
use super::pushdown::may_fail;
use super::*;
use xdb_core::value::boolean_value_enc;
use xdb_parser::{ColumnRef, FromFunction, FromTable};

use crate::catalog::{PreparedLookup, TableMeta, VisitRow};
use crate::eval::{
    eval_expr, eval_expr_tagged, find_column, is_row_local, OuterRef, Probe, Probed, Wanted,
};
use crate::functions::{each_columns, each_rows, FunctionContext, TableValuedResult};

/// What the subquery returns for the rows that pass its `WHERE`.
enum Answer<'x> {
    /// Rows whose values nobody has asked for.
    Any,
    /// The value of an expression in the first row.
    First(Term),
    /// The values of all rows, for `IN`.
    Rows(Vec<Term>),
    CountRows,
    Aggregates(Aggregates<'x>),
}

impl Answer<'_> {
    fn has_values(&self) -> bool {
        !matches!(self, Answer::Any | Answer::CountRows)
    }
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

impl Call<'_> {
    fn only_counts(&self) -> bool {
        self.call.name.name.eq_ignore_ascii_case("count")
    }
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
pub(super) struct Seek<'x> {
    pub(super) hint: TableScanHint,
    /// See [`FixedSeek`].
    keys: Vec<(usize, Source, Affinity)>,
    bounds: Vec<(BinaryOp, Source, Affinity)>,
    collation: Option<&'x Collation>,
}

pub(super) enum Ready {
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
    /// Put the values for the current outer row in the hint. `joined` is a row of the join that the
    /// table belongs to, which counts as one more enclosing query, with the tables before it.
    pub(super) fn renew(
        &mut self,
        scopes: &[EvalScope<'_>],
        joined: (&[ScopeColumn], &[SqlValue]),
        env: &EvalEnv<'_>,
    ) -> Ready {
        let value = |source: &Source| match source {
            Source::Outer(at) if at.scope == scopes.len() => Some(joined.1[at.col].clone()),
            Source::Outer(at) => Some(at.value(scopes).clone()),
            Source::Constant(v) => Some(v.clone()),
            Source::Expr(e) if joined.0.is_empty() => eval_expr(e, scopes, env).ok(),
            Source::Expr(e) => {
                let mut scopes = scopes.to_vec();
                scopes.push(EvalScope::simple(joined.0, joined.1));
                eval_expr(e, &scopes, env).ok()
            }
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
    /// `ORDER BY` leaves it open which of several rows with different values is the first.
    tied: bool,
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
        if order.is_none() {
            best.tied |= !best.value.as_ref().is_some_and(|b| is_same(b, &value));
        }
        if order == Some(Ordering::Less) {
            best.tied = false;
            best.value = Some(value);
            for (i, key) in best.keys.iter_mut().enumerate() {
                key.clone_from(self.key(i, &rowid, row));
            }
        }
        Ok(true)
    }
}

/// Can the values not be told apart?
fn is_same(a: &SqlValue, b: &SqlValue) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
        && mem_compare(a, b, None) == Ordering::Equal
}

/// A condition on a row that may use columns of the enclosing queries.
pub(super) type Condition<'x> = Option<CompiledRowPred<'static, 'x>>;

/// `a AND b AND ...`
pub(super) fn all_of<'e>(mut parts: impl Iterator<Item = &'e Expr>) -> Option<Expr> {
    let first = parts.next()?.clone();
    Some(parts.fold(first, |left, right| Expr::Binary {
        span: left.span(),
        op: BinaryOp::And,
        left: Box::new(left),
        right: Box::new(right.clone()),
    }))
}

/// Where the rows come from.
enum Rows<'x> {
    Table(Box<TableRows<'x>>),
    Join(Box<NestedLookups<'x>>),
    Each(Box<EachRows<'x>>),
}

/// `json_each` or `json_tree` of values of the enclosing queries.
struct EachRows<'x> {
    is_tree: bool,
    args: Vec<Source>,
    needed: Vec<String>,
    filter: Condition<'x>,
}

struct TableRows<'x> {
    schema: Option<String>,
    table: String,
    alias: String,
    tmeta: Arc<TableMeta>,
    condition: Expr,
    needed: Vec<usize>,
    /// What does not depend on the row. This cannot raise an error.
    guard: Condition<'x>,
    /// What the rows still have to pass.
    filter: Condition<'x>,
    /// `IN` may stop at a row that is equal: no later one can raise an error.
    stops: bool,
    access: Access<'x>,
}

/// Something the subquery takes from an enclosing query, with what is needed to recognise it.
pub(super) struct OuterColumn {
    pub(super) at: OuterRef,
    pub(super) column: ScopeColumn,
    width: usize,
}

impl OuterColumn {
    pub(super) fn new(at: OuterRef, scopes: &[EvalScope<'_>]) -> Self {
        let columns = scopes[at.scope].columns;
        Self {
            at,
            column: columns[at.col].clone(),
            width: columns.len(),
        }
    }
}

/// Are `scopes` the ones that something was made for that uses the columns `outer`, with other
/// values?
pub(super) fn suits(outer: &[OuterColumn], depth: usize, scopes: &[EvalScope<'_>]) -> bool {
    scopes.len() == depth
        && !scopes.iter().any(has_aliases)
        && outer.iter().all(|o| {
            let scope = &scopes[o.at.scope];
            scope.columns.len() == o.width
                && scope.values.len() > o.at.col
                && scope.columns[o.at.col].name == o.column.name
                && scope.columns[o.at.col].table == o.column.table
                && scope.columns[o.at.col].affinity == o.column.affinity
        })
}

/// The columns that the parts of a subquery use.
#[derive(Default)]
struct NamesUsed {
    /// Of the subquery's own table.
    needed: Vec<usize>,
    /// Of the enclosing queries.
    outer: Vec<OuterColumn>,
    /// Something is neither, or not certainly one of them.
    has_unknown: bool,
}

impl NamesUsed {
    fn note(
        &mut self,
        e: &Expr,
        columns: &[ScopeColumn],
        alias: &str,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<()> {
        rewrite_columns(&mut e.clone(), &mut |c| {
            if let Some(i) = find_column(c, columns, &[], &[]) {
                if !self.needed.contains(&i) {
                    self.needed.push(i);
                }
                return Ok(None);
            }
            let is_rowid = ["rowid", "_rowid_", "oid"]
                .iter()
                .any(|r| c.column.name.eq_ignore_ascii_case(r))
                && (c.table.as_ref()).is_none_or(|t| t.name.eq_ignore_ascii_case(alias));
            match OuterRef::resolve(c, outer_scopes) {
                Some(at) if !is_rowid && c.schema.is_none() => {
                    if !self.outer.iter().any(|o| o.at == at) {
                        self.outer.push(OuterColumn::new(at, outer_scopes));
                    }
                }
                _ => self.has_unknown = true,
            }
            Ok(None)
        })
    }

    fn note_results(
        &mut self,
        core: &SelectCore,
        columns: &[ScopeColumn],
        alias: &str,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<()> {
        for item in &core.columns {
            if let ResultColumn::Expr(re) = item {
                self.note(&re.expr, columns, alias, outer_scopes)?;
            }
        }
        Ok(())
    }
}

struct Prepared<'x, 'a> {
    exec: &'x QueryExec<'a>,
    env: EvalEnv<'x>,
    columns: Vec<ScopeColumn>,
    outer: Vec<OuterColumn>,
    depth: usize,
    answer: Answer<'x>,
    order: Option<Order<'x>>,
    /// Affinities and collations of the result columns.
    result: (Vec<Option<Affinity>>, Vec<ExprCollation>),
    rows: RefCell<Rows<'x>>,
    /// How many rows were read so far.
    rows_read: Cell<u64>,
    memo: Option<RefCell<Memo<'x>>>,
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

/// `ORDER BY`, if it matters.
fn order_terms(stmt: &SelectStmt, wanted: Wanted) -> &[OrderingTerm] {
    match wanted {
        Wanted::FirstRow => stmt.order_by.as_deref().unwrap_or(&[]),
        Wanted::Rows => &[],
    }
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

    pub(super) fn seek_of<'x>(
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
    fn prepare<'x>(
        &'x self,
        stmt: &SelectStmt,
        outer_scopes: &[EvalScope<'_>],
        wanted: Wanted,
    ) -> SqlResult<Option<Prepared<'x, 'a>>> {
        let SelectBody::Core(core) = &stmt.body else {
            return Ok(None);
        };
        if self.validate_only
            || stmt.with.is_some()
            || stmt.order_by_all.is_some()
            || !(stmt.limit.as_ref())
                .is_none_or(|limit| wanted == Wanted::FirstRow && keeps_first_row(limit))
            || (core.distinct.is_some() && wanted == Wanted::FirstRow)
            || core.group_by.is_some()
            || core.group_by_all
            || core.having.is_some()
            || core.windows.is_some()
            || core.from_first
            || outer_scopes.iter().any(has_aliases)
            || self.expand_aliases(core, None, outer_scopes)?.is_some()
            || self.has_aggregates_to_lift(core)
        {
            return Ok(None);
        }
        let prepared = match &core.from {
            Some(FromSource::Table(ft)) => {
                self.prepare_table(stmt, core, ft, outer_scopes, wanted)
            }
            Some(FromSource::Join { .. }) => {
                self.prepare_join(stmt, core, outer_scopes, wanted)
            }
            Some(FromSource::Function(ff)) => {
                self.prepare_each(stmt, core, ff, outer_scopes, wanted)
            }
            _ => Ok(None),
        }?;
        // It does not matter to `IN` how often a row comes.
        let is_ok = |p: &Prepared<'_, '_>| core.distinct.is_none() || p.has_exact_values();
        Ok(prepared.filter(is_ok).map(|mut prepared| {
            if !matches!(prepared.answer, Answer::Rows(_)) {
                let memo = Memo::new(self, stmt, &prepared.outer, outer_scopes);
                prepared.memo = memo.map(RefCell::new);
            }
            prepared
        }))
    }

    fn prepare_join<'x>(
        &'x self,
        stmt: &SelectStmt,
        core: &SelectCore,
        outer_scopes: &[EvalScope<'_>],
        wanted: Wanted,
    ) -> SqlResult<Option<Prepared<'x, 'a>>> {
        let env = self.make_env();
        let terms = order_terms(stmt, wanted);
        let Some(join) = self.nested_join(core, terms, outer_scopes, &env)? else {
            return Ok(None);
        };
        let NestedJoin {
            columns,
            items,
            order_by,
            outer,
            lookups,
        } = join;
        let Some(answer) = self.answer(&items, &columns, outer_scopes, &env, wanted)? else {
            return Ok(None);
        };
        let mut order = None;
        if !terms.is_empty() {
            if !matches!(answer, Answer::First(_)) {
                return Ok(None);
            }
            let key = |(t, column): (&OrderingTerm, usize)| {
                let explicit = self.order_term(core, t)?.collation;
                let own = columns[column].collation.as_str();
                Some(SortKey {
                    column: Some(column),
                    dir: t.order.unwrap_or(SortOrder::Asc),
                    nulls: t.nulls,
                    collation: self.options.collations.find(explicit.unwrap_or(own))?,
                })
            };
            let Some(keys) = terms.iter().zip(order_by).map(key).collect() else {
                return Ok(None);
            };
            order = Some(Order {
                keys,
                walked: false,
                exact: false,
            });
        }
        let outer = outer.into_iter();
        Ok(Some(Prepared {
            exec: self,
            env,
            columns,
            outer: outer.map(|at| OuterColumn::new(at, outer_scopes)).collect(),
            depth: outer_scopes.len(),
            result: self.result_columns(stmt, &answer, outer_scopes)?,
            answer,
            order,
            rows: RefCell::new(Rows::Join(Box::new(lookups))),
            rows_read: Cell::new(0),
            memo: None,
        }))
    }

    /// What a subquery with these result columns returns, if that can be worked out row by row.
    fn answer<'x>(
        &'x self,
        items: &[ResultColumn],
        columns: &[ScopeColumn],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'x>,
        wanted: Wanted,
    ) -> SqlResult<Option<Answer<'x>>> {
        if wanted == Wanted::Rows {
            let term = |item: &ResultColumn| match item {
                ResultColumn::Expr(re) if is_row_local(&re.expr, self.options) => {
                    Some(Term::new(&re.expr, columns))
                }
                _ => None,
            };
            if let Some(terms) = items.iter().map(term).collect() {
                return Ok(Some(Answer::Rows(terms)));
            }
        }
        Ok(Some(match items {
            [ResultColumn::Expr(re)] if is_row_local(&re.expr, self.options) => {
                Answer::First(Term::new(&re.expr, columns))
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
                    match self.aggregates_in(&re.expr, columns, outer_scopes, env)? {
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
        }))
    }

    fn prepare_each<'x>(
        &'x self,
        stmt: &SelectStmt,
        core: &SelectCore,
        ff: &FromFunction,
        outer_scopes: &[EvalScope<'_>],
        wanted: Wanted,
    ) -> SqlResult<Option<Prepared<'x, 'a>>> {
        let Some(is_tree) = self.each_function(ff) else {
            return Ok(None);
        };
        let condition = core.where_clause.as_ref();
        let parts = ff.args.iter().chain(condition);
        if !order_terms(stmt, wanted).is_empty()
            || !parts.into_iter().all(|e| is_row_local(e, self.options))
        {
            return Ok(None);
        }
        let alias = ff.alias.as_ref().unwrap_or(&ff.name).name.as_str();
        let no_rows = TableValuedResult {
            columns: each_columns(),
            rows: Vec::new(),
        };
        let columns = relation_from_tvf(alias, no_rows).columns;
        let env = self.make_env();
        let Some(answer) = self.answer(&core.columns, &columns, outer_scopes, &env, wanted)? else {
            return Ok(None);
        };
        let mut names = NamesUsed::default();
        for e in &ff.args {
            // These cannot refer to the function's own columns.
            names.note(e, &[], "", outer_scopes)?;
        }
        if let Some(e) = condition {
            names.note(e, &columns, alias, outer_scopes)?;
        }
        if answer.has_values() {
            names.note_results(core, &columns, alias, outer_scopes)?;
        }
        if names.has_unknown {
            return Ok(None);
        }
        let filter = match condition {
            Some(e) => {
                let compiled =
                    CompiledRowPred::try_compile_correlated(e, &columns, outer_scopes, &env)?;
                if compiled.is_none() {
                    return Ok(None);
                }
                compiled
            }
            None => None,
        };
        let source = |e: &Expr| match e {
            Expr::Column(c) => OuterRef::resolve(c, outer_scopes).map(Source::Outer),
            e => Some(Source::Expr(e.clone())),
        };
        let Some(args) = ff.args.iter().map(source).collect() else {
            return Ok(None);
        };
        let needed = names.needed.iter().map(|&i| columns[i].name.to_string());
        Ok(Some(Prepared {
            exec: self,
            env,
            outer: names.outer,
            depth: outer_scopes.len(),
            result: self.result_columns(stmt, &answer, outer_scopes)?,
            answer,
            order: None,
            rows: RefCell::new(Rows::Each(Box::new(EachRows {
                is_tree,
                args,
                needed: needed.collect(),
                filter,
            }))),
            rows_read: Cell::new(0),
            memo: None,
            columns,
        }))
    }

    /// Affinities and collations of the result columns, if the answer has values.
    fn result_columns(
        &self,
        stmt: &SelectStmt,
        answer: &Answer<'_>,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<(Vec<Option<Affinity>>, Vec<ExprCollation>)> {
        if matches!(answer, Answer::Any) {
            return Ok((Vec::new(), Vec::new()));
        }
        let checker = self.child_with_ctes(self.ctes.clone()).with_validate_only();
        let meta = checker.execute_select_stmt_meta(stmt, outer_scopes)?;
        let (_, affinities, collations, _) = split_column_meta(meta);
        Ok((affinities, collations))
    }

    fn prepare_table<'x>(
        &'x self,
        stmt: &SelectStmt,
        core: &SelectCore,
        ft: &FromTable,
        outer_scopes: &[EvalScope<'_>],
        wanted: Wanted,
    ) -> SqlResult<Option<Prepared<'x, 'a>>> {
        let Some(condition) = &core.where_clause else {
            return Ok(None);
        };
        let schema = ft.schema.as_ref().map(|n| n.name.as_str());
        if ft.not_indexed
            || ft.indexed_by.is_some()
            || (schema.is_none() && self.ctes.contains_key(&ft.name.name.to_ascii_lowercase()))
            || !is_valid_schema_name(schema)
            || !is_row_local(condition, self.options)
        {
            return Ok(None);
        }
        let Some(tmeta) = self.catalog.get_table_arc(schema, &ft.name.name)? else {
            return Ok(None);
        };
        let alias = ft.alias.as_ref().unwrap_or(&ft.name).name.clone();
        let columns = Self::build_table_rel_meta(&tmeta, &alias).columns;

        let env = self.make_env();
        let Some(mut answer) = self.answer(&core.columns, &columns, outer_scopes, &env, wanted)? else {
            return Ok(None);
        };

        let fixed = self.fixed_seek(schema, &tmeta, &alias, condition, outer_scopes, &env);
        // What a lookup does not ensure.
        let mut parts = Vec::new();
        collect_and_conjuncts(condition, &mut parts);
        let covered = fixed.as_ref().map_or(&[][..], |f| &f.covered);
        let is_guard = |e: &Expr| {
            let mut of_row = false;
            let looked = rewrite_columns(&mut e.clone(), &mut |c| {
                of_row |= find_column(c, &columns, &[], &[]).is_some();
                Ok(None)
            });
            looked.is_ok() && !of_row && !may_fail(e)
        };
        let of_no_row: Vec<bool> = parts.iter().map(|e| is_guard(e)).collect();
        let pick = |wanted: &dyn Fn(usize) -> bool| {
            all_of((parts.iter().enumerate()).filter_map(|(i, e)| wanted(i).then_some(*e)))
        };
        let guard = pick(&|i| of_no_row[i]);
        let rest = pick(&|i| !of_no_row[i] && !covered.contains(&i));
        let of_row = pick(&|i| !of_no_row[i]);

        // Every name has to be a column, of the table or of an enclosing query.
        let mut needed = Vec::new();
        let terms = order_terms(stmt, wanted);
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
        let mut names = NamesUsed {
            needed,
            ..NamesUsed::default()
        };
        if let Some(rest) = &rest {
            names.note(rest, &columns, &alias, outer_scopes)?;
        }
        if answer.has_values() {
            names.note_results(core, &columns, &alias, outer_scopes)?;
        }
        let mut needed = std::mem::take(&mut names.needed);
        names.note(condition, &columns, &alias, outer_scopes)?;
        let needed_to_scan = names.needed;
        let outer = names.outer;
        if names.has_unknown {
            return Ok(None);
        }
        needed.sort_unstable();

        let seek = fixed.and_then(|fixed| self.seek_of(fixed, outer_scopes, &env));
        let access = match seek {
            Some(mut seek) => {
                let pk = self.key_of_table(schema, &tmeta)?;
                // The same index as without a probe, so that rows with equal keys come in the
                // same order.
                let first = self.first_rows_of_table(core, terms, 1, &tmeta, &alias);
                let sorted = first.as_ref().and_then(|first| {
                    seek.hint = hint_in_order(&tmeta, pk.as_ref(), &seek.hint, &first.order)?;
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
                        to_first_value = hint_in_order(&tmeta, pk.as_ref(), &seek.hint, &by_value)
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
        let filter = if matches!(access, Access::Lookup(..)) {
            rest.as_ref()
        } else {
            if order.is_some() {
                return Ok(None);
            }
            needed.extend(needed_to_scan);
            needed.sort_unstable();
            needed.dedup();
            of_row.as_ref()
        };
        let stops = matches!(&answer, Answer::Rows(terms)
            if !filter.is_some_and(may_fail)
                && terms.iter().all(|t| matches!(t, Term::Column(_))));
        let compile = |e: Option<&Expr>, columns: &[ScopeColumn]| {
            let Some(e) = e else { return Ok(Some(None)) };
            let compiled = CompiledRowPred::try_compile_correlated(e, columns, outer_scopes, &env)?;
            Ok::<_, SqlError>(compiled.map(Some))
        };
        let (Some(guard), Some(filter)) =
            (compile(guard.as_ref(), &[])?, compile(filter, &columns)?)
        else {
            return Ok(None);
        };
        Ok(Some(Prepared {
            exec: self,
            env,
            columns,
            outer,
            depth: outer_scopes.len(),
            result: self.result_columns(stmt, &answer, outer_scopes)?,
            answer,
            order,
            rows: RefCell::new(Rows::Table(Box::new(TableRows {
                schema: schema.map(str::to_string),
                table: ft.name.name.clone(),
                alias,
                tmeta,
                condition: condition.clone(),
                needed,
                guard,
                filter,
                stops,
                access,
            }))),
            rows_read: Cell::new(0),
            memo: None,
        }))
    }
}

impl<'x> Prepared<'x, '_> {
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
            Term::Column(i) => {
                let is_json = EvalScope::simple(&self.columns, row).is_json(*i);
                Ok((Cow::Borrowed(&row[*i]), is_json))
            }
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

    /// The number of rows that pass the condition. `None` if they have to be counted in another way.
    fn count_rows(
        &self,
        outer_scopes: &[EvalScope<'_>],
        rows: &mut Rows<'x>,
    ) -> SqlResult<Option<u64>> {
        match rows {
            Rows::Table(t) => {
                if !self.passes_guard(&mut t.guard, outer_scopes)? {
                    return Ok(Some(0));
                }
                if let (Access::Lookup(lookup, seek), None) = (&mut t.access, &t.filter) {
                    match seek.renew(outer_scopes, (&[], &[]), &self.env) {
                        Ready::Yes => {}
                        Ready::NoRows => return Ok(Some(0)),
                        Ready::Failed => return Ok(None),
                    }
                    let counted = lookup.count(&seek.hint, self.exec.options.meter.as_deref())?;
                    if counted.is_some() {
                        return Ok(counted);
                    }
                }
            }
            Rows::Join(j) => {
                self.rows_read.set(self.rows_read.get() + ROWS_PER_RUN);
                return j.count(self.exec, &self.env, outer_scopes, &self.columns);
            }
            Rows::Each(_) => {}
        }
        let mut n = 0;
        let usable = self.for_each_row(outer_scopes, rows, false, &mut |_, _| {
            n += 1;
            Ok(true)
        })?;
        Ok(usable.then_some(n))
    }

    fn for_each_element(
        &self,
        outer_scopes: &[EvalScope<'_>],
        each: &mut EachRows<'x>,
        f: &mut VisitRow<'_>,
    ) -> SqlResult<bool> {
        let args = each.args.iter().map(|arg| {
            Ok(match arg {
                Source::Outer(at) => Cow::Borrowed(at.value(outer_scopes)),
                Source::Constant(v) => Cow::Borrowed(v),
                Source::Expr(e) => Cow::Owned(eval_expr(e, outer_scopes, &self.env)?),
            })
        });
        let args = args.collect::<SqlResult<Vec<Cow<'_, SqlValue>>>>()?;
        let needed: Vec<&str> = each.needed.iter().map(String::as_str).collect();
        if let Some(filter) = &mut each.filter {
            filter.bind(outer_scopes);
        }
        for row in each_rows(each.is_tree, &args, &self.env.fn_ctx, Some(&needed))? {
            self.exec.charge_steps(1)?;
            if let Some(filter) = &mut each.filter {
                if !filter.eval_correlated(&row, outer_scopes, &self.env)? {
                    continue;
                }
            }
            if !f(None, &row)? {
                break;
            }
        }
        Ok(true)
    }

    fn passes_guard(
        &self,
        guard: &mut Condition<'x>,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<bool> {
        let Some(guard) = guard else {
            return Ok(true);
        };
        guard.bind(outer_scopes);
        guard.eval_correlated(&[], outer_scopes, &self.env)
    }

    /// Are values that `DISTINCT` takes for equal the same in every comparison?
    fn has_exact_values(&self) -> bool {
        let is_exact = |t: &Term| match t {
            Term::Column(i) => {
                let c = &self.columns[*i];
                matches!(c.affinity, Affinity::Text | Affinity::Integer | Affinity::Numeric)
                    && c.collation.eq_ignore_ascii_case("BINARY")
            }
            Term::Expr(_) => false,
        };
        matches!(&self.answer, Answer::Rows(terms) if terms.iter().all(is_exact))
    }

    /// Call `f` for the rows that pass the condition until it returns false. The result is false if
    /// this cannot be used for this outer row. `ordered`: it matters which rows come first.
    fn for_each_row(
        &self,
        outer_scopes: &[EvalScope<'_>],
        rows: &mut Rows<'x>,
        ordered: bool,
        f: &mut VisitRow<'_>,
    ) -> SqlResult<bool> {
        let TableRows {
            schema,
            table,
            alias,
            tmeta,
            condition,
            needed,
            guard,
            filter,
            stops: _,
            access,
        } = match rows {
            Rows::Table(t) => t.as_mut(),
            Rows::Join(j) => {
                self.rows_read.set(self.rows_read.get() + ROWS_PER_RUN);
                return j.visit(self.exec, &self.env, outer_scopes, &self.columns, ordered, f);
            }
            Rows::Each(e) => {
                self.rows_read.set(self.rows_read.get() + ROWS_PER_RUN);
                return self.for_each_element(outer_scopes, e, f);
            }
        };
        if !self.passes_guard(guard, outer_scopes)? {
            return Ok(true);
        }
        if let Access::Seek(seek) | Access::Lookup(_, seek) = access {
            match seek.renew(outer_scopes, (&[], &[]), &self.env) {
                Ready::Yes => {}
                Ready::NoRows => return Ok(true),
                Ready::Failed => return Ok(false),
            }
        }
        if let Some(filter) = filter {
            filter.bind(outer_scopes);
        }
        let mut visit = |rowid: Option<i64>, row: &[SqlValue]| {
            self.exec.charge_steps(1)?;
            self.rows_read.set(self.rows_read.get() + 1);
            if let Some(filter) = filter {
                if !filter.eval_correlated(row, outer_scopes, &self.env)? {
                    return Ok(true);
                }
            }
            f(rowid, row)
        };
        let meter = self.exec.options.meter.as_deref();
        let schema = schema.as_deref();
        let planned;
        let hint = match access {
            Access::Lookup(lookup, seek) => {
                lookup.visit(&seek.hint, meter, &mut visit)?;
                return Ok(true);
            }
            Access::Seek(seek) => &seek.hint,
            Access::Plan => {
                planned = self.exec.extract_scan_hint(
                    schema,
                    tmeta,
                    alias,
                    condition,
                    true,
                    outer_scopes,
                    &self.env,
                );
                &planned
            }
        };
        let catalog = self.exec.catalog;
        catalog.visit_table(schema, table, hint, Some(needed), meter, &mut visit)?;
        Ok(true)
    }
}

impl Probe for Prepared<'_, '_> {
    fn columns(&self) -> (&[Option<Affinity>], &[ExprCollation]) {
        (&self.result.0, &self.result.1)
    }

    fn each_row(
        &self,
        outer_scopes: &[EvalScope<'_>],
        f: &mut dyn FnMut(&[Cow<'_, SqlValue>]) -> SqlResult<bool>,
    ) -> SqlResult<bool> {
        let Answer::Rows(terms) = &self.answer else {
            // Aggregates have one row.
            return match self.first_row(outer_scopes, false)? {
                Probed::NoRow => Ok(true),
                Probed::Row(v) => f(&[Cow::Owned(v)]).map(|_| true),
                Probed::Unsuited => Ok(false),
            };
        };
        if !suits(&self.outer, self.depth, outer_scopes) {
            return Ok(false);
        }
        let Ok(mut rows) = self.rows.try_borrow_mut() else {
            return Ok(false);
        };
        self.exec.charge_steps(1)?;
        let may_stop = matches!(&*rows, Rows::Table(t) if t.stops);
        self.for_each_row(outer_scopes, &mut rows, false, &mut |_, row| {
            let value = |t| Ok(self.tagged_value(t, row, outer_scopes)?.0);
            let goes_on = match terms.as_slice() {
                [term] => f(&[value(term)?])?,
                terms => f(&terms.iter().map(value).collect::<SqlResult<Vec<_>>>()?)?,
            };
            Ok(goes_on || !may_stop)
        })
    }

    fn first_row(&self, outer_scopes: &[EvalScope<'_>], exists: bool) -> SqlResult<Probed> {
        let is_aggregate = matches!(self.answer, Answer::CountRows | Answer::Aggregates(_));
        if !suits(&self.outer, self.depth, outer_scopes)
            || (exists && is_aggregate)
            || (!exists && matches!(self.answer, Answer::Any))
            || matches!(self.answer, Answer::Rows(_))
        {
            return Ok(Probed::Unsuited);
        }
        let Some(memo) = &self.memo else {
            return self.run_first_row(outer_scopes, exists);
        };
        let known = memo.borrow_mut().find(&self.outer, outer_scopes, exists)?;
        if let Some(known) = known {
            self.exec.charge_steps(1)?;
            return Ok(known);
        }
        let before = self.rows_read.get();
        let result = self.run_first_row(outer_scopes, exists)?;
        let rows_read = self.rows_read.get() - before;
        let mut memo = memo.borrow_mut();
        memo.add(&self.outer, outer_scopes, &result, rows_read)?;
        Ok(result)
    }

    fn forget(&self) {
        if let Some(memo) = &self.memo {
            memo.borrow_mut().forget();
        }
    }
}

impl Prepared<'_, '_> {
    /// See [`Probe::first_row`].
    fn run_first_row(&self, outer_scopes: &[EvalScope<'_>], exists: bool) -> SqlResult<Probed> {
        let Ok(mut rows) = self.rows.try_borrow_mut() else {
            return Ok(Probed::Unsuited);
        };
        self.exec.charge_steps(1)?;
        match &self.answer {
            Answer::First(term) if self.order.is_some() && !exists => {
                let mut best = Best::default();
                let order = self.order.as_ref().expect("there is an order");
                let usable = self.for_each_row(outer_scopes, &mut rows, false, &mut |rowid, row| {
                    order.offer(&mut best, rowid, row, || self.value(term, row, outer_scopes))
                })?;
                // The join planner knows which row comes first.
                if !usable || (best.tied && matches!(*rows, Rows::Join(_))) {
                    return Ok(Probed::Unsuited);
                }
                Ok(best.value.map_or(Probed::NoRow, Probed::Row))
            }
            Answer::Any | Answer::First(_) | Answer::Rows(_) => {
                let mut found = Probed::NoRow;
                let usable = self.for_each_row(outer_scopes, &mut rows, !exists, &mut |_, row| {
                    found = Probed::Row(match &self.answer {
                        Answer::First(term) if !exists => self.value(term, row, outer_scopes)?,
                        _ => SqlValue::Null,
                    });
                    Ok(false)
                })?;
                Ok(if usable { found } else { Probed::Unsuited })
            }
            Answer::CountRows => {
                let n = self.count_rows(outer_scopes, &mut rows)?;
                Ok(n.map_or(Probed::Unsuited, |n| {
                    Probed::Row(SqlValue::Int(i64::try_from(n).unwrap_or(i64::MAX)))
                }))
            }
            Answer::Aggregates(aggregates) => {
                let calls = &aggregates.calls;
                let mut running = calls
                    .iter()
                    .map(|call| self.start(call))
                    .collect::<SqlResult<Vec<_>>>()?;
                let mut mem = self.exec.make_mem_guard();
                let ordered = !calls.iter().all(Call::only_counts);
                let usable = self.for_each_row(outer_scopes, &mut rows, ordered, &mut |_, row| {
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
        wanted: Wanted,
    ) -> Option<Rc<dyn Probe + '_>> {
        match self.prepare(stmt, outer_scopes, wanted).ok()? {
            Some(probe) => Some(Rc::new(probe)),
            None if wanted == Wanted::FirstRow => self.remember(stmt, outer_scopes).ok()?,
            None => None,
        }
    }
}
