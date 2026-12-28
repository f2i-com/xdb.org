//! Scans that deliver rows already sorted, so `WHERE ... ORDER BY ... LIMIT n` can stop early.
//!
//! The table is walked by rowid, or an index by the column after its fixed leading ones:
//! `(user_id, created)` yields one user's rows by `created`, and `(user_id)` by rowid.

use xdb_core::{Meter, SqlValue};
use xdb_sql::column_tests::ColumnTest;
use xdb_sql::{Bound, RowOrder, SqlResult, TableScanHint, Tails};

use crate::access::SearchKey;
use crate::btree::{SeekOp, SeekResult};
use crate::database::{IndexEntryCursor, TableReader};
use crate::errors::SqliteError;
use crate::index_rows::{EntryTests, IndexedRows, StoredRow};
use crate::schema::{IndexInfo, TableInfo};
use crate::sql::{map_sqlite_err, SqliteSqlCatalog};

/// Called with each row and its rowid; `false` ends the scan.
type OnRow<'a> = dyn FnMut(i64, &mut dyn StoredRow) -> SqlResult<bool> + 'a;

const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;

/// The smallest rowid that is greater than `v`, or equal to it if `or_equal`.
fn first_rowid(v: &SqlValue, or_equal: bool) -> Option<i64> {
    match v {
        SqlValue::Null => Some(i64::MIN),
        SqlValue::Int(i) if or_equal => Some(*i),
        SqlValue::Int(i) => i.checked_add(1),
        SqlValue::Real(r) if *r >= TWO_POW_63 => None,
        SqlValue::Real(r) if *r < -TWO_POW_63 => Some(i64::MIN),
        SqlValue::Real(r) => {
            let above = r.ceil();
            let past = i64::from(above == *r && !or_equal);
            (above as i64).checked_add(past)
        }
        // Numbers sort below these.
        SqlValue::Text(_) | SqlValue::Blob(_) => None,
    }
}

/// The largest rowid that is less than `v`, or equal to it if `or_equal`.
fn last_rowid(v: &SqlValue, or_equal: bool) -> Option<i64> {
    match v {
        SqlValue::Null => None,
        SqlValue::Int(i) if or_equal => Some(*i),
        SqlValue::Int(i) => i.checked_sub(1),
        SqlValue::Real(r) if *r >= TWO_POW_63 => Some(i64::MAX),
        SqlValue::Real(r) if *r < -TWO_POW_63 => None,
        SqlValue::Real(r) => {
            let below = r.floor();
            let past = i64::from(below == *r && !or_equal);
            (below as i64).checked_sub(past)
        }
        SqlValue::Text(_) | SqlValue::Blob(_) => Some(i64::MAX),
    }
}

/// The first and the last rowid within the bounds. The first is greater if there is none.
pub(crate) fn rowid_span(low: &Bound, high: &Bound) -> (i64, i64) {
    let first = match low {
        Bound::Unbounded => Some(i64::MIN),
        Bound::Included(v) => first_rowid(v, true),
        Bound::Excluded(v) => first_rowid(v, false),
    };
    let last = match high {
        Bound::Unbounded => Some(i64::MAX),
        Bound::Included(v) => last_rowid(v, true),
        Bound::Excluded(v) => last_rowid(v, false),
    };
    first.zip(last).unwrap_or((1, 0))
}

/// Whether the entries of `index` that agree on its first `n` columns are in descending order, if
/// they are sorted by the column of `order`.
pub(crate) fn sorted_descending(
    table: &TableInfo,
    index: &IndexInfo,
    n: usize,
    order: &RowOrder<'_>,
) -> Option<bool> {
    // After the last key column comes the rowid, always ascending.
    let Some(col) = index.columns[..index.key_count].get(n) else {
        let by_rowid = !table.without_rowid
            && (order.column.is_none() || order.column == table.ipk_column);
        return (by_rowid && n > 0).then_some(false);
    };
    let sorted_by = usize::try_from(col.cid).ok();
    (sorted_by.is_some()
        && sorted_by == order.column
        && col.collation.eq_ignore_ascii_case(order.collation))
    .then_some(col.desc)
}

impl SqliteSqlCatalog<'_> {
    /// Visit the rows selected by `hint` in the given order, but not the first `skip` of them.
    /// Returns `false`, having visited nothing, if no single walk of the table or of the hint's
    /// index produces that order.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn walk_in_order(
        &self,
        reader: &TableReader,
        hint: &TableScanHint,
        order: &RowOrder<'_>,
        mut skip: usize,
        tests: &[ColumnTest],
        stored_cids: &[usize],
        meter: Option<&dyn Meter>,
        on_row: &mut OnRow<'_>,
    ) -> SqlResult<bool> {
        let info = reader.info();
        if info.without_rowid {
            return Ok(false);
        }
        let by_rowid = order.column.is_none() || order.column == info.ipk_column;
        // An indexed range never includes NULL, which sorts below every other value.
        let above_null = Bound::Excluded(SqlValue::Null);
        let above = |low| match low {
            &Bound::Unbounded => &above_null,
            low => low,
        };
        let no_tails = Tails::default();
        let (index_name, prefix, low, high, tails) = match hint {
            TableScanHint::FullScan if by_rowid => {
                let all = (i64::MIN, i64::MAX);
                self.walk_rowids(reader, all, order.desc, skip, stored_cids, meter, on_row)?;
                return Ok(true);
            }
            TableScanHint::RowidRange { low, high } if by_rowid => {
                let span = rowid_span(low, high);
                self.walk_rowids(reader, span, order.desc, skip, stored_cids, meter, on_row)?;
                return Ok(true);
            }
            TableScanHint::RowidIn { values } if by_rowid => {
                let mut rowids = values.clone();
                rowids.sort_unstable();
                rowids.dedup();
                if order.desc {
                    rowids.reverse();
                }
                let mut rows = reader.cursor_cids(stored_cids).map_err(map_sqlite_err)?;
                for rowid in rowids {
                    if let Some(m) = meter {
                        m.charge_steps(1)?;
                    }
                    if rows.seek(rowid).map_err(map_sqlite_err)? != SeekResult::Exact {
                        continue;
                    }
                    if skip > 0 {
                        skip -= 1;
                    } else if !on_row(rowid, &mut rows)? {
                        break;
                    }
                }
                return Ok(true);
            }
            TableScanHint::IndexEq { index_name, values } => {
                (index_name, values.as_slice(), &Bound::Unbounded, &Bound::Unbounded, &no_tails)
            }
            TableScanHint::IndexRange {
                index_name,
                low,
                high,
                tails,
            } => (index_name, &[] as &[SqlValue], above(low), high, tails),
            TableScanHint::IndexEqRange {
                index_name,
                values,
                low,
                high,
                tails,
            } => (index_name, values.as_slice(), above(low), high, tails),
            TableScanHint::IndexOrder { index_name, .. } => {
                (index_name, &[] as &[SqlValue], &Bound::Unbounded, &Bound::Unbounded, &no_tails)
            }
            _ => return Ok(false),
        };

        let Ok(idx_reader) = self.db.index(index_name) else {
            return Ok(false);
        };
        let idx = idx_reader.info();
        let n = prefix.len();
        if idx.without_rowid_primary_key || idx.partial || n > idx.key_count {
            return Ok(false);
        }
        let Some(index_desc) = sorted_descending(info, idx, n, order) else {
            return Ok(false);
        };
        let Ok(key_info) = idx_reader.key_info(Some(&self.options.collations)) else {
            return Ok(false);
        };
        let mut entries = idx_reader.cursor().map_err(map_sqlite_err)?;
        let rowid_col = idx.key_count;
        if entries.width() != rowid_col + 1 {
            return Ok(false);
        }
        // Bound where the walk starts, and the one that ends it.
        let (low, high) = ((low, tails.low.as_ref()), (high, tails.high.as_ref()));
        let (first, last) = if order.desc { (high, low) } else { (low, high) };
        let backward = order.desc != index_desc;
        let mut key = prefix.to_vec();
        let inclusive = first.0.push_to(first.1, &mut key);
        // Entries up to the end of the walk come before this key, or start with it.
        let mut end = prefix.to_vec();
        let past_equal = !last.0.push_to(last.1, &mut end);
        let ending = if past_equal != backward { 1 } else { -1 };
        let Ok(mut end_key) = SearchKey::new(key_info.clone(), &end, ending) else {
            return Ok(false);
        };
        let mut more = if key.is_empty() {
            if backward {
                entries.last()
            } else {
                entries.next()
            }
        } else {
            // The second value decides how an entry that starts with `key` compares to it.
            let (op, rc) = match (backward, inclusive) {
                (false, true) => (SeekOp::Ge, 1),
                (false, false) => (SeekOp::Gt, -1),
                (true, true) => (SeekOp::Le, -1),
                (true, false) => (SeekOp::Lt, 1),
            };
            let Ok(mut search) = SearchKey::new(key_info, &key, rc) else {
                return Ok(false);
            };
            entries.seek_key(&mut search, op)
        }
        .map_err(map_sqlite_err)?;

        let step = |entries: &mut IndexEntryCursor| {
            if backward {
                entries.prev()
            } else {
                entries.next()
            }
            .map_err(map_sqlite_err)
        };
        let tests = EntryTests::new(info, idx, hint, tests);
        let mut rows = IndexedRows::new(reader, idx, stored_cids, tests)?;
        while more {
            if let Some(m) = meter {
                m.charge_steps(1)?;
            }
            if !end.is_empty() {
                let c = entries.compare(&mut end_key).map_err(map_sqlite_err)?;
                if (c < 0) == backward {
                    break;
                }
            }
            if skip > 0 {
                skip -= 1;
                more = step(&mut entries)?;
                continue;
            }
            let rowid = entries.value(rowid_col).map_err(map_sqlite_err)?;
            let Some(rowid) = rowid.as_i64() else {
                return Err(map_sqlite_err(SqliteError::corrupt(
                    "index entry without a rowid",
                )));
            };
            if rows.with_row(&mut entries, rowid, |row| on_row(rowid, row))? == Some(false) {
                break;
            }
            more = step(&mut entries)?;
        }
        Ok(true)
    }

    /// Number of index entries `hint` selects, which is the number of rows. `None` if the index
    /// cannot be used for it.
    pub(crate) fn count_in_index(
        &self,
        hint: &TableScanHint,
        meter: Option<&dyn Meter>,
    ) -> SqlResult<Option<u64>> {
        let unbounded = Bound::Unbounded;
        let (index_name, prefix, low, high) = match hint {
            TableScanHint::IndexEq { index_name, values } => {
                (index_name, values.as_slice(), &unbounded, &unbounded)
            }
            TableScanHint::IndexRange {
                index_name,
                low,
                high,
                ..
            } => (index_name, &[] as &[SqlValue], low, high),
            TableScanHint::IndexEqRange {
                index_name,
                values,
                low,
                high,
                ..
            } => (index_name, values.as_slice(), low, high),
            _ => return Ok(None),
        };
        let Ok(index) = self.db.index(index_name) else {
            return Ok(None);
        };
        let info = index.info();
        let n = prefix.len();
        let has_range = !matches!(hint, TableScanHint::IndexEq { .. });
        // The rowid comes after the last key column.
        let after_key = usize::from(has_range && n > 0 && !index.table().without_rowid);
        if info.partial || n + usize::from(has_range) > info.key_count + after_key {
            return Ok(None);
        }
        let Ok(key_info) = index.key_info(Some(&self.options.collations)) else {
            return Ok(None);
        };
        // `NULL` is in no range.
        let above_null = Bound::Excluded(SqlValue::Null);
        let low = match low {
            Bound::Unbounded if has_range => &above_null,
            low => low,
        };
        let desc = has_range && n < info.key_count && info.columns[n].desc;
        let (first, last) = if desc { (high, low) } else { (low, high) };
        let mut start = prefix.to_vec();
        if let Bound::Included(v) | Bound::Excluded(v) = first {
            start.push(v.clone());
        }
        // The last value decides how entries that start with the key compare to it.
        let (op, rc) = match first {
            Bound::Excluded(_) => (SeekOp::Gt, -1),
            _ => (SeekOp::Ge, 1),
        };
        let Ok(mut search) = SearchKey::new(key_info.clone(), &start, rc) else {
            return Ok(None);
        };
        let mut entries = index.cursor().map_err(map_sqlite_err)?;
        let found = if start.is_empty() {
            entries.next()
        } else {
            entries.seek_key(&mut search, op)
        };
        if !found.map_err(map_sqlite_err)? {
            return Ok(Some(0));
        }

        // Entries up to the end of the range compare as less than this key, or as equal to it.
        let mut end = prefix.to_vec();
        if let Bound::Included(v) | Bound::Excluded(v) = last {
            end.push(v.clone());
        }
        let ending = if matches!(last, Bound::Excluded(_)) { 1 } else { -1 };
        let Ok(mut end_key) = SearchKey::new(key_info, &end, ending) else {
            return Ok(None);
        };
        let count = entries
            .count_while(|entry| Ok(end.is_empty() || entry.compare(&mut end_key)? < 0))
            .map_err(map_sqlite_err)?;
        if let Some(m) = meter {
            m.charge_steps(1 + count / 64)?;
        }
        Ok(Some(count))
    }

    /// Visit the rows of an [`TableScanHint::IndexEqRange`] in index order. Those that fail one of
    /// `tests` may be left out. Returns `false`, having visited nothing, if the index cannot be used
    /// for it.
    pub(crate) fn walk_eq_range(
        &self,
        reader: &TableReader,
        hint: &TableScanHint,
        tests: &[ColumnTest],
        stored_cids: &[usize],
        meter: Option<&dyn Meter>,
        on_row: &mut OnRow<'_>,
    ) -> SqlResult<bool> {
        let TableScanHint::IndexEqRange {
            index_name, values, ..
        } = hint
        else {
            return Ok(false);
        };
        let Ok(index) = self.db.index(index_name) else {
            return Ok(false);
        };
        let info = index.info();
        let order = match info.columns[..info.key_count].get(values.len()) {
            Some(next) => {
                let Ok(column) = usize::try_from(next.cid) else {
                    return Ok(false);
                };
                RowOrder {
                    column: Some(column),
                    collation: &next.collation,
                    desc: next.desc,
                }
            }
            None => RowOrder {
                column: None,
                collation: "BINARY",
                desc: false,
            },
        };
        self.walk_in_order(reader, hint, &order, 0, tests, stored_cids, meter, on_row)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_rowids(
        &self,
        reader: &TableReader,
        (low, high): (i64, i64),
        desc: bool,
        mut skip: usize,
        stored_cids: &[usize],
        meter: Option<&dyn Meter>,
        on_row: &mut OnRow<'_>,
    ) -> SqlResult<()> {
        if low > high {
            return Ok(());
        }
        let mut rows = reader.cursor_cids(stored_cids).map_err(map_sqlite_err)?;
        let mut more = if desc {
            match rows.seek(high).map_err(map_sqlite_err)? {
                SeekResult::Exact => Ok(true),
                SeekResult::After => rows.prev(),
                SeekResult::Eof => rows.last(),
            }
        } else {
            rows.seek(low).map(|found| found != SeekResult::Eof)
        }
        .map_err(map_sqlite_err)?;
        while more {
            if let Some(m) = meter {
                m.charge_steps(1)?;
            }
            let rowid = rows.rowid().map_err(map_sqlite_err)?;
            if rowid < low || rowid > high {
                break;
            }
            if skip > 0 {
                skip -= 1;
            } else if !on_row(rowid, &mut rows)? {
                break;
            }
            more = if desc { rows.prev() } else { rows.next() }.map_err(map_sqlite_err)?;
        }
        Ok(())
    }
}
