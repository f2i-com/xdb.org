//! From index entries to the rows they stand for.
//!
//! An index holds the values of its key columns and the rowid. If a query needs no other columns,
//! its rows are made from the entries alone, without looking them up in the table.

use xdb_core::SqlValue;
use xdb_sql::SqlResult;

use crate::btree::SeekResult;
use crate::database::{IndexEntryCursor, RowCursor, TableReader};
use crate::schema::catalog::IndexInfo;
use crate::sql::{map_sqlite_err, RowShape};

/// A row whose stored columns can be read.
pub(crate) trait StoredRow {
    /// Put the columns `cids` of the row in their places in `buf`.
    fn read_into(&mut self, buf: &mut [SqlValue], cids: &[usize]) -> SqlResult<()>;

    /// A row with the columns of `shape`, which are those asked for when the scan started.
    fn read(&mut self, shape: RowShape<'_>) -> SqlResult<Vec<SqlValue>> {
        let (width, cids) = shape;
        let mut row = vec![SqlValue::Null; width];
        self.read_into(&mut row, cids)?;
        Ok(row)
    }
}

impl StoredRow for RowCursor {
    fn read_into(&mut self, buf: &mut [SqlValue], cids: &[usize]) -> SqlResult<()> {
        self.decode_into_sparse_buf(buf, cids).map_err(map_sqlite_err)
    }
}

/// A row made from an index entry.
struct EntryRow<'e> {
    entry: &'e mut IndexEntryCursor,
    rowid: i64,
    /// See [`IndexedRows::Covered`].
    places: &'e [Option<usize>],
}

impl EntryRow<'_> {
    fn value(&mut self, i: usize) -> SqlResult<SqlValue> {
        match self.places[i] {
            Some(place) => self.entry.value(place).map_err(map_sqlite_err),
            None => Ok(SqlValue::Int(self.rowid)),
        }
    }
}

impl StoredRow for EntryRow<'_> {
    fn read_into(&mut self, buf: &mut [SqlValue], cids: &[usize]) -> SqlResult<()> {
        for (i, &cid) in cids.iter().enumerate() {
            buf[cid] = self.value(i)?;
        }
        Ok(())
    }
}

/// Finds the rows of the entries of an index on a table with rowids.
pub(crate) enum IndexedRows {
    /// The index has all columns that are wanted: the place in the entry of each, or `None` for
    /// the rowid.
    Covered(Vec<Option<usize>>),
    Table(Box<RowCursor>),
}

impl IndexedRows {
    /// `cids`: the columns that will be read.
    pub(crate) fn new(reader: &TableReader, index: &IndexInfo, cids: &[usize]) -> SqlResult<Self> {
        let ipk = reader.info().ipk_column;
        let place = |&cid: &usize| {
            let mut keys = index.columns.iter().take(index.key_count);
            keys.position(|c| usize::try_from(c.cid) == Ok(cid))
        };
        let places: Vec<Option<usize>> = cids.iter().map(place).collect();
        let mut with_places = cids.iter().zip(&places);
        if with_places.all(|(&cid, place)| ipk == Some(cid) || place.is_some()) {
            return Ok(Self::Covered(places));
        }
        let rows = reader.cursor_cids(cids).map_err(map_sqlite_err)?;
        Ok(Self::Table(Box::new(rows)))
    }

    /// Read the row `entry` stands for into `buf`. Columns marked in `known` are there already.
    /// Returns false if the table has no such row.
    pub(crate) fn read_into(
        &mut self,
        entry: &mut IndexEntryCursor,
        rowid: i64,
        buf: &mut [SqlValue],
        cids: &[usize],
        known: &[bool],
    ) -> SqlResult<bool> {
        match self {
            Self::Covered(places) => {
                for ((&cid, place), known) in cids.iter().zip(places).zip(known) {
                    if !*known {
                        buf[cid] = match place {
                            Some(place) => entry.value(*place).map_err(map_sqlite_err)?,
                            None => SqlValue::Int(rowid),
                        };
                    }
                }
                Ok(true)
            }
            Self::Table(cursor) => {
                if cursor.seek(rowid).map_err(map_sqlite_err)? != SeekResult::Exact {
                    return Ok(false);
                }
                cursor.read_into(buf, cids)?;
                Ok(true)
            }
        }
    }

    /// The places of the columns in the index entry, if no table is needed to read them. The one
    /// that has none is the rowid.
    pub(crate) fn places(&self) -> Option<&[Option<usize>]> {
        match self {
            Self::Covered(places) => Some(places),
            Self::Table(_) => None,
        }
    }

    /// Place in the index entry of the `i`-th column, if it is read from there.
    pub(crate) fn place(&self, i: usize) -> Option<usize> {
        match self {
            Self::Covered(places) => places[i],
            Self::Table(_) => None,
        }
    }

    /// Call `f` with the row `entry` stands for. `None` if the table has no such row.
    pub(crate) fn with_row<R>(
        &mut self,
        entry: &mut IndexEntryCursor,
        rowid: i64,
        f: impl FnOnce(&mut dyn StoredRow) -> SqlResult<R>,
    ) -> SqlResult<Option<R>> {
        match self {
            Self::Covered(places) => f(&mut EntryRow {
                entry,
                rowid,
                places,
            })
            .map(Some),
            Self::Table(cursor) => {
                if cursor.seek(rowid).map_err(map_sqlite_err)? != SeekResult::Exact {
                    return Ok(None);
                }
                f(cursor.as_mut()).map(Some)
            }
        }
    }
}
