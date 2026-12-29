//! Pure safe Rust SQLite 3.54.1 + XDB dialect SQL `SELECT` query engine.
//!
//! Zero unsafe code, zero third-party runtime dependencies, and deterministic
//! sandbox resource metering ([`xdb_core::Meter`]) throughout parsing, expression
//! evaluation, joins, grouping, windowing, CTE recursion, and built-in functions.

#![forbid(unsafe_code)]

pub mod catalog;
pub mod column_tests;
pub mod errors;
pub mod eval;
pub mod exec;
pub mod explain;
pub mod functions;
pub mod shared_str;
pub mod utf8;

pub use catalog::{
    Bound, BoundTail, ColumnMeta, IndexMeta, IndexedValue, MemoryCatalog, PreparedLookup, QueryOptions, QueryParams,
    QueryResult, RowOrder, ScannedRow, SqlCatalog, TableMeta, TableScanHint, Tails, ViewMeta, VisitRow,
    DEFAULT_MAX_CTE_ITERATIONS,
};
pub use errors::{SqlError, SqlResult};
pub use eval::{
    any_in_expr, eval_expr, eval_generated_expr, expr_contains_raise, from_contains_raise, no_such_column,
    select_contains_raise, EvalEnv, EvalScope, KeptSubqueries, NoSubqueries, Part, ScopeColumn, SubqueryRunner,
};
pub use exec::{
    columns_named, feed_select_rows, stream_select_rows, RowUpdate, Streamed, TakeRow,
    execute_query, execute_select_stmt, execute_select_stmt_as_table, execute_select_stmt_detailed,
    execute_select_stmt_with_outer_with, execute_select_stmt_with_scopes, may_leave_parts_out,
    expr_that_names, unique_column_names, validate_assignment, validate_expr_schema,
    validate_select_stmt_schema, view_columns, CatalogSubqueryRunner,
};
pub use explain::explain_query_plan;
pub use shared_str::SharedStr;
pub use functions::{
    CustomScalarFn, FunctionContext, FunctionLimits, FunctionRegistry, TableValuedResult,
};
