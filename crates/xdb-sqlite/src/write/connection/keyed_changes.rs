//! `UPDATE` and `DELETE` of many rows of a table `WITHOUT ROWID`.
//!
//! Such a table is an index with all columns. The old and the new rows are collected first, and
//! then written in the order of the key, those of a page together. If a new row may violate a
//! constraint, nothing has been changed yet, and the statement runs row by row.

use xdb_sql::{columns_named, RowUpdate, SqlCatalog, TableScanHint};

use super::batch_inserts::{RowMaker, MEMORY_STEP};
use super::leaf_updates::{resource_error, Assignments};
use super::*;
use crate::write::index_batch::IndexBatch;

/// The changes to the table itself or to an index.
struct Changes<'a> {
    root: u32,
    key_info: &'a KeyInfo,
    /// The columns of an entry, and how many of them tell it from the others.
    columns: Vec<usize>,
    key: usize,
    old: IndexBatch,
    new: IndexBatch,
}

impl Changes<'_> {
    fn size(&self) -> usize {
        self.old.size() + self.new.size()
    }
}

impl SqliteConnection {
    /// Change the rows for which `condition` holds as `set` says, or delete them if that is
    /// `None`. Returns their number, or `None`, with nothing done, if this is not the way to do it.
    pub(super) fn change_keyed_rows(
        &mut self,
        dml: &DmlTableState,
        alias: &str,
        condition: Option<&Expr>,
        set: Option<(&[SetClause], Assignments<'_>)>,
        env: &EvalEnv<'_>,
    ) -> SqliteResult<Option<i64>> {
        let table = &*dml.table;
        let known = |e: &Expr| self.known_value(e, alias, env.params);
        if condition.is_some_and(|e| keyed_rows::key_values(table, alias, e, &known).is_some()) {
            // That is one row at most.
            return Ok(None);
        }
        let is_delete = set.is_none();
        let (clauses, set) = match set {
            Some((clauses, set)) => (clauses, Some(set)),
            None => (&[][..], None),
        };
        let assigned = set.as_ref().map_or(&[][..], |set| &set.columns);
        let changed_indexes = set.as_ref().map(|set| &set.indexes[..]);
        let Some(mut changes) = self.changes_of_key(dml, changed_indexes) else {
            return Ok(None);
        };
        let names = dml.names(alias);
        let exprs = set.as_ref().map_or(&[][..], |set| &set.exprs);
        let mut update = RowUpdate::new(condition, exprs, &EvalScope::simple(&names, &[]), env)?;
        if update.needs_validation() {
            self.check_names(table, alias, clauses, condition, None, env.options)?;
        }
        let Some(mut maker) = RowMaker::new(table, (0..table.columns.len()).map(Some)) else {
            return Ok(None);
        };

        // A `DELETE` needs only the columns of the condition and of the keys.
        let needed: Option<Vec<usize>> = is_delete.then(|| {
            let mut needed = vec![false; names.len()];
            if let Some(condition) = condition {
                needed = columns_named(condition, &names);
            }
            let of_entries = changes.iter().flat_map(|c| &c.columns[..c.key]);
            of_entries.for_each(|&cid| needed[cid] = true);
            (0..table.columns.len())
                .filter(|&cid| needed[cid])
                .collect()
        });
        let largest = self.pager.payload_limits().max_local as usize;
        let mut memory = ConnMemGuard::new(&self.pager);
        let mut reserved = 0;
        let mut gave_up = false;
        let mut count = 0;
        let mut values = Vec::new();
        let mut row: Vec<SqlValue> = Vec::new();
        let mut visit = |_: Option<i64>, old: &[SqlValue]| -> Result<bool, SqlError> {
            let scope = EvalScope::simple(&names, old);
            if !update.accepts(&scope, env)? {
                return Ok(true);
            }
            count += 1;
            for change in &mut changes {
                let key = change.columns[..change.key].iter().map(|&cid| &old[cid]);
                change.old.push_values(key, usize::MAX);
            }
            if !is_delete {
                update.values(&scope, env, &mut values)?;
                row.clear();
                row.extend_from_slice(old);
                for (value, &cid) in values.drain(..).zip(assigned) {
                    row[cid] = value;
                }
                gave_up = !maker.prepare(&row);
                for change in &mut changes {
                    let columns = change.columns.iter();
                    let new = columns.map(|&cid| maker.value(cid, &row, &NULL_SQL_VAL));
                    gave_up |= !change.new.push_values(new, largest);
                }
            }
            if memory.meter.is_some() {
                let size = changes.iter().map(Changes::size).sum::<usize>() as u64;
                while size > reserved {
                    memory.reserve(MEMORY_STEP).map_err(resource_error)?;
                    reserved += MEMORY_STEP;
                }
            }
            Ok(!gave_up)
        };
        {
            let view = self.live_view()?;
            let catalog = crate::sql::live_catalog_for(&view, env.options);
            let runner = CatalogSubqueryRunner::with_ctes(&catalog, env.options, env.params, None)?;
            let hint = match condition {
                Some(e) => runner.scan_hint(&table.name, alias, e, &[], env)?,
                None => TableScanHint::FullScan,
            };
            let meter = env.options.meter.as_deref();
            catalog.visit_table(
                None,
                &table.name,
                &hint,
                needed.as_deref(),
                meter,
                &mut visit,
            )?;
        }
        if gave_up {
            return Ok(None);
        }
        if count == 0 {
            self.check_names(table, alias, clauses, condition, None, env.options)?;
            return Ok(Some(0));
        }

        for change in &mut changes {
            let (root, key_info) = (change.root, change.key_info);
            change.old.sort(&self.pager, root, key_info)?;
            change.new.sort(&self.pager, root, key_info)?;
        }
        let rows = &changes[0];
        let moves = rows.columns[..rows.key]
            .iter()
            .any(|cid| assigned.contains(cid));
        // A new key may be that of a row that has not been moved yet, which is a conflict, too.
        if moves && (rows.new).has_duplicates(&self.pager, rows.root, rows.key, rows.key_info)? {
            return Ok(None);
        }
        if !self.pager.is_noop_meter() {
            let steps = count * changes.len();
            self.pager.meter().charge_steps(steps as u64)?;
        }
        for change in &changes {
            let (root, key_info) = (change.root, change.key_info);
            change.old.delete(&mut self.pager, root, key_info)?;
            if !is_delete {
                change.new.insert(&mut self.pager, root, key_info)?;
            }
        }
        Ok(Some(count as i64))
    }

    /// The changes to the table, which are the first ones, and to the indexes with the numbers
    /// `indexes`, or to all of them.
    fn changes_of_key<'a>(
        &self,
        dml: &'a DmlTableState,
        indexes: Option<&[usize]>,
    ) -> Option<Vec<Changes<'a>>> {
        let table = &*dml.table;
        let schema_format = self.pager.schema_format();
        let batch = |key_info| IndexBatch::without_rowids(key_info, None, schema_format);
        let key_info = dml.wr_pk_ki.as_ref()?;
        let mut changes = vec![Changes {
            root: table.root_page,
            key_info,
            columns: table.definition.record_columns.clone(),
            key: key_info.n_all_field,
            old: batch(key_info),
            new: batch(key_info),
        }];
        for (number, index) in table.indexes.iter().enumerate() {
            let is_changed = indexes.is_none_or(|indexes| indexes.contains(&number));
            if index.without_rowid_primary_key || !is_changed {
                continue;
            }
            let key_info = dml.index_key_infos[number].as_ref()?;
            let columns = index.columns.iter().map(|c| usize::try_from(c.cid).ok());
            changes.push(Changes {
                root: index.root_page,
                key_info,
                columns: columns.collect::<Option<_>>()?,
                key: index.columns.len(),
                old: batch(key_info),
                new: batch(key_info),
            });
        }
        Some(changes)
    }
}
