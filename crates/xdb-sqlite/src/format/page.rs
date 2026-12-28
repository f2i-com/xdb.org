//! B-tree page decoding (`fileformat2 §1.6`; `btree.c:1193-2248`).

use std::cmp::Ordering;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};

use super::db_header::DatabaseInfo;
use super::varint::{get_payload_size_varint, get_varint};
use crate::errors::{SqliteError, SqliteResult};

/// The four legal B-tree page flag bytes (`btreeInt.h PTF_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum BtreePageType {
    IndexInterior = 0x02,
    TableInterior = 0x05,
    IndexLeaf = 0x0a,
    TableLeaf = 0x0d,
}

impl BtreePageType {
    #[inline]
    pub fn from_byte(flag: u8) -> Option<Self> {
        match flag {
            0x02 => Some(BtreePageType::IndexInterior),
            0x05 => Some(BtreePageType::TableInterior),
            0x0a => Some(BtreePageType::IndexLeaf),
            0x0d => Some(BtreePageType::TableLeaf),
            _ => None,
        }
    }

    #[inline]
    pub const fn is_leaf(self) -> bool {
        (self as u8) >= 0x0a
    }

    #[inline]
    pub const fn is_table(self) -> bool {
        ((self as u8) & 0x01) != 0
    }
}

/// Parsed cell header (`btreeInt.h CellInfo`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CellInfo {
    /// Byte offset of the cell within the page buffer.
    pub pc: usize,
    /// Left child page number (interior cells), else `0`.
    pub child: u32,
    /// Table cells: signed 64-bit rowid. Index cells: payload size.
    pub key: i64,
    /// Total payload bytes (local + overflow); `0` for table interior cells.
    pub payload_size: u32,
    /// Byte offset of the first payload byte in the page buffer.
    pub payload_offset: usize,
    /// Local payload bytes stored on this page.
    pub local_size: usize,
    /// First overflow page (`0` when local or pointer out of buffer).
    pub overflow_page: u32,
    /// Bytes the cell occupies in the cell content area (min 4).
    pub cell_size: usize,
}

/// Bytes of a `payload_size`-byte payload stored locally (`btreePayloadToLocal:1238`).
#[inline]
pub const fn local_payload_size(
    payload_size: u32,
    max_local: u32,
    min_local: u32,
    usable_size: u32,
) -> usize {
    if payload_size <= max_local {
        return payload_size as usize;
    }
    let surplus = min_local + ((payload_size - min_local) % (usable_size - 4));
    if surplus <= max_local {
        surplus as usize
    } else {
        min_local as usize
    }
}

/// Number of overflow pages required by a payload.
#[inline]
pub const fn overflow_page_count(payload_size: u32, local_size: usize, usable_size: u32) -> u32 {
    let local = local_size as u32;
    if payload_size <= local {
        return 0;
    }
    let ovfl_data = usable_size - 4;
    (payload_size - local).div_ceil(ovfl_data)
}

#[inline]
pub fn read_u16_be(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}

#[inline]
pub fn read_u32_be(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Where [`BtreePage::search_rowid`] ended.
pub(crate) struct RowidPlace {
    /// The last cell looked at.
    pub cell: usize,
    /// How its rowid compares with the one searched for.
    pub order: Ordering,
    /// The first cell whose rowid is not less.
    pub not_before: usize,
}

/// Where a rowid is below an interior page.
pub(crate) struct WayDown {
    /// The first cell whose rowid is not less.
    pub place: usize,
    /// Is it the same?
    pub is_there: bool,
    /// The page to go to.
    pub child: u32,
    /// The largest rowid that can be on the page before that.
    pub below: i64,
}

/// After this many searches of an interior page its rowids are worth decoding all at once.
const SEARCHES_BEFORE_KEYS: u32 = 8;

/// The rowids on an interior page of a table that is searched often.
#[derive(Debug, Default)]
struct DecodedKeys {
    searches: AtomicU32,
    /// `None` if they cannot be read.
    keys: OnceLock<Option<SortedKeys>>,
}

impl Clone for DecodedKeys {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Immutable parsed view over one SQLite B-tree page.
#[derive(Debug, Clone)]
pub struct BtreePage {
    pub pgno: u32,
    pub data: Arc<[u8]>,
    pub page_size: usize,
    pub mask_page: usize,
    pub hdr_offset: usize,
    pub page_type: BtreePageType,
    pub is_leaf: bool,
    pub is_table: bool,
    pub child_ptr_size: usize,
    pub n_cell: usize,
    pub cell_ptr_offset: usize,
    pub content_start_raw: u16,
    pub first_freeblock: u16,
    pub fragmented_bytes: u8,
    pub right_child: u32,
    pub max_local: u32,
    pub min_local: u32,
    pub usable_size: usize,
    pub cell_first: usize,
    pub cell_last: usize,
    decoded: DecodedKeys,
}

/// The rowids of all cells of a page, of which there is at least one.
#[derive(Debug)]
struct SortedKeys {
    keys: Box<[i64]>,
    /// The page below for each cell.
    children: Box<[u32]>,
    /// How many cells there are for a distance of one.
    cells_per_key: f64,
}

impl SortedKeys {
    fn new(keys: Box<[i64]>, children: Box<[u32]>) -> Option<Self> {
        let (first, last) = (*keys.first()?, *keys.last()?);
        let distance = last.saturating_sub(first).max(1);
        Some(Self {
            cells_per_key: (keys.len() - 1) as f64 / distance as f64,
            keys,
            children,
        })
    }

    /// The first cell whose rowid is not less than `rowid`, and whether it is the same.
    #[inline]
    fn first_not_before(&self, rowid: i64) -> (usize, bool) {
        let keys = &*self.keys;
        // Rowids are mostly spaced evenly.
        let distance = rowid.saturating_sub(keys[0]) as f64;
        let mut at = ((distance * self.cells_per_key) as usize).min(keys.len() - 1);
        for _ in 0..4 {
            if keys[at] < rowid {
                at += 1;
                match keys.get(at) {
                    Some(&key) if key < rowid => {}
                    key => return (at, key == Some(&rowid)),
                }
            } else if at == 0 || keys[at - 1] < rowid {
                return (at, keys[at] == rowid);
            } else {
                at -= 1;
            }
        }
        let at = keys.partition_point(|&key| key < rowid);
        (at, keys.get(at) == Some(&rowid))
    }
}

/// Pages with more cells than that have small ones.
const MOST_CELLS_KNOWN: usize = 1024;

/// How a binary search in a number of cells goes, by where it ends. For each cell, how many cells
/// it looks at to find that one. Then for each place between them, from the one before the first
/// cell on, twice that number, plus one if the last cell looked at was the one before the place.
type Searches = Box<[u8]>;

static SEARCHES: [OnceLock<Searches>; MOST_CELLS_KNOWN] =
    [const { OnceLock::new() }; MOST_CELLS_KNOWN];

fn searches(n_cell: usize) -> Searches {
    let place = |not_before, is_there| walk_search(n_cell, not_before, is_there);
    let there = (0..n_cell).map(|cell| place(cell, true).1 as u8);
    let between = (0..=n_cell).map(|cell| {
        let (place, looks) = place(cell, false);
        looks as u8 * 2 + u8::from(place.order.is_lt())
    });
    there.chain(between).collect()
}

/// Where a binary search in `n_cell` cells ends, and how many of them it looks at. `not_before` is
/// the first cell whose rowid is not less than the one searched for.
fn walk_search(n_cell: usize, not_before: usize, is_there: bool) -> (RowidPlace, u64) {
    let (mut from, mut size) = (0, n_cell);
    let mut looks = 0;
    loop {
        let half = (size - 1) / 2;
        let cell = from + half;
        looks += 1;
        let is_before = cell < not_before;
        from = if is_before { cell + 1 } else { from };
        size = if is_before { size - half - 1 } else { half };
        let is_found = is_there && cell == not_before;
        if is_found || size == 0 {
            let order = match (is_found, is_before) {
                (true, _) => Ordering::Equal,
                (_, true) => Ordering::Less,
                _ => Ordering::Greater,
            };
            let place = RowidPlace {
                cell,
                order,
                not_before,
            };
            return (place, looks);
        }
    }
}

/// [`walk_search`] without walking.
#[inline]
fn end_of_search(n_cell: usize, not_before: usize, is_there: bool) -> (RowidPlace, u64) {
    let Some(known) = SEARCHES.get(n_cell) else {
        return walk_search(n_cell, not_before, is_there);
    };
    let known = known.get_or_init(|| searches(n_cell));
    if is_there {
        let place = RowidPlace {
            cell: not_before,
            order: Ordering::Equal,
            not_before,
        };
        return (place, u64::from(known[not_before]));
    }
    let end = known[n_cell + not_before];
    let (cell, order) = match end % 2 {
        1 => (not_before - 1, Ordering::Less),
        _ => (not_before, Ordering::Greater),
    };
    let place = RowidPlace {
        cell,
        order,
        not_before,
    };
    (place, u64::from(end / 2))
}

impl BtreePage {
    pub fn parse(pgno: u32, data: Arc<[u8]>, db: &DatabaseInfo) -> SqliteResult<Self> {
        let page_size = data.len();
        let hdr = if pgno == 1 { 100usize } else { 0usize };
        if hdr + 8 > page_size {
            return Err(SqliteError::corrupt(format!(
                "page {pgno}: page buffer too short ({page_size} bytes)"
            )));
        }
        let mask_page = page_size - 1;
        let flag = data[hdr];
        let Some(page_type) = BtreePageType::from_byte(flag) else {
            return Err(SqliteError::corrupt(format!(
                "page {pgno}: invalid b-tree page type 0x{flag:02x}"
            )));
        };
        let is_leaf = page_type.is_leaf();
        let is_table = page_type.is_table();
        let child_ptr_size = if is_leaf { 0 } else { 4 };
        if hdr + 8 + child_ptr_size > page_size {
            return Err(SqliteError::corrupt(format!(
                "page {pgno}: interior header runs past page end"
            )));
        }
        let (max_local, min_local) = if is_table && is_leaf {
            (db.limits.max_leaf, db.limits.min_leaf)
        } else {
            (db.limits.max_local, db.limits.min_local)
        };
        let usable_size = db.usable_size as usize;
        let n_cell = usize::from(read_u16_be(&data, hdr + 3));
        if n_cell > db.max_cells_per_page as usize {
            return Err(SqliteError::corrupt(format!(
                "page {pgno}: {n_cell} cells exceed the maximum {}",
                db.max_cells_per_page
            )));
        }
        let first_freeblock = read_u16_be(&data, hdr + 1);
        let content_start_raw = read_u16_be(&data, hdr + 5);
        let fragmented_bytes = data[hdr + 7];
        let right_child = if is_leaf {
            0
        } else {
            read_u32_be(&data, hdr + 8)
        };
        let cell_ptr_offset = hdr + 8 + child_ptr_size;
        let cell_first = cell_ptr_offset + 2 * n_cell;
        if cell_first > usable_size {
            return Err(SqliteError::corrupt(format!(
                "page {pgno}: cell pointer array runs past usable page end"
            )));
        }
        let cell_last = usable_size - 4 - usize::from(!is_leaf);
        Ok(Self {
            pgno,
            data,
            page_size,
            mask_page,
            hdr_offset: hdr,
            page_type,
            is_leaf,
            is_table,
            child_ptr_size,
            n_cell,
            cell_ptr_offset,
            content_start_raw,
            first_freeblock,
            fragmented_bytes,
            right_child,
            max_local,
            min_local,
            usable_size,
            cell_first,
            cell_last,
            decoded: DecodedKeys::default(),
        })
    }

    #[inline]
    pub fn content_start(&self) -> usize {
        if self.content_start_raw == 0 {
            65536
        } else {
            usize::from(self.content_start_raw)
        }
    }

    /// `findCell` (`btree.c:1193`): offset of cell `i`, masked with `page_size - 1`.
    #[inline]
    pub fn cell_offset(&self, i: usize) -> usize {
        usize::from(read_u16_be(&self.data, self.cell_ptr_offset + 2 * i)) & self.mask_page
    }

    /// Unmasked cell offset strictly checked against `cell_first..=cell_last` (`btreeCellSizeCheck`).
    pub fn checked_cell_offset(&self, i: usize) -> SqliteResult<usize> {
        let pc = usize::from(read_u16_be(&self.data, self.cell_ptr_offset + 2 * i));
        if pc < self.cell_first || pc > self.cell_last {
            return Err(SqliteError::corrupt(format!(
                "page {}: cell {i} offset {pc} outside {}..={}",
                self.pgno, self.cell_first, self.cell_last
            )));
        }
        Ok(pc)
    }

    /// Child page number at position `i` of an interior page (`right_child` when `i >= n_cell`).
    pub fn child_at(&self, i: usize) -> SqliteResult<u32> {
        if i >= self.n_cell {
            return Ok(self.right_child);
        }
        let pc = self.cell_offset(i);
        if pc + 4 > self.usable_size {
            return Err(self.past_buffer(i));
        }
        Ok(read_u32_be(&self.data, pc))
    }

    /// Parse cell `i` exactly as SQLite's `xParseCell` does (using masked `cell_offset`).
    pub fn parse_cell(&self, i: usize) -> SqliteResult<CellInfo> {
        self.parse_at(self.cell_offset(i), i)
    }

    /// The payload of cell `i` of a leaf of an index, if it is small. `None` if it takes
    /// [`Self::parse_cell`] to find it.
    #[inline]
    pub(crate) fn small_entry(&self, i: usize) -> Option<&[u8]> {
        if !self.is_leaf || self.is_table {
            return None;
        }
        let page: &[u8] = self.data.get(..self.usable_size)?;
        let (&size, rest) = page.get(self.cell_offset(i)..)?.split_first()?;
        if size >= 0x80 || u32::from(size) > self.max_local {
            return None;
        }
        rest.get(..usize::from(size))
    }

    /// Parse cell `i` with strict `btreeCellSizeCheck` bounds (for `dbstat` / `page_stats`).
    pub fn check_cell(&self, i: usize) -> SqliteResult<CellInfo> {
        let pc = self.checked_cell_offset(i)?;
        let cell = self.parse_at(pc, i)?;
        if pc + cell.cell_size > self.usable_size {
            return Err(SqliteError::corrupt(format!(
                "page {}: cell {i} extends past the end of the usable area",
                self.pgno
            )));
        }
        Ok(cell)
    }

    fn parse_at(&self, pc: usize, i: usize) -> SqliteResult<CellInfo> {
        let data = &self.data;
        let end = self.usable_size;
        let mut out = CellInfo {
            pc,
            ..CellInfo::default()
        };
        if self.is_table {
            if !self.is_leaf {
                if pc + 4 > end {
                    return Err(self.past_buffer(i));
                }
                out.child = read_u32_be(data, pc);
                let (key, len) = get_varint(data, pc + 4);
                if pc + 4 + len > end {
                    return Err(self.past_buffer(i));
                }
                out.key = key;
                out.payload_offset = pc + 4 + len;
                out.cell_size = 4 + len;
                return Ok(out);
            }
            let (n, n_len) = if pc < end && data[pc] < 0x80 {
                (u32::from(data[pc]), 1usize)
            } else {
                get_payload_size_varint(data, pc)
            };
            let p0 = pc + n_len;
            let (key, k_len) = if p0 < end && data[p0] < 0x80 {
                (i64::from(data[p0]), 1usize)
            } else {
                get_varint(data, p0)
            };
            let p = p0 + k_len;
            if p > end {
                return Err(self.past_buffer(i));
            }
            out.key = key;
            out.payload_size = n;
            out.payload_offset = p;
        } else {
            let p0 = pc + self.child_ptr_size;
            if self.child_ptr_size != 0 {
                if p0 > end {
                    return Err(self.past_buffer(i));
                }
                out.child = read_u32_be(data, pc);
            }
            let (n, n_len) = get_payload_size_varint(data, p0);
            if p0 + n_len > end {
                return Err(self.past_buffer(i));
            }
            out.key = i64::from(n);
            out.payload_size = n;
            out.payload_offset = p0 + n_len;
        }

        let n = out.payload_size;
        if n <= self.max_local {
            out.local_size = n as usize;
            out.overflow_page = 0;
            let size = (out.payload_offset - pc) + (n as usize);
            out.cell_size = size.max(4);
        } else {
            let local = local_payload_size(n, self.max_local, self.min_local, self.usable_size as u32);
            out.local_size = local;
            out.cell_size = (out.payload_offset - pc) + local + 4;
            let ptr = out.payload_offset + local;
            out.overflow_page = if ptr + 4 <= end {
                read_u32_be(data, ptr)
            } else {
                0
            };
        }
        Ok(out)
    }

    /// Rowid of cell `i` of a table page (`sqlite3BtreeTableMoveto:5922`).
    #[inline]
    pub fn rowid_at(&self, i: usize) -> SqliteResult<i64> {
        self.short_rowid_at(i).map_or_else(|| self.any_rowid_at(i), Ok)
    }

    /// [`Self::rowid_at`] for rowids of up to four bytes well inside the page.
    #[inline]
    fn short_rowid_at(&self, i: usize) -> Option<i64> {
        let page: &[u8] = &self.data[..self.usable_size];
        let cell = self.cell_offset(i);
        let mut b: &[u8; 7] = page.get(cell..)?.first_chunk()?;
        if self.is_leaf {
            // The size of the payload is passed over.
            let size = match b {
                [0..0x80, ..] => 1,
                [_, 0..0x80, ..] => 2,
                [_, _, 0..0x80, ..] => 3,
                _ => return None,
            };
            b = page.get(cell + size..)?.first_chunk()?;
        } else {
            b = page.get(cell + 4..)?.first_chunk()?;
        }
        let bits = |b: u8| i64::from(b & 0x7f);
        match *b {
            [x @ 0..0x80, ..] => Some(i64::from(x)),
            [x, y @ 0..0x80, ..] => Some(bits(x) << 7 | i64::from(y)),
            [x, y, z @ 0..0x80, ..] => Some(bits(x) << 14 | bits(y) << 7 | i64::from(z)),
            [x, y, z, w @ 0..0x80, ..] => {
                Some(bits(x) << 21 | bits(y) << 14 | bits(z) << 7 | i64::from(w))
            }
            _ => None,
        }
    }

    fn any_rowid_at(&self, i: usize) -> SqliteResult<i64> {
        let data = &self.data;
        let end = self.usable_size;
        let mut p = if self.is_leaf {
            let mut pos = self.cell_offset(i);
            let mut steps = 0usize;
            // The size of the payload is passed over.
            loop {
                if pos >= end {
                    return Err(SqliteError::corrupt(format!(
                        "page {}: cell {i} payload size runs to the end of the page",
                        self.pgno
                    )));
                }
                let b = data[pos];
                pos += 1;
                steps += 1;
                if b < 0x80 || steps >= 9 {
                    break;
                }
            }
            pos
        } else {
            self.cell_offset(i) + 4
        };
        let (val, len) = get_varint(data, p);
        p += len;
        if p > end {
            return Err(self.past_buffer(i));
        }
        Ok(val)
    }

    /// Search for `rowid` among the cells of a table page, which has at least one. Adds the number
    /// of cells that a binary search looks at to `looks`. `below` is the largest rowid that can
    /// be on the page before.
    #[inline]
    pub(crate) fn search_rowid(
        &self,
        rowid: i64,
        below: Option<i64>,
        looks: &mut u64,
    ) -> SqliteResult<RowidPlace> {
        let keys = if self.is_leaf { None } else { self.decoded_keys() };
        let (not_before, is_there) = match keys {
            Some(keys) => keys.first_not_before(rowid),
            None => match self.guess_cell(rowid, below) {
                Some(cell) if self.short_rowid_at(cell) == Some(rowid) => (cell, true),
                _ => self.first_not_before(rowid)?,
            },
        };
        let (place, n) = end_of_search(self.n_cell, not_before, is_there);
        *looks += n;
        Ok(place)
    }

    /// The cell with `rowid` if there are no gaps between the rowids after `below`, the largest
    /// that can be on the page before.
    #[inline]
    fn guess_cell(&self, rowid: i64, below: Option<i64>) -> Option<usize> {
        let cell = usize::try_from(rowid.checked_sub(below?)? - 1).ok()?;
        (cell < self.n_cell).then_some(cell)
    }

    /// [`Self::search_rowid`] and [`Self::parse_cell`] at once, for a small row of a leaf that is
    /// where it is without gaps between the rowids. `None` if it is not found that way.
    #[inline]
    pub(crate) fn find_row(
        &self,
        rowid: i64,
        below: Option<i64>,
        looks: &mut u64,
    ) -> Option<(usize, CellInfo)> {
        let i = self.guess_cell(rowid, below)?;
        let pc = self.cell_offset(i);
        let page: &[u8] = self.data.get(..self.usable_size)?;
        let bits = |b: u8| u32::from(b & 0x7f);
        let (size, size_len) = match *page.get(pc..)?.first_chunk::<2>()? {
            [x @ 0..0x80, _] => (u32::from(x), 1),
            [x, y @ 0..0x80] => (bits(x) << 7 | u32::from(y), 2),
            _ => return None,
        };
        let (key, key_len) = match *page.get(pc + size_len..)?.first_chunk::<4>()? {
            [x @ 0..0x80, ..] => (u32::from(x), 1),
            [x, y @ 0..0x80, ..] => (bits(x) << 7 | u32::from(y), 2),
            [x, y, z @ 0..0x80, ..] => (bits(x) << 14 | bits(y) << 7 | u32::from(z), 3),
            [x, y, z, w @ 0..0x80] => (
                bits(x) << 21 | bits(y) << 14 | bits(z) << 7 | u32::from(w),
                4,
            ),
            _ => return None,
        };
        if i64::from(key) != rowid || size > self.max_local {
            return None;
        }
        *looks += end_of_search(self.n_cell, i, true).1;
        let start = size_len + key_len;
        let info = CellInfo {
            pc,
            key: rowid,
            payload_size: size,
            payload_offset: pc + start,
            local_size: size as usize,
            cell_size: (start + size as usize).max(4),
            ..CellInfo::default()
        };
        Some((i, info))
    }

    /// The rowids of all cells of an interior page of a table, if it is searched often.
    #[inline]
    fn decoded_keys(&self) -> Option<&SortedKeys> {
        match self.decoded.keys.get() {
            Some(keys) => keys.as_ref(),
            None => self.decode_keys(),
        }
    }

    /// Search for `rowid` among the cells of an interior page of a table, if it is searched often.
    /// `None` also if `rowid` comes before or after what is known to be below this page.
    #[inline]
    pub(crate) fn way_down(&self, rowid: i64) -> Option<WayDown> {
        let sorted = self.decoded.keys.get()?.as_ref()?;
        let (place, is_there) = sorted.first_not_before(rowid);
        let below = *sorted.keys.get(place.checked_sub(1)?)?;
        let child = *sorted.children.get(place)?;
        Some(WayDown {
            place,
            is_there,
            child,
            below,
        })
    }

    /// How many cells a binary search looks at that ends at `not_before`.
    #[inline]
    pub(crate) fn looks_to(&self, not_before: usize, is_there: bool) -> u64 {
        end_of_search(self.n_cell, not_before, is_there).1
    }

    /// [`Self::child_at`] for an interior page of a table.
    #[inline]
    pub(crate) fn child_of(&self, i: usize) -> SqliteResult<u32> {
        match self.decoded.keys.get() {
            Some(Some(sorted)) if i < sorted.children.len() => Ok(sorted.children[i]),
            _ => self.child_at(i),
        }
    }

    /// [`Self::rowid_at`] for an interior page.
    #[inline]
    pub(crate) fn key_at(&self, i: usize) -> SqliteResult<i64> {
        match self.decoded.keys.get() {
            Some(Some(sorted)) if i < sorted.keys.len() => Ok(sorted.keys[i]),
            _ => self.rowid_at(i),
        }
    }

    #[cold]
    fn decode_keys(&self) -> Option<&SortedKeys> {
        let searches = self.decoded.searches.fetch_add(1, AtomicOrdering::Relaxed);
        if searches < SEARCHES_BEFORE_KEYS {
            return None;
        }
        let keys = || (0..self.n_cell).map(|i| self.rowid_at(i).ok()).collect::<Option<_>>();
        let children = || (0..self.n_cell).map(|i| self.child_at(i).ok()).collect::<Option<_>>();
        let sorted = || SortedKeys::new(keys()?, children()?);
        self.decoded.keys.get_or_init(sorted).as_ref()
    }

    /// The first cell whose rowid is not less than `rowid`, and whether it is the same.
    fn first_not_before(&self, rowid: i64) -> SqliteResult<(usize, bool)> {
        let last = self.n_cell - 1;
        let (mut low, mut high) = (self.rowid_at(0)?, self.rowid_at(last)?);
        if rowid <= low {
            return Ok((0, rowid == low));
        }
        if rowid >= high {
            return Ok((last + usize::from(rowid > high), rowid == high));
        }
        // Cell `before` has the rowid `low` and `after` has `high`.
        let (mut before, mut after) = (0, last);
        // Rowids are mostly spaced evenly, so that a few guesses get there.
        let mut guesses = 4;
        while after - before > 1 {
            let cell = if guesses > 0 {
                guesses -= 1;
                let part = rowid.wrapping_sub(low) as u64 as f64;
                let all = high.wrapping_sub(low) as u64 as f64;
                let guess = before + (part / all * (after - before) as f64) as usize;
                guess.clamp(before + 1, after - 1)
            } else {
                (before + after) / 2
            };
            let found = self.rowid_at(cell)?;
            match found.cmp(&rowid) {
                Ordering::Less => (before, low) = (cell, found),
                Ordering::Equal => return Ok((cell, true)),
                Ordering::Greater => (after, high) = (cell, found),
            }
        }
        Ok((after, false))
    }

    #[cold]
    fn past_buffer(&self, i: usize) -> SqliteError {
        SqliteError::corrupt(format!(
            "page {}: cell {i} runs past the end of the page",
            self.pgno
        ))
    }

    /// Free bytes on the page (`btreeComputeFreeSpace:2118`).
    pub fn free_space(&self) -> SqliteResult<usize> {
        let data = &self.data;
        let usable = self.usable_size;
        let top = self.content_start();
        let i_cell_first = self.cell_first;
        let i_cell_last = usable - 4;
        let mut pc = usize::from(self.first_freeblock);
        let mut n_free = usize::from(self.fragmented_bytes) + top;
        if pc > 0 {
            if pc < top {
                return Err(SqliteError::corrupt(format!(
                    "page {}: freeblock {pc} before the content area",
                    self.pgno
                )));
            }
            let mut next;
            let mut size;
            loop {
                if pc > i_cell_last {
                    return Err(SqliteError::corrupt(format!(
                        "page {}: freeblock {pc} past the end of the page",
                        self.pgno
                    )));
                }
                next = usize::from(read_u16_be(data, pc));
                size = usize::from(read_u16_be(data, pc + 2));
                if size < 4 {
                    return Err(SqliteError::corrupt(format!(
                        "page {}: freeblock {pc} smaller than 4 bytes",
                        self.pgno
                    )));
                }
                n_free += size;
                if next < pc + size + 4 {
                    break;
                }
                pc = next;
            }
            if next > 0 {
                return Err(SqliteError::corrupt(format!(
                    "page {}: freeblocks not in ascending order",
                    self.pgno
                )));
            }
            if pc + size > usable {
                return Err(SqliteError::corrupt(format!(
                    "page {}: last freeblock extends past the page end",
                    self.pgno
                )));
            }
        }
        if n_free > usable || n_free < i_cell_first {
            return Err(SqliteError::corrupt(format!(
                "page {}: free space accounting is inconsistent",
                self.pgno
            )));
        }
        Ok(n_free - i_cell_first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where a binary search ends, and the number of rowids it looks at.
    fn bisect(keys: &[i64], rowid: i64) -> (usize, Ordering, u64) {
        let (mut from, mut to, mut looks) = (0, keys.len(), 0);
        loop {
            let cell = from + (to - from - 1) / 2;
            looks += 1;
            match keys[cell].cmp(&rowid) {
                Ordering::Less => from = cell + 1,
                Ordering::Equal => return (cell, Ordering::Equal, looks),
                Ordering::Greater => to = cell,
            }
            if from == to {
                return (cell, keys[cell].cmp(&rowid), looks);
            }
        }
    }

    #[test]
    fn searches_end_where_a_binary_search_does() {
        for n in (1..70).chain([255, 256, 1023, 1024, 1500]) {
            for spread in [1, 3, 1000] {
                let mut key = -5;
                let keys: Vec<i64> = (0..n)
                    .map(|i| {
                        key += 1 + (i * i * 7 + 3) % spread;
                        key
                    })
                    .collect();
                let sorted = SortedKeys::new(keys.clone().into(), [].into()).unwrap();
                let around = keys.iter().flat_map(|&key| [key - 1, key, key + 1]);
                for rowid in around.chain([i64::MIN, 0, i64::MAX]) {
                    let (not_before, is_there) = sorted.first_not_before(rowid);
                    assert_eq!(not_before, keys.iter().filter(|&&key| key < rowid).count());
                    let (place, looks) = end_of_search(keys.len(), not_before, is_there);
                    let found = (place.cell, place.order, looks);
                    assert_eq!(found, bisect(&keys, rowid), "{rowid} in {n}");
                    assert_eq!(place.not_before, not_before);
                }
            }
        }
        let ends = SortedKeys::new([i64::MIN, 0, i64::MAX].into(), [].into()).unwrap();
        assert_eq!(ends.first_not_before(i64::MIN), (0, true));
        assert_eq!(ends.first_not_before(1), (2, false));
        assert_eq!(ends.first_not_before(i64::MAX), (2, true));
    }
}
