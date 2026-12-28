//! Lookups by rowid or by the leading columns of an index, with cursors that stay open between
//! them. They can end with a range.

use std::cmp::Ordering;

use xdb_core::value::{mem_compare, BuiltinCollation, Collation};
use xdb_core::{Meter, SqlValue};
use xdb_sql::column_tests::ColumnTest;
use xdb_sql::{
    Bound, PreparedLookup, RowOrder, SqlError, SqlResult, TableScanHint, Tails, VisitRow,
};

use crate::access::SearchKey;
use crate::btree::{SeekOp, SeekResult};
use crate::database::{IndexEntryCursor, RowCursor, TableReader};
use crate::errors::{SqliteError, SqliteResult};
use crate::index_rows::{EntryTests, IndexedRows, StoredRow};
use crate::ordered_scan::{rowid_span, sorted_descending};
use crate::schema::{IndexInfo, TableInfo};
use crate::sql::{map_sqlite_err, SqliteSqlCatalog};

fn charge(meter: Option<&dyn Meter>) -> SqlResult<()> {
    if let Some(m) = meter {
        m.charge_steps(1)?;
    }
    Ok(())
}

/// After this many entries with the key looked up, find out how many more there are on the page.
const ENTRIES_TO_LOOK_AT: u32 = 6;

/// Values for the leading columns of an index, and bounds for the column after them.
type IndexKey<'h> = (&'h [SqlValue], Option<(&'h Bound, &'h Bound, &'h Tails)>);

/// The name of the index and the key, if `hint` is a lookup in one.
fn index_key(hint: &TableScanHint) -> Option<(&str, IndexKey<'_>)> {
    Some(match hint {
        TableScanHint::IndexEq { index_name, values } => (index_name, (values, None)),
        TableScanHint::IndexEqRange {
            index_name,
            values,
            low,
            high,
            tails,
        } => (index_name, (values, Some((low, high, tails)))),
        TableScanHint::IndexRange {
            index_name,
            low,
            high,
            tails,
        } => (index_name, (&[], Some((low, high, tails)))),
        TableScanHint::IndexOrder { index_name, .. } => (index_name, (&[], None)),
        _ => return None,
    })
}

/// Finds the row of an index entry.
enum Rows {
    /// The place of the rowid in an entry comes second.
    ByRowid(IndexedRows, usize),
    /// Of a `WITHOUT ROWID` table: the entry has all columns that are wanted, at these places.
    InEntry(Vec<usize>),
    ByKey(Box<RowByKey>),
}

/// Finds a row of a `WITHOUT ROWID` table for an entry of a secondary index.
struct RowByKey {
    /// The index that is the table.
    rows: IndexEntryCursor,
    key: SearchKey,
    values: Vec<SqlValue>,
    /// Where an entry has the columns of the key.
    key_places: Vec<usize>,
    /// Where a row has the columns that are wanted.
    places: Vec<usize>,
    /// Rows whose entry fails one of them are left out.
    tests: EntryTests,
}

/// Where the entries of `index` have the columns `cids`, if they have them all.
fn places_in(index: &IndexInfo, cids: &[usize]) -> Option<Vec<usize>> {
    let place = |&cid: &usize| {
        let mut columns = index.columns.iter();
        columns.position(|c| usize::try_from(c.cid) == Ok(cid))
    };
    cids.iter().map(place).collect()
}

fn read_places(
    entry: &mut IndexEntryCursor,
    places: &[usize],
    buf: &mut [SqlValue],
    cids: &[usize],
    known: &[bool],
) -> SqlResult<()> {
    for ((&cid, &place), known) in cids.iter().zip(places).zip(known) {
        if !*known {
            buf[cid] = entry.value(place).map_err(map_sqlite_err)?;
        }
    }
    Ok(())
}

impl RowByKey {
    fn new(
        catalog: &SqliteSqlCatalog<'_>,
        table: &TableInfo,
        index: &IndexInfo,
        cids: &[usize],
        tests: EntryTests,
    ) -> SqlResult<Option<Self>> {
        let mut indexes = table.indexes.iter();
        let Some(pk) = indexes.find(|ix| ix.without_rowid_primary_key) else {
            return Ok(None);
        };
        let key_places: Option<Vec<usize>> = pk.columns[..pk.key_count]
            .iter()
            .map(|key| {
                index.columns.iter().position(|c| {
                    c.cid == key.cid && c.collation.eq_ignore_ascii_case(&key.collation)
                })
            })
            .collect();
        let (Some(key_places), Some(places)) = (key_places, places_in(pk, cids)) else {
            return Ok(None);
        };
        let reader = catalog.db.index(&pk.name).map_err(map_sqlite_err)?;
        let key = reader
            .key_info(Some(&catalog.options.collations))
            .and_then(|key_info| SearchKey::new(key_info, &[], 1));
        let Ok(key) = key else {
            return Ok(None);
        };
        Ok(Some(Self {
            rows: reader.cursor().map_err(map_sqlite_err)?,
            key,
            values: Vec::with_capacity(key_places.len()),
            key_places,
            places,
            tests,
        }))
    }

    /// Go to the row of `entry`. False if there is none.
    fn seek(&mut self, entry: &mut IndexEntryCursor) -> SqliteResult<bool> {
        self.values.clear();
        for &place in &self.key_places {
            self.values.push(entry.value(place)?);
        }
        self.key.set(&self.values, 1)?;
        if !self.rows.seek_key(&mut self.key, SeekOp::Ge)? {
            return Ok(false);
        }
        self.key.default_rc = 0;
        Ok(self.rows.compare(&mut self.key)? == 0)
    }
}

impl Rows {
    fn new(
        catalog: &SqliteSqlCatalog<'_>,
        reader: &TableReader,
        index: &IndexInfo,
        cids: &[usize],
        tests: EntryTests,
    ) -> SqlResult<Option<Self>> {
        if !reader.info().without_rowid {
            let rows = IndexedRows::new(reader, index, cids, tests)?;
            return Ok(Some(Self::ByRowid(rows, index.columns.len() - 1)));
        }
        if let Some(places) = places_in(index, cids) {
            return Ok(Some(Self::InEntry(places)));
        }
        let rows = RowByKey::new(catalog, reader.info(), index, cids, tests)?;
        Ok(rows.map(|rows| Self::ByKey(Box::new(rows))))
    }

    /// Place in the index entry of the `i`-th column, if it is read from there.
    fn place(&self, i: usize) -> Option<usize> {
        match self {
            Self::ByRowid(rows, _) => rows.place(i),
            Self::InEntry(places) => Some(places[i]),
            Self::ByKey(_) => None,
        }
    }

    /// The rowid in `entry`, if the table has rowids.
    fn rowid(&self, entry: &mut IndexEntryCursor) -> SqlResult<Option<i64>> {
        let Self::ByRowid(_, place) = self else {
            return Ok(None);
        };
        match entry.rowid(*place).map_err(map_sqlite_err)? {
            None => Err(map_sqlite_err(SqliteError::corrupt(
                "index entry without a rowid",
            ))),
            rowid => Ok(rowid),
        }
    }

    /// Read the row of `entry`, which has this rowid, into `buf`. Columns marked in `known` are
    /// there already. Returns false if the table has no such row, or if it is left out.
    fn read_into(
        &mut self,
        entry: &mut IndexEntryCursor,
        rowid: Option<i64>,
        buf: &mut [SqlValue],
        cids: &[usize],
        known: &[bool],
    ) -> SqlResult<bool> {
        match (self, rowid) {
            (Self::ByRowid(rows, _), Some(rowid)) => {
                return rows.read_into(entry, rowid, buf, cids, known);
            }
            (Self::ByRowid(..), None) => return Ok(false),
            (Self::InEntry(places), _) => read_places(entry, places, buf, cids, known)?,
            (Self::ByKey(by_key), _) => {
                if by_key.tests.fail(entry)? || !by_key.seek(entry).map_err(map_sqlite_err)? {
                    return Ok(false);
                }
                read_places(&mut by_key.rows, &by_key.places, buf, cids, known)?;
            }
        }
        Ok(true)
    }
}

/// Rows with given values in the leading columns of an index, or with the next one in a range.
pub(crate) struct IndexLookup {
    entries: IndexEntryCursor,
    from: SearchKey,
    to: SearchKey,
    rows: Rows,
    cids: Vec<usize>,
    /// Which of `cids` have to be read only once per lookup, since equal keys are identical.
    same: Vec<bool>,
    unread: Vec<bool>,
    /// From the last entry to the first.
    backward: bool,
    /// The column with the range is in descending order.
    descending: bool,
    buf: Vec<SqlValue>,
    key: Vec<SqlValue>,
    /// How many rows to pass over before the first one that is visited.
    pub skip: usize,
}

impl IndexLookup {
    /// `None` if an index cannot be used for `hint`, or has no such `order`. Rows that fail one of
    /// `tests` may be left out.
    pub(crate) fn new(
        catalog: &SqliteSqlCatalog<'_>,
        reader: &TableReader,
        hint: &TableScanHint,
        order: Option<&RowOrder<'_>>,
        cids: &[usize],
        tests: &[ColumnTest],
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
        let has_rowid = !reader.info().without_rowid;
        let after_key = usize::from(has_rowid && range.is_some() && n > 0);
        if info.partial || used > info.key_count + after_key || used == 0 && order.is_none() {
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
        if has_rowid && entries.width() <= info.key_count {
            return Ok(None);
        }
        let tests = EntryTests::new(reader.info(), info, hint, tests);
        let Some(rows) = Rows::new(catalog, reader, info, cids, tests)? else {
            return Ok(None);
        };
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
            skip: 0,
        }))
    }

    fn step(&mut self) -> SqliteResult<bool> {
        match self.backward {
            true => self.entries.prev(),
            false => self.entries.next(),
        }
    }

    /// Go to the first entry. The second result tells if there is an end to look for, with
    /// [`Self::to`].
    fn start(&mut self, (values, range): IndexKey<'_>) -> SqliteResult<(bool, bool)> {
        let backward = self.backward;
        let Some((low, high, tails)) = range else {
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
        let (low, high) = ((low, tails.low.as_ref()), (high, tails.high.as_ref()));
        let (first, last) = match backward != self.descending {
            true => (high, low),
            false => (low, high),
        };
        // An entry that starts with the last key is before the end if that is included.
        self.key.clear();
        self.key.extend_from_slice(values);
        let past_equal = !last.0.push_to(last.1, &mut self.key);
        self.to.set(&self.key, if past_equal != backward { 1 } else { -1 })?;
        let has_end = !self.key.is_empty();

        self.key.clear();
        self.key.extend_from_slice(values);
        let (op, rc) = match (backward, first.0.push_to(first.1, &mut self.key)) {
            (false, true) => (SeekOp::Ge, 1),
            (false, false) => (SeekOp::Gt, -1),
            (true, true) => (SeekOp::Le, -1),
            (true, false) => (SeekOp::Lt, 1),
        };
        let found = if !self.key.is_empty() {
            self.from.set(&self.key, rc)?;
            self.entries.seek_key(&mut self.from, op)?
        } else if backward {
            self.entries.last()?
        } else {
            self.entries.first()?
        };
        Ok((found, has_end))
    }

    /// Visit the rows with this key. Returns false if `visit` wants no more.
    fn visit_key(
        &mut self,
        key: IndexKey<'_>,
        meter: Option<&dyn Meter>,
        visit: &mut VisitRow<'_>,
    ) -> SqlResult<bool> {
        let (mut more, has_end) = self.start(key).map_err(map_sqlite_err)?;
        let equal = if self.backward { 1 } else { -1 };
        if key.1.is_none() {
            // The same key as at the start, but its entries are now within.
            self.to.default_rc = equal;
        }
        let mut first = true;
        // How many of the next entries are known to be within, and after how many more it pays to
        // find that out.
        let mut within = 0;
        let mut looks_left = ENTRIES_TO_LOOK_AT;
        while more {
            charge(meter)?;
            if within > 0 {
                within -= 1;
            } else if has_end {
                let c = self.entries.compare(&mut self.to).map_err(map_sqlite_err)?;
                if (c < 0) == self.backward {
                    break;
                }
                looks_left -= 1;
                if looks_left == 0 {
                    looks_left = 1;
                    if !self.backward {
                        let end = &mut self.to;
                        let run = self.entries.run_on_page(|entry| Ok(entry.compare(end)? < 0));
                        within = run.map_err(map_sqlite_err)?;
                    }
                }
            }
            if self.skip > 0 {
                self.skip -= 1;
                more = self.step().map_err(map_sqlite_err)?;
                continue;
            }
            let known = if first { &self.unread } else { &self.same };
            let (entry, buf, cids) = (&mut self.entries, &mut self.buf, &self.cids);
            let mut rowid = None;
            if let Rows::ByRowid(rows, last) = &self.rows {
                if let Some(places) = rows.places() {
                    let read = entry.read_row(*last, places, buf, cids, known);
                    rowid = read.map_err(map_sqlite_err)?;
                }
            }
            let is_read = rowid.is_some() || {
                rowid = self.rows.rowid(entry)?;
                self.rows.read_into(entry, rowid, buf, cids, known)?
            };
            if is_read {
                if first {
                    // Numbers can be equal without being identical, like 2 and 2.0.
                    for (same, &cid) in self.same.iter_mut().zip(&self.cids) {
                        *same &= matches!(self.buf[cid], SqlValue::Text(_) | SqlValue::Blob(_));
                    }
                    first = false;
                }
                if !visit(rowid, &self.buf)? {
                    return Ok(false);
                }
            }
            if let (Rows::ByRowid(rows, last), true, false) = (&mut self.rows, within > 0, first) {
                let (entries, buf, cids) = (&mut self.entries, &mut self.buf, &self.cids);
                let (passed, wants_more) = rows
                    .visit_on_page(entries, within, *last, buf, cids, &self.same, meter, visit)?;
                if !wants_more {
                    return Ok(false);
                }
                within -= passed;
            }
            more = self.step().map_err(map_sqlite_err)?;
        }
        Ok(true)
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
        self.visit_key(key, meter, visit)?;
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
                &[],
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
    /// Visit the rows of a `WITHOUT ROWID` table selected by `hint` in the given order, but not the
    /// first `skip` of them. A full scan is one of the primary key. Returns `false`, having visited
    /// nothing, if no single walk of an index produces that order.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn walk_keyed_in_order(
        &self,
        reader: &TableReader,
        hint: &TableScanHint,
        order: &RowOrder<'_>,
        skip: usize,
        cids: &[usize],
        meter: Option<&dyn Meter>,
        visit: &mut VisitRow<'_>,
    ) -> SqlResult<bool> {
        let mut indexes = reader.info().indexes.iter();
        let of_key = match (hint, indexes.find(|ix| ix.without_rowid_primary_key)) {
            (TableScanHint::FullScan, Some(pk)) => Some(TableScanHint::IndexOrder {
                index_name: pk.name.clone(),
                desc: order.desc,
                limit: usize::MAX,
            }),
            _ => None,
        };
        let hint = of_key.as_ref().unwrap_or(hint);
        let Some(mut lookup) = IndexLookup::new(self, reader, hint, Some(order), cids, &[])?
        else {
            return Ok(false);
        };
        lookup.skip = skip;
        lookup.visit(hint, meter, visit)?;
        Ok(true)
    }

    /// Visit the rows that have any of `keys` in the leading columns of an index, by key. Those that
    /// fail one of `tests` may be left out. Returns `false`, having visited nothing, if the index
    /// cannot be used for that or if two keys are the same.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn visit_keys(
        &self,
        reader: &TableReader,
        index_name: &str,
        keys: &[&[SqlValue]],
        tests: &[ColumnTest],
        cids: &[usize],
        meter: Option<&dyn Meter>,
        visit: &mut VisitRow<'_>,
    ) -> SqlResult<bool> {
        let Some(first) = keys.first() else {
            return Ok(true);
        };
        if keys.iter().any(|key| key.len() != first.len()) || self.has_twice(index_name, keys) {
            return Ok(false);
        }
        let hint = TableScanHint::IndexEq {
            index_name: index_name.to_string(),
            values: first.to_vec(),
        };
        let Some(mut lookup) = IndexLookup::new(self, reader, &hint, None, cids, tests)?
        else {
            return Ok(false);
        };
        for key in keys {
            if !lookup.visit_key((key, None), meter, visit)? {
                break;
            }
        }
        Ok(true)
    }

    /// Is one of `keys` equal to another one, as far as can be told?
    fn has_twice(&self, index_name: &str, keys: &[&[SqlValue]]) -> bool {
        let index = self.db.index(index_name);
        let key_info = index.and_then(|index| index.key_info(Some(&self.options.collations)));
        let Ok(key_info) = key_info else {
            return true;
        };
        let compare = |a: &&[SqlValue], b: &&[SqlValue]| {
            let columns = a.iter().zip(*b).zip(&key_info.collations);
            columns
                .map(|((a, b), collation)| mem_compare(a, b, collation.as_ref()))
                .find(|c| c.is_ne())
                .unwrap_or(Ordering::Equal)
        };
        if keys.is_sorted_by(|a, b| compare(a, b).is_lt()) {
            return false;
        }
        let mut sorted = keys.to_vec();
        sorted.sort_unstable_by(compare);
        !sorted.is_sorted_by(|a, b| compare(a, b).is_lt())
    }

    pub(crate) fn lookup_for(
        &self,
        reader: &TableReader,
        hint: &TableScanHint,
        order: Option<&RowOrder<'_>>,
        cids: &[usize],
        tests: &[ColumnTest],
    ) -> SqlResult<Option<Box<dyn PreparedLookup>>> {
        let TableScanHint::RowidRange { .. } = hint else {
            let lookup = IndexLookup::new(self, reader, hint, order, cids, tests)?;
            return Ok(lookup.map(|l| Box::new(l) as Box<dyn PreparedLookup>));
        };
        if reader.info().without_rowid {
            return Ok(None);
        }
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
