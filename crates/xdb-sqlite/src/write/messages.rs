//! Error text that applications match on, worded exactly as SQLite words it.

use xdb_core::SqlValue;
use xdb_parser::{FromTable, InsertStmt, SelectBody};

use crate::errors::{SqliteError, SqliteResult};
use crate::schema::{IndexInfo, TableInfo};

/// Which key of a table a row collides on: `None` for the rowid, otherwise a `UNIQUE` index or
/// the primary key of a `WITHOUT ROWID` table.
pub(super) type ConflictKey<'a> = Option<&'a IndexInfo>;

pub(super) fn unique_violation(table: &TableInfo, key: ConflictKey<'_>) -> String {
    let column = |name: &str| format!("{}.{name}", table.name);
    let what = match key {
        None => column(table.ipk_column.map_or("rowid", |c| &table.columns[c].name)),
        Some(ix) if ix.columns.iter().any(|c| c.expr.is_some()) => {
            format!("index '{}'", ix.name.replace('\'', "''"))
        }
        Some(ix) => ix.columns[..ix.key_count]
            .iter()
            .map(|c| {
                let col = usize::try_from(c.cid).ok().and_then(|i| table.columns.get(i));
                column(col.map_or("rowid", |c| &c.name))
            })
            .collect::<Vec<_>>()
            .join(", "),
    };
    format!("UNIQUE constraint failed: {what}")
}

/// Error for an `INSERT` that supplies `supplied` values for `expected` columns.
pub(super) fn value_count_error(
    stmt: &InsertStmt,
    table_name: &str,
    expected: usize,
    supplied: usize,
) -> SqliteError {
    if let Some(SelectBody::Values(vals)) = stmt.select.as_ref().map(|s| &s.body) {
        if vals.rows.iter().any(|r| r.items.len() != vals.rows[0].items.len()) {
            return SqliteError::Sql("all VALUES must have the same number of terms".to_string());
        }
    }
    SqliteError::Sql(if stmt.columns.is_some() {
        format!("{supplied} values for {expected} columns")
    } else {
        format!("table {table_name} has {expected} columns but {supplied} values were supplied")
    })
}

/// `no such table` errors include the schema name if the statement does.
pub(super) fn name_missing_table(e: SqliteError, table: &FromTable) -> SqliteError {
    match (e, &table.schema) {
        (SqliteError::Sql(msg), Some(schema)) if msg.starts_with("no such table: ") => {
            SqliteError::Sql(format!("no such table: {}.{}", schema.name, table.name.name))
        }
        (e, _) => e,
    }
}

/// Does SQLite raise this error while preparing a statement? Such a statement never ran, so it
/// leaves `changes()` alone.
pub(super) fn raised_by_prepare(e: &SqliteError) -> bool {
    const PREFIXES: [&str; 6] = [
        "no such ",
        "ambiguous column name",
        "foreign key mismatch",
        "misuse of ",
        "wrong number of arguments",
        "all VALUES must",
    ];
    let SqliteError::Sql(msg) = e else {
        return false;
    };
    PREFIXES.iter().any(|p| msg.starts_with(p))
        || msg.ends_with(" values were supplied")
        || msg.contains(" values for ")
        || msg.contains(" has no column named ")
}

/// Remembers the first `STRICT` type error of a row. SQLite reports it only after the `NOT NULL`
/// checks have passed.
#[derive(Default)]
pub(super) struct DeferredTypeError(Option<SqliteError>);

impl DeferredTypeError {
    /// The checked value, or a stand-in that is not `NULL`.
    pub(super) fn check(&mut self, result: SqliteResult<SqlValue>) -> SqlValue {
        result.unwrap_or_else(|e| {
            self.0.get_or_insert(e);
            SqlValue::Int(0)
        })
    }

    pub(super) fn into_result(self) -> SqliteResult<()> {
        self.0.map_or(Ok(()), Err)
    }
}
