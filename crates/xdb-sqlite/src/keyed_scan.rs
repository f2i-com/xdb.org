//! Index access for `WITHOUT ROWID` tables, and unions of point lookups for any table.
//!
//! A `WITHOUT ROWID` table is stored in the B-tree of its primary key, so a primary-key lookup
//! reads the row where it lands. Its secondary indexes end in the primary-key columns, which are
//! then used to find the row.

use std::cmp::Ordering;
use std::sync::Arc;

use xdb_core::value::{mem_compare, BuiltinCollation, Collation, TextEncoding};
use xdb_core::{Affinity, Meter, SqlValue};
use xdb_sql::{Bound, QueryOptions, ScannedRow, SqlResult, TableScanHint};

use crate::access::{kept_key_info, KeyInfo, SearchKey};
use crate::btree::SeekOp;
use crate::database::{IndexEntryCursor, RowCursor, SqliteDatabase, TableReader};
use crate::errors::SqliteResult;
use crate::schema::{real_read_back, IndexInfo};
use crate::sql::{estimate_vals_bytes, map_sqlite_err, RowShape, ScanMemGuard, SqliteSqlCatalog};

/// Which entries of an index to visit.
enum Probe<'a> {
    /// Leading key columns equal to these values.
    Prefix(&'a [SqlValue]),
    /// Leading key columns equal to any of these lists of values.
    AnyOf(Vec<&'a [SqlValue]>),
    /// Leading key columns equal to these values and the one after them within bounds.
    Range(&'a [SqlValue], &'a Bound, &'a Bound),
}

/// Row plus its primary key (left empty unless the caller has to merge several scans).
type KeyedRow = (Vec<SqlValue>, ScannedRow);

enum KeyCursor {
    /// The table's own primary-key B-tree; `bool` marks `REAL` key columns.
    Table(Box<RowCursor>, Vec<bool>),
    Index(Box<IndexEntryCursor>),
}

impl KeyCursor {
    fn seek(&mut self, key: &mut SearchKey, op: SeekOp) -> SqliteResult<bool> {
        match self {
            KeyCursor::Table(c, _) => c.seek_key(key, op),
            KeyCursor::Index(c) => c.seek_key(key, op),
        }
    }

    fn next(&mut self) -> SqliteResult<bool> {
        match self {
            KeyCursor::Table(c, _) => c.next(),
            KeyCursor::Index(c) => c.next(),
        }
    }

    fn key(&mut self, k: usize) -> SqliteResult<SqlValue> {
        match self {
            KeyCursor::Table(c, real) => {
                let v = c.stored_field(k)?;
                Ok(if real[k] { real_read_back(v) } else { v })
            }
            KeyCursor::Index(c) => c.value(k),
        }
    }
}

/// Does an entry of `idx`, an index of the table of `reader`, begin with `key`? `None` if the index
/// cannot tell.
pub(crate) fn index_has_key(
    db: &SqliteDatabase,
    reader: &TableReader,
    idx: &IndexInfo,
    key: &[SqlValue],
    options: &QueryOptions,
) -> SqlResult<Option<bool>> {
    if idx.partial || key.is_empty() || key.len() > idx.key_count {
        return Ok(None);
    }
    let Ok(key_info) = kept_key_info(idx, db.encoding(), Some(&options.collations)) else {
        return Ok(None);
    };
    let mut cur = if idx.without_rowid_primary_key {
        KeyCursor::Table(
            Box::new(reader.cursor_cids(&[]).map_err(map_sqlite_err)?),
            real_key_columns(reader, idx),
        )
    } else {
        let Ok(index) = db.index(&idx.name) else {
            return Ok(None);
        };
        KeyCursor::Index(Box::new(index.cursor().map_err(map_sqlite_err)?))
    };
    let mut found = false;
    let mut visit = |_: &mut KeyCursor| {
        found = true;
        Ok(())
    };
    let done = visit_prefix(&mut cur, &key_info, key, options.meter.as_deref(), &mut visit)?;
    Ok(done.then_some(found))
}

fn real_key_columns(reader: &TableReader, idx: &IndexInfo) -> Vec<bool> {
    idx.columns
        .iter()
        .map(|c| {
            usize::try_from(c.cid)
                .is_ok_and(|cid| reader.info().columns[cid].affinity == Affinity::Real)
        })
        .collect()
}

impl SqliteSqlCatalog<'_> {
    /// Rows of a `WITHOUT ROWID` table selected by an index hint; `None` to fall back to a scan.
    pub(crate) fn try_without_rowid_scan(
        &self,
        reader: &TableReader,
        hint: &TableScanHint,
        stored_cids: &[usize],
        shape: RowShape<'_>,
        meter: Option<&dyn Meter>,
    ) -> SqlResult<Option<Vec<ScannedRow>>> {
        Ok(self
            .without_rowid_rows(reader, hint, stored_cids, shape, meter, false)?
            .map(|rows| rows.into_iter().map(|(_, r)| r).collect()))
    }

    fn without_rowid_rows(
        &self,
        reader: &TableReader,
        hint: &TableScanHint,
        stored_cids: &[usize],
        shape: RowShape<'_>,
        meter: Option<&dyn Meter>,
        want_keys: bool,
    ) -> SqlResult<Option<Vec<KeyedRow>>> {
        let (index_name, probe) = match hint {
            TableScanHint::IndexEq { index_name, values } if !values.is_empty() => {
                (index_name, Probe::Prefix(values))
            }
            TableScanHint::IndexIn { index_name, values } => {
                let keys = values.iter().map(std::slice::from_ref).collect();
                (index_name, Probe::AnyOf(keys))
            }
            TableScanHint::IndexInKeys { index_name, keys } => {
                (index_name, Probe::AnyOf(keys.iter().map(Vec::as_slice).collect()))
            }
            TableScanHint::IndexRange {
                index_name,
                low,
                high,
                ..
            } => (index_name, Probe::Range(&[], low, high)),
            TableScanHint::IndexEqRange {
                index_name,
                values,
                low,
                high,
                ..
            } => (index_name, Probe::Range(values, low, high)),
            _ => return Ok(None),
        };
        let info = reader.info();
        let Some(pk) = info.indexes.iter().find(|ix| ix.without_rowid_primary_key) else {
            return Ok(None);
        };
        let Some(idx) = info
            .indexes
            .iter()
            .find(|ix| ix.name.eq_ignore_ascii_case(index_name))
        else {
            return Ok(None);
        };
        if idx.partial || idx.key_count == 0 {
            return Ok(None);
        }
        let encoding = self.db.encoding();
        let registry = Some(&self.options.collations);
        let (Ok(key_info), Ok(pk_info)) = (
            kept_key_info(idx, encoding, registry),
            kept_key_info(pk, encoding, registry),
        ) else {
            return Ok(None);
        };

        let mut rows_cur = reader.cursor_cids(stored_cids).map_err(map_sqlite_err)?;
        let is_pk = idx.without_rowid_primary_key;
        // Where each primary-key column sits in an entry of the index being read.
        let mut pk_slots = Vec::with_capacity(pk.key_count);
        for (k, col) in pk.columns[..pk.key_count].iter().enumerate() {
            if is_pk {
                pk_slots.push(k);
                continue;
            }
            let Some(slot) = idx.columns.iter().position(|c| {
                c.cid == col.cid && c.collation.eq_ignore_ascii_case(&col.collation)
            }) else {
                return Ok(None);
            };
            pk_slots.push(slot);
        }
        let mut cur = if is_pk {
            KeyCursor::Table(
                Box::new(reader.cursor_cids(stored_cids).map_err(map_sqlite_err)?),
                real_key_columns(reader, idx),
            )
        } else {
            let Ok(r) = self.db.index(&idx.name) else {
                return Ok(None);
            };
            KeyCursor::Index(Box::new(r.cursor().map_err(map_sqlite_err)?))
        };

        // Where a secondary index has each of the wanted columns, if it has them all: then the
        // entries are enough.
        let covered: Option<Vec<usize>> = stored_cids
            .iter()
            .map(|&cid| {
                idx.columns
                    .iter()
                    .position(|c| usize::try_from(c.cid) == Ok(cid))
            })
            .collect::<Option<_>>()
            .filter(|_| !is_pk);
        let pk_real = real_key_columns(reader, pk);
        let mut mem = ScanMemGuard::new(meter);
        let mut out: Vec<KeyedRow> = Vec::new();
        let mut emit = |cur: &mut KeyCursor| -> SqlResult<()> {
            let mut pk_vals = Vec::new();
            if want_keys || (!is_pk && covered.is_none()) {
                for &slot in &pk_slots {
                    pk_vals.push(cur.key(slot).map_err(map_sqlite_err)?);
                }
            }
            let row_cur = match (cur, &covered) {
                (KeyCursor::Table(c, _), _) => c,
                (KeyCursor::Index(entry), Some(places)) => {
                    let mut values = vec![SqlValue::Null; shape.0];
                    for (&place, &cid) in places.iter().zip(stored_cids) {
                        values[cid] = entry.value(place).map_err(map_sqlite_err)?;
                    }
                    if meter.is_some() {
                        mem.reserve(estimate_vals_bytes(&values))?;
                    }
                    let row = ScannedRow {
                        rowid: None,
                        values,
                    };
                    out.push((pk_vals, row));
                    return Ok(());
                }
                (KeyCursor::Index(_), None) => {
                    let mut key =
                        SearchKey::new(pk_info.clone(), &pk_vals, 1).map_err(map_sqlite_err)?;
                    if !rows_cur
                        .seek_key(&mut key, SeekOp::Ge)
                        .map_err(map_sqlite_err)?
                    {
                        return Ok(());
                    }
                    for (k, want) in pk_vals.iter().enumerate() {
                        let got = rows_cur.stored_field(k).map_err(map_sqlite_err)?;
                        let got = if pk_real[k] { real_read_back(got) } else { got };
                        if compare_key(&pk_info, k, &got, want) != Ordering::Equal {
                            return Ok(());
                        }
                    }
                    &mut rows_cur
                }
            };
            let values = Self::decode_cursor_row(row_cur, shape)?;
            if meter.is_some() {
                mem.reserve(estimate_vals_bytes(&values))?;
            }
            out.push((
                pk_vals,
                ScannedRow {
                    rowid: None,
                    values,
                },
            ));
            Ok(())
        };

        match probe {
            Probe::Prefix(vals) => {
                if !visit_prefix(&mut cur, &key_info, vals, meter, &mut emit)? {
                    return Ok(None);
                }
            }
            Probe::AnyOf(mut keys) => {
                if keys.iter().any(|k| k.is_empty() || k.len() > idx.key_count) {
                    return Ok(None);
                }
                let compare = |a: &&[SqlValue], b: &&[SqlValue]| {
                    let columns = a.iter().zip(*b).enumerate();
                    columns
                        .map(|(k, (a, b))| compare_key(&key_info, k, a, b))
                        .find(|o| *o != Ordering::Equal)
                        .unwrap_or(Ordering::Equal)
                };
                keys.sort_by(compare);
                keys.dedup_by(|a, b| compare(a, b) == Ordering::Equal);
                for key in keys {
                    if !visit_prefix(&mut cur, &key_info, key, meter, &mut emit)? {
                        return Ok(None);
                    }
                }
            }
            Probe::Range(prefix, low, high) => {
                if prefix.len() >= idx.key_count
                    || !visit_range(&mut cur, &key_info, prefix, low, high, meter, &mut emit)?
                {
                    return Ok(None);
                }
            }
        }
        Ok(Some(out))
    }

    /// Union of several point lookups in table order, each row once. `None` to fall back.
    pub(crate) fn try_union_scan(
        &self,
        reader: &TableReader,
        hints: &[TableScanHint],
        stored_cids: &[usize],
        shape: RowShape<'_>,
        meter: Option<&dyn Meter>,
    ) -> SqlResult<Option<Vec<ScannedRow>>> {
        let info = reader.info();
        if !info.without_rowid {
            let mut rows = Vec::new();
            for h in hints {
                rows.extend(self.collect_raw_rows(reader, h, stored_cids, shape, meter)?);
            }
            rows.sort_by_key(|r| r.rowid);
            rows.dedup_by_key(|r| r.rowid);
            return Ok(Some(rows));
        }
        let Some(pk) = info.indexes.iter().find(|ix| ix.without_rowid_primary_key) else {
            return Ok(None);
        };
        let Ok(pk_info) =
            kept_key_info(pk, self.db.encoding(), Some(&self.options.collations))
        else {
            return Ok(None);
        };
        let mut rows: Vec<KeyedRow> = Vec::new();
        for h in hints {
            match h {
                TableScanHint::Empty => {}
                TableScanHint::Union { .. } => return Ok(None),
                _ => match self.without_rowid_rows(reader, h, stored_cids, shape, meter, true)? {
                    Some(r) => rows.extend(r),
                    None => return Ok(None),
                },
            }
        }
        let by_key = |a: &KeyedRow, b: &KeyedRow| {
            (0..pk.key_count)
                .map(|k| {
                    let o = compare_key(&pk_info, k, &a.0[k], &b.0[k]);
                    if pk_info.desc[k] {
                        o.reverse()
                    } else {
                        o
                    }
                })
                .find(|o| *o != Ordering::Equal)
                .unwrap_or(Ordering::Equal)
        };
        rows.sort_by(by_key);
        rows.dedup_by(|a, b| by_key(a, b) == Ordering::Equal);
        Ok(Some(rows.into_iter().map(|(_, r)| r).collect()))
    }
}

/// Compare two values as key column `k` does, ignoring its direction.
fn compare_key(info: &KeyInfo, k: usize, a: &SqlValue, b: &SqlValue) -> Ordering {
    match &info.collations[k] {
        Some(c) => mem_compare(a, b, Some(c)),
        None if info.encoding == TextEncoding::Utf8 => mem_compare(a, b, None),
        None => {
            let binary = Collation::builtin(BuiltinCollation::Binary, info.encoding);
            mem_compare(a, b, Some(&binary))
        }
    }
}

fn charge(meter: Option<&dyn Meter>) -> SqlResult<()> {
    if let Some(m) = meter {
        m.charge_steps(1)?;
    }
    Ok(())
}

/// Visit entries whose leading columns equal `prefix`. `false` if such a key cannot be built.
fn visit_prefix(
    cur: &mut KeyCursor,
    info: &Arc<KeyInfo>,
    prefix: &[SqlValue],
    meter: Option<&dyn Meter>,
    emit: &mut dyn FnMut(&mut KeyCursor) -> SqlResult<()>,
) -> SqlResult<bool> {
    let Ok(mut key) = SearchKey::new(info.clone(), prefix, 1) else {
        return Ok(false);
    };
    let mut valid = cur.seek(&mut key, SeekOp::Ge).map_err(map_sqlite_err)?;
    while valid {
        charge(meter)?;
        for (k, want) in prefix.iter().enumerate() {
            let got = cur.key(k).map_err(map_sqlite_err)?;
            if compare_key(info, k, &got, want) != Ordering::Equal {
                return Ok(true);
            }
        }
        emit(cur)?;
        valid = cur.next().map_err(map_sqlite_err)?;
    }
    Ok(true)
}

/// Visit entries whose leading columns equal `prefix` and whose next one lies within the bounds;
/// `NULL` never does.
fn visit_range(
    cur: &mut KeyCursor,
    info: &Arc<KeyInfo>,
    prefix: &[SqlValue],
    low: &Bound,
    high: &Bound,
    meter: Option<&dyn Meter>,
    emit: &mut dyn FnMut(&mut KeyCursor) -> SqlResult<()>,
) -> SqlResult<bool> {
    let n = prefix.len();
    let desc = info.desc.get(n).copied().unwrap_or(false);
    let (start, stop) = if desc { (high, low) } else { (low, high) };
    let mut start_key = prefix.to_vec();
    if let Bound::Included(v) | Bound::Excluded(v) = start {
        start_key.push(v.clone());
    }
    let mut valid = if start_key.is_empty() {
        cur.next().map_err(map_sqlite_err)?
    } else {
        let (rc, op) = if matches!(start, Bound::Excluded(_)) {
            (-1, SeekOp::Gt)
        } else {
            (1, SeekOp::Ge)
        };
        let Ok(mut key) = SearchKey::new(info.clone(), &start_key, rc) else {
            return Ok(false);
        };
        cur.seek(&mut key, op).map_err(map_sqlite_err)?
    };
    while valid {
        charge(meter)?;
        for (k, want) in prefix.iter().enumerate() {
            let got = cur.key(k).map_err(map_sqlite_err)?;
            if compare_key(info, k, &got, want) != Ordering::Equal {
                return Ok(true);
            }
        }
        let k0 = cur.key(n).map_err(map_sqlite_err)?;
        if k0.is_null() {
            // `NULL` sorts first, so in a descending index nothing after it can match.
            if desc {
                break;
            }
        } else {
            let past = |v: &SqlValue| {
                let o = compare_key(info, n, &k0, v);
                if desc {
                    o.reverse()
                } else {
                    o
                }
            };
            let done = match stop {
                Bound::Unbounded => false,
                Bound::Included(v) => past(v) == Ordering::Greater,
                Bound::Excluded(v) => past(v) != Ordering::Less,
            };
            if done {
                break;
            }
            emit(cur)?;
        }
        valid = cur.next().map_err(map_sqlite_err)?;
    }
    Ok(true)
}
