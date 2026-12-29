//! `UPDATE` of many rows of a table, one leaf page after the other.
//!
//! This is for statements that change columns where the rows are: no rowid, no key that has to be
//! unique, and nothing that triggers or foreign keys look at. Only the columns that a statement
//! needs are decoded, and the others are left as they are stored.

use xdb_sql::column_tests::ColumnTest;
use xdb_sql::{columns_named, RowUpdate, SqlCatalog, TableScanHint};

use super::*;
use crate::database::{decode_field, passes};
use crate::ordered_scan::rowid_span;
use crate::schema::ColumnInfo;
use crate::write::btree::{table_descend, BtreePath};
use crate::write::leaf_edits::{last_rowid_for, Fields, LeafEdits, StoredRow, TableLeaf};

/// Goes over rows of a table, one leaf page after the other.
pub(super) struct Walk {
    /// The rowids to look at next, and at most.
    next: i64,
    last: i64,
    /// Only these, in ascending order, from the one with this number on.
    rowids: Option<Vec<i64>>,
    at: usize,
}

impl Walk {
    /// Over all rows with a rowid from the first to the second.
    fn between(next: i64, last: i64) -> Self {
        Self {
            next,
            last,
            rowids: None,
            at: 0,
        }
    }

    fn over(rowids: Vec<i64>) -> Self {
        let ends = rowids.first().zip(rowids.last());
        let (next, last) = ends.map_or((1, 0), |(&first, &last)| (first, last));
        Self {
            next,
            last,
            rowids: Some(rowids),
            at: 0,
        }
    }

    pub fn is_done(&self) -> bool {
        self.next > self.last
    }

    /// The page with the next row, the way to it, and the last rowid to look at there.
    pub fn page(&self, pager: &WritePager, root: u32) -> SqliteResult<(u32, BtreePath, i64)> {
        let (leaf, path) = table_descend(pager, root, self.next)?;
        let last = last_rowid_for(pager, &path)?.unwrap_or(i64::MAX);
        Ok((leaf, path, last.min(self.last)))
    }

    /// Where to start on that page.
    pub fn first_cell(&self, cells: &TableLeaf<'_>) -> SqliteResult<usize> {
        match cells.row(0)? {
            Some(first) if first.rowid < self.next => cells.seek_after(self.next, 0),
            _ => Ok(0),
        }
    }

    /// The next row of a page with a rowid up to `last`. Moves `cell` to the one after it.
    #[inline(always)]
    pub fn row<'p>(
        &mut self,
        cells: &TableLeaf<'p>,
        cell: &mut usize,
        last: i64,
    ) -> SqliteResult<Option<StoredRow<'p>>> {
        while let Some(row) = cells.row(*cell)? {
            if row.rowid > last {
                break;
            }
            if let Some(rowids) = &self.rowids {
                // Go on to the next one of these that is there.
                self.at += count_below(&rowids[self.at..], row.rowid);
                match rowids.get(self.at) {
                    Some(&wanted) if wanted == row.rowid => {}
                    Some(&wanted) if wanted <= last => {
                        *cell = cells.seek_after(wanted, *cell)?;
                        continue;
                    }
                    _ => break,
                }
            }
            *cell += 1;
            return Ok(Some(row));
        }
        Ok(None)
    }

    /// Go on after `rowid`.
    pub fn go_on_after(&mut self, rowid: i64) {
        let Some(mut next) = rowid.checked_add(1) else {
            (self.next, self.last) = (1, 0);
            return;
        };
        if let Some(rowids) = &self.rowids {
            self.at += count_below(&rowids[self.at..], next);
            match rowids.get(self.at) {
                Some(&rowid) => next = rowid,
                None => self.last = i64::MIN,
            }
        }
        self.next = next;
    }
}

/// How many of the ascending `rowids` are less than `rowid`?
#[inline]
fn count_below(rowids: &[i64], rowid: i64) -> usize {
    let first_after = rowids.iter().position(|&r| r >= rowid);
    first_after.unwrap_or(rowids.len())
}

/// A column with its field in the stored rows. The rowid has none.
struct Needed<'t> {
    cid: usize,
    stored: Option<(usize, &'t ColumnInfo)>,
}

/// A condition on a stored field, or on the rowid.
struct StoredTest {
    field: Option<usize>,
    test: ColumnTest,
}

/// What became of a row.
pub(super) enum Outcome {
    Unchanged,
    Changed,
    /// It has to be read and written as a whole.
    Whole,
}

/// The columns that the expressions of an update can use.
pub(super) struct Names {
    /// Those of a row of the table and the names of its rowid, and then others.
    columns: Arc<[ScopeColumn]>,
    /// Which of them need a qualifier.
    hidden: Option<Arc<[bool]>>,
    /// How many belong to the row.
    own: usize,
}

impl Names {
    pub fn of_table(dml: &DmlTableState, alias: &str) -> Self {
        let columns = dml.names(alias);
        Self {
            own: columns.len(),
            columns,
            hidden: None,
        }
    }

    /// With those of `excluded`.
    pub fn of_upsert(dml: &DmlTableState, alias: &str) -> Self {
        let (columns, hidden) = dml.upsert_names(alias);
        Self {
            own: columns.len() / 2,
            columns,
            hidden: Some(hidden),
        }
    }

    fn scope<'s>(&'s self, values: &'s [SqlValue]) -> EvalScope<'s> {
        let mut scope = EvalScope::simple(&self.columns, values);
        scope.hidden_unqualified = self.hidden.as_deref();
        scope
    }
}

/// What a statement sets.
pub(super) struct Assignments<'a> {
    pub exprs: Vec<&'a Expr>,
    /// The columns, in the order of the statement.
    pub columns: Vec<usize>,
    /// The indexes with one of these columns.
    pub indexes: Vec<usize>,
    /// What the statement says to do about conflicts.
    pub conflict: Option<ConflictAction>,
}

pub(super) struct LeafUpdate<'a, 'env> {
    dml: &'a DmlTableState,
    qopts: &'a QueryOptions,
    env: &'a EvalEnv<'env>,
    names: Names,
    compiled: RowUpdate<'a, 'env>,
    tests: Vec<StoredTest>,
    for_condition: Vec<Needed<'a>>,
    for_values: Vec<Needed<'a>>,
    /// Those of `names` that do not belong to the row and are used.
    others: Vec<usize>,
    set: Assignments<'a>,
    /// The fields of the columns that are set, in ascending order, and where they are in `set`.
    changes: Vec<(usize, usize)>,
    /// The values for `names`.
    row: Vec<SqlValue>,
    values: Vec<SqlValue>,
    fields: Fields,
    pub edits: LeafEdits,
    /// Steps to charge.
    pub steps: u64,
}

impl SqliteConnection {
    /// Run `stmt` page by page and return the number of rows it changed. `None`, with nothing
    /// done, if it is not a statement for this.
    #[inline(never)]
    pub(super) fn update_leaves(
        &mut self,
        stmt: &UpdateStmt,
        dml: &DmlTableState,
        alias: &str,
        params: &QueryParams,
        qopts: &QueryOptions,
    ) -> SqliteResult<Option<i64>> {
        let condition = stmt.where_clause.as_ref();
        if stmt.from.is_some() || stmt.with.is_some() || stmt.returning.is_some() {
            return Ok(None);
        }
        let conflict = self.active_conflict_override.or(stmt.or_conflict);
        let Some(set) = self.assignments(&stmt.set, condition, conflict, dml)? else {
            return Ok(None);
        };
        let table = &*dml.table;
        let env = EvalEnv::new(qopts, params, &NoSubqueries);
        if table.without_rowid {
            return self.change_keyed_rows(dml, alias, condition, Some((&stmt.set, set)), &env);
        }
        let names = Names::of_table(dml, alias);
        let mut update = LeafUpdate::new(dml, qopts, &env, names, condition, set)?;
        if update.needs_validation() {
            self.check_names(table, alias, &stmt.set, condition, None, qopts)?;
        }
        let rows = self.rows_to_change(dml, alias, condition, &env)?;
        let changed = update.run(self, rows)?;
        self.clear_append_leaf_for(table.root_page);
        if changed == 0 {
            self.check_names(table, alias, &stmt.set, condition, None, qopts)?;
        }
        Ok(Some(changed))
    }

    /// What an update sets, if that does nothing but change columns where they are.
    pub(super) fn assignments<'a>(
        &self,
        clauses: &'a [SetClause],
        condition: Option<&Expr>,
        conflict: Option<ConflictAction>,
        dml: &DmlTableState,
    ) -> SqliteResult<Option<Assignments<'a>>> {
        let table = &*dml.table;
        if table.system
            || !dml.gen_order.is_empty()
            || !table.definition.checks.is_empty()
            || dml.has_update_triggers
            || self.trigger_ctx.is_some()
            || !self.active_triggers.is_empty()
            || self.pager.encoding() != TextEncoding::Utf8
            || !matches!(conflict, None | Some(ConflictAction::Abort))
            || condition.is_some_and(expr_has_subquery_or_intable)
            || clauses
                .iter()
                .any(|set| expr_has_subquery_or_intable(&set.expr))
        {
            return Ok(None);
        }
        let mut assigned = Vec::new();
        for name in clauses.iter().flat_map(|set| &set.columns) {
            let Some(cid) = table.column_named(&name.name) else {
                return Ok(None);
            };
            let on_null = table.definition.columns[cid].not_null_on_error;
            let aborts = matches!(
                resolve_conflict(conflict, on_null),
                ConflictAction::Abort | ConflictAction::Rollback
            );
            if Some(cid) == table.ipk_column
                || table.columns[cid].storage_index.is_none()
                || (needs_value(table, cid) && !aborts)
                || assigned.contains(&cid)
            {
                return Ok(None);
            }
            assigned.push(cid);
        }
        if self.foreign_keys && (dml.has_outgoing_fks || dml.has_incoming_fks) {
            let mut changed = vec![false; table.columns.len()];
            assigned.iter().for_each(|&cid| changed[cid] = true);
            let schema = self.schema_arc()?;
            let mut keys = table.definition.foreign_keys.iter();
            if keys.any(|fk| effects::touches_child_key(table, fk, &changed))
                || effects::touches_parent_key(&schema, table, &changed)
            {
                return Ok(None);
            }
        }
        let mut indexes = Vec::new();
        for (number, index) in table.indexes.iter().enumerate() {
            if index.partial || index_needs_expr_scope(index) {
                return Ok(None);
            }
            if index.without_rowid_primary_key {
                continue;
            }
            // Without rowids, the entries end with the primary key.
            let mut columns = index.columns.iter();
            if columns.any(|c| assigned.contains(&(c.cid as usize))) {
                if index.unique {
                    return Ok(None);
                }
                indexes.push(number);
            }
        }
        let mut exprs = Vec::with_capacity(assigned.len());
        for set in clauses {
            match &set.expr {
                Expr::Vector { items, .. } if set.columns.len() > 1 => exprs.extend(items),
                expr => exprs.push(expr),
            }
        }
        Ok((exprs.len() == assigned.len()).then_some(Assignments {
            exprs,
            columns: assigned,
            indexes,
            conflict,
        }))
    }

    /// The rows that can satisfy `condition`.
    pub(super) fn rows_to_change(
        &self,
        dml: &DmlTableState,
        alias: &str,
        condition: Option<&Expr>,
        env: &EvalEnv<'_>,
    ) -> SqliteResult<Walk> {
        let Some(condition) = condition else {
            return Ok(Walk::between(i64::MIN, i64::MAX));
        };
        if let Some(rowids) = self.rowids_by_index(dml, alias, condition, env.params)? {
            return Ok(Walk::over(rowids));
        }
        let table = &dml.table.name;
        let view = self.live_view()?;
        let catalog = crate::sql::live_catalog_for(&view, env.options);
        let runner = CatalogSubqueryRunner::with_ctes(&catalog, env.options, env.params, None)?;
        Ok(match runner.scan_hint(table, alias, condition, &[], env)? {
            TableScanHint::FullScan => Walk::between(i64::MIN, i64::MAX),
            TableScanHint::Empty => Walk::over(Vec::new()),
            TableScanHint::RowidRange { low, high } => {
                let (low, high) = rowid_span(&low, &high);
                Walk::between(low, high)
            }
            hint => {
                let mut mem = ConnMemGuard::new(&self.pager);
                let mut rowids = Vec::new();
                let meter = env.options.meter.as_deref();
                catalog.visit_table(None, table, &hint, Some(&[]), meter, &mut |rowid, _| {
                    if rowids.len() % 1024 == 0 {
                        mem.reserve(8 * 1024).map_err(resource_error)?;
                    }
                    rowids.extend(rowid);
                    Ok(true)
                })?;
                Walk::over(rowids)
            }
        })
    }
}

/// Is a column `NOT NULL`, if only because of the primary key?
pub(super) fn needs_value(table: &TableInfo, cid: usize) -> bool {
    let column = &table.columns[cid];
    column.not_null || (table.without_rowid && column.pk > 0)
}

pub(super) fn resource_error(e: SqliteError) -> SqlError {
    match e {
        SqliteError::ResourceLimit(limit) => SqlError::ResourceLimit(limit),
        other => SqlError::runtime(other.to_string()),
    }
}

impl<'a, 'env> LeafUpdate<'a, 'env> {
    pub fn new(
        dml: &'a DmlTableState,
        qopts: &'a QueryOptions,
        env: &'a EvalEnv<'env>,
        names: Names,
        condition: Option<&'a Expr>,
        set: Assignments<'a>,
    ) -> SqliteResult<Self> {
        let compiled = RowUpdate::new(condition, &set.exprs, &names.scope(&[]), env)?;
        let field = |cid: usize| dml.table.columns[cid].storage_index;
        let numbered = set.columns.iter().enumerate();
        let mut changes: Vec<(usize, usize)> = numbered
            .filter_map(|(i, &cid)| Some((field(cid)?, i)))
            .collect();
        changes.sort_unstable();
        let mut update = Self {
            dml,
            qopts,
            env,
            row: vec![SqlValue::Null; names.columns.len()],
            names,
            compiled,
            tests: Vec::new(),
            for_condition: Vec::new(),
            for_values: Vec::new(),
            others: Vec::new(),
            set,
            changes,
            values: Vec::new(),
            fields: Fields::new(0),
            edits: LeafEdits::default(),
            steps: 0,
        };
        update.choose_columns(condition);
        Ok(update)
    }

    /// Find out which columns have to be decoded, and when.
    fn choose_columns(&mut self, condition: Option<&Expr>) {
        let table = &*self.dml.table;
        let width = table.columns.len();
        let names = &self.names.columns;
        let first = condition.map(|e| columns_named(e, names));
        let mut first = first.unwrap_or_else(|| vec![false; names.len()]);
        let mut then = vec![false; names.len()];
        for expr in &self.set.exprs {
            for (needed, named) in then.iter_mut().zip(columns_named(expr, names)) {
                *needed |= named;
            }
        }
        let own = self.names.own;
        let others = own..names.len();
        self.others = others.filter(|&i| first[i] || then[i]).collect();
        first.truncate(own);
        then.truncate(own);
        // The entries of an index are made of the old and the new values of its columns.
        for &index in &self.set.indexes {
            let index = &table.indexes[index];
            for column in &index.columns[..index.key_count] {
                if let Ok(cid) = usize::try_from(column.cid) {
                    then[cid] = true;
                }
            }
        }
        let column = |cid: usize| {
            let column = table
                .columns
                .get(cid)
                .filter(|_| Some(cid) != table.ipk_column);
            Needed {
                cid,
                stored: column.and_then(|c| Some((c.storage_index?, c))),
            }
        };
        self.for_condition = (0..first.len()).filter(|&c| first[c]).map(column).collect();
        self.for_values = (0..then.len())
            .filter(|&c| then[c] && !first[c])
            .map(column)
            .collect();
        for test in self.compiled.column_tests(width) {
            let field = column(test.column).stored.map(|(field, _)| field);
            self.tests.push(StoredTest { field, test });
        }
        let needed = self.for_condition.iter().chain(&self.for_values);
        let fields = needed.filter_map(|n| Some(n.stored?.0));
        let last = fields
            .chain(self.changes.iter().map(|change| change.0))
            .max();
        self.fields = Fields::new(last.map_or(0, |field| field + 1));
    }

    fn run(&mut self, conn: &mut SqliteConnection, mut rows: Walk) -> SqliteResult<i64> {
        let root = self.dml.table.root_page;
        let mut changed = 0;
        while !rows.is_done() {
            let (leaf, path, last_here) = rows.page(&conn.pager, root)?;
            let page = conn.pager.shared_page(leaf)?;
            let cells = TableLeaf::new(&conn.pager, &page, leaf)?;
            let mut cell = rows.first_cell(&cells)?;
            let mut whole = None;
            while let Some(row) = rows.row(&cells, &mut cell, last_here)? {
                match self.change(conn, &row)? {
                    Outcome::Unchanged => {}
                    Outcome::Changed => changed += 1,
                    Outcome::Whole => {
                        whole = Some(row.rowid);
                        break;
                    }
                }
            }
            self.edits.apply(&mut conn.pager, root, leaf, &path)?;
            self.charge(&conn.pager)?;
            // Pages may have been split, so that the next one has to be looked up.
            if let Some(rowid) = whole {
                changed += i64::from(self.change_whole(conn, rowid)?);
            }
            rows.go_on_after(whole.unwrap_or(last_here));
        }
        Ok(changed)
    }

    /// The names in the condition have not all been looked up; the caller has to.
    pub fn needs_validation(&self) -> bool {
        self.compiled.needs_validation()
    }

    /// Charge the steps since the last time.
    pub fn charge(&mut self, pager: &WritePager) -> SqliteResult<()> {
        let steps = std::mem::take(&mut self.steps);
        if !pager.is_noop_meter() {
            pager.meter().charge_steps(steps)?;
        }
        Ok(())
    }

    /// Take the values for the names that do not belong to the row out of those of a new row with
    /// `rowid`.
    #[inline]
    pub fn take_others(&mut self, rowid: i64, new: &mut [SqlValue]) {
        for &i in &self.others {
            self.row[i] = match new.get_mut(i - self.names.own) {
                Some(value) => std::mem::replace(value, SqlValue::Null),
                None => SqlValue::Int(rowid),
            };
        }
    }

    /// Change a row if the condition holds for it.
    #[inline]
    pub fn change(
        &mut self,
        conn: &mut SqliteConnection,
        row: &StoredRow<'_>,
    ) -> SqliteResult<Outcome> {
        match self.accepts(row)? {
            Some(true) => {}
            Some(false) => return Ok(Outcome::Unchanged),
            None => return Ok(Outcome::Whole),
        }
        self.compute(conn)?;
        let (changes, values) = (&self.changes, &self.values);
        if !(self.edits).set(&conn.pager, row, &self.fields, changes, values) {
            return Ok(Outcome::Whole);
        }
        if !self.set.indexes.is_empty() {
            self.change_entries(conn, row.rowid)?;
        }
        Ok(Outcome::Changed)
    }

    /// Does the condition hold for a row? If it does, its values are in `self.row` then. Returns
    /// `None` if it has to be read as a whole.
    #[inline(always)]
    fn accepts(&mut self, row: &StoredRow<'_>) -> SqliteResult<Option<bool>> {
        self.steps += 1;
        if !self.fields.find(row) {
            return Ok(None);
        }
        for StoredTest { field, test } in &self.tests {
            let passes = match *field {
                None => test.check.integer(row.rowid),
                Some(field) => (self.fields.get(field))
                    .and_then(|f| passes(&test.check, row.payload, f.serial, f.start, f.end, true)),
            };
            match passes {
                Some(true) => {}
                Some(false) => return Ok(Some(false)),
                None => break,
            }
        }
        Self::decode(&self.for_condition, &self.fields, row, &mut self.row);
        self.steps += self.for_condition.len() as u64;
        let scope = self.names.scope(&self.row);
        if !self.compiled.accepts(&scope, self.env)? {
            return Ok(Some(false));
        }
        Self::decode(&self.for_values, &self.fields, row, &mut self.row);
        self.steps += self.for_values.len() as u64;
        Ok(Some(true))
    }

    /// The values that the condition and the indexes need if the condition holds for a row.
    #[inline]
    pub fn accepted(
        &mut self,
        conn: &SqliteConnection,
        row: &StoredRow<'_>,
    ) -> SqliteResult<Option<&[SqlValue]>> {
        let accepts = match self.accepts(row)? {
            Some(accepts) => accepts,
            None => {
                self.read_whole(conn, row.rowid)?;
                let scope = self.names.scope(&self.row);
                self.compiled.accepts(&scope, self.env)?
            }
        };
        Ok(accepts.then_some(&self.row))
    }

    #[inline(always)]
    fn decode(needed: &[Needed<'_>], fields: &Fields, row: &StoredRow<'_>, out: &mut [SqlValue]) {
        for Needed { cid, stored } in needed {
            let &Some((field, column)) = stored else {
                out[*cid] = SqlValue::Int(row.rowid);
                continue;
            };
            match fields.get(field) {
                Some(f) => {
                    let is_real = column.affinity == Affinity::Real;
                    let (payload, utf8) = (row.payload, TextEncoding::Utf8);
                    decode_field(
                        &mut out[*cid],
                        payload,
                        f.serial,
                        f.start,
                        f.end,
                        utf8,
                        is_real,
                    );
                }
                None => out[*cid] = column.default_value.clone(),
            }
        }
    }

    /// The new values for `self.row`.
    #[inline]
    fn compute(&mut self, conn: &mut SqliteConnection) -> SqliteResult<()> {
        let table = &*self.dml.table;
        let scope = self.names.scope(&self.row);
        self.compiled.values(&scope, self.env, &mut self.values)?;
        // In the order of the columns, which decides about the error if there are several.
        for &(_, i) in &self.changes {
            let column = &table.columns[self.set.columns[i]];
            if column.not_null && self.values[i].is_null() {
                let on_null = table.definition.columns[column.cid].not_null_on_error;
                let message = format!("NOT NULL constraint failed: {}.{}", table.name, column.name);
                let action = resolve_conflict(self.set.conflict, on_null);
                return Err(conn.constraint_err(action, message));
            }
        }
        for &(_, i) in &self.changes {
            let column = &table.columns[self.set.columns[i]];
            let value = &mut self.values[i];
            if table.strict {
                let given = std::mem::replace(value, SqlValue::Null);
                *value =
                    validate_strict_value(given, &column.decl_type, &table.name, &column.name)?;
            } else {
                let fits = matches!(
                    (&*value, column.affinity),
                    (SqlValue::Null | SqlValue::Blob(_), _)
                        | (_, Affinity::Blob | Affinity::None)
                        | (SqlValue::Int(_), Affinity::Integer | Affinity::Numeric)
                        | (SqlValue::Text(_), Affinity::Text)
                );
                if !fits {
                    let given = std::mem::replace(value, SqlValue::Null);
                    *value = apply_affinity(given, column.affinity);
                }
            }
        }
        Ok(())
    }

    /// Replace the entries of `self.row` in the indexes where it gets others.
    fn change_entries(&mut self, conn: &mut SqliteConnection, rowid: i64) -> SqliteResult<()> {
        let table = &*self.dml.table;
        let assigned = &self.set.columns;
        let is_new = |i: usize| !sql_value_exact_eq(&self.row[assigned[i]], &self.values[i]);
        let is_new: Vec<bool> = (0..assigned.len()).map(is_new).collect();
        let changes = |index: usize| {
            let index = &table.indexes[index];
            let mut assigned = assigned.iter().zip(&is_new);
            assigned.any(|(&cid, &is_new)| {
                is_new
                    && index.columns[..index.key_count]
                        .iter()
                        .any(|c| c.cid == cid as i32)
            })
        };
        let indexes: Vec<usize> = (self.set.indexes)
            .iter()
            .copied()
            .filter(|&i| changes(i))
            .collect();
        for &index in &indexes {
            conn.delete_index_entry(table, self.dml, index, Some(rowid), &self.row, self.qopts)?;
        }
        for (value, &cid) in self.values.iter_mut().zip(assigned) {
            std::mem::swap(&mut self.row[cid], value);
        }
        for &index in &indexes {
            conn.insert_index_entry(table, self.dml, index, Some(rowid), &self.row, self.qopts)?;
        }
        Ok(())
    }

    /// [`Self::change`] for a row that is not all on its page, or no longer fits there.
    #[cold]
    pub fn change_whole(&mut self, conn: &mut SqliteConnection, rowid: i64) -> SqliteResult<bool> {
        let table = &*self.dml.table;
        let old = self.read_whole(conn, rowid)?;
        let scope = self.names.scope(&self.row);
        if !self.compiled.accepts(&scope, self.env)? {
            return Ok(false);
        }
        self.compute(conn)?;
        let mut new = old.clone();
        for (value, &cid) in self.values.iter_mut().zip(&self.set.columns) {
            new[cid] = std::mem::replace(value, SqlValue::Null);
        }
        let mut updated = vec![false; table.columns.len()];
        self.set.columns.iter().for_each(|&cid| updated[cid] = true);
        let (old, new) = ((Some(rowid), &old[..]), (Some(rowid), &new[..]));
        if !conn.update_in_place(table, self.dml, old, new, &updated, self.qopts)? {
            return Err(SqliteError::corrupt(format!("cannot update rowid {rowid}")));
        }
        Ok(true)
    }

    /// Read a row into `self.row`.
    #[cold]
    fn read_whole(&mut self, conn: &SqliteConnection, rowid: i64) -> SqliteResult<Vec<SqlValue>> {
        let row = conn.fetch_rowid_row_direct(&self.dml.table, rowid, self.qopts)?;
        let Some(row) = row else {
            return Err(SqliteError::corrupt(format!("missing rowid {rowid}")));
        };
        self.row[..self.names.own].fill(SqlValue::Int(rowid));
        self.row[..row.len()].clone_from_slice(&row);
        Ok(row)
    }
}
