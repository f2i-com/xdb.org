//! What writing to a table can change elsewhere, through triggers and foreign key actions.
//!
//! `UPDATE` and `DELETE` choose their rows first and then change one after the other. Only if an
//! earlier row can have changed a later one, or what its `SET` clause reads, that has to be looked
//! at again.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use xdb_parser::{
    join_flag, BinaryOp, ColumnRef, CommonTableExpr, CompoundOperator, Expr, ForeignKeyAction,
    FromSource, ResultColumn, SelectBody, SelectCore, SelectStmt, TriggerEventKind, TriggerStep,
    UpdateStmt, WithClause,
};
use xdb_sql::{any_in_expr, KeptSubqueries, Part};

use crate::schema::{SchemaCatalog, TableInfo};
use crate::write::connection::parse_view_ddl_stmt;
use crate::write::fk::{incoming_fks_for, named_parent_cids, resolve_parent_key_cids};
use crate::write::trigger::{compile_triggers_for_target, CompiledTrigger};

/// Names of tables, in lower case.
pub(crate) type TableNames = HashSet<String>;

/// The tables that triggers and foreign key actions may write to when rows of `table` are updated
/// or deleted. It is only one of them itself if that can happen to its other rows, too.
pub(crate) fn written_through(
    schema: &SchemaCatalog,
    table: &str,
    events: &[TriggerEventKind],
    foreign_keys: bool,
) -> TableNames {
    let mut triggers: HashMap<String, Vec<Arc<CompiledTrigger>>> = HashMap::new();
    let mut seen: HashSet<(String, TriggerEventKind)> = HashSet::new();
    let table = table.to_ascii_lowercase();
    let mut pending: Vec<_> = events.iter().map(|&e| (table.clone(), e)).collect();
    while let Some((table, event)) = pending.pop() {
        let of_table = triggers
            .entry(table.clone())
            .or_insert_with(|| compile_triggers_for_target(schema, &table));
        let mut reached = Vec::new();
        for step in of_table
            .iter()
            .filter(|t| t.event == event)
            .flat_map(|t| &t.body)
        {
            // Conflicts may be resolved by deleting rows or, with an upsert, by updating them.
            let (name, events): (_, &[_]) = match step {
                TriggerStep::Insert(s) => (
                    &s.table.name.name,
                    &[
                        TriggerEventKind::Insert,
                        TriggerEventKind::Update,
                        TriggerEventKind::Delete,
                    ],
                ),
                TriggerStep::Update(s) => (
                    &s.table.name.name,
                    &[TriggerEventKind::Update, TriggerEventKind::Delete],
                ),
                TriggerStep::Delete(s) => (&s.table.name.name, &[TriggerEventKind::Delete]),
                TriggerStep::Select(_) => continue,
            };
            reached.extend(events.iter().map(|&e| (name.to_ascii_lowercase(), e)));
        }
        if foreign_keys && event != TriggerEventKind::Insert {
            for (child, fk) in incoming_fks_for(schema, &table) {
                let action = match event {
                    TriggerEventKind::Delete => &fk.on_delete,
                    _ => &fk.on_update,
                };
                let event = match action {
                    ForeignKeyAction::NoAction | ForeignKeyAction::Restrict => continue,
                    ForeignKeyAction::Cascade => event,
                    ForeignKeyAction::SetNull | ForeignKeyAction::SetDefault => {
                        TriggerEventKind::Update
                    }
                };
                reached.push((child.to_ascii_lowercase(), event));
            }
        }
        for next in reached {
            if seen.insert(next.clone()) {
                pending.push(next);
            }
        }
    }
    seen.into_iter().map(|(table, _)| table).collect()
}

/// Can a subquery in `expr` read `table` or one of `written`? Views and the like are not looked
/// into: they may.
pub(crate) fn reads_any(
    expr: &Expr,
    schema: &SchemaCatalog,
    table: &str,
    written: &TableNames,
) -> bool {
    let may_change = |name: &str| {
        name.eq_ignore_ascii_case(table)
            || written.contains(&name.to_ascii_lowercase())
            || schema.table(name).is_none_or(|t| t.system)
    };
    let is_constant = |function: &str| {
        ["json_each", "json_tree", "generate_series"]
            .iter()
            .any(|f| f.eq_ignore_ascii_case(function))
    };
    any_in_expr(expr, &|part| match part {
        Part::Expr(Expr::InTable { table, .. }) => may_change(&table.name),
        Part::From(FromSource::Table(t)) => may_change(&t.name.name),
        Part::From(FromSource::Function(f)) => !is_constant(&f.name.name),
        _ => false,
    })
}

/// What the subqueries in the `SET` clause of an `UPDATE` see of the rows updated before.
pub(crate) struct SetSubqueries<'q> {
    pub(crate) stmt: &'q UpdateStmt,
    pub(crate) schema: &'q SchemaCatalog,
    pub(crate) table: &'q TableInfo,
    /// The columns that are assigned.
    pub(crate) changed: Vec<bool>,
    /// Rows may be deleted, too.
    pub(crate) replaces: bool,
    /// SQLite updates each row as soon as it is found.
    pub(crate) one_pass: bool,
}

impl SetSubqueries<'_> {
    /// Can a subquery in `expr` read what is changed in other rows, being run for every row (with
    /// `copy`: once)?
    pub(crate) fn read_changes(&self, expr: &Expr, copy: bool) -> bool {
        any_in_expr(expr, &|part| match part {
            Part::Expr(
                subquery @ (Expr::Subquery { .. }
                | Expr::Exists { .. }
                | Expr::InSelect { .. }
                | Expr::InTable { .. }),
            ) => {
                reads_any(subquery, self.schema, &self.table.name, &TableNames::new())
                    && (self.replaces || self.reads_changed_column(subquery))
                    && self.reads_copy(subquery) == copy
            }
            _ => false,
        })
    }

    fn is_changed(&self, name: &str) -> bool {
        let column = self.table.column_named(name);
        let is_rowid = || ["rowid", "oid", "_rowid_"].iter().any(|r| r.eq_ignore_ascii_case(name));
        let column = column.or_else(|| self.table.ipk_column.filter(|_| is_rowid()));
        column.is_some_and(|cid| is_changed(self.table, cid, &self.changed))
    }

    /// Is there a column in `subquery` that is called like one that is assigned? Views and the like
    /// are not looked into: they may have some.
    fn reads_changed_column(&self, subquery: &Expr) -> bool {
        // `EXISTS (SELECT * ...)` does not read the columns.
        let unread = RefCell::new(Vec::new());
        any_in_expr(subquery, &|part| match part {
            Part::Expr(Expr::Column(c)) => self.is_changed(&c.column.name),
            Part::Expr(Expr::Exists { select, .. }) => {
                if let SelectBody::Core(core) = &select.body {
                    let stars = core.columns.iter().filter_map(|column| match column {
                        ResultColumn::Star(star) => Some(std::ptr::from_ref(star)),
                        ResultColumn::Expr(_) => None,
                    });
                    unread.borrow_mut().extend(stars);
                }
                false
            }
            Part::Star(star) => !unread.borrow().contains(&std::ptr::from_ref(star)),
            Part::Expr(Expr::InTable { .. }) => true,
            Part::From(FromSource::Table(t)) => {
                self.schema.table(&t.name.name).is_none_or(|t| t.system)
            }
            Part::From(FromSource::Join { operator, using, .. }) => {
                using.is_some() || operator.flags & join_flag::NATURAL != 0
            }
            _ => false,
        })
    }

    /// Does SQLite run what `subquery` reads only once, for the first row? It does so with a CTE
    /// that is materialized, and with a query it cannot make part of `subquery` if it needs a
    /// temporary index on it, as in `(SELECT n FROM (SELECT a, count(*) AS n FROM t GROUP BY a) AS x
    /// WHERE x.a = t.a)`. That it does not make one after it has chosen all rows is by chance.
    fn reads_copy<'s>(&'s self, subquery: &'s Expr) -> bool {
        let (Expr::Subquery { select, .. }
        | Expr::Exists { select, .. }
        | Expr::InSelect { select, .. }) = subquery
        else {
            return false;
        };
        let SelectBody::Core(core) = &select.body else {
            return false;
        };
        let of_view;
        let (alias, query) = match &core.from {
            Some(FromSource::Subquery(s)) => (s.alias.as_ref(), s.select.as_ref()),
            Some(FromSource::Table(t)) if t.schema.is_none() => {
                let name = t.name.name.as_str();
                let is_named = |cte: &&CommonTableExpr| cte.name.name.eq_ignore_ascii_case(name);
                let find = |with: &'s Option<WithClause>| with.iter().flat_map(|w| &w.ctes).find(is_named);
                let own = find(&select.with);
                let query = match own.or_else(|| find(&self.stmt.with)) {
                    Some(cte) => {
                        let is_shared = || own.is_none() && self.uses_of(name) > 1;
                        if cte.materialized.unwrap_or_else(is_shared) {
                            return !self.reads_beside_from(select, core);
                        }
                        &*cte.select
                    }
                    None => {
                        let view = self.schema.view(name);
                        match view.and_then(|view| parse_view_ddl_stmt(&view.sql)) {
                            Some(view) => {
                                of_view = view.select;
                                &of_view
                            }
                            None => return false,
                        }
                    }
                };
                (Some(t.alias.as_ref().unwrap_or(&t.name)), query)
            }
            _ => return false,
        };
        self.one_pass
            && is_grouped(query)
            && (core.where_clause.as_ref()).is_some_and(|e| has_key(e, alias.map(|a| a.name.as_str())))
            && !self.reads_beside_from(select, core)
    }

    fn uses_of(&self, cte: &str) -> usize {
        let count = Cell::new(0);
        let exprs = self.stmt.set.iter().map(|sc| &sc.expr);
        for expr in exprs.chain(&self.stmt.where_clause) {
            any_in_expr(expr, &|part| {
                if matches!(part, Part::From(FromSource::Table(t)) if t.name.name.eq_ignore_ascii_case(cte)) {
                    count.set(count.get() + 1);
                }
                false
            });
        }
        count.get()
    }

    /// Does `select` read the table elsewhere than in `FROM`?
    fn reads_beside_from(&self, select: &SelectStmt, core: &SelectCore) -> bool {
        let results = core.columns.iter().filter_map(|column| match column {
            ResultColumn::Expr(e) => Some(&e.expr),
            ResultColumn::Star(_) => None,
        });
        let order_by = select.order_by.iter().flatten().map(|term| &term.expr);
        let mut exprs = (results.chain(&core.where_clause))
            .chain(core.group_by.iter().flatten())
            .chain(&core.having)
            .chain(order_by);
        exprs.any(|e| reads_any(e, self.schema, &self.table.name, &TableNames::new()))
    }
}

/// Does `query` group rows, so that it has to be run as a query of its own?
fn is_grouped(query: &SelectStmt) -> bool {
    fn in_body(body: &SelectBody) -> bool {
        let is_window = |part: Part<'_>| matches!(part, Part::Expr(Expr::Function(f)) if f.over.is_some());
        match body {
            SelectBody::Core(core) => {
                core.group_by.is_some()
                    || core.distinct.is_some()
                    || core.columns.iter().any(|column| match column {
                        ResultColumn::Expr(e) => any_in_expr(&e.expr, &is_window),
                        ResultColumn::Star(_) => false,
                    })
            }
            SelectBody::Compound { op, left, right, .. } => {
                *op != CompoundOperator::UnionAll || in_body(left) || in_body(right)
            }
            SelectBody::Values(_) => false,
        }
    }
    query.limit.is_none() && in_body(&query.body)
}

/// Has `condition` a part `column = value`, with a column of the only table, which is called
/// `alias`, and a value from outside?
fn has_key(condition: &Expr, alias: Option<&str>) -> bool {
    let is_own = |c: &ColumnRef| {
        let table = c.table.as_ref().map(|t| t.name.as_str());
        table.is_none_or(|t| alias.is_some_and(|a| a.eq_ignore_ascii_case(t)))
    };
    let is_key = |column: &Expr, value: &Expr| {
        matches!(column, Expr::Column(c) if is_own(c))
            && !any_in_expr(value, &|part| matches!(part, Part::Expr(Expr::Column(c)) if is_own(c)))
    };
    match condition {
        Expr::Binary { op: BinaryOp::And, left, right, .. } => {
            has_key(left, alias) || has_key(right, alias)
        }
        Expr::Binary { op: BinaryOp::Eq, left, right, .. } => {
            is_key(left, right) || is_key(right, left)
        }
        _ => false,
    }
}

/// Is the result of every subquery in `expr` in `kept`?
pub(crate) fn has_only_kept_subqueries(expr: &Expr, kept: &KeptSubqueries) -> bool {
    let is_kept = match expr {
        Expr::Subquery { select, .. }
        | Expr::Exists { select, .. }
        | Expr::InSelect { select, .. } => kept.has(select),
        Expr::InTable { .. } => false,
        _ => true,
    };
    let mut children = xdb_parser::expr_children(expr).into_iter();
    is_kept && children.all(|e| has_only_kept_subqueries(e, kept))
}

/// Excludes subqueries of `expr` that SQLite runs for every row even though they do not depend on
/// it, so that they see what has changed since the last one:
/// - `IN (SELECT column FROM table)` if there is an index to look in
/// - in a `RETURNING` clause, those that read the `returning` table, which is being written to
pub(crate) fn exclude_live_subqueries(
    expr: &Expr,
    schema: &SchemaCatalog,
    returning: Option<&TableInfo>,
    kept: &mut KeptSubqueries,
) {
    let kept = RefCell::new(kept);
    let exclude = |select: &SelectStmt| kept.borrow_mut().exclude(select);
    any_in_expr(expr, &|part| {
        match part {
            Part::Expr(Expr::InSelect { select, .. }) if is_column_of_index(select, schema) => {
                exclude(select);
            }
            Part::Expr(
                Expr::Subquery { select, .. }
                | Expr::Exists { select, .. }
                | Expr::InSelect { select, .. },
            ) if returning.is_some_and(|table| names_table(&select.body, &table.name)) => {
                exclude(select);
            }
            _ => {}
        }
        false
    });
}

fn names_table(body: &SelectBody, name: &str) -> bool {
    fn in_from(from: &FromSource, name: &str) -> bool {
        match from {
            FromSource::Table(t) => t.name.name.eq_ignore_ascii_case(name),
            FromSource::Group(g) => in_from(&g.source, name),
            FromSource::Join { left, right, .. } => in_from(left, name) || in_from(right, name),
            FromSource::Function(_) | FromSource::Subquery(_) => false,
        }
    }
    match body {
        SelectBody::Core(core) => core.from.as_ref().is_some_and(|f| in_from(f, name)),
        SelectBody::Compound { left, right, .. } => {
            names_table(left, name) || names_table(right, name)
        }
        SelectBody::Values(_) => false,
    }
}

/// Is `select` like `SELECT column FROM table`, with an index on the column?
fn is_column_of_index(select: &SelectStmt, schema: &SchemaCatalog) -> bool {
    let SelectBody::Core(core) = &select.body else {
        return false;
    };
    let Some(FromSource::Table(from)) = &core.from else {
        return false;
    };
    let is_plain = select.with.is_none()
        && select.limit.is_none()
        && core.distinct.is_none()
        && core.where_clause.is_none()
        && core.group_by.is_none()
        && core.having.is_none();
    let Some(table) = schema.table(&from.name.name).filter(|_| is_plain) else {
        return false;
    };
    // The rowid is `None`, like a column that is not there.
    let columns = core.columns.iter().map(|column| match column {
        ResultColumn::Expr(e) => match &e.expr {
            Expr::Column(c) => {
                let mut columns = table.columns.iter();
                Some(columns.position(|t| t.name.eq_ignore_ascii_case(&c.column.name)))
            }
            _ => None,
        },
        ResultColumn::Star(_) => None,
    });
    let Some(columns) = columns.collect::<Option<Vec<_>>>() else {
        return false;
    };
    let is_rowid = |c: Option<usize>| c.is_none() || c == table.ipk_column;
    matches!(columns[..], [column] if is_rowid(column))
        || table.indexes.iter().any(|index| {
            let key = index.columns.iter().take(columns.len());
            let key: Vec<_> = key.map(|c| usize::try_from(c.cid).ok()).collect();
            columns.iter().all(|c| c.is_some() && key.contains(c))
        })
}

fn is_changed(table: &TableInfo, cid: usize, changed: &[bool]) -> bool {
    changed.get(cid).copied().unwrap_or(false)
        || table
            .columns
            .get(cid)
            .is_some_and(|c| c.generated.is_some())
}

/// Can changing the columns `changed` of `table` make a difference for its foreign key `fk`? If it
/// refers to the same table, the key it refers to counts, too.
pub(crate) fn touches_child_key(
    table: &TableInfo,
    fk: &xdb_parser::ForeignKeyDefinition,
    changed: &[bool],
) -> bool {
    let any_changed = |cids: &[usize]| cids.iter().any(|&cid| is_changed(table, cid, changed));
    any_changed(&fk.from)
        || (fk.table.eq_ignore_ascii_case(&table.name)
            && resolve_parent_key_cids(&table.name, table, fk).map_or(true, |k| any_changed(&k)))
}

/// Can changing the columns `changed` of `table` change a key that foreign keys refer to?
pub(crate) fn touches_parent_key(
    schema: &SchemaCatalog,
    table: &TableInfo,
    changed: &[bool],
) -> bool {
    incoming_fks_for(schema, &table.name).iter().any(|(_, fk)| {
        named_parent_cids(table, fk)
            .is_none_or(|key| key.iter().any(|&cid| is_changed(table, cid, changed)))
    })
}
