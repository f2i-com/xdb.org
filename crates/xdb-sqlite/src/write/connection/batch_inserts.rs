//! `INSERT` of many rows at the end of a table.
//!
//! The rows are packed as they will be stored while a `SELECT` finds them. If all of them can be
//! added, which is known before anything changes, whole pages of the table and of its indexes are
//! filled at once. If not, the statement runs row by row, which also finds the right error.

use xdb_sql::{stream_select_rows, Streamed};

use super::leaf_updates::{needs_value, resource_error};
use super::*;
use crate::write::index_batch::IndexBatch;
use crate::write::table_batch::TableBatch;

/// With fewer rows than this, there is nothing to gain.
pub(super) const FEWEST_ROWS: usize = 4;
/// Memory is reserved in steps of this many bytes.
pub(super) const MEMORY_STEP: u64 = 16 * 1024;

/// Where the values of a column come from.
#[derive(Clone, Copy)]
enum Source {
    Given(usize),
    Default,
    Rowid,
}

struct RowColumn {
    source: Source,
    affinity: Affinity,
    not_null: bool,
    /// What a `STRICT` table takes.
    class: Option<StorageClass>,
}

/// Makes rows of a table out of the values that a statement has for some of the columns.
pub(super) struct RowMaker<'a> {
    table: &'a TableInfo,
    columns: Vec<RowColumn>,
    /// How many values a row gets.
    pub width: usize,
    /// Which of them is the rowid.
    pub rowid: Option<usize>,
    /// The values that had to be converted for the row, by column.
    converted: Vec<Option<SqlValue>>,
    has_converted: bool,
}

impl<'a> RowMaker<'a> {
    /// `targets` are the columns that get values, with `None` for the rowid. Returns `None` if
    /// there is one more than once.
    pub fn new(
        table: &'a TableInfo,
        targets: impl ExactSizeIterator<Item = Option<usize>>,
    ) -> Option<Self> {
        let mut columns: Vec<RowColumn> = Vec::with_capacity(table.columns.len());
        for (cid, column) in table.columns.iter().enumerate() {
            let is_rowid = Some(cid) == table.ipk_column;
            let class = || {
                Some(
                    match column.decl_type.trim().to_ascii_uppercase().as_str() {
                        "INT" | "INTEGER" => StorageClass::Integer,
                        "REAL" => StorageClass::Real,
                        "TEXT" => StorageClass::Text,
                        "BLOB" => StorageClass::Blob,
                        _ => return None,
                    },
                )
            };
            let class = table.strict.then(class).flatten();
            let takes_any = table.strict && class.is_none();
            columns.push(RowColumn {
                source: if is_rowid {
                    Source::Rowid
                } else {
                    Source::Default
                },
                affinity: if takes_any {
                    Affinity::None
                } else {
                    column.affinity
                },
                not_null: needs_value(table, cid) && !is_rowid,
                class,
            });
        }
        let width = targets.len();
        let mut rowid = None;
        for (i, target) in targets.enumerate() {
            let source = match target.filter(|cid| Some(*cid) != table.ipk_column) {
                None if rowid.replace(i).is_some() => return None,
                None => continue,
                Some(cid) => &mut columns[cid].source,
            };
            if !matches!(source, Source::Default) {
                return None;
            }
            *source = Source::Given(i);
        }
        Some(Self {
            table,
            converted: vec![None; columns.len()],
            has_converted: false,
            columns,
            width,
            rowid,
        })
    }

    /// Get the row for `given` ready. Returns `false` if it may violate a constraint.
    #[inline(always)]
    pub fn prepare(&mut self, given: &[SqlValue]) -> bool {
        if std::mem::take(&mut self.has_converted) {
            self.converted.fill(None);
        }
        for (cid, column) in self.columns.iter().enumerate() {
            let value = match column.source {
                Source::Given(i) => &given[i],
                Source::Default => &self.table.columns[cid].default_value,
                Source::Rowid => continue,
            };
            let mut class = value.storage_class();
            if class == StorageClass::Null {
                if column.not_null {
                    return false;
                }
                continue;
            }
            if let Some(converted) = apply_affinity_if_changed(value, column.affinity) {
                class = converted.storage_class();
                self.converted[cid] = Some(converted);
                self.has_converted = true;
            }
            if column.class.is_some_and(|wanted| wanted != class) {
                return false;
            }
        }
        true
    }

    /// The value of a column in the row for `given`, or `rowid` for the name of the rowid.
    #[inline(always)]
    pub fn value<'v>(
        &'v self,
        cid: usize,
        given: &'v [SqlValue],
        rowid: &'v SqlValue,
    ) -> &'v SqlValue {
        if let Some(converted) = &self.converted[cid] {
            return converted;
        }
        match self.columns[cid].source {
            Source::Given(i) => &given[i],
            Source::Default => &self.table.columns[cid].default_value,
            Source::Rowid => rowid,
        }
    }
}

/// Rows for a table and its indexes.
pub(super) struct RowBatch<'a> {
    maker: RowMaker<'a>,
    schema_format: u32,
    /// The largest record of an index that needs no overflow page.
    largest_entry: usize,
    /// The largest rowid so far.
    last_rowid: Option<i64>,
    /// What `AUTOINCREMENT` starts after.
    sequence: Option<i64>,
    rows: TableBatch,
    /// The entries for each index.
    entries: Vec<IndexBatch>,
    memory: ConnMemGuard,
    reserved: u64,
    /// A row does not belong at the end, or may violate a constraint.
    gave_up: bool,
}

impl RowBatch<'_> {
    /// Add a row. Returns `false` if that is not possible.
    #[inline]
    fn add(&mut self, given: &[SqlValue]) -> SqliteResult<bool> {
        self.gave_up = !self.try_add(given);
        if self.gave_up {
            return Ok(false);
        }
        if self.memory.meter.is_some() {
            let entries: usize = self.entries.iter().map(IndexBatch::size).sum();
            let size = (self.rows.size() + entries) as u64;
            while size > self.reserved {
                self.memory.reserve(MEMORY_STEP)?;
                self.reserved += MEMORY_STEP;
            }
        }
        Ok(true)
    }

    #[inline]
    fn try_add(&mut self, given: &[SqlValue]) -> bool {
        let after = self
            .last_rowid
            .unwrap_or(0)
            .max(self.sequence.unwrap_or(i64::MIN));
        let rowid = match self.maker.rowid.map(|i| &given[i]) {
            None | Some(SqlValue::Null) => after.checked_add(1),
            Some(SqlValue::Int(rowid)) => Some(*rowid),
            Some(other) => coerce_ipk_value(other).ok(),
        };
        let Some(rowid) = rowid.filter(|&rowid| self.last_rowid.is_none_or(|last| rowid > last))
        else {
            return false;
        };

        if !self.maker.prepare(given) {
            return false;
        }

        let maker = &self.maker;
        let value = |cid, rowid| maker.value(cid, given, rowid);
        let stored = (0..maker.columns.len()).map(|cid| value(cid, &NULL_SQL_VAL));
        self.rows.push(rowid, stored, self.schema_format);
        let key = SqlValue::Int(rowid);
        for (index, entries) in maker.table.indexes.iter().zip(&mut self.entries) {
            let values = index.columns.iter().map(|column| match column.cid {
                -1 => &key,
                cid => value(cid as usize, &key),
            });
            if !entries.push(values, rowid, self.largest_entry) {
                return false;
            }
        }
        self.last_rowid = Some(rowid);
        if let Some(sequence) = &mut self.sequence {
            *sequence = rowid.max(*sequence);
        }
        true
    }
}

impl SqliteConnection {
    /// Get ready to add the rows of `stmt` all at once. `targets` are the columns it names, with
    /// `None` for the rowid. Returns `None` if the statement or the table does not allow that.
    #[inline(never)]
    pub(super) fn row_batch<'a>(
        &mut self,
        stmt: &InsertStmt,
        dml: &'a DmlTableState,
        targets: impl ExactSizeIterator<Item = Option<usize>>,
    ) -> SqliteResult<Option<RowBatch<'a>>> {
        let table = &*dml.table;
        if table.without_rowid
            || table.system
            || stmt.select.is_none()
            || !stmt.upsert.is_empty()
            || stmt.returning.is_some()
            || !dml.gen_order.is_empty()
            || !table.definition.checks.is_empty()
            || dml.any_default_expr
            || dml.has_insert_triggers
            || self.trigger_ctx.is_some()
            || !self.active_triggers.is_empty()
            || (self.foreign_keys && (dml.has_outgoing_fks || dml.has_incoming_fks))
            || self.pager.encoding() != TextEncoding::Utf8
            || (table.indexes.iter()).any(|i| i.partial || index_needs_expr_scope(i))
        {
            return Ok(None);
        }
        let Some(maker) = RowMaker::new(table, targets) else {
            return Ok(None);
        };

        let schema_format = self.pager.schema_format();
        let mut entries = Vec::with_capacity(table.indexes.len());
        for (index, key_info) in table.indexes.iter().zip(&dml.index_key_infos) {
            let Some(key_info) = key_info else {
                return Ok(None);
            };
            let key = index.unique.then_some(index.key_count);
            entries.push(IndexBatch::new(key_info, key, schema_format));
        }
        let last_rowid = match self.get_known_max_rowid(table.root_page) {
            Some(last) => last,
            None => table_max_rowid(&self.pager, table.root_page)?,
        };
        let sequence = match table.definition.autoincrement {
            true => Some(self.get_sqlite_sequence(&table.name)?.map_or(0, |(_, s)| s)),
            false => None,
        };
        Ok(Some(RowBatch {
            maker,
            schema_format,
            largest_entry: self.pager.payload_limits().max_local as usize,
            last_rowid,
            sequence,
            rows: TableBatch::default(),
            entries,
            memory: ConnMemGuard::new(&self.pager),
            reserved: 0,
            gave_up: false,
        }))
    }

    /// Add the rows of a `SELECT` that can be read one by one. Returns their number, or the batch
    /// if they have to be collected first, or `None` if they cannot be added this way.
    pub(super) fn insert_selected<'a>(
        &mut self,
        mut batch: RowBatch<'a>,
        dml: &DmlTableState,
        select: &SelectStmt,
        params: &QueryParams,
        qopts: &QueryOptions,
    ) -> SqliteResult<Result<i64, Option<RowBatch<'a>>>> {
        let streamed = {
            let view = self.live_view()?;
            let catalog = crate::sql::live_catalog_for(&view, qopts);
            let width = batch.maker.width;
            stream_select_rows(&catalog, select, params, qopts, width, &mut |row| {
                batch.add(row).map_err(resource_error)
            })
        };
        if batch.gave_up {
            return Ok(Err(None));
        }
        match streamed? {
            Streamed::Done => Ok(self.write_batch(batch, dml)?.ok_or(None)),
            Streamed::No if batch.rows.len() > 0 => Ok(Err(None)),
            Streamed::No => Ok(Err(Some(batch))),
        }
    }

    /// Add rows that were collected. Returns their number, or `None`, with nothing done, if that
    /// is not possible this way.
    pub(super) fn insert_collected(
        &mut self,
        mut batch: RowBatch<'_>,
        dml: &DmlTableState,
        rows: &[Vec<SqlValue>],
    ) -> SqliteResult<Option<i64>> {
        if rows.len() < FEWEST_ROWS {
            return Ok(None);
        }
        for row in rows {
            if row.len() != batch.maker.width || !batch.add(row)? {
                return Ok(None);
            }
        }
        self.write_batch(batch, dml)
    }

    /// The result of an `INSERT` of `count` rows.
    pub(super) fn inserted(&mut self, count: i64) -> ExecResult {
        self.changes = count;
        self.total_changes += count;
        ExecResult {
            columns: Vec::new(),
            rows: Vec::new(),
            changes: count,
            last_insert_rowid: self.last_insert_rowid,
        }
    }

    fn write_batch(
        &mut self,
        mut batch: RowBatch<'_>,
        dml: &DmlTableState,
    ) -> SqliteResult<Option<i64>> {
        let table = batch.maker.table;
        let Some(last_rowid) = batch.rows.last_rowid() else {
            if table.definition.autoincrement && self.get_sqlite_sequence(&table.name)?.is_none() {
                // As in SQLite, which registers the table even without rows.
                self.update_sqlite_sequence(&table.name, 0)?;
            }
            return Ok(Some(0));
        };
        let count = batch.rows.len();
        let indexes = || {
            table
                .indexes
                .iter()
                .zip(dml.index_key_infos.iter().flatten())
        };
        for ((index, key_info), entries) in indexes().zip(&mut batch.entries) {
            let root = index.root_page;
            entries.sort(&self.pager, root, key_info)?;
            if index.unique
                && entries.has_duplicates(&self.pager, root, index.key_count, key_info)?
            {
                return Ok(None);
            }
        }

        if !self.pager.is_noop_meter() {
            let steps = count * (1 + batch.entries.len());
            self.pager.meter().charge_steps(steps as u64)?;
        }
        let root = table.root_page;
        let (_, mut last_leaf) = self.get_known_max_and_leaf(root);
        batch.rows.append(&mut self.pager, root, &mut last_leaf)?;
        for ((index, key_info), entries) in indexes().zip(&batch.entries) {
            entries.insert(&mut self.pager, index.root_page, key_info)?;
        }
        self.set_append_tail(root, last_rowid, last_leaf);
        self.last_insert_rowid = last_rowid;
        if table.definition.autoincrement {
            self.update_sqlite_sequence(&table.name, last_rowid)?;
        }
        Ok(Some(count as i64))
    }
}
