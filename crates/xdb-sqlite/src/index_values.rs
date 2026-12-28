//! The different values of an indexed column, without reading all rows that have them.

use std::cmp::Ordering;

use xdb_core::value::{mem_compare, BuiltinCollation, Collation, TextEncoding};
use xdb_core::{Meter, SqlValue};
use xdb_sql::{IndexedValue, SqlResult};

use crate::access::SearchKey;
use crate::btree::SeekOp;
use crate::errors::SqliteError;
use crate::sql::{map_sqlite_err, SqliteSqlCatalog};

/// After this many keys it is time to see whether they are worth looking up.
const FIRST_KEYS: u64 = 8;
/// A key costs as much as reading about half this many rows of the table.
const MIN_ROWS_PER_KEY: u64 = 24;

impl SqliteSqlCatalog<'_> {
    /// See [`xdb_sql::SqlCatalog::values_in_index`].
    pub(crate) fn different_values(
        &self,
        index_name: &str,
        in_row_order: bool,
        with_counts: bool,
        meter: Option<&dyn Meter>,
    ) -> SqlResult<Option<Vec<IndexedValue>>> {
        let Ok(index) = self.db.index(index_name) else {
            return Ok(None);
        };
        let info = index.info();
        let rowid_place = info.key_count;
        if info.partial || rowid_place == 0 {
            return Ok(None);
        }
        let Ok(key_info) = index.key_info(Some(&self.options.collations)) else {
            return Ok(None);
        };
        let mut entries = index.cursor().map_err(map_sqlite_err)?;
        let has_rowid = !index.table().without_rowid;
        if has_rowid && entries.width() != rowid_place + 1 {
            return Ok(None);
        }

        // Among entries with the same key the first one has the lowest rowid.
        let key_len = if has_rowid && in_row_order {
            rowid_place
        } else {
            1
        };
        let binary_fallback = (key_info.encoding != TextEncoding::Utf8)
            .then(|| Collation::builtin(BuiltinCollation::Binary, key_info.encoding));
        let collation = key_info.collations[0].as_ref().or(binary_fallback.as_ref());

        let mut found: Vec<IndexedValue> = Vec::new();
        let mut keys = 0;
        let mut passed = 0;
        let mut more = entries.next().map_err(map_sqlite_err)?;
        while more {
            if keys >= FIRST_KEYS && passed < keys * MIN_ROWS_PER_KEY {
                return Ok(None);
            }
            keys += 1;
            let start: Vec<SqlValue> = (0..key_len)
                .map(|i| entries.value(i).map_err(map_sqlite_err))
                .collect::<SqlResult<_>>()?;
            let first_rowid = if has_rowid {
                let rowid = entries.value(rowid_place).map_err(map_sqlite_err)?;
                rowid.as_i64().ok_or_else(|| {
                    map_sqlite_err(SqliteError::corrupt("index entry without a rowid"))
                })?
            } else {
                found.len() as i64
            };
            // Entries that start with the key count as less than it.
            let Ok(mut key) = SearchKey::new(key_info.clone(), &start, -1) else {
                return Ok(None);
            };
            let (mut count, at_end) = entries
                .pass_on_page(&mut |entry| Ok(entry.compare(&mut key)? < 0))
                .map_err(map_sqlite_err)?;
            if at_end {
                more = true;
            } else if with_counts {
                entries.next().map_err(map_sqlite_err)?;
                count += entries
                    .count_while(|entry| Ok(entry.compare(&mut key)? < 0))
                    .map_err(map_sqlite_err)?;
                more = entries.is_valid();
            } else {
                more = entries
                    .seek_key(&mut key, SeekOp::Gt)
                    .map_err(map_sqlite_err)?;
            }
            passed += count;
            if let Some(m) = meter {
                m.charge_steps(1 + count / 64)?;
            }
            let value = start.into_iter().next().unwrap_or(SqlValue::Null);
            let same = found.last_mut().filter(|last| {
                key_len > 1 && mem_compare(&last.value, &value, collation) == Ordering::Equal
            });
            match same {
                Some(same) => {
                    same.count += count;
                    if first_rowid < same.first_rowid {
                        (same.value, same.first_rowid) = (value, first_rowid);
                    }
                }
                None => found.push(IndexedValue {
                    value,
                    first_rowid,
                    count,
                }),
            }
        }
        found.sort_unstable_by_key(|v| v.first_rowid);
        Ok(Some(found))
    }
}
