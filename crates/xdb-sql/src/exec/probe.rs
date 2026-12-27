//! Correlated subqueries on one table, prepared for the many rows of the enclosing query.
//!
//! `EXISTS (SELECT ... FROM t WHERE t.k = outer.k ...)` and `(SELECT sum(x) FROM t WHERE ...)` run
//! once per row. Names, affinities, collations and the index to use are the same every time, so a
//! [`TableProbe`] works them out once and then only takes the values of the current outer row.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use super::aliases::rewrite_columns;
use super::planner::{coerce_seek_value, rowid_equal_to, FixedSeek};
use super::{
    expr_collation, expr_contains_aggregate, expr_contains_window, is_valid_schema_name,
    split_column_meta, Affinity, Bound, Collation, CompiledRowPred, EvalEnv, EvalScope, Expr,
    FromSource, LimitClause, QueryExec, ResultColumn, ScopeColumn, SelectBody, SelectStmt,
    SqlResult, SqlValue, TableScanHint,
};
use crate::catalog::{PreparedLookup, TableMeta};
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
    },
}

enum Term {
    Column(usize),
    Expr(Expr),
}

/// How to find the rows.
enum Access<'x> {
    /// The hint, and which of its values to take from the outer row.
    Seek(TableScanHint, Vec<(usize, OuterRef, Affinity)>),
    /// The same with a key for storage that keeps its cursors open.
    Lookup {
        lookup: Box<dyn PreparedLookup + 'x>,
        key: Vec<SqlValue>,
        by_rowid: bool,
        outer: Vec<(usize, OuterRef, Affinity)>,
    },
    /// Ask the planner every time.
    Plan,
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
    fn seek_access<'x>(
        &'x self,
        schema: Option<&str>,
        tmeta: &TableMeta,
        hint: TableScanHint,
        outer: Vec<(usize, OuterRef, Affinity)>,
        needed: &[usize],
    ) -> Access<'x> {
        let (key, by_rowid) = match &hint {
            TableScanHint::IndexEq { values, .. } => (values.clone(), false),
            TableScanHint::RowidRange {
                low: Bound::Included(v),
                ..
            } => (vec![v.clone()], true),
            _ => return Access::Seek(hint, outer),
        };
        match self
            .catalog
            .prepare_lookup(schema, &tmeta.name, &hint, needed)
        {
            Some(lookup) => Access::Lookup {
                lookup,
                key,
                by_rowid,
                outer,
            },
            None => Access::Seek(hint, outer),
        }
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
            || stmt.order_by.is_some()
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
        let answer = match core.columns.as_slice() {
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
        let access = match self.fixed_seek(schema, &tmeta, &alias, condition, outer_scopes, &env) {
            Some(FixedSeek { hint, outer_keys }) => {
                let keys: Option<Vec<_>> = outer_keys
                    .into_iter()
                    .map(|(i, c, aff)| Some((i, OuterRef::resolve(&c, outer_scopes)?, aff)))
                    .collect();
                keys.map_or(Access::Plan, |keys| self.seek_access(schema, &tmeta, hint, keys, &needed))
            }
            None => Access::Plan,
        };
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

    /// Call `f` for the rows that pass the condition until it returns false.
    fn for_each_row(
        &self,
        outer_scopes: &[EvalScope<'_>],
        state: &mut State<'x>,
        f: &mut dyn FnMut(&[SqlValue]) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        let State { filter, access } = state;
        filter.bind(outer_scopes);
        let mut visit = |_: Option<i64>, row: &[SqlValue]| {
            self.exec.charge_steps(1)?;
            if !filter.eval_correlated(row, outer_scopes, &self.env)? {
                return Ok(true);
            }
            f(row)
        };
        let meter = self.exec.options.meter.as_deref();
        let planned;
        let hint = match access {
            Access::Lookup {
                lookup,
                key,
                by_rowid,
                outer,
            } => {
                for (i, at, aff) in outer {
                    let v = at.value(outer_scopes);
                    if v.is_null() {
                        return Ok(());
                    }
                    key[*i] = if *by_rowid {
                        match rowid_equal_to(v) {
                            Some(rowid) => SqlValue::Int(rowid),
                            None => return Ok(()),
                        }
                    } else {
                        coerce_seek_value(v.clone(), *aff)
                    };
                }
                return lookup.visit(key, meter, &mut visit);
            }
            Access::Seek(hint, keys) => {
                for (i, at, aff) in keys {
                    let v = at.value(outer_scopes);
                    if v.is_null() {
                        return Ok(());
                    }
                    match hint {
                        TableScanHint::IndexEq { values, .. } => {
                            values[*i] = coerce_seek_value(v.clone(), *aff);
                        }
                        TableScanHint::RowidRange { low, high } => {
                            let Some(rowid) = rowid_equal_to(v) else {
                                return Ok(());
                            };
                            *low = Bound::Included(SqlValue::Int(rowid));
                            *high = Bound::Included(SqlValue::Int(rowid));
                        }
                        _ => {}
                    }
                }
                &*hint
            }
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
        )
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
            Answer::Any | Answer::First(_) => {
                let mut found = Probed::NoRow;
                self.for_each_row(outer_scopes, &mut state, &mut |row| {
                    found = Probed::Row(match &self.answer {
                        Answer::First(term) if !exists => self.value(term, row, outer_scopes)?,
                        _ => SqlValue::Null,
                    });
                    Ok(false)
                })?;
                Ok(found)
            }
            Answer::CountRows => {
                let mut n = 0;
                self.for_each_row(outer_scopes, &mut state, &mut |_| {
                    n += 1;
                    Ok(true)
                })?;
                Ok(Probed::Row(SqlValue::Int(n)))
            }
            Answer::Aggregate {
                name,
                arg,
                collation,
            } => {
                let functions = &self.exec.options.functions;
                let mut acc = functions.create_aggregate(name, 1, false)?;
                let ctx = self.env.fn_ctx.with_collation_and_json_mask(*collation, 0);
                self.for_each_row(outer_scopes, &mut state, &mut |row| {
                    match arg {
                        Term::Column(i) => acc.step(std::slice::from_ref(&row[*i]), &ctx)?,
                        Term::Expr(_) => acc.step(&[self.value(arg, row, outer_scopes)?], &ctx)?,
                    }
                    Ok(true)
                })?;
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
