//! Does a subquery depend on the row of the query around it?
//!
//! One that does not is run once, whatever is in it: all rows get the same `(SELECT random())`, and
//! an `UPDATE` does not change what `(SELECT sum(x) FROM t)` is for the rows to come.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use xdb_parser::{
    ColumnRef, Expr, FromSource, FunctionExpr, LikeOperator, ResultColumn, SelectBody, SelectCore,
    SelectStmt, Span, WindowSpec,
};

use super::names::{Found, Sources};
use super::outer_aggregates::columns_of;
use super::QueryExec;
use crate::eval::{any_in_expr, any_in_select, EvalScope, OuterRef, Part, ScopeColumn};

/// Functions that may give something else each time, besides those of the application.
const VARYING: [&str; 6] = [
    "random",
    "randomblob",
    "changes",
    "total_changes",
    "last_insert_rowid",
    "sqlite_offset",
];

/// Views in views, up to the depth where they are taken to be circular.
const MAX_VIEW_DEPTH: usize = 32;
/// A subquery that uses more columns of the queries around it is hardly ever the same again.
const MAX_COLUMNS: usize = 8;

/// A `SELECT` within the subquery, as seen from one of its parts.
#[derive(Clone, Copy)]
struct Level<'l, 'a> {
    sources: &'l Sources<'l>,
    /// Knows the tables of `WITH`.
    exec: &'l QueryExec<'a>,
    /// Results whose aliases can be used there.
    results: &'l [ResultColumn],
    around: Option<&'l Level<'l, 'a>>,
}

/// The rows that a subquery may depend on.
struct Outer<'o> {
    scopes: &'o [EvalScope<'o>],
    /// If all of the subquery is to be looked at: a bit for each scope that it refers to.
    used: Option<Cell<u64>>,
    /// The columns of `scopes` that it refers to, or `None` once there is something else.
    columns: Option<RefCell<Option<Vec<OuterRef>>>>,
    calls: Option<Calls<'o>>,
}

/// Looks for aggregates in subqueries that belong to the query with the subqueries.
struct Calls<'o> {
    is_aggregate: &'o dyn Fn(&FunctionExpr) -> bool,
    /// Looks for a column in that query.
    find: &'o dyn Fn(&ColumnRef) -> Found,
    found: RefCell<Vec<Span>>,
    /// Can the part that is looked at have aggregates? `WHERE` can if the subquery itself has some
    /// in its results, or `GROUP BY`.
    are_allowed: Cell<bool>,
    /// Does the subquery that is looked at have aggregates of its own?
    has_own: Cell<bool>,
}

impl<'o> Outer<'o> {
    /// The columns of `scopes`, up to the first one that is used.
    fn any_of(scopes: &'o [EvalScope<'o>]) -> Self {
        Self {
            scopes,
            used: None,
            columns: None,
            calls: None,
        }
    }

    fn has(&self, c: &ColumnRef) -> bool {
        self.scopes.iter().any(|scope| Self::is_in(scope, c))
    }

    fn is_in(scope: &EvalScope<'_>, c: &ColumnRef) -> bool {
        let mut aliases = scope.aliases.unwrap_or_default().iter();
        scope.columns.iter().any(|column| Self::names(c, column))
            || c.table.is_none()
                && aliases.any(|(alias, ..)| alias.eq_ignore_ascii_case(&c.column.name))
    }

    /// Is `c`, used at `level`, one of these columns, and is that enough to know?
    fn is_meant_by<'a>(&self, c: &ColumnRef, level: Option<&Level<'_, 'a>>) -> bool {
        if let Some(columns) = &self.columns {
            if Self::reaches_out(c, level) {
                self.note(c, &mut columns.borrow_mut());
            }
            return false;
        }
        if !self.has(c) || !Self::reaches_out(c, level) {
            return false;
        }
        let Some(used) = &self.used else {
            return true;
        };
        for (i, scope) in self.scopes.iter().enumerate() {
            if Self::is_in(scope, c) {
                used.set(used.get() | 1 << i);
            }
        }
        false
    }

    /// Add the columns that `c` may mean.
    fn note(&self, c: &ColumnRef, columns: &mut Option<Vec<OuterRef>>) {
        let Some(found) = columns else {
            return;
        };
        let mut is_known = false;
        for (i, scope) in self.scopes.iter().enumerate() {
            let is_alias = scope.aliases.is_some_and(|a| !a.is_empty());
            for (col, column) in scope.columns.iter().enumerate() {
                if Self::names(c, column) {
                    let at = OuterRef { scope: i, col };
                    is_known = true;
                    if !found.contains(&at) {
                        found.push(at);
                    }
                }
            }
            if is_alias {
                is_known = false;
                break;
            }
        }
        if !is_known || found.len() > MAX_COLUMNS {
            *columns = None;
        }
    }

    /// Is `call`, used at `level`, an aggregate or window function, while looking for such? Then its
    /// arguments cannot have another one.
    fn is_noted<'a>(&self, call: &FunctionExpr, level: Option<&Level<'_, 'a>>) -> bool {
        let Some(calls) = &self.calls else {
            return false;
        };
        if !(calls.is_aggregate)(call) {
            return call.over.is_some();
        }
        let columns = columns_of(call).unwrap_or_default();
        if columns.is_empty() || columns.iter().any(|c| !Self::reaches_out(c, level)) {
            calls.has_own.set(true);
            return true;
        }
        let found: Vec<Found> = columns.into_iter().map(calls.find).collect();
        if calls.are_allowed.get()
            && !found.contains(&Found::Unknown)
            && found.iter().any(|&found| found != Found::Nothing)
        {
            calls.found.borrow_mut().push(call.span);
        }
        true
    }

    fn names(c: &ColumnRef, column: &ScopeColumn) -> bool {
        column.is_named(&c.column.name)
            && c.table.as_ref().is_none_or(|t| {
                let table = column.table.as_deref();
                table.is_some_and(|table| table.eq_ignore_ascii_case(&t.name))
            })
    }

    /// Does `c`, used at `level`, mean something outside of the subquery?
    fn reaches_out<'a>(c: &ColumnRef, mut level: Option<&Level<'_, 'a>>) -> bool {
        let name = c.column.name.as_str();
        while let Some(l) = level {
            let table = c.table.as_ref().map(|t| t.name.as_str());
            match l.sources.find(l.exec, table, name) {
                Found::Column { .. } => return false,
                Found::Unknown => return true,
                Found::Nothing => {}
            }
            let is_alias = |result: &ResultColumn| {
                let ResultColumn::Expr(e) = result else {
                    return false;
                };
                let alias = e.alias.as_ref();
                alias.is_some_and(|alias| alias.name.eq_ignore_ascii_case(name))
            };
            if table.is_none() && l.results.iter().any(is_alias) {
                return false;
            }
            level = l.around;
        }
        true
    }

    fn used_in_select<'a>(
        &self,
        exec: &QueryExec<'a>,
        select: &SelectStmt,
        around: Option<&Level<'_, 'a>>,
    ) -> bool {
        let with_ctes;
        let exec = match &select.with {
            Some(with) => {
                with_ctes = exec.with_names_of(with);
                let mut ctes = with.ctes.iter();
                if ctes.any(|cte| self.used_in_select(&with_ctes, &cte.select, around)) {
                    return true;
                }
                &with_ctes
            }
            None => exec,
        };
        let mut limit = select.limit.iter().flat_map(|limit| {
            let offset = limit.offset.as_deref();
            std::iter::once(limit.count.as_ref()).chain(offset)
        });
        if self.allowing(false, || limit.any(|e| self.used_in(e, exec, around))) {
            return true;
        }
        let mut order_by = select.order_by.iter().flatten().map(|term| &term.expr);
        if let SelectBody::Core(core) = &select.body {
            return self.used_in_core(exec, core, order_by, around);
        }
        self.used_in_body(exec, &select.body, around)
            // These are the names of results.
            || order_by.any(|e| !matches!(e, Expr::Column(_)) && self.used_in(e, exec, around))
    }

    fn used_in_body<'a>(
        &self,
        exec: &QueryExec<'a>,
        body: &SelectBody,
        around: Option<&Level<'_, 'a>>,
    ) -> bool {
        match body {
            SelectBody::Core(core) => self.used_in_core(exec, core, std::iter::empty(), around),
            SelectBody::Values(values) => {
                let mut items = values.rows.iter().flat_map(|row| &row.items);
                self.allowing(true, || items.any(|e| self.used_in(e, exec, around)))
            }
            SelectBody::Compound { left, right, .. } => {
                self.used_in_body(exec, left, around) || self.used_in_body(exec, right, around)
            }
        }
    }

    fn used_in_core<'q, 'a>(
        &self,
        exec: &QueryExec<'a>,
        core: &'q SelectCore,
        order_by: impl Iterator<Item = &'q Expr>,
        around: Option<&Level<'_, 'a>>,
    ) -> bool {
        let sources = exec.sources(core);
        let mut level = Level {
            sources: &sources,
            exec,
            results: &[],
            around,
        };
        let in_result = |result: &ResultColumn| match result {
            ResultColumn::Expr(e) => self.used_in(&e.expr, exec, Some(&level)),
            ResultColumn::Star(star) => {
                let mut replaced = star.replace.iter().flatten();
                replaced.any(|r| self.used_in(&r.expr, exec, Some(&level)))
            }
        };
        let had_own = self.calls.as_ref().map(|c| c.has_own.replace(false));
        if self.allowing(true, || core.columns.iter().any(in_result)) {
            return true;
        }
        let is_aggregate = core.group_by.is_some()
            || core.group_by_all
            || self.calls.as_ref().is_some_and(|c| c.has_own.get());
        if let Some(from) = &core.from {
            if self.allowing(is_aggregate, || self.used_in_from(from, &level)) {
                return true;
            }
            level.results = &core.columns;
        }
        let used_in = |e: &Expr| self.used_in(e, exec, Some(&level));
        let mut group_by = core.group_by.iter().flatten();
        let mut after_grouping = core.having.iter().chain(order_by);
        let mut windows = core.windows.iter().flatten();
        let is_used = self.allowing(is_aggregate, || core.where_clause.iter().any(used_in))
            || self.allowing(false, || group_by.any(used_in))
            || self.allowing(true, || after_grouping.any(used_in))
            || windows.any(|w| self.used_in_window(&w.window, &level));
        if let (Some(calls), Some(had_own)) = (&self.calls, had_own) {
            calls.has_own.set(had_own);
        }
        is_used
    }

    /// Look at parts of a subquery that can have aggregates or not.
    fn allowing(&self, are_allowed: bool, look: impl FnOnce() -> bool) -> bool {
        let Some(calls) = &self.calls else {
            return look();
        };
        let before = calls.are_allowed.replace(are_allowed);
        let result = look();
        calls.are_allowed.set(before);
        result
    }

    fn used_in_window<'a>(&self, window: &WindowSpec, level: &Level<'_, 'a>) -> bool {
        let frame = window.frame.iter();
        let bounds = frame.flat_map(|f| std::iter::once(&f.from).chain(&f.to));
        let order_by = window.order_by.iter().flatten();
        (window.partition_by.iter().flatten())
            .chain(order_by.map(|term| &term.expr))
            .chain(bounds.filter_map(|bound| bound.expr.as_deref()))
            .any(|e| self.used_in(e, level.exec, Some(level)))
    }

    fn used_in_from<'a>(&self, from: &FromSource, level: &Level<'_, 'a>) -> bool {
        match from {
            FromSource::Table(_) => false,
            FromSource::Function(f) => {
                let mut args = f.args.iter();
                args.any(|e| self.used_in(e, level.exec, Some(level)))
            }
            FromSource::Subquery(s) => self.used_in_select(level.exec, &s.select, level.around),
            FromSource::Group(g) => self.used_in_from(&g.source, level),
            FromSource::Join {
                left, right, on, ..
            } => {
                let mut on = on.iter();
                self.used_in_from(left, level)
                    || self.used_in_from(right, level)
                    || on.any(|e| self.used_in(e, level.exec, Some(level)))
            }
        }
    }

    fn used_in<'a>(
        &self,
        expr: &Expr,
        exec: &QueryExec<'a>,
        level: Option<&Level<'_, 'a>>,
    ) -> bool {
        match expr {
            Expr::Column(c) => self.is_meant_by(c, level),
            Expr::Subquery { select, .. } | Expr::Exists { select, .. } => {
                self.used_in_select(exec, select, level)
            }
            Expr::InSelect {
                operand, select, ..
            } => self.used_in(operand, exec, level) || self.used_in_select(exec, select, level),
            Expr::Function(call) if self.is_noted(call, level) => false,
            _ => {
                let mut children = xdb_parser::expr_children(expr).into_iter();
                children.any(|e| self.used_in(e, exec, level))
            }
        }
    }
}

impl QueryExec<'_> {
    /// Does `select` refer to a column of `outer`? Also true where that is hard to tell.
    pub(super) fn is_correlated(&self, select: &SelectStmt, outer: &[EvalScope<'_>]) -> bool {
        !outer.is_empty() && Outer::any_of(outer).used_in_select(self, select, None)
    }

    /// Which of up to 64 `scopes` does `select` refer to? Those where that is hard to tell are
    /// among them. A bit for each.
    pub(super) fn scopes_used(&self, select: &SelectStmt, scopes: &[EvalScope<'_>]) -> u64 {
        let outer = Outer {
            scopes,
            used: Some(Cell::new(0)),
            columns: None,
            calls: None,
        };
        outer.used_in_select(self, select, None);
        outer.used.map_or(0, Cell::into_inner)
    }

    /// The columns of `scopes` that `select` refers to, and maybe others. `None` if it may depend on
    /// something else of the queries around it.
    pub(super) fn columns_used(
        &self,
        select: &SelectStmt,
        scopes: &[EvalScope<'_>],
    ) -> Option<Vec<OuterRef>> {
        let outer = Outer {
            scopes,
            used: None,
            columns: Some(RefCell::new(Some(Vec::new()))),
            calls: None,
        };
        outer.used_in_select(self, select, None);
        outer.columns?.into_inner()
    }

    /// Where in the subqueries of `expr` are aggregates that only use columns from outside of them,
    /// among these some that `find` knows?
    pub(super) fn calls_with_columns(
        &self,
        expr: &Expr,
        is_aggregate: &dyn Fn(&FunctionExpr) -> bool,
        find: &dyn Fn(&ColumnRef) -> Found,
    ) -> Vec<Span> {
        let outer = Outer {
            scopes: &[],
            used: None,
            columns: None,
            calls: Some(Calls {
                is_aggregate,
                find,
                found: RefCell::default(),
                // Those that are not in a subquery are where they belong.
                are_allowed: Cell::new(false),
                has_own: Cell::new(false),
            }),
        };
        outer.used_in(expr, self, None);
        outer.calls.map_or(Vec::new(), |c| c.found.into_inner())
    }

    /// Does `select` give the same every time as long as the database does not change?
    pub(super) fn is_deterministic(&self, select: &SelectStmt) -> bool {
        !any_in_select(select, &|part| self.may_vary(part))
    }

    pub(super) fn is_deterministic_expr(&self, expr: &Expr) -> bool {
        !any_in_expr(expr, &|part| self.may_vary(part))
    }

    fn may_vary(&self, part: Part<'_>) -> bool {
        match part {
            Part::Expr(Expr::Function(f)) => {
                let name = f.name.name.as_str();
                VARYING.iter().any(|v| v.eq_ignore_ascii_case(name))
                    || (self.options.functions).has_custom_scalar(name, f.args.len())
            }
            Part::Expr(Expr::Like { op, .. }) => {
                matches!(op, LikeOperator::Regexp | LikeOperator::Match)
            }
            Part::Expr(Expr::InTable {
                schema,
                table,
                args: None,
                ..
            }) => self.table_may_vary(schema.as_ref().map(|s| s.name.as_str()), &table.name),
            Part::From(FromSource::Table(t)) => {
                self.table_may_vary(t.schema.as_ref().map(|s| s.name.as_str()), &t.name.name)
            }
            _ => false,
        }
    }

    fn table_may_vary(&self, schema: Option<&str>, name: &str) -> bool {
        if schema.is_none() && self.ctes.contains_key(&name.to_ascii_lowercase()) {
            return false;
        }
        if let Ok(Some(_)) = self.catalog.get_table_arc(schema, name) {
            return false;
        }
        let Ok(Some(view)) = self.catalog.get_view(schema, name) else {
            return true;
        };
        let inside = self.child_with_ctes(HashMap::new());
        let select = self.view_select(&view);
        inside.query_depth >= MAX_VIEW_DEPTH || !select.is_ok_and(|s| inside.is_deterministic(&s))
    }
}
