//! From index entries to the rows they stand for.
//!
//! An index holds the values of its key columns and the rowid. If a query needs no other columns,
//! its rows are made from the entries alone, without looking them up in the table.

use xdb_core::value::CompareOp;
use xdb_core::{Meter, SqlValue, TextEncoding};
use xdb_sql::column_tests::{ColumnCheck, ColumnTest};
use xdb_sql::{Bound, SqlResult, TableScanHint, VisitRow};

use crate::btree::SeekResult;
use crate::database::{EntryTest, IndexEntryCursor, IndexPlan, RowCursor, TableReader, Walk};
use crate::schema::catalog::{IndexInfo, TableInfo};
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

/// Conditions that a row fails if its index entry does, so that it need not be looked up.
#[derive(Default)]
pub(crate) struct EntryTests(Vec<EntryTest>);

impl EntryTests {
    /// Those of `tests` that entries found with `hint` can tell anything about.
    pub(crate) fn new(
        table: &TableInfo,
        index: &IndexInfo,
        hint: &TableScanHint,
        tests: &[ColumnTest],
    ) -> Self {
        // The first columns are the same in all of them, and the next one is in a range.
        let (same, range) = match hint {
            TableScanHint::IndexEq { values, .. } => (values.len(), None),
            TableScanHint::IndexIn { .. } => (1, None),
            TableScanHint::IndexInKeys { keys, .. } => (keys.first().map_or(0, Vec::len), None),
            TableScanHint::IndexEqRange {
                values, low, high, ..
            } => (values.len(), Some((low, high))),
            TableScanHint::IndexRange { low, high, .. } => (0, Some((low, high))),
            _ => return Self::default(),
        };
        let useful = |test: &ColumnTest| {
            let mut columns = index.columns.iter();
            let place = columns.position(|c| usize::try_from(c.cid) == Ok(test.column));
            let is_rowid = !table.without_rowid && table.ipk_column == Some(test.column);
            let place = place.or_else(|| index.columns.len().checked_sub(1).filter(|_| is_rowid))?;
            let is_met = |(low, high)| place == same && is_met_within(&test.check, low, high);
            (place >= same && !range.is_some_and(is_met)).then(|| EntryTest {
                place,
                check: test.check.clone(),
                steps: test.steps,
            })
        };
        Self(tests.iter().filter_map(useful).collect())
    }

    /// Does the row of the entry with this `record` fail one of them? That costs as many steps as in
    /// [`IndexEntryCursor::fails`].
    #[inline]
    fn failed(&self, record: &[u8], plan: &IndexPlan, enc: TextEncoding) -> Option<u64> {
        if self.0.is_empty() {
            return None;
        }
        plan.failed_test(record, enc == TextEncoding::Utf8, &self.0)
    }

    /// Does the row of `entry` fail one of them?
    #[inline]
    pub(crate) fn fail(&self, entry: &mut IndexEntryCursor) -> SqlResult<bool> {
        Ok(!self.0.is_empty() && entry.fails(&self.0).map_err(map_sqlite_err)?)
    }
}

/// Do all values between these bounds pass `check`, as far as that is easy to tell?
fn is_met_within(check: &ColumnCheck, low: &Bound, high: &Bound) -> bool {
    let is_bound = |op: CompareOp, is_constant: &dyn Fn(&SqlValue) -> bool| {
        let from = matches!(low, Bound::Included(v) if is_constant(v));
        let to = matches!(high, Bound::Included(v) if is_constant(v));
        match op {
            CompareOp::Ge => from,
            CompareOp::Gt => matches!(low, Bound::Excluded(v) if is_constant(v)),
            CompareOp::Le => to,
            CompareOp::Lt => matches!(high, Bound::Excluded(v) if is_constant(v)),
            CompareOp::Eq | CompareOp::Is => from && to,
            CompareOp::Ne | CompareOp::IsNot => false,
        }
    };
    let is_integer = |v: &SqlValue, constant| matches!(v, SqlValue::Int(i) if *i == constant);
    match check {
        ColumnCheck::Integer(op, constant) => is_bound(*op, &|v| is_integer(v, *constant)),
        ColumnCheck::Real(op, constant) => {
            is_bound(*op, &|v| matches!(v, SqlValue::Real(r) if r == constant))
        }
        ColumnCheck::Between(from, to) => {
            matches!(low, Bound::Included(v) if is_integer(v, *from))
                && matches!(high, Bound::Included(v) if is_integer(v, *to))
        }
        ColumnCheck::Text(op, constant) => {
            is_bound(*op, &|v| matches!(v, SqlValue::Text(text) if **text == **constant))
        }
        // `NULL` is in no range.
        ColumnCheck::NotNull => true,
        ColumnCheck::Null => false,
    }
}

/// Finds the rows of the entries of an index on a table with rowids.
pub(crate) enum IndexedRows {
    /// The index has all columns that are wanted: the place in the entry of each, or `None` for
    /// the rowid.
    Covered(Vec<Option<usize>>),
    /// Rows whose entry fails one of the tests are left out.
    Table(Box<RowCursor>, EntryTests),
}

impl IndexedRows {
    /// `cids`: the columns that will be read.
    pub(crate) fn new(
        reader: &TableReader,
        index: &IndexInfo,
        cids: &[usize],
        tests: EntryTests,
    ) -> SqlResult<Self> {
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
        Ok(Self::Table(Box::new(rows), tests))
    }

    /// Read the row `entry` stands for into `buf`. Columns marked in `known` are there already.
    /// Returns false if the table has no such row, or if it is left out.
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
            Self::Table(cursor, tests) => {
                if tests.fail(entry)? {
                    return Ok(false);
                }
                cursor.read_row_at(rowid, buf, cids).map_err(map_sqlite_err)
            }
        }
    }

    /// Visit the rows of up to `count` entries after the one `entries` is at, all of them on its page,
    /// and go to the last of them. The rowid is the `last` column of an entry. The rest is as for
    /// [`Self::read_into`]. Returns how many entries that were, which may be fewer, and whether
    /// `visit` wants more.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn visit_on_page(
        &mut self,
        entries: &mut IndexEntryCursor,
        count: u64,
        last: usize,
        buf: &mut [SqlValue],
        cids: &[usize],
        known: &[bool],
        meter: Option<&dyn Meter>,
        visit: &mut VisitRow<'_>,
    ) -> SqlResult<(u64, bool)> {
        // A step is for the entry, one for going to it, and those of its row come on top.
        let charge = |entries: &IndexEntryCursor, steps| {
            if let Some(m) = meter {
                m.charge_steps(1)?;
            }
            entries.charge_steps(1 + steps).map_err(map_sqlite_err)
        };
        entries.walk_on_page(count, |entries, record| {
            let (plan, enc) = entries.plan();
            let rowid = match self {
                Self::Covered(places) => {
                    let read = plan.read_row(record, enc, last, places, buf, cids, known);
                    let Some((rowid, steps)) = read else {
                        return Ok(Walk::NotThis);
                    };
                    charge(entries, steps)?;
                    rowid
                }
                Self::Table(rows, tests) => {
                    let Some(rowid) = plan.rowid(record) else {
                        return Ok(Walk::NotThis);
                    };
                    let failed = tests.failed(record, plan, enc);
                    charge(entries, 1 + failed.unwrap_or(0))?;
                    let is_read = failed.is_none()
                        && rows.read_row_at(rowid, buf, cids).map_err(map_sqlite_err)?;
                    if !is_read {
                        return Ok(Walk::On);
                    }
                    rowid
                }
            };
            Ok(if visit(Some(rowid), buf)? { Walk::On } else { Walk::Stop })
        })
    }

    /// The places of the columns in the index entry, if no table is needed to read them. The one
    /// that has none is the rowid.
    pub(crate) fn places(&self) -> Option<&[Option<usize>]> {
        match self {
            Self::Covered(places) => Some(places),
            Self::Table(..) => None,
        }
    }

    /// Place in the index entry of the `i`-th column, if it is read from there.
    pub(crate) fn place(&self, i: usize) -> Option<usize> {
        match self {
            Self::Covered(places) => places[i],
            Self::Table(..) => None,
        }
    }

    /// Call `f` with the row `entry` stands for. `None` if the table has no such row, or if it is
    /// left out.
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
            Self::Table(cursor, tests) => {
                if tests.fail(entry)? {
                    return Ok(None);
                }
                if cursor.seek(rowid).map_err(map_sqlite_err)? != SeekResult::Exact {
                    return Ok(None);
                }
                f(cursor.as_mut()).map(Some)
            }
        }
    }
}
