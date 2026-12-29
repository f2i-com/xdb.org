//! Adding or deleting many entries of an index at once: they are sorted, and all those of a leaf
//! page are written together.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::ops::Range;

use xdb_core::value::{mem_compare, BuiltinCollation, Collation};
use xdb_core::{SqlValue, TextEncoding};

use crate::access::KeyInfo;
use crate::errors::{SqliteError, SqliteResult};
use crate::format::page::{read_u16_be, read_u32_be};
use crate::format::{
    decode_serial_value, get_payload_size_varint, get_varint32, local_payload_size,
    serial_type_length, BtreePageType, BTREE_MAX_DEPTH, HEADER_SIZE,
};
use crate::write::btree::{
    decode_record_fields, delete_index_leaf_and_next, delete_leaf_cells,
    index_bulk_load_sorted_flat, index_bulk_load_sorted_two_int, index_delete_at,
    index_insert_with_values, index_rebuild_leaf_with_all, read_full_payload, BtreePath,
};
use crate::write::leaf_space::{self, defragment};
use crate::write::pager::WritePager;
use crate::write::record::{encode_two_int_record_stack, put_varint, put_varint_slice};
use crate::write::table_batch::append_record;

/// Entries for one index, or rows of a table without rowids.
pub(super) struct IndexBatch {
    /// Pairs of an integer and a rowid, as long as there are no other entries.
    pairs: Option<Vec<(i64, i64)>>,
    /// Otherwise cells: the size of a record, and the record.
    bytes: Vec<u8>,
    cells: Vec<Cell>,
    /// The columns that [`prefix`] looks at.
    columns: Vec<ColumnOrder>,
    schema_format: u32,
}

#[derive(Clone, Copy)]
struct Cell {
    /// Orders the entries, except for those where it is the same.
    prefix: u128,
    start: usize,
    record: usize,
    end: usize,
}

/// Where an entry is, or where it goes.
struct Place {
    pgno: u32,
    slot: usize,
    path: BtreePath,
    is_there: bool,
    is_leaf: bool,
}

impl IndexBatch {
    /// For an index with the order of `key_info`. If it is a unique one, `key` is the number of
    /// columns for that.
    pub fn new(key_info: &KeyInfo, key: Option<usize>, schema_format: u32) -> Self {
        let columns = key.unwrap_or(key_info.n_all_field);
        Self {
            pairs: key_info.is_two_int_asc().then(Vec::new),
            bytes: Vec::new(),
            cells: Vec::new(),
            columns: (0..columns).map(|i| ColumnOrder::of(key_info, i)).collect(),
            schema_format,
        }
    }

    /// [`Self::new`] for entries that do not end with a rowid.
    pub fn without_rowids(key_info: &KeyInfo, key: Option<usize>, schema_format: u32) -> Self {
        Self {
            pairs: None,
            ..Self::new(key_info, key, schema_format)
        }
    }

    /// Add the entry with `values`, of which the last one is `rowid`. Returns `false` if it would
    /// not be all on one page.
    #[inline]
    pub fn push<'v>(
        &mut self,
        values: impl Iterator<Item = &'v SqlValue> + Clone,
        rowid: i64,
        largest: usize,
    ) -> bool {
        let first = values.clone().next().unwrap_or(&SqlValue::Null);
        if let Some(pairs) = &mut self.pairs {
            if let SqlValue::Int(key) = first {
                pairs.push((*key, rowid));
                return true;
            }
            self.split_pairs();
        }
        self.push_values(values, largest)
    }

    /// [`Self::push`] for an entry that does not end with a rowid.
    #[inline]
    pub fn push_values<'v>(
        &mut self,
        values: impl Iterator<Item = &'v SqlValue> + Clone,
        largest: usize,
    ) -> bool {
        let start = self.bytes.len();
        // Most often this is enough for the size.
        self.bytes.push(0);
        append_record(&mut self.bytes, values.clone(), self.schema_format);
        let len = self.bytes.len() - start - 1;
        if len > largest {
            self.bytes.truncate(start);
            return false;
        }
        let mut size = [0u8; 9];
        let size_len = put_varint_slice(len as u64, &mut size);
        self.bytes[start] = size[0];
        if size_len > 1 {
            let more = size[1..size_len].iter().copied();
            self.bytes.splice(start + 1..start + 1, more);
        }
        self.cells.push(Cell {
            prefix: prefix(&self.columns, values),
            start,
            record: start + size_len,
            end: self.bytes.len(),
        });
        true
    }

    /// Make records of the pairs.
    fn split_pairs(&mut self) {
        let mut record = [0u8; 20];
        for (key, rowid) in self.pairs.take().into_iter().flatten() {
            let len = encode_two_int_record_stack(key, rowid, self.schema_format, &mut record);
            let values = [SqlValue::Int(key), SqlValue::Int(rowid)];
            self.push_record(prefix(&self.columns, values.iter()), &record[..len]);
        }
    }

    fn push_record(&mut self, prefix: u128, record: &[u8]) {
        let start = self.bytes.len();
        put_varint(record.len() as u64, &mut self.bytes);
        let at = self.bytes.len();
        self.bytes.extend_from_slice(record);
        self.cells.push(Cell {
            prefix,
            start,
            record: at,
            end: self.bytes.len(),
        });
    }

    /// The bytes that the entries take in memory.
    pub fn size(&self) -> usize {
        let pairs = self.pairs.as_ref().map_or(0, Vec::len);
        pairs * 16 + self.bytes.len() + self.cells.len() * std::mem::size_of::<Cell>()
    }

    fn cell(&self, i: usize) -> &[u8] {
        let cell = &self.cells[i];
        &self.bytes[cell.start..cell.end]
    }

    fn record(&self, i: usize) -> &[u8] {
        let cell = &self.cells[i];
        &self.bytes[cell.record..cell.end]
    }

    /// Bring the entries into the order of the index, which has to be done before anything else.
    pub fn sort(&mut self, pager: &WritePager, root: u32, key_info: &KeyInfo) -> SqliteResult<()> {
        if let Some(pairs) = &mut self.pairs {
            if !pairs.windows(2).all(|p| p[0] <= p[1]) {
                pairs.sort_unstable();
            }
            if !is_empty(pager, root)? {
                self.split_pairs();
            }
            return Ok(());
        }
        let bytes = &self.bytes;
        let record = |c: &Cell| &bytes[c.record..c.end];
        if !self.cells.is_sorted_by_key(|c| c.prefix) {
            self.cells.sort_by_key(|c| c.prefix);
        }
        let compare = |a: &Cell, b: &Cell| {
            // The records are well formed.
            compare_records(record(a), record(b), key_info, usize::MAX).unwrap_or(Ordering::Equal)
        };
        // Often the rows come in the order of what is left.
        for same in self.cells.chunk_by_mut(|a, b| a.prefix == b.prefix) {
            if !same.is_sorted_by(|a, b| compare(a, b).is_le()) {
                same.sort_unstable_by(compare);
            }
        }
        Ok(())
    }

    /// Would two rows have the same first `key` values with these entries, which are sorted, in
    /// the index?
    pub fn has_duplicates(
        &self,
        pager: &WritePager,
        root: u32,
        key: usize,
        key_info: &KeyInfo,
    ) -> SqliteResult<bool> {
        if let Some(pairs) = &self.pairs {
            return Ok(pairs.windows(2).any(|p| p[0].0 == p[1].0));
        }
        let same = |a: &[u8], b: &[u8]| {
            Ok::<_, SqliteError>(
                compare_records(a, b, key_info, key)?.is_eq() && !starts_with_null(a, key)?,
            )
        };
        for i in 1..self.cells.len() {
            if self.cells[i - 1].prefix == self.cells[i].prefix
                && same(self.record(i - 1), self.record(i))?
            {
                return Ok(true);
            }
        }
        if is_empty(pager, root)? {
            return Ok(false);
        }
        // Only the entries next to a new one can have the same values.
        let mut slots = Vec::new();
        let mut wanted = Wanted::default();
        let mut path = BtreePath::new();
        let mut next = 0;
        while next < self.cells.len() {
            wanted.set(self.record(next))?;
            let place = locate(pager, root, &wanted, &path, key_info)?;
            path = place.path;
            if place.is_there {
                return Ok(true);
            }
            let page = Page::new(pager, place.pgno)?;
            let after = divider(pager, &place.path, Side::After)?;
            let ahead = self.ahead(next, after.as_deref(), usize::MAX, key_info)?;
            self.slots_on(&page, &place, ahead, key_info, &mut wanted, &mut slots)?;
            for (i, &slot) in slots.iter().enumerate() {
                let record = self.record(next + i);
                let (slot, first) = (usize::from(slot), i == 0);
                if first || slots[i - 1] != slots[i] {
                    let before = match slot.checked_sub(1) {
                        Some(before) => Some(page.record(before)?),
                        None => divider(pager, &place.path, Side::Before)?,
                    };
                    if let Some(before) = before {
                        if same(record, &before)? {
                            return Ok(true);
                        }
                    }
                }
                if slots.get(i + 1) != Some(&slots[i]) {
                    let has_same = if slot < page.cells {
                        same(record, &page.record(slot)?)?
                    } else {
                        match &after {
                            Some(after) => same(record, after)?,
                            None => false,
                        }
                    };
                    if has_same {
                        return Ok(true);
                    }
                }
            }
            next += slots.len();
        }
        Ok(false)
    }

    /// The entries from `next` on that belong on the same page as this one, if `after` is what
    /// comes after that page. Those that begin more than `most` bytes later may be left out.
    fn ahead(
        &self,
        next: usize,
        after: Option<&[u8]>,
        most: usize,
        key_info: &KeyInfo,
    ) -> SqliteResult<Range<usize>> {
        let most = self.cells[next].start.saturating_add(most);
        let end = search(next + 1..self.cells.len(), true, |i| {
            let is_ahead = self.cells[i].start <= most
                && match after {
                    Some(after) => {
                        compare_records(self.record(i), after, key_info, usize::MAX)?.is_lt()
                    }
                    None => true,
                };
            Ok(match is_ahead {
                true => Ordering::Greater,
                false => Ordering::Less,
            })
        })?;
        Ok(next..end.unwrap_or_else(|end| end))
    }

    /// Find where the entries `ahead` go on a page, if the first of them goes to `place`. Ends
    /// before one that is there already.
    fn slots_on<'b>(
        &'b self,
        page: &Page<'_>,
        place: &Place,
        ahead: Range<usize>,
        key_info: &KeyInfo,
        wanted: &mut Wanted<'b>,
        slots: &mut Vec<u16>,
    ) -> SqliteResult<()> {
        slots.clear();
        slots.push(place.slot as u16);
        let mut slot = place.slot;
        for i in ahead.skip(1) {
            wanted.set(self.record(i))?;
            // It is often close to the one before.
            match wanted.find_on(page, slot, true, key_info)? {
                Ok(_) => return Ok(()),
                Err(place) => slot = place,
            }
            slots.push(slot as u16);
        }
        Ok(())
    }

    /// Add the entries, which are sorted and not there yet, to the index.
    pub fn insert(
        &self,
        pager: &mut WritePager,
        root: u32,
        key_info: &KeyInfo,
    ) -> SqliteResult<()> {
        if let Some(pairs) = &self.pairs {
            return index_bulk_load_sorted_two_int(pager, root, pairs, self.schema_format);
        }
        if is_empty(pager, root)? {
            let ranges: Vec<(usize, usize)> = self.cells.iter().map(|c| (c.start, c.end)).collect();
            return index_bulk_load_sorted_flat(pager, root, &self.bytes, &ranges);
        }
        let usable = pager.usable_size();
        let mut slots = Vec::new();
        let mut wanted = Wanted::default();
        let mut path = BtreePath::new();
        let mut next = 0;
        while next < self.cells.len() {
            wanted.set(self.record(next))?;
            let place = locate(pager, root, &wanted, &path, key_info)?;
            // There may be other pages after this.
            path = BtreePath::new();
            if place.is_there {
                // An entry without a row was left there.
                let record = self.record(next);
                let values = decode_record_fields(record, key_info)?;
                index_insert_with_values(pager, root, &values, record, key_info, true)?;
                next += 1;
                continue;
            }
            let after = divider(pager, &place.path, Side::After)?;
            let page = Page::new(pager, place.pgno)?;
            // One page more is all that is made at once.
            let ahead = self.ahead(next, after.as_deref(), 2 * usable as usize, key_info)?;
            self.slots_on(&page, &place, ahead, key_info, &mut wanted, &mut slots)?;
            let count = slots.len();
            let cells = (next..next + count).map(|i| self.cell(i));
            let size: usize = cells.clone().map(|cell| cell.len().max(4)).sum();
            let room = leaf_space::free_bytes(page.data, place.pgno, usable as usize);
            if room.is_none_or(|room| size + 2 * count > room) {
                let Place { pgno, path, .. } = &place;
                let cell = |i| self.cell(next + i);
                next += index_rebuild_leaf_with_all(pager, root, *pgno, path, &slots, cell)?;
                continue;
            }
            let limits = pager.payload_limits();
            let buf = pager.write_page_mut(place.pgno)?;
            if !leaf_space::gap_holds(buf, place.pgno, size + 2 * count) {
                defragment(buf, place.pgno, usable, limits)?;
            }
            leaf_space::place_cells(buf, place.pgno, &slots, cells);
            path = place.path;
            next += count;
        }
        Ok(())
    }

    /// Delete the entries, which are sorted, from the index. Those that are not there are left
    /// out.
    pub fn delete(
        &self,
        pager: &mut WritePager,
        root: u32,
        key_info: &KeyInfo,
    ) -> SqliteResult<()> {
        // Pairs are only left if the index is empty.
        let mut slots = Vec::new();
        let mut wanted = Wanted::default();
        let mut next = 0;
        while next < self.cells.len() {
            wanted.set(self.record(next))?;
            let place = locate(pager, root, &wanted, &BtreePath::new(), key_info)?;
            if !place.is_leaf {
                let values = decode_record_fields(self.record(next), key_info)?;
                let Place {
                    pgno, slot, path, ..
                } = place;
                index_delete_at(pager, root, pgno, slot, path, &values, key_info)?;
                next += 1;
                continue;
            }
            let page = Page::new(pager, place.pgno)?;
            next += self.found_on(&page, place.slot, next, key_info, &mut wanted, &mut slots)?;
            if slots.is_empty() {
                continue;
            }
            if slots.len() == page.cells && next < self.cells.len() {
                // Often the entry between this page and the next one has to go, too.
                let is_next = match place.path.last() {
                    Some(&(parent, slot)) => {
                        let parent = Page::new(pager, parent)?;
                        slot < parent.cells
                            && compare_records(
                                self.record(next),
                                &parent.record(slot)?,
                                key_info,
                                usize::MAX,
                            )?
                            .is_eq()
                    }
                    None => false,
                };
                if is_next && delete_index_leaf_and_next(pager, place.pgno, &place.path)? {
                    next += 1;
                    continue;
                }
            }
            delete_leaf_cells(pager, root, place.pgno, &place.path, &slots)?;
        }
        Ok(())
    }

    /// Find the entries from `next` on that are on a leaf page, the first of them not before
    /// `slot`. Returns how many entries cannot be on another page, which is at least one.
    fn found_on<'b>(
        &'b self,
        page: &Page<'_>,
        mut slot: usize,
        next: usize,
        key_info: &KeyInfo,
        wanted: &mut Wanted<'b>,
        slots: &mut Vec<u16>,
    ) -> SqliteResult<usize> {
        slots.clear();
        for i in next..self.cells.len() {
            wanted.set(self.record(i))?;
            // It is often close to the one before.
            slot = match wanted.find_on(page, slot, true, key_info)? {
                Ok(found) => {
                    slots.push(found as u16);
                    found + 1
                }
                Err(place) => place,
            };
            if slot == page.cells {
                // Those after it are not before the end of the page.
                let is_found = slots.last().is_some_and(|&s| usize::from(s) + 1 == slot);
                let done = i - next + usize::from(is_found);
                return Ok(done.max(1));
            }
        }
        Ok(self.cells.len() - next)
    }
}

/// How the values of a column of an index are ordered.
struct ColumnOrder {
    /// How texts are, if [`prefix`] knows that order.
    text: Option<BuiltinCollation>,
    desc: bool,
}

impl ColumnOrder {
    fn of(key_info: &KeyInfo, column: usize) -> Self {
        let collation = key_info.collations.get(column).and_then(Option::as_ref);
        Self {
            text: match collation {
                None => Some(BuiltinCollation::Binary),
                Some(&Collation::Builtin {
                    kind: kind @ BuiltinCollation::Nocase,
                    ..
                }) => Some(kind),
                Some(_) => None,
            },
            desc: key_info.desc.get(column).copied().unwrap_or(false),
        }
    }
}

/// The first bytes of a form of `values` that has the order of the index if its bytes are
/// compared. Ends early with a value that this form does not tell from all others.
#[inline]
fn prefix<'v>(columns: &[ColumnOrder], values: impl Iterator<Item = &'v SqlValue>) -> u128 {
    let mut form = Form::default();
    for (column, value) in columns.iter().zip(values) {
        let start = form.len;
        let is_whole = match value {
            SqlValue::Null => {
                form.push(1);
                true
            }
            SqlValue::Real(r) if r.is_nan() => {
                form.push(1);
                true
            }
            SqlValue::Int(i) => form.push_number(*i as f64),
            SqlValue::Real(r) => form.push_number(*r),
            SqlValue::Text(bytes) => {
                form.push(3);
                match column.text {
                    Some(BuiltinCollation::Nocase) => {
                        // Only the number of bytes counts after a zero.
                        let zero = bytes.iter().take(16).position(|&b| b == 0);
                        let compared = &bytes[..zero.map_or(bytes.len(), |zero| zero + 1)];
                        form.push_bytes(compared, |b| b.to_ascii_lowercase());
                        zero.is_none()
                    }
                    Some(_) => {
                        form.push_plain_bytes(bytes);
                        true
                    }
                    None => false,
                }
            }
            SqlValue::Blob(bytes) => {
                form.push(4);
                form.push_plain_bytes(bytes);
                true
            }
        };
        if column.desc {
            form.bytes[start..form.len]
                .iter_mut()
                .for_each(|b| *b = !*b);
        }
        if !is_whole || form.len == form.bytes.len() {
            break;
        }
    }
    u128::from_be_bytes(form.bytes)
}

#[derive(Default)]
struct Form {
    bytes: [u8; 16],
    len: usize,
}

impl Form {
    #[inline]
    fn push(&mut self, byte: u8) {
        if let Some(next) = self.bytes.get_mut(self.len) {
            *next = byte;
            self.len += 1;
        }
    }

    /// Returns whether no other number has the same bytes.
    #[inline]
    fn push_number(&mut self, number: f64) -> bool {
        self.push(2);
        // Zero may be negative.
        let bits = (number + 0.0).to_bits();
        let ordered = match bits >> 63 {
            0 => bits | 1 << 63,
            _ => !bits,
        };
        let len = (self.bytes.len() - self.len).min(8);
        self.bytes[self.len..self.len + len].copy_from_slice(&ordered.to_be_bytes()[..len]);
        self.len += len;
        number.abs() < (1u64 << 53) as f64
    }

    /// [`Self::push_bytes`] for bytes that have the right order.
    #[inline]
    fn push_plain_bytes(&mut self, mut bytes: &[u8]) {
        // Eight at once, as long as none of them is zero.
        while let (Some((chunk, rest)), Some(to)) = (
            bytes.split_first_chunk::<8>(),
            (self.bytes.get_mut(self.len..)).and_then(|to| to.first_chunk_mut::<8>()),
        ) {
            let n = u64::from_le_bytes(*chunk);
            if n.wrapping_sub(0x0101_0101_0101_0101) & !n & 0x8080_8080_8080_8080 != 0 {
                break;
            }
            *to = *chunk;
            self.len += 8;
            bytes = rest;
        }
        self.push_bytes(bytes, |b| b);
    }

    /// Ends with a byte that is less than any other one would be.
    #[inline]
    fn push_bytes(&mut self, bytes: &[u8], order: impl Fn(u8) -> u8) {
        for &byte in bytes {
            if self.len == self.bytes.len() {
                return;
            }
            self.push(order(byte));
            if byte == 0 {
                self.push(0xff);
            }
        }
        self.push(0);
        self.push(1);
    }
}

/// An index page.
struct Page<'p> {
    pager: &'p WritePager,
    data: &'p [u8],
    pgno: u32,
    is_leaf: bool,
    cells: usize,
    pointers: usize,
}

impl<'p> Page<'p> {
    fn new(pager: &'p WritePager, pgno: u32) -> SqliteResult<Self> {
        let data = pager.read_page(pgno)?;
        let data = &data[..(pager.usable_size() as usize).min(data.len())];
        let header = if pgno == 1 { HEADER_SIZE } else { 0 };
        let damaged = || SqliteError::corrupt(format!("page {pgno}: damaged index page"));
        let kind = data.get(header).copied().and_then(BtreePageType::from_byte);
        let is_leaf = match kind {
            Some(BtreePageType::IndexLeaf) => true,
            Some(BtreePageType::IndexInterior) => false,
            _ => return Err(damaged()),
        };
        let pointers = header + if is_leaf { 8 } else { 12 };
        if pointers > data.len() {
            return Err(damaged());
        }
        let cells = usize::from(read_u16_be(data, header + 3));
        if pointers + 2 * cells > data.len() {
            return Err(damaged());
        }
        Ok(Self {
            pager,
            data,
            pgno,
            is_leaf,
            cells,
            pointers,
        })
    }

    #[cold]
    fn outside(&self, cell: usize) -> SqliteError {
        SqliteError::corrupt(format!(
            "page {}: index cell {cell} runs past page end",
            self.pgno
        ))
    }

    #[inline]
    fn start(&self, cell: usize) -> usize {
        usize::from(read_u16_be(self.data, self.pointers + 2 * cell))
    }

    /// The page before `cell`, or after the last one.
    fn child(&self, cell: usize) -> SqliteResult<u32> {
        let at = match cell < self.cells {
            true => self.start(cell),
            false => self.pointers - 4,
        };
        match at + 4 <= self.data.len() {
            true => Ok(read_u32_be(self.data, at)),
            false => Err(self.outside(cell)),
        }
    }

    #[inline]
    fn record(&self, cell: usize) -> SqliteResult<Cow<'p, [u8]>> {
        let at = self.start(cell) + if self.is_leaf { 0 } else { 4 };
        let (size, start) = match self.data.get(at) {
            Some(&size) if size < 0x80 => (u32::from(size), at + 1),
            Some(_) => {
                let (size, len) = get_payload_size_varint(self.data, at);
                (size, at + len)
            }
            None => return Err(self.outside(cell)),
        };
        let limits = self.pager.payload_limits();
        if size <= limits.max_local {
            return match self.data.get(start..start + size as usize) {
                Some(record) => Ok(Cow::Borrowed(record)),
                None => Err(self.outside(cell)),
            };
        }
        let usable = self.pager.usable_size();
        let local = local_payload_size(size, limits.max_local, limits.min_local, usable);
        if start + local + 4 > self.data.len() {
            return Err(self.outside(cell));
        }
        let overflow = read_u32_be(self.data, start + local);
        let local = &self.data[start..start + local];
        read_full_payload(self.pager, local, size as usize, overflow).map(Cow::Owned)
    }
}

fn is_empty(pager: &WritePager, root: u32) -> SqliteResult<bool> {
    let page = Page::new(pager, root)?;
    Ok(page.is_leaf && page.cells == 0)
}

/// Find where a record is or goes. `before` is the way to the page of a record before it, or empty.
fn locate(
    pager: &WritePager,
    root: u32,
    wanted: &Wanted<'_>,
    before: &BtreePath,
    key_info: &KeyInfo,
) -> SqliteResult<Place> {
    let mut path = BtreePath::new();
    let mut pgno = root;
    // Often it is only one page further.
    if let Some((&(parent, slot), above)) = before.split_last() {
        let page = Page::new(pager, parent)?;
        if let Err(slot) = wanted.find_on(&page, slot, true, key_info)? {
            if slot < page.cells || above.is_empty() {
                path = *before;
                path.replace_last((parent, slot));
                pgno = page.child(slot)?;
            }
        }
    }
    loop {
        if path.len() >= BTREE_MAX_DEPTH {
            return Err(SqliteError::corrupt(format!(
                "b-tree {root} exceeds max depth"
            )));
        }
        let page = Page::new(pager, pgno)?;
        let found = wanted.find_on(&page, 0, false, key_info)?;
        let is_there = found.is_ok();
        let slot = found.unwrap_or_else(|slot| slot);
        if page.is_leaf || is_there {
            return Ok(Place {
                pgno,
                slot,
                path,
                is_there,
                is_leaf: page.is_leaf,
            });
        }
        path.push((pgno, slot));
        pgno = page.child(slot)?;
    }
}

/// Search like `binary_search_by`, but `compare` tells how what is wanted compares to an element.
/// `is_near`: it is probably close to the start.
#[inline]
fn search(
    range: Range<usize>,
    is_near: bool,
    mut compare: impl FnMut(usize) -> SqliteResult<Ordering>,
) -> SqliteResult<Result<usize, usize>> {
    let (mut low, mut high) = (range.start, range.end);
    let mut step = is_near.then_some(1);
    while low < high {
        let probe = match step {
            Some(step) => (low + step - 1).min(high - 1),
            None => low + (high - low) / 2,
        };
        match compare(probe)? {
            Ordering::Equal => return Ok(Ok(probe)),
            Ordering::Less => {
                high = probe;
                step = None;
            }
            Ordering::Greater => {
                low = probe + 1;
                step = step.map(|step| step * 2);
            }
        }
    }
    Ok(Err(low))
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Before,
    After,
}

/// The entry of an interior page right before or after the leaf page that `path` leads to.
fn divider<'p>(
    pager: &'p WritePager,
    path: &BtreePath,
    side: Side,
) -> SqliteResult<Option<Cow<'p, [u8]>>> {
    for &(pgno, slot) in path.iter().rev() {
        let page = Page::new(pager, pgno)?;
        let cell = match side {
            Side::Before => slot.checked_sub(1),
            Side::After => Some(slot).filter(|&slot| slot < page.cells),
        };
        if let Some(cell) = cell {
            return page.record(cell).map(Some);
        }
    }
    Ok(None)
}

/// The serial type and the bytes of a field.
type Field<'r> = (u32, &'r [u8]);

/// The fields of a record.
struct Fields<'r> {
    record: &'r [u8],
    header: usize,
    end: usize,
    body: usize,
}

impl<'r> Fields<'r> {
    #[inline]
    fn new(record: &'r [u8]) -> SqliteResult<Self> {
        let (end, header) = match record.first() {
            Some(&end) if end < 0x80 => (usize::from(end), 1),
            Some(_) => {
                let (end, len) = get_varint32(record, 0);
                (end as usize, len)
            }
            None => (0, 0),
        };
        if end < header || end > record.len() {
            return Err(damaged_record());
        }
        Ok(Self {
            record,
            header,
            end,
            body: end,
        })
    }

    #[inline(always)]
    fn next(&mut self) -> SqliteResult<Option<Field<'r>>> {
        if self.header >= self.end {
            return Ok(None);
        }
        let first = self.record[self.header];
        let (serial, len) = match first < 0x80 {
            true => (u32::from(first), 1),
            false => get_varint32(self.record, self.header),
        };
        self.header += len;
        let end = self.body.checked_add(serial_type_length(serial));
        let bytes = end.and_then(|end| self.record.get(self.body..end));
        let bytes = bytes.ok_or_else(damaged_record)?;
        self.body += bytes.len();
        Ok(Some((serial, bytes)))
    }
}

#[cold]
fn damaged_record() -> SqliteError {
    SqliteError::corrupt("damaged index record")
}

#[inline(always)]
fn integer((serial, bytes): Field<'_>) -> Option<i64> {
    match (serial, bytes) {
        (8, _) => Some(0),
        (9, _) => Some(1),
        (1, &[a]) => Some(i64::from(a as i8)),
        (2, &[a, b]) => Some(i64::from(i16::from_be_bytes([a, b]))),
        (3, &[a, b, c]) => Some(i64::from(i32::from_be_bytes([a, b, c, 0]) >> 8)),
        (4, &[a, b, c, d]) => Some(i64::from(i32::from_be_bytes([a, b, c, d]))),
        (5, &[a, b, c, d, e, f]) => Some(i64::from_be_bytes([a, b, c, d, e, f, 0, 0]) >> 16),
        (6, bytes) => Some(i64::from_be_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}

/// Compare the first `fields` fields of two records of an index.
#[inline]
fn compare_records(
    a: &[u8],
    b: &[u8],
    key_info: &KeyInfo,
    fields: usize,
) -> SqliteResult<Ordering> {
    let (mut a, mut b) = (Fields::new(a)?, Fields::new(b)?);
    for i in 0..fields.min(key_info.n_all_field) {
        let order = match (a.next()?, b.next()?) {
            (Some(a), Some(b)) => compare_fields(a, integer(a), b, key_info, i),
            (a, b) => return Ok(a.is_some().cmp(&b.is_some())),
        };
        if order.is_ne() {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

/// Compare field number `i` of two records, of which the first may be an integer.
#[inline(always)]
fn compare_fields(
    a: Field<'_>,
    a_integer: Option<i64>,
    b: Field<'_>,
    key_info: &KeyInfo,
    i: usize,
) -> Ordering {
    let order = match (a_integer, integer(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => {
            let collation = key_info.collations.get(i).and_then(Option::as_ref);
            let is_text = |serial: u32| serial >= 13 && serial & 1 == 1;
            match (is_text(a.0) && is_text(b.0), collation) {
                (true, None) => a.1.cmp(b.1),
                (true, Some(collation)) => collation.compare_utf8(a.1, b.1),
                (false, _) => {
                    let a = decode_serial_value(a.1, a.0, TextEncoding::Utf8);
                    let b = decode_serial_value(b.1, b.0, TextEncoding::Utf8);
                    mem_compare(&a, &b, collation)
                }
            }
        }
    };
    match key_info.desc.get(i) {
        Some(true) => order.reverse(),
        _ => order,
    }
}

/// A record to compare with several others.
#[derive(Default)]
struct Wanted<'r> {
    fields: Vec<(Field<'r>, Option<i64>)>,
}

impl<'r> Wanted<'r> {
    /// Take this record from now on.
    #[inline]
    fn set(&mut self, record: &'r [u8]) -> SqliteResult<()> {
        self.fields.clear();
        let mut fields = Fields::new(record)?;
        while let Some(field) = fields.next()? {
            self.fields.push((field, integer(field)));
        }
        Ok(())
    }

    /// [`search`] for this record among those of a page from number `from` on.
    #[inline]
    fn find_on(
        &self,
        page: &Page<'_>,
        from: usize,
        is_near: bool,
        key_info: &KeyInfo,
    ) -> SqliteResult<Result<usize, usize>> {
        search(from..page.cells, is_near, |i| {
            self.compare(&page.record(i)?, key_info)
        })
    }

    /// [`compare_records`] of this one and `other`.
    #[inline]
    fn compare(&self, other: &[u8], key_info: &KeyInfo) -> SqliteResult<Ordering> {
        let mut other = Fields::new(other)?;
        let mut fields = self.fields.iter();
        for i in 0..key_info.n_all_field {
            let order = match (fields.next(), other.next()?) {
                (Some(&(a, integer)), Some(b)) => compare_fields(a, integer, b, key_info, i),
                (a, b) => return Ok(a.is_some().cmp(&b.is_some())),
            };
            if order.is_ne() {
                return Ok(order);
            }
        }
        Ok(Ordering::Equal)
    }
}

/// Is one of the first `fields` fields `NULL`?
fn starts_with_null(record: &[u8], fields: usize) -> SqliteResult<bool> {
    let mut all = Fields::new(record)?;
    for _ in 0..fields {
        match all.next()? {
            Some((0, _)) => return Ok(true),
            Some(_) => {}
            None => break,
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_have_the_order_of_the_records() {
        let mut seed = 11u64;
        let mut random = move |n: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040);
            (seed >> 33) as usize % n
        };
        let numbers = [
            0,
            1,
            -1,
            255,
            1 << 40,
            (1 << 53) - 1,
            1 << 53,
            (1 << 53) + 1,
            i64::MAX,
            i64::MAX - 1,
            i64::MIN,
        ];
        let collation = |kind| Collation::builtin(kind, TextEncoding::Utf8);
        let collations = [
            None,
            Some(collation(BuiltinCollation::Nocase)),
            Some(collation(BuiltinCollation::Rtrim)),
        ];
        let mut told_apart = 0;
        for _ in 0..200 {
            let key_info = KeyInfo {
                encoding: TextEncoding::Utf8,
                n_key_field: 3,
                n_all_field: 3,
                collations: (0..3).map(|_| collations[random(3)].clone()).collect(),
                desc: (0..3).map(|_| random(3) == 0).collect(),
            };
            let columns: Vec<_> = (0..3).map(|i| ColumnOrder::of(&key_info, i)).collect();
            let rows: Vec<_> = (0..60)
                .map(|_| {
                    let row: Vec<SqlValue> = (0..3)
                        .map(|_| {
                            let most = random(20) + 1;
                            let len = random(most);
                            let letters = b"aAb \0\xff";
                            let bytes = (0..len).map(|_| letters[random(4 + len % 3)]).collect();
                            match random(6) {
                                0 => SqlValue::Null,
                                1 => SqlValue::Int(numbers[random(numbers.len())]),
                                2 => SqlValue::Int(random(5) as i64),
                                3 => SqlValue::Real(random(9) as f64 / 2.0 - 1.0),
                                4 => SqlValue::Blob(bytes),
                                _ => SqlValue::Text(bytes),
                            }
                        })
                        .collect();
                    let mut record = Vec::new();
                    append_record(&mut record, row.iter(), 4);
                    (prefix(&columns, row.iter()), record)
                })
                .collect();
            for (a, a_record) in &rows {
                let mut wanted = Wanted::default();
                wanted.set(a_record).unwrap();
                for (b, b_record) in &rows {
                    let order = compare_records(a_record, b_record, &key_info, 3).unwrap();
                    assert_eq!(wanted.compare(b_record, &key_info).unwrap(), order);
                    if a != b {
                        assert_eq!(a.cmp(b), order, "{a_record:?} {b_record:?} {key_info:?}");
                        told_apart += 1;
                    }
                }
            }
        }
        assert!(told_apart > 500_000, "{told_apart}");
    }
}
