//! Lookups by rowid or by the leading columns of an index, with cursors that stay open between
//! them.

use xdb_core::value::{BuiltinCollation, Collation};
use xdb_core::{Meter, SqlValue};
use xdb_sql::{Bound, PreparedLookup, SqlResult, TableScanHint, VisitRow};

use crate::access::SearchKey;
use crate::btree::{SeekOp, SeekResult};
use crate::database::{IndexEntryCursor, RowCursor, TableReader};
use crate::errors::SqliteError;
use crate::index_rows::{IndexedRows, StoredRow};
use crate::sql::{bound_to_int, map_sqlite_err, SqliteSqlCatalog};

fn charge(meter: Option<&dyn Meter>) -> SqlResult<()> {
    if let Some(m) = meter {
        m.charge_steps(1)?;
    }
    Ok(())
}

/// Rows with given values in the leading columns of an index.
pub(crate) struct IndexLookup {
    entries: IndexEntryCursor,
    key: SearchKey,
    rows: IndexedRows,
    cids: Vec<usize>,
    /// Which of `cids` have to be read only once per lookup, since equal keys are identical.
    same: Vec<bool>,
    unread: Vec<bool>,
    rowid_place: usize,
    buf: Vec<SqlValue>,
}

impl IndexLookup {
    /// `None` if the index cannot be used with a key of `n` values.
    pub(crate) fn new(
        catalog: &SqliteSqlCatalog<'_>,
        reader: &TableReader,
        index_name: &str,
        n: usize,
        cids: &[usize],
    ) -> SqlResult<Option<Self>> {
        let Ok(index) = catalog.db.index(index_name) else {
            return Ok(None);
        };
        let info = index.info();
        if info.without_rowid_primary_key || info.partial || n == 0 {
            return Ok(None);
        }
        let Ok(key_info) = index.key_info(Some(&catalog.options.collations)) else {
            return Ok(None);
        };
        let entries = index.cursor().map_err(map_sqlite_err)?;
        if entries.width() <= n {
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
        let Ok(key) = SearchKey::new(key_info, &[], 1) else {
            return Ok(None);
        };
        Ok(Some(Self {
            rowid_place: entries.width() - 1,
            entries,
            key,
            rows,
            cids: cids.to_vec(),
            same,
            unread: vec![false; cids.len()],
            buf: vec![SqlValue::Null; reader.info().columns.len()],
        }))
    }
}

impl PreparedLookup for IndexLookup {
    fn visit(
        &mut self,
        key: &[SqlValue],
        meter: Option<&dyn Meter>,
        visit: &mut VisitRow<'_>,
    ) -> SqlResult<()> {
        self.key.set(key, 1).map_err(map_sqlite_err)?;
        let mut more = self
            .entries
            .seek_key(&mut self.key, SeekOp::Ge)
            .map_err(map_sqlite_err)?;
        let mut first = true;
        while more {
            charge(meter)?;
            if !self
                .entries
                .starts_with(&mut self.key)
                .map_err(map_sqlite_err)?
            {
                break;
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
            more = self.entries.next().map_err(map_sqlite_err)?;
        }
        Ok(())
    }
}

/// The row with a given rowid.
struct RowidLookup {
    rows: RowCursor,
    cids: Vec<usize>,
    buf: Vec<SqlValue>,
}

impl PreparedLookup for RowidLookup {
    fn visit(
        &mut self,
        key: &[SqlValue],
        meter: Option<&dyn Meter>,
        visit: &mut VisitRow<'_>,
    ) -> SqlResult<()> {
        let Some(rowid) = key.first().and_then(bound_to_int) else {
            return Ok(());
        };
        charge(meter)?;
        if self.rows.seek(rowid).map_err(map_sqlite_err)? == SeekResult::Exact {
            self.rows.read_into(&mut self.buf, &self.cids)?;
            visit(Some(rowid), &self.buf)?;
        }
        Ok(())
    }
}

impl SqliteSqlCatalog<'_> {
    pub(crate) fn lookup_for(
        &self,
        reader: &TableReader,
        hint: &TableScanHint,
        cids: &[usize],
    ) -> SqlResult<Option<Box<dyn PreparedLookup>>> {
        if reader.info().without_rowid {
            return Ok(None);
        }
        Ok(match hint {
            TableScanHint::IndexEq { index_name, values } => {
                IndexLookup::new(self, reader, index_name, values.len(), cids)?
                    .map(|l| Box::new(l) as Box<dyn PreparedLookup>)
            }
            TableScanHint::RowidRange {
                low: Bound::Included(_),
                high: Bound::Included(_),
            } => Some(Box::new(RowidLookup {
                rows: reader.cursor_cids(cids).map_err(map_sqlite_err)?,
                cids: cids.to_vec(),
                buf: vec![SqlValue::Null; reader.info().columns.len()],
            })),
            _ => None,
        })
    }
}
