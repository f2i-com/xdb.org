//! Joins in a correlated subquery, which runs again for each row of the enclosing query:
//! `(SELECT count(*) FROM a JOIN b ON b.a = a.id WHERE a.x = outer.x)`.
//!
//! One run finds few rows, so most of its time would go into planning. Here the tables are put in
//! an order in which each can be looked up by values of the enclosing queries and of the tables
//! before it. That is done once; a run is then a nested loop over lookups whose cursors stay open.
//!
//! The rows are those of the join planner. They also come in its order, that of the rowids in
//! `FROM` order, if the caller asks for it.

use super::super::ordered::is_rowid;
use super::super::planner::FixedSeek;
use super::super::probe::{all_of, Condition, Ready, Seek};
use super::super::{CompiledRowPred, ResultColumn};
use super::*;
use crate::catalog::{PreparedLookup, VisitRow};
use crate::eval::{is_row_local, OuterRef};
use crate::exec::aliases::rewrite_columns;
use xdb_core::Meter;

const MAX_TABLES: usize = 8;
/// A run may read this many rows, or as many as this many times all rows of the tables.
const MIN_BUDGET: u64 = 1000;
const BUDGET_PER_ROW: u64 = 2;
/// The same if the join planner can read a table in the order of `ORDER BY`, and so stop early.
const ORDERED_BUDGET: u64 = 100;
/// After this many runs that were not completed there are no more.
const MAX_FAILURES: u32 = 2;

/// The lookup in one of the tables.
struct Level<'x> {
    leaf: usize,
    lookup: Box<dyn PreparedLookup + 'x>,
    seek: Seek<'x>,
    /// The columns that are read, and where the first column of the table is in a joined row.
    cids: Vec<usize>,
    base: usize,
    /// Where the rowid goes in a joined row.
    rowid_places: std::ops::Range<usize>,
    /// What the lookup does not ensure of the `ON` of a `LEFT JOIN`.
    left_join: Option<Condition<'x>>,
    /// What can be checked once this table has a row.
    filter: Condition<'x>,
}

pub(in crate::exec) struct NestedLookups<'x> {
    levels: Vec<Level<'x>>,
    /// Conditions that may fail with an error, for rows that pass all others.
    last: Condition<'x>,
    /// Rows are found in the order of the join planner.
    in_order: bool,
    /// The joined row.
    row: Vec<SqlValue>,
    rowids: Vec<i64>,
    budget: u64,
    failures: u32,
}

/// A join as the source of a correlated subquery. All names of its tables are qualified.
pub(in crate::exec) struct NestedJoin<'x> {
    pub columns: Vec<ScopeColumn>,
    pub items: Vec<ResultColumn>,
    /// The column that each term of `ORDER BY` is.
    pub order_by: Vec<usize>,
    /// Columns of the enclosing queries that are used.
    pub outer: Vec<OuterRef>,
    pub lookups: NestedLookups<'x>,
}

/// How a loop over rows ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Walk {
    Done,
    /// The caller needs no more rows.
    Enough,
    /// This is not the way to run it.
    Unsuited,
}

type VisitJoined<'v> = dyn FnMut(&[i64], &[SqlValue]) -> SqlResult<bool> + 'v;

/// What stays the same during a run.
struct Run<'r, 'x> {
    meter: Option<&'r dyn Meter>,
    env: &'r EvalEnv<'x>,
    outer_scopes: &'r [EvalScope<'r>],
    columns: &'r [ScopeColumn],
    budget: u64,
    /// The number of rows if they are only counted.
    count: Option<u64>,
}

impl<'x> Run<'_, 'x> {
    fn passes(&self, condition: &mut Condition<'x>, row: &[SqlValue]) -> SqlResult<bool> {
        match condition {
            Some(c) => c.eval_correlated(row, self.outer_scopes, self.env),
            None => Ok(true),
        }
    }

    /// Call `f` for each way to complete `row` with rows of the tables of `levels`.
    fn descend(
        &mut self,
        levels: &mut [Level<'x>],
        row: &mut [SqlValue],
        rowids: &mut [i64],
        f: &mut VisitJoined<'_>,
    ) -> SqlResult<Walk> {
        let Some((level, inner)) = levels.split_first_mut() else {
            return Ok(if f(rowids, row)? { Walk::Done } else { Walk::Enough });
        };
        let Level {
            leaf,
            lookup,
            seek,
            cids,
            base,
            rowid_places,
            left_join,
            filter,
        } = level;
        let mut walk = Walk::Done;
        let mut matched = false;
        match seek.renew(self.outer_scopes, (self.columns, row), self.env) {
            Ready::Yes => {
                let meter = self.meter;
                let is_plain = inner.is_empty() && filter.is_none();
                if let (Some(count), true, None | Some(None)) = (self.count, is_plain, &left_join) {
                    if let Some(n) = lookup.count(&seek.hint, meter)? {
                        let at_least = u64::from(left_join.is_some());
                        self.count = Some(count + n.max(at_least));
                        return Ok(Walk::Done);
                    }
                }
                lookup.visit(&seek.hint, meter, &mut |rowid, values| {
                    if let Some(m) = meter {
                        m.charge_steps(1)?;
                    }
                    let Some(budget) = self.budget.checked_sub(1) else {
                        walk = Walk::Unsuited;
                        return Ok(false);
                    };
                    self.budget = budget;
                    for &cid in cids.iter() {
                        row[*base + cid].clone_from(&values[cid]);
                    }
                    let rowid = rowid.unwrap_or_default();
                    row[rowid_places.clone()].fill(SqlValue::Int(rowid));
                    rowids[*leaf] = rowid;
                    if let Some(on) = left_join {
                        if !self.passes(on, row)? {
                            return Ok(true);
                        }
                        matched = true;
                    }
                    if !self.passes(filter, row)? {
                        return Ok(true);
                    }
                    walk = self.descend(inner, row, rowids, f)?;
                    Ok(walk == Walk::Done)
                })?;
            }
            Ready::NoRows => {}
            Ready::Failed => return Ok(Walk::Unsuited),
        }
        if left_join.is_none() || matched || walk != Walk::Done {
            return Ok(walk);
        }
        for &cid in cids.iter() {
            row[*base + cid] = SqlValue::Null;
        }
        row[rowid_places.clone()].fill(SqlValue::Null);
        rowids[*leaf] = i64::MAX;
        if self.passes(filter, row)? {
            walk = self.descend(inner, row, rowids, f)?;
        }
        Ok(walk)
    }
}

impl<'x> NestedLookups<'x> {
    /// Call `f` for the joined rows until it returns false, or for some of them if it is enough to
    /// know how many there are. The result is the number of the others. It is `None` if the rows
    /// have to be found in another way.
    fn run(
        &mut self,
        exec: &QueryExec<'_>,
        env: &EvalEnv<'x>,
        outer_scopes: &[EvalScope<'_>],
        columns: &[ScopeColumn],
        only_count: bool,
        f: &mut VisitJoined<'_>,
    ) -> SqlResult<Option<u64>> {
        if self.failures >= MAX_FAILURES {
            return Ok(None);
        }
        let filters = self.levels.iter_mut().flat_map(|l| {
            let on = l.left_join.as_mut().and_then(Option::as_mut);
            on.into_iter().chain(&mut l.filter)
        });
        for condition in filters.chain(&mut self.last) {
            condition.bind(outer_scopes);
        }
        let last = &mut self.last;
        let mut run = Run {
            meter: exec.options.meter.as_deref(),
            env,
            outer_scopes,
            columns,
            budget: self.budget,
            count: (only_count && last.is_none()).then_some(0),
        };
        let mut f = |rowids: &[i64], row: &[SqlValue]| {
            if let Some(last) = last {
                if !last.eval_correlated(row, outer_scopes, env)? {
                    return Ok(true);
                }
            }
            f(rowids, row)
        };
        let walk = run.descend(&mut self.levels, &mut self.row, &mut self.rowids, &mut f)?;
        if walk == Walk::Unsuited {
            self.failures += 1;
            return Ok(None);
        }
        Ok(Some(run.count.unwrap_or(0)))
    }

    /// The number of joined rows. `None` if they have to be counted in another way.
    pub(in crate::exec) fn count(
        &mut self,
        exec: &QueryExec<'_>,
        env: &EvalEnv<'x>,
        outer_scopes: &[EvalScope<'_>],
        columns: &[ScopeColumn],
    ) -> SqlResult<Option<u64>> {
        let mut seen = 0;
        let others = self.run(exec, env, outer_scopes, columns, true, &mut |_, _| {
            seen += 1;
            Ok(true)
        })?;
        Ok(others.map(|n| n + seen))
    }

    /// Call `f` for the joined rows until it returns false. The result is false if they have to be
    /// found in another way.
    pub(in crate::exec) fn visit(
        &mut self,
        exec: &QueryExec<'_>,
        env: &EvalEnv<'x>,
        outer_scopes: &[EvalScope<'_>],
        columns: &[ScopeColumn],
        ordered: bool,
        f: &mut VisitRow<'_>,
    ) -> SqlResult<bool> {
        let sorts = ordered && !self.in_order;
        let mut mem = exec.make_mem_guard();
        let mut found: Vec<(Vec<i64>, Vec<SqlValue>)> = Vec::new();
        let done = self.run(exec, env, outer_scopes, columns, false, &mut |rowids, row| {
            if !sorts {
                return f(None, row);
            }
            mem.reserve(estimate_row_bytes(row).saturating_add(rowids.len() as u64 * 8))?;
            found.push((rowids.to_vec(), row.to_vec()));
            Ok(true)
        })?;
        if done.is_none() {
            return Ok(false);
        }
        found.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (_, row) in found {
            if !f(None, &row)? {
                break;
            }
        }
        Ok(true)
    }
}

/// A table of the join.
struct Table<'q> {
    ft: &'q FromTable,
    alias: &'q str,
    tmeta: Arc<TableMeta>,
    synth_rowid_slots: usize,
}

impl Table<'_> {
    fn schema(&self) -> Option<&str> {
        self.ft.schema.as_ref().map(|n| n.name.as_str())
    }
}

impl QueryExec<'_> {
    /// The join of a correlated subquery as nested lookups. `None` if a table would have to be
    /// read without one, or if the query is not of the simple kind.
    pub(in crate::exec) fn nested_join<'x>(
        &'x self,
        core: &SelectCore,
        terms: &[OrderingTerm],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'x>,
    ) -> SqlResult<Option<NestedJoin<'x>>> {
        let Some(from) = &core.from else {
            return Ok(None);
        };
        let mut parts = Vec::new();
        if !flatten_left_deep(from, &mut parts) || !(2..=MAX_TABLES).contains(&parts.len()) {
            return Ok(None);
        }
        let n = parts.len();
        let mut tables: Vec<Table<'_>> = Vec::with_capacity(n);
        for part in &parts {
            let Some(table) = self.nested_table(part)? else {
                return Ok(None);
            };
            if tables.iter().any(|t| t.alias.eq_ignore_ascii_case(table.alias)) {
                return Ok(None);
            }
            tables.push(table);
        }
        let scope = scope_of(&mut tables);

        // Qualify the names, so that they mean the same wherever they are looked up.
        // The columns that conditions use are added once it is known which ones are left.
        let mut needed = vec![false; scope.width()];
        let mut outer: Vec<OuterRef> = Vec::new();
        let mut qualify = |e: &mut Expr, upto: usize, is_result: bool| -> SqlResult<bool> {
            let mut all_known = true;
            rewrite_columns(e, &mut |c| {
                match scope.resolve(c, upto) {
                    Resolved::Col(i) => {
                        needed[i] |= is_result;
                        let mut c = c.clone();
                        c.table = Some(Name {
                            name: tables[scope.leaf_of[i]].alias.to_string(),
                            ..c.column.clone()
                        });
                        return Ok(Some(Expr::Column(c)));
                    }
                    Resolved::Outer => match OuterRef::resolve(c, outer_scopes) {
                        Some(at) if !outer.contains(&at) => outer.push(at),
                        Some(_) => {}
                        None => all_known = false,
                    },
                    Resolved::Unknown => all_known = false,
                }
                Ok(None)
            })?;
            Ok(all_known)
        };
        let mut clauses = Vec::new();
        for (j, clause) in parts
            .iter()
            .enumerate()
            .filter_map(|(j, p)| Some((Some(j), p.on?)))
            .chain(core.where_clause.iter().map(|e| (None, e)))
        {
            let mut e = clause.clone();
            if !is_row_local(&e, self.options) || !qualify(&mut e, j.unwrap_or(n - 1), false)? {
                return Ok(None);
            }
            clauses.push((j, e));
        }
        let mut items = core.columns.clone();
        for item in &mut items {
            if let ResultColumn::Expr(re) = item {
                if !qualify(&mut re.expr, n - 1, true)? {
                    return Ok(None);
                }
            }
        }
        let mut order_by = Vec::with_capacity(terms.len());
        for t in terms {
            let Some(term) = self.order_term(core, t) else {
                return Ok(None);
            };
            let Expr::Column(c) = term.expr else {
                return Ok(None);
            };
            let Resolved::Col(i) = scope.resolve(c, n - 1) else {
                return Ok(None);
            };
            needed[i] = true;
            order_by.push(i);
        }

        let mut conjs = Vec::new();
        for (on_of, clause) in &clauses {
            let mut exprs = Vec::new();
            collect_and_conjuncts(clause, &mut exprs);
            for e in exprs {
                let mut facts = ExprFacts {
                    refs: Vec::new(),
                    resolved: true,
                    pure: true,
                    simple: true,
                };
                walk_facts(self, &scope, e, n - 1, &mut facts);
                if !facts.resolved || (on_of.is_some() && !facts.pure) {
                    return Ok(None);
                }
                let leaves = facts.refs.iter().map(|&i| bit(scope.leaf_of[i]));
                conjs.push(Conj {
                    expr: Some(e),
                    compiled: OnceCell::new(),
                    on_of: *on_of,
                    upto: n - 1,
                    mask: leaves.fold(0, |all, leaf| all | leaf),
                    refs: facts.refs,
                    resolved: true,
                    pure: facts.pure,
                    edge: None,
                    done: false,
                });
            }
        }
        simplify_left_joins(&scope, &mut parts, &conjs);

        let Some(mut lookups) =
            self.nested_lookups(&parts, &tables, &scope, &mut conjs, &needed, outer_scopes, env)?
        else {
            return Ok(None);
        };
        if let Some(&first) = order_by.first() {
            let leaf = scope.leaf_of[first];
            let tmeta = &tables[leaf].tmeta;
            let column = Some(first - scope.base[leaf]).filter(|&i| i < tmeta.columns.len());
            let has_order = |i: &IndexMeta| i.key_columns.contains(&column);
            if is_rowid(tmeta, column) || tmeta.indexes.iter().any(has_order) {
                lookups.budget = ORDERED_BUDGET;
            }
        }
        Ok(Some(NestedJoin {
            columns: scope.columns,
            items,
            order_by,
            outer,
            lookups,
        }))
    }

    /// `None` if it is anything but a table with rowids.
    fn nested_table<'q>(&self, part: &JoinPart<'q>) -> SqlResult<Option<Table<'q>>> {
        let FromSource::Table(ft) = part.source else {
            return Ok(None);
        };
        let schema = ft.schema.as_ref().map(|n| n.name.as_str());
        if part.using.is_some()
            || ft.not_indexed
            || ft.indexed_by.is_some()
            || (schema.is_none() && self.ctes.contains_key(&ft.name.name.to_ascii_lowercase()))
            || !is_valid_schema_name(schema)
        {
            return Ok(None);
        }
        let tmeta = self.catalog.get_table_arc(schema, &ft.name.name)?;
        Ok(tmeta.filter(|t| t.has_rowid).map(|tmeta| Table {
            ft,
            alias: ft.alias.as_ref().unwrap_or(&ft.name).name.as_str(),
            tmeta,
            synth_rowid_slots: 0,
        }))
    }

    /// Put the tables in an order in which each can be looked up.
    #[allow(clippy::too_many_arguments)]
    fn nested_lookups<'x>(
        &'x self,
        parts: &[JoinPart<'_>],
        tables: &[Table<'_>],
        scope: &JoinScope,
        conjs: &mut [Conj<'_, '_>],
        needed: &[bool],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'x>,
    ) -> SqlResult<Option<NestedLookups<'x>>> {
        let n = parts.len();
        let nulls = vec![SqlValue::Null; scope.width()];
        // To a lookup, the tables before it are one more enclosing query.
        let mut scopes = outer_scopes.to_vec();
        scopes.push(EvalScope::simple(&scope.columns, &nulls));
        let is_filter =
            |c: &Conj<'_, '_>| c.on_of.is_none_or(|j| !parts[j].left_join);
        let compile = |e: Option<Expr>| match e {
            Some(e) => {
                let compiled =
                    CompiledRowPred::try_compile_correlated(&e, &scope.columns, outer_scopes, env)?;
                SqlResult::Ok(compiled.map(Some))
            }
            None => Ok(Some(None)),
        };
        let rows_of: Vec<u64> = tables
            .iter()
            .map(|t| {
                let rows = self.catalog.estimate_table_rows(t.schema(), &t.tmeta.name);
                rows.unwrap_or(u64::from(u32::MAX))
            })
            .collect();

        let mut joined = 0u64;
        let mut in_order = true;
        let mut levels = Vec::with_capacity(n);
        for step in 0..n {
            let mut best: Option<(u8, u64, usize, FixedSeek)> = None;
            for leaf in (0..n).filter(|&l| joined & bit(l) == 0) {
                let left = parts[leaf].left_join;
                let ready = |c: &Conj<'_, '_>| c.mask & !(joined | bit(leaf)) == 0;
                let own_on = |c: &Conj<'_, '_>| c.on_of == Some(leaf);
                if left && (joined == 0 || conjs.iter().any(|c| own_on(c) && !ready(c))) {
                    continue;
                }
                let usable: Vec<_> = conjs
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| {
                        c.pure
                            && ready(c)
                            && c.mask & bit(leaf) != 0
                            && if left { own_on(c) } else { is_filter(c) }
                    })
                    .collect();
                let t = &tables[leaf];
                let look_up = |with: &dyn Fn(&Conj<'_, '_>) -> bool| {
                    let usable: Vec<_> = usable.iter().filter(|(_, c)| with(c)).collect();
                    let condition = all_of(usable.iter().filter_map(|(_, c)| c.expr))?;
                    let mut seek =
                        self.fixed_seek(t.schema(), &t.tmeta, t.alias, &condition, &scopes, env)?;
                    for i in &mut seek.covered {
                        *i = usable[*i].0;
                    }
                    Some((self.seek_rank(scope, &t.tmeta, &seek, step == 0)?, seek))
                };
                // An index for other conditions may stand in the way of the one for the join.
                let joins = |c: &Conj<'_, '_>| c.mask != bit(leaf);
                let Some((rank, seek)) = look_up(&|_| true).or_else(|| look_up(&joins)) else {
                    continue;
                };
                let this = (rank, rows_of[leaf], leaf);
                if best.as_ref().is_none_or(|b| this < (b.0, b.1, b.2)) {
                    best = Some((rank, rows_of[leaf], leaf, seek));
                }
            }
            let Some((_, _, leaf, seek)) = best else {
                return Ok(None);
            };
            joined |= bit(leaf);
            in_order &= leaf == step && in_rowid_order(&tables[leaf].tmeta, &seek);

            let t = &tables[leaf];
            let base = scope.base[leaf];
            let width = t.tmeta.columns.len();
            for &i in &seek.covered {
                conjs[i].done = true;
            }
            let is_needed = |i: &usize| {
                let i = base + i;
                needed[i] || conjs.iter().any(|c| !c.done && c.refs.contains(&i))
            };
            let cids: Vec<usize> = (0..width).filter(is_needed).collect();
            let Some(seek) = self.seek_of(seek, &scopes, env) else {
                return Ok(None);
            };
            let Some(lookup) =
                self.catalog
                    .prepare_lookup(t.schema(), &t.tmeta.name, &seek.hint, None, &cids)
            else {
                return Ok(None);
            };
            let left_join = if parts[leaf].left_join {
                let on = conjs.iter().filter(|c| c.on_of == Some(leaf) && !c.done);
                let Some(on) = compile(all_of(on.filter_map(|c| c.expr)))? else {
                    return Ok(None);
                };
                Some(on)
            } else {
                None
            };
            let mut now = Vec::new();
            for c in conjs.iter_mut() {
                if !c.done && c.pure && is_filter(c) && c.mask & !joined == 0 {
                    c.done = true;
                    now.extend(c.expr);
                }
            }
            let Some(filter) = compile(all_of(now.into_iter()))? else {
                return Ok(None);
            };
            levels.push(Level {
                leaf,
                lookup,
                seek,
                cids,
                base,
                rowid_places: base + width..base + width + t.synth_rowid_slots,
                left_join,
                filter,
            });
        }
        let rest = conjs.iter().filter(|c| !c.pure).filter_map(|c| c.expr);
        let Some(last) = compile(all_of(rest))? else {
            return Ok(None);
        };
        let all_rows = rows_of.iter().fold(0u64, |a, &b| a.saturating_add(b));
        Ok(Some(NestedLookups {
            levels,
            last,
            in_order,
            row: nulls,
            rowids: vec![0; n],
            budget: all_rows.saturating_mul(BUDGET_PER_ROW).max(MIN_BUDGET),
            failures: 0,
        }))
    }

    /// The smaller, the fewer rows the lookup should find. `None` if it is no use.
    fn seek_rank(
        &self,
        scope: &JoinScope,
        tmeta: &TableMeta,
        seek: &FixedSeek,
        is_first: bool,
    ) -> Option<u8> {
        let (index_name, values) = match &seek.hint {
            TableScanHint::RowidRange { .. } if !seek.keys.is_empty() => return Some(0),
            TableScanHint::IndexEq { index_name, values }
            | TableScanHint::IndexEqRange {
                index_name, values, ..
            } => (index_name, values),
            _ => return None,
        };
        let index = tmeta.indexes.iter().find(|i| i.name == *index_name)?;
        if index.unique && values.len() == index.key_columns.len() {
            return Some(0);
        }
        if is_first {
            return Some(if seek.keys.is_empty() { 2 } else { 1 });
        }
        // Without a value of the tables before it, it would find the same rows every time.
        let uses_join = |e: &Expr| {
            let mut facts = ExprFacts {
                refs: Vec::new(),
                resolved: true,
                pure: true,
                simple: true,
            };
            walk_facts(self, scope, e, scope.base.len() - 2, &mut facts);
            !facts.refs.is_empty()
        };
        seek.keys.iter().any(|(_, e, _)| uses_join(e)).then_some(1)
    }
}

/// Does the lookup find rows in the order of their rowids?
fn in_rowid_order(tmeta: &TableMeta, seek: &FixedSeek) -> bool {
    match &seek.hint {
        TableScanHint::RowidRange { .. } => true,
        TableScanHint::IndexEq { index_name, values }
        | TableScanHint::IndexEqRange {
            index_name, values, ..
        } => tmeta
            .indexes
            .iter()
            .any(|i| i.name == *index_name && i.key_columns.len() == values.len()),
        _ => false,
    }
}

/// The columns of the join, with a rowid for each table.
fn scope_of(tables: &mut [Table<'_>]) -> JoinScope {
    let mut scope = JoinScope {
        columns: Vec::new(),
        star_hidden: Vec::new(),
        using_hidden: Vec::new(),
        source_ids: Vec::new(),
        leaf_of: Vec::new(),
        base: vec![0],
        names_complete: true,
        computed_slots: Vec::new(),
    };
    for (leaf, t) in tables.iter_mut().enumerate() {
        let (rel, slots) = QueryExec::table_relation(&t.tmeta, t.alias, Some(&["rowid"]));
        t.synth_rowid_slots = slots;
        scope.columns.extend(rel.columns);
        scope.star_hidden.extend(rel.star_hidden);
        scope.using_hidden.extend(rel.using_hidden);
        let width = scope.columns.len();
        scope.source_ids.resize(width, leaf as u32);
        scope.leaf_of.resize(width, leaf);
        scope.base.push(width);
    }
    scope
}
