//! Changing rows of a table in their stored form, all those of a leaf page at once.

use xdb_core::SqlValue;

use crate::errors::{SqliteError, SqliteResult};
use crate::format::page::read_u16_be;
use crate::format::{
    get_payload_size_varint, get_varint, get_varint32, local_payload_size, serial_type_length,
    BtreePageType, PayloadLimits, HEADER_SIZE,
};
use crate::write::btree::{
    cells_fit, inspect_table_leaf_cell, pack_btree_page, table_split_leaf,
    try_replace_table_leaf_cell_in_place, BtreePath,
};
use crate::write::leaf_space::{defragment, free_bytes, gap_holds, place_cells};
use crate::write::pager::WritePager;
use crate::write::record::{int_serial_type, put_varint, varint_size};
use crate::write::table_batch::append_record;

/// Up to this many cells of another size than before are replaced one by one. For more, the page
/// is written anew.
const SINGLE_CELLS: usize = 2;

/// A leaf page of a table.
pub(crate) struct TableLeaf<'p> {
    page: &'p [u8],
    pgno: u32,
    usable: u32,
    limits: PayloadLimits,
    pointers: usize,
    cells: usize,
}

/// A row on a [`TableLeaf`].
pub(crate) struct StoredRow<'p> {
    pub rowid: i64,
    /// The record, as far as it is on the page, and where it begins there.
    pub payload: &'p [u8],
    start: usize,
    /// The rest of the record is on overflow pages.
    continues: bool,
    cell: usize,
}

impl<'p> TableLeaf<'p> {
    pub fn new(pager: &WritePager, page: &'p [u8], pgno: u32) -> SqliteResult<Self> {
        let usable = pager.usable_size();
        let bound = (usable as usize).min(page.len());
        let page = &page[..bound];
        let header = if pgno == 1 { HEADER_SIZE } else { 0 };
        if header + 8 > bound || page[header] != BtreePageType::TableLeaf as u8 {
            return Err(SqliteError::corrupt(format!(
                "page {pgno}: expected the leaf of a table"
            )));
        }
        let cells = usize::from(read_u16_be(page, header + 3));
        let pointers = header + 8;
        if pointers + 2 * cells > bound {
            return Err(SqliteError::corrupt(format!(
                "page {pgno}: cell pointer array runs past page end"
            )));
        }
        Ok(Self {
            page,
            pgno,
            usable,
            limits: pager.payload_limits(),
            pointers,
            cells,
        })
    }

    /// Where a cell begins, the size of its record, and where the rowid is.
    #[inline(always)]
    fn cell(&self, cell: usize) -> SqliteResult<(u32, usize)> {
        let at = usize::from(read_u16_be(self.page, self.pointers + 2 * cell));
        match self.page.get(at) {
            Some(&size) if size < 0x80 => Ok((u32::from(size), at + 1)),
            Some(_) => {
                let (size, len) = get_payload_size_varint(self.page, at);
                Ok((size, at + len))
            }
            None => Err(self.outside(cell)),
        }
    }

    #[cold]
    fn outside(&self, cell: usize) -> SqliteError {
        SqliteError::corrupt(format!(
            "page {}: table leaf cell {cell} runs past usable page end",
            self.pgno
        ))
    }

    #[inline(always)]
    fn rowid(&self, cell: usize) -> SqliteResult<i64> {
        let (_, at) = self.cell(cell)?;
        Ok(get_varint(self.page, at).0)
    }

    /// The row of a cell; `None` after the last one.
    #[inline(always)]
    pub fn row(&self, cell: usize) -> SqliteResult<Option<StoredRow<'p>>> {
        if cell >= self.cells {
            return Ok(None);
        }
        let (size, at) = self.cell(cell)?;
        let (rowid, len) = get_varint(self.page, at);
        let start = at + len;
        let continues = size > self.limits.max_leaf;
        let local = if continues {
            local_payload_size(
                size,
                self.limits.max_leaf,
                self.limits.min_leaf,
                self.usable,
            )
        } else {
            size as usize
        };
        let Some(payload) = self.page.get(start..start + local) else {
            return Err(self.outside(cell));
        };
        Ok(Some(StoredRow {
            rowid,
            payload,
            start,
            continues,
            cell,
        }))
    }

    /// The first cell from `from` on, and probably close to it, whose rowid is not less than
    /// `rowid`.
    #[inline]
    pub fn seek_near(&self, rowid: i64, from: usize) -> SqliteResult<usize> {
        let (mut low, mut step) = (from, 1);
        while low < self.cells {
            let probe = (low + step - 1).min(self.cells - 1);
            if self.rowid(probe)? >= rowid {
                if probe == low {
                    return Ok(low);
                }
                return self.seek_until(rowid, low, probe);
            }
            low = probe + 1;
            step *= 2;
        }
        Ok(self.cells)
    }

    /// The first cell whose rowid is not less than `rowid`, which is greater than the one of the
    /// cell `from`.
    #[inline]
    pub fn seek_after(&self, rowid: i64, from: usize) -> SqliteResult<usize> {
        // It is exactly this far if there are no gaps between the rowids.
        let distance = rowid.abs_diff(self.rowid(from)?);
        let left = self.cells - from;
        if distance >= left as u64 {
            return self.seek_until(rowid, from + 1, self.cells);
        }
        let probe = from + distance as usize;
        match self.rowid(probe)? == rowid {
            true => Ok(probe),
            false => self.seek_until(rowid, from + 1, probe),
        }
    }

    /// The first cell in a range whose rowid is not less than `rowid`, or its end.
    fn seek_until(&self, rowid: i64, mut low: usize, mut high: usize) -> SqliteResult<usize> {
        while low < high {
            let mid = low + (high - low) / 2;
            if self.rowid(mid)? < rowid {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        Ok(low)
    }
}

/// Where a field is in a record.
#[derive(Clone, Copy, Default)]
pub(crate) struct Field {
    pub serial: u32,
    /// The serial type in the header.
    header: u32,
    header_end: u32,
    pub start: u32,
    pub end: u32,
}

/// The first fields of a record.
pub(crate) struct Fields {
    fields: Vec<Field>,
    found: usize,
    /// Where the serial types begin, and where they end.
    header: usize,
    header_end: usize,
}

impl Fields {
    /// For the first `wanted` fields.
    pub fn new(wanted: usize) -> Self {
        Self {
            fields: vec![Field::default(); wanted],
            found: 0,
            header: 0,
            header_end: 0,
        }
    }

    /// Look them up in `row`. `false` if they are not all on its page.
    #[inline(always)]
    pub fn find(&mut self, row: &StoredRow<'_>) -> bool {
        let payload = row.payload;
        let varint = |at: usize| match payload.get(at) {
            Some(&b) if b < 0x80 => (u32::from(b), 1),
            Some(_) => get_varint32(payload, at),
            None => (0, usize::MAX / 2),
        };
        let (header_end, mut at) = varint(0);
        let header_end = header_end as usize;
        if header_end > payload.len() || at > header_end {
            return false;
        }
        self.header = at;
        self.header_end = header_end;
        let mut start = header_end;
        self.found = 0;
        for field in &mut self.fields {
            if at >= header_end {
                break;
            }
            let (serial, len) = varint(at);
            let end = start.saturating_add(serial_type_length(serial));
            if at + len > header_end || end > payload.len() {
                return false;
            }
            *field = Field {
                serial,
                header: at as u32,
                header_end: (at + len) as u32,
                start: start as u32,
                end: end as u32,
            };
            self.found += 1;
            at += len;
            start = end;
        }
        true
    }

    /// `None` if the record has been stored without this one.
    #[inline(always)]
    pub fn get(&self, field: usize) -> Option<&Field> {
        self.fields[..self.found].get(field)
    }
}

/// The value of a field as it is stored.
enum Body<'v> {
    /// The last bytes of the number, as many as this.
    Number(u64, usize),
    Bytes(&'v [u8]),
}

#[inline(always)]
fn stored_form(value: &SqlValue, schema_format: u32) -> (u64, Body<'_>) {
    match value {
        SqlValue::Null => (0, Body::Number(0, 0)),
        SqlValue::Int(0) if schema_format >= 4 => (8, Body::Number(0, 0)),
        SqlValue::Int(1) if schema_format >= 4 => (9, Body::Number(0, 0)),
        SqlValue::Int(i) => {
            let (serial, len) = int_serial_type(*i);
            (serial, Body::Number(*i as u64, len))
        }
        SqlValue::Real(r) if r.is_nan() => (0, Body::Number(0, 0)),
        SqlValue::Real(r) => (7, Body::Number(r.to_bits(), 8)),
        SqlValue::Text(bytes) => (13 + 2 * bytes.len() as u64, Body::Bytes(bytes)),
        SqlValue::Blob(bytes) => (12 + 2 * bytes.len() as u64, Body::Bytes(bytes)),
    }
}

impl Body<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Number(_, len) => *len,
            Self::Bytes(bytes) => bytes.len(),
        }
    }
}

/// Bytes to put in the place of others.
enum Patch {
    Number {
        at: usize,
        len: usize,
        value: u64,
    },
    /// From [`LeafEdits::bytes`].
    Bytes {
        at: usize,
        start: usize,
        end: usize,
    },
}

/// Changes to rows of a [`TableLeaf`] that have not been made yet.
#[derive(Default)]
pub(crate) struct LeafEdits {
    patches: Vec<Patch>,
    /// Cells of another size than before, in order, and where they are in `bytes`.
    cells: Vec<(usize, usize, usize)>,
    /// Cells for new rows in order.
    added: Vec<Added>,
    bytes: Vec<u8>,
}

struct Added {
    rowid: i64,
    /// The cell it goes before.
    slot: usize,
    /// Where it is in the bytes.
    start: usize,
    end: usize,
}

impl LeafEdits {
    /// Set fields of `row` to UTF-8 values. `changes` has the numbers of fields, in ascending
    /// order, and of their `values`. `false`, with nothing done, if the row has to be written as
    /// a whole.
    #[inline]
    pub fn set(
        &mut self,
        pager: &WritePager,
        row: &StoredRow<'_>,
        fields: &Fields,
        changes: &[(usize, usize)],
        values: &[SqlValue],
    ) -> bool {
        let schema_format = pager.schema_format();
        let (patches, bytes) = (self.patches.len(), self.bytes.len());
        let fits = changes.iter().all(|&(field, value)| {
            let field = fields.get(field);
            field.is_some_and(|f| self.patch(row.start, f, &values[value], schema_format))
        });
        if fits {
            return true;
        }
        self.patches.truncate(patches);
        self.bytes.truncate(bytes);
        self.resize(pager, row, fields, changes, values)
    }

    /// Add a row in front of the one of `slot`, and after those that were added there. `false`,
    /// with nothing done, if it does not fit on a page.
    #[inline]
    pub fn add<'v>(
        &mut self,
        pager: &WritePager,
        slot: usize,
        rowid: i64,
        values: impl Iterator<Item = &'v SqlValue> + Clone,
    ) -> bool {
        let start = self.bytes.len();
        self.bytes.push(0);
        put_varint(rowid as u64, &mut self.bytes);
        let record = self.bytes.len();
        append_record(&mut self.bytes, values, pager.schema_format());
        let size = self.bytes.len() - record;
        if size > pager.payload_limits().max_leaf as usize {
            self.bytes.truncate(start);
            return false;
        }
        if size < 0x80 {
            self.bytes[start] = size as u8;
        } else {
            let mut varint = Vec::with_capacity(9);
            put_varint(size as u64, &mut varint);
            self.bytes.splice(start..=start, varint);
        }
        self.added.push(Added {
            rowid,
            slot,
            start,
            end: self.bytes.len(),
        });
        true
    }

    /// The bytes of the new cells.
    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    /// `false` if the value has another size than the one before.
    #[inline(always)]
    fn patch(&mut self, row: usize, field: &Field, value: &SqlValue, schema_format: u32) -> bool {
        let (serial, body) = stored_form(value, schema_format);
        let (start, end) = (field.start as usize, field.end as usize);
        if body.len() != end - start {
            return false;
        }
        if serial != u64::from(field.serial) {
            // All numbers and short texts have a serial type of one byte.
            if serial >= 0x80 || field.header_end - field.header != 1 {
                return false;
            }
            self.patches.push(Patch::Number {
                at: row + field.header as usize,
                len: 1,
                value: serial,
            });
        }
        match body {
            Body::Number(_, 0) => {}
            Body::Number(value, len) => self.patches.push(Patch::Number {
                at: row + start,
                len,
                value,
            }),
            Body::Bytes(bytes) => {
                let from = self.bytes.len();
                self.bytes.extend_from_slice(bytes);
                self.patches.push(Patch::Bytes {
                    at: row + start,
                    start: from,
                    end: self.bytes.len(),
                });
            }
        }
        true
    }

    /// Make a new cell.
    fn resize(
        &mut self,
        pager: &WritePager,
        row: &StoredRow<'_>,
        fields: &Fields,
        changes: &[(usize, usize)],
        values: &[SqlValue],
    ) -> bool {
        if row.continues {
            return false;
        }
        let schema_format = pager.schema_format();
        let stored = |value: usize| stored_form(&values[value], schema_format);
        let mut header = fields.header_end - fields.header;
        let mut body = row.payload.len() - fields.header_end;
        for &(field, value) in changes {
            let Some(field) = fields.get(field) else {
                return false;
            };
            let (serial, new) = stored(value);
            header = header + varint_size(serial) - (field.header_end - field.header) as usize;
            body = body + new.len() - (field.end - field.start) as usize;
        }
        let mut header_len = header + 1;
        while header + varint_size(header_len as u64) > header_len {
            header_len += 1;
        }
        let size = header_len + body;
        if size > pager.payload_limits().max_leaf as usize {
            return false;
        }

        let start = self.bytes.len();
        let out = &mut self.bytes;
        put_varint(size as u64, out);
        put_varint(row.rowid as u64, out);
        put_varint(header_len as u64, out);
        let mut done = fields.header;
        for &(field, value) in changes {
            let field = &fields.fields[field];
            out.extend_from_slice(&row.payload[done..field.header as usize]);
            put_varint(stored(value).0, out);
            done = field.header_end as usize;
        }
        out.extend_from_slice(&row.payload[done..fields.header_end]);
        let mut done = fields.header_end;
        for &(field, value) in changes {
            let field = &fields.fields[field];
            out.extend_from_slice(&row.payload[done..field.start as usize]);
            match stored(value).1 {
                Body::Number(value, len) => {
                    out.extend_from_slice(&value.to_be_bytes()[8 - len..]);
                }
                Body::Bytes(bytes) => out.extend_from_slice(bytes),
            }
            done = field.end as usize;
        }
        out.extend_from_slice(&row.payload[done..]);
        self.cells.push((row.cell, start, out.len()));
        true
    }

    /// Make the changes to the leaf page `leaf` of the table `root`, to which `path` leads.
    pub fn apply(
        &mut self,
        pager: &mut WritePager,
        root: u32,
        leaf: u32,
        path: &BtreePath,
    ) -> SqliteResult<()> {
        if !self.patches.is_empty() {
            let page = pager.write_page_mut(leaf)?;
            for patch in self.patches.drain(..) {
                match patch {
                    Patch::Number { at, len: 1, value } => page[at] = value as u8,
                    Patch::Number { at, len, value } => {
                        page[at..at + len].copy_from_slice(&value.to_be_bytes()[8 - len..]);
                    }
                    Patch::Bytes { at, start, end } => {
                        page[at..at + end - start].copy_from_slice(&self.bytes[start..end]);
                    }
                }
            }
        }
        let done = match (self.cells.is_empty(), self.added.is_empty()) {
            (_, true) => self.replace_singly(pager, leaf)?,
            (true, false) => self.place_added(pager, leaf)?,
            (false, false) => false,
        };
        if !done {
            self.rewrite(pager, root, leaf, path)?;
        }
        self.cells.clear();
        self.added.clear();
        self.bytes.clear();
        Ok(())
    }

    /// `false`, with nothing done, if there is no room for the new cells.
    fn place_added(&self, pager: &mut WritePager, leaf: u32) -> SqliteResult<bool> {
        let (usable, limits) = (pager.usable_size(), pager.payload_limits());
        let needed = self.added.iter().map(|a| (a.end - a.start).max(4) + 2);
        let needed: usize = needed.sum();
        let page = pager.read_page(leaf)?;
        if free_bytes(page, leaf, usable as usize).is_none_or(|free| free < needed) {
            return Ok(false);
        }
        let page = pager.write_page_mut(leaf)?;
        if !gap_holds(page, leaf, needed) {
            defragment(page, leaf, usable, limits)?;
        }
        let slots: Vec<u16> = self.added.iter().map(|a| a.slot as u16).collect();
        let cells = self.added.iter().map(|a| &self.bytes[a.start..a.end]);
        place_cells(page, leaf, &slots, cells);
        Ok(true)
    }

    /// `false` if some cells have not been replaced.
    fn replace_singly(&self, pager: &mut WritePager, leaf: u32) -> SqliteResult<bool> {
        if self.cells.len() > SINGLE_CELLS {
            return Ok(false);
        }
        let (usable, limits) = (pager.usable_size(), pager.payload_limits());
        for &(cell, start, end) in &self.cells {
            let page = pager.read_page(leaf)?;
            let (at, len, _) = inspect_table_leaf_cell(page, leaf, usable, limits, cell)?;
            let new = &self.bytes[start..end];
            if !try_replace_table_leaf_cell_in_place(pager, leaf, cell, at, len, new)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Write the whole page, or several if the cells no longer fit on one.
    fn rewrite(
        &self,
        pager: &mut WritePager,
        root: u32,
        leaf: u32,
        path: &BtreePath,
    ) -> SqliteResult<()> {
        let (usable, limits) = (pager.usable_size(), pager.payload_limits());
        let page = pager.shared_page(leaf)?;
        let old = TableLeaf::new(pager, &page, leaf)?;
        let mut changed = self.cells.iter().peekable();
        let mut added = self.added.iter().peekable();
        let count = old.cells + self.added.len();
        let mut cells: Vec<&[u8]> = Vec::with_capacity(count);
        let mut rowids = Vec::with_capacity(count);
        for cell in 0..=old.cells {
            while let Some(new) = added.next_if(|a| a.slot == cell) {
                cells.push(&self.bytes[new.start..new.end]);
                rowids.push(new.rowid);
            }
            if cell == old.cells {
                break;
            }
            rowids.push(old.rowid(cell)?);
            cells.push(match changed.next_if(|(changed, ..)| *changed == cell) {
                Some(&(_, start, end)) => &self.bytes[start..end],
                None => {
                    let (at, len, _) = inspect_table_leaf_cell(&page, leaf, usable, limits, cell)?;
                    &page[at..at + len]
                }
            });
        }
        if cells_fit(leaf, true, usable as usize, &cells) {
            return pack_btree_page(pager, leaf, BtreePageType::TableLeaf, 0, &cells);
        }
        table_split_leaf(pager, root, leaf, path, &rowids, &cells, true)?;
        Ok(())
    }
}

/// The greatest rowid that belongs on the leaf page to which `path` leads; `None` for the last
/// page of the table.
pub(crate) fn last_rowid_for(pager: &WritePager, path: &BtreePath) -> SqliteResult<Option<i64>> {
    for &(pgno, slot) in path.iter().rev() {
        let page = pager.read_page(pgno)?;
        let header = if pgno == 1 { HEADER_SIZE } else { 0 };
        let bound = (pager.usable_size() as usize).min(page.len());
        if header + 12 > bound {
            return Err(SqliteError::corrupt(format!(
                "page {pgno}: truncated header"
            )));
        }
        if slot < usize::from(read_u16_be(page, header + 3)) {
            let pointer = header + 12 + 2 * slot;
            let at = match pointer + 2 <= bound {
                true => usize::from(read_u16_be(page, pointer)),
                false => bound,
            };
            if at + 5 > bound {
                return Err(SqliteError::corrupt(format!(
                    "page {pgno}: table interior cell {slot} runs past page end"
                )));
            }
            return Ok(Some(get_varint(page, at + 4).0));
        }
    }
    Ok(None)
}
