//! Storage-agnostic read catalog traits, query parameters/options/results, and an
//! in-memory catalog (`MemoryCatalog`) for standalone SQL execution and testing.

use std::collections::HashMap;
use std::sync::Arc;

use xdb_core::value::CollationRegistry;
use xdb_core::{Affinity, Meter, SqlValue};
use xdb_parser::Dialect;

use crate::column_tests::ColumnTest;
use crate::errors::{SqlError, SqlResult};
use crate::shared_str::SharedStr;
use crate::functions::{current_julian_ms, FunctionLimits, FunctionRegistry, TableValuedResult};

/// Column metadata exposed by a [`SqlCatalog`] table.
#[derive(Debug, Clone)]
pub struct ColumnMeta {
    pub name: SharedStr,
    pub affinity: Affinity,
    pub collation: SharedStr,
    /// True for `GENERATED ALWAYS AS (...) VIRTUAL` or `STORED` columns.
    pub is_generated: bool,
    /// True when the column is hidden from `SELECT *` (SQLite hidden columns).
    pub is_hidden: bool,
}

impl ColumnMeta {
    pub fn simple(name: impl Into<SharedStr>, affinity: Affinity) -> Self {
        Self {
            name: name.into(),
            affinity,
            collation: SharedStr::BINARY,
            is_generated: false,
            is_hidden: false,
        }
    }
}

/// Secondary index metadata exposed to the query planner for optional index seeks.
#[derive(Debug, Clone)]
pub struct IndexMeta {
    pub name: String,
    pub unique: bool,
    /// Table column indices covered by the index keys (`None` for expression keys).
    pub key_columns: Vec<Option<usize>>,
    /// Collation name for each key column.
    pub key_collations: Vec<String>,
    /// True if descending (`DESC`) for each key column.
    pub key_desc: Vec<bool>,
    /// True if this is a partial index (`WHERE ...`) — planner skips pushdown unless matched.
    pub partial: bool,
    /// Optional partial-index `WHERE` predicate AST (for `INDEXED BY` validation and pushdown).
    pub where_clause: Option<xdb_parser::Expr>,
}

/// Table metadata exposed by a [`SqlCatalog`].
#[derive(Debug, Clone)]
pub struct TableMeta {
    pub name: String,
    pub columns: Vec<ColumnMeta>,
    /// True for normal rowid tables (`WITHOUT ROWID` tables have `has_rowid = false`).
    pub has_rowid: bool,
    /// Column index of the `INTEGER PRIMARY KEY` alias for `rowid`, if any.
    pub ipk_column: Option<usize>,
    /// Secondary indexes available on this table.
    pub indexes: Vec<IndexMeta>,
}

/// View metadata exposed by a [`SqlCatalog`].
#[derive(Debug, Clone)]
pub struct ViewMeta {
    pub name: String,
    /// The `SELECT` SQL defining the view (full `CREATE VIEW ... AS <select>` or raw `<select>`).
    pub select_sql: String,
    /// Optional explicit view column names from `CREATE VIEW v(c1, c2) AS ...`.
    pub columns: Option<Vec<String>>,
}

/// Range bound for rowid or secondary-index pushdown.
#[derive(Debug, Clone)]
pub enum Bound {
    Unbounded,
    Included(SqlValue),
    Excluded(SqlValue),
}

impl Bound {
    /// Put the value of the bound at the end of `key`, and those of its tail after it. Returns
    /// whether an entry that has all of them is within the bound.
    pub fn push_to(&self, tail: Option<&BoundTail>, key: &mut Vec<SqlValue>) -> bool {
        let (Self::Included(value) | Self::Excluded(value)) = self else {
            return true;
        };
        key.push(value.clone());
        match (self, tail) {
            (Self::Excluded(_), _) => false,
            (_, Some(tail)) => {
                key.extend_from_slice(&tail.values);
                tail.included
            }
            (_, None) => true,
        }
    }
}

/// Where a range begins or ends among the entries that have the value of its [`Bound::Included`]:
/// values of the columns after it. `(a, b) > (1, 2)` is the range `a >= 1` with the tail 2.
#[derive(Debug, Clone)]
pub struct BoundTail {
    pub values: Vec<SqlValue>,
    /// Entries that have all of the values are within the range.
    pub included: bool,
}

/// The tails of both bounds of a range. A scan that does not use them finds too many rows, which
/// is allowed.
#[derive(Debug, Clone, Default)]
pub struct Tails {
    pub low: Option<BoundTail>,
    pub high: Option<BoundTail>,
}

/// Optional access hint produced by the planner from simple `WHERE` predicates.
#[derive(Debug, Clone, Default)]
pub enum TableScanHint {
    #[default]
    FullScan,
    /// Rowid point lookup or range (`rowid = ?`, `rowid >= ? AND rowid <= ?`).
    RowidRange {
        low: Bound,
        high: Bound,
    },
    /// Rowid set lookup (`rowid IN (?, ?, ...)`).
    RowidIn {
        values: Vec<i64>,
    },
    /// Secondary index equality prefix on `(index_name, leading key values)`.
    IndexEq {
        index_name: String,
        values: Vec<SqlValue>,
    },
    /// Secondary index range scan on the leading key column (`col >= ? AND col <= ?`).
    IndexRange {
        index_name: String,
        low: Bound,
        high: Bound,
        tails: Tails,
    },
    /// Equality with the leading key values of an index and a range of the key column after them,
    /// or of the rowid if that was the last one. Like [`Self::IndexRange`], it never includes `NULL`.
    IndexEqRange {
        index_name: String,
        values: Vec<SqlValue>,
        low: Bound,
        high: Bound,
        tails: Tails,
    },
    /// Secondary index IN lookup on the leading key column (`col IN (?, ?, ...)`).
    IndexIn {
        index_name: String,
        values: Vec<SqlValue>,
    },
    /// The leading key columns of an index equal any of these lists of values, which all have the
    /// same length (`(a, b) IN (VALUES (?, ?), ...)`).
    IndexInKeys {
        index_name: String,
        keys: Vec<Vec<SqlValue>>,
    },
    /// No row can match (`col = NULL`).
    Empty,
    /// Rows found by any of several point lookups (`a = ? OR b = ?`), without duplicates and in
    /// table order.
    Union {
        hints: Vec<TableScanHint>,
    },
    /// Ordered rowid scan capped at `limit` rows (`ORDER BY rowid [ASC|DESC] LIMIT k` or `LIMIT k`).
    RowidOrder {
        desc: bool,
        limit: usize,
    },
    /// Ordered secondary-index scan capped at `limit` rows (`ORDER BY col [ASC|DESC] LIMIT k`).
    IndexOrder {
        index_name: String,
        desc: bool,
        limit: usize,
    },
    /// Unindexed single-column Top-K scan capped at `limit` rows (`ORDER BY col [ASC|DESC] LIMIT k`).
    /// Storage decodes only the sort column per row and decodes remaining needed columns only for
    /// rows entering the bounded Top-K heap.
    TopK {
        col_idx: usize,
        desc: bool,
        nulls_first: bool,
        collation: String,
        limit: usize,
    },
}

/// Called with the rowid and the values of each row; `false` ends the scan.
pub type VisitRow<'v> = dyn FnMut(Option<i64>, &[SqlValue]) -> SqlResult<bool> + 'v;

/// Lookups in one table with the same columns every time.
pub trait PreparedLookup {
    /// Visit the rows that `hint` describes, and no others. It is the one the lookup was prepared
    /// with except for the values in it. None of them is NULL.
    fn visit(
        &mut self,
        hint: &TableScanHint,
        meter: Option<&dyn Meter>,
        visit: &mut VisitRow<'_>,
    ) -> SqlResult<()>;

    /// The number of rows [`Self::visit`] would visit. `None` if it takes a visit to know.
    fn count(
        &mut self,
        _hint: &TableScanHint,
        _meter: Option<&dyn Meter>,
    ) -> SqlResult<Option<u64>> {
        Ok(None)
    }
}

/// Row order asked of [`SqlCatalog::visit_table_ordered`]. `NULL` sorts lowest.
#[derive(Debug, Clone, Copy)]
pub struct RowOrder<'a> {
    /// Table column index, or `None` for the rowid.
    pub column: Option<usize>,
    pub collation: &'a str,
    pub desc: bool,
}

/// A value of an indexed column, from [`SqlCatalog::values_in_index`].
#[derive(Debug, Clone)]
pub struct IndexedValue {
    pub value: SqlValue,
    /// The first row that has the value, if the rows were asked for in order or the index has only
    /// this column. In a table without rowids, the number of the value in the index.
    pub first_rowid: i64,
    /// How many rows have it. Only right if that was asked for.
    pub count: u64,
}

/// One scanned row returned by [`SqlCatalog::scan_table`].
#[derive(Debug, Clone)]
pub struct ScannedRow {
    pub rowid: Option<i64>,
    pub values: Vec<SqlValue>,
}

/// Read-only storage catalog trait implemented by `xdb-sqlite` (or [`MemoryCatalog`]).
pub trait SqlCatalog {
    /// Look up a table by name (ASCII case-insensitive). `schema` is `None` or e.g. `"main"`.
    fn get_table(&self, schema: Option<&str>, name: &str) -> SqlResult<Option<TableMeta>>;

    /// Shared-ownership table metadata lookup (avoids cloning `TableMeta` on every query).
    fn get_table_arc(&self, schema: Option<&str>, name: &str) -> SqlResult<Option<Arc<TableMeta>>> {
        self.get_table(schema, name).map(|opt| opt.map(Arc::new))
    }

    /// Look up a view by name (ASCII case-insensitive).
    fn get_view(&self, schema: Option<&str>, name: &str) -> SqlResult<Option<ViewMeta>> {
        let _ = (schema, name);
        Ok(None)
    }

    /// Optional `WITHOUT ROWID` primary-key index metadata. Scan hints may name this index too.
    fn get_without_rowid_pk(&self, schema: Option<&str>, name: &str) -> SqlResult<Option<IndexMeta>> {
        let _ = (schema, name);
        Ok(None)
    }

    /// Returns true if `name` is a catalog-provided table-valued function (e.g. `pragma_*`).
    fn has_table_valued_function(&self, name: &str) -> bool {
        let _ = name;
        false
    }

    /// Scan rows of a table. `needed_columns` is `None` for all columns or a list of column
    /// indices that will actually be referenced (the returned `ScannedRow.values` always has
    /// length `table.columns.len()`, with unrequested columns allowed to be `SqlValue::Null`).
    fn scan_table(
        &self,
        schema: Option<&str>,
        name: &str,
        hint: &TableScanHint,
        needed_columns: Option<&[usize]>,
        meter: Option<&dyn Meter>,
    ) -> SqlResult<Vec<ScannedRow>>;

    /// Stream rows of a table into a callback without materializing a full `Vec<ScannedRow>`.
    /// Returning `Ok(false)` stops the scan early. `values` always has length `table.columns.len()`,
    /// with unrequested columns allowed to be `SqlValue::Null`.
    #[allow(clippy::type_complexity)]
    fn visit_table(
        &self,
        schema: Option<&str>,
        name: &str,
        hint: &TableScanHint,
        needed_columns: Option<&[usize]>,
        meter: Option<&dyn Meter>,
        visit: &mut dyn FnMut(Option<i64>, &[SqlValue]) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        let rows = self.scan_table(schema, name, hint, needed_columns, meter)?;
        for row in rows {
            if !visit(row.rowid, &row.values)? {
                break;
            }
        }
        Ok(())
    }

    /// Like [`Self::visit_table`], but rows that fail one of `tests` may be left out. That costs a
    /// step for the row and those of the test.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn visit_table_where(
        &self,
        schema: Option<&str>,
        name: &str,
        hint: &TableScanHint,
        _tests: &[ColumnTest],
        needed_columns: Option<&[usize]>,
        meter: Option<&dyn Meter>,
        visit: &mut dyn FnMut(Option<i64>, &[SqlValue]) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        self.visit_table(schema, name, hint, needed_columns, meter, visit)
    }

    /// Visit the rows that `hint`, a lookup in an index, describes, and no others. Those that fail
    /// one of `tests` may be left out, as in [`Self::visit_table_where`]. Returns `false`, having
    /// visited nothing, if storage cannot do that.
    #[allow(clippy::too_many_arguments)]
    fn visit_lookup(
        &self,
        _schema: Option<&str>,
        _name: &str,
        _hint: &TableScanHint,
        _tests: &[ColumnTest],
        _needed_columns: Option<&[usize]>,
        _meter: Option<&dyn Meter>,
        _visit: &mut VisitRow<'_>,
    ) -> SqlResult<bool> {
        Ok(false)
    }

    /// Get ready for many lookups that differ only in the values of `hint`. `None` if there is
    /// nothing to gain, or if the rows would not come in `order`.
    fn prepare_lookup(
        &self,
        _schema: Option<&str>,
        _name: &str,
        _hint: &TableScanHint,
        _order: Option<&RowOrder<'_>>,
        _needed_columns: &[usize],
    ) -> Option<Box<dyn PreparedLookup + '_>> {
        None
    }

    /// Like [`Self::visit_table`], but with rows in `order`, so that the caller may stop at a
    /// `LIMIT`. The first `skip` rows, those before an `OFFSET`, are left out. An `IndexOrder` hint only names the index to walk from end to end. Returns
    /// `false`, having visited nothing, if storage cannot deliver that order.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn visit_table_ordered(
        &self,
        _schema: Option<&str>,
        _name: &str,
        _hint: &TableScanHint,
        _order: &RowOrder<'_>,
        _skip: usize,
        _needed_columns: Option<&[usize]>,
        _meter: Option<&dyn Meter>,
        _visit: &mut dyn FnMut(Option<i64>, &[SqlValue]) -> SqlResult<bool>,
    ) -> SqlResult<bool> {
        Ok(false)
    }

    /// Number of rows of an `IndexEq`, `IndexRange` or `IndexEqRange`. `None` if storage would
    /// have to visit them for that.
    fn count_hinted_rows(
        &self,
        _schema: Option<&str>,
        _name: &str,
        _hint: &TableScanHint,
        _meter: Option<&dyn Meter>,
    ) -> SqlResult<Option<u64>> {
        Ok(None)
    }

    /// The different values of the first column of an index, in the order of the first rows that
    /// have them if that is asked for or if the index has no more columns. `None` if storage cannot
    /// tell, or if there are so many keys that this is no faster than reading the table.
    fn values_in_index(
        &self,
        _schema: Option<&str>,
        _index_name: &str,
        _in_row_order: bool,
        _with_counts: bool,
        _meter: Option<&dyn Meter>,
    ) -> SqlResult<Option<Vec<IndexedValue>>> {
        Ok(None)
    }

    /// Optional fast path for `SELECT count(*) FROM table` without decoding row payloads.
    /// Returns `Ok(None)` to fall back to `scan_table`.
    fn count_table_rows(
        &self,
        schema: Option<&str>,
        name: &str,
        meter: Option<&dyn Meter>,
    ) -> SqlResult<Option<u64>> {
        let _ = (schema, name, meter);
        Ok(None)
    }

    /// Cheap guess at a table's row count (a few page reads), used only to choose between plans.
    fn estimate_table_rows(&self, schema: Option<&str>, name: &str) -> Option<u64> {
        let _ = (schema, name);
        None
    }

    /// Resolve a catalog-provided table-valued function (e.g., `pragma_table_info('t')`).
    /// Return `Ok(None)` to fall back to built-in TVFs (`json_each`, `json_tree`, `generate_series`).
    fn call_tvf(
        &self,
        schema: Option<&str>,
        name: &str,
        args: &[SqlValue],
        meter: Option<&dyn Meter>,
    ) -> SqlResult<Option<TableValuedResult>> {
        let _ = (schema, name, args, meter);
        Ok(None)
    }
}

/// Bound SQL query parameters (`?`, `?NNN`, `:name`, `@name`, `$name`).
#[derive(Debug, Clone, Default)]
pub struct QueryParams {
    /// 1-based positional bindings (`params[0]` is `?1`).
    pub positional: Vec<SqlValue>,
    /// Named bindings keyed by exact token text (e.g. `":id"`, `"@x"`, `"$v"`) or bare name (`"id"`).
    pub named: HashMap<String, SqlValue>,
}

static NULL_PARAM_VALUE: SqlValue = SqlValue::Null;

impl QueryParams {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn positional(values: impl Into<Vec<SqlValue>>) -> Self {
        Self {
            positional: values.into(),
            named: HashMap::new(),
        }
    }

    pub fn with_named(mut self, name: impl Into<String>, value: SqlValue) -> Self {
        self.named.insert(name.into(), value);
        self
    }

    /// Borrowed version of [`QueryParams::resolve`]: resolves a parsed SQLite variable without
    /// cloning `Text`/`Blob` values. Normalizes `SqlValue::Real(NaN)` to `SqlValue::Null`.
    #[inline]
    pub fn resolve_ref(&self, index: usize, text: &str) -> &SqlValue {
        let raw = if !text.is_empty() && !text.starts_with('?') {
            if let Some(v) = self.named.get(text) {
                Some(v)
            } else if let Some(bare) = text.get(1..) {
                self.named.get(bare)
            } else {
                None
            }
        } else {
            None
        }
        .or_else(|| {
            if index >= 1 {
                self.positional.get(index - 1)
            } else {
                None
            }
        });
        match raw {
            Some(SqlValue::Real(r)) if r.is_nan() => &NULL_PARAM_VALUE,
            Some(v) => v,
            None => &NULL_PARAM_VALUE,
        }
    }

    /// Resolve a parsed SQLite variable (`index` is 1-based, `text` is e.g. `"?"`, `"?2"`, `":foo"`).
    /// Normalizes `SqlValue::Real(NaN)` to `SqlValue::Null` (matching SQLite `sqlite3_bind_double`).
    pub fn resolve(&self, index: usize, text: &str) -> SqlValue {
        self.resolve_ref(index, text).clone()
    }
}

/// How long a recursive CTE may run when its rows are all needed. SQLite has no limit and would run
/// out of memory; with a meter, its step and memory limits usually end the query first.
pub const DEFAULT_MAX_CTE_ITERATIONS: usize = 2_000_000;

/// Execution options for SQL queries.
#[derive(Debug, Clone)]
pub struct QueryOptions {
    pub dialect: Dialect,
    pub limits: FunctionLimits,
    pub functions: FunctionRegistry,
    pub collations: CollationRegistry,
    pub meter: Option<Arc<dyn Meter>>,
    /// Statement UTC timestamp in Julian-day milliseconds (`None` = current time / deterministic WASM epoch).
    pub now_julian_ms: Option<i64>,
    /// Deterministic local timezone offset in minutes for `'localtime'` / `'utc'`.
    pub local_tz_offset_minutes: i32,
    /// Double-quoted string literal fallback (SQLite `DQS_DML`, false by default).
    pub dqs: bool,
    /// Case-sensitive `LIKE` (`PRAGMA case_sensitive_like`, false by default).
    pub case_sensitive_like: bool,
    /// Max recursive CTE iterations (guard against runaway recursion even without a meter).
    pub max_cte_iterations: usize,
    /// Connection counters for `changes()`, `total_changes()`, `last_insert_rowid()`.
    pub changes: i64,
    pub total_changes: i64,
    pub last_insert_rowid: i64,
    /// True when executing expressions/queries inside a `CREATE TRIGGER` program (enables `RAISE()`).
    pub in_trigger: bool,
    /// All names in the statement are known to be right, because it has been run before and the
    /// schema is still the same.
    pub names_checked: bool,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            dialect: Dialect::Sqlite,
            limits: FunctionLimits::default(),
            functions: FunctionRegistry::new(),
            collations: CollationRegistry::new(xdb_core::TextEncoding::Utf8),
            meter: None,
            now_julian_ms: None,
            local_tz_offset_minutes: 0,
            dqs: false,
            case_sensitive_like: false,
            max_cte_iterations: DEFAULT_MAX_CTE_ITERATIONS,
            changes: 0,
            total_changes: 0,
            last_insert_rowid: 0,
            in_trigger: false,
            names_checked: false,
        }
    }
}

impl QueryOptions {
    pub fn effective_now_julian_ms(&self) -> i64 {
        self.now_julian_ms.unwrap_or_else(current_julian_ms)
    }
}

/// Tabular output of a `SELECT` query.
#[derive(Debug, Clone, Default)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqlValue>>,
}

/// Simple in-memory [`SqlCatalog`] for standalone SQL queries and tests.
#[derive(Debug, Default)]
pub struct MemoryCatalog {
    tables: HashMap<String, (TableMeta, Vec<ScannedRow>)>,
    views: HashMap<String, ViewMeta>,
}

impl MemoryCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_table(
        &mut self,
        name: impl Into<String>,
        columns: Vec<ColumnMeta>,
        rows: Vec<Vec<SqlValue>>,
    ) {
        let name = name.into();
        let meta = TableMeta {
            name: name.clone(),
            columns,
            has_rowid: true,
            ipk_column: None,
            indexes: Vec::new(),
        };
        let scanned = rows
            .into_iter()
            .enumerate()
            .map(|(i, values)| ScannedRow {
                rowid: Some((i + 1) as i64),
                values,
            })
            .collect();
        self.tables.insert(name.to_ascii_lowercase(), (meta, scanned));
    }

    pub fn add_table_with_meta(&mut self, meta: TableMeta, rows: Vec<ScannedRow>) {
        self.tables
            .insert(meta.name.to_ascii_lowercase(), (meta, rows));
    }

    pub fn add_view(
        &mut self,
        name: impl Into<String>,
        select_sql: impl Into<String>,
        columns: Option<Vec<String>>,
    ) {
        let name = name.into();
        self.views.insert(
            name.to_ascii_lowercase(),
            ViewMeta {
                name,
                select_sql: select_sql.into(),
                columns,
            },
        );
    }
}

impl SqlCatalog for MemoryCatalog {
    fn get_table(&self, schema: Option<&str>, name: &str) -> SqlResult<Option<TableMeta>> {
        if let Some(s) = schema {
            if !s.eq_ignore_ascii_case("main") && !s.eq_ignore_ascii_case("temp") {
                return Ok(None);
            }
        }
        Ok(self
            .tables
            .get(&name.to_ascii_lowercase())
            .map(|(m, _)| m.clone()))
    }

    fn get_view(&self, schema: Option<&str>, name: &str) -> SqlResult<Option<ViewMeta>> {
        if let Some(s) = schema {
            if !s.eq_ignore_ascii_case("main") && !s.eq_ignore_ascii_case("temp") {
                return Ok(None);
            }
        }
        Ok(self.views.get(&name.to_ascii_lowercase()).cloned())
    }

    fn scan_table(
        &self,
        _schema: Option<&str>,
        name: &str,
        _hint: &TableScanHint,
        _needed_columns: Option<&[usize]>,
        meter: Option<&dyn Meter>,
    ) -> SqlResult<Vec<ScannedRow>> {
        let Some((_, rows)) = self.tables.get(&name.to_ascii_lowercase()) else {
            return Err(SqlError::runtime(format!("no such table: {name}")));
        };
        if let Some(m) = meter {
            m.charge_steps(rows.len() as u64 + 1)?;
        }
        Ok(rows.clone())
    }
}
