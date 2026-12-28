//! Lookups by rowid or by the leading columns of an index, with cursors that stay open between
//! them. They can end with a range.

use xdb_core::value::{BuiltinCollation, Collation};
use xdb_core::{Meter, SqlValue};
use xdb_sql::{Bound, PreparedLookup, RowOrder, SqlError, SqlResult, TableScanHint, VisitRow};

use crate::access::SearchKey;
use crate::btree::{SeekOp, SeekResult};
use crate::database::{IndexEntryCursor, RowCursor, TableReader};
use crate::errors::{SqliteError, SqliteResult};
use crate::index_rows::{IndexedRows, StoredRow};
use crate::ordered_scan::{rowid_span, sorted_descending};
use crate::sql::{map_sqlite_err, SqliteSqlCatalog};

fn charge(meter: Option<&dyn Meter>) -> SqlResult<()> {
    if let Some(m) = meter {
        m.charge_steps(1)?;
    }
    Ok(())
}

/// Values for the leading columns of an index, and bounds for the column after them.
type IndexKey<'h> = (&'h [SqlValue], Option<(&'h Bound, &'h Bound)>);

/// The name of the index and the key, if `hint` is a lookup in one.
fn index_key(hint: &TableScanHint) -> Option<(&str, IndexKey<'_>)> {
    Some(match hint {
        TableScanHint::IndexEq { index_name, values } => (index_name, (values, None)),
        TableScanHint::IndexEqRange {
            index_name,
            values,
            low,
            high,
        } => (index_name, (values, Some((low, high)))),
        TableScanHint::IndexRange {
            index_name,
            low,
            high,
        } => (index_name, (&[], Some((low, high)))),
        _ => return None,
    })
}

/// Rows with given values in the leading columns of an index, or with the next one in a range.
pub(crate) struct IndexLookup {
    entries: IndexEntryCursor,
    from: SearchKey,
    to: SearchKey,
    rows: IndexedRows,
    cids: Vec<usize>,
    /// Which of `cids` have to be read only once per lookup, since equal keys are identical.
    same: Vec<bool>,
    unread: Vec<bool>,
    rowid_place: usize,
    /// From the last entry to the first.
    backward: bool,
    /// The column with the range is in descending order.
    descending: bool,
    buf: Vec<SqlValue>,
    key: Vec<SqlValue>,
}

impl IndexLookup {
    /// `None` if an index cannot be used for `hint`, or has no such `order`.
    pub(crate) fn new(
        catalog: &SqliteSqlCatalog<'_>,
        reader: &TableReader,
        hint: &TableScanHint,
        order: Option<&RowOrder<'_>>,
        cids: &[usize],
    ) -> SqlResult<Option<Self>> {
        let Some((index_name, (values, range))) = index_key(hint) else {
            return Ok(None);
        };
        let Ok(index) = catalog.db.index(index_name) else {
            return Ok(None);
        };
        let info = index.info();
        let n = values.len();
        let used = n + usize::from(range.is_some());
        // The rowid comes after the last key column.
        let after_key = usize::from(range.is_some() && n > 0);
        if info.without_rowid_primary_key
            || info.partial
            || used == 0
            || used > info.key_count + after_key
        {
            return Ok(None);
        }
        let backward = match order {
            Some(order) => match sorted_descending(reader.info(), info, n, order) {
                Some(index_desc) => index_desc != order.desc,
                None => return Ok(None),
            },
            None => false,
        };
        let Ok(key_info) = index.key_info(Some(&catalog.options.collations)) else {
            return Ok(None);
        };
        let entries = index.cursor().map_err(map_sqlite_err)?;
        if entries.width() <= info.key_count {
            return Ok(None);
        }
        let rows = IndexedRows::new(reader, info, cids)?;
        let binary = |place: usize| match &key_info.collations[place] {
            None => true,
            Some(Collation::Builtin { kind, .. }) => *kind == BuiltinCollation::Binary,
            Some(_) => false,
        };
        let same = (0..cids.len())
            .map(|i| rows.place(i).is_some_and(|p| p < n && binary(p)))
            .collect();
        let descending = n < info.key_count && info.columns[n].desc;
        let Ok(from) = SearchKey::new(key_info, &[], 1) else {
            return Ok(None);
        };
        Ok(Some(Self {
            rowid_place: entries.width() - 1,
            entries,
            to: from.clone(),
            from,
            rows,
            cids: cids.to_vec(),
            same,
            unread: vec![false; cids.len()],
            backward,
            descending,
            buf: vec![SqlValue::Null; reader.info().columns.len()],
            key: Vec::new(),
        }))
    }

    /// Go to the first entry. The second result tells if there is an end to look for, with
    /// [`Self::to`].
    fn start(&mut self, (values, range): IndexKey<'_>) -> SqliteResult<(bool, bool)> {
        let backward = self.backward;
        let Some((low, high)) = range else {
            let (op, rc) = match backward {
                true => (SeekOp::Le, -1),
                false => (SeekOp::Ge, 1),
            };
            self.to.set(values, -rc)?;
            return Ok((self.entries.seek_key(&mut self.to, op)?, true));
        };
        // A range never includes NULL, which sorts below every other value.
        let above_null = Bound::Excluded(SqlValue::Null);
        let low = match low {
            Bound::Unbounded => &above_null,
            low => low,
        };
        let (first, last) = match backward != self.descending {
            true => (high, low),
            false => (low, high),
        };
        let mut set = |key: &mut SearchKey, bound: &Bound, rc: i8| {
            self.key.clear();
            self.key.extend_from_slice(values);
            if let Bound::Included(v) | Bound::Excluded(v) = bound {
                self.key.push(v.clone());
            }
            key.set(&self.key, rc)?;
            Ok::<bool, SqliteError>(!self.key.is_empty())
        };
        // An entry that starts with the last key is before the end if that is included.
        let past_equal = matches!(last, Bound::Excluded(_));
        let has_end = set(&mut self.to, last, if past_equal != backward { 1 } else { -1 })?;
        let (op, rc) = match (backward, matches!(first, Bound::Excluded(_))) {
            (false, false) => (SeekOp::Ge, 1),
            (false, true) => (SeekOp::Gt, -1),
            (true, false) => (SeekOp::Le, -1),
            (true, true) => (SeekOp::Lt, 1),
        };
        let found = if set(&mut self.from, first, rc)? {
            self.entries.seek_key(&mut self.from, op)?
        } else if backward {
            self.entries.last()?
        } else {
            self.entries.first()?
        };
        Ok((found, has_end))
    }
}

impl PreparedLookup for IndexLookup {
    fn visit(
        &mut self,
        hint: &TableScanHint,
        meter: Option<&dyn Meter>,
        visit: &mut VisitRow<'_>,
    ) -> SqlResult<()> {
        let Some((_, key)) = index_key(hint) else {
            return Err(map_sqlite_err(SqliteError::misuse("not an index lookup")));
        };
        let (mut more, has_end) = self.start(key).map_err(map_sqlite_err)?;
        let equal = if self.backward { 1 } else { -1 };
        if key.1.is_none() {
            // The same key as at the start, but its entries are now within.
            self.to.default_rc = equal;
        }
        let mut first = true;
        while more {
            charge(meter)?;
            if has_end {
                let c = self.entries.compare(&mut self.to).map_err(map_sqlite_err)?;
                if (c < 0) == self.backward {
                    break;
                }
            }
            let rowid = self
                .entries
                .value(self.rowid_place)
                .map_err(map_sqlite_err)?;
            let Some(rowid) = rowid.as_i64() else {
                return Err(map_sqlite_err(SqliteError::corrupt(
                    "index entry without a rowid",
                )));
            };
            let known = if first { &self.unread } else { &self.same };
            if self
                .rows
                .read_into(&mut self.entries, rowid, &mut self.buf, &self.cids, known)?
            {
                if first {
                    // Numbers can be equal without being identical, like 2 and 2.0.
                    for (same, &cid) in self.same.iter_mut().zip(&self.cids) {
                        *same &= matches!(self.buf[cid], SqlValue::Text(_) | SqlValue::Blob(_));
                    }
                    first = false;
                }
                if !visit(Some(rowid), &self.buf)? {
                    break;
                }
            }
            more = match self.backward {
                true => self.entries.prev(),
                false => self.entries.next(),
            }
            .map_err(map_sqlite_err)?;
        }
        Ok(())
    }

    fn count(
        &mut self,
        hint: &TableScanHint,
        meter: Option<&dyn Meter>,
    ) -> SqlResult<Option<u64>> {
        let (false, Some((_, key))) = (self.backward, index_key(hint)) else {
            return Ok(None);
        };
        let (found, has_end) = self.start(key).map_err(map_sqlite_err)?;
        if key.1.is_none() {
            self.to.default_rc = -1;
        }
        let mut count = 0;
        if found {
            let end = &mut self.to;
            count = self
                .entries
                .count_while(|entry| Ok(!has_end || entry.compare(end)? < 0))
                .map_err(map_sqlite_err)?;
        }
        if let Some(m) = meter {
            m.charge_steps(1 + count / 64)?;
        }
        Ok(Some(count))
    }
}

/// The rows with rowids in a range.
struct RowidLookup {
    rows: RowCursor,
    cids: Vec<usize>,
    backward: bool,
    buf: Vec<SqlValue>,
}

impl PreparedLookup for RowidLookup {
    fn visit(
        &mut self,
        hint: &TableScanHint,
        meter: Option<&dyn Meter>,
        visit: &mut VisitRow<'_>,
    ) -> SqlResult<()> {
        let TableScanHint::RowidRange { low, high } = hint else {
            return Err(map_sqlite_err(SqliteError::misuse("not a rowid lookup")));
        };
        let (low, high) = rowid_span(low, high);
        if low > high {
            return Ok(());
        }
        if low == high {
            charge(meter)?;
            if self.rows.seek(low).map_err(map_sqlite_err)? == SeekResult::Exact {
                self.rows.read_into(&mut self.buf, &self.cids)?;
                visit(Some(low), &self.buf)?;
            }
            return Ok(());
        }
        if !self.backward {
            return self.rows.visit_sparse_range(
                &mut self.buf,
                &self.cids,
                Some(low),
                Some(high),
                meter,
                map_sqlite_err,
                SqlError::ResourceLimit,
                |rowid, row| visit(rowid, row),
            );
        }
        let mut more = match self.rows.seek(high).map_err(map_sqlite_err)? {
            SeekResult::Exact => Ok(true),
            SeekResult::After => self.rows.prev(),
            SeekResult::Eof => self.rows.last(),
        }
        .map_err(map_sqlite_err)?;
        while more {
            charge(meter)?;
            let rowid = self.rows.rowid().map_err(map_sqlite_err)?;
            if rowid < low {
                break;
            }
            self.rows.read_into(&mut self.buf, &self.cids)?;
            if !visit(Some(rowid), &self.buf)? {
                break;
            }
            more = self.rows.prev().map_err(map_sqlite_err)?;
        }
        Ok(())
    }
}

impl SqliteSqlCatalog<'_> {
    pub(crate) fn lookup_for(
        &self,
        reader: &TableReader,
        hint: &TableScanHint,
        order: Option<&RowOrder<'_>>,
        cids: &[usize],
    ) -> SqlResult<Option<Box<dyn PreparedLookup>>> {
        if reader.info().without_rowid {
            return Ok(None);
        }
        let TableScanHint::RowidRange { .. } = hint else {
            let lookup = IndexLookup::new(self, reader, hint, order, cids)?;
            return Ok(lookup.map(|l| Box::new(l) as Box<dyn PreparedLookup>));
        };
        let by_rowid = |o: &RowOrder<'_>| {
            o.column.is_none() || o.column == reader.info().ipk_column
        };
        if !order.is_none_or(by_rowid) {
            return Ok(None);
        }
        Ok(Some(Box::new(RowidLookup {
            rows: reader.cursor_cids(cids).map_err(map_sqlite_err)?,
            cids: cids.to_vec(),
            backward: order.is_some_and(|o| o.desc),
            buf: vec![SqlValue::Null; reader.info().columns.len()],
        })))
    }
}
