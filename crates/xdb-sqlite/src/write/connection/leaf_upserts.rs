//! `INSERT … ON CONFLICT` of rows with ascending rowids, one leaf page of the table after the
//! other.
//!
//! The new rows are collected first. If one of them may violate a constraint that the clause is not
//! about, nothing has been changed yet, and the statement runs row by row.

use xdb_sql::{stream_select_rows, Streamed};

use super::batch_inserts::{RowMaker, FEWEST_ROWS, MEMORY_STEP};
use super::leaf_updates::{resource_error, Assignments, LeafUpdate, Names, Outcome};
use super::*;
use crate::write::btree::table_descend;
use crate::write::leaf_edits::{last_rowid_for, TableLeaf};

/// Go on with the next page once the new rows of one take the space of this many.
const PAGES_AT_ONCE: usize = 8;

/// The new rows of a statement, and what to do about those that are there already.
pub(super) struct RowUpserts<'a> {
    maker: RowMaker<'a>,
    rowids: Vec<i64>,
    /// The values for all columns, row after row.
    values: Vec<SqlValue>,
    columns: usize,
    memory: ConnMemGuard,
    /// What is left of the memory that has been reserved.
    reserved: u64,
    /// The rowids do not ascend, or a row may violate a constraint.
    gave_up: bool,
    condition: Option<&'a Expr>,
    /// `None` for `DO NOTHING`.
    set: Option<Assignments<'a>>,
}

impl RowUpserts<'_> {
    /// Add a row. Returns `false` if that is not possible.
    #[inline]
    fn add(&mut self, given: &[SqlValue]) -> SqliteResult<bool> {
        self.gave_up = !self.try_add(given);
        if self.gave_up {
            return Ok(false);
        }
        if self.memory.meter.is_some() {
            let size = estimate_sql_row_bytes(&self.values[self.values.len() - self.columns..]);
            while size > self.reserved {
                self.memory.reserve(MEMORY_STEP)?;
                self.reserved += MEMORY_STEP;
            }
            self.reserved -= size;
        }
        Ok(true)
    }

    #[inline]
    fn try_add(&mut self, given: &[SqlValue]) -> bool {
        let rowid = match self.maker.rowid.map(|i| &given[i]) {
            None | Some(SqlValue::Null) => None,
            Some(SqlValue::Int(rowid)) => Some(*rowid),
            Some(other) => coerce_ipk_value(other).ok(),
        };
        let last = self.rowids.last();
        let Some(rowid) = rowid.filter(|rowid| last.is_none_or(|last| rowid > last)) else {
            return false;
        };
        if !self.maker.prepare(given) {
            return false;
        }
        self.rowids.push(rowid);
        let key = SqlValue::Int(rowid);
        for cid in 0..self.columns {
            self.values.push(self.maker.value(cid, given, &key).clone());
        }
        true
    }
}

impl SqliteConnection {
    /// Get ready to run `stmt` page by page. `targets` are the columns it names, with `None` for
    /// the rowid. Returns `None` if the statement or the table does not allow that.
    #[inline(never)]
    pub(super) fn row_upserts<'a>(
        &self,
        stmt: &'a InsertStmt,
        dml: &'a DmlTableState,
        targets: impl ExactSizeIterator<Item = Option<usize>>,
    ) -> SqliteResult<Option<RowUpserts<'a>>> {
        let table = &*dml.table;
        let [clause] = &stmt.upsert[..] else {
            return Ok(None);
        };
        let is_for_rowid = match &clause.target {
            Some(target) => upsert_target_matches_ipk(table, target),
            None => true,
        };
        let conflict = self.active_conflict_override.or(stmt.or_conflict);
        if !is_for_rowid
            || stmt.select.is_none()
            || stmt.replace_into
            || stmt.returning.is_some()
            || !matches!(conflict, None | Some(ConflictAction::Abort))
            || dml.any_default_expr
            || dml.has_insert_triggers
            || table.definition.autoincrement
            || (self.foreign_keys && (dml.has_outgoing_fks || dml.has_incoming_fks))
            || table.indexes.iter().any(|index| index.unique)
        {
            return Ok(None);
        }
        // Also makes sure that there is nothing else to a row than its columns and entries.
        let conflict = Some(ConflictAction::Abort);
        let condition = clause.where_clause.as_ref();
        let clauses = clause.set.as_deref().unwrap_or_default();
        let Some(set) = self.assignments(clauses, condition, conflict, dml)? else {
            return Ok(None);
        };
        let set = match clause.action {
            UpsertAction::Update => Some(set),
            UpsertAction::Nothing => None,
        };
        let maker = RowMaker::new(table, targets).filter(|maker| maker.rowid.is_some());
        Ok(maker.map(|maker| RowUpserts {
            maker,
            rowids: Vec::new(),
            values: Vec::new(),
            columns: table.columns.len(),
            memory: ConnMemGuard::new(&self.pager),
            reserved: 0,
            gave_up: false,
            condition,
            set,
        }))
    }

    /// Run the statement with the rows of a `SELECT` that can be read one by one. Returns the
    /// number of rows written, or `upserts` if the rows have to be collected first, or `None` if
    /// this is not possible page by page.
    pub(super) fn upsert_selected<'a>(
        &mut self,
        mut upserts: RowUpserts<'a>,
        dml: &DmlTableState,
        alias: &str,
        select: &SelectStmt,
        params: &QueryParams,
        qopts: &QueryOptions,
    ) -> SqliteResult<Result<i64, Option<RowUpserts<'a>>>> {
        let streamed = {
            let view = self.live_view()?;
            let catalog = crate::sql::live_catalog_for(&view, qopts);
            let width = upserts.maker.width;
            stream_select_rows(&catalog, select, params, qopts, width, &mut |row| {
                upserts.add(row).map_err(resource_error)
            })
        };
        if upserts.gave_up {
            return Ok(Err(None));
        }
        match streamed? {
            Streamed::Done => Ok(Ok(self.upsert_leaves(upserts, dml, alias, params, qopts)?)),
            Streamed::No if !upserts.rowids.is_empty() => Ok(Err(None)),
            Streamed::No => Ok(Err(Some(upserts))),
        }
    }

    /// Run the statement with rows that were collected. Returns the number of rows written, or
    /// `None`, with nothing done, if that is not possible page by page.
    pub(super) fn upsert_collected(
        &mut self,
        mut upserts: RowUpserts<'_>,
        dml: &DmlTableState,
        alias: &str,
        rows: &[Vec<SqlValue>],
        params: &QueryParams,
        qopts: &QueryOptions,
    ) -> SqliteResult<Option<i64>> {
        if rows.len() < FEWEST_ROWS {
            return Ok(None);
        }
        for row in rows {
            if row.len() != upserts.maker.width || !upserts.add(row)? {
                return Ok(None);
            }
        }
        self.upsert_leaves(upserts, dml, alias, params, qopts)
            .map(Some)
    }

    fn upsert_leaves(
        &mut self,
        upserts: RowUpserts<'_>,
        dml: &DmlTableState,
        alias: &str,
        params: &QueryParams,
        qopts: &QueryOptions,
    ) -> SqliteResult<i64> {
        let RowUpserts {
            rowids,
            mut values,
            columns,
            condition,
            set,
            ..
        } = upserts;
        let updates = set.is_some();
        let set = set.unwrap_or_else(|| Assignments {
            exprs: Vec::new(),
            columns: Vec::new(),
            indexes: Vec::new(),
            conflict: None,
        });
        let table = &*dml.table;
        let root = table.root_page;
        let env = EvalEnv::new(qopts, params, &NoSubqueries);
        let names = Names::of_upsert(dml, alias);
        let mut update = LeafUpdate::new(dml, qopts, &env, names, condition, set)?;
        let most = PAGES_AT_ONCE * self.pager.usable_size() as usize;

        let mut written = 0;
        let mut rows = rowids.iter().copied().zip(values.chunks_exact_mut(columns));
        let mut next = rows.next();
        while let Some((first, _)) = next {
            let (leaf, path) = table_descend(&self.pager, root, first)?;
            let last_here = last_rowid_for(&self.pager, &path)?.unwrap_or(i64::MAX);
            let page = self.pager.shared_page(leaf)?;
            let cells = TableLeaf::new(&self.pager, &page, leaf)?;
            let mut cell = 0;
            // A row that cannot be written as part of its page, and whether it is there already.
            let mut whole = None;
            while let Some((rowid, new)) = &mut next {
                let rowid = *rowid;
                if rowid > last_here || update.edits.size() > most {
                    break;
                }
                cell = cells.seek_near(rowid, cell)?;
                match cells.row(cell)?.filter(|row| row.rowid == rowid) {
                    None => {
                        update.steps += 1;
                        let stored = new.iter().enumerate().map(|(cid, value)| {
                            match Some(cid) == table.ipk_column {
                                true => &NULL_SQL_VAL,
                                false => value,
                            }
                        });
                        if !update.edits.add(&self.pager, cell, rowid, stored) {
                            whole = Some(false);
                            break;
                        }
                        self.last_insert_rowid = rowid;
                        self.insert_entries(dml, rowid, new, qopts)?;
                        written += 1;
                    }
                    Some(row) if updates => {
                        update.take_others(rowid, new);
                        match update.change(self, &row)? {
                            Outcome::Unchanged => {}
                            Outcome::Changed => written += 1,
                            Outcome::Whole => {
                                whole = Some(true);
                                break;
                            }
                        }
                    }
                    Some(_) => update.steps += 1,
                }
                next = rows.next();
            }
            update.edits.apply(&mut self.pager, root, leaf, &path)?;
            if !self.pager.is_noop_meter() {
                let steps = std::mem::take(&mut update.steps);
                self.pager.meter().charge_steps(steps)?;
            }
            // Pages may have been split, so that the one for the next row has to be looked up.
            let Some((exists, (rowid, new))) = whole.zip(next.as_mut()) else {
                continue;
            };
            if exists {
                written += i64::from(update.change_whole(self, *rowid)?);
            } else {
                self.write_row_and_indexes(table, dml, Some(*rowid), new, qopts)?;
                self.last_insert_rowid = *rowid;
                written += 1;
            }
            next = rows.next();
        }
        self.clear_append_leaf_for(root);
        self.invalidate_max_rowid_for(root);
        Ok(written)
    }

    fn insert_entries(
        &mut self,
        dml: &DmlTableState,
        rowid: i64,
        row: &[SqlValue],
        qopts: &QueryOptions,
    ) -> SqliteResult<()> {
        for index in 0..dml.table.indexes.len() {
            self.insert_index_entry(&dml.table, dml, index, Some(rowid), row, qopts)?;
        }
        Ok(())
    }
}
