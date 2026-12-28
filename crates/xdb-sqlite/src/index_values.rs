//! The different values of an indexed column, without reading all rows that have them.

use xdb_core::Meter;
use xdb_sql::{IndexedValue, SqlResult};

use crate::access::SearchKey;
use crate::btree::SeekOp;
use crate::errors::SqliteError;
use crate::sql::{map_sqlite_err, SqliteSqlCatalog};

/// After this many values it is time to see whether they are worth looking up.
const FIRST_VALUES: usize = 8;
/// A value costs as much as reading about half this many rows of the table.
const MIN_ROWS_PER_VALUE: u64 = 24;

impl SqliteSqlCatalog<'_> {
    /// See [`xdb_sql::SqlCatalog::values_in_index`].
    pub(crate) fn different_values(
        &self,
        index_name: &str,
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

        let mut found: Vec<IndexedValue> = Vec::new();
        let mut passed = 0;
        let mut more = entries.next().map_err(map_sqlite_err)?;
        while more {
            if found.len() >= FIRST_VALUES && passed < found.len() as u64 * MIN_ROWS_PER_VALUE {
                return Ok(None);
            }
            let value = entries.value(0).map_err(map_sqlite_err)?;
            let first_rowid = if has_rowid {
                let rowid = entries.value(rowid_place).map_err(map_sqlite_err)?;
                rowid.as_i64().ok_or_else(|| {
                    map_sqlite_err(SqliteError::corrupt("index entry without a rowid"))
                })?
            } else {
                found.len() as i64
            };
            // Entries that start with the key count as less than it.
            let start = std::slice::from_ref(&value);
            let Ok(mut key) = SearchKey::new(key_info.clone(), start, -1) else {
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
            found.push(IndexedValue {
                value,
                first_rowid,
                count,
            });
        }
        found.sort_unstable_by_key(|v| v.first_rowid);
        Ok(Some(found))
    }
}
