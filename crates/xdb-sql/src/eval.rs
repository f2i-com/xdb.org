//! SQLite 3.54.1 expression evaluator with exact affinity, collation propagation,
//! row-value vector comparisons, correlated subqueries, and `VIRTUAL` generated column support.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use xdb_core::value::{
    affinity_of_decl_type, apply_affinity, apply_comparison_affinity, arith_enc, bit_not_enc,
    bitwise_enc, boolean_value_enc, cast_to_type, cast_value, compare_op, comparison_affinity,
    comparison_collation_name, in_affinity, integer_literal_value, mem_compare, negate_enc,
    real_literal_value, real_to_exact_i64, ArithOp, BitOp, BuiltinCollation, Collation, CompareOp,
    OperandCollation,
};
use xdb_core::{Affinity, SqlValue, TextEncoding};
use xdb_parser::{
    BinaryOp, ColumnRef, CurrentTimeKeyword, Expr, LikeOperator, QuoteStyle, SelectStmt, UnaryOp,
};

use crate::catalog::{QueryOptions, QueryParams, SqlCatalog};
use crate::errors::{SqlError, SqlResult};
use crate::functions::{
    date::{date_named, datetime_named, time_named},
    json::eval_json_arrow_metered,
    like_values, FunctionContext, GLOB_INFO, LIKE_CASE_SENSITIVE_INFO, LIKE_INFO,
};
use crate::shared_str::SharedStr;
use crate::utf8::{is_large, text_bytes_in, LargeValues, MemoryGuard};

mod lifted;
pub(crate) use lifted::{lifted_column, lifted_parts, with_lifted, with_values_of};
pub(crate) mod membership;
mod operands;
use membership::{Membership, SortedRows};
mod search;
pub use search::{any_in_expr, any_in_from, any_in_select, Part};
mod pred;
pub(crate) use pred::{find_column, is_row_local, CompiledRowPred, OuterRef};
mod row_expr;
pub(crate) use row_expr::RowExpr;

/// One column binding inside an evaluation row scope.
#[derive(Debug, Clone)]
pub struct ScopeColumn {
    /// Table alias (or table name) that owns this column; `None` for anonymous expressions.
    pub table: Option<SharedStr>,
    /// Column name.
    pub name: SharedStr,
    pub affinity: Affinity,
    pub collation: SharedStr,
    /// True if this column is a hidden rowid alias (`rowid`, `_rowid_`, `oid`).
    pub is_rowid_alias: bool,
    /// The `value` of `json_each`: JSON if the next column, `type`, says it is an array or object.
    pub holds_json: bool,
}

impl ScopeColumn {
    pub(crate) fn is_named(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }
}

/// Maximum recursive expression evaluation depth to prevent host stack overflow.
const MAX_EVAL_DEPTH: u32 = 1000;

/// Evaluation scope for one query level (a table row, join row, group row, or outer correlated row).
#[derive(Debug, Clone)]
pub struct EvalScope<'a> {
    pub columns: &'a [ScopeColumn],
    pub values: &'a [SqlValue],
    /// Pre-computed aggregate/window expression results keyed by AST byte span `(start, end)`.
    pub precomputed: Option<&'a [(usize, usize, SqlValue)]>,
    /// Optional parallel JSON-subtype flags for `precomputed` entries.
    pub precomputed_json: Option<&'a [bool]>,
    /// Optional per-column flag hiding duplicate `USING`/`NATURAL JOIN` columns from unqualified lookup.
    pub hidden_unqualified: Option<&'a [bool]>,
    /// Optional per-column source-table ID; columns from the same source ID do not conflict
    /// (e.g. `SELECT x FROM (SELECT 1 AS x, 2 AS x)`), while columns with the same alias from
    /// distinct sources (`SELECT t.x FROM t JOIN t`) are reported as ambiguous.
    pub source_ids: Option<&'a [u32]>,
    /// Optional alias scope (e.g., `SELECT` result aliases visible to `GROUP BY` / `HAVING` / `ORDER BY`).
    pub aliases: Option<&'a [(SharedStr, SqlValue, Affinity, SharedStr)]>,
    /// True for generated column evaluation (disallows `rowid`/`_rowid_`/`oid` unless real column).
    pub no_rowid_aliases: bool,
    /// `OLD` and `NEW` of a trigger: the same for all rows of the statement.
    pub is_fixed: bool,
}

impl<'a> EvalScope<'a> {
    /// Is the value of a column JSON?
    pub(crate) fn is_json(&self, col: usize) -> bool {
        self.columns.get(col).is_some_and(|c| c.holds_json)
            && matches!(self.values.get(col + 1), Some(SqlValue::Text(t)) if matches!(&**t, b"array" | b"object"))
    }

    pub fn simple(columns: &'a [ScopeColumn], values: &'a [SqlValue]) -> Self {
        Self {
            columns,
            values,
            precomputed: None,
            precomputed_json: None,
            hidden_unqualified: None,
            source_ids: None,
            aliases: None,
            no_rowid_aliases: false,
            is_fixed: false,
        }
    }

    /// The scopes that are the same for all rows, and the others.
    pub(crate) fn split_fixed(scopes: &[Self]) -> (&[Self], &[Self]) {
        scopes.split_at(scopes.iter().take_while(|s| s.is_fixed).count())
    }
}

/// Result of executing a subquery with column names, affinities, and rows.
pub type SelectWithAffinities = (Vec<String>, Vec<Option<Affinity>>, Vec<Vec<SqlValue>>);

/// Result of scanning an `IN table` target with column affinities and rows.
pub type TableRowsWithAffinities = (Vec<Option<Affinity>>, Vec<Vec<SqlValue>>);

/// Result of executing a subquery with column names, affinities, collations, and rows.
pub type SelectWithMeta = (
    Vec<String>,
    Vec<Option<Affinity>>,
    Vec<ExprCollation>,
    Vec<Vec<SqlValue>>,
);

/// Result of scanning an `IN table` target with column affinities, collations, and rows.
pub type TableRowsWithMeta = (Vec<Option<Affinity>>, Vec<ExprCollation>, Vec<Vec<SqlValue>>);

/// Result of scanning a single-column `IN (SELECT col FROM table)` subquery directly.
pub type OneColInScan = (Option<Affinity>, ExprCollation, Vec<SqlValue>);

/// See [`SubqueryRunner::prepare_probe`].
pub trait Probe {
    /// The first row of the subquery. For `EXISTS` the value is of no use.
    fn first_row(&self, outer_scopes: &[EvalScope<'_>], exists: bool) -> SqlResult<Probed>;

    /// Call `f` for the rows of a subquery of `IN`, until it returns false. The result is false if
    /// the subquery has to run the ordinary way.
    fn each_row(
        &self,
        outer_scopes: &[EvalScope<'_>],
        f: &mut dyn FnMut(&[Cow<'_, SqlValue>]) -> SqlResult<bool>,
    ) -> SqlResult<bool>;

    /// Affinities and collations of the result columns. Empty for `EXISTS`.
    fn columns(&self) -> (&[Option<Affinity>], &[ExprCollation]);

    /// The tables may have changed.
    fn forget(&self);
}

/// What the enclosing query wants from a subquery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wanted {
    FirstRow,
    /// All rows in any order, for `IN`.
    Rows,
}

/// Result of a [`Probe`].
#[derive(Debug, Clone)]
pub enum Probed {
    NoRow,
    Row(SqlValue),
    /// Run the subquery the ordinary way.
    Unsuited,
}

/// Runs a correlated subquery gets before a [`Probe`] is prepared for it.
const RUNS_BEFORE_PROBE: u32 = 2;

struct ProbeSlot<'a> {
    select: usize,
    runs: u32,
    probe: Option<Rc<dyn Probe + 'a>>,
}

/// Callback invoked by the expression evaluator to execute subqueries (`EXISTS`, scalar, `IN (SELECT ...)`).
pub trait SubqueryRunner {
    fn run_select(
        &self,
        stmt: &SelectStmt,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<(Vec<String>, Vec<Vec<SqlValue>>)>;

    /// Like [`run_select_with_meta`](Self::run_select_with_meta) for a caller that only looks at the first row
    /// (`EXISTS`, scalar subqueries), so later rows need not be produced.
    fn run_select_first_row(
        &self,
        stmt: &SelectStmt,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<SelectWithMeta> {
        self.run_select_with_meta(stmt, outer_scopes)
    }

    fn run_select_with_affinities(
        &self,
        stmt: &SelectStmt,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<SelectWithAffinities> {
        let (cols, rows) = self.run_select(stmt, outer_scopes)?;
        let affs = vec![None; cols.len()];
        Ok((cols, affs, rows))
    }

    fn run_select_with_meta(
        &self,
        stmt: &SelectStmt,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<SelectWithMeta> {
        let (cols, affs, rows) = self.run_select_with_affinities(stmt, outer_scopes)?;
        let colls = vec![ExprCollation::none(); cols.len()];
        Ok((cols, affs, colls, rows))
    }

    fn run_in_table(
        &self,
        schema: Option<&str>,
        table: &str,
        args: Option<&[SqlValue]>,
    ) -> SqlResult<Vec<Vec<SqlValue>>>;

    fn run_in_table_with_affinities(
        &self,
        schema: Option<&str>,
        table: &str,
        args: Option<&[SqlValue]>,
    ) -> SqlResult<TableRowsWithAffinities> {
        let rows = self.run_in_table(schema, table, args)?;
        let width = rows.first().map_or(0, Vec::len);
        Ok((vec![None; width], rows))
    }

    fn run_in_table_with_meta(
        &self,
        schema: Option<&str>,
        table: &str,
        args: Option<&[SqlValue]>,
    ) -> SqlResult<TableRowsWithMeta> {
        let (affs, rows) = self.run_in_table_with_affinities(schema, table, args)?;
        let colls = vec![ExprCollation::none(); affs.len()];
        Ok((affs, colls, rows))
    }

    /// A quicker way to run the correlated subquery `stmt` for more rows of the enclosing queries,
    /// after it has run without an error for others. `None` if there is none.
    fn prepare_probe(
        &self,
        _stmt: &SelectStmt,
        _outer_scopes: &[EvalScope<'_>],
        _wanted: Wanted,
    ) -> Option<Rc<dyn Probe + '_>> {
        None
    }

    /// Returns `true` if `stmt` is guaranteed deterministic and uncorrelated with `outer_scopes`
    /// and executes against an immutable snapshot for the lifetime of the current `EvalEnv`.
    fn is_select_uncorrelated(&self, _stmt: &SelectStmt, _outer_scopes: &[EvalScope<'_>]) -> bool {
        false
    }

    /// Returns `true` if parameterless `IN table` scans execute against an immutable snapshot
    /// for the lifetime of the current `EvalEnv`.
    fn is_in_table_cacheable(&self) -> bool {
        false
    }

    /// Returns `true` if a specific parameterless `IN [schema.]table` target can be safely cached
    /// for the lifetime of the current `EvalEnv` (e.g. returns `false` for non-deterministic views).
    fn is_in_table_target_cacheable(&self, _schema: Option<&str>, _table: &str) -> bool {
        self.is_in_table_cacheable()
    }

    /// Optional fast path for simple 1-column `IN (SELECT col FROM table)` subqueries:
    /// scans the single column directly into a flat `Vec<SqlValue>` without materializing
    /// `Vec<Vec<SqlValue>>` or `OrderEvalContext`. Return `Ok(None)` to use `run_select_with_meta`.
    fn try_scan_1col_in_select(&self, _stmt: &SelectStmt) -> SqlResult<Option<OneColInScan>> {
        Ok(None)
    }
}

/// The error for a scalar subquery that does not have one column.
fn wrong_width(columns: usize) -> SqlError {
    SqlError::runtime(format!("sub-select returns {columns} columns - expected 1"))
}

/// No-op subquery runner used for standalone expressions and `VIRTUAL` generated columns.
#[derive(Debug, Default)]
pub struct NoSubqueries;

impl SubqueryRunner for NoSubqueries {
    fn run_select(
        &self,
        _stmt: &SelectStmt,
        _outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<(Vec<String>, Vec<Vec<SqlValue>>)> {
        Err(SqlError::runtime(
            "subqueries are not allowed in this context",
        ))
    }

    fn run_in_table(
        &self,
        _schema: Option<&str>,
        _table: &str,
        _args: Option<&[SqlValue]>,
    ) -> SqlResult<Vec<Vec<SqlValue>>> {
        Err(SqlError::runtime(
            "table references are not allowed in this context",
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CollKey {
    None,
    Binary,
    Nocase,
    Rtrim,
    Custom(String),
}

impl CollKey {
    #[inline]
    fn from_opt(name: Option<&str>) -> Self {
        match name {
            None => CollKey::None,
            Some(s) if s.eq_ignore_ascii_case("BINARY") => CollKey::Binary,
            Some(s) if s.eq_ignore_ascii_case("NOCASE") => CollKey::Nocase,
            Some(s) if s.eq_ignore_ascii_case("RTRIM") => CollKey::Rtrim,
            Some(s) => CollKey::Custom(s.to_ascii_uppercase()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum InHashKey {
    Int(i64),
    Real(u64),
    Text(Box<[u8]>),
    Blob(Box<[u8]>),
}

impl InHashKey {
    fn from_value(v: &SqlValue, coll: BuiltinCollation) -> Option<Self> {
        match v {
            SqlValue::Null => None,
            SqlValue::Int(i) => Some(InHashKey::Int(*i)),
            SqlValue::Real(r) => {
                if r.is_nan() {
                    None
                } else if let Some(i) = real_to_exact_i64(*r) {
                    Some(InHashKey::Int(i))
                } else {
                    Some(InHashKey::Real(if *r == 0.0 {
                        0.0f64.to_bits()
                    } else {
                        r.to_bits()
                    }))
                }
            }
            SqlValue::Text(b) => match coll {
                BuiltinCollation::Binary => Some(InHashKey::Text(b.clone())),
                BuiltinCollation::Nocase => {
                    let folded: Vec<u8> = b.iter().map(|c| c.to_ascii_lowercase()).collect();
                    Some(InHashKey::Text(folded.into_boxed_slice()))
                }
                BuiltinCollation::Rtrim => {
                    let mut n = b.len();
                    while n > 0 && b[n - 1] == b' ' {
                        n -= 1;
                    }
                    Some(InHashKey::Text(Box::from(&b[..n])))
                }
            },
            SqlValue::Blob(b) => Some(InHashKey::Blob(b.clone())),
        }
    }
}

enum InLookupIndex {
    /// Direct O(1) bitset for dense integer sets (`max - min <= 65535`): zero hashing, DoS-proof.
    IntBitset {
        min: i64,
        max: i64,
        bits: Rc<[u64]>,
    },
    /// Compact sorted `i64` slice for sparse integer sets (L1 binary search, zero hashing).
    IntSorted(Box<[i64]>),
    Hashed {
        coll: BuiltinCollation,
        set: HashSet<InHashKey>,
    },
    Sorted(Vec<SqlValue>),
}

struct SortedInLookup<'a> {
    index: InLookupIndex,
    has_null: bool,
    _mem: MemoryGuard<'a>,
}

type SortedIn1ColCache<'a> = Vec<((Affinity, CollKey), Rc<SortedInLookup<'a>>)>;

/// Single column read from the subquery cache (see [`EvalEnv::cached_select_column`]).
pub(crate) struct CachedColumn {
    pub(crate) affinity: Option<Affinity>,
    pub(crate) explicit_collation: bool,
    pub(crate) values: Vec<SqlValue>,
}

pub(crate) struct CachedSelect<'a> {
    pub(crate) cols: Vec<String>,
    pub(crate) affs: Vec<Option<Affinity>>,
    pub(crate) colls: Vec<ExprCollation>,
    pub(crate) rows: Rc<Vec<Vec<SqlValue>>>,
    /// The memory `rows` takes.
    bytes: u64,
    sorted_1col: RefCell<SortedIn1ColCache<'a>>,
    /// To look up row values.
    sorted_rows: RefCell<Option<Rc<SortedRows<'a>>>>,
    _mem: MemoryGuard<'a>,
}

fn estimate_value_bytes(v: &SqlValue) -> u64 {
    match v {
        SqlValue::Null | SqlValue::Int(_) | SqlValue::Real(_) => 24,
        SqlValue::Text(b) | SqlValue::Blob(b) => 24u64.saturating_add(b.len() as u64),
    }
}

fn estimate_rows_bytes(rows: &[Vec<SqlValue>]) -> u64 {
    let mut total = (rows.len() as u64).saturating_mul(24);
    for r in rows {
        for v in r {
            total = total.saturating_add(estimate_value_bytes(v));
        }
    }
    total
}

type SubqueryCacheVec<'a> = Vec<(SelectKey, Option<Rc<CachedSelect<'a>>>)>;
/// Address and span of a query.
type SelectKey = (usize, usize, usize);
type InTableCacheMap<'a> = HashMap<(Option<String>, String), Rc<CachedSelect<'a>>>;

fn select_key(select: &SelectStmt) -> SelectKey {
    let address = select as *const SelectStmt as usize;
    (address, select.span.start, select.span.end)
}

/// One function, as every sort with a comparison of its own adds several KB to the WASM build.
pub(crate) fn sort_values(values: &mut [SqlValue], coll: Option<&Collation>) {
    values.sort_by(|a, b| mem_compare(a, b, coll));
}

pub(crate) fn sort_dedup_values(values: &mut Vec<SqlValue>, coll: Option<&Collation>) {
    sort_values(values, coll);
    values.dedup_by(|a, b| mem_compare(a, b, coll) == Ordering::Equal);
}

/// Results of subqueries that are the same for every row of a statement, to go on with in another
/// [`EvalEnv`] of that statement.
#[derive(Debug, Default)]
pub struct KeptSubqueries {
    results: Vec<(SelectKey, Option<KeptRows>)>,
    excluded: Vec<SelectKey>,
}

impl KeptSubqueries {
    /// `select` is to run for every row even though it does not depend on it.
    pub fn exclude(&mut self, select: &SelectStmt) {
        self.excluded.push(select_key(select));
    }

    /// Is the result of `select` here?
    pub fn has(&self, select: &SelectStmt) -> bool {
        let key = select_key(select);
        self.results.iter().any(|(k, rows)| *k == key && rows.is_some())
    }

    fn accepts(&self, key: SelectKey) -> bool {
        !self.excluded.contains(&key) && !self.results.iter().any(|(k, _)| *k == key)
    }
}

#[derive(Debug, Clone)]
struct KeptRows {
    cols: Vec<String>,
    affs: Vec<Option<Affinity>>,
    colls: Vec<ExprCollation>,
    rows: Rc<Vec<Vec<SqlValue>>>,
    bytes: u64,
}

/// Shared execution environment for expression evaluation.
pub struct EvalEnv<'a> {
    pub options: &'a QueryOptions,
    pub params: &'a QueryParams,
    pub fn_ctx: FunctionContext<'a>,
    pub subqueries: &'a dyn SubqueryRunner,
    pub dqs: bool,
    pub in_trigger: bool,
    cache_subqueries: bool,
    eval_depth: Cell<u32>,
    subquery_cache: RefCell<SubqueryCacheVec<'a>>,
    in_table_cache: RefCell<InTableCacheMap<'a>>,
    probes: RefCell<Vec<ProbeSlot<'a>>>,
    /// How often it was looked for subqueries in operands.
    looks: Cell<u32>,
}

impl<'a> EvalEnv<'a> {
    fn large_values(&self) -> LargeValues<'a> {
        LargeValues::new(self.fn_ctx.meter)
    }

    /// Counts `v` for as long as the result exists, if it is large and `next`, for which it has to
    /// wait, may have large values too. In deeply nested expressions they add up.
    #[inline]
    fn hold(&self, v: &SqlValue, next: &Expr) -> SqlResult<Option<MemoryGuard<'a>>> {
        if is_large(v) && may_be_large(next) {
            return self.count(v).map(Some);
        }
        Ok(None)
    }

    #[cold]
    fn count(&self, v: &SqlValue) -> SqlResult<MemoryGuard<'a>> {
        let mut mem = MemoryGuard::new(self.fn_ctx.meter);
        mem.reserve(estimate_value_bytes(v))?;
        Ok(mem)
    }
}

/// May there be large values besides the result while `expr` is evaluated, or a computed one? Not
/// if it is only a column, a constant or a calculation with these.
fn may_be_large(expr: &Expr) -> bool {
    match expr {
        Expr::Column(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Variable(_)
        | Expr::Null { .. }
        | Expr::Boolean { .. } => false,
        Expr::Unary { operand, .. } => may_be_large(operand),
        Expr::Binary {
            op:
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem,
            left,
            right,
            ..
        } => may_be_large(left) || may_be_large(right),
        _ => true,
    }
}

struct EvalDepthGuard<'a>(&'a Cell<u32>);

impl Drop for EvalDepthGuard<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

impl std::fmt::Debug for EvalEnv<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalEnv")
            .field("dqs", &self.dqs)
            .field("fn_ctx", &self.fn_ctx)
            .finish()
    }
}

impl<'a> EvalEnv<'a> {
    pub fn new(
        options: &'a QueryOptions,
        params: &'a QueryParams,
        subqueries: &'a dyn SubqueryRunner,
    ) -> Self {
        Self::new_with_now(options, params, subqueries, options.effective_now_julian_ms())
    }

    pub(crate) fn new_with_now(
        options: &'a QueryOptions,
        params: &'a QueryParams,
        subqueries: &'a dyn SubqueryRunner,
        now_julian_ms: i64,
    ) -> Self {
        let mut fn_ctx = FunctionContext::new(options.meter.as_deref(), now_julian_ms);
        fn_ctx.limits = options.limits;
        fn_ctx.local_tz_offset_minutes = options.local_tz_offset_minutes;
        fn_ctx.changes = options.changes;
        fn_ctx.total_changes = options.total_changes;
        fn_ctx.last_insert_rowid = options.last_insert_rowid;
        fn_ctx.case_sensitive_like = options.case_sensitive_like;
        fn_ctx.encoding = options.collations.encoding();
        Self {
            options,
            params,
            fn_ctx,
            subqueries,
            dqs: options.dqs,
            in_trigger: options.in_trigger,
            cache_subqueries: false,
            eval_depth: Cell::new(0),
            subquery_cache: RefCell::new(Vec::new()),
            in_table_cache: RefCell::new(HashMap::new()),
            probes: RefCell::new(Vec::new()),
            looks: Cell::new(0),
        }
    }

    /// Pin `'now'` timestamp (`now_julian_ms`) so all evaluations within a query observe the
    /// exact same clock instant.
    pub fn with_now_julian_ms(mut self, now_julian_ms: i64) -> Self {
        self.fn_ctx.now_julian_ms = now_julian_ms;
        self
    }

    /// Enable pointer-keyed uncorrelated subquery caching. Only safe when every `SelectStmt`
    /// evaluated against this `EvalEnv` remains alive at its address for the lifetime of `self`.
    pub fn with_subquery_cache(mut self, enabled: bool) -> Self {
        self.cache_subqueries = enabled;
        self
    }

    /// The [`Probe`] for a correlated subquery, if there is one.
    fn ready_probe(
        &self,
        select: &SelectStmt,
        scopes: &[EvalScope<'_>],
        wanted: Wanted,
    ) -> Option<Rc<dyn Probe + 'a>> {
        if !self.cache_subqueries || scopes.is_empty() {
            return None;
        }
        let key = select as *const SelectStmt as usize;
        let mut ready = None;
        let mut prepare = false;
        {
            let mut probes = self.probes.borrow_mut();
            if let Some(slot) = probes.iter_mut().find(|s| s.select == key) {
                prepare = slot.runs == RUNS_BEFORE_PROBE;
                slot.runs = slot.runs.saturating_add(1);
                ready.clone_from(&slot.probe);
            } else {
                probes.push(ProbeSlot {
                    select: key,
                    runs: 1,
                    probe: None,
                });
            }
        }
        if prepare {
            ready = self.subqueries.prepare_probe(select, scopes, wanted);
            if let Some(slot) = self
                .probes
                .borrow_mut()
                .iter_mut()
                .find(|s| s.select == key)
            {
                slot.probe.clone_from(&ready);
            }
        }
        ready
    }

    /// The first row of a correlated subquery and the affinity of its column, if there is a
    /// [`Probe`] for it.
    fn probe(
        &self,
        select: &SelectStmt,
        scopes: &[EvalScope<'_>],
        exists: bool,
    ) -> SqlResult<Option<(Option<SqlValue>, Option<Affinity>)>> {
        let Some(probe) = self.ready_probe(select, scopes, Wanted::FirstRow) else {
            return Ok(None);
        };
        let affinity = || probe.columns().0.first().copied().flatten();
        Ok(match probe.first_row(scopes, exists)? {
            Probed::NoRow => Some((None, affinity())),
            Probed::Row(v) => Some((Some(v), affinity())),
            Probed::Unsuited => None,
        })
    }

    /// `first_row`: the caller never looks past the first row.
    pub(crate) fn get_cached_select(
        &self,
        select: &SelectStmt,
        scopes: &[EvalScope<'_>],
        first_row: bool,
    ) -> SqlResult<Option<Rc<CachedSelect<'a>>>> {
        if !self.cache_subqueries {
            return Ok(None);
        }
        let key = select_key(select);
        {
            let cache = self.subquery_cache.borrow();
            if let Some((_, entry)) = cache.iter().find(|(k, _)| *k == key) {
                return Ok(entry.clone());
            }
        }
        if self.is_correlated(select, scopes) {
            return Ok(None);
        }
        let (fixed, _) = EvalScope::split_fixed(scopes);
        self.get_cached_select_verified(select, fixed, key, first_row)
    }

    /// Does a subquery that is not in the cache yet run for each row? If so, it is noted there.
    fn is_correlated(&self, select: &SelectStmt, scopes: &[EvalScope<'_>]) -> bool {
        let (_, varying) = EvalScope::split_fixed(scopes);
        let is_correlated = !self.subqueries.is_select_uncorrelated(select, varying);
        if is_correlated {
            let mut cache = self.subquery_cache.borrow_mut();
            cache.push((select_key(select), None));
        }
        is_correlated
    }

    /// Adds what subqueries gave here to `kept`.
    pub fn save_subqueries(&self, kept: &mut KeptSubqueries) {
        for (key, result) in self.subquery_cache.borrow().iter() {
            if !kept.accepts(*key) {
                continue;
            }
            let rows = result.as_ref().map(|cached| KeptRows {
                cols: cached.cols.clone(),
                affs: cached.affs.clone(),
                colls: cached.colls.clone(),
                rows: Rc::clone(&cached.rows),
                bytes: cached.bytes,
            });
            kept.results.push((*key, rows));
        }
    }

    /// Forgets what was read from tables, as they may have changed. What `kept` does not exclude
    /// stays the same for the whole statement.
    pub fn tables_may_have_changed(&self, kept: &KeptSubqueries) {
        self.in_table_cache.borrow_mut().clear();
        for probe in self.probes.borrow().iter().filter_map(|s| s.probe.as_ref()) {
            probe.forget();
        }
        if !kept.excluded.is_empty() {
            let mut cache = self.subquery_cache.borrow_mut();
            cache.retain(|(key, _)| !kept.excluded.contains(key));
        }
    }

    /// Goes on with the results of subqueries saved by [`Self::save_subqueries`], and keeps new
    /// ones. The queries must still be at the same address.
    pub fn with_saved_subqueries(self, kept: &KeptSubqueries) -> SqlResult<Self> {
        for (key, rows) in &kept.results {
            let cached = match rows {
                Some(rows) => {
                    let mut mem = MemoryGuard::new(self.fn_ctx.meter);
                    mem.reserve(rows.bytes)?;
                    Some(Rc::new(CachedSelect {
                        cols: rows.cols.clone(),
                        affs: rows.affs.clone(),
                        colls: rows.colls.clone(),
                        rows: Rc::clone(&rows.rows),
                        bytes: rows.bytes,
                        sorted_1col: RefCell::new(Vec::new()),
                        sorted_rows: RefCell::new(None),
                        _mem: mem,
                    }))
                }
                None => None,
            };
            self.subquery_cache.borrow_mut().push((*key, cached));
        }
        Ok(self.with_subquery_cache(true))
    }

    /// The number of columns of a subquery and its first row. An uncorrelated one is evaluated once
    /// and kept in this cache, unless caching is off.
    pub fn first_row(
        &self,
        select: &SelectStmt,
        scopes: &[EvalScope<'_>],
    ) -> SqlResult<(usize, Option<Vec<SqlValue>>)> {
        if let Some(cached) = self.get_cached_select(select, scopes, true)? {
            return Ok((cached.cols.len(), cached.rows.first().cloned()));
        }
        let (cols, _, _, rows) = self.subqueries.run_select_first_row(select, scopes)?;
        Ok((cols.len(), rows.into_iter().next()))
    }

    /// Rows of an uncorrelated one-column subquery, evaluated once and kept in this cache.
    /// `None` if the subquery is correlated, has several columns, or caching is off.
    pub(crate) fn cached_select_column(
        &self,
        select: &SelectStmt,
        scopes: &[EvalScope<'_>],
    ) -> SqlResult<Option<CachedColumn>> {
        let Some(cached) = self.get_cached_select(select, scopes, false)? else {
            return Ok(None);
        };
        if cached.cols.len() != 1 {
            return Ok(None);
        }
        Ok(Some(CachedColumn {
            affinity: cached.affs.first().copied().flatten(),
            explicit_collation: cached.colls.first().is_some_and(|c| c.explicit),
            values: cached.rows.iter().filter_map(|r| r.first().cloned()).collect(),
        }))
    }

    fn get_cached_select_verified(
        &self,
        select: &SelectStmt,
        fixed_scopes: &[EvalScope<'_>],
        key: (usize, usize, usize),
        first_row: bool,
    ) -> SqlResult<Option<Rc<CachedSelect<'a>>>> {
        if !self.cache_subqueries {
            return Ok(None);
        }
        {
            let cache = self.subquery_cache.borrow();
            if let Some((_, entry)) = cache.iter().find(|(k, _)| *k == key) {
                return Ok(entry.clone());
            }
        }
        let (cols, affs, colls, rows) = if first_row {
            self.subqueries.run_select_first_row(select, fixed_scopes)?
        } else {
            self.subqueries.run_select_with_meta(select, fixed_scopes)?
        };
        let bytes = estimate_rows_bytes(&rows);
        let mut mem = MemoryGuard::new(self.fn_ctx.meter);
        mem.reserve(bytes)?;
        let cached = Rc::new(CachedSelect {
            cols,
            affs,
            colls,
            rows: Rc::new(rows),
            bytes,
            sorted_1col: RefCell::new(Vec::new()),
            sorted_rows: RefCell::new(None),
            _mem: mem,
        });
        self.subquery_cache
            .borrow_mut()
            .push((key, Some(Rc::clone(&cached))));
        Ok(Some(cached))
    }

    fn get_cached_in_table(
        &self,
        schema: Option<&str>,
        table: &str,
    ) -> SqlResult<Option<Rc<CachedSelect<'a>>>> {
        if !self.subqueries.is_in_table_target_cacheable(schema, table) {
            return Ok(None);
        }
        let key = (
            schema.map(|s| s.to_ascii_lowercase()),
            table.to_ascii_lowercase(),
        );
        if let Some(entry) = self.in_table_cache.borrow().get(&key) {
            return Ok(Some(Rc::clone(entry)));
        }
        let (affs, colls, rows) = self.subqueries.run_in_table_with_meta(schema, table, None)?;
        let mut mem = MemoryGuard::new(self.fn_ctx.meter);
        let bytes = estimate_rows_bytes(&rows);
        mem.reserve(bytes)?;
        let cached = Rc::new(CachedSelect {
            cols: Vec::new(),
            affs,
            colls,
            rows: Rc::new(rows),
            bytes,
            sorted_1col: RefCell::new(Vec::new()),
            sorted_rows: RefCell::new(None),
            _mem: mem,
        });
        self.in_table_cache
            .borrow_mut()
            .insert(key, Rc::clone(&cached));
        Ok(Some(cached))
    }

    pub fn lookup_collation(&self, name: &str) -> SqlResult<&'a Collation> {
        self.options
            .collations
            .find(name)
            .ok_or_else(|| SqlError::runtime(format!("no such collation sequence: {name}")))
    }

    pub fn lookup_opt_collation(&self, name: Option<&str>) -> SqlResult<Option<&'a Collation>> {
        match name {
            Some(n) => self.lookup_collation(n).map(Some),
            None => {
                if self.options.collations.encoding() == xdb_core::TextEncoding::Utf8 {
                    Ok(None)
                } else {
                    self.lookup_collation("BINARY").map(Some)
                }
            }
        }
    }
}

/// Owned operand collation metadata derived from an AST expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExprCollation {
    pub name: Option<SharedStr>,
    pub explicit: bool,
}

impl ExprCollation {
    pub fn none() -> Self {
        Self {
            name: None,
            explicit: false,
        }
    }

    pub fn implicit(name: impl Into<SharedStr>) -> Self {
        Self {
            name: Some(name.into()),
            explicit: false,
        }
    }

    pub fn explicit(name: impl Into<SharedStr>) -> Self {
        Self {
            name: Some(name.into()),
            explicit: true,
        }
    }

    pub fn as_operand(&self) -> Option<OperandCollation<'_>> {
        self.name.as_deref().map(|n| OperandCollation {
            name: Some(n),
            explicit: self.explicit,
        })
    }
}

/// Resolved column info from a scope stack.
#[derive(Debug, Clone)]
pub struct ResolvedCol {
    pub value: SqlValue,
    pub affinity: Affinity,
    pub collation: String,
}

/// Zero-allocation borrowed collation descriptor for hot comparison paths.
#[derive(Debug, Clone, Copy)]
struct BorrowedCollation<'a> {
    name: Option<&'a str>,
    explicit: bool,
}

impl<'a> BorrowedCollation<'a> {
    const NONE: Self = Self {
        name: None,
        explicit: false,
    };

    #[inline]
    fn as_operand(self) -> Option<OperandCollation<'a>> {
        self.name.map(|n| OperandCollation {
            name: Some(n),
            explicit: self.explicit,
        })
    }
}

/// Error text for an unqualified name that matches no column. In double quotes it was often
/// meant as a string.
pub fn no_such_column(name: &xdb_parser::Name) -> String {
    if name.quote == QuoteStyle::Double {
        format!(
            "no such column: \"{}\" - should this be a string literal in single-quotes?",
            name.name
        )
    } else {
        format!("no such column: {}", name.name)
    }
}

/// Resolve a column reference across `scopes` without allocating a collation `String`.
/// Returns `(value, column_affinity, implicit_collation)` where `None` indicates a
/// boolean-literal (`true`/`false`) or DQS fallback rather than a real column/alias.
/// The value, affinity and collation of a column, and whether it is JSON.
fn resolve_column_ref<'s>(
    col_ref: &ColumnRef,
    scopes: &[EvalScope<'s>],
    dqs: bool,
) -> SqlResult<(SqlValue, Option<Affinity>, Option<&'s str>, bool)> {
    let want_schema = col_ref.schema.as_ref().map(|n| n.name.as_str());
    let want_table = col_ref.table.as_ref().map(|n| n.name.as_str());
    let want_col = col_ref.column.name.as_str();

    // Validate schema qualifier if present (`main` and `temp` are valid SQLite schemas).
    if let Some(ws) = want_schema {
        if !is_valid_schema_name(Some(ws)) {
            let full = match want_table {
                Some(t) => format!("{ws}.{t}.{want_col}"),
                None => format!("{ws}.{want_col}"),
            };
            return Err(SqlError::runtime(format!("no such column: {full}")));
        }
    }

    for scope in scopes.iter().rev() {
        let mut found_idx: Option<usize> = None;
        let mut ambiguous = false;
        for (idx, col) in scope.columns.iter().enumerate() {
            if col.is_rowid_alias && scope.no_rowid_aliases {
                continue;
            }
            if want_table.is_none()
                && scope
                    .hidden_unqualified
                    .and_then(|h| h.get(idx).copied())
                    .unwrap_or(false)
            {
                continue;
            }
            if let Some(wt) = want_table {
                let Some(ref ct) = col.table else {
                    continue;
                };
                if !ct.eq_ignore_ascii_case(wt) {
                    continue;
                }
            }
            if col.name.eq_ignore_ascii_case(want_col) {
                // Non-rowid columns take precedence over synthetic rowid aliases (`rowid`, `_rowid_`, `oid`).
                if let Some(prev) = found_idx {
                    if scope.columns[prev].is_rowid_alias && !col.is_rowid_alias {
                        found_idx = Some(idx);
                        ambiguous = false;
                    } else if !scope.columns[prev].is_rowid_alias && col.is_rowid_alias {
                        // keep real column
                    } else {
                        let same_source = scope.source_ids.is_some_and(|sids| {
                            sids.get(prev)
                                .copied()
                                .is_some_and(|a| sids.get(idx).copied() == Some(a))
                        });
                        if !same_source && (want_table.is_none() || scope.source_ids.is_some()) {
                            ambiguous = true;
                        }
                    }
                } else {
                    found_idx = Some(idx);
                }
            }
        }
        if ambiguous {
            let full = match want_table {
                Some(t) => format!("{t}.{want_col}"),
                None => want_col.to_string(),
            };
            return Err(SqlError::runtime(format!("ambiguous column name: {full}")));
        }
        if let Some(idx) = found_idx {
            let c = &scope.columns[idx];
            return Ok((
                scope.values.get(idx).cloned().unwrap_or(SqlValue::Null),
                Some(c.affinity),
                (!c.collation.is_empty()).then_some(c.collation.as_str()),
                scope.is_json(idx),
            ));
        }
        // Check SELECT aliases (only when unqualified)
        if want_table.is_none() {
            if let Some(aliases) = scope.aliases {
                for (aname, aval, aaff, acoll) in aliases {
                    if aname.eq_ignore_ascii_case(want_col) {
                        return Ok((
                            aval.clone(),
                            Some(*aaff),
                            (!acoll.is_empty()).then_some(acoll.as_str()),
                            false,
                        ));
                    }
                }
            }
        }
    }

    // SQLite 3.23+ boolean literal fallback: unquoted `true` / `false` evaluate to 1 / 0
    // when no matching column exists in scope (e.g. `DEFAULT (true)`, `CHECK (x = true)`).
    if want_table.is_none()
        && want_schema.is_none()
        && col_ref.column.quote == QuoteStyle::None
    {
        if want_col.eq_ignore_ascii_case("true") {
            return Ok((SqlValue::Int(1), None, None, false));
        }
        if want_col.eq_ignore_ascii_case("false") {
            return Ok((SqlValue::Int(0), None, None, false));
        }
    }

    // SQLite DQS fallback: double-quoted identifier becomes a string literal when `dqs` is true.
    if dqs
        && want_table.is_none()
        && col_ref.schema.is_none()
        && col_ref.column.quote == QuoteStyle::Double
    {
        return Ok((SqlValue::text(want_col), None, None, false));
    }

    let full = match (want_schema, want_table) {
        (Some(s), Some(t)) => format!("{s}.{t}.{want_col}"),
        (None, Some(t)) => format!("{t}.{want_col}"),
        (Some(s), None) => format!("{s}.{want_col}"),
        (None, None) => return Err(SqlError::runtime(no_such_column(&col_ref.column))),
    };
    Err(SqlError::runtime(format!("no such column: {full}")))
}

/// Resolve a column reference across `scopes` (innermost = last in slice).
pub fn resolve_column(
    col_ref: &ColumnRef,
    scopes: &[EvalScope<'_>],
    dqs: bool,
) -> SqlResult<ResolvedCol> {
    let (value, affinity, coll, _) = resolve_column_ref(col_ref, scopes, dqs)?;
    let eff_aff = match affinity {
        Some(a) => a,
        None => {
            if matches!(value, SqlValue::Text(_)) {
                Affinity::Blob
            } else {
                Affinity::None
            }
        }
    };
    Ok(ResolvedCol {
        value,
        affinity: eff_aff,
        collation: coll.unwrap_or("BINARY").to_string(),
    })
}

/// Lightweight, zero-allocation column metadata lookup for affinity/collation queries.
fn resolve_column_meta<'a>(
    col_ref: &ColumnRef,
    scopes: &[EvalScope<'a>],
) -> Option<(Affinity, &'a str)> {
    let want_schema = col_ref.schema.as_ref().map(|n| n.name.as_str());
    if let Some(ws) = want_schema {
        if !is_valid_schema_name(Some(ws)) {
            return None;
        }
    }
    let want_table = col_ref.table.as_ref().map(|n| n.name.as_str());
    let want_col = col_ref.column.name.as_str();

    for scope in scopes.iter().rev() {
        let mut found_idx: Option<usize> = None;
        let mut ambiguous = false;
        for (idx, col) in scope.columns.iter().enumerate() {
            if col.is_rowid_alias && scope.no_rowid_aliases {
                continue;
            }
            if want_table.is_none()
                && scope
                    .hidden_unqualified
                    .and_then(|h| h.get(idx).copied())
                    .unwrap_or(false)
            {
                continue;
            }
            if let Some(wt) = want_table {
                let Some(ref ct) = col.table else {
                    continue;
                };
                if !ct.eq_ignore_ascii_case(wt) {
                    continue;
                }
            }
            if col.name.eq_ignore_ascii_case(want_col) {
                if let Some(prev) = found_idx {
                    if scope.columns[prev].is_rowid_alias && !col.is_rowid_alias {
                        found_idx = Some(idx);
                        ambiguous = false;
                    } else if !scope.columns[prev].is_rowid_alias && col.is_rowid_alias {
                        // keep real column
                    } else {
                        let same_source = scope.source_ids.is_some_and(|sids| {
                            sids.get(prev)
                                .copied()
                                .is_some_and(|a| sids.get(idx).copied() == Some(a))
                        });
                        if !same_source && (want_table.is_none() || scope.source_ids.is_some()) {
                            ambiguous = true;
                        }
                    }
                } else {
                    found_idx = Some(idx);
                }
            }
        }
        if ambiguous {
            return None;
        }
        if let Some(idx) = found_idx {
            let c = &scope.columns[idx];
            return Some((c.affinity, c.collation.as_str()));
        }
        if want_table.is_none() {
            if let Some(aliases) = scope.aliases {
                for (aname, _, aaff, acoll) in aliases {
                    if aname.eq_ignore_ascii_case(want_col) {
                        return Some((*aaff, acoll.as_str()));
                    }
                }
            }
        }
    }
    None
}

/// Static affinity of an expression (`sqlite3ExprAffinity`, `expr.c:324`).
/// Returns `None` (`SQLITE_AFF_NONE`) for literals and general expressions with no affinity.
pub fn expr_affinity(expr: &Expr, scopes: &[EvalScope<'_>]) -> Option<Affinity> {
    match expr {
        Expr::Column(col_ref) => resolve_column_meta(col_ref, scopes).map(|(a, _)| a),
        Expr::Cast { type_name, .. } => match type_name {
            Some(t) => Some(affinity_of_decl_type(Some(t.text.as_bytes()))),
            None => Some(Affinity::Blob),
        },
        Expr::Collate { operand, .. } => expr_affinity(operand, scopes),
        Expr::Subquery { select, .. } => {
            if let xdb_parser::SelectBody::Core(core) = &select.body {
                if let Some(xdb_parser::ResultColumn::Expr(re)) = core.columns.first() {
                    if let Expr::Cast { type_name, .. } = &re.expr {
                        return Some(match type_name {
                            Some(t) => affinity_of_decl_type(Some(t.text.as_bytes())),
                            None => Affinity::Blob,
                        });
                    }
                }
            }
            None
        }
        Expr::Function(f) => lifted_parts(f).and_then(|(_, e)| expr_affinity(e, scopes)),
        _ => None,
    }
}

/// Zero-allocation collation inspection for an expression.
fn expr_collation_ref<'a>(expr: &'a Expr, scopes: &[EvalScope<'a>]) -> BorrowedCollation<'a> {
    match expr {
        Expr::Collate { collation, .. } => BorrowedCollation {
            name: Some(collation.name.as_str()),
            explicit: true,
        },
        Expr::Column(col_ref) => match resolve_column_meta(col_ref, scopes) {
            Some((_, coll)) if !coll.is_empty() => BorrowedCollation {
                name: Some(coll),
                explicit: false,
            },
            _ => BorrowedCollation::NONE,
        },
        Expr::Cast { operand, .. } => expr_collation_ref(operand, scopes),
        Expr::Unary {
            op: UnaryOp::Pos,
            operand,
            ..
        } => expr_collation_ref(operand, scopes),
        Expr::Binary { left, right, .. } => {
            let lc = expr_collation_ref(left, scopes);
            if lc.explicit {
                lc
            } else {
                let rc = expr_collation_ref(right, scopes);
                if rc.explicit {
                    rc
                } else {
                    BorrowedCollation::NONE
                }
            }
        }
        Expr::Case {
            whens, else_expr, ..
        } => {
            for w in whens {
                let tc = expr_collation_ref(&w.then, scopes);
                if tc.explicit {
                    return tc;
                }
            }
            if let Some(el) = else_expr {
                let ec = expr_collation_ref(el, scopes);
                if ec.explicit {
                    return ec;
                }
            }
            BorrowedCollation::NONE
        }
        Expr::Function(f) => {
            if let Some((_, e)) = lifted_parts(f) {
                return expr_collation_ref(e, scopes);
            }
            for a in &f.args {
                let ac = expr_collation_ref(a, scopes);
                if ac.explicit {
                    return ac;
                }
            }
            BorrowedCollation::NONE
        }
        _ => BorrowedCollation::NONE,
    }
}

/// Collation of an expression (`sqlite3ExprCollSeq`, `expr.c:180`).
pub fn expr_collation(expr: &Expr, scopes: &[EvalScope<'_>]) -> ExprCollation {
    let bc = expr_collation_ref(expr, scopes);
    ExprCollation {
        name: bc.name.map(Into::into),
        explicit: bc.explicit,
    }
}

/// Evaluate an expression, returning `(SqlValue, is_json_subtype)`.
pub fn eval_expr_tagged(
    expr: &Expr,
    scopes: &[EvalScope<'_>],
    env: &EvalEnv<'_>,
) -> SqlResult<(SqlValue, bool)> {
    let next_depth = env.eval_depth.get() + 1;
    if next_depth > MAX_EVAL_DEPTH {
        return Err(SqlError::runtime(format!(
            "Expression tree is too large (maximum depth {MAX_EVAL_DEPTH})"
        )));
    }
    env.eval_depth.set(next_depth);
    let _depth_guard = EvalDepthGuard(&env.eval_depth);
    env.fn_ctx.charge_steps(1)?;

    // Check precomputed aggregate/window slot on the innermost scope first.
    let span = expr.span();
    if let Some(inner) = scopes.last() {
        if let Some(pre) = inner.precomputed {
            for (i, (s, e, v)) in pre.iter().enumerate() {
                if *s == span.start && *e == span.end {
                    let is_json = inner
                        .precomputed_json
                        .and_then(|fl| fl.get(i).copied())
                        .unwrap_or(false);
                    return Ok((v.clone(), is_json));
                }
            }
        }
    }

    match expr {
        Expr::Null { .. } => Ok((SqlValue::Null, false)),
        Expr::Boolean { value, .. } => Ok((SqlValue::Int(i64::from(*value)), false)),
        Expr::String(s) => Ok((SqlValue::text(s.value.as_str()), false)),
        Expr::Blob(b) => Ok((SqlValue::blob(b.value.clone()), false)),
        Expr::Number(n) => {
            let val = if n.is_float {
                real_literal_value(n.text.as_bytes(), false)
            } else {
                integer_literal_value(n.text.as_bytes(), false)
                    .ok_or_else(|| SqlError::runtime("hex literal too big"))?
            };
            Ok((val, false))
        }
        Expr::CurrentTime { keyword, .. } => {
            let val = match keyword {
                CurrentTimeKeyword::CurrentDate => date_named(&[], &env.fn_ctx, "current_date")?,
                CurrentTimeKeyword::CurrentTime => time_named(&[], &env.fn_ctx, "current_time")?,
                CurrentTimeKeyword::CurrentTimestamp => {
                    datetime_named(&[], &env.fn_ctx, "current_timestamp")?
                }
            };
            Ok((val, false))
        }
        Expr::Variable(v) => Ok((env.params.resolve(v.index, &v.text), false)),
        Expr::Column(c) => {
            let (val, _, _, is_json) = resolve_column_ref(c, scopes, env.dqs)?;
            Ok((val, is_json))
        }
        Expr::Unary { op, operand, .. } => {
            // SQLite literal negation (`-9223372036854775808`, `-0x8000...`, `-1.5`):
            if *op == UnaryOp::Neg {
                if let Expr::Number(n) = operand.as_ref() {
                    let val = if n.is_float {
                        real_literal_value(n.text.as_bytes(), true)
                    } else {
                        integer_literal_value(n.text.as_bytes(), true)
                            .ok_or_else(|| SqlError::runtime("hex literal too big"))?
                    };
                    return Ok((val, false));
                }
            }
            let (v, is_json) = eval_expr_tagged(operand, scopes, env)?;
            Ok(match op {
                UnaryOp::Pos => (v, is_json),
                _ => (unary_value(*op, &v, env), false),
            })
        }
        Expr::Binary {
            op, left, right, ..
        } => eval_binary(*op, left, right, scopes, env),
        Expr::IsNull { not, operand, .. } => {
            let (v, _) = eval_expr_tagged(operand, scopes, env)?;
            let res = if *not { !v.is_null() } else { v.is_null() };
            Ok((SqlValue::Int(i64::from(res)), false))
        }
        Expr::Like {
            op,
            not,
            left,
            right,
            escape,
            ilike,
            ..
        } => {
            let (s_val, _) = eval_expr_tagged(left, scopes, env)?;
            let _held = env.hold(&s_val, right)?;
            let (p_val, _) = eval_expr_tagged(right, scopes, env)?;
            let e_val = match escape {
                Some(esc) => Some(eval_expr(esc, scopes, env)?),
                None => None,
            };
            let matched = match op {
                LikeOperator::Like => {
                    let info = if *ilike || !env.options.case_sensitive_like {
                        LIKE_INFO
                    } else {
                        LIKE_CASE_SENSITIVE_INFO
                    };
                    like_values(&p_val, &s_val, e_val.as_ref(), &env.fn_ctx, info)?
                }
                LikeOperator::Glob => {
                    if escape.is_some() {
                        return Err(SqlError::runtime(
                            "wrong number of arguments to function glob()",
                        ));
                    }
                    like_values(&p_val, &s_val, None, &env.fn_ctx, GLOB_INFO)?
                }
                LikeOperator::Regexp => {
                    if escape.is_some() {
                        return Err(SqlError::runtime(
                            "wrong number of arguments to function regexp()",
                        ));
                    }
                    if env.options.functions.has_custom_scalar("regexp", 2) {
                        env.options
                            .functions
                            .call_scalar("regexp", &[p_val, s_val], &env.fn_ctx)?
                            .0
                    } else {
                        return Err(SqlError::runtime("no such function: REGEXP"));
                    }
                }
                LikeOperator::Match => {
                    if escape.is_some() {
                        return Err(SqlError::runtime(
                            "wrong number of arguments to function match()",
                        ));
                    }
                    if env.options.functions.has_custom_scalar("match", 2) {
                        env.options
                            .functions
                            .call_scalar("match", &[p_val, s_val], &env.fn_ctx)?
                            .0
                    } else {
                        return Err(SqlError::runtime("no such function: MATCH"));
                    }
                }
            };
            let out = if *not {
                negate_match(matched, env)
            } else {
                matched
            };
            Ok((out, false))
        }
        Expr::Between {
            not,
            operand,
            low,
            high,
            ..
        } => {
            let has_vector_or_subq = is_row_value_expr(operand)
                || is_row_value_expr(low)
                || is_row_value_expr(high)
                || matches!(operand.as_ref(), Expr::Subquery { .. })
                || matches!(low.as_ref(), Expr::Subquery { .. })
                || matches!(high.as_ref(), Expr::Subquery { .. });
            if has_vector_or_subq {
                let mut large = env.large_values();
                let (xvals, xaffs, mut xcolls) = eval_row_vector(operand, scopes, env, &mut large)?;
                let (lvals, laffs, mut lcolls) = eval_row_vector(low, scopes, env, &mut large)?;
                let (hvals, haffs, mut hcolls) = eval_row_vector(high, scopes, env, &mut large)?;
                if xvals.len() != lvals.len() || xvals.len() != hvals.len() {
                    return Err(SqlError::runtime("row value misused"));
                }
                if xvals.len() == 1 {
                    if matches!(operand.as_ref(), Expr::Subquery { .. }) {
                        xcolls[0] = ExprCollation::none();
                    }
                    if matches!(low.as_ref(), Expr::Subquery { .. }) {
                        lcolls[0] = ExprCollation::none();
                    }
                    if matches!(high.as_ref(), Expr::Subquery { .. }) {
                        hcolls[0] = ExprCollation::none();
                    }
                }
                let ge_lo = compare_row_tuples(
                    CompareOp::Ge,
                    &xvals,
                    &xaffs,
                    &xcolls,
                    &lvals,
                    &laffs,
                    &lcolls,
                    env,
                )?;
                let le_hi = compare_row_tuples(
                    CompareOp::Le,
                    &xvals,
                    &xaffs,
                    &xcolls,
                    &hvals,
                    &haffs,
                    &hcolls,
                    env,
                )?;
                let in_range = match (ge_lo, le_hi) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                };
                let out = match in_range {
                    None => SqlValue::Null,
                    Some(b) => SqlValue::Int(i64::from(if *not { !b } else { b })),
                };
                return Ok((out, false));
            }
            let (x, x_aff, op_coll) = eval_compare_operand(operand, scopes, env)?;
            let _held = env.hold(&x, if may_be_large(low) { low } else { high })?;
            let (lo, lo_aff, lo_coll) = eval_compare_operand(low, scopes, env)?;
            let (hi, hi_aff, hi_coll) = eval_compare_operand(high, scopes, env)?;
            let aff_lo = comparison_affinity(x_aff, lo_aff);
            let aff_hi = comparison_affinity(x_aff, hi_aff);
            let coll_name_lo =
                comparison_collation_name(op_coll.as_operand(), lo_coll.as_operand());
            let coll_name_hi =
                comparison_collation_name(op_coll.as_operand(), hi_coll.as_operand());
            let coll_lo = env.lookup_opt_collation(coll_name_lo)?;
            let coll_hi = env.lookup_opt_collation(coll_name_hi)?;

            let ge_lo = compare_op(CompareOp::Ge, x.clone(), lo, Some(aff_lo), coll_lo);
            let le_hi = compare_op(CompareOp::Le, x, hi, Some(aff_hi), coll_hi);
            // 3-valued AND: false AND null == false
            let in_range = match (ge_lo, le_hi) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
            let out = match in_range {
                None => SqlValue::Null,
                Some(b) => SqlValue::Int(i64::from(if *not { !b } else { b })),
            };
            Ok((out, false))
        }
        Expr::InList {
            not,
            operand,
            items,
            ..
        } => eval_in_list(*not, operand, items, scopes, env),
        Expr::InSelect {
            not,
            operand,
            select,
            ..
        } => eval_in_select(*not, operand, select, scopes, env),
        Expr::InTable {
            not,
            operand,
            schema,
            table,
            args,
            ..
        } => {
            let schema_str = schema.as_ref().map(|n| n.name.as_str());
            if args.is_none() {
                if let Some(cached) = env.get_cached_in_table(schema_str, &table.name)? {
                    return eval_in_cached(*not, operand, &cached, false, scopes, env);
                }
            }
            let eval_args = match args {
                Some(list) => {
                    let mut v = Vec::with_capacity(list.len());
                    for a in list {
                        v.push(eval_expr(a, scopes, env)?);
                    }
                    Some(v)
                }
                None => None,
            };
            let (rhs_affs, rhs_colls, rows) = env.subqueries.run_in_table_with_meta(
                schema_str,
                &table.name,
                eval_args.as_deref(),
            )?;
            eval_in_rows(*not, operand, &rhs_affs, &rhs_colls, &rows, scopes, env)
        }
        Expr::Exists { select, .. } => {
            if let Some(cached) = env.get_cached_select(select, scopes, true)? {
                return Ok((SqlValue::Int(i64::from(!cached.rows.is_empty())), false));
            }
            if let Some((row, _)) = env.probe(select, scopes, true)? {
                return Ok((SqlValue::Int(i64::from(row.is_some())), false));
            }
            let (.., rows) = env.subqueries.run_select_first_row(select, scopes)?;
            Ok((SqlValue::Int(i64::from(!rows.is_empty())), false))
        }
        Expr::Subquery { select, .. } => {
            if let Some(cached) = env.get_cached_select(select, scopes, true)? {
                if cached.cols.len() != 1 {
                    return Err(wrong_width(cached.cols.len()));
                }
                let val = cached
                    .rows
                    .first()
                    .and_then(|r| r.first())
                    .cloned()
                    .unwrap_or(SqlValue::Null);
                return Ok((val, false));
            }
            if let Some((row, _)) = env.probe(select, scopes, false)? {
                return Ok((row.unwrap_or(SqlValue::Null), false));
            }
            let (cols, _, _, rows) = env.subqueries.run_select_first_row(select, scopes)?;
            if cols.len() != 1 {
                return Err(wrong_width(cols.len()));
            }
            let val = rows
                .first()
                .and_then(|r| r.first())
                .cloned()
                .unwrap_or(SqlValue::Null);
            Ok((val, false))
        }
        Expr::Cast {
            operand, type_name, ..
        } => {
            let (v, is_json) = eval_expr_tagged(operand, scopes, env)?;
            let decl = type_name.as_ref().map_or("", |t| t.text.as_str());
            let enc = env.options.collations.encoding();
            let v = cast_to_type(v, decl.as_bytes(), enc);
            // Text cast to text is what it was. Everything else JSON is cast to is not text.
            let is_json = is_json && matches!(v, SqlValue::Text(_));
            Ok((v, is_json))
        }
        Expr::Collate {
            operand, collation, ..
        } => {
            // Validate collation exists!
            let _ = env.lookup_collation(&collation.name)?;
            eval_expr_tagged(operand, scopes, env)
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            if let Some(base_expr) = operand {
                let is_vector_case = is_row_value_expr(base_expr)
                    || matches!(base_expr.as_ref(), Expr::Subquery { .. })
                    || whens.iter().any(|w| {
                        is_row_value_expr(&w.when) || matches!(w.when, Expr::Subquery { .. })
                    });
                if is_vector_case {
                    let mut large = env.large_values();
                    let (lvals, laffs, mut lcolls) =
                        eval_row_vector(base_expr, scopes, env, &mut large)?;
                    if lvals.len() == 1 && matches!(base_expr.as_ref(), Expr::Subquery { .. }) {
                        lcolls[0] = ExprCollation::none();
                    }
                    for w in whens {
                        let mut large = env.large_values();
                        let (rvals, raffs, mut rcolls) =
                            eval_row_vector(&w.when, scopes, env, &mut large)?;
                        if lvals.len() != rvals.len() {
                            return Err(SqlError::runtime(format!(
                                "row value misused: {} vs {} columns",
                                lvals.len(),
                                rvals.len()
                            )));
                        }
                        if rvals.len() == 1 && matches!(w.when, Expr::Subquery { .. }) {
                            rcolls[0] = ExprCollation::none();
                        }
                        if compare_row_tuples(
                            CompareOp::Eq,
                            &lvals,
                            &laffs,
                            &lcolls,
                            &rvals,
                            &raffs,
                            &rcolls,
                            env,
                        )? == Some(true)
                        {
                            return eval_expr_tagged(&w.then, scopes, env);
                        }
                    }
                } else {
                    let (base_val, base_aff, base_coll) =
                        eval_compare_operand(base_expr, scopes, env)?;
                    for w in whens {
                        let _held = env.hold(&base_val, &w.when)?;
                        let (wv, w_aff, w_coll) = eval_compare_operand(&w.when, scopes, env)?;
                        if !base_val.is_null() && !wv.is_null() {
                            let aff = comparison_affinity(base_aff, w_aff);
                            let cname = comparison_collation_name(
                                base_coll.as_operand(),
                                w_coll.as_operand(),
                            );
                            let coll = env.lookup_opt_collation(cname)?;
                            if compare_op(CompareOp::Eq, base_val.clone(), wv, Some(aff), coll)
                                == Some(true)
                            {
                                return eval_expr_tagged(&w.then, scopes, env);
                            }
                        }
                    }
                }
            } else {
                let enc = env.options.collations.encoding();
                for w in whens {
                    let (cond, _) = eval_expr_tagged(&w.when, scopes, env)?;
                    if boolean_value_enc(&cond, false, enc) {
                        return eval_expr_tagged(&w.then, scopes, env);
                    }
                }
            }
            match else_expr {
                Some(e) => eval_expr_tagged(e, scopes, env),
                None => Ok((SqlValue::Null, false)),
            }
        }
        Expr::Function(f) => {
            if let Some((calls, e)) = lifted_parts(f) {
                let value = |call: &Expr| eval_expr_tagged(call, scopes, env);
                let run = |scopes: &[EvalScope<'_>]| eval_expr_tagged(e, scopes, env);
                return with_values_of(calls, scopes, value, run);
            }
            if f.over.is_some() {
                return Err(SqlError::runtime(format!(
                    "misuse of window function {}()",
                    f.name.name
                )));
            }
            if env
                .options
                .functions
                .is_aggregate(&f.name.name, f.args.len(), f.star)
            {
                return Err(SqlError::runtime(format!(
                    "misuse of aggregate function {}()",
                    f.name.name
                )));
            }
            if f.filter.is_some() {
                return Err(SqlError::runtime(format!(
                    "FILTER may not be used with non-aggregate {}()",
                    f.name.name
                )));
            }
            if f.order_by.is_some() {
                return Err(SqlError::runtime(format!(
                    "ORDER BY may not be used with non-aggregate {}()",
                    f.name.name
                )));
            }
            // Short-circuit built-in conditional functions (SQLite evaluates only taken branches).
            let fn_name = f.name.name.as_str();
            check_likelihood(f, env.options)?;
            let is_coalesce = fn_name.eq_ignore_ascii_case("coalesce");
            let is_ifnull = !is_coalesce && fn_name.eq_ignore_ascii_case("ifnull");
            let is_iif = !is_coalesce
                && !is_ifnull
                && (fn_name.eq_ignore_ascii_case("iif") || fn_name.eq_ignore_ascii_case("if"));
            if (is_coalesce || is_ifnull || is_iif)
                && !env
                    .options
                    .functions
                    .has_custom_scalar(fn_name, f.args.len())
            {
                if is_coalesce {
                    if f.args.len() < 2 {
                        return Err(SqlError::runtime(
                            "wrong number of arguments to function coalesce()",
                        ));
                    }
                    for a in &f.args {
                        let (v, is_j) = eval_expr_tagged(a, scopes, env)?;
                        if !v.is_null() {
                            return Ok((v, is_j));
                        }
                    }
                    return Ok((SqlValue::Null, false));
                }
                if is_ifnull {
                    if f.args.len() != 2 {
                        return Err(SqlError::runtime(
                            "wrong number of arguments to function ifnull()",
                        ));
                    }
                    let (v0, j0) = eval_expr_tagged(&f.args[0], scopes, env)?;
                    if !v0.is_null() {
                        return Ok((v0, j0));
                    }
                    return eval_expr_tagged(&f.args[1], scopes, env);
                }
                if f.args.len() < 2 {
                    return Err(SqlError::runtime(format!(
                        "wrong number of arguments to function {}()",
                        f.name.name
                    )));
                }
                let enc = env.options.collations.encoding();
                let mut idx = 0;
                while idx + 1 < f.args.len() {
                    let (cond, _) = eval_expr_tagged(&f.args[idx], scopes, env)?;
                    if boolean_value_enc(&cond, false, enc) {
                        return eval_expr_tagged(&f.args[idx + 1], scopes, env);
                    }
                    idx += 2;
                }
                if idx < f.args.len() {
                    return eval_expr_tagged(&f.args[idx], scopes, env);
                }
                return Ok((SqlValue::Null, false));
            }
            let mut arg_vals = Vec::with_capacity(f.args.len());
            let mut json_mask: u64 = 0;
            let mut json_extra: Vec<bool> = if f.args.len() > 64 {
                Vec::with_capacity(f.args.len() - 64)
            } else {
                Vec::new()
            };
            // Explicit COLLATE on any arg overrides implicit collation (matching SQLite).
            let mut explicit_coll: Option<&Collation> = None;
            let mut implicit_coll: Option<&Collation> = None;
            let mut large = env.large_values();
            for (idx, a) in f.args.iter().enumerate() {
                let oc = expr_collation_ref(a, scopes);
                if let Some(cname) = oc.name {
                    if oc.explicit {
                        if explicit_coll.is_none() {
                            explicit_coll = Some(env.lookup_collation(cname)?);
                        }
                    } else if implicit_coll.is_none() {
                        implicit_coll = Some(env.lookup_collation(cname)?);
                    }
                }
                if large.any() && may_be_large(a) {
                    large.count_first()?;
                }
                let (v, is_j) = eval_expr_tagged(a, scopes, env)?;
                large.add(&v)?;
                if idx < 64 {
                    if is_j {
                        json_mask |= 1u64 << idx;
                    }
                } else {
                    json_extra.push(is_j);
                }
                arg_vals.push(v);
            }
            let coll_opt = match explicit_coll.or(implicit_coll) {
                Some(c) => Some(c),
                None if env.options.collations.encoding() != xdb_core::TextEncoding::Utf8 => {
                    Some(env.lookup_collation("BINARY")?)
                }
                None => None,
            };
            let extra_slice = (!json_extra.is_empty()).then_some(json_extra.as_slice());
            let call_ctx = env
                .fn_ctx
                .with_collation_and_json_flags(coll_opt, json_mask, extra_slice);
            env.options
                .functions
                .call_scalar(&f.name.name, &arg_vals, &call_ctx)
        }
        Expr::Vector { items, .. } => {
            if items.len() == 1 {
                eval_expr_tagged(&items[0], scopes, env)
            } else {
                Err(SqlError::runtime("row value misused"))
            }
        }
        Expr::Raise {
            action, message, ..
        } => {
            if !env.in_trigger {
                return Err(SqlError::runtime(
                    "RAISE() may only be used within a trigger-program",
                ));
            }
            let msg = match message {
                Some(mexpr) => {
                    let v = eval_expr(mexpr, scopes, env)?;
                    match v {
                        SqlValue::Null => None,
                        other => {
                            let cast = cast_value(
                                other,
                                Affinity::Text,
                                env.options.collations.encoding(),
                            )
                            .unwrap_or(SqlValue::Null);
                            match cast {
                                SqlValue::Text(b) => {
                                    Some(String::from_utf8_lossy(&b).into_owned())
                                }
                                _ => None,
                            }
                        }
                    }
                }
                None => None,
            };
            Err(SqlError::Raise {
                action: *action,
                message: msg,
            })
        }
    }
}

/// Evaluate an expression to a [`SqlValue`].
#[inline]
pub fn eval_expr(expr: &Expr, scopes: &[EvalScope<'_>], env: &EvalEnv<'_>) -> SqlResult<SqlValue> {
    eval_expr_tagged(expr, scopes, env).map(|(v, _)| v)
}

fn eval_binary(
    op: BinaryOp,
    left: &Expr,
    right: &Expr,
    scopes: &[EvalScope<'_>],
    env: &EvalEnv<'_>,
) -> SqlResult<(SqlValue, bool)> {
    // SQL 3-valued logic with short-circuiting for AND/OR
    let enc = env.options.collations.encoding();
    let is_logic = matches!(op, BinaryOp::And | BinaryOp::Or);
    let (left, right) = if is_logic && env.right_goes_first(left, right, scopes) {
        (right, left)
    } else {
        (left, right)
    };
    match op {
        BinaryOp::And => {
            let (lv, _) = eval_expr_tagged(left, scopes, env)?;
            if !lv.is_null() && !boolean_value_enc(&lv, false, enc) {
                return Ok((SqlValue::Int(0), false));
            }
            let _held = env.hold(&lv, right)?;
            let (rv, _) = eval_expr_tagged(right, scopes, env)?;
            if !rv.is_null() && !boolean_value_enc(&rv, false, enc) {
                return Ok((SqlValue::Int(0), false));
            }
            if lv.is_null() || rv.is_null() {
                return Ok((SqlValue::Null, false));
            }
            return Ok((SqlValue::Int(1), false));
        }
        BinaryOp::Or => {
            let (lv, _) = eval_expr_tagged(left, scopes, env)?;
            if !lv.is_null() && boolean_value_enc(&lv, false, enc) {
                return Ok((SqlValue::Int(1), false));
            }
            let _held = env.hold(&lv, right)?;
            let (rv, _) = eval_expr_tagged(right, scopes, env)?;
            if !rv.is_null() && boolean_value_enc(&rv, false, enc) {
                return Ok((SqlValue::Int(1), false));
            }
            if lv.is_null() || rv.is_null() {
                return Ok((SqlValue::Null, false));
            }
            return Ok((SqlValue::Int(0), false));
        }
        BinaryOp::Eq
        | BinaryOp::Ne
        | BinaryOp::Lt
        | BinaryOp::Le
        | BinaryOp::Gt
        | BinaryOp::Ge
        | BinaryOp::Is
        | BinaryOp::IsNot => {
            let cop = match op {
                BinaryOp::Eq => CompareOp::Eq,
                BinaryOp::Ne => CompareOp::Ne,
                BinaryOp::Lt => CompareOp::Lt,
                BinaryOp::Le => CompareOp::Le,
                BinaryOp::Gt => CompareOp::Gt,
                BinaryOp::Ge => CompareOp::Ge,
                BinaryOp::Is => CompareOp::Is,
                BinaryOp::IsNot => CompareOp::IsNot,
                _ => unreachable!(),
            };
            if let Some(want) = truth_test(op, right, scopes) {
                let (v, _) = eval_expr_tagged(left, scopes, env)?;
                return Ok((truth_test_value(op, &v, want, env), false));
            }
            // Row-value vector comparisons: `(a, b) = (c, d)`, `(a, b) = (SELECT x, y)`,
            // or `(SELECT 1, 2) = (SELECT 1, 2)`
            if is_row_value_expr(left)
                || is_row_value_expr(right)
                || matches!(
                    (left, right),
                    (Expr::Subquery { .. }, Expr::Subquery { .. })
                )
            {
                return eval_vector_compare(cop, left, right, scopes, env);
            }
            let (lv, laff, lcoll) = eval_compare_operand(left, scopes, env)?;
            let _held = env.hold(&lv, right)?;
            let (rv, raff, rcoll) = eval_compare_operand(right, scopes, env)?;
            let cname = comparison_collation_name(lcoll.as_operand(), rcoll.as_operand());
            if laff != Some(Affinity::Text) && raff != Some(Affinity::Text) {
                if let (SqlValue::Int(a), SqlValue::Int(b)) = (&lv, &rv) {
                    if let Some(cn) = cname {
                        if !cn.eq_ignore_ascii_case("BINARY")
                            && !cn.eq_ignore_ascii_case("NOCASE")
                            && !cn.eq_ignore_ascii_case("RTRIM")
                        {
                            let _ = env.lookup_collation(cn)?;
                        }
                    }
                    let c = a.cmp(b);
                    let res = match cop {
                        CompareOp::Eq | CompareOp::Is => c == Ordering::Equal,
                        CompareOp::Ne | CompareOp::IsNot => c != Ordering::Equal,
                        CompareOp::Lt => c == Ordering::Less,
                        CompareOp::Le => c != Ordering::Greater,
                        CompareOp::Gt => c == Ordering::Greater,
                        CompareOp::Ge => c != Ordering::Less,
                    };
                    return Ok((SqlValue::Int(i64::from(res)), false));
                }
            }
            let aff = comparison_affinity(laff, raff);
            let coll = env.lookup_opt_collation(cname)?;
            let out = match compare_op(cop, lv, rv, Some(aff), coll) {
                None => SqlValue::Null,
                Some(b) => SqlValue::Int(i64::from(b)),
            };
            return Ok((out, false));
        }
        _ => {}
    }

    let (lv, _) = eval_expr_tagged(left, scopes, env)?;
    let _held = env.hold(&lv, right)?;
    let (rv, _) = eval_expr_tagged(right, scopes, env)?;
    binary_values(op, &lv, &rv, env)
}

/// The second argument of `likelihood()` has to be written as a number.
pub(crate) fn check_likelihood(
    f: &xdb_parser::FunctionExpr,
    options: &QueryOptions,
) -> SqlResult<()> {
    let [_, probability] = f.args.as_slice() else {
        return Ok(());
    };
    if !f.name.name.eq_ignore_ascii_case("likelihood")
        || options.functions.has_custom_scalar("likelihood", 2)
    {
        return Ok(());
    }
    let mut e = probability;
    while let Expr::Unary {
        op: UnaryOp::Pos,
        operand,
        ..
    } = e
    {
        e = operand;
    }
    let ok = matches!(e, Expr::Number(n) if n.is_float
        && (0.0..=1.0).contains(&xdb_core::value::atof(n.text.as_bytes()).value));
    if ok {
        Ok(())
    } else {
        Err(SqlError::runtime(
            "second argument to likelihood() must be a constant between 0.0 and 1.0",
        ))
    }
}

/// `TRUE` or `FALSE` written without quotes, which may still be the name of a column.
pub(crate) fn truth_keyword(e: &Expr) -> Option<(bool, Option<&ColumnRef>)> {
    match e {
        Expr::Boolean { value, .. } => Some((*value, None)),
        Expr::Column(c)
            if c.schema.is_none() && c.table.is_none() && c.column.quote == QuoteStyle::None =>
        {
            let is = |word| c.column.name.eq_ignore_ascii_case(word);
            (is("true") || is("false")).then(|| (is("true"), Some(c)))
        }
        Expr::Collate { operand, .. } => truth_keyword(operand),
        _ => None,
    }
}

/// `x IS TRUE` and the like do not compare: they ask whether `x` is true, as 5 is. Returns the
/// truth value asked for.
fn truth_test(op: BinaryOp, right: &Expr, scopes: &[EvalScope<'_>]) -> Option<bool> {
    if !matches!(op, BinaryOp::Is | BinaryOp::IsNot) {
        return None;
    }
    let (want, name) = truth_keyword(right)?;
    let is_keyword =
        name.is_none_or(|c| matches!(resolve_column_ref(c, scopes, false), Ok((_, None, _, _))));
    is_keyword.then_some(want)
}

/// The answer to a [`truth_test`]. NULL is neither true nor false.
fn truth_test_value(op: BinaryOp, v: &SqlValue, want: bool, env: &EvalEnv<'_>) -> SqlValue {
    let enc = env.options.collations.encoding();
    let is = !v.is_null() && boolean_value_enc(v, false, enc) == want;
    SqlValue::Int(i64::from(is == (op == BinaryOp::Is)))
}

fn unary_value(op: UnaryOp, v: &SqlValue, env: &EvalEnv<'_>) -> SqlValue {
    let enc = env.options.collations.encoding();
    match op {
        UnaryOp::Pos => v.clone(),
        UnaryOp::Neg => negate_enc(v, enc),
        UnaryOp::BitNot => bit_not_enc(v, enc),
        UnaryOp::Not if v.is_null() => SqlValue::Null,
        UnaryOp::Not => SqlValue::Int(i64::from(!boolean_value_enc(v, false, enc))),
    }
}

/// The result of `NOT LIKE` and the like from that of `LIKE`.
fn negate_match(matched: SqlValue, env: &EvalEnv<'_>) -> SqlValue {
    unary_value(UnaryOp::Not, &matched, env)
}

/// Apply an operator that is neither logical nor a comparison. Also tells whether the result has
/// the JSON subtype.
fn binary_values(
    op: BinaryOp,
    lv: &SqlValue,
    rv: &SqlValue,
    env: &EvalEnv<'_>,
) -> SqlResult<(SqlValue, bool)> {
    let enc = env.options.collations.encoding();
    let out = match op {
        BinaryOp::Add => arith_enc(ArithOp::Add, lv, rv, enc),
        BinaryOp::Sub => arith_enc(ArithOp::Subtract, lv, rv, enc),
        BinaryOp::Mul => arith_enc(ArithOp::Multiply, lv, rv, enc),
        BinaryOp::Div => arith_enc(ArithOp::Divide, lv, rv, enc),
        BinaryOp::Rem => arith_enc(ArithOp::Remainder, lv, rv, enc),
        BinaryOp::BitAnd => bitwise_enc(BitOp::And, lv, rv, enc),
        BinaryOp::BitOr => bitwise_enc(BitOp::Or, lv, rv, enc),
        BinaryOp::LShift => bitwise_enc(BitOp::ShiftLeft, lv, rv, enc),
        BinaryOp::RShift => bitwise_enc(BitOp::ShiftRight, lv, rv, enc),
        BinaryOp::Concat => {
            let (mut l_digits, mut r_digits) = ([0; 24], [0; 24]);
            let (Some(lb), Some(rb)) = (
                text_bytes_in(lv, &mut l_digits),
                text_bytes_in(rv, &mut r_digits),
            ) else {
                return Ok((SqlValue::Null, false));
            };
            let total = lb
                .len()
                .checked_add(rb.len())
                .ok_or_else(SqlError::too_big)?;
            if total > env.fn_ctx.limits.max_length {
                return Err(SqlError::too_big());
            }
            env.fn_ctx.charge_steps((total / 256) as u64 + 1)?;
            if let Some(m) = env.fn_ctx.meter {
                m.reserve_memory(total as u64)?;
                m.release_memory(total as u64);
            }
            let mut buf = Vec::with_capacity(total);
            buf.extend_from_slice(&lb);
            buf.extend_from_slice(&rb);
            SqlValue::Text(buf.into_boxed_slice())
        }
        BinaryOp::Ptr => {
            let v = eval_json_arrow_metered(lv, rv, false, &env.fn_ctx)?;
            let is_j = !v.is_null();
            return Ok((v, is_j));
        }
        BinaryOp::Ptr2 => {
            return Ok((eval_json_arrow_metered(lv, rv, true, &env.fn_ctx)?, false));
        }
        _ => unreachable!(),
    };
    Ok((out, false))
}

fn is_row_value_expr(expr: &Expr) -> bool {
    matches!(expr, Expr::Vector { items, .. } if items.len() > 1)
}

type RowVector = (Vec<SqlValue>, Vec<Option<Affinity>>, Vec<ExprCollation>);

fn eval_compare_operand<'a>(
    expr: &'a Expr,
    scopes: &[EvalScope<'a>],
    env: &EvalEnv<'_>,
) -> SqlResult<(SqlValue, Option<Affinity>, BorrowedCollation<'a>)> {
    match expr {
        Expr::Column(c) => {
            env.fn_ctx.charge_steps(1)?;
            let (val, aff, coll, _) = resolve_column_ref(c, scopes, env.dqs)?;
            let bc = BorrowedCollation {
                name: coll,
                explicit: false,
            };
            Ok((val, aff, bc))
        }
        Expr::Number(n) => {
            env.fn_ctx.charge_steps(1)?;
            let val = if n.is_float {
                real_literal_value(n.text.as_bytes(), false)
            } else {
                integer_literal_value(n.text.as_bytes(), false)
                    .ok_or_else(|| SqlError::runtime("hex literal too big"))?
            };
            Ok((val, None, BorrowedCollation::NONE))
        }
        Expr::String(s) => {
            env.fn_ctx.charge_steps(1)?;
            Ok((SqlValue::text(s.value.as_str()), None, BorrowedCollation::NONE))
        }
        Expr::Null { .. } => {
            env.fn_ctx.charge_steps(1)?;
            Ok((SqlValue::Null, None, BorrowedCollation::NONE))
        }
        Expr::Boolean { value, .. } => {
            env.fn_ctx.charge_steps(1)?;
            Ok((SqlValue::Int(i64::from(*value)), None, BorrowedCollation::NONE))
        }
        Expr::Variable(v) => {
            env.fn_ctx.charge_steps(1)?;
            Ok((
                env.params.resolve(v.index, &v.text),
                None,
                BorrowedCollation::NONE,
            ))
        }
        Expr::Subquery { select, .. } => {
            env.fn_ctx.charge_steps(1)?;
            if let Some(cached) = env.get_cached_select(select, scopes, true)? {
                if cached.cols.len() != 1 {
                    return Err(wrong_width(cached.cols.len()));
                }
                let val = cached
                    .rows
                    .first()
                    .and_then(|r| r.first())
                    .cloned()
                    .unwrap_or(SqlValue::Null);
                let aff = cached.affs.first().copied().flatten();
                return Ok((val, aff, BorrowedCollation::NONE));
            }
            if let Some((row, aff)) = env.probe(select, scopes, false)? {
                return Ok((
                    row.unwrap_or(SqlValue::Null),
                    aff,
                    BorrowedCollation::NONE,
                ));
            }
            let (cols, affs, _, rows) = env.subqueries.run_select_first_row(select, scopes)?;
            if cols.len() != 1 {
                return Err(wrong_width(cols.len()));
            }
            let val = rows
                .first()
                .and_then(|r| r.first())
                .cloned()
                .unwrap_or(SqlValue::Null);
            let aff = affs.first().copied().flatten();
            Ok((val, aff, BorrowedCollation::NONE))
        }
        Expr::Collate {
            operand, collation, ..
        } => {
            env.fn_ctx.charge_steps(1)?;
            let depth = env.eval_depth.get() + 1;
            if depth > MAX_EVAL_DEPTH {
                return Err(SqlError::runtime("Expression tree is too large"));
            }
            env.eval_depth.set(depth);
            let _depth_guard = EvalDepthGuard(&env.eval_depth);
            let _ = env.lookup_collation(&collation.name)?;
            let (val, aff, _) = eval_compare_operand(operand, scopes, env)?;
            Ok((
                val,
                aff,
                BorrowedCollation {
                    name: Some(collation.name.as_str()),
                    explicit: true,
                },
            ))
        }
        _ => {
            let (v, _) = eval_expr_tagged(expr, scopes, env)?;
            Ok((v, expr_affinity(expr, scopes), expr_collation_ref(expr, scopes)))
        }
    }
}

fn eval_row_vector(
    expr: &Expr,
    scopes: &[EvalScope<'_>],
    env: &EvalEnv<'_>,
    large: &mut LargeValues<'_>,
) -> SqlResult<RowVector> {
    match expr {
        Expr::Vector { items, .. } => {
            let mut vals = Vec::with_capacity(items.len());
            let mut affs = Vec::with_capacity(items.len());
            let mut colls = Vec::with_capacity(items.len());
            for item in items {
                let (v, a, c) = eval_compare_operand(item, scopes, env)?;
                large.add(&v)?;
                vals.push(v);
                affs.push(a);
                colls.push(ExprCollation {
                    name: c.name.map(Into::into),
                    explicit: c.explicit,
                });
            }
            Ok((vals, affs, colls))
        }
        Expr::Subquery { select, .. } => {
            if let Some(cached) = env.get_cached_select(select, scopes, true)? {
                let width = cached.cols.len();
                let vals = cached
                    .rows
                    .first()
                    .cloned()
                    .unwrap_or_else(|| vec![SqlValue::Null; width]);
                return Ok((vals, cached.affs.clone(), cached.colls.clone()));
            }
            let (cols, affs, colls, rows) = env.subqueries.run_select_first_row(select, scopes)?;
            let width = cols.len();
            let vals = rows
                .into_iter()
                .next()
                .unwrap_or_else(|| vec![SqlValue::Null; width]);
            Ok((vals, affs, colls))
        }
        Expr::Collate {
            operand, collation, ..
        } => {
            let _ = env.lookup_collation(&collation.name)?;
            let (vals, affs, mut colls) = eval_row_vector(operand, scopes, env, large)?;
            if colls.len() == 1 {
                colls[0] = ExprCollation::explicit(collation.name.clone());
            }
            Ok((vals, affs, colls))
        }
        other => Ok((
            vec![eval_expr(other, scopes, env)?],
            vec![expr_affinity(other, scopes)],
            vec![expr_collation(other, scopes)],
        )),
    }
}

fn eval_vector_compare(
    cop: CompareOp,
    left: &Expr,
    right: &Expr,
    scopes: &[EvalScope<'_>],
    env: &EvalEnv<'_>,
) -> SqlResult<(SqlValue, bool)> {
    let mut large = env.large_values();
    let (lvals, laffs, mut lcolls) = eval_row_vector(left, scopes, env, &mut large)?;
    let (rvals, raffs, mut rcolls) = eval_row_vector(right, scopes, env, &mut large)?;
    if lvals.len() != rvals.len() {
        return Err(SqlError::runtime(format!(
            "row value misused: {} vs {} columns",
            lvals.len(),
            rvals.len()
        )));
    }
    if lvals.len() == 1 {
        if matches!(left, Expr::Subquery { .. }) {
            lcolls[0] = ExprCollation::none();
        }
        if matches!(right, Expr::Subquery { .. }) {
            rcolls[0] = ExprCollation::none();
        }
    }
    let res = compare_row_tuples(cop, &lvals, &laffs, &lcolls, &rvals, &raffs, &rcolls, env)?;
    Ok((
        match res {
            None => SqlValue::Null,
            Some(b) => SqlValue::Int(i64::from(b)),
        },
        false,
    ))
}

#[allow(clippy::too_many_arguments)]
fn compare_row_tuples(
    cop: CompareOp,
    lvals: &[SqlValue],
    laffs: &[Option<Affinity>],
    lcolls: &[ExprCollation],
    rvals: &[SqlValue],
    raffs: &[Option<Affinity>],
    rcolls: &[ExprCollation],
    env: &EvalEnv<'_>,
) -> SqlResult<Option<bool>> {
    let n = lvals.len();
    let null_eq = matches!(cop, CompareOp::Is | CompareOp::IsNot);
    let mut saw_null = false;

    for i in 0..n {
        let aff = comparison_affinity(laffs[i], raffs[i]);
        let cname = comparison_collation_name(lcolls[i].as_operand(), rcolls[i].as_operand());
        let coll = env.lookup_opt_collation(cname)?;
        let (lv, rv) = apply_comparison_affinity(lvals[i].clone(), rvals[i].clone(), Some(aff));

        if lv.is_null() || rv.is_null() {
            if null_eq {
                if !(lv.is_null() && rv.is_null()) {
                    return Ok(Some(cop == CompareOp::IsNot));
                }
                continue;
            }
            saw_null = true;
            if matches!(cop, CompareOp::Lt | CompareOp::Le | CompareOp::Gt | CompareOp::Ge) {
                return Ok(None);
            }
            continue;
        }
        let ord = mem_compare(&lv, &rv, coll);
        if ord != Ordering::Equal {
            return Ok(Some(match cop {
                CompareOp::Eq | CompareOp::Is => false,
                CompareOp::Ne | CompareOp::IsNot => true,
                CompareOp::Lt | CompareOp::Le => ord == Ordering::Less,
                CompareOp::Gt | CompareOp::Ge => ord == Ordering::Greater,
            }));
        }
    }

    if saw_null {
        return Ok(None);
    }
    Ok(Some(match cop {
        CompareOp::Eq | CompareOp::Is | CompareOp::Le | CompareOp::Ge => true,
        CompareOp::Ne | CompareOp::IsNot | CompareOp::Lt | CompareOp::Gt => false,
    }))
}

fn eval_in_list(
    not: bool,
    operand: &Expr,
    items: &[Expr],
    scopes: &[EvalScope<'_>],
    env: &EvalEnv<'_>,
) -> SqlResult<(SqlValue, bool)> {
    if items.is_empty() {
        return Ok((SqlValue::Int(i64::from(not)), false));
    }
    // Row-value IN list: `(a, b) IN ((1, 2), (3, NULL))` or `(SELECT a, b) IN ((1, 2))`
    if is_row_value_expr(operand) || matches!(operand, Expr::Subquery { .. }) {
        let mut large = env.large_values();
        let (lvals, laffs, mut lcolls) = eval_row_vector(operand, scopes, env, &mut large)?;
        let width = lvals.len();
        if width == 1 && matches!(operand, Expr::Subquery { .. }) {
            lcolls[0] = ExprCollation::none();
        }
        let mut saw_null = false;
        for item in items {
            let mut large = env.large_values();
            let (rvals, raffs, rcolls) = eval_row_vector(item, scopes, env, &mut large)?;
            if rvals.len() != width {
                return Err(SqlError::runtime(format!(
                    "row value misused: {} vs {} columns",
                    width,
                    rvals.len()
                )));
            }
            let mut row_null = false;
            let mut row_match = true;
            for i in 0..width {
                let eff_aff = if items.len() == 1 {
                    comparison_affinity(laffs[i], raffs[i])
                } else {
                    in_affinity(laffs[i], None)
                };
                let (lv, rv) =
                    apply_comparison_affinity(lvals[i].clone(), rvals[i].clone(), Some(eff_aff));
                if lv.is_null() || rv.is_null() {
                    row_null = true;
                    continue;
                }
                let rhs_op = if items.len() == 1 {
                    rcolls[i].as_operand()
                } else {
                    None
                };
                let cname = comparison_collation_name(lcolls[i].as_operand(), rhs_op);
                let coll = env.lookup_opt_collation(cname)?;
                if mem_compare(&lv, &rv, coll) != Ordering::Equal {
                    row_match = false;
                    break;
                }
            }
            if row_match && !row_null {
                return Ok((SqlValue::Int(i64::from(!not)), false));
            }
            if row_match && row_null {
                saw_null = true;
            }
        }
        return Ok((
            if saw_null {
                SqlValue::Null
            } else {
                SqlValue::Int(i64::from(not))
            },
            false,
        ));
    }

    if items.iter().any(|it| matches!(it, Expr::Vector { .. })) {
        return Err(SqlError::runtime("row value misused"));
    }

    let (lhs_val, lhs_aff, lhs_coll) = eval_compare_operand(operand, scopes, env)?;
    let aff = in_affinity(lhs_aff, None);

    if lhs_val.is_null() {
        // Per SQLite: single-item `x IN (e)` folds to `x = e` and validates RHS collations
        // even when `x` is NULL!
        if items.len() == 1 {
            let mut walk = &items[0];
            while let Expr::Collate {
                operand: inner,
                collation,
                ..
            } = walk
            {
                let _ = env.lookup_collation(&collation.name)?;
                walk = inner;
            }
            if let Some(cname) = expr_collation_ref(&items[0], scopes).name {
                let _ = env.lookup_collation(cname)?;
            }
        }
        return Ok((SqlValue::Null, false));
    }
    let mut saw_null = false;
    for item in items {
        let _held = env.hold(&lhs_val, item)?;
        let rv = eval_expr(item, scopes, env)?;
        if rv.is_null() {
            saw_null = true;
            continue;
        }
        // SQLite only folds `x IN (rhs)` to `x = rhs` (inheriting RHS collation) when `rhs` is
        // a column-free constant expression; column-bearing RHS keeps LHS collation!
        let rcoll = if items.len() == 1 && !expr_contains_column_ref(item, scopes) {
            expr_collation_ref(item, scopes)
        } else {
            BorrowedCollation::NONE
        };
        let cname = comparison_collation_name(lhs_coll.as_operand(), rcoll.as_operand());
        let coll = env.lookup_opt_collation(cname)?;
        let (lv, rhs_coerced) = apply_comparison_affinity(lhs_val.clone(), rv, Some(aff));
        if mem_compare(&lv, &rhs_coerced, coll) == Ordering::Equal {
            return Ok((SqlValue::Int(i64::from(!not)), false));
        }
    }
    if saw_null {
        Ok((SqlValue::Null, false))
    } else {
        Ok((SqlValue::Int(i64::from(not)), false))
    }
}

fn expr_contains_column_ref(expr: &Expr, scopes: &[EvalScope<'_>]) -> bool {
    match expr {
        Expr::Column(c) => {
            // Unquoted `true`/`false` without qualifiers are boolean literals unless a column
            // literally named `true`/`false` resolves in scope!
            if c.schema.is_none()
                && c.table.is_none()
                && c.column.quote == QuoteStyle::None
                && (c.column.name.eq_ignore_ascii_case("true")
                    || c.column.name.eq_ignore_ascii_case("false"))
            {
                return resolve_column_meta(c, scopes).is_some();
            }
            true
        }
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. } => expr_contains_column_ref(operand, scopes),
        Expr::Binary { left, right, .. } => {
            expr_contains_column_ref(left, scopes) || expr_contains_column_ref(right, scopes)
        }
        Expr::Like {
            left,
            right,
            escape,
            ..
        } => {
            expr_contains_column_ref(left, scopes)
                || expr_contains_column_ref(right, scopes)
                || escape
                    .as_deref()
                    .is_some_and(|e| expr_contains_column_ref(e, scopes))
        }
        Expr::Between {
            operand, low, high, ..
        } => {
            expr_contains_column_ref(operand, scopes)
                || expr_contains_column_ref(low, scopes)
                || expr_contains_column_ref(high, scopes)
        }
        Expr::InList { operand, items, .. } => {
            expr_contains_column_ref(operand, scopes)
                || items.iter().any(|i| expr_contains_column_ref(i, scopes))
        }
        Expr::InSelect { operand, .. } | Expr::InTable { operand, .. } => {
            expr_contains_column_ref(operand, scopes)
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_contains_column_ref(e, scopes))
                || whens.iter().any(|w| {
                    expr_contains_column_ref(&w.when, scopes)
                        || expr_contains_column_ref(&w.then, scopes)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|e| expr_contains_column_ref(e, scopes))
        }
        Expr::Function(f) => f.args.iter().any(|a| expr_contains_column_ref(a, scopes)),
        Expr::Vector { items, .. } => items.iter().any(|i| expr_contains_column_ref(i, scopes)),
        Expr::Raise { message, .. } => message
            .as_deref()
            .is_some_and(|m| expr_contains_column_ref(m, scopes)),
        _ => false,
    }
}

/// Returns `true` if `expr` contains a `RAISE(...)` node anywhere in its subtree.
pub fn expr_contains_raise(expr: &Expr) -> bool {
    any_in_expr(expr, &is_raise)
}

/// Returns `true` if `stmt` contains a `RAISE(...)` expression anywhere in its AST.
pub fn select_contains_raise(stmt: &xdb_parser::SelectStmt) -> bool {
    any_in_select(stmt, &is_raise)
}

pub fn from_contains_raise(from: &xdb_parser::FromSource) -> bool {
    any_in_from(from, &is_raise)
}

fn is_raise(part: Part<'_>) -> bool {
    matches!(part, Part::Expr(Expr::Raise { .. }))
}

impl<'a> CachedSelect<'a> {
    fn get_or_build_1col_lookup(
        &self,
        eff_aff: Affinity,
        cname: Option<&str>,
        coll: Option<&Collation>,
        env: &EvalEnv<'a>,
    ) -> SqlResult<Rc<SortedInLookup<'a>>> {
        let key = (eff_aff, CollKey::from_opt(cname));
        let mut entries = self.sorted_1col.borrow_mut();
        if let Some((_, existing)) = entries.iter().find(|(k, _)| *k == key) {
            return Ok(Rc::clone(existing));
        }
        let hash_coll: Option<BuiltinCollation> = match coll {
            None => Some(BuiltinCollation::Binary),
            Some(Collation::Builtin { kind, encoding }) => {
                if *encoding != TextEncoding::Utf8 {
                    None
                } else {
                    Some(*kind)
                }
            }
            Some(Collation::Custom { .. }) => None,
        };
        let has_meter = env.fn_ctx.meter.is_some();
        let mut mem = MemoryGuard::new(env.fn_ctx.meter);

        // Zero-clone fast path when affinity preserves integers and every row is Int or Null.
        if hash_coll.is_some() && eff_aff != Affinity::Text && eff_aff != Affinity::Real {
            let mut has_null = false;
            let mut all_ints = true;
            let mut non_null_count = 0usize;
            let mut min_v = i64::MAX;
            let mut max_v = i64::MIN;
            for row in self.rows.iter() {
                if row.len() != 1 {
                    return Err(SqlError::runtime("row value width mismatch in IN"));
                }
                match row[0] {
                    SqlValue::Int(i) => {
                        if i < min_v {
                            min_v = i;
                        }
                        if i > max_v {
                            max_v = i;
                        }
                        non_null_count += 1;
                    }
                    SqlValue::Null => has_null = true,
                    _ => {
                        all_ints = false;
                        break;
                    }
                }
            }
            if all_ints {
                if has_meter {
                    env.fn_ctx.charge_steps(self.rows.len() as u64)?;
                }
                let index = if non_null_count > 0 && (i128::from(max_v) - i128::from(min_v)) <= 65_535
                {
                    let span = (i128::from(max_v) - i128::from(min_v)) as usize;
                    let words = (span >> 6) + 1;
                    if has_meter {
                        mem.reserve((words as u64).saturating_mul(8))?;
                    }
                    let mut bits = vec![0u64; words];
                    for row in self.rows.iter() {
                        if let SqlValue::Int(i) = row[0] {
                            let off = i.wrapping_sub(min_v) as u64 as usize;
                            bits[off >> 6] |= 1u64 << (off & 63);
                        }
                    }
                    InLookupIndex::IntBitset {
                        min: min_v,
                        max: max_v,
                        bits: Rc::from(bits),
                    }
                } else {
                    if has_meter {
                        mem.reserve((non_null_count as u64).saturating_mul(8))?;
                    }
                    let mut ints = Vec::with_capacity(non_null_count);
                    for row in self.rows.iter() {
                        if let SqlValue::Int(i) = row[0] {
                            ints.push(i);
                        }
                    }
                    ints.sort_unstable();
                    ints.dedup();
                    InLookupIndex::IntSorted(ints.into_boxed_slice())
                };
                let lookup = Rc::new(SortedInLookup {
                    index,
                    has_null,
                    _mem: mem,
                });
                entries.push((key, Rc::clone(&lookup)));
                return Ok(lookup);
            }
        }

        let mut has_null = false;
        let mut all_ints = hash_coll.is_some();
        let mut nocase_has_nul = false;
        let mut coerced = Vec::with_capacity(self.rows.len());
        let mut bytes = (self.rows.len() as u64).saturating_mul(24);
        for row in self.rows.iter() {
            if has_meter {
                env.fn_ctx.charge_steps(1)?;
            }
            if row.len() != 1 {
                return Err(SqlError::runtime("row value width mismatch in IN"));
            }
            let rv = apply_affinity(row[0].clone(), eff_aff);
            if rv.is_null() {
                has_null = true;
            } else {
                if !matches!(rv, SqlValue::Int(_)) {
                    all_ints = false;
                }
                if hash_coll == Some(BuiltinCollation::Nocase) {
                    if let SqlValue::Text(ref b) = rv {
                        if b.contains(&0) {
                            nocase_has_nul = true;
                        }
                    }
                }
                bytes = bytes.saturating_add(estimate_value_bytes(&rv));
                coerced.push(rv);
            }
        }
        if has_meter {
            mem.reserve(bytes)?;
        }
        let index = if all_ints {
            let mut ints = Vec::with_capacity(coerced.len());
            let mut min_v = i64::MAX;
            let mut max_v = i64::MIN;
            for v in coerced {
                if let SqlValue::Int(i) = v {
                    if i < min_v {
                        min_v = i;
                    }
                    if i > max_v {
                        max_v = i;
                    }
                    ints.push(i);
                }
            }
            if !ints.is_empty() && (i128::from(max_v) - i128::from(min_v)) <= 65_535 {
                let span = (i128::from(max_v) - i128::from(min_v)) as usize;
                let words = (span >> 6) + 1;
                mem.reserve((words as u64).saturating_mul(8))?;
                let mut bits = vec![0u64; words];
                for i in ints {
                    let off = (i128::from(i) - i128::from(min_v)) as usize;
                    bits[off >> 6] |= 1u64 << (off & 63);
                }
                InLookupIndex::IntBitset {
                    min: min_v,
                    max: max_v,
                    bits: Rc::from(bits),
                }
            } else {
                ints.sort_unstable();
                ints.dedup();
                InLookupIndex::IntSorted(ints.into_boxed_slice())
            }
        } else if let Some(hc) = hash_coll.filter(|_| !nocase_has_nul) {
            let mut set = HashSet::with_capacity(coerced.len());
            for v in &coerced {
                if let Some(hk) = InHashKey::from_value(v, hc) {
                    set.insert(hk);
                }
            }
            InLookupIndex::Hashed { coll: hc, set }
        } else {
            sort_dedup_values(&mut coerced, coll);
            InLookupIndex::Sorted(coerced)
        };
        let lookup = Rc::new(SortedInLookup {
            index,
            has_null,
            _mem: mem,
        });
        entries.push((key, Rc::clone(&lookup)));
        Ok(lookup)
    }
}

/// Build a [`SortedInLookup`] directly from a flat 1-column slice (used by the streaming
/// `IN (SELECT col FROM tbl)` fast path to avoid materializing `Vec<Vec<SqlValue>>`).
fn build_1col_lookup_from_vals<'a>(
    vals: &[SqlValue],
    eff_aff: Affinity,
    _cname: Option<&str>,
    coll: Option<&Collation>,
    env: &EvalEnv<'a>,
) -> SqlResult<Rc<SortedInLookup<'a>>> {
    let hash_coll: Option<BuiltinCollation> = match coll {
        None => Some(BuiltinCollation::Binary),
        Some(Collation::Builtin { kind, encoding }) => {
            if *encoding != TextEncoding::Utf8 {
                None
            } else {
                Some(*kind)
            }
        }
        Some(Collation::Custom { .. }) => None,
    };
    let has_meter = env.fn_ctx.meter.is_some();
    let mut mem = MemoryGuard::new(env.fn_ctx.meter);

    if hash_coll.is_some() && eff_aff != Affinity::Text && eff_aff != Affinity::Real {
        let mut has_null = false;
        let mut all_ints = true;
        let mut non_null_count = 0usize;
        let mut min_v = i64::MAX;
        let mut max_v = i64::MIN;
        for v in vals {
            match *v {
                SqlValue::Int(i) => {
                    if i < min_v {
                        min_v = i;
                    }
                    if i > max_v {
                        max_v = i;
                    }
                    non_null_count += 1;
                }
                SqlValue::Null => has_null = true,
                _ => {
                    all_ints = false;
                    break;
                }
            }
        }
        if all_ints {
            if has_meter {
                env.fn_ctx.charge_steps(vals.len() as u64)?;
            }
            let index = if non_null_count > 0 && (i128::from(max_v) - i128::from(min_v)) <= 65_535 {
                let span = (i128::from(max_v) - i128::from(min_v)) as usize;
                let words = (span >> 6) + 1;
                if has_meter {
                    mem.reserve((words as u64).saturating_mul(8))?;
                }
                let mut bits = vec![0u64; words];
                for v in vals {
                    if let SqlValue::Int(i) = *v {
                        let off = i.wrapping_sub(min_v) as u64 as usize;
                        bits[off >> 6] |= 1u64 << (off & 63);
                    }
                }
                InLookupIndex::IntBitset {
                    min: min_v,
                    max: max_v,
                    bits: Rc::from(bits),
                }
            } else {
                if has_meter {
                    mem.reserve((non_null_count as u64).saturating_mul(8))?;
                }
                let mut ints = Vec::with_capacity(non_null_count);
                for v in vals {
                    if let SqlValue::Int(i) = *v {
                        ints.push(i);
                    }
                }
                ints.sort_unstable();
                ints.dedup();
                InLookupIndex::IntSorted(ints.into_boxed_slice())
            };
            return Ok(Rc::new(SortedInLookup {
                index,
                has_null,
                _mem: mem,
            }));
        }
    }

    let mut has_null = false;
    let mut all_ints = hash_coll.is_some();
    let mut nocase_has_nul = false;
    let mut coerced = Vec::with_capacity(vals.len());
    let mut bytes = (vals.len() as u64).saturating_mul(24);
    for v in vals {
        if has_meter {
            env.fn_ctx.charge_steps(1)?;
        }
        let rv = apply_affinity(v.clone(), eff_aff);
        if rv.is_null() {
            has_null = true;
        } else {
            if !matches!(rv, SqlValue::Int(_)) {
                all_ints = false;
            }
            if hash_coll == Some(BuiltinCollation::Nocase) {
                if let SqlValue::Text(ref b) = rv {
                    if b.contains(&0) {
                        nocase_has_nul = true;
                    }
                }
            }
            bytes = bytes.saturating_add(estimate_value_bytes(&rv));
            coerced.push(rv);
        }
    }
    if has_meter {
        mem.reserve(bytes)?;
    }
    let index = if all_ints {
        let mut ints = Vec::with_capacity(coerced.len());
        let mut min_v = i64::MAX;
        let mut max_v = i64::MIN;
        for v in coerced {
            if let SqlValue::Int(i) = v {
                if i < min_v {
                    min_v = i;
                }
                if i > max_v {
                    max_v = i;
                }
                ints.push(i);
            }
        }
        if !ints.is_empty() && (i128::from(max_v) - i128::from(min_v)) <= 65_535 {
            let span = (i128::from(max_v) - i128::from(min_v)) as usize;
            let words = (span >> 6) + 1;
            mem.reserve((words as u64).saturating_mul(8))?;
            let mut bits = vec![0u64; words];
            for i in ints {
                let off = i.wrapping_sub(min_v) as u64 as usize;
                bits[off >> 6] |= 1u64 << (off & 63);
            }
            InLookupIndex::IntBitset {
                min: min_v,
                max: max_v,
                bits: Rc::from(bits),
            }
        } else {
            ints.sort_unstable();
            ints.dedup();
            InLookupIndex::IntSorted(ints.into_boxed_slice())
        }
    } else if let Some(hc) = hash_coll.filter(|_| !nocase_has_nul) {
        let mut set = HashSet::with_capacity(coerced.len());
        for v in &coerced {
            if let Some(hk) = InHashKey::from_value(v, hc) {
                set.insert(hk);
            }
        }
        InLookupIndex::Hashed { coll: hc, set }
    } else {
        sort_dedup_values(&mut coerced, coll);
        InLookupIndex::Sorted(coerced)
    };
    Ok(Rc::new(SortedInLookup {
        index,
        has_null,
        _mem: mem,
    }))
}

impl SortedInLookup<'_> {
    #[inline]
    fn contains_coerced(&self, lhs_coerced: &SqlValue, coll: Option<&Collation>) -> bool {
        match &self.index {
            InLookupIndex::IntBitset { min, max, bits } => {
                let opt_i = match *lhs_coerced {
                    SqlValue::Int(i) => Some(i),
                    SqlValue::Real(r) => real_to_exact_i64(r),
                    _ => None,
                };
                opt_i.is_some_and(|i| {
                    i >= *min && i <= *max && {
                        let off = (i128::from(i) - i128::from(*min)) as usize;
                        (bits[off >> 6] >> (off & 63)) & 1 != 0
                    }
                })
            }
            InLookupIndex::IntSorted(sorted) => match *lhs_coerced {
                SqlValue::Int(i) => sorted.binary_search(&i).is_ok(),
                SqlValue::Real(r) => {
                    real_to_exact_i64(r).is_some_and(|i| sorted.binary_search(&i).is_ok())
                }
                _ => false,
            },
            InLookupIndex::Hashed { coll: hc, set } => {
                InHashKey::from_value(lhs_coerced, *hc).is_some_and(|hk| set.contains(&hk))
            }
            InLookupIndex::Sorted(sorted) => sorted
                .binary_search_by(|v| mem_compare(v, lhs_coerced, coll))
                .is_ok(),
        }
    }
}

fn eval_in_cached<'a>(
    not: bool,
    operand: &Expr,
    cached: &CachedSelect<'a>,
    check_cols: bool,
    scopes: &[EvalScope<'_>],
    env: &EvalEnv<'a>,
) -> SqlResult<(SqlValue, bool)> {
    if !matches!(operand, Expr::Vector { .. } | Expr::Subquery { .. }) {
        if check_cols && cached.cols.len() != 1 {
            return Err(SqlError::runtime(format!(
                "sub-select returns {} columns - expected 1",
                cached.cols.len()
            )));
        }
        if !cached.affs.is_empty() && cached.affs.len() != 1 {
            return Err(SqlError::runtime(format!(
                "sub-select returns {} columns - expected 1",
                cached.affs.len()
            )));
        }
        let (lhs_val, lhs_aff, lhs_coll) = eval_compare_operand(operand, scopes, env)?;
        if cached.rows.is_empty() {
            return Ok((SqlValue::Int(i64::from(not)), false));
        }
        if lhs_val.is_null() {
            return Ok((SqlValue::Null, false));
        }
        let eff_aff = in_affinity(lhs_aff, Some(cached.affs.first().copied().flatten()));
        let rcoll = cached.colls.first().and_then(ExprCollation::as_operand);
        let cname = comparison_collation_name(lhs_coll.as_operand(), rcoll);
        let coll = env.lookup_opt_collation(cname)?;
        let lookup = cached.get_or_build_1col_lookup(eff_aff, cname, coll, env)?;
        let lhs_coerced = apply_affinity(lhs_val, eff_aff);
        env.fn_ctx.charge_steps(1)?;
        if lookup.contains_coerced(&lhs_coerced, coll) {
            return Ok((SqlValue::Int(i64::from(!not)), false));
        }
        return Ok((
            if lookup.has_null {
                SqlValue::Null
            } else {
                SqlValue::Int(i64::from(not))
            },
            false,
        ));
    }
    let mut membership = Membership::new(operand, &cached.affs, &cached.colls, scopes, env)?;
    if check_cols {
        membership.check_width(cached.cols.len())?;
    }
    membership.offer_cached(cached, env)?;
    Ok((membership.result(not), false))
}

fn eval_in_select(
    not: bool,
    operand: &Expr,
    select: &SelectStmt,
    scopes: &[EvalScope<'_>],
    env: &EvalEnv<'_>,
) -> SqlResult<(SqlValue, bool)> {
    if let Some(cached) = env.get_cached_select(select, scopes, false)? {
        return eval_in_cached(not, operand, &cached, true, scopes, env);
    }
    if let Some(probe) = env.ready_probe(select, scopes, Wanted::Rows) {
        let (affinities, collations) = probe.columns();
        let mut membership = Membership::new(operand, affinities, collations, scopes, env)?;
        if probe.each_row(scopes, &mut |row| membership.offer(row))? {
            return Ok((membership.result(not), false));
        }
    }
    let (cols, rhs_affs, rhs_colls, rows) = env.subqueries.run_select_with_meta(select, scopes)?;
    let width = if let Expr::Vector { items, .. } = operand {
        items.len()
    } else if matches!(operand, Expr::Subquery { .. }) {
        let (lvals, _, _) = eval_row_vector(operand, scopes, env, &mut env.large_values())?;
        lvals.len()
    } else {
        1
    };
    if cols.len() != width {
        return Err(SqlError::runtime(format!(
            "sub-select returns {} columns - expected {width}",
            cols.len()
        )));
    }
    eval_in_rows(not, operand, &rhs_affs, &rhs_colls, &rows, scopes, env)
}

fn eval_in_rows(
    not: bool,
    operand: &Expr,
    rhs_affs: &[Option<Affinity>],
    rhs_colls: &[ExprCollation],
    rows: &[Vec<SqlValue>],
    scopes: &[EvalScope<'_>],
    env: &EvalEnv<'_>,
) -> SqlResult<(SqlValue, bool)> {
    let mut membership = Membership::new(operand, rhs_affs, rhs_colls, scopes, env)?;
    for row in rows {
        env.fn_ctx.charge_steps(1)?;
        if !membership.offer(row)? {
            break;
        }
    }
    Ok((membership.result(not), false))
}

/// Evaluate a standalone `VIRTUAL` generated column expression (`sqlite3ExprCodeGeneratedColumn`)
/// against a table row, enforcing SQLite's rules:
/// - `dqs = true` (double-quoted strings allowed in schema DDL expressions)
/// - `pure_context = Some("a generated column")` (forbids `random()`, `'now'`, etc.)
/// - `no_rowid_aliases = true` (`NC_GenCol`: cannot reference `rowid`/`_rowid_`/`oid` unless declared)
/// - Result passes through `apply_affinity(..., col_affinity)`
pub fn eval_generated_expr(
    expr: &Expr,
    columns: &[ScopeColumn],
    row_values: &[SqlValue],
    target_affinity: Affinity,
    options: &QueryOptions,
) -> SqlResult<SqlValue> {
    let params = QueryParams::empty();
    let no_sub = NoSubqueries;
    let mut env = EvalEnv::new(options, &params, &no_sub);
    env.dqs = true;
    env.fn_ctx.pure_context = Some("a generated column");

    let mut scope = EvalScope::simple(columns, row_values);
    scope.no_rowid_aliases = true;
    let scopes = [scope];
    let raw = eval_expr(expr, &scopes, &env)?;
    Ok(apply_affinity(raw, target_affinity))
}

/// Convenience helper: check whether a catalog has a table/view (used by planner/exec).
pub fn is_valid_schema_name(schema: Option<&str>) -> bool {
    match schema {
        None => true,
        Some(s) => s.eq_ignore_ascii_case("main") || s.eq_ignore_ascii_case("temp"),
    }
}

/// Helper to check whether `expr` contains any aggregate function call (not inside a subquery
/// or window `OVER (...)`).
pub fn expr_contains_aggregate(expr: &Expr, options: &QueryOptions) -> bool {
    match expr {
        Expr::Function(f) => {
            if f.over.is_some() {
                // Window function's args or partition/order might contain aggregates (e.g. `sum(sum(x)) OVER ()`),
                // check args/window expressions!
                if f.args.iter().any(|a| expr_contains_aggregate(a, options)) {
                    return true;
                }
                if let Some(ref flt) = f.filter {
                    if expr_contains_aggregate(flt, options) {
                        return true;
                    }
                }
                if let Some(xdb_parser::WindowRef::Spec(ws)) = &f.over {
                    if let Some(ref pb) = ws.partition_by {
                        if pb.iter().any(|e| expr_contains_aggregate(e, options)) {
                            return true;
                        }
                    }
                    if let Some(ref ob) = ws.order_by {
                        if ob.iter().any(|o| expr_contains_aggregate(&o.expr, options)) {
                            return true;
                        }
                    }
                }
                return false;
            }
            if options
                .functions
                .is_aggregate(&f.name.name, f.args.len(), f.star)
            {
                return true;
            }
            f.args.iter().any(|a| expr_contains_aggregate(a, options))
                || f.filter
                    .as_ref()
                    .is_some_and(|e| expr_contains_aggregate(e, options))
        }
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. } => expr_contains_aggregate(operand, options),
        Expr::Binary { left, right, .. } => {
            expr_contains_aggregate(left, options) || expr_contains_aggregate(right, options)
        }
        Expr::Like {
            left,
            right,
            escape,
            ..
        } => {
            expr_contains_aggregate(left, options)
                || expr_contains_aggregate(right, options)
                || escape
                    .as_ref()
                    .is_some_and(|e| expr_contains_aggregate(e, options))
        }
        Expr::Between {
            operand, low, high, ..
        } => {
            expr_contains_aggregate(operand, options)
                || expr_contains_aggregate(low, options)
                || expr_contains_aggregate(high, options)
        }
        Expr::InList { operand, items, .. } => {
            expr_contains_aggregate(operand, options)
                || items.iter().any(|i| expr_contains_aggregate(i, options))
        }
        Expr::InSelect { operand, .. } => expr_contains_aggregate(operand, options),
        Expr::InTable { operand, args, .. } => {
            expr_contains_aggregate(operand, options)
                || args
                    .as_deref()
                    .is_some_and(|as_| as_.iter().any(|a| expr_contains_aggregate(a, options)))
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            operand
                .as_ref()
                .is_some_and(|e| expr_contains_aggregate(e, options))
                || whens.iter().any(|w| {
                    expr_contains_aggregate(&w.when, options)
                        || expr_contains_aggregate(&w.then, options)
                })
                || else_expr
                    .as_ref()
                    .is_some_and(|e| expr_contains_aggregate(e, options))
        }
        Expr::Vector { items, .. } => items.iter().any(|i| expr_contains_aggregate(i, options)),
        Expr::Raise { message, .. } => message
            .as_ref()
            .is_some_and(|m| expr_contains_aggregate(m, options)),
        // Subqueries have their own aggregation scope.
        Expr::Subquery { .. }
        | Expr::Exists { .. }
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Null { .. }
        | Expr::Boolean { .. }
        | Expr::CurrentTime { .. }
        | Expr::Variable(_)
        | Expr::Column(_) => false,
    }
}

/// Helper to check whether `expr` contains a direct (non-window-internal) aggregate function.
/// Used by SQLite's `HAVING` check, where `sum(a) OVER (ORDER BY count(*))` does NOT satisfy
/// `HAVING` without `GROUP BY`.
pub fn expr_contains_non_window_aggregate(expr: &Expr, options: &QueryOptions) -> bool {
    match expr {
        Expr::Function(f) => {
            if f.over.is_some() {
                return false;
            }
            options
                .functions
                .is_aggregate(&f.name.name, f.args.len(), f.star)
                || f.args
                    .iter()
                    .any(|a| expr_contains_non_window_aggregate(a, options))
                || f.filter
                    .as_ref()
                    .is_some_and(|e| expr_contains_non_window_aggregate(e, options))
        }
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. } => expr_contains_non_window_aggregate(operand, options),
        Expr::Binary { left, right, .. } => {
            expr_contains_non_window_aggregate(left, options)
                || expr_contains_non_window_aggregate(right, options)
        }
        Expr::Like {
            left,
            right,
            escape,
            ..
        } => {
            expr_contains_non_window_aggregate(left, options)
                || expr_contains_non_window_aggregate(right, options)
                || escape
                    .as_ref()
                    .is_some_and(|e| expr_contains_non_window_aggregate(e, options))
        }
        Expr::Between {
            operand, low, high, ..
        } => {
            expr_contains_non_window_aggregate(operand, options)
                || expr_contains_non_window_aggregate(low, options)
                || expr_contains_non_window_aggregate(high, options)
        }
        Expr::InList { operand, items, .. } => {
            expr_contains_non_window_aggregate(operand, options)
                || items
                    .iter()
                    .any(|i| expr_contains_non_window_aggregate(i, options))
        }
        Expr::InSelect { operand, .. } => expr_contains_non_window_aggregate(operand, options),
        Expr::InTable { operand, args, .. } => {
            expr_contains_non_window_aggregate(operand, options)
                || args.as_deref().is_some_and(|as_| {
                    as_.iter()
                        .any(|a| expr_contains_non_window_aggregate(a, options))
                })
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            operand
                .as_ref()
                .is_some_and(|e| expr_contains_non_window_aggregate(e, options))
                || whens.iter().any(|w| {
                    expr_contains_non_window_aggregate(&w.when, options)
                        || expr_contains_non_window_aggregate(&w.then, options)
                })
                || else_expr
                    .as_ref()
                    .is_some_and(|e| expr_contains_non_window_aggregate(e, options))
        }
        Expr::Vector { items, .. } => items
            .iter()
            .any(|i| expr_contains_non_window_aggregate(i, options)),
        Expr::Raise { message, .. } => message
            .as_ref()
            .is_some_and(|m| expr_contains_non_window_aggregate(m, options)),
        Expr::Subquery { .. }
        | Expr::Exists { .. }
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Null { .. }
        | Expr::Boolean { .. }
        | Expr::CurrentTime { .. }
        | Expr::Variable(_)
        | Expr::Column(_) => false,
    }
}

/// Helper to check whether `expr` contains any window function (`OVER ...`).
pub fn expr_contains_window(expr: &Expr) -> bool {
    match expr {
        Expr::Function(f) => {
            f.over.is_some()
                || f.args.iter().any(expr_contains_window)
                || f.filter.as_deref().is_some_and(expr_contains_window)
        }
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. } => expr_contains_window(operand),
        Expr::Binary { left, right, .. } => {
            expr_contains_window(left) || expr_contains_window(right)
        }
        Expr::Like {
            left,
            right,
            escape,
            ..
        } => {
            expr_contains_window(left)
                || expr_contains_window(right)
                || escape.as_deref().is_some_and(expr_contains_window)
        }
        Expr::Between {
            operand, low, high, ..
        } => {
            expr_contains_window(operand)
                || expr_contains_window(low)
                || expr_contains_window(high)
        }
        Expr::InList { operand, items, .. } => {
            expr_contains_window(operand) || items.iter().any(expr_contains_window)
        }
        Expr::InSelect { operand, .. } => expr_contains_window(operand),
        Expr::InTable { operand, args, .. } => {
            expr_contains_window(operand)
                || args
                    .as_deref()
                    .is_some_and(|as_| as_.iter().any(expr_contains_window))
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            operand.as_deref().is_some_and(expr_contains_window)
                || whens
                    .iter()
                    .any(|w| expr_contains_window(&w.when) || expr_contains_window(&w.then))
                || else_expr.as_deref().is_some_and(expr_contains_window)
        }
        Expr::Vector { items, .. } => items.iter().any(expr_contains_window),
        Expr::Raise { message, .. } => message.as_deref().is_some_and(expr_contains_window),
        Expr::Subquery { .. }
        | Expr::Exists { .. }
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Null { .. }
        | Expr::Boolean { .. }
        | Expr::CurrentTime { .. }
        | Expr::Variable(_)
        | Expr::Column(_) => false,
    }
}

/// Collect all non-window aggregate function calls (`&FunctionExpr`) inside `expr`.
pub fn collect_aggregates<'a>(
    expr: &'a Expr,
    options: &QueryOptions,
    out: &mut Vec<&'a xdb_parser::FunctionExpr>,
) {
    match expr {
        Expr::Function(f) => {
            if f.over.is_some() {
                for a in &f.args {
                    collect_aggregates(a, options, out);
                }
                if let Some(ref flt) = f.filter {
                    collect_aggregates(flt, options, out);
                }
                if let Some(xdb_parser::WindowRef::Spec(ws)) = &f.over {
                    if let Some(ref pb) = ws.partition_by {
                        for e in pb {
                            collect_aggregates(e, options, out);
                        }
                    }
                    if let Some(ref ob) = ws.order_by {
                        for o in ob {
                            collect_aggregates(&o.expr, options, out);
                        }
                    }
                }
                return;
            }
            if options
                .functions
                .is_aggregate(&f.name.name, f.args.len(), f.star)
            {
                out.push(f);
                return;
            }
            for a in &f.args {
                collect_aggregates(a, options, out);
            }
            if let Some(ref flt) = f.filter {
                collect_aggregates(flt, options, out);
            }
        }
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. } => collect_aggregates(operand, options, out),
        Expr::Binary { left, right, .. } => {
            collect_aggregates(left, options, out);
            collect_aggregates(right, options, out);
        }
        Expr::Like {
            left,
            right,
            escape,
            ..
        } => {
            collect_aggregates(left, options, out);
            collect_aggregates(right, options, out);
            if let Some(e) = escape {
                collect_aggregates(e, options, out);
            }
        }
        Expr::Between {
            operand, low, high, ..
        } => {
            collect_aggregates(operand, options, out);
            collect_aggregates(low, options, out);
            collect_aggregates(high, options, out);
        }
        Expr::InList { operand, items, .. } => {
            collect_aggregates(operand, options, out);
            for item in items {
                collect_aggregates(item, options, out);
            }
        }
        Expr::InSelect { operand, .. } => {
            collect_aggregates(operand, options, out);
        }
        Expr::InTable { operand, args, .. } => {
            collect_aggregates(operand, options, out);
            if let Some(as_) = args {
                for a in as_ {
                    collect_aggregates(a, options, out);
                }
            }
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            if let Some(e) = operand {
                collect_aggregates(e, options, out);
            }
            for w in whens {
                collect_aggregates(&w.when, options, out);
                collect_aggregates(&w.then, options, out);
            }
            if let Some(e) = else_expr {
                collect_aggregates(e, options, out);
            }
        }
        Expr::Vector { items, .. } => {
            for item in items {
                collect_aggregates(item, options, out);
            }
        }
        Expr::Raise {
            message: Some(m), ..
        } => {
            collect_aggregates(m, options, out);
        }
        _ => {}
    }
}

/// Collect all window function calls (`f.over.is_some()`) inside `expr`.
/// Report the first aggregate or window function in `expr`, where neither may be used.
pub fn reject_aggregates_and_windows(expr: &Expr, options: &QueryOptions) -> SqlResult<()> {
    let mut found = Vec::new();
    collect_aggregates(expr, options, &mut found);
    if let Some(f) = found.first() {
        return Err(SqlError::runtime(format!(
            "misuse of aggregate function {}()",
            f.name.name
        )));
    }
    reject_windows(expr)
}

/// Report the first window function in `expr`, where none may be used.
pub(crate) fn reject_windows(expr: &Expr) -> SqlResult<()> {
    let mut found = Vec::new();
    collect_windows(expr, &mut found);
    match found.first() {
        Some(f) => Err(SqlError::runtime(format!(
            "misuse of window function {}()",
            f.name.name
        ))),
        None => Ok(()),
    }
}

pub fn collect_windows<'a>(expr: &'a Expr, out: &mut Vec<&'a xdb_parser::FunctionExpr>) {
    match expr {
        Expr::Function(f) => {
            if f.over.is_some() {
                out.push(f);
            } else {
                for a in &f.args {
                    collect_windows(a, out);
                }
                if let Some(ref flt) = f.filter {
                    collect_windows(flt, out);
                }
            }
        }
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. } => collect_windows(operand, out),
        Expr::Binary { left, right, .. } => {
            collect_windows(left, out);
            collect_windows(right, out);
        }
        Expr::Like {
            left,
            right,
            escape,
            ..
        } => {
            collect_windows(left, out);
            collect_windows(right, out);
            if let Some(e) = escape {
                collect_windows(e, out);
            }
        }
        Expr::Between {
            operand, low, high, ..
        } => {
            collect_windows(operand, out);
            collect_windows(low, out);
            collect_windows(high, out);
        }
        Expr::InList { operand, items, .. } => {
            collect_windows(operand, out);
            for item in items {
                collect_windows(item, out);
            }
        }
        Expr::InSelect { operand, .. } => {
            collect_windows(operand, out);
        }
        Expr::InTable { operand, args, .. } => {
            collect_windows(operand, out);
            if let Some(as_) = args {
                for a in as_ {
                    collect_windows(a, out);
                }
            }
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            if let Some(e) = operand {
                collect_windows(e, out);
            }
            for w in whens {
                collect_windows(&w.when, out);
                collect_windows(&w.then, out);
            }
            if let Some(e) = else_expr {
                collect_windows(e, out);
            }
        }
        Expr::Vector { items, .. } => {
            for item in items {
                collect_windows(item, out);
            }
        }
        Expr::Raise {
            message: Some(m), ..
        } => {
            collect_windows(m, out);
        }
        _ => {}
    }
}

/// Ensure `SqlCatalog` trait is imported cleanly if needed by callers.
#[allow(dead_code)]
fn _assert_catalog_object_safe(_: &dyn SqlCatalog) {}

pub fn expr_structural_eq_ci(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (
            Expr::Collate {
                operand: oa,
                collation: ca,
                ..
            },
            Expr::Collate {
                operand: ob,
                collation: cb,
                ..
            },
        ) => ca.name.eq_ignore_ascii_case(&cb.name) && expr_structural_eq_ci(oa, ob),
        (Expr::Column(ca), Expr::Column(cb)) => {
            ca.column.name.eq_ignore_ascii_case(&cb.column.name)
        }
        (Expr::Number(na), Expr::Number(nb)) => na.text == nb.text,
        (Expr::String(sa), Expr::String(sb)) => sa.value == sb.value,
        (Expr::Blob(ba), Expr::Blob(bb)) => ba.value == bb.value,
        (Expr::Null { .. }, Expr::Null { .. }) => true,
        (Expr::Boolean { value: va, .. }, Expr::Boolean { value: vb, .. }) => va == vb,
        (
            Expr::Unary {
                op: oa,
                operand: xa,
                ..
            },
            Expr::Unary {
                op: ob,
                operand: xb,
                ..
            },
        ) => oa == ob && expr_structural_eq_ci(xa, xb),
        (
            Expr::IsNull {
                not: na,
                operand: xa,
                ..
            },
            Expr::IsNull {
                not: nb,
                operand: xb,
                ..
            },
        ) => na == nb && expr_structural_eq_ci(xa, xb),
        (
            Expr::Binary {
                op: oa,
                left: la,
                right: ra,
                ..
            },
            Expr::Binary {
                op: ob,
                left: lb,
                right: rb,
                ..
            },
        ) => oa == ob && expr_structural_eq_ci(la, lb) && expr_structural_eq_ci(ra, rb),
        (
            Expr::Between {
                not: na,
                operand: oa,
                low: la,
                high: ha,
                ..
            },
            Expr::Between {
                not: nb,
                operand: ob,
                low: lb,
                high: hb,
                ..
            },
        ) => {
            na == nb
                && expr_structural_eq_ci(oa, ob)
                && expr_structural_eq_ci(la, lb)
                && expr_structural_eq_ci(ha, hb)
        }
        (
            Expr::InList {
                not: na,
                operand: oa,
                items: ia,
                ..
            },
            Expr::InList {
                not: nb,
                operand: ob,
                items: ib,
                ..
            },
        ) => {
            na == nb
                && ia.len() == ib.len()
                && expr_structural_eq_ci(oa, ob)
                && ia
                    .iter()
                    .zip(ib)
                    .all(|(x, y)| expr_structural_eq_ci(x, y))
        }
        (
            Expr::Like {
                op: oa,
                not: na,
                left: la,
                right: ra,
                escape: ea,
                ..
            },
            Expr::Like {
                op: ob,
                not: nb,
                left: lb,
                right: rb,
                escape: eb,
                ..
            },
        ) => {
            oa == ob
                && na == nb
                && expr_structural_eq_ci(la, lb)
                && expr_structural_eq_ci(ra, rb)
                && match (ea, eb) {
                    (None, None) => true,
                    (Some(x), Some(y)) => expr_structural_eq_ci(x, y),
                    _ => false,
                }
        }
        (Expr::Function(fa), Expr::Function(fb)) => {
            fa.name.name.eq_ignore_ascii_case(&fb.name.name)
                && fa.star == fb.star
                && fa.quantifier == fb.quantifier
                && fa.args.len() == fb.args.len()
                && fa
                    .args
                    .iter()
                    .zip(&fb.args)
                    .all(|(x, y)| expr_structural_eq_ci(x, y))
        }
        (
            Expr::Cast {
                operand: oa,
                type_name: ta,
                ..
            },
            Expr::Cast {
                operand: ob,
                type_name: tb,
                ..
            },
        ) => {
            expr_structural_eq_ci(oa, ob)
                && ta.as_ref().map(|t| t.text.to_ascii_uppercase())
                    == tb.as_ref().map(|t| t.text.to_ascii_uppercase())
        }
        _ => false,
    }
}
