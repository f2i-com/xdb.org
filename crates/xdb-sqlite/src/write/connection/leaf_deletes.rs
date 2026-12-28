//! `DELETE` of many rows, one leaf page of the table after the other. The entries in the indexes are
//! deleted at the end, in their order.

use super::leaf_updates::{Assignments, LeafUpdate, Names};
use super::*;
use crate::write::btree::{clear_btree, delete_leaf_cells};
use crate::write::index_batch::IndexBatch;
use crate::write::leaf_edits::TableLeaf;

/// Delete the entries once they take this many bytes.
const MOST_ENTRIES: usize = 16 << 20;

impl SqliteConnection {
    /// Run `stmt` page by page and return the number of rows it deleted. `None`, with nothing
    /// done, if it is not a statement for this.
    #[inline(never)]
    pub(super) fn delete_leaves(
        &mut self,
        stmt: &DeleteStmt,
        dml: &DmlTableState,
        alias: &str,
        params: &QueryParams,
        qopts: &QueryOptions,
    ) -> SqliteResult<Option<i64>> {
        let table = &*dml.table;
        if table.system
            || stmt.with.is_some()
            || stmt.returning.is_some()
            || dml.has_delete_triggers
            || self.trigger_ctx.is_some()
            || !self.active_triggers.is_empty()
            || (self.foreign_keys && (dml.has_outgoing_fks || dml.has_incoming_fks))
        {
            return Ok(None);
        }
        let Some(condition) = &stmt.where_clause else {
            return self.delete_everything(table).map(Some);
        };
        if !dml.gen_order.is_empty()
            || self.pager.encoding() != TextEncoding::Utf8
            || expr_has_subquery_or_intable(condition)
            || (table.indexes.iter()).any(|i| i.partial || index_needs_expr_scope(i))
        {
            return Ok(None);
        }
        let env = EvalEnv::new(qopts, params, &NoSubqueries);
        if table.without_rowid {
            return self.change_keyed_rows(dml, alias, Some(condition), None, &env);
        }
        if dml.index_key_infos.iter().any(Option::is_none) {
            return Ok(None);
        }
        // Needs the values of the indexes, and changes nothing.
        let nothing = Assignments {
            exprs: Vec::new(),
            columns: Vec::new(),
            indexes: (0..table.indexes.len()).collect(),
            conflict: None,
        };
        let names = Names::of_table(dml, alias);
        let mut test = LeafUpdate::new(dml, qopts, &env, names, Some(condition), nothing)?;
        if test.needs_validation() {
            self.check_names(table, alias, &[], Some(condition), None, qopts)?;
        }
        let mut rows = self.rows_to_change(dml, alias, Some(condition), &env)?;

        let root = table.root_page;
        let mut entries = self.no_entries(dml);
        let mut memory = ConnMemGuard::new(&self.pager);
        let mut reserved = 0;
        let mut found = Vec::new();
        let mut deleted = 0;
        while !rows.is_done() {
            let (leaf, path, last_here) = rows.page(&self.pager, root)?;
            let page = self.pager.shared_page(leaf)?;
            let cells = TableLeaf::new(&self.pager, &page, leaf)?;
            let mut cell = rows.first_cell(&cells)?;
            while let Some(row) = rows.row(&cells, &mut cell, last_here)? {
                let Some(values) = test.accepted(self, &row)? else {
                    continue;
                };
                found.push((cell - 1) as u16);
                let rowid = SqlValue::Int(row.rowid);
                for (index, entries) in table.indexes.iter().zip(&mut entries) {
                    let values = index.columns.iter().map(|column| match column.cid {
                        -1 => &rowid,
                        cid => &values[cid as usize],
                    });
                    entries.push(values, row.rowid, usize::MAX);
                }
            }
            drop(page);
            test.charge(&self.pager)?;
            if !found.is_empty() {
                deleted += found.len() as i64;
                delete_leaf_cells(&mut self.pager, root, leaf, &path, &found)?;
                found.clear();
            }
            let size: usize = entries.iter().map(IndexBatch::size).sum();
            if memory.meter.is_some() && size > reserved {
                memory.reserve((size - reserved) as u64)?;
                reserved = size;
            }
            if size > MOST_ENTRIES {
                self.delete_entries(dml, std::mem::take(&mut entries))?;
                entries = self.no_entries(dml);
            }
            rows.go_on_after(last_here);
        }
        self.delete_entries(dml, entries)?;
        if deleted > 0 {
            self.invalidate_max_rowid_for(root);
        } else {
            self.check_names(table, alias, &[], Some(condition), None, qopts)?;
        }
        Ok(Some(deleted))
    }

    fn no_entries(&self, dml: &DmlTableState) -> Vec<IndexBatch> {
        let schema_format = self.pager.schema_format();
        let key_infos = dml.index_key_infos.iter().flatten();
        key_infos
            .map(|key_info| IndexBatch::new(key_info, None, schema_format))
            .collect()
    }

    fn delete_entries(
        &mut self,
        dml: &DmlTableState,
        entries: Vec<IndexBatch>,
    ) -> SqliteResult<()> {
        let key_infos = dml.index_key_infos.iter().flatten();
        for ((index, key_info), mut entries) in dml.table.indexes.iter().zip(key_infos).zip(entries)
        {
            entries.sort(&self.pager, index.root_page, key_info)?;
            entries.delete(&mut self.pager, index.root_page, key_info)?;
        }
        Ok(())
    }

    /// Delete all rows and return their number.
    fn delete_everything(&mut self, table: &TableInfo) -> SqliteResult<i64> {
        let deleted = clear_btree(&mut self.pager, table.root_page)?;
        for index in &table.indexes {
            if !index.without_rowid_primary_key {
                clear_btree(&mut self.pager, index.root_page)?;
            }
        }
        self.invalidate_max_rowid_for(table.root_page);
        Ok(deleted as i64)
    }
}
