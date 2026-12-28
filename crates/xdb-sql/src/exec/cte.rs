//! Common table expressions.
//!
//! An ordinary one is evaluated when it is first read, and then kept. If that first reader wants only
//! some of the rows, they are looked up on their own, as if the CTE was a `FROM` subquery; many are
//! read just once. The next reader gets the whole table.
//!
//! A recursive one keeps
//! SQLite's queue of rows still to be expanded and makes new rows only as they are read, so
//! `LIMIT`, `EXISTS` or not being used at all stops a recursion that would not end by itself.
//!
//! Rows come out in SQLite's order: one queued row at a time is given to every recursive term.
//! Terms that read nothing but the recursive table are run exactly like that. Joins would be
//! repeated for every queued row, so they are given many at once instead: each row carries its
//! position in the queue ([`QUEUE_COLUMN`]) through the join, and the results are put back in that
//! order.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, Ref, RefCell};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::rc::Rc;

use super::pushdown::Reader;
use super::{
    apply_cte_column_names, compare_ordered_val, estimate_row_bytes,
    eval_limit_int, expand_result_columns, expr_contains_aggregate,
    expr_contains_window, expr_references_table, flatten_compound_branches,
    integer_ordinal_with_collation, join_flag, ordinal_label,
    select_body_count_direct_table_refs, select_body_references_table,
    select_body_references_table_in_subquery, select_stmt_references_table, Affinity, CommonTableExpr,
    CompiledRowPred, CompoundBranch, CompoundOperator, EvalEnv, EvalScope, Expr, FromSource,
    ProjectedItem, QueryExec, Relation, ResultColumn, RowDedup, ScopeColumn,
    SelectBody, SelectCore, SelectStmt, SortOrder, WithClause,
};
use crate::errors::{SqlError, SqlResult};
use crate::eval::RowExpr;
use crate::shared_str::SharedStr;
use crate::utf8::MemoryGuard;
use xdb_core::value::Collation;
use xdb_core::SqlValue;
use xdb_parser::{ColumnRef, Name, NullsOrder, OrderingTerm, QuoteStyle, ResultExpr, ResultStar};

type Row = Vec<SqlValue>;

/// CTEs in scope, by lower-case name.
pub(super) type CteMap<'a> = HashMap<String, Rc<CteTable<'a>>>;

/// Hidden last column of the rows handed to a recursive term. SQL text cannot spell this name.
const QUEUE_COLUMN: &str = "\0queue";

/// What is left to do for the rows of a [`CteTable`].
enum Rest<'a> {
    Done,
    Query(Box<Deferred<'a>>),
    Recursion(Box<Recursion<'a>>),
    /// Reading ahead hit this error; it counts once a reader gets that far.
    Failed(SqlError),
}

/// An ordinary CTE that has not been evaluated.
struct Deferred<'a> {
    exec: QueryExec<'a>,
    cte: CommonTableExpr,
    /// A reader has already been given a selection of the rows.
    narrowed: bool,
    is_recursive: bool,
}

impl Deferred<'_> {
    fn run(&self) -> SqlResult<(Vec<ScopeColumn>, Vec<Row>)> {
        if self.is_recursive {
            let table = self.exec.eval_cte(&self.cte, &self.exec.ctes, &[], false)?;
            table.fill(usize::MAX, usize::MAX, &[])?;
            return Ok((table.columns()?.to_vec(), table.rows.take()));
        }
        let (cols, rows) = self.exec.execute_select_stmt(&self.cte.select, &[])?;
        Ok((apply_cte_column_names(&self.cte, &cols)?, rows))
    }
}

pub(super) struct CteTable<'a> {
    columns: OnceCell<Vec<ScopeColumn>>,
    rows: RefCell<Vec<Row>>,
    rest: RefCell<Rest<'a>>,
    mem: RefCell<MemoryGuard<'a>>,
    /// The next reader is expected to be the only one.
    read_once: Cell<bool>,
    /// How to make the rows again if there is another reader after all. Only for recursive tables:
    /// what others are made from is in `rest`.
    again: Cell<Option<Box<Deferred<'a>>>>,
}

impl<'a> CteTable<'a> {
    fn new(columns: Vec<ScopeColumn>, rows: Vec<Row>, rest: Rest<'a>, mem: MemoryGuard<'a>) -> Self {
        Self {
            columns: OnceCell::from(columns),
            rows: RefCell::new(rows),
            rest: RefCell::new(rest),
            mem: RefCell::new(mem),
            read_once: Cell::new(false),
            again: Cell::new(None),
        }
    }

    /// Only to look up columns by name.
    pub(super) fn with_names(names: Vec<String>) -> Self {
        let column = |name: String| ScopeColumn {
            table: None,
            name: name.into(),
            affinity: Affinity::Blob,
            collation: SharedStr::EMPTY,
            is_rowid_alias: false,
            holds_json: false,
        };
        let columns = names.into_iter().map(column).collect();
        Self::new(columns, Vec::new(), Rest::Done, MemoryGuard::new(None))
    }

    fn deferred(query: Deferred<'a>, read_once: bool) -> Self {
        let mem = MemoryGuard::new(query.exec.options.meter.as_deref());
        Self {
            columns: OnceCell::new(),
            rows: RefCell::default(),
            rest: RefCell::new(Rest::Query(Box::new(query))),
            mem: RefCell::new(mem),
            read_once: Cell::new(read_once),
            again: Cell::new(None),
        }
    }

    pub(super) fn columns(&self) -> SqlResult<&[ScopeColumn]> {
        if self.columns.get().is_none() {
            if let Rest::Query(q) = &*self.rest.borrow() {
                let checker = q.exec.child_with_ctes(q.exec.ctes.clone()).with_validate_only();
                let (cols, _) = checker.execute_select_stmt(&q.cte.select, &[])?;
                let _ = self.columns.set(apply_cte_column_names(&q.cte, &cols)?);
            }
        }
        Ok(self.columns.get().map_or(&[], Vec::as_slice))
    }

    /// Only the rows its first reader needs. `None` if it has to be the whole table.
    fn narrowed(&self, reader: &Reader<'_>) -> SqlResult<Option<Relation>> {
        let mut rest = self.rest.borrow_mut();
        let Rest::Query(q) = &mut *rest else {
            return Ok(None);
        };
        if std::mem::replace(&mut q.narrowed, true) || q.cte.materialized == Some(true) {
            return Ok(None);
        }
        let select: &SelectStmt = &q.cte.select;
        let names: Option<Vec<String>> = q
            .cte
            .columns
            .as_ref()
            .map(|cols| cols.iter().map(|c| c.name.name.clone()).collect());
        let pushed = q.exec.push_into(select, names.as_deref(), reader);
        let cap = match &pushed {
            Some(p) => p.cap,
            None => reader.cap.filter(|_| reader.filter.is_none()),
        };
        if (pushed.is_none() && cap.is_none())
            // Another reader must see the same rows.
            || !q.exec.is_deterministic(select)
        {
            return Ok(None);
        }
        let select = pushed.as_ref().map_or(select, |p| &p.select);
        let (cols, _, rows) = q.exec.execute_select_stmt_capped(select, &[], cap)?;
        let _ = self.columns.set(apply_cte_column_names(&q.cte, &cols)?);
        drop(rest);
        self.read_once.set(false);
        let mut rel = self.relation(reader.alias.unwrap_or_default())?;
        rel.rows = rows;
        Ok(Some(rel))
    }

    /// Make rows until there are `want`, or all of them. An error matters only if it left fewer
    /// than `need`.
    fn fill(&self, need: usize, want: usize, outer_scopes: &[EvalScope<'_>]) -> SqlResult<()> {
        if self.rows.borrow().len() >= need {
            return Ok(());
        }
        let mut rest = self.rest.borrow_mut();
        let recursion = match &mut *rest {
            Rest::Done => return Ok(()),
            Rest::Failed(e) => return Err(e.clone()),
            Rest::Query(q) => {
                let (columns, rows) = q.run()?;
                let bytes = rows.iter().map(|r| estimate_row_bytes(r)).sum();
                self.mem.borrow_mut().reserve(bytes)?;
                let _ = self.columns.set(columns);
                self.rows.replace(rows);
                *rest = Rest::Done;
                return Ok(());
            }
            Rest::Recursion(r) => r,
        };
        let mut rows = self.rows.take();
        let res = recursion.run(&mut rows, &mut self.mem.borrow_mut(), want, outer_scopes);
        let have = rows.len();
        self.rows.replace(rows);
        match res {
            Ok(true) => *rest = Rest::Done,
            Ok(false) => {}
            Err(e) => {
                *rest = Rest::Failed(e.clone());
                if have < need {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Every row, without keeping them, for a reader that is expected to be the only one. `None` for
    /// any other.
    fn hand_over(&self) -> SqlResult<Option<Vec<Row>>> {
        if !self.read_once.take() {
            return Ok(None);
        }
        if let Rest::Query(q) = &*self.rest.borrow() {
            let (columns, rows) = q.run()?;
            let _ = self.columns.set(columns);
            return Ok(Some(rows));
        }
        let Some(again) = self.again.take() else {
            return Ok(None);
        };
        self.fill(usize::MAX, usize::MAX, &[])?;
        self.rest.replace(Rest::Query(again));
        Ok(Some(self.rows.take()))
    }

    /// Every row.
    pub(super) fn all(&self) -> SqlResult<Ref<'_, Vec<Row>>> {
        self.fill(usize::MAX, usize::MAX, &[])?;
        Ok(self.rows.borrow())
    }

    /// Call `visit` with each row until it returns `false`. `to_the_end` says it is not expected to.
    fn visit(
        &self,
        to_the_end: bool,
        visit: &mut dyn FnMut(&[SqlValue]) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        if to_the_end || matches!(*self.rest.borrow(), Rest::Done | Rest::Query(_)) {
            for row in self.all()?.iter() {
                if !visit(row)? {
                    break;
                }
            }
            return Ok(());
        }
        let mut row = Row::new();
        for i in 0.. {
            self.fill(i + 1, (i + 1) * 2, &[])?;
            // `visit` may read this table too, so it gets a copy.
            match self.rows.borrow().get(i) {
                Some(r) => row.clone_from(r),
                None => break,
            }
            if !visit(&row)? {
                break;
            }
        }
        Ok(())
    }

    /// Row-less relation for a use of this CTE under `alias`.
    fn relation(&self, alias: &str) -> SqlResult<Relation> {
        let table = SharedStr::from(alias);
        let columns: Vec<ScopeColumn> = self
            .columns()?
            .iter()
            .map(|c| ScopeColumn {
                table: Some(table.clone()),
                ..c.clone()
            })
            .collect();
        Ok(Relation {
            star_hidden: columns.iter().map(|c| c.name == QUEUE_COLUMN).collect(),
            using_hidden: vec![false; columns.len()],
            source_ids: vec![0; columns.len()],
            rows: Vec::new(),
            columns,
        })
    }
}

/// `ORDER BY` of a recursive CTE: which queued row is taken next.
struct QueueOrder<'a> {
    terms: Vec<(usize, SortOrder, Option<NullsOrder>, &'a Collation)>,
}

struct Queued<'a> {
    row: Row,
    seq: u64,
    order: Rc<QueueOrder<'a>>,
}

impl PartialEq for Queued<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Queued<'_> {}
impl PartialOrd for Queued<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Queued<'_> {
    /// Reversed, because `BinaryHeap` pops the greatest.
    fn cmp(&self, other: &Self) -> Ordering {
        self.order
            .terms
            .iter()
            .map(|(col, dir, nulls, coll)| {
                compare_ordered_val(&other.row[*col], &self.row[*col], *dir, *nulls, coll)
            })
            .find(|o| *o != Ordering::Equal)
            .unwrap_or_else(|| other.seq.cmp(&self.seq))
    }
}

/// One `UNION [ALL]` branch that reads the recursive table.
struct Term {
    /// `UNION`: rows seen before are dropped.
    distinct: bool,
    stmt: SelectStmt,
    /// `stmt` with [`QUEUE_COLUMN`] as its last result, if it may be given several rows at once.
    tagged: Option<SelectStmt>,
}

/// A term that reads nothing but the recursive table, resolved once for all rows.
struct SimpleTerm {
    distinct: bool,
    from: Relation,
    filter: Option<Expr>,
    items: Vec<ProjectedItem<'static>>,
}

/// A result of a [`SimpleTerm`].
enum Projected<'t, 'e> {
    /// A column of the recursive table.
    Column(usize),
    Expr(RowExpr<'t, 'e>),
}

struct Recursion<'a> {
    /// Runs the terms; the recursive table's name leads to `frontier`.
    exec: QueryExec<'a>,
    frontier: Rc<CteTable<'a>>,
    terms: Vec<Term>,
    /// All of `terms`, if every one of them is simple.
    simple: Option<Vec<SimpleTerm>>,
    dedup: Option<RowDedup<'a>>,
    /// With `ORDER BY`, rows wait here. Without, the output itself is the queue.
    heap: Option<(Rc<QueueOrder<'a>>, BinaryHeap<Queued<'a>>)>,
    seq: u64,
    /// Output rows before this one have been given to the terms.
    next: usize,
    /// How many rows to hand to a join when only some of the output is wanted.
    batch: usize,
    levels: usize,
    level_end: usize,
    /// `LIMIT` plus `OFFSET`.
    cap: usize,
}

impl<'a> Recursion<'a> {
    /// Queue a new row, unless `UNION` has seen it.
    fn accept(
        &mut self,
        row: Row,
        distinct: bool,
        rows: &mut Vec<Row>,
        mem: &mut MemoryGuard<'a>,
    ) -> SqlResult<()> {
        self.exec.charge_steps(1)?;
        if let Some(dedup) = &mut self.dedup {
            let new = dedup.insert(&row, self.exec.options)?;
            if distinct && !new {
                return Ok(());
            }
        }
        mem.reserve(estimate_row_bytes(&row))?;
        match &mut self.heap {
            Some((order, heap)) => {
                heap.push(Queued {
                    row,
                    seq: self.seq,
                    order: Rc::clone(order),
                });
                self.seq += 1;
            }
            None => rows.push(row),
        }
        Ok(())
    }

    /// Extend `rows` to `want`. True once there are no more.
    fn run(
        &mut self,
        rows: &mut Vec<Row>,
        mem: &mut MemoryGuard<'a>,
        want: usize,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<bool> {
        let simple = self.simple.take();
        let res = match &simple {
            Some(terms) => self.run_simple(terms, rows, mem, want, outer_scopes),
            None => self.run_joins(rows, mem, want, outer_scopes),
        };
        self.simple = simple;
        res
    }

    /// Find the next rows to expand: `Err(done)` if there is nothing to do.
    fn advance(&mut self, rows: &mut Vec<Row>, want: usize) -> SqlResult<Result<(), bool>> {
        if rows.len() < self.cap && rows.len() < want && self.next == rows.len() {
            match self.heap.as_mut().and_then(|(_, heap)| heap.pop()) {
                Some(q) => rows.push(q.row),
                None => return Ok(Err(true)),
            }
        }
        if rows.len() >= self.cap {
            rows.truncate(self.cap);
            return Ok(Err(true));
        }
        if rows.len() >= want {
            return Ok(Err(false));
        }
        if self.next >= self.level_end {
            self.level_end = rows.len();
            self.levels += 1;
            if self.levels > self.exec.options.max_cte_iterations {
                return Err(SqlError::runtime("recursive CTE iteration limit exceeded"));
            }
        }
        Ok(Ok(()))
    }

    fn run_simple(
        &mut self,
        terms: &[SimpleTerm],
        rows: &mut Vec<Row>,
        mem: &mut MemoryGuard<'a>,
        want: usize,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<bool> {
        let runner = self.exec.child_with_ctes(self.exec.ctes.clone());
        let env = runner.make_env();
        let mut filters = Vec::with_capacity(terms.len());
        for t in terms {
            filters.push(match &t.filter {
                Some(e) if outer_scopes.is_empty() => CompiledRowPred::try_compile(
                    e,
                    &t.from.columns,
                    &t.from.using_hidden,
                    &t.from.source_ids,
                    &env,
                )?,
                _ => None,
            });
        }
        let items: Vec<_> = terms.iter().map(|t| t.compile(outer_scopes, &env)).collect();
        let mut made: Vec<(Row, bool)> = Vec::new();
        loop {
            if let Err(done) = self.advance(rows, want)? {
                return Ok(done);
            }
            self.exec.charge_steps(1)?;
            let row = &rows[self.next];
            for ((t, compiled), items) in terms.iter().zip(&mut filters).zip(&items) {
                if let Some(filter) = &t.filter {
                    if !runner.keep_row(&t.from, compiled, filter, row, outer_scopes, &env)? {
                        continue;
                    }
                }
                made.push((t.project(items, row, outer_scopes, &env)?, t.distinct));
            }
            self.next += 1;
            for (row, distinct) in made.drain(..) {
                self.accept(row, distinct, rows, mem)?;
            }
        }
    }

    fn run_joins(
        &mut self,
        rows: &mut Vec<Row>,
        mem: &mut MemoryGuard<'a>,
        want: usize,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<bool> {
        loop {
            if let Err(done) = self.advance(rows, want)? {
                return Ok(done);
            }
            self.exec.charge_steps(1)?;
            let n = if self.terms.iter().any(|t| t.tagged.is_none()) {
                1
            } else if want >= self.cap {
                rows.len() - self.next
            } else {
                self.batch = self.batch.saturating_mul(2);
                (self.batch / 2).min(rows.len() - self.next)
            };
            let given = rows[self.next..self.next + n].iter().zip(0i64..);
            self.frontier.rows.replace(
                given
                    .map(|(row, pos)| {
                        let mut r = Vec::with_capacity(row.len() + 1);
                        r.extend_from_slice(row);
                        r.push(SqlValue::Int(pos));
                        r
                    })
                    .collect(),
            );
            let mut made: Vec<(i64, Row, bool)> = Vec::new();
            for t in &self.terms {
                let tagged = t.tagged.as_ref().filter(|_| n > 1);
                let stmt = tagged.unwrap_or(&t.stmt);
                for mut row in self.exec.execute_select_stmt(stmt, outer_scopes)?.1 {
                    let pos = match tagged.and_then(|_| row.pop()) {
                        Some(SqlValue::Int(pos)) => pos,
                        _ => 0,
                    };
                    made.push((pos, row, t.distinct));
                }
            }
            made.sort_by_key(|(pos, ..)| *pos);
            self.next += n;
            for (_, row, distinct) in made {
                self.accept(row, distinct, rows, mem)?;
            }
        }
    }
}

impl SimpleTerm {
    fn scope<'s>(&'s self, row: &'s [SqlValue]) -> EvalScope<'s> {
        let mut scope = EvalScope::simple(&self.from.columns, row);
        scope.hidden_unqualified = Some(&self.from.using_hidden);
        scope.source_ids = Some(&self.from.source_ids);
        scope
    }

    fn compile<'t, 'e>(
        &'t self,
        outer: &[EvalScope<'_>],
        env: &EvalEnv<'e>,
    ) -> Vec<Projected<'t, 'e>> {
        let mut scopes = outer.to_vec();
        scopes.push(self.scope(&[]));
        self.items
            .iter()
            .map(|p| match p.direct_col {
                Some(i) => Projected::Column(i),
                None => Projected::Expr(RowExpr::new(&p.expr, &scopes, env)),
            })
            .collect()
    }

    fn project<'e>(
        &self,
        items: &[Projected<'_, 'e>],
        row: &[SqlValue],
        outer: &[EvalScope<'_>],
        env: &EvalEnv<'e>,
    ) -> SqlResult<Row> {
        let scope = self.scope(row);
        let (one, many);
        let scopes: &[EvalScope<'_>] = if outer.is_empty() {
            one = [scope];
            &one
        } else {
            let mut all = outer.to_vec();
            all.push(scope);
            many = all;
            &many
        };
        items
            .iter()
            .map(|p| match p {
                Projected::Column(i) => Ok(row[*i].clone()),
                Projected::Expr(e) => e.eval(scopes, env),
            })
            .collect()
    }
}

/// True if `name` is on a side of an outer join that is filled with `NULL`s. Such a join depends on
/// all the rows of `name` it is given, so they must come one at a time.
fn may_be_null_extended(source: &FromSource, name: &str) -> bool {
    match source {
        FromSource::Join {
            left,
            operator,
            right,
            ..
        } => {
            let in_left = has_table(left, name);
            let (l, r) = (
                operator.flags & join_flag::LEFT != 0,
                operator.flags & join_flag::RIGHT != 0,
            );
            (in_left && r)
                || (!in_left && l)
                || may_be_null_extended(if in_left { left } else { right }, name)
        }
        FromSource::Group(g) => may_be_null_extended(&g.source, name),
        _ => false,
    }
}

fn has_table(source: &FromSource, name: &str) -> bool {
    super::from_source_count_direct_table_refs(source, name) > 0
}

/// `core` with [`QUEUE_COLUMN`] added to its results.
fn with_queue_column(core: &SelectCore) -> SelectCore {
    let span = core.span;
    let name = Name {
        span,
        name: QUEUE_COLUMN.to_string(),
        quote: QuoteStyle::None,
    };
    let mut core = core.clone();
    if core.columns.is_empty() {
        core.columns.push(ResultColumn::Star(ResultStar {
            span,
            table: None,
            exclude: None,
            replace: None,
        }));
    }
    core.columns.push(ResultColumn::Expr(ResultExpr {
        span,
        expr: Expr::Column(ColumnRef {
            span,
            schema: None,
            table: None,
            column: name.clone(),
        }),
        alias: Some(name),
        text: QUEUE_COLUMN.to_string(),
    }));
    core
}

/// [`Term::tagged`] for `stmt`, which reads the recursive table `key`.
fn tagged(stmt: &SelectStmt, key: &str) -> Option<SelectStmt> {
    let SelectBody::Core(core) = &stmt.body else {
        return None;
    };
    let from = core.from.as_ref()?;
    let core = (!may_be_null_extended(from, key)).then(|| with_queue_column(core))?;
    Some(bare_select(SelectBody::Core(Box::new(core))))
}

/// Which tables of `with` are named in only one place, a `FROM` clause that is evaluated once each
/// time `stmt` is.
pub(super) fn read_once(with: &WithClause, stmt: &SelectStmt) -> Vec<bool> {
    let in_expression = |stmt: &SelectStmt, name: &str| {
        let mut others = stmt.order_by.iter().flatten().map(|term| &term.expr);
        select_body_references_table_in_subquery(&stmt.body, name)
            || others.any(|e| expr_references_table(e, name))
            || stmt.limit.is_some()
    };
    let mut once = vec![false; with.ctes.len()];
    for (i, cte) in with.ctes.iter().enumerate().rev() {
        let name = &cte.name.name;
        let mut places = select_body_count_direct_table_refs(&stmt.body, name);
        let mut fits = !in_expression(stmt, name);
        for (later, once) in with.ctes.iter().zip(&once).skip(i + 1) {
            let select = &later.select;
            if fits && select_stmt_references_table(select, name) {
                places += select_body_count_direct_table_refs(&select.body, name);
                fits = *once
                    && select.with.is_none()
                    && !in_expression(select, name)
                    && !select_stmt_references_table(select, &later.name.name);
            }
        }
        once[i] = fits && places == 1;
    }
    once
}

fn bare_select(body: SelectBody) -> SelectStmt {
    SelectStmt {
        span: body.span(),
        with: None,
        body,
        order_by: None,
        order_by_all: None,
        limit: None,
    }
}

impl<'a> QueryExec<'a> {
    fn collation(&self, name: &str) -> SqlResult<&'a Collation> {
        self.options
            .collations
            .find(name)
            .ok_or_else(|| SqlError::runtime(format!("no such collation sequence: {name}")))
    }

    /// Evaluate one `WITH` entry; `existing` holds those before it. `read_once`: see [`read_once`].
    pub(super) fn eval_cte(
        &self,
        cte: &CommonTableExpr,
        existing: &CteMap<'a>,
        outer_scopes: &[EvalScope<'_>],
        read_once: bool,
    ) -> SqlResult<CteTable<'a>> {
        // If an inner `WITH` inside `cte.select` defines the same CTE name, it shadows the outer
        // CTE name so `cte` is non-recursive and evaluates normally.
        let shadowed_by_inner_with = cte.select.with.as_ref().is_some_and(|w| {
            w.ctes
                .iter()
                .any(|ic| ic.name.name.eq_ignore_ascii_case(&cte.name.name))
        });
        if !shadowed_by_inner_with {
            if let Some(table) = self.eval_recursive_cte(cte, existing, outer_scopes, read_once)? {
                return Ok(table);
            }
            // Non-recursive CTE: reject any self-reference as a circular reference.
            if select_stmt_references_table(&cte.select, &cte.name.name) {
                return Err(SqlError::runtime(format!(
                    "circular reference: {}",
                    cte.name.name
                )));
            }
        }
        let runner = self.child_with_ctes(existing.clone());
        if !runner.is_correlated(&cte.select, outer_scopes) {
            // If it is read again after all, the rows must be the same.
            let read_once = read_once && runner.is_deterministic(&cte.select);
            let query = Deferred {
                exec: runner,
                cte: cte.clone(),
                narrowed: false,
                is_recursive: false,
            };
            return Ok(CteTable::deferred(query, read_once));
        }
        let (cols, rows) = runner.execute_select_stmt(&cte.select, outer_scopes)?;
        let mut mem = MemoryGuard::new(self.options.meter.as_deref());
        mem.reserve(rows.iter().map(|r| estimate_row_bytes(r)).sum())?;
        let columns = apply_cte_column_names(cte, &cols)?;
        Ok(CteTable::new(columns, rows, Rest::Done, mem))
    }

    /// `None` if `cte` does not refer to itself in a way that makes it recursive.
    fn eval_recursive_cte(
        &self,
        cte: &CommonTableExpr,
        existing: &CteMap<'a>,
        outer_scopes: &[EvalScope<'_>],
        read_once: bool,
    ) -> SqlResult<Option<CteTable<'a>>> {
        // Flatten left-associative compound branches so we handle BOTH single and multiple
        // recursive terms (`base UNION ALL rec1 UNION ALL rec2`), while treating non-self-referencing
        // compound CTEs as normal non-recursive queries!
        let mut flat: Vec<(Option<CompoundOperator>, &SelectBody)> = Vec::new();
        flatten_compound_branches(&cte.select.body, &mut flat);

        // Reject EXCEPT / INTERSECT on any self-referencing recursive branch (SQLite forbids them).
        for (op, b) in flat.iter().skip(1) {
            if matches!(
                op,
                Some(CompoundOperator::Except | CompoundOperator::Intersect)
            ) && select_body_references_table(b, &cte.name.name)
            {
                return Err(SqlError::runtime(format!(
                    "recursive reference in a subquery: {}",
                    cte.name.name
                )));
            }
        }

        let first_rec = flat
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, (op, b))| {
                matches!(
                    op,
                    Some(CompoundOperator::Union | CompoundOperator::UnionAll)
                ) && select_body_references_table(b, &cte.name.name)
            })
            .map(|(i, _)| i);

        let Some(rec_start) = first_rec else {
            return Ok(None);
        };
        if flat[..rec_start]
            .iter()
            .any(|(_, b)| select_body_references_table(b, &cte.name.name))
        {
            return Err(SqlError::runtime(format!(
                "circular reference: {}",
                cte.name.name
            )));
        }
        if flat[rec_start..].iter().any(|(op, _)| {
            matches!(
                op,
                Some(CompoundOperator::Except | CompoundOperator::Intersect)
            )
        }) {
            return Err(SqlError::runtime(format!(
                "recursive reference in a subquery: {}",
                cte.name.name
            )));
        }
        if flat[rec_start..]
            .iter()
            .any(|(_, b)| !select_body_references_table(b, &cte.name.name))
        {
            return Err(SqlError::runtime(format!(
                "circular reference: {}",
                cte.name.name
            )));
        }
        if flat[rec_start..]
            .iter()
            .any(|(_, b)| select_body_references_table_in_subquery(b, &cte.name.name))
        {
            return Err(SqlError::runtime(format!(
                "recursive reference in a subquery: {}",
                cte.name.name
            )));
        }
        for (_, b) in &flat[rec_start..] {
            if select_body_count_direct_table_refs(b, &cte.name.name) > 1 {
                return Err(SqlError::runtime(format!(
                    "multiple references to recursive table: {}",
                    cte.name.name
                )));
            }
            if let SelectBody::Core(core) = b {
                let has_agg = core.group_by.is_some()
                    || core.group_by_all
                    || core.having.is_some()
                    || core.columns.iter().any(|rc| match rc {
                        ResultColumn::Expr(re) => {
                            expr_contains_aggregate(&re.expr, self.options)
                        }
                        ResultColumn::Star(s) => s.replace.as_deref().is_some_and(|rs| {
                            rs.iter()
                                .any(|r| expr_contains_aggregate(&r.expr, self.options))
                        }),
                    });
                if has_agg {
                    return Err(SqlError::runtime(
                        "recursive aggregate queries not supported",
                    ));
                }
                let has_win = core.windows.is_some()
                    || core.columns.iter().any(|rc| match rc {
                        ResultColumn::Expr(re) => expr_contains_window(&re.expr),
                        ResultColumn::Star(s) => s
                            .replace
                            .as_deref()
                            .is_some_and(|rs| rs.iter().any(|r| expr_contains_window(&r.expr))),
                    });
                if has_win {
                    return Err(SqlError::runtime(
                        "cannot use window functions in recursive queries",
                    ));
                }
            }
        }
        let base_existing = if let Some(ref inner_with) = cte.select.with {
            if inner_with
                .ctes
                .iter()
                .any(|ic| select_stmt_references_table(&ic.select, &cte.name.name))
            {
                return Err(SqlError::runtime(format!(
                    "circular reference: {}",
                    cte.name.name
                )));
            }
            let inner_runner = self
                .child_with_ctes(existing.clone())
                .materialize_with(inner_with, None, outer_scopes)?;
            inner_runner.ctes
        } else {
            existing.clone()
        };

        let mut base_body = Cow::Borrowed(flat[0].1);
        for (op, b) in &flat[1..rec_start] {
            base_body = Cow::Owned(SelectBody::Compound {
                span: base_body.span(),
                op: op.unwrap(),
                left: Box::new(base_body.into_owned()),
                right: Box::new((*b).clone()),
            });
        }
        let key = cte.name.name.to_ascii_lowercase();
        let mut terms: Vec<Term> = flat[rec_start..]
            .iter()
            .map(|(op, b)| Term {
                distinct: *op == Some(CompoundOperator::Union),
                stmt: bare_select((*b).clone()),
                tagged: None,
            })
            .collect();
        let any_distinct = terms.iter().any(|t| t.distinct);

        let base_runner = self.child_with_ctes(base_existing.clone());
        let mut branches = Vec::new();
        let (base_cols, mut collations, base_rows) = base_runner.execute_select_body_depth(
            &base_body,
            outer_scopes,
            base_runner.query_depth,
            Some(&mut branches),
        )?;
        let mut columns = apply_cte_column_names(cte, &base_cols)?;
        let width = columns.len();
        let meter = self.options.meter.as_deref();
        let mut affinities = Vec::with_capacity(width);
        let base_affinities = base_cols.iter().map(|c| c.affinity);
        self.add_branch_affinities(&base_body, base_affinities, &mut affinities);

        let frontier = |columns: &[ScopeColumn]| {
            let mut columns = columns.to_vec();
            columns.push(ScopeColumn {
                table: None,
                name: SharedStr::fixed(QUEUE_COLUMN),
                affinity: Affinity::Integer,
                collation: SharedStr::BINARY,
                is_rowid_alias: false,
                holds_json: false,
            });
            let mem = MemoryGuard::new(meter);
            Rc::new(CteTable::new(columns, Vec::new(), Rest::Done, mem))
        };
        let mut visible = base_existing;
        visible.insert(key.clone(), frontier(&columns));

        // Check every recursive term now: the base may be empty, `LIMIT` may stop before them, or
        // this may be a `validate_only` run.
        let checker = self.child_with_ctes(visible.clone()).with_validate_only();
        for t in &terms {
            let (cols, colls, _) = checker.execute_select_stmt_meta(&t.stmt, outer_scopes)?;
            if cols.len() != width {
                return Err(SqlError::runtime(
                    "SELECTs to the left and right of UNION do not have the same number of result columns",
                ));
            }
            // The first collation in any branch is used to compare queued rows.
            for (have, new) in collations.iter_mut().zip(colls) {
                if have.name.is_none() {
                    *have = new;
                }
            }
            let term_affinities = cols.iter().map(|c| c.affinity);
            checker.add_branch_affinities(&t.stmt.body, term_affinities, &mut affinities);
            if let SelectBody::Core(core) = &t.stmt.body {
                branches.push(checker.compound_branch(&cols, Some(core)));
            }
        }
        for (col, affinity) in columns.iter_mut().zip(affinities) {
            col.affinity = affinity.result();
        }
        let frontier = frontier(&columns);
        visible.insert(key.clone(), Rc::clone(&frontier));
        let collations = collations
            .iter()
            .map(|c| self.collation(c.name.as_deref().unwrap_or("BINARY")))
            .collect::<SqlResult<Vec<_>>>()?;
        let order = match &cte.select.order_by {
            Some(terms) => Some(self.queue_order(terms, &collations, &branches)?),
            None => None,
        };
        if self.validate_only {
            self.apply_order_and_limit(
                &columns,
                Vec::new(),
                None,
                None,
                None,
                cte.select.order_by_all.as_ref(),
                cte.select.limit.as_ref(),
                outer_scopes,
            )?;
            let mem = MemoryGuard::new(meter);
            return Ok(Some(CteTable::new(columns, Vec::new(), Rest::Done, mem)));
        }

        let (mut offset, mut cap) = (0, usize::MAX);
        if let (Some(lim), None) = (&cte.select.limit, &cte.select.order_by_all) {
            let env = self.make_env();
            let count = eval_limit_int(&lim.count, outer_scopes, &env)?;
            if let Some(o) = &lim.offset {
                let o = eval_limit_int(o, outer_scopes, &env)?.max(0);
                offset = usize::try_from(o).unwrap_or(usize::MAX);
            }
            // A negative count means no limit.
            cap = match usize::try_from(count) {
                Ok(0) => 0,
                Ok(n) => offset.saturating_add(n),
                Err(_) => usize::MAX,
            };
        }
        let dedup = if any_distinct {
            Some(RowDedup::new(&collations, meter))
        } else {
            None
        };
        let heap = order.map(|o| (Rc::new(o), BinaryHeap::new()));
        let simple = terms
            .iter()
            .map(|t| self.simple_term(t, &key, &columns, &checker, outer_scopes))
            .collect::<SqlResult<Option<Vec<_>>>>()?;
        if simple.is_none() {
            for term in &mut terms {
                term.tagged = tagged(&term.stmt, &key);
            }
        }

        let mut recursion = Recursion {
            exec: self.child_with_ctes(visible),
            frontier,
            terms,
            simple,
            dedup,
            heap,
            seq: 0,
            next: 0,
            batch: 1,
            levels: 0,
            level_end: 0,
            cap,
        };
        let mut rows = Vec::with_capacity(base_rows.len());
        let mut mem = MemoryGuard::new(meter);
        for row in base_rows {
            recursion.accept(row, true, &mut rows, &mut mem)?;
        }
        rows.truncate(cap);
        // The rows can wait only if they do not depend on where they are read.
        let on_demand = offset == 0
            && cte.select.order_by_all.is_none()
            && !recursion.exec.is_correlated(&cte.select, outer_scopes);
        let read_once = read_once && on_demand && recursion.exec.is_deterministic(&cte.select);
        let table = CteTable::new(columns, rows, Rest::Recursion(Box::new(recursion)), mem);
        if on_demand {
            if read_once {
                table.read_once.set(true);
                table.again.set(Some(Box::new(Deferred {
                    exec: self.child_with_ctes(existing.clone()),
                    cte: cte.clone(),
                    narrowed: true,
                    is_recursive: true,
                })));
            }
            return Ok(Some(table));
        }
        table.fill(usize::MAX, usize::MAX, outer_scopes)?;
        let mut rows = table.rows.take();
        rows.drain(..offset.min(rows.len()));
        if cte.select.order_by_all.is_some() {
            rows = self.apply_order_and_limit(
                table.columns()?,
                rows,
                None,
                None,
                None,
                cte.select.order_by_all.as_ref(),
                cte.select.limit.as_ref(),
                outer_scopes,
            )?;
        }
        table.rows.replace(rows);
        Ok(Some(table))
    }

    /// Resolve the `ORDER BY` of a recursive CTE.
    fn queue_order(
        &self,
        terms: &[OrderingTerm],
        collations: &[&'a Collation],
        branches: &[CompoundBranch<'_>],
    ) -> SqlResult<QueueOrder<'a>> {
        let width = collations.len();
        let mut out = Vec::with_capacity(terms.len());
        for (tidx, term) in terms.iter().enumerate() {
            let mut inner = &term.expr;
            while let Expr::Collate {
                operand, collation, ..
            } = inner
            {
                self.collation(&collation.name)?;
                inner = operand;
            }
            let pos = match integer_ordinal_with_collation(&term.expr) {
                Some((ord, _)) if ord < 1 || ord > width => {
                    return Err(SqlError::runtime(format!(
                        "{} ORDER BY term out of range - should be between 1 and {width}",
                        ordinal_label(tidx + 1)
                    )));
                }
                Some((ord, _)) => ord - 1,
                None => self.resolve_compound_order_term(inner, branches).ok_or_else(|| {
                    SqlError::runtime(format!(
                        "{} ORDER BY term does not match any column in the result set",
                        ordinal_label(tidx + 1)
                    ))
                })?,
            };
            let coll = match &term.expr {
                Expr::Collate { collation, .. } => self.collation(&collation.name)?,
                _ => collations[pos],
            };
            let dir = term.order.unwrap_or(SortOrder::Asc);
            out.push((pos, dir, term.nulls, coll));
        }
        Ok(QueueOrder { terms: out })
    }

    /// `term` resolved against the recursive table `key`, if it reads nothing else.
    fn simple_term(
        &self,
        term: &Term,
        key: &str,
        columns: &[ScopeColumn],
        checker: &QueryExec<'a>,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<Option<SimpleTerm>> {
        let SelectBody::Core(core) = &term.stmt.body else {
            return Ok(None);
        };
        let Some(FromSource::Table(ft)) = &core.from else {
            return Ok(None);
        };
        if ft.schema.is_some() || !ft.name.name.eq_ignore_ascii_case(key) || core.windows.is_some()
        {
            return Ok(None);
        }
        let expanded = checker.expand_aliases(core, None, outer_scopes)?;
        let core = expanded.as_ref().map_or(core.as_ref(), |(core, _)| core);
        let alias = ft.alias.as_ref().unwrap_or(&ft.name).name.as_str();
        let from = CteTable::new(columns.to_vec(), Vec::new(), Rest::Done, MemoryGuard::new(None))
            .relation(alias)?;
        let items = expand_result_columns(checker, core, &from)?;
        Ok(Some(SimpleTerm {
            distinct: term.distinct,
            filter: core.where_clause.clone(),
            items: items.into_iter().map(ProjectedItem::into_owned).collect(),
            from,
        }))
    }

    /// Relation for `FROM cte`. Rows that `reader` does not need may be missing.
    pub(super) fn cte_relation(
        &self,
        cte: &CteTable<'_>,
        reader: &Reader<'_>,
    ) -> SqlResult<Relation> {
        let alias = reader.alias.unwrap_or_default();
        if self.validate_only {
            return cte.relation(alias);
        }
        if let Some(rel) = cte.narrowed(reader)? {
            return Ok(rel);
        }
        let row_cap = reader.cap.filter(|_| reader.filter.is_none());
        let charge = |rows: &[Row]| {
            self.charge_steps((rows.len() as u64).max(1))?;
            let bytes = rows.iter().map(|r| estimate_row_bytes(r)).sum();
            MemoryGuard::new(self.options.meter.as_deref()).reserve(bytes)
        };
        if row_cap.is_none() {
            if let Some(rows) = cte.hand_over()? {
                charge(&rows)?;
                let mut rel = cte.relation(alias)?;
                rel.rows = rows;
                return Ok(rel);
            }
        }
        let rows = match row_cap {
            Some(cap) => {
                cte.fill(cap, cap, &[])?;
                cte.rows.borrow()
            }
            None => cte.all()?,
        };
        let rows = &rows[..rows.len().min(row_cap.unwrap_or(usize::MAX))];
        charge(rows)?;
        let mut rel = cte.relation(alias)?;
        rel.rows = rows.to_vec();
        Ok(rel)
    }

    /// `FROM cte WHERE ...` with nothing else in `FROM`: only matching rows are copied, and rows
    /// are made only until `row_cap` of them match.
    pub(super) fn try_filtered_cte(
        &self,
        source: &FromSource,
        where_expr: Option<&Expr>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
        row_cap: Option<usize>,
        top: Option<(&SelectCore, &[OrderingTerm], usize)>,
    ) -> SqlResult<Option<Relation>> {
        let (false, FromSource::Table(ft), Some(where_expr)) =
            (self.validate_only, source, where_expr)
        else {
            return Ok(None);
        };
        if ft.schema.is_some() || ft.indexed_by.is_some() {
            return Ok(None);
        }
        let Some(cte) = self.ctes.get(&ft.name.name.to_ascii_lowercase()) else {
            return Ok(None);
        };
        let alias = &ft.alias.as_ref().unwrap_or(&ft.name).name;
        let cap = row_cap.unwrap_or(usize::MAX);
        let reader = Reader {
            alias: Some(alias),
            filter: Some(where_expr),
            names_complete: true,
            scopes: outer_scopes,
            cap: row_cap,
            top,
        };
        if let Some(mut rel) = cte.narrowed(&reader)? {
            let mut compiled = self.row_filter(&rel, where_expr, outer_scopes, env)?;
            let rows = std::mem::take(&mut rel.rows);
            let mut kept = Vec::with_capacity(rows.len());
            for row in rows {
                if kept.len() == cap {
                    break;
                }
                self.charge_steps(1)?;
                if self.keep_row(&rel, &mut compiled, where_expr, &row, outer_scopes, env)? {
                    kept.push(row);
                }
            }
            rel.rows = kept;
            return Ok(Some(rel));
        }
        if row_cap.is_none() {
            cte.all()?;
        }
        let mut rel = cte.relation(alias)?;
        let mut compiled = self.row_filter(&rel, where_expr, outer_scopes, env)?;
        if cap == 0 {
            return Ok(Some(rel));
        }
        let mut rows = Vec::new();
        cte.visit(row_cap.is_none(), &mut |row| {
            self.charge_steps(1)?;
            if self.keep_row(&rel, &mut compiled, where_expr, row, outer_scopes, env)? {
                rows.push(row.to_vec());
            }
            Ok(rows.len() < cap)
        })?;
        rel.rows = rows;
        Ok(Some(rel))
    }
}
