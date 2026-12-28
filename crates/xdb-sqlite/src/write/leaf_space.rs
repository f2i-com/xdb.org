//! Free space inside a B-tree leaf page, managed as SQLite does it.
//!
//! A leaf page has a gap between its cell pointers and its cells. Deleting a cell leaves a hole:
//! a "freeblock" in a chain sorted by position, or, if smaller than 4 bytes, a fragment that only
//! the header counts. New cells go into the gap, then into a freeblock, and if neither is large
//! enough but all free bytes together are, the page is defragmented.

use crate::errors::{SqliteError, SqliteResult};
use crate::format::page::read_u16_be;
use crate::format::{
    get_payload_size_varint, get_varint, BtreePageType, PayloadLimits, HEADER_SIZE,
};
use crate::write::btree::inspect_leaf_cell;

/// The most bytes of a page that may be lost in fragments.
pub(super) const MAX_FRAGMENTED: usize = 60;

/// Pages with a longer chain of freeblocks are rebuilt instead of searched.
const MAX_FREEBLOCKS: usize = 64;

/// Up to this many cells are deleted one by one. For more, the page is written anew.
const SINGLE_CELLS: usize = 2;

/// Where a leaf page has room for one more cell.
pub(super) enum Room {
    None,
    Gap,
    /// In a freeblock, or after defragmenting the page.
    Scattered,
}

#[inline]
fn header_offset(pgno: u32) -> usize {
    if pgno == 1 {
        HEADER_SIZE
    } else {
        0
    }
}

#[inline]
fn content_start(data: &[u8], hdr: usize) -> usize {
    match read_u16_be(data, hdr + 5) {
        0 => 65536,
        n => usize::from(n),
    }
}

#[inline]
fn put_u16(buf: &mut [u8], pos: usize, value: usize) {
    // 65536 is stored as 0.
    buf[pos..pos + 2].copy_from_slice(&(value as u16).to_be_bytes());
}

/// The freeblocks of a page as `(position, size)`. Yields `None` where the chain is damaged or
/// too long to follow.
struct Freeblocks<'a> {
    data: &'a [u8],
    usable: usize,
    first_valid: usize,
    next: usize,
    left: usize,
}

impl<'a> Freeblocks<'a> {
    fn new(data: &'a [u8], hdr: usize, usable: usize) -> Self {
        Self {
            data,
            usable,
            first_valid: content_start(data, hdr),
            next: usize::from(read_u16_be(data, hdr + 1)),
            left: MAX_FREEBLOCKS,
        }
    }
}

impl Iterator for Freeblocks<'_> {
    type Item = Option<(usize, usize)>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let at = self.next;
        if at == 0 {
            return None;
        }
        self.next = 0;
        if self.left == 0 || at < self.first_valid || at + 4 > self.usable {
            return Some(None);
        }
        let next = usize::from(read_u16_be(self.data, at));
        let size = usize::from(read_u16_be(self.data, at + 2));
        if size < 4 || at + size > self.usable || (next != 0 && next < at + size + 4) {
            return Some(None);
        }
        self.left -= 1;
        self.next = next;
        Some(Some((at, size)))
    }
}

/// All free bytes of a leaf page and the number of its freeblocks. `None` if the page is damaged
/// or has too many blocks.
fn free_space(data: &[u8], pgno: u32, usable: usize) -> Option<(usize, usize)> {
    let hdr = header_offset(pgno);
    if hdr + 8 > usable || usable > data.len() {
        return None;
    }
    let ptr_end = hdr + 8 + 2 * usize::from(read_u16_be(data, hdr + 3));
    let start = content_start(data, hdr);
    if start > usable || ptr_end > start {
        return None;
    }
    let mut free = start - ptr_end + usize::from(data[hdr + 7]);
    let mut blocks = 0;
    for block in Freeblocks::new(data, hdr, usable) {
        free += block?.1;
        blocks += 1;
    }
    Some((free, blocks))
}

/// All free bytes of a leaf page, or `None` if the page is damaged or has too many freeblocks.
pub(super) fn free_bytes(data: &[u8], pgno: u32, usable: usize) -> Option<usize> {
    free_space(data, pgno, usable).map(|(free, _)| free)
}

/// Will [`room_for`] find room for a cell of `new_alloc` bytes once a cell of `old_alloc` bytes
/// is deleted from the page?
pub(super) fn has_room_after_delete(
    data: &[u8],
    pgno: u32,
    usable: usize,
    old_alloc: usize,
    new_alloc: usize,
) -> bool {
    // The deleted cell may become one more freeblock.
    free_space(data, pgno, usable)
        .is_some_and(|(free, blocks)| free + old_alloc >= new_alloc && blocks < MAX_FREEBLOCKS)
}

/// Where the leaf page `data` has room for a cell of `alloc` bytes and its pointer.
pub(super) fn room_for(
    data: &[u8],
    pgno: u32,
    usable: usize,
    ins_idx: usize,
    alloc: usize,
) -> Room {
    let hdr = header_offset(pgno);
    if hdr + 8 > usable || usable > data.len() {
        return Room::None;
    }
    let n_cell = usize::from(read_u16_be(data, hdr + 3));
    let start = content_start(data, hdr);
    if ins_idx > n_cell || start > usable {
        return Room::None;
    }
    if hdr + 8 + 2 * n_cell + 2 + alloc <= start {
        return Room::Gap;
    }
    match free_bytes(data, pgno, usable) {
        Some(free) if free >= alloc + 2 => Room::Scattered,
        _ => Room::None,
    }
}

/// Take `alloc` bytes from the gap, which must be large enough, and return their position.
#[inline]
pub(super) fn take_from_gap(buf: &mut [u8], pgno: u32, alloc: usize) -> usize {
    let hdr = header_offset(pgno);
    let pos = content_start(buf, hdr) - alloc;
    put_u16(buf, hdr + 5, pos);
    pos
}

/// Take `alloc` bytes from the first freeblock that is large enough and return their position.
/// `None` if there is no such block, no space for another cell pointer or too many fragments.
pub(super) fn take_freeblock(
    buf: &mut [u8],
    pgno: u32,
    usable: usize,
    alloc: usize,
) -> Option<usize> {
    let hdr = header_offset(pgno);
    let ptr_end = hdr + 8 + 2 * usize::from(read_u16_be(buf, hdr + 3));
    if ptr_end + 2 > content_start(buf, hdr) {
        return None;
    }
    // The position of the link to the current block.
    let mut link = hdr + 1;
    for block in Freeblocks::new(buf, hdr, usable) {
        let (at, size) = block?;
        if size < alloc {
            link = at;
            continue;
        }
        let rest = size - alloc;
        if rest >= 4 {
            put_u16(buf, at + 2, rest);
            return Some(at + rest);
        }
        let fragmented = usize::from(buf[hdr + 7]) + rest;
        if fragmented > MAX_FRAGMENTED {
            return None;
        }
        buf[hdr + 7] = fragmented as u8;
        let next = usize::from(read_u16_be(buf, at));
        put_u16(buf, link, next);
        return Some(at);
    }
    None
}

/// Write `cell` at `pos`, which was taken for it, and make it cell number `ins_idx`.
#[inline]
pub(super) fn place_cell(buf: &mut [u8], pgno: u32, ins_idx: usize, pos: usize, cell: &[u8]) {
    let hdr = header_offset(pgno);
    let ptr_off = hdr + 8;
    let n_cell = usize::from(read_u16_be(buf, hdr + 3));
    buf[pos..pos + cell.len()].copy_from_slice(cell);
    if cell.len() < 4 {
        buf[pos + cell.len()..pos + 4].fill(0);
    }
    let at = ptr_off + 2 * ins_idx;
    if ins_idx < n_cell {
        buf.copy_within(at..ptr_off + 2 * n_cell, at + 2);
    }
    put_u16(buf, at, pos);
    put_u16(buf, hdr + 3, n_cell + 1);
}

/// Is the gap at least `size` bytes large?
pub(super) fn gap_holds(data: &[u8], pgno: u32, size: usize) -> bool {
    let hdr = header_offset(pgno);
    let ptr_end = hdr + 8 + 2 * usize::from(read_u16_be(data, hdr + 3));
    ptr_end + size <= content_start(data, hdr)
}

/// Write `cells`, for which there is room in the gap, in front of the cells whose numbers are in
/// `slots`, in ascending order.
pub(super) fn place_cells<'c>(
    buf: &mut [u8],
    pgno: u32,
    slots: &[u16],
    cells: impl DoubleEndedIterator<Item = &'c [u8]> + ExactSizeIterator,
) {
    let hdr = header_offset(pgno);
    let ptr_off = hdr + 8;
    let n_cell = usize::from(read_u16_be(buf, hdr + 3));
    let mut pos = content_start(buf, hdr);
    // From the last one on, so that every pointer moves once.
    let mut end = n_cell;
    for (before, (&slot, cell)) in slots.iter().zip(cells).enumerate().rev() {
        let alloc = cell.len().max(4);
        pos -= alloc;
        buf[pos..pos + cell.len()].copy_from_slice(cell);
        buf[pos + cell.len()..pos + alloc].fill(0);
        let slot = usize::from(slot);
        if slot < end {
            buf.copy_within(
                ptr_off + 2 * slot..ptr_off + 2 * end,
                ptr_off + 2 * (slot + before + 1),
            );
            end = slot;
        }
        put_u16(buf, ptr_off + 2 * (slot + before), pos);
    }
    put_u16(buf, hdr + 3, n_cell + slots.len());
    put_u16(buf, hdr + 5, pos);
}

/// Move all cells to the end of a leaf page, which leaves its free space in one gap.
pub(super) fn defragment(
    buf: &mut [u8],
    pgno: u32,
    usable: u32,
    limits: PayloadLimits,
) -> SqliteResult<()> {
    keep_cells(buf, pgno, usable, limits, &[])
}

/// Delete the cells of a leaf page with the numbers `slots`, in ascending order.
pub(super) fn remove_cells(
    buf: &mut [u8],
    pgno: u32,
    usable: u32,
    limits: PayloadLimits,
    slots: &[u16],
) -> SqliteResult<()> {
    let mut slots = slots;
    if slots.len() <= SINGLE_CELLS {
        while let Some((&slot, before)) = slots.split_last() {
            if !remove_cell(buf, pgno, usable, limits, usize::from(slot))? {
                break;
            }
            slots = before;
        }
        if slots.is_empty() {
            return Ok(());
        }
    }
    keep_cells(buf, pgno, usable, limits, slots)
}

/// Delete one cell. `false`, with nothing done, if the page has to be written anew.
fn remove_cell(
    buf: &mut [u8],
    pgno: u32,
    usable: u32,
    limits: PayloadLimits,
    slot: usize,
) -> SqliteResult<bool> {
    let hdr = header_offset(pgno);
    let (at, len, _) = inspect_leaf_cell(buf, pgno, usable, limits, slot)?;
    let (alloc, usable) = (len.max(4), usable as usize);
    let place = find_freeblock_insert_pos(buf, pgno, usable, at, alloc);
    let Some((before, before_size, after)) = place else {
        return Ok(false);
    };
    let (ptr_off, n_cell) = (hdr + 8, usize::from(read_u16_be(buf, hdr + 3)));
    let ptr_end = ptr_off + 2 * n_cell;
    buf.copy_within(ptr_off + 2 * (slot + 1)..ptr_end, ptr_off + 2 * slot);
    buf[ptr_end - 2..ptr_end].fill(0);
    put_u16(buf, hdr + 3, n_cell - 1);
    free_leaf_region_in_place_at(
        buf,
        pgno,
        usable,
        at,
        alloc,
        before,
        before_size,
        after,
    );
    Ok(true)
}

/// Write a leaf page anew, without the cells in `left_out`, which is in ascending order.
fn keep_cells(
    buf: &mut [u8],
    pgno: u32,
    usable: u32,
    limits: PayloadLimits,
    left_out: &[u16],
) -> SqliteResult<()> {
    let hdr = header_offset(pgno);
    let end = usable as usize;
    let ptr_off = hdr + 8;
    let n_cell = usize::from(read_u16_be(buf, hdr + 3));
    let ptr_end = ptr_off + 2 * n_cell;
    let overfull = || SqliteError::corrupt(format!("page {pgno}: cells overlap"));
    if ptr_end > end {
        return Err(overfull());
    }
    let mut page = vec![0u8; end];
    let mut pos = end;
    let mut left_out = left_out.iter().map(|&slot| usize::from(slot)).peekable();
    let mut kept = 0;
    // Cells that are next to each other, as they mostly are, are copied together.
    let mut together = 0..0;
    for i in 0..n_cell {
        if left_out.next_if_eq(&i).is_some() {
            continue;
        }
        let (at, len, _) = inspect_leaf_cell(buf, pgno, usable, limits, i)?;
        let alloc = len.max(4);
        if pos < ptr_end + alloc || at + alloc > end {
            return Err(overfull());
        }
        if at + alloc != together.start {
            page[pos..pos + together.len()].copy_from_slice(&buf[together.clone()]);
            together.end = at + alloc;
        }
        together.start = at;
        pos -= alloc;
        put_u16(&mut page, ptr_off + 2 * kept, pos);
        kept += 1;
    }
    page[pos..pos + together.len()].copy_from_slice(&buf[together]);
    buf[ptr_off..end].copy_from_slice(&page[ptr_off..]);
    put_u16(buf, hdr + 3, kept);
    put_u16(buf, hdr + 1, 0);
    put_u16(buf, hdr + 5, pos);
    buf[hdr + 7] = 0;
    Ok(())
}

/// The cell of an interior page that goes with child number `slot`, as its position and size: the
/// one after the child, or the one before it if that is the last child. `None` if the page has no
/// other cell, is not packed or if the cell goes on elsewhere.
pub(super) fn removable_child(
    page: &[u8],
    pgno: u32,
    usable: u32,
    limits: PayloadLimits,
    slot: usize,
) -> Option<(usize, usize)> {
    let hdr = header_offset(pgno);
    let end = (usable as usize).min(page.len());
    if hdr + 12 > end {
        return None;
    }
    let is_table = match BtreePageType::from_byte(page[hdr])? {
        BtreePageType::TableInterior => true,
        BtreePageType::IndexInterior => false,
        _ => return None,
    };
    let n_cell = usize::from(read_u16_be(page, hdr + 3));
    let start = content_start(page, hdr);
    let ptr_off = hdr + 12;
    let is_packed = read_u16_be(page, hdr + 1) == 0 && page[hdr + 7] == 0;
    if n_cell < 2 || slot > n_cell || !is_packed || ptr_off + 2 * n_cell > start || start > end {
        return None;
    }
    let at = usize::from(read_u16_be(page, ptr_off + 2 * slot.min(n_cell - 1)));
    if at < start || at + 4 >= end {
        return None;
    }
    let size = if is_table {
        4 + get_varint(page, at + 4).1
    } else {
        let (size, len) = get_payload_size_varint(page, at + 4);
        if size > limits.max_local {
            return None;
        }
        4 + len + size as usize
    };
    (at + size <= end).then_some((at, size))
}

/// Take child number `slot` off an interior page with the `cell` that [`removable_child`] found.
pub(super) fn remove_child(
    buf: &mut [u8],
    pgno: u32,
    slot: usize,
    (at, size): (usize, usize),
) {
    let hdr = header_offset(pgno);
    let ptr_off = hdr + 12;
    let n_cell = usize::from(read_u16_be(buf, hdr + 3));
    if slot == n_cell {
        buf.copy_within(at..at + 4, hdr + 8);
    }
    // Close the hole.
    let start = content_start(buf, hdr);
    buf.copy_within(start..at, start + size);
    buf[start..start + size].fill(0);
    let mut to = ptr_off;
    for i in (0..n_cell).filter(|&i| i != slot.min(n_cell - 1)) {
        let pos = usize::from(read_u16_be(buf, ptr_off + 2 * i));
        put_u16(buf, to, if pos < at { pos + size } else { pos });
        to += 2;
    }
    buf[to..to + 2].fill(0);
    put_u16(buf, hdr + 3, n_cell - 1);
    put_u16(buf, hdr + 5, start + size);
}

/// Find where the bytes `[region_start .. region_start + region_len)` go in the chain of
/// freeblocks of a leaf page: the block before them, its size, and the block after them (0 for
/// none). `None` if they cannot be freed in place.
pub(super) fn find_freeblock_insert_pos(
    data: &[u8],
    pgno: u32,
    usable: usize,
    region_start: usize,
    region_len: usize,
) -> Option<(usize, usize, usize)> {
    let hdr = header_offset(pgno);
    if region_len < 4 || hdr + 8 > usable || usable > data.len() {
        return None;
    }
    let start = content_start(data, hdr);
    let region_end = region_start.saturating_add(region_len);
    if start > usable || region_start < start || region_end > usable {
        return None;
    }
    let mut prev = (0usize, 0usize);
    let mut next = 0usize;
    // Fragments that become part of the freed region.
    let mut absorbed = 0usize;
    for block in Freeblocks::new(data, hdr, usable) {
        let (at, size) = block?;
        if at >= region_start {
            if region_end > at {
                return None;
            }
            if at - region_end < 4 {
                absorbed += at - region_end;
            }
            next = at;
            break;
        }
        prev = (at, size);
    }
    if prev.0 != 0 {
        let gap = region_start.checked_sub(prev.0 + prev.1)?;
        if gap < 4 {
            absorbed += gap;
        }
    }
    (absorbed <= usize::from(data[hdr + 7])).then_some((prev.0, prev.1, next))
}

pub(super) fn can_free_leaf_region_in_place(
    data: &[u8],
    pgno: u32,
    usable: usize,
    region_start: usize,
    region_len: usize,
) -> bool {
    find_freeblock_insert_pos(data, pgno, usable, region_start, region_len).is_some()
}

/// Free `[region_start .. region_start + region_len)` at the place in the chain of freeblocks
/// that [`find_freeblock_insert_pos`] returned.
#[allow(clippy::too_many_arguments)]
pub(super) fn free_leaf_region_in_place_at(
    buf: &mut [u8],
    pgno: u32,
    usable: usize,
    region_start: usize,
    region_len: usize,
    prev_fb: usize,
    prev_sz: usize,
    next_fb: usize,
) {
    let hdr = header_offset(pgno);
    let mut first = usize::from(read_u16_be(buf, hdr + 1));
    let mut fragmented = usize::from(buf[hdr + 7]);

    // Join the blocks on both sides and the fragments between.
    let mut start = region_start;
    let mut end = region_start + region_len;
    let mut after = next_fb;
    // What to clear, so that nothing of the old cell stays behind.
    let mut stale = region_start..end;
    if next_fb != 0 && next_fb < end + 4 {
        after = usize::from(read_u16_be(buf, next_fb));
        let size = usize::from(read_u16_be(buf, next_fb + 2));
        fragmented = fragmented.saturating_sub(next_fb - end);
        end = next_fb + size;
        stale.end = next_fb + 4;
    }
    let joins_prev = prev_fb != 0 && region_start < prev_fb + prev_sz + 4;
    if joins_prev {
        stale.start = prev_fb + prev_sz;
        fragmented = fragmented.saturating_sub(region_start - stale.start);
        start = prev_fb;
    }
    buf[stale].fill(0);

    put_u16(buf, start, after);
    put_u16(buf, start + 2, end - start);
    if !joins_prev {
        if prev_fb != 0 {
            put_u16(buf, prev_fb, start);
        } else {
            first = start;
        }
    }

    // Blocks at the start of the cells become part of the gap.
    let mut content = content_start(buf, hdr);
    while first != 0 && first == content && first + 4 <= usable {
        let next = usize::from(read_u16_be(buf, first));
        let size = usize::from(read_u16_be(buf, first + 2));
        if size < 4 || content + size > usable {
            break;
        }
        buf[first..first + 4].fill(0);
        content += size;
        first = next;
    }
    put_u16(buf, hdr + 1, first);
    put_u16(buf, hdr + 5, content);
    buf[hdr + 7] = fragmented as u8;
}

/// Free `[region_start .. region_start + region_len)`. The caller has checked that this is
/// possible with [`can_free_leaf_region_in_place`].
pub(super) fn free_leaf_region_in_place(
    buf: &mut [u8],
    pgno: u32,
    usable: usize,
    region_start: usize,
    region_len: usize,
) {
    if let Some((prev_fb, prev_sz, next_fb)) =
        find_freeblock_insert_pos(buf, pgno, usable, region_start, region_len)
    {
        free_leaf_region_in_place_at(
            buf,
            pgno,
            usable,
            region_start,
            region_len,
            prev_fb,
            prev_sz,
            next_fb,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::btree::inspect_index_leaf_cell;
    use crate::format::payload_limits;

    const USABLE: usize = 512;

    /// Every byte of the page is a header, pointer, cell, freeblock, fragment or in the gap.
    fn check(page: &[u8], pgno: u32, model: &[Vec<u8>]) {
        let hdr = header_offset(pgno);
        let limits = payload_limits(USABLE as u32);
        assert_eq!(usize::from(read_u16_be(page, hdr + 3)), model.len());
        let mut used = vec![false; USABLE];
        let mut claim = |at: usize, len: usize| {
            for b in &mut used[at..at + len] {
                assert!(!*b, "overlap at {at}+{len}");
                *b = true;
            }
        };
        let gap = content_start(page, hdr);
        claim(0, gap);
        for (i, cell) in model.iter().enumerate() {
            let (at, len, _) =
                inspect_index_leaf_cell(page, pgno, USABLE as u32, limits, i).unwrap();
            assert_eq!(&page[at..at + len], &cell[..], "cell {i}");
            claim(at, len.max(4));
        }
        for block in Freeblocks::new(page, hdr, USABLE) {
            let (at, size) = block.expect("valid chain");
            claim(at, size);
        }
        let lost = used.iter().filter(|b| !**b).count();
        assert_eq!(lost, usize::from(page[hdr + 7]), "fragments");
        assert!(lost <= MAX_FRAGMENTED);
        let ptr_end = hdr + 8 + 2 * model.len();
        let cells: usize = model.iter().map(|c| c.len().max(4)).sum();
        assert_eq!(free_bytes(page, pgno, USABLE), Some(USABLE - ptr_end - cells));
    }

    #[test]
    fn cells_come_and_go_without_losing_space() {
        let mut seed = 7u64;
        let mut random = move |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040);
            (seed >> 33) as usize % n
        };
        let limits = payload_limits(USABLE as u32);
        for pgno in [1u32, 2] {
            let hdr = header_offset(pgno);
            let mut page = vec![0u8; USABLE];
            page[hdr] = BtreePageType::IndexLeaf as u8;
            put_u16(&mut page, hdr + 5, USABLE);
            let mut model: Vec<Vec<u8>> = Vec::new();
            let mut full = 0;
            for step in 0..20_000 {
                if model.is_empty() || random(100) < 53 {
                    let len = 1 + random(if step % 3 == 0 { 60 } else { 12 });
                    let mut cell = vec![len as u8];
                    cell.extend((0..len).map(|_| random(256) as u8));
                    let (idx, alloc) = (random(model.len() + 1), cell.len().max(4));
                    let pos = match room_for(&page, pgno, USABLE, idx, alloc) {
                        Room::None => {
                            let free = free_bytes(&page, pgno, USABLE).unwrap();
                            assert!(free < alloc + 2, "{free} bytes free, {alloc} wanted");
                            full += 1;
                            continue;
                        }
                        Room::Gap => take_from_gap(&mut page, pgno, alloc),
                        Room::Scattered => take_freeblock(&mut page, pgno, USABLE, alloc)
                            .unwrap_or_else(|| {
                                defragment(&mut page, pgno, USABLE as u32, limits).unwrap();
                                take_from_gap(&mut page, pgno, alloc)
                            }),
                    };
                    place_cell(&mut page, pgno, idx, pos, &cell);
                    model.insert(idx, cell);
                } else if random(50) == 0 {
                    // Several at once.
                    let some: Vec<u16> = (0..model.len() as u16).filter(|_| random(3) == 0).collect();
                    remove_cells(&mut page, pgno, USABLE as u32, limits, &some).unwrap();
                    let mut i = 0;
                    model.retain(|_| {
                        i += 1;
                        !some.contains(&(i - 1))
                    });
                } else {
                    let idx = random(model.len());
                    let (at, len, _) =
                        inspect_index_leaf_cell(&page, pgno, USABLE as u32, limits, idx).unwrap();
                    let alloc = len.max(4);
                    assert!(can_free_leaf_region_in_place(&page, pgno, USABLE, at, alloc));
                    let ptrs = hdr + 8;
                    page.copy_within(ptrs + 2 * (idx + 1)..ptrs + 2 * model.len(), ptrs + 2 * idx);
                    model.remove(idx);
                    put_u16(&mut page, hdr + 3, model.len());
                    free_leaf_region_in_place(&mut page, pgno, USABLE, at, alloc);
                }
                check(&page, pgno, &model);
            }
            assert!(full > 20, "the page was full {full} times");
        }
    }

    #[test]
    fn children_leave_a_packed_interior_page() {
        let mut seed = 5u64;
        let mut random = move |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040);
            (seed >> 33) as usize % n
        };
        let limits = payload_limits(USABLE as u32);
        for (round, kind) in (0..200).flat_map(|round| {
            [BtreePageType::TableInterior, BtreePageType::IndexInterior].map(|kind| (round, kind))
        }) {
            let pgno = 1 + round % 2;
            let hdr = header_offset(pgno);
            // Cells of a child and a rowid or record, and the last child.
            let mut cells: Vec<Vec<u8>> = (0..2 + random(12) as u8)
                .map(|i| {
                    let key = match kind {
                        BtreePageType::TableInterior => vec![0x81, i],
                        _ => {
                            let len = random(20);
                            let mut cell = vec![len as u8];
                            cell.extend((0..len).map(|_| random(256) as u8));
                            cell
                        }
                    };
                    [&[0, 0, 1, i][..], &key].concat()
                })
                .collect();
            let mut last = [0u8, 0, 2, 0];
            let mut page = vec![0u8; USABLE];
            page[hdr] = kind as u8;
            page[hdr + 8..hdr + 12].copy_from_slice(&last);
            let mut pos = USABLE;
            for (i, cell) in cells.iter().enumerate() {
                pos -= cell.len();
                page[pos..pos + cell.len()].copy_from_slice(cell);
                put_u16(&mut page, hdr + 12 + 2 * i, pos);
            }
            put_u16(&mut page, hdr + 3, cells.len());
            put_u16(&mut page, hdr + 5, pos);
            loop {
                let slot = random(cells.len() + 1);
                let found = removable_child(&page, pgno, USABLE as u32, limits, slot);
                assert_eq!(found.is_some(), cells.len() > 1);
                let Some(cell) = found else {
                    break;
                };
                remove_child(&mut page, pgno, slot, cell);
                if slot < cells.len() {
                    cells.remove(slot);
                } else {
                    last.copy_from_slice(&cells.pop().unwrap()[..4]);
                }
                assert_eq!(usize::from(read_u16_be(&page, hdr + 3)), cells.len());
                assert_eq!(page[hdr + 8..hdr + 12], last);
                let mut size = 0;
                for (i, cell) in cells.iter().enumerate() {
                    let at = usize::from(read_u16_be(&page, hdr + 12 + 2 * i));
                    assert_eq!(&page[at..at + cell.len()], &cell[..]);
                    size += cell.len();
                }
                let gap = hdr + 12 + 2 * cells.len()..USABLE - size;
                assert_eq!(content_start(&page, hdr), gap.end);
                assert!(page[gap].iter().all(|&b| b == 0));
            }
        }
    }
}
