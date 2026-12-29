//! Adding many rows to the end of a table with rowids at once.

use xdb_core::{SqlValue, TextEncoding};

use crate::errors::SqliteResult;
use crate::format::page::read_u16_be;
use crate::format::{
    decode_serial_value, get_payload_size_varint, get_varint, get_varint32, serial_type_length,
    BtreePageType, HEADER_SIZE,
};
use crate::write::btree::table_append_monotonic;
use crate::write::pager::WritePager;
use crate::write::record::{
    int_serial_type, put_varint, put_varint_slice, varint_size, write_int_be,
};

/// Rows with ascending rowids.
#[derive(Default)]
pub(super) struct TableBatch {
    /// The records, one after the other.
    records: Vec<u8>,
    /// The rowids, and where the records end.
    rows: Vec<(i64, usize)>,
}

impl TableBatch {
    pub fn push<'v>(
        &mut self,
        rowid: i64,
        values: impl Iterator<Item = &'v SqlValue> + Clone,
        schema_format: u32,
    ) {
        append_record(&mut self.records, values, schema_format);
        self.rows.push((rowid, self.records.len()));
    }

    /// Take the last row out again.
    pub fn pop(&mut self) {
        self.rows.pop();
        self.records
            .truncate(self.rows.last().map_or(0, |&(_, end)| end));
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// The bytes that the rows take in memory.
    pub fn size(&self) -> usize {
        self.records.len() + self.rows.len() * std::mem::size_of::<(i64, usize)>()
    }

    pub fn last_rowid(&self) -> Option<i64> {
        self.rows.last().map(|&(rowid, _)| rowid)
    }

    fn record(&self, row: usize) -> &[u8] {
        let start = match row.checked_sub(1) {
            Some(before) => self.rows[before].1,
            None => 0,
        };
        &self.records[start..self.rows[row].1]
    }

    /// The rowid and the values of a row.
    pub fn row(&self, row: usize) -> (i64, Vec<SqlValue>) {
        let record = self.record(row);
        let (header, mut at) = get_varint32(record, 0);
        let mut body = header as usize;
        let mut values = Vec::new();
        while at < header as usize {
            let (serial, len) = get_varint32(record, at);
            let end = body + serial_type_length(serial);
            values.push(decode_serial_value(
                &record[body..end],
                serial,
                TextEncoding::Utf8,
            ));
            (at, body) = (at + len, end);
        }
        (self.rows[row].0, values)
    }

    /// Add the rows to the table, whose rowids are all less than theirs. `last_leaf` is its last
    /// page if that is known.
    pub fn append(
        &self,
        pager: &mut WritePager,
        root: u32,
        last_leaf: &mut Option<u32>,
    ) -> SqliteResult<()> {
        let mut next = 0;
        while next < self.len() {
            if let Some(leaf) = *last_leaf {
                next += self.fill(pager, leaf, next)?;
                if next == self.len() {
                    break;
                }
            }
            let rowid = self.rows[next].0;
            table_append_monotonic(pager, root, last_leaf, rowid, self.record(next))?;
            next += 1;
        }
        Ok(())
    }

    /// The size of the cell for a row.
    fn cell_size(&self, row: usize) -> usize {
        let len = self.record(row).len();
        varint_size(len as u64) + varint_size(self.rows[row].0 as u64) + len
    }

    /// Put as many rows as there is room for, from `next` on, at the end of the page.
    fn fill(&self, pager: &mut WritePager, leaf: u32, next: usize) -> SqliteResult<usize> {
        let header = if leaf == 1 { HEADER_SIZE } else { 0 };
        let pointers = header + 8;
        let usable = pager.usable_size() as usize;
        let largest = pager.payload_limits().max_leaf as usize;

        let page = pager.read_page(leaf)?;
        let cells = usize::from(read_u16_be(page, header + 3));
        if page[header] != BtreePageType::TableLeaf as u8 || cells == 0 {
            return Ok(0);
        }
        let last = usize::from(read_u16_be(page, pointers + 2 * (cells - 1)));
        if last >= usable {
            return Ok(0);
        }
        let (_, len) = get_payload_size_varint(page, last);
        if get_varint(page, last + len).0 >= self.rows[next].0 {
            return Ok(0);
        }
        let content = match read_u16_be(page, header + 5) {
            0 => 65536,
            start => usize::from(start),
        };
        if content > usable {
            return Ok(0);
        }
        let mut gap = content.saturating_sub(pointers + 2 * cells);
        let mut count = 0;
        while next + count < self.len() && self.record(next + count).len() <= largest {
            let size = self.cell_size(next + count).max(4) + 2;
            if size > gap {
                break;
            }
            gap -= size;
            count += 1;
        }
        if count == 0 {
            return Ok(0);
        }

        let page = pager.write_page_mut(leaf)?;
        let mut at = content;
        for i in 0..count {
            let size = self.cell_size(next + i);
            let record = self.record(next + i);
            at -= size.max(4);
            let mut pos = at + put_varint_slice(record.len() as u64, &mut page[at..]);
            pos += put_varint_slice(self.rows[next + i].0 as u64, &mut page[pos..]);
            page[pos..pos + record.len()].copy_from_slice(record);
            page[at + size..at + size.max(4)].fill(0);
            let pointer = pointers + 2 * (cells + i);
            page[pointer..pointer + 2].copy_from_slice(&(at as u16).to_be_bytes());
        }
        page[header + 3..header + 5].copy_from_slice(&((cells + count) as u16).to_be_bytes());
        page[header + 5..header + 7].copy_from_slice(&(at as u16).to_be_bytes());
        Ok(count)
    }
}

/// Append the record of `values` to `out`, for a UTF-8 database.
#[inline]
pub(super) fn append_record<'v>(
    out: &mut Vec<u8>,
    values: impl Iterator<Item = &'v SqlValue> + Clone,
    schema_format: u32,
) {
    // Most often the header has one byte for its size and one for each value.
    let start = out.len();
    let header = 1 + values.clone().count();
    append_zeros(out, header);
    let mut at = start + 1;
    for value in values.clone() {
        let serial = serial_type(value, schema_format);
        if serial > 0x7f {
            break;
        }
        out[at] = serial as u8;
        at += 1;
        append_value(out, value, serial);
    }
    if at == start + header && header < 0x80 {
        out[start] = header as u8;
        return;
    }
    out.truncate(start);
    let serials = values
        .clone()
        .map(|value| serial_type(value, schema_format));
    let size: usize = serials.clone().map(varint_size).sum();
    let mut header = size + 1;
    while header != size + varint_size(header as u64) {
        header = size + varint_size(header as u64);
    }
    put_varint(header as u64, out);
    serials.clone().for_each(|serial| put_varint(serial, out));
    for (value, serial) in values.zip(serials) {
        append_value(out, value, serial);
    }
}

#[inline]
fn serial_type(value: &SqlValue, schema_format: u32) -> u64 {
    match value {
        SqlValue::Null => 0,
        SqlValue::Int(i @ (0 | 1)) if schema_format >= 4 => 8 + *i as u64,
        SqlValue::Int(i) => int_serial_type(*i).0,
        SqlValue::Real(r) if r.is_nan() => 0,
        SqlValue::Real(_) => 7,
        SqlValue::Text(bytes) => 13 + 2 * bytes.len() as u64,
        SqlValue::Blob(bytes) => 12 + 2 * bytes.len() as u64,
    }
}

#[inline]
fn append_value(out: &mut Vec<u8>, value: &SqlValue, serial: u64) {
    match value {
        SqlValue::Null => {}
        SqlValue::Int(i) => write_int_be(*i, serial, out),
        SqlValue::Real(r) if serial == 7 => out.extend_from_slice(&r.to_bits().to_be_bytes()),
        SqlValue::Real(_) => {}
        SqlValue::Text(bytes) | SqlValue::Blob(bytes) => append_bytes(out, bytes),
    }
}

// WebAssembly has instructions to copy and to fill any number of bytes, but they take as long as
// dozens of others. A few bytes are done sooner in pieces whose sizes are known.

#[inline]
fn append_bytes(out: &mut Vec<u8>, mut bytes: &[u8]) {
    if bytes.len() >= 32 {
        out.extend_from_slice(bytes);
        return;
    }
    out.reserve(bytes.len());
    while let Some((first, rest)) = bytes.split_first_chunk::<8>() {
        out.extend_from_slice(first);
        bytes = rest;
    }
    if let Some((first, rest)) = bytes.split_first_chunk::<4>() {
        out.extend_from_slice(first);
        bytes = rest;
    }
    if let Some((first, rest)) = bytes.split_first_chunk::<2>() {
        out.extend_from_slice(first);
        bytes = rest;
    }
    if let [last] = bytes {
        out.push(*last);
    }
}

#[inline]
fn append_zeros(out: &mut Vec<u8>, count: usize) {
    let end = out.len() + count;
    if count <= 16 {
        out.extend_from_slice(&[0; 16]);
        out.truncate(end);
    } else {
        out.resize(end, 0);
    }
}

#[cfg(test)]
mod tests {
    use xdb_core::value::mem_compare;

    use super::*;
    use crate::write::record::encode_record_with_format;

    #[test]
    fn records_are_the_same_as_those_of_single_rows() {
        let lengths = (0..40).chain([57, 58, 100, 8185, 8186, 9000]);
        let texts = lengths.map(|len| (b'0'..b'z').cycle().take(len).map(char::from).collect());
        let texts: Vec<String> = texts.collect();
        let mut values = vec![
            SqlValue::Null,
            SqlValue::Real(f64::NAN),
            SqlValue::Real(-0.5),
        ];
        values.extend(texts.iter().map(|t| SqlValue::text(t.as_str())));
        values.push(SqlValue::Blob(vec![7; 58].into_boxed_slice()));
        for shift in 0..64 {
            values.extend([1i64 << shift, -1 << shift, !(-1 << shift)].map(SqlValue::Int));
        }
        for format in [1, 4] {
            for width in [0, 1, 3, 126, 127, 128, 200] {
                for start in 0..values.len() {
                    let row = values.iter().cycle().skip(start).take(width);
                    let mut record = b"before".to_vec();
                    append_record(&mut record, row.clone(), format);
                    let row: Vec<SqlValue> = row.cloned().collect();
                    let single = encode_record_with_format(&row, TextEncoding::Utf8, format);
                    assert_eq!(record[6..], single, "{width} values from number {start}");

                    let mut batch = TableBatch::default();
                    batch.push(7, [SqlValue::Null].iter(), format);
                    batch.push(9, row.iter(), format);
                    let (rowid, values) = batch.row(1);
                    let given = row.iter().map(|value| match value {
                        SqlValue::Real(r) if r.is_nan() => &SqlValue::Null,
                        value => value,
                    });
                    assert!(rowid == 9 && values.len() == width);
                    let is_same = |(a, b): (&SqlValue, &SqlValue)| {
                        a.storage_class() == b.storage_class() && mem_compare(a, b, None).is_eq()
                    };
                    assert!(values.iter().zip(given).all(is_same));
                }
            }
        }
    }
}
