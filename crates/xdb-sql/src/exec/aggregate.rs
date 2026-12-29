//! `GROUP BY` and aggregate functions over rows that come one at a time and are not kept.
//!
//! Groups are found by hashing, so they are in the order of their first rows. What is kept for
//! each is its key, the state of every aggregate and, if columns are used outside of them, one
//! row. Queries this has no form for ([`QueryExec::online_aggregation`] says which) have their
//! rows collected and go through the rest of [`QueryExec::eval_aggregation`].

use std::borrow::Cow;
use std::sync::Arc;

use xdb_parser::FromTable;

use super::hashing::{charge_looks, finish, hash_value, mix, Equality, KeyIndex};
use super::ordered::{hint_in_order, index_in_order, walk_budget};
use super::probe::all_of;
use super::*;
use crate::catalog::{ColumnMeta, IndexedValue, TableMeta, VisitRow};

/// One row for each group, and the results of its aggregates.
pub(super) type GroupedRows = (Vec<Vec<SqlValue>>, Vec<PrecomputedRow>);
type Aliases = Vec<(SharedStr, SqlValue, Affinity, SharedStr)>;

const AGGREGATE_IN_GROUP_BY: &str = "aggregate functions are not allowed in the GROUP BY clause";
/// Bytes to charge for the state of an aggregate, the same on all platforms.
const STATE_BYTES: u64 = 80;

/// A table whose rows are read one at a time.
pub(super) struct ScannedTable<'p> {
    ft: &'p FromTable,
    alias: &'p str,
    tmeta: Arc<TableMeta>,
    /// The columns, without any rows.
    pub(super) rel: Relation,
    /// How many of the last columns hold the rowid.
    slots: usize,
    /// The columns to read, or `None` for all.
    needed: Option<Vec<usize>>,
}

/// What is known of the function that rows are passed to.
#[derive(Clone, Copy, Default)]
pub(super) struct Visitor<'v> {
    /// The columns it uses, if it is known which of those of the query these are.
    used: Option<&'v [usize]>,
    /// The steps to charge for each of its rows.
    steps: u64,
}

/// The aggregates of a query, once for each place where one is used.
pub(super) struct AggregateCalls<'p> {
    pub(super) all: Vec<&'p FunctionExpr>,
    /// The `min()` or `max()` whose row columns outside of any aggregate come from. Without one,
    /// that is the first row of the group.
    pub(super) bare_row: Option<usize>,
}

/// What the rows of a query are grouped by.
pub(super) struct Grouping {
    /// `GROUP BY` terms, with the results that positions stand for.
    pub(super) terms: Vec<Expr>,
    pub(super) collations: Vec<SharedStr>,
    /// The results with a name that terms can use, without values.
    aliases: Aliases,
}

/// A value of each row.
enum Input<'p, 'env> {
    Column(usize),
    Expr(RowExpr<'p, 'env>),
}

impl<'p, 'env> Input<'p, 'env> {
    pub(super) fn new(
        expr: &'p Expr,
        rel: &Relation,
        scopes: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> Self {
        match direct_column(expr, rel) {
            Some(index) if !rel.columns[index].holds_json => Self::Column(index),
            _ => Self::Expr(RowExpr::new(expr, scopes, env)),
        }
    }

    /// The value for `row`, which is also in the last of `scopes`, and whether it is JSON.
    pub(super) fn value<'r>(
        &'r self,
        row: &'r [SqlValue],
        scopes: &'r [EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<(Cow<'r, SqlValue>, bool)> {
        match self {
            Self::Column(index) => Ok((Cow::Borrowed(&row[*index]), false)),
            Self::Expr(e) => e.eval_ref(scopes, env),
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Count,
    Sum(SumKind),
    Extreme { max: bool },
    Other,
}

struct Call<'p, 'env> {
    call: &'p FunctionExpr,
    kind: Kind,
    filter: Option<RowExpr<'p, 'env>>,
    args: Vec<Input<'p, 'env>>,
    /// Of the first argument.
    collation: Option<&'env Collation>,
    /// For `DISTINCT`.
    distinct: Option<Equality<'env>>,
    /// Does `NULL` count as a value for `DISTINCT`?
    keeps_null: bool,
}

/// A place where the result of an aggregate is used.
struct Place<'p> {
    call: &'p FunctionExpr,
    kind: Kind,
    /// Number of the state.
    state: usize,
    /// No later place uses that state.
    last: bool,
}

enum State {
    Count(i64),
    Sum(SumAcc),
    /// The value, and whether it is JSON.
    Extreme(Option<SqlValue>, bool),
    Other(Box<dyn AggregateAcc>),
}

/// The values that an aggregate with `DISTINCT` has seen, and in which group.
#[derive(Default)]
struct Seen {
    index: KeyIndex,
    values: Vec<(usize, SqlValue)>,
}

struct Plan<'p, 'env> {
    options: &'p QueryOptions,
    env: &'p EvalEnv<'env>,
    core: &'p SelectCore,
    rel: &'p Relation,
    expanded: &'p [ProjectedItem<'p>],
    outer_scopes: &'p [EvalScope<'p>],
    keys: Vec<(Input<'p, 'env>, Equality<'env>)>,
    /// Each different aggregate once.
    calls: Vec<Call<'p, 'env>>,
    places: Vec<Place<'p>>,
    /// Number of the state that decides which row is kept, if it is not the group's first.
    bare_row: Option<usize>,
    /// Is a row of each group needed?
    keeps_row: bool,
    /// Results that are the value of a key.
    key_items: Vec<(usize, &'p Expr)>,
    /// Steps to charge for a row, apart from those of expressions.
    steps: u64,
    /// There is no more to it than rows to count and columns to count or add up.
    is_plain: bool,
}

struct Groups<'p> {
    index: KeyIndex,
    /// The keys of all groups, one group after the other. The same goes for `states`.
    keys: Vec<SqlValue>,
    states: Vec<State>,
    /// For each group its row, which is empty if there is none.
    rows: Vec<Vec<SqlValue>>,
    /// For each of `Plan::calls`.
    seen: Vec<Seen>,
    /// Has no row been added yet?
    untouched: bool,
    mem: MemoryGuard<'p>,
}

/// See the [module](self).
pub(super) struct OnlineAggregation<'p, 'env> {
    plan: Plan<'p, 'env>,
    groups: Groups<'p>,
    key: Vec<SqlValue>,
    args: Vec<SqlValue>,
}

/// What is left of `condition` without the parts `met`, counted as [`collect_and_conjuncts`] lists
/// them. `None` if there are no such parts, or if the rest is better not taken apart.
fn rest_of(condition: &Expr, met: &[usize]) -> Option<Option<Expr>> {
    if met.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    collect_and_conjuncts(condition, &mut parts);
    let rest = parts.iter().enumerate().filter(|(i, _)| !met.contains(i));
    let rest: Vec<&Expr> = rest.map(|(_, part)| *part).collect();
    // The results of subqueries are kept for the expression they belong to.
    let is_plain = |part: &&Expr| collect_expr_col_names_no_subquery(part, &mut Vec::new());
    rest.iter().all(is_plain).then(|| all_of(rest.iter().copied()))
}

impl QueryExec<'_> {
    /// The groups of a query with aggregates on a single table, whose rows are not collected.
    /// `None`, before any is read, if there is no such way.
    #[allow(clippy::type_complexity)]
    pub(super) fn try_streaming_aggregate<'q>(
        &self,
        core: &'q SelectCore,
        outer_order_by: Option<&[OrderingTerm]>,
        needed_col_names: Option<&[&str]>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> SqlResult<Option<(Relation, Vec<ProjectedItem<'q>>, Vec<Vec<SqlValue>>, Vec<PrecomputedRow>)>>
    {
        if !self.is_aggregate_query(core) || core.windows.is_some() || core.from_first {
            return Ok(None);
        }
        let Some(source) = self.scanned_table(core, needed_col_names)? else {
            return Ok(None);
        };
        let rel = &source.rel;
        let expanded = expand_result_columns(self, core, rel)?;
        let order_by = outer_order_by.unwrap_or(&[]).iter().map(|t| &t.expr);
        let evaluated = expanded.iter().map(|p| &*p.expr).chain(&core.having);
        if evaluated.chain(order_by).any(expr_contains_window) {
            return Ok(None);
        }

        let mut compiled = match &core.where_clause {
            Some(e) => self.row_filter(rel, e, outer_scopes, env)?,
            None => None,
        };
        let mut scopes = outer_scopes.to_vec();
        scopes.push(rel.scope(&[]));
        for item in expanded.iter().filter(|p| p.direct_col.is_none()) {
            self.validate_expr_and_subqueries(&item.expr, &scopes)?;
        }
        let calls = self.aggregate_calls(core, &expanded, outer_order_by, &[])?;
        let grouping = self.grouping(core, rel, &expanded, outer_scopes, env)?;
        let Some(mut online) = self.online_aggregation(
            core,
            rel,
            &expanded,
            outer_order_by,
            &calls,
            &grouping,
            outer_scopes,
            env,
        )?
        else {
            return Ok(None);
        };
        let validate = || {
            self.validate_grouping(core, rel, &expanded, &grouping, &calls, outer_scopes, env)
        };
        let validated = grouping.may_leave_parts_out(core, &calls);
        if validated {
            validate()?;
        }

        let values = match online.single_column() {
            Some((column, order_matters)) => {
                let collations = online.collations();
                let counts = online.counts_rows();
                self.values_of_column(core, &source, column, &collations, order_matters, counts)?
            }
            None => None,
        };
        if let Some((column, values)) = values {
            let mut row = vec![SqlValue::Null; source.rel.columns.len()];
            for v in values {
                self.charge_steps(1)?;
                row[column] = v.value;
                online.add(&row, i64::try_from(v.count).unwrap_or(i64::MAX))?;
            }
        } else if let Some(row) =
            self.extreme_row(core, &source, &online, &mut compiled, outer_scopes, env)?
        {
            online.add(&row, 1)?;
        } else {
            let used = online.columns_used();
            let visitor = Visitor {
                used: used.as_deref(),
                steps: online.plan.steps,
            };
            self.visit_where(core, &source, compiled, visitor, outer_scopes, env, &mut |row| {
                online.add_charged(row, 1)?;
                Ok(true)
            })?;
        }
        if online.groups.untouched && !validated {
            validate()?;
        }
        let (rows, results) = online.finish()?;
        Ok(Some((source.rel, expanded, rows, results)))
    }

    /// Does the query have `GROUP BY` or, outside of a `*`, an aggregate?
    pub(super) fn is_aggregate_query(&self, core: &SelectCore) -> bool {
        core.group_by.is_some()
            || core.group_by_all
            || core.columns.iter().any(|item| match item {
                ResultColumn::Expr(e) => expr_contains_aggregate(&e.expr, self.options),
                _ => false,
            })
    }

    /// The table that a query reads, if that is all there is in `FROM`.
    pub(super) fn scanned_table<'p>(
        &self,
        core: &'p SelectCore,
        needed_col_names: Option<&[&str]>,
    ) -> SqlResult<Option<ScannedTable<'p>>> {
        let Some(FromSource::Table(ft)) = &core.from else {
            return Ok(None);
        };
        let schema = ft.schema.as_ref().map(|n| n.name.as_str());
        let name = ft.name.name.as_str();
        if (schema.is_none() && self.ctes.contains_key(&name.to_ascii_lowercase()))
            || !is_valid_schema_name(schema)
        {
            return Ok(None);
        }
        let Some(tmeta) = self.catalog.get_table_arc(schema, name)? else {
            return Ok(None);
        };
        let alias = ft.alias.as_ref().unwrap_or(&ft.name).name.as_str();
        let where_expr = core.where_clause.as_ref();
        Self::validate_table_indexed_by(&tmeta, ft.indexed_by.as_ref(), where_expr, alias)?;
        let (rel, slots) = Self::table_relation(&tmeta, alias, needed_col_names);
        let needed = Self::needed_column_indices(&tmeta, needed_col_names);
        Ok(Some(ScannedTable {
            ft,
            alias,
            tmeta,
            rel,
            slots,
            needed,
        }))
    }

    /// The different values of a column, if there is an index to find them with, in the order of
    /// the first rows that have them unless `order_matters` is `false`. `None` if the query needs
    /// more than that, or if the index takes values for the same that differ by `collations`, of
    /// which `None` stands for any that is not built in.
    #[allow(clippy::type_complexity)]
    pub(super) fn values_of_column(
        &self,
        core: &SelectCore,
        source: &ScannedTable<'_>,
        column: usize,
        collations: &[Option<BuiltinCollation>],
        order_matters: bool,
        with_counts: bool,
    ) -> SqlResult<Option<(usize, Vec<IndexedValue>)>> {
        let ScannedTable { ft, tmeta, .. } = source;
        if core.where_clause.is_some()
            || ft.not_indexed
            || ft.indexed_by.is_some()
            || source.slots > 0
            || source.needed.as_deref() != Some(&[column])
        {
            return Ok(None);
        }
        let schema = ft.schema.as_ref().map(|n| n.name.as_str());
        let pk = self.key_of_table(schema, tmeta)?;
        let usable = pk.iter().chain(&tmeta.indexes).filter(|ix| {
            // Without rowids, only the primary key has the order of the table.
            let has_order = tmeta.has_rowid
                || pk.as_ref().is_some_and(|pk| std::ptr::eq(pk, *ix));
            let tells_apart = |name: &str| {
                let own = self.options.collations.find(name).and_then(Equality::new);
                own.is_some_and(|own| {
                    let same = |c: &Option<_>| *c == Some(own.kind);
                    own.kind == BuiltinCollation::Binary || collations.iter().all(same)
                })
            };
            !ix.partial
                && ix.key_columns.first() == Some(&Some(column))
                && (has_order || !order_matters)
                && tells_apart(&ix.key_collations[0])
        });
        let Some(index) = usable.min_by_key(|ix| ix.key_columns.len()) else {
            return Ok(None);
        };
        let (name, meter) = (&index.name, self.options.meter.as_deref());
        let values =
            (self.catalog).values_in_index(schema, name, order_matters, with_counts, meter)?;
        Ok(values.map(|values| (column, values)))
    }

    /// The row with the result of a `min()` or `max()` that is the only aggregate, found by going
    /// through the rows in the order of its column. `None` if there is no such row or way.
    fn extreme_row<'env>(
        &self,
        core: &SelectCore,
        source: &ScannedTable<'_>,
        online: &OnlineAggregation<'_, 'env>,
        compiled: &mut Option<CompiledRowPred<'_, 'env>>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<Option<Vec<SqlValue>>> {
        let ScannedTable { ft, tmeta, .. } = source;
        let Some((column, collation, desc)) = online.extreme_column() else {
            return Ok(None);
        };
        if ft.indexed_by.is_some() {
            return Ok(None);
        }
        let order = RowOrder {
            // The columns after those of the table are its rowid.
            column: Some(column).filter(|&i| i < tmeta.columns.len()),
            collation: collation.name(),
            desc,
        };
        let schema = ft.schema.as_ref().map(|n| n.name.as_str());
        let hint = self.hint_for(core, source, outer_scopes, env);
        let pk = self.key_of_table(schema, tmeta)?;
        let walk = hint_in_order(tmeta, pk.as_ref(), &hint, &order).or_else(|| {
            let all = matches!(hint, TableScanHint::FullScan);
            all.then(|| index_in_order(tmeta, &order, false))?
        });
        let Some(walk) = walk else {
            return Ok(None);
        };
        let by_index = matches!(walk, TableScanHint::IndexOrder { .. });
        if by_index && ft.not_indexed {
            return Ok(None);
        }
        let rows = || self.catalog.estimate_table_rows(schema, &ft.name.name);
        let mut budget = walk_budget(&walk, if by_index { rows() } else { None });
        let mut found = None;
        let condition = core.where_clause.as_ref();
        let mut accept = self.accept_where(condition, source, compiled, 0, outer_scopes, env, |row| {
            // NULL is the lowest value, and does not count.
            if row[column].is_null() {
                return Ok(!desc);
            }
            found = Some(row.to_vec());
            Ok(false)
        });
        self.catalog.visit_table_ordered(
            schema,
            &ft.name.name,
            &walk,
            &order,
            0,
            source.needed.as_deref(),
            self.options.meter.as_deref(),
            &mut |rowid, vals| {
                budget -= 1;
                Ok(accept(rowid, vals)? && budget > 0)
            },
        )?;
        drop(accept);
        Ok(found)
    }

    /// How to read the rows of a table that `WHERE` may accept.
    fn hint_for(
        &self,
        core: &SelectCore,
        source: &ScannedTable<'_>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> TableScanHint {
        let ScannedTable { ft, tmeta, .. } = source;
        let schema = ft.schema.as_ref().map(|n| n.name.as_str());
        match &core.where_clause {
            Some(e) if !ft.not_indexed => {
                self.extract_scan_hint(schema, tmeta, source.alias, e, true, outer_scopes, env)
            }
            _ => TableScanHint::FullScan,
        }
    }

    /// Passes on to `visit` the rows of a table that meet `condition`. `compiled` is the
    /// [`Self::row_filter`] for them. Such a row costs `steps` more than others.
    #[allow(clippy::too_many_arguments)]
    fn accept_where<'a, 'env>(
        &'a self,
        condition: Option<&'a Expr>,
        source: &'a ScannedTable<'_>,
        compiled: &'a mut Option<CompiledRowPred<'_, 'env>>,
        steps: u64,
        outer_scopes: &'a [EvalScope<'_>],
        env: &'a EvalEnv<'env>,
        mut visit: impl FnMut(&[SqlValue]) -> SqlResult<bool> + 'a,
    ) -> Box<VisitRow<'a>> {
        let mut with_rowid: Vec<SqlValue> = Vec::new();
        Box::new(move |rowid, vals| {
            self.charge_steps(if condition.is_none() { 1 + steps } else { 1 })?;
            let row: &[SqlValue] = if source.slots == 0 {
                vals
            } else {
                with_rowid.clear();
                with_rowid.extend_from_slice(vals);
                let rid = rowid.map_or(SqlValue::Null, SqlValue::Int);
                with_rowid.extend(std::iter::repeat_n(rid, source.slots));
                &with_rowid
            };
            let keep = match condition {
                Some(e) => self.keep_row(&source.rel, compiled, e, row, outer_scopes, env)?,
                None => true,
            };
            if !keep {
                return Ok(true);
            }
            if condition.is_some() && steps > 0 {
                self.charge_steps(steps)?;
            }
            visit(row)
        })
    }

    /// Call `visit` for the rows of a table that `WHERE` accepts, until it returns `false`.
    /// `compiled` is the [`Self::row_filter`] for them.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn visit_where<'e, 'env>(
        &self,
        core: &SelectCore,
        source: &ScannedTable<'_>,
        mut compiled: Option<CompiledRowPred<'e, 'env>>,
        visitor: Visitor<'_>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
        visit: &mut dyn FnMut(&[SqlValue]) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        let ft = source.ft;
        let (schema, name) = (ft.schema.as_ref().map(|n| n.name.as_str()), &ft.name.name);
        let (needed, meter) = (source.needed.as_deref(), self.options.meter.as_deref());
        let condition = core.where_clause.as_ref();
        let (hint, met) = match condition {
            Some(e) if !ft.not_indexed => {
                self.scan_hint_and_covered(schema, &source.tmeta, source.alias, e, outer_scopes, env)
            }
            _ => (TableScanHint::FullScan, Vec::new()),
        };
        if let Some(rest) = condition.and_then(|e| rest_of(e, &met)) {
            let mut compiled = match &rest {
                Some(e) => self.row_filter(&source.rel, e, outer_scopes, env)?,
                None => None,
            };
            let rest = rest.as_ref();
            // The columns of the conditions that are met need not be read.
            let less = visitor.used.map(|used| {
                let mut names = Vec::new();
                if let Some(rest) = rest {
                    collect_expr_col_names_no_subquery(rest, &mut names);
                }
                let columns = source.tmeta.columns.iter().enumerate();
                let is_used = |(i, column): &(usize, &ColumnMeta)| {
                    used.contains(i) || names.iter().any(|n| n.eq_ignore_ascii_case(&column.name))
                };
                columns.filter(is_used).map(|(i, _)| i).collect::<Vec<_>>()
            });
            let needed = less.as_deref().or(needed);
            let width = source.tmeta.columns.len();
            let tests = compiled.as_ref().map(|pred| pred.column_tests(width));
            let tests = tests.unwrap_or_default();
            let (compiled, visit) = (&mut compiled, &mut *visit);
            let accept = &mut *self.accept_where(
                rest,
                source,
                compiled,
                visitor.steps,
                outer_scopes,
                env,
                visit,
            );
            if (self.catalog).visit_lookup(schema, name, &hint, &tests, needed, meter, accept)? {
                return Ok(());
            }
        }
        let width = source.tmeta.columns.len();
        let tests = compiled.as_ref().map(|pred| pred.column_tests(width));
        let compiled = &mut compiled;
        self.catalog.visit_table_where(
            schema,
            name,
            &hint,
            &tests.unwrap_or_default(),
            needed,
            meter,
            &mut *self.accept_where(
                condition,
                source,
                compiled,
                visitor.steps,
                outer_scopes,
                env,
                visit,
            ),
        )
    }

    /// The aggregates in a query: in its results, `HAVING`, `ORDER BY` and in `more`.
    pub(super) fn aggregate_calls<'p>(
        &self,
        core: &'p SelectCore,
        expanded: &'p [ProjectedItem<'p>],
        outer_order_by: Option<&'p [OrderingTerm]>,
        more: &[&'p Expr],
    ) -> SqlResult<AggregateCalls<'p>> {
        let mut all: Vec<&FunctionExpr> = Vec::new();
        for p in expanded {
            collect_aggregates(&p.expr, self.options, &mut all);
        }
        let having_start = all.len();
        if let Some(having) = &core.having {
            collect_aggregates(having, self.options, &mut all);
        }
        let having_end = all.len();
        for term in outer_order_by.unwrap_or(&[]) {
            collect_aggregates(&term.expr, self.options, &mut all);
        }
        for e in more {
            collect_aggregates(e, self.options, &mut all);
        }
        // Not only when there are rows to call them for.
        for call in &all {
            let order_by = call.order_by.iter().flatten().map(|t| &t.expr);
            for e in call.args.iter().chain(call.filter.as_deref()).chain(order_by) {
                reject_aggregates_and_windows(e, self.options)?;
            }
        }
        // The last `min()` or `max()` counts, where `HAVING` comes last and repeating an earlier
        // call changes nothing.
        let mut extremes: Vec<usize> = Vec::new();
        for i in (0..having_start)
            .chain(having_end..all.len())
            .chain(having_start..having_end)
        {
            if is_min_or_max(all[i]) && !extremes.iter().any(|&e| same_call(all[e], all[i])) {
                extremes.push(i);
            }
        }
        Ok(AggregateCalls {
            bare_row: extremes.last().copied(),
            all,
        })
    }

    /// Resolve `GROUP BY`: `ALL`, positions, and the collations of all terms.
    pub(super) fn grouping(
        &self,
        core: &SelectCore,
        rel: &Relation,
        expanded: &[ProjectedItem<'_>],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> SqlResult<Grouping> {
        let is_aggregate = |e: &Expr| expr_contains_aggregate(e, self.options);
        let mut terms: Vec<Expr> = Vec::new();
        if core.group_by_all {
            let plain = |e: &&Expr| !is_aggregate(e) && !expr_contains_window(e);
            terms.extend(expanded.iter().map(|p| &*p.expr).filter(plain).cloned());
        }
        let listed = core.group_by.as_deref().filter(|_| !core.group_by_all);
        for (i, term) in listed.unwrap_or(&[]).iter().enumerate() {
            if is_aggregate(term) {
                return Err(SqlError::runtime(AGGREGATE_IN_GROUP_BY));
            }
            reject_windows(term)?;
            let Some((position, collation)) = integer_ordinal_with_collation(term) else {
                terms.push(term.clone());
                continue;
            };
            let mut inner = term;
            while let Expr::Collate {
                operand, collation, ..
            } = inner
            {
                env.lookup_collation(&collation.name)?;
                inner = operand;
            }
            let Some(item) = position.checked_sub(1).and_then(|i| expanded.get(i)) else {
                return Err(SqlError::runtime(format!(
                    "{} GROUP BY term out of range - should be between 1 and {}",
                    ordinal_label(i + 1),
                    expanded.len()
                )));
            };
            if is_aggregate(&item.expr) {
                return Err(SqlError::runtime(AGGREGATE_IN_GROUP_BY));
            }
            reject_windows(&item.expr)?;
            let item = Expr::clone(&item.expr);
            terms.push(match collation {
                Some(name) => Expr::Collate {
                    span: term.span(),
                    operand: Box::new(item),
                    collation: xdb_parser::Name {
                        span: term.span(),
                        name: name.to_string(),
                        quote: xdb_parser::QuoteStyle::None,
                    },
                },
                None => item,
            });
        }

        // The names of results with aggregates or windows get errors of their own.
        for term in &terms {
            let Some((name, _)) = bare_unqualified_col_and_coll(term) else {
                continue;
            };
            let named = || {
                expanded.iter().filter(|p| {
                    let alias = p.explicit_alias.as_deref();
                    alias.is_some_and(|a| a.eq_ignore_ascii_case(name))
                })
            };
            if rel.has_unqualified(name) {
                continue;
            }
            if named().any(|p| is_aggregate(&p.expr)) {
                return Err(SqlError::runtime(AGGREGATE_IN_GROUP_BY));
            }
            if named().any(|p| expr_contains_window(&p.expr)) {
                return Err(SqlError::runtime(format!(
                    "misuse of aliased window function {name}"
                )));
            }
        }

        let mut scopes = outer_scopes.to_vec();
        scopes.push(rel.scope(&[]));
        let plain = expanded
            .iter()
            .filter(|p| !is_aggregate(&p.expr) && !expr_contains_window(&p.expr));
        let aliases = aliases_without_values(plain, &scopes);
        if let Some(last) = scopes.last_mut() {
            last.aliases = Some(&aliases);
        }
        let collation_name = |e| expr_collation(e, &scopes).name;
        let collations = terms
            .iter()
            .map(|e| collation_name(e).unwrap_or(SharedStr::BINARY))
            .collect();
        drop(scopes);
        Ok(Grouping {
            terms,
            collations,
            aliases,
        })
    }

    /// Check the names in all parts of the query that are evaluated for rows or groups, for when
    /// there are none, or when a part may be left out.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn validate_grouping(
        &self,
        core: &SelectCore,
        rel: &Relation,
        expanded: &[ProjectedItem<'_>],
        grouping: &Grouping,
        calls: &AggregateCalls<'_>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> SqlResult<()> {
        let mut scopes = outer_scopes.to_vec();
        let mut scope = rel.scope(&[]);
        scope.aliases = Some(&grouping.aliases);
        scopes.push(scope);
        for term in &grouping.terms {
            self.validate_expr_and_subqueries(term, &scopes)?;
        }
        if let Some(having) = &core.having {
            let aliases = aliases_without_values(expanded.iter(), &scopes);
            let mut scopes = outer_scopes.to_vec();
            let mut scope = rel.scope(&[]);
            scope.aliases = Some(&aliases);
            scopes.push(scope);
            self.validate_expr_and_subqueries(having, &scopes)?;
        }
        for call in &calls.all {
            let order_by = call.order_by.iter().flatten().map(|t| &t.expr);
            for e in call.args.iter().chain(call.filter.as_deref()).chain(order_by) {
                self.validate_expr_and_subqueries(e, &scopes)?;
            }
        }
        for window in core.windows.iter().flatten() {
            validate_window_spec_columns(&window.window, &scopes, env.dqs)?;
        }
        Ok(())
    }

    /// Prepare to aggregate rows of `rel`. `None` for queries with one of these:
    ///
    /// - an aggregate with an `ORDER BY` of its own
    /// - values to tell apart under a collation that cannot be hashed
    /// - the name of a result as a part of a `GROUP BY` term
    #[allow(clippy::too_many_arguments)]
    pub(super) fn online_aggregation<'p, 'env>(
        &'p self,
        core: &'p SelectCore,
        rel: &'p Relation,
        expanded: &'p [ProjectedItem<'p>],
        outer_order_by: Option<&'p [OrderingTerm]>,
        calls: &AggregateCalls<'p>,
        grouping: &'p Grouping,
        outer_scopes: &'p [EvalScope<'p>],
        env: &'p EvalEnv<'env>,
    ) -> SqlResult<Option<OnlineAggregation<'p, 'env>>> {
        let mut scopes = outer_scopes.to_vec();
        scopes.push(rel.scope(&[]));

        let mut keys = Vec::with_capacity(grouping.terms.len());
        for (term, collation) in grouping.terms.iter().zip(&grouping.collations) {
            let Some(equality) = Equality::new(env.lookup_collation(collation)?) else {
                return Ok(None);
            };
            // For the value, a collation around a column makes no difference.
            let mut inner = term;
            while let Expr::Collate {
                operand, collation, ..
            } = inner
            {
                env.lookup_collation(&collation.name)?;
                inner = operand;
            }
            let alias_of = |name: &str| {
                let is_named = |p: &&ProjectedItem<'_>| {
                    let alias = p.explicit_alias.as_deref();
                    alias.is_some_and(|a| a.eq_ignore_ascii_case(name))
                };
                let unknown = !rel.has_unqualified(name);
                unknown.then(|| expanded.iter().find(is_named)).flatten()
            };
            if let Some(item) = bare_unqualified_col_and_coll(inner).and_then(|(n, _)| alias_of(n))
            {
                inner = &item.expr;
            } else {
                let mut names = HashSet::new();
                collect_unqualified_col_names(inner, &mut names);
                if names.iter().any(|n| alias_of(n).is_some()) {
                    return Ok(None);
                }
            }
            keys.push((Input::new(inner, rel, &scopes, env), equality));
        }

        let mut different: Vec<Call<'p, 'env>> = Vec::with_capacity(calls.all.len());
        let mut places: Vec<Place<'p>> = Vec::with_capacity(calls.all.len());
        for &call in &calls.all {
            if call.order_by.is_some() {
                return Ok(None);
            }
            let name = call.name.name.as_str();
            let is = |s: &str| name.eq_ignore_ascii_case(s);
            let kind = match call.args.len() {
                0 | 1 if is("count") => Kind::Count,
                1 if is("sum") => Kind::Sum(SumKind::Sum),
                1 if is("total") => Kind::Sum(SumKind::Total),
                1 if is("avg") => Kind::Sum(SumKind::Avg),
                1 if is("min") => Kind::Extreme { max: false },
                1 if is("max") => Kind::Extreme { max: true },
                _ => Kind::Other,
            };
            let place = |state| Place {
                call,
                kind,
                state,
                last: true,
            };
            if let Some(state) = different.iter().position(|c| c.gives(call, kind)) {
                for earlier in places.iter_mut().filter(|p| p.state == state) {
                    earlier.last = false;
                }
                places.push(place(state));
                continue;
            }
            // This also checks the number of arguments.
            self.options
                .functions
                .create_aggregate(name, call.args.len(), call.star)?;
            let collation = match call.args.first() {
                Some(e) => env.lookup_opt_collation(expr_collation(e, &scopes).name.as_deref())?,
                None => None,
            };
            let is_distinct = call.quantifier == Some(DistinctKind::Distinct);
            let mut distinct = None;
            if is_distinct {
                if call.args.len() != 1 {
                    return Ok(None);
                }
                let collation = match collation {
                    Some(c) => c,
                    None => env.lookup_collation("BINARY")?,
                };
                distinct = Equality::new(collation);
                if distinct.is_none() {
                    return Ok(None);
                }
            }
            places.push(place(different.len()));
            different.push(Call {
                call,
                kind,
                filter: call.filter.as_deref().map(|f| RowExpr::new(f, &scopes, env)),
                args: call
                    .args
                    .iter()
                    .map(|a| Input::new(a, rel, &scopes, env))
                    .collect(),
                collation,
                distinct,
                keeps_null: is("json_group_array"),
            });
        }

        let key_items = group_key_items(core, rel, expanded);
        let reads_row = |e: &Expr| self.reads_columns(e, rel);
        let from_key = |e: &Expr| key_items.iter().any(|(_, item)| std::ptr::eq(*item, e));
        let mut terms = outer_order_by.unwrap_or(&[]).iter().map(|t| &t.expr);
        let keeps_row = core.windows.is_some()
            || expanded
                .iter()
                .any(|p| p.direct_col.is_some() || (!from_key(&p.expr) && reads_row(&p.expr)))
            || core.having.as_ref().is_some_and(reads_row)
            || terms.any(reads_row);

        let with_distinct = different.iter().filter(|c| c.distinct.is_some()).count();
        let steps = usize::from(!keys.is_empty()) + different.len() + with_distinct;
        let seen = different.iter().map(|_| Seen::default()).collect();
        let is_column = |input: &Input<'_, '_>| matches!(input, Input::Column(_));
        let is_plain = keys.iter().all(|(key, _)| is_column(key))
            && different.iter().all(|c| {
                matches!(c.kind, Kind::Count | Kind::Sum(_))
                    && c.filter.is_none()
                    && c.distinct.is_none()
                    && c.args.len() <= 1
                    && c.args.iter().all(is_column)
            });
        let mut online = OnlineAggregation {
            plan: Plan {
                options: self.options,
                env,
                core,
                rel,
                expanded,
                outer_scopes,
                keys,
                calls: different,
                bare_row: calls.bare_row.map(|i| places[i].state),
                places,
                keeps_row,
                key_items,
                steps: steps as u64,
                is_plain,
            },
            groups: Groups {
                index: KeyIndex::default(),
                keys: Vec::new(),
                states: Vec::new(),
                rows: Vec::new(),
                seen,
                untouched: true,
                mem: self.make_mem_guard(),
            },
            key: Vec::new(),
            args: Vec::new(),
        };
        if grouping.terms.is_empty() {
            // There is one group even without any rows.
            online.groups.add_group(&online.plan)?;
        }
        Ok(Some(online))
    }

    /// Does evaluating `e` for a group take a row of it, besides the results of aggregates?
    fn reads_columns(&self, e: &Expr, rel: &Relation) -> bool {
        match e {
            Expr::Column(c) => {
                c.table.is_some() || rel.columns.iter().any(|rc| rc.is_named(&c.column.name))
            }
            Expr::Function(f)
                if f.over.is_none()
                    && self
                        .options
                        .functions
                        .is_aggregate(&f.name.name, f.args.len(), f.star) =>
            {
                false
            }
            Expr::Subquery { .. } | Expr::Exists { .. } | Expr::InSelect { .. } => true,
            Expr::InTable { .. } => true,
            _ => xdb_parser::expr_children(e)
                .into_iter()
                .any(|c| self.reads_columns(c, rel)),
        }
    }
}

impl Grouping {
    /// Can part of what is evaluated for each row or group go unevaluated?
    pub(super) fn may_leave_parts_out(
        &self,
        core: &SelectCore,
        calls: &AggregateCalls<'_>,
    ) -> bool {
        let in_calls = calls.all.iter().flat_map(|call| {
            let order_by = call.order_by.iter().flatten().map(|t| &t.expr);
            call.args.iter().chain(call.filter.as_deref()).chain(order_by)
        });
        let mut evaluated = self.terms.iter().chain(&core.having).chain(in_calls);
        evaluated.any(may_leave_parts_out)
    }
}

impl Call<'_, '_> {
    /// Does it have the same state as `call`?
    fn gives(&self, call: &FunctionExpr, kind: Kind) -> bool {
        let same_function = match (self.kind, kind) {
            (Kind::Sum(_), Kind::Sum(_)) => true,
            _ => self.call.name.name.eq_ignore_ascii_case(&call.name.name),
        };
        same_function
            && self.call.star == call.star
            && self.distinct.is_some() == (call.quantifier == Some(DistinctKind::Distinct))
            && self.call.args.len() == call.args.len()
            && self.call.args.iter().zip(&call.args).all(|(a, b)| same_expr(a, b))
            && match (&self.call.filter, &call.filter) {
                (None, None) => true,
                (Some(a), Some(b)) => same_expr(a, b),
                _ => false,
            }
    }
}

impl Groups<'_> {
    /// Add a group without a key or a row. Returns its number.
    fn add_group(&mut self, plan: &Plan<'_, '_>) -> SqlResult<usize> {
        self.mem.reserve(64 + STATE_BYTES * plan.calls.len() as u64)?;
        for call in &plan.calls {
            self.states.push(match call.kind {
                Kind::Count => State::Count(0),
                Kind::Sum(kind) => State::Sum(SumAcc::new(kind)),
                Kind::Extreme { .. } => State::Extreme(None, false),
                Kind::Other => State::Other(plan.options.functions.create_aggregate(
                    &call.call.name.name,
                    call.call.args.len(),
                    call.call.star,
                )?),
            });
        }
        self.rows.push(Vec::new());
        Ok(self.rows.len() - 1)
    }

    /// The group of a row, and whether the row is its first.
    fn of_row(
        &mut self,
        plan: &Plan<'_, '_>,
        key: &mut Vec<SqlValue>,
        row: &[SqlValue],
        scopes: &[EvalScope<'_>],
    ) -> SqlResult<(usize, bool)> {
        if plan.keys.is_empty() {
            return Ok((0, self.untouched));
        }
        // A single key that is a column need not be copied to look for it.
        let key: &[SqlValue] = if let [(Input::Column(index), _)] = plan.keys.as_slice() {
            std::slice::from_ref(&row[*index])
        } else {
            key.clear();
            let mut large = LargeValues::new(plan.env.fn_ctx.meter);
            for (input, _) in &plan.keys {
                let (v, _) = input.value(row, scopes, plan.env)?;
                large.add(&v)?;
                key.push(v.into_owned());
            }
            key
        };
        let hash = key.iter().zip(&plan.keys).fold(0, |h, (v, (_, equality))| {
            hash_value(h, v, equality.kind)
        });
        let hash = finish(hash);
        let (found, looked) = self.index.find(hash, |group| {
            let start = group * key.len();
            let stored = &self.keys[start..start + key.len()];
            let mut pairs = stored.iter().zip(key).zip(&plan.keys);
            pairs.all(|((a, b), (_, equality))| equality.same(a, b))
        });
        charge_looks(plan.options, looked)?;
        if let Some(group) = found {
            return Ok((group, false));
        }
        self.mem.reserve(estimate_row_bytes(key))?;
        self.index.insert(hash);
        self.keys.extend_from_slice(key);
        Ok((self.add_group(plan)?, true))
    }

    /// Make `row` the one to keep for a group.
    fn keep_row(&mut self, group: usize, row: &[SqlValue]) -> SqlResult<()> {
        let kept = &mut self.rows[group];
        let before = estimate_row_bytes(kept);
        self.mem.reserve(estimate_row_bytes(row))?;
        kept.clear();
        kept.extend_from_slice(row);
        self.mem.release(before);
        Ok(())
    }
}

impl Seen {
    /// Is `v` a new value for the group?
    fn add(
        &mut self,
        group: usize,
        v: &SqlValue,
        equality: Equality<'_>,
        options: &QueryOptions,
        mem: &mut MemoryGuard<'_>,
    ) -> SqlResult<bool> {
        let hash = finish(mix(hash_value(0, v, equality.kind), group as u64));
        let (found, looked) = self.index.find(hash, |i| {
            let (in_group, value) = &self.values[i];
            *in_group == group && equality.same(value, v)
        });
        charge_looks(options, looked)?;
        if found.is_some() {
            return Ok(false);
        }
        mem.reserve(estimate_value_bytes(v).saturating_add(32))?;
        self.index.insert(hash);
        self.values.push((group, v.clone()));
        Ok(true)
    }
}

impl OnlineAggregation<'_, '_> {
    /// The column whose different values and their numbers of rows are all this depends on, and
    /// whether the order of the values makes a difference.
    fn single_column(&self) -> Option<(usize, bool)> {
        let plan = &self.plan;
        let mut column = None;
        let mut is_same = |input: &Input<'_, '_>| match input {
            Input::Column(i) => *column.get_or_insert(*i) == *i,
            Input::Expr(_) => false,
        };
        let fits = |call: &Call<'_, '_>, arg_is_same: bool| {
            let once = call.distinct.is_some() || matches!(call.kind, Kind::Extreme { .. });
            call.filter.is_none()
                && match call.args.len() {
                    0 => matches!(call.kind, Kind::Count),
                    1 => arg_is_same && (once || matches!(call.kind, Kind::Count)),
                    _ => false,
                }
        };
        let all_fit = plan.keys.iter().all(|(input, _)| is_same(input))
            && (plan.calls.iter()).all(|call| fits(call, call.args.iter().all(&mut is_same)));
        let only_counts = plan.calls.iter().all(|c| matches!(c.kind, Kind::Count));
        let order_matters = !plan.keys.is_empty() || plan.keeps_row || !only_counts;
        column.filter(|_| all_fit).map(|c| (c, order_matters))
    }

    /// The columns of a row that [`Self::add`] uses. `None` if it may be any.
    fn columns_used(&self) -> Option<Vec<usize>> {
        let plan = &self.plan;
        let inputs = plan.keys.iter().map(|(key, _)| key);
        let inputs = inputs.chain(plan.calls.iter().flat_map(|call| &call.args));
        let column = |input: &Input<'_, '_>| match input {
            Input::Column(i) => Some(*i),
            Input::Expr(_) => None,
        };
        let is_known = plan.is_plain && !plan.keeps_row;
        is_known.then(|| inputs.map(column).collect()).flatten()
    }

    /// If one row has the result, of a `min()` or `max()` of a column: that column, how its values
    /// compare, and whether it is the highest.
    fn extreme_column(&self) -> Option<(usize, BuiltinCollation, bool)> {
        let (true, [call]) = (self.plan.keys.is_empty(), self.plan.calls.as_slice()) else {
            return None;
        };
        match (&call.kind, call.args.as_slice(), &call.filter) {
            (Kind::Extreme { max }, [Input::Column(i)], None) => {
                let kind = match call.collation {
                    Some(Collation::Builtin { kind, .. }) => *kind,
                    Some(_) => return None,
                    None => BuiltinCollation::Binary,
                };
                Some((*i, kind, *max))
            }
            _ => None,
        }
    }

    /// Does it matter how many rows have the same value?
    fn counts_rows(&self) -> bool {
        let counts = |c: &Call<'_, '_>| matches!(c.kind, Kind::Count) && c.distinct.is_none();
        self.plan.calls.iter().any(counts)
    }

    /// The collations by which values of the [`Self::single_column`] are told apart.
    fn collations(&self) -> Vec<Option<BuiltinCollation>> {
        let keys = self.plan.keys.iter().map(|(_, equality)| Some(equality.kind));
        let comparing = |c: &&Call<'_, '_>| {
            c.distinct.is_some() || matches!(c.kind, Kind::Extreme { .. })
        };
        let kind_of = |c: &Call<'_, '_>| c.collation.and_then(Equality::new).map(|e| e.kind);
        keys.chain(self.plan.calls.iter().filter(comparing).map(kind_of)).collect()
    }

    /// Add `times` rows that are all like `row`. More than one only as [`Self::single_column`]
    /// allows.
    pub(super) fn add(&mut self, row: &[SqlValue], times: i64) -> SqlResult<()> {
        charge_steps(self.plan.options, self.plan.steps)?;
        self.add_charged(row, times)
    }

    /// [`Self::add`] when the steps for the rows are charged already.
    fn add_charged(&mut self, row: &[SqlValue], times: i64) -> SqlResult<()> {
        if self.plan.is_plain {
            return self.add_plain(row, times);
        }
        let mut scope = self.plan.rel.scope(&[]);
        scope.values = row;
        match self.plan.outer_scopes {
            [] => self.add_in(row, &[scope], times),
            outer => {
                let mut scopes = outer.to_vec();
                scopes.push(scope);
                self.add_in(row, &scopes, times)
            }
        }
    }

    /// [`Self::add`] if [`Plan::is_plain`].
    fn add_plain(&mut self, row: &[SqlValue], times: i64) -> SqlResult<()> {
        let Self {
            plan, groups, key, ..
        } = self;
        let (group, is_first) = groups.of_row(plan, key, row, &[])?;
        groups.untouched = false;
        let states = &mut groups.states[group * plan.calls.len()..];
        for (call, state) in plan.calls.iter().zip(states) {
            let value = match call.args.first() {
                Some(Input::Column(index)) => Some(&row[*index]),
                _ => None,
            };
            match (state, value) {
                (State::Count(n), None) => *n += times,
                (State::Count(n), Some(v)) => *n += if v.is_null() { 0 } else { times },
                (State::Sum(acc), Some(v)) => {
                    acc.step_value(v, plan.options.collations.encoding());
                }
                _ => {}
            }
        }
        if is_first && plan.keeps_row {
            groups.keep_row(group, row)?;
        }
        Ok(())
    }

    fn add_in(
        &mut self,
        row: &[SqlValue],
        scopes: &[EvalScope<'_>],
        times: i64,
    ) -> SqlResult<()> {
        let Self {
            plan,
            groups,
            key,
            args,
        } = self;
        let (options, env) = (plan.options, plan.env);
        let (group, is_first) = groups.of_row(plan, key, row, scopes)?;
        groups.untouched = false;
        let mut keep = is_first;

        let states = &mut groups.states[group * plan.calls.len()..];
        let mem = &mut groups.mem;
        for (i, (call, state)) in plan.calls.iter().zip(states).enumerate() {
            if let Some(filter) = &call.filter {
                if !filter.is_true(scopes, env)? {
                    continue;
                }
            }
            let Some(first) = call.args.first() else {
                match state {
                    State::Count(n) => *n += times,
                    State::Other(acc) => acc.step(&[], &env.fn_ctx)?,
                    State::Sum(_) | State::Extreme(..) => {}
                }
                continue;
            };
            let (v, is_json) = first.value(row, scopes, env)?;
            if let Some(equality) = call.distinct {
                if (v.is_null() && !call.keeps_null)
                    || !groups.seen[i].add(group, &v, equality, options, mem)?
                {
                    continue;
                }
            }
            let decides_row = match state {
                State::Count(n) => {
                    let times = if call.distinct.is_some() { 1 } else { times };
                    *n += if v.is_null() { 0 } else { times };
                    false
                }
                State::Sum(acc) => {
                    acc.step_value(&v, options.collations.encoding());
                    false
                }
                State::Extreme(best, best_is_json) => {
                    let wanted = match call.kind {
                        Kind::Extreme { max: true } => Ordering::Greater,
                        _ => Ordering::Less,
                    };
                    let is_better = !v.is_null()
                        && best
                            .as_ref()
                            .is_none_or(|b| mem_compare(&v, b, call.collation) == wanted);
                    // While all are `NULL`, the last row counts.
                    let decides = is_better || best.is_none();
                    if is_better {
                        mem.reserve(estimate_value_bytes(&v))?;
                        mem.release(best.as_ref().map_or(0, estimate_value_bytes));
                        *best = Some(v.into_owned());
                        *best_is_json = is_json;
                    }
                    decides
                }
                State::Other(acc) => {
                    let before = options.meter.as_ref().map(|_| acc.heap_bytes());
                    let mut json = u64::from(is_json);
                    if let [_] = call.args.as_slice() {
                        let ctx = env.fn_ctx.with_collation_and_json_mask(call.collation, json);
                        acc.step(std::slice::from_ref(&*v), &ctx)?;
                    } else {
                        args.clear();
                        args.push(v.into_owned());
                        for (n, arg) in call.args.iter().enumerate().skip(1) {
                            let (v, is_json) = arg.value(row, scopes, env)?;
                            if is_json && n < 64 {
                                json |= 1 << n;
                            }
                            args.push(v.into_owned());
                        }
                        let ctx = env.fn_ctx.with_collation_and_json_mask(call.collation, json);
                        acc.step(args, &ctx)?;
                    }
                    if let Some(before) = before {
                        mem.reserve(acc.heap_bytes().saturating_sub(before))?;
                    }
                    !acc.skip_bare_column_load()
                }
            };
            keep |= decides_row && plan.bare_row == Some(i);
        }
        if keep && plan.keeps_row {
            groups.keep_row(group, row)?;
        }
        Ok(())
    }

    /// The groups that `HAVING` accepts.
    pub(super) fn finish(self) -> SqlResult<GroupedRows> {
        let Self {
            plan, mut groups, ..
        } = self;
        let env = plan.env;
        let mut states = std::mem::take(&mut groups.states).into_iter();
        let mut keys = std::mem::take(&mut groups.keys).into_iter();
        let having = Having::new(plan.core, plan.rel, plan.expanded, plan.outer_scopes);

        let mut out_rows = Vec::with_capacity(groups.rows.len());
        let mut out_results = Vec::with_capacity(groups.rows.len());
        let mut key: Vec<SqlValue> = Vec::with_capacity(plan.keys.len());
        let mut done: Vec<State> = Vec::with_capacity(plan.calls.len());
        for row in std::mem::take(&mut groups.rows) {
            charge_steps(plan.options, 1)?;
            done.clear();
            for (call, state) in plan.calls.iter().zip(states.by_ref()) {
                done.push(match state {
                    State::Other(acc) => {
                        let ctx = env.fn_ctx.with_collation_and_json_mask(call.collation, 0);
                        let is_json = acc.is_json();
                        State::Extreme(Some(acc.finalize(&ctx)?), is_json)
                    }
                    state => state,
                });
            }
            let mut results =
                PrecomputedRow::with_capacity(plan.places.len() + plan.key_items.len());
            for place in &plan.places {
                let (v, is_json) = match (&mut done[place.state], place.kind) {
                    (State::Count(n), _) => (Some(SqlValue::Int(*n)), false),
                    (State::Sum(acc), Kind::Sum(kind)) => (Some(acc.value_as(kind)?), false),
                    (State::Extreme(v, is_json), _) if place.last => (v.take(), *is_json),
                    (State::Extreme(v, is_json), _) => (v.clone(), *is_json),
                    (State::Sum(_) | State::Other(_), _) => (None, false),
                };
                let span = place.call.span;
                results.push(span.start, span.end, v.unwrap_or(SqlValue::Null), is_json);
            }
            key.clear();
            key.extend(keys.by_ref().take(plan.keys.len()));
            for (term, item) in &plan.key_items {
                let span = item.span();
                results.push(span.start, span.end, key[*term].clone(), false);
            }
            let row = if row.is_empty() {
                let row = vec![SqlValue::Null; plan.rel.columns.len()];
                groups.mem.reserve(estimate_row_bytes(&row))?;
                row
            } else {
                row
            };
            if !having.accepts(&row, &results, env)? {
                continue;
            }
            groups.mem.reserve(results.heap_bytes())?;
            out_rows.push(row);
            out_results.push(results);
        }
        Ok((out_rows, out_results))
    }
}

/// `HAVING`, if there is one.
pub(super) struct Having<'p> {
    core: &'p SelectCore,
    rel: &'p Relation,
    /// The results it can use by name.
    named: Vec<(&'p str, &'p Expr)>,
    outer_scopes: &'p [EvalScope<'p>],
}

impl<'p> Having<'p> {
    pub(super) fn new(
        core: &'p SelectCore,
        rel: &'p Relation,
        expanded: &'p [ProjectedItem<'p>],
        outer_scopes: &'p [EvalScope<'p>],
    ) -> Self {
        let mut names = HashSet::new();
        if let Some(having) = &core.having {
            collect_unqualified_col_names(having, &mut names);
        }
        let named = expanded
            .iter()
            .filter_map(|p| Some((p.explicit_alias.as_deref()?, &*p.expr)))
            .filter(|(alias, _)| names.contains(&alias.to_ascii_lowercase()))
            .collect();
        Self {
            core,
            rel,
            named,
            outer_scopes,
        }
    }

    pub(super) fn accepts(
        &self,
        row: &[SqlValue],
        results: &PrecomputedRow,
        env: &EvalEnv<'_>,
    ) -> SqlResult<bool> {
        let Some(having) = &self.core.having else {
            return Ok(true);
        };
        let mut scopes = self.outer_scopes.to_vec();
        let mut scope = self.rel.scope(&[]);
        scope.values = row;
        scope.precomputed = Some(&results.slots);
        scope.precomputed_json = Some(&results.is_json);
        scopes.push(scope);
        let mut aliases: Aliases = Vec::with_capacity(self.named.len());
        for (alias, e) in &self.named {
            let v = eval_expr(e, &scopes, env)?;
            let (affinity, collation) = type_of(e, &scopes);
            aliases.push(((*alias).into(), v, affinity, collation));
        }
        if let Some(last) = scopes.last_mut() {
            last.aliases = Some(&aliases);
        }
        let v = eval_expr(having, &scopes, env)?;
        let encoding = env.options.collations.encoding();
        Ok(xdb_core::value::boolean_value_enc(&v, false, encoding))
    }
}

pub(super) fn charge_steps(options: &QueryOptions, steps: u64) -> SqlResult<()> {
    if let Some(meter) = &options.meter {
        meter.charge_steps(steps)?;
    }
    Ok(())
}

fn direct_column(e: &Expr, rel: &Relation) -> Option<usize> {
    match e {
        Expr::Column(c) => {
            resolve_direct_from_col(c, &rel.columns, &rel.using_hidden, &rel.source_ids)
        }
        _ => None,
    }
}

fn type_of(e: &Expr, scopes: &[EvalScope<'_>]) -> (Affinity, SharedStr) {
    let collation = expr_collation(e, scopes).name;
    (
        expr_affinity(e, scopes).unwrap_or(Affinity::None),
        collation.unwrap_or(SharedStr::BINARY),
    )
}

/// The names given to results with `AS`, for a scope to check expressions in.
fn aliases_without_values<'p>(
    items: impl Iterator<Item = &'p ProjectedItem<'p>>,
    scopes: &[EvalScope<'_>],
) -> Aliases {
    items
        .filter_map(|p| {
            let alias = p.explicit_alias.clone()?;
            let (affinity, collation) = type_of(&p.expr, scopes);
            Some((alias, SqlValue::Null, affinity, collation))
        })
        .collect()
}

/// Do `a` and `b` have the same value for any row? (`false` when unsure.)
fn same_expr(a: &Expr, b: &Expr) -> bool {
    fn same_names(a: &Expr, b: &Expr) -> bool {
        if let (Expr::Column(a), Expr::Column(b)) = (a, b) {
            let table = |c: &xdb_parser::ColumnRef| c.table.as_ref().map(|t| t.name.clone());
            return a.column.name == b.column.name
                && a.column.quote == b.column.quote
                && a.schema.is_none()
                && b.schema.is_none()
                && table(a) == table(b);
        }
        let (a, b) = (xdb_parser::expr_children(a), xdb_parser::expr_children(b));
        a.len() == b.len() && a.into_iter().zip(b).all(|(a, b)| same_names(a, b))
    }
    crate::eval::expr_structural_eq_ci(a, b) && same_names(a, b)
}

/// The results that are the same as a `GROUP BY` term, with the number of the term. They have the
/// value of the group's first row, even if a `min()` or `max()` chooses another one for columns:
/// equal keys can still differ in type or case.
pub(super) fn group_key_items<'p>(
    core: &SelectCore,
    rel: &Relation,
    expanded: &'p [ProjectedItem<'p>],
) -> Vec<(usize, &'p Expr)> {
    let item_of = |term: &Expr| -> Option<&'p ProjectedItem<'p>> {
        if let Some((position, _)) = integer_ordinal_with_collation(term) {
            return expanded.get(position.wrapping_sub(1));
        }
        let alias = bare_unqualified_col_and_coll(term)
            .map(|(name, _)| name)
            .filter(|name| !rel.columns.iter().any(|c| c.is_named(name)));
        expanded.iter().find(|p| match alias {
            Some(name) => {
                let alias = p.explicit_alias.as_deref();
                alias.is_some_and(|a| a.eq_ignore_ascii_case(name))
            }
            None => crate::eval::expr_structural_eq_ci(&p.expr, term),
        })
    };
    let is_column = |e: &Expr| {
        let mut inner = e;
        while let Expr::Collate { operand, .. } = inner {
            inner = operand;
        }
        matches!(inner, Expr::Column(_))
    };
    let terms = core.group_by.iter().flatten().enumerate();
    terms
        .filter_map(|(i, term)| Some((i, &*item_of(term)?.expr)))
        .filter(|(_, e)| !is_column(e))
        .collect()
}
