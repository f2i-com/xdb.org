//! SQLite 3.54.1 built-in function library and extensible registry.

pub mod aggregates;
pub mod core;
pub mod date;
pub mod json;
pub mod like;
pub mod math;
pub mod printf;
pub mod window;

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use xdb_core::value::Collation;
use xdb_core::{Meter, SqlValue};

use crate::errors::{SqlError, SqlResult};
use crate::utf8::{DEFAULT_MAX_LENGTH, DEFAULT_MAX_LIKE_PATTERN_LENGTH};

pub(crate) use self::core::{common_scalar, returns_json_argument, ScalarFn};
pub use aggregates::{is_builtin_aggregate, make_builtin_aggregate, AggregateAcc};
pub(crate) use json::{each_columns, each_rows};
pub use json::{call_builtin_tvf, eval_json_arrow, TableValuedResult};
pub(crate) use like::{like_values, LikePattern};
pub use like::{like_invoke, CompareInfo, GLOB_INFO, LIKE_CASE_SENSITIVE_INFO, LIKE_INFO};
pub use window::{
    compute_frame_bounds, compute_frame_rows, eval_window_only_partition, is_builtin_window_only,
    PartitionPeers, ResolvedFrame,
};

/// Runtime safety limits checked by functions (`SQLITE_LIMIT_LENGTH`, etc.).
#[derive(Debug, Clone, Copy)]
pub struct FunctionLimits {
    pub max_length: usize,
    pub max_like_pattern_length: usize,
}

impl Default for FunctionLimits {
    fn default() -> Self {
        Self {
            max_length: DEFAULT_MAX_LENGTH,
            max_like_pattern_length: DEFAULT_MAX_LIKE_PATTERN_LENGTH,
        }
    }
}

/// Execution context passed into scalar, aggregate, and table-valued functions.
#[derive(Clone, Copy)]
pub struct FunctionContext<'a> {
    /// Active collation for collation-sensitive functions (`min`, `max`, `nullif`).
    pub collation: Option<&'a Collation>,
    /// Length & pattern limits.
    pub limits: FunctionLimits,
    /// Optional sandbox resource meter.
    pub meter: Option<&'a dyn Meter>,
    /// Statement-scoped UTC timestamp in Julian-day milliseconds (default: 2026-01-01 or system UTC).
    pub now_julian_ms: i64,
    /// Deterministic local timezone offset in minutes for `'localtime'`/`'utc'` modifiers (default 0).
    pub local_tz_offset_minutes: i32,
    /// Connection counters for `changes()`, `total_changes()`, and `last_insert_rowid()`.
    pub changes: i64,
    pub total_changes: i64,
    pub last_insert_rowid: i64,
    /// When `Some("a generated column")` etc., non-deterministic calls (`random`, `'now'`) error.
    pub pure_context: Option<&'a str>,
    /// Per-argument JSON subtype bitmask for args `0..64` (for `json_array`, `json_object`, etc.).
    pub arg_json_mask: u64,
    /// Optional overflow JSON subtype flags for args `>= 64` (up to `MAX_FUNCTION_ARG`).
    pub arg_json_extra: Option<&'a [bool]>,
    /// True when `PRAGMA case_sensitive_like = ON` (applies to both `LIKE` op and `like()` fn).
    pub case_sensitive_like: bool,
    /// Active database text encoding (affects `octet_length()`, `hex()`, and boolean coercion).
    pub encoding: xdb_core::TextEncoding,
}

static RNG_SEED_COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

impl<'a> fmt::Debug for FunctionContext<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FunctionContext")
            .field("limits", &self.limits)
            .field("now_julian_ms", &self.now_julian_ms)
            .field("pure_context", &self.pure_context)
            .finish()
    }
}

impl<'a> FunctionContext<'a> {
    pub fn new(meter: Option<&'a dyn Meter>, now_julian_ms: i64) -> Self {
        Self {
            collation: None,
            limits: FunctionLimits::default(),
            meter,
            now_julian_ms,
            local_tz_offset_minutes: 0,
            changes: 0,
            total_changes: 0,
            last_insert_rowid: 0,
            pure_context: None,
            arg_json_mask: 0,
            arg_json_extra: None,
            case_sensitive_like: false,
            encoding: xdb_core::TextEncoding::Utf8,
        }
    }

    #[inline]
    pub fn charge_steps(&self, n: u64) -> SqlResult<()> {
        if let Some(m) = self.meter {
            m.charge_steps(n)?;
        }
        Ok(())
    }

    #[inline]
    pub fn require_pure(&self, fn_name: &str) -> SqlResult<()> {
        if let Some(where_ctx) = self.pure_context {
            return Err(SqlError::runtime(format!(
                "non-deterministic use of {fn_name}() in {where_ctx}"
            )));
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn has_json_args(&self) -> bool {
        self.arg_json_mask != 0 || self.arg_json_extra.is_some_and(|s| s.contains(&true))
    }

    #[inline]
    pub fn arg_is_json(&self, idx: usize) -> bool {
        if idx < 64 {
            ((self.arg_json_mask >> idx) & 1) != 0
        } else {
            self.arg_json_extra
                .and_then(|s| s.get(idx - 64).copied())
                .unwrap_or(false)
        }
    }

    /// SplitMix64 PRNG for `random()` / `randomblob()` (WASM-safe, zero OS deps).
    pub fn fill_random(&self, out: &mut [u8]) {
        let mut i = 0;
        while i < out.len() {
            let s = RNG_SEED_COUNTER
                .fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
                .wrapping_add(self.now_julian_ms as u64);
            let mut z = s;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            let bytes = z.to_le_bytes();
            let take = (out.len() - i).min(8);
            out[i..i + take].copy_from_slice(&bytes[..take]);
            i += take;
        }
    }

    #[inline]
    pub fn with_collation_and_json_mask(
        &self,
        collation: Option<&'a Collation>,
        arg_json_mask: u64,
    ) -> FunctionContext<'a> {
        FunctionContext {
            collation,
            arg_json_mask,
            arg_json_extra: None,
            ..*self
        }
    }

    #[inline]
    pub fn with_collation_and_json_flags<'b>(
        &'b self,
        collation: Option<&'b Collation>,
        arg_json_mask: u64,
        arg_json_extra: Option<&'b [bool]>,
    ) -> FunctionContext<'b>
    where
        'a: 'b,
    {
        FunctionContext {
            collation,
            limits: self.limits,
            meter: self.meter,
            now_julian_ms: self.now_julian_ms,
            local_tz_offset_minutes: self.local_tz_offset_minutes,
            changes: self.changes,
            total_changes: self.total_changes,
            last_insert_rowid: self.last_insert_rowid,
            pure_context: self.pure_context,
            arg_json_mask,
            arg_json_extra,
            case_sensitive_like: self.case_sensitive_like,
            encoding: self.encoding,
        }
    }
}

/// User-defined scalar SQL function callback.
pub type CustomScalarFn = Arc<dyn Fn(&[SqlValue]) -> SqlResult<SqlValue> + Send + Sync>;

type CustomScalarMap = HashMap<(String, Option<usize>), CustomScalarFn>;

/// Registry of custom scalar functions layered on top of SQLite 3.54.1 built-ins.
/// Uses `Option<Arc<HashMap<...>>>` so cloning options/registries is O(1) even when
/// custom scalar functions are registered.
#[derive(Clone, Default)]
pub struct FunctionRegistry {
    scalars: Option<Arc<CustomScalarMap>>,
}

impl fmt::Debug for FunctionRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FunctionRegistry")
            .field("custom_scalars", &self.scalars.as_ref().map_or(0, |m| m.len()))
            .finish()
    }
}

/// Stack-allocated ASCII lowercase helper avoiding heap allocation for all built-in SQL
/// function names (longest built-in name is 26 bytes: `sqlite_compileoption_used`).
#[inline]
pub(crate) fn ascii_lower_stack<'a>(name: &str, buf: &'a mut [u8; 40]) -> Option<&'a str> {
    let b = name.as_bytes();
    if b.len() > buf.len() || !b.is_ascii() {
        return None;
    }
    for (dst, &src) in buf.iter_mut().zip(b.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    std::str::from_utf8(&buf[..b.len()]).ok()
}

impl FunctionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a custom scalar function (`arity = None` accepts any number of args).
    pub fn register_scalar(
        &mut self,
        name: impl Into<String>,
        arity: Option<usize>,
        func: CustomScalarFn,
    ) {
        let map = self.scalars.get_or_insert_with(|| Arc::new(HashMap::new()));
        Arc::make_mut(map).insert((name.into().to_ascii_lowercase(), arity), func);
    }

    /// Returns true if a custom scalar function is registered for `(name, arity)`.
    #[inline]
    pub fn has_custom_scalar(&self, name: &str, arity: usize) -> bool {
        let Some(ref map) = self.scalars else {
            return false;
        };
        if map.is_empty() {
            return false;
        }
        let lower = name.to_ascii_lowercase();
        map.contains_key(&(lower.clone(), Some(arity))) || map.contains_key(&(lower, None))
    }

    /// Return `(name, arity)` pairs for all registered custom scalar functions.
    pub fn custom_scalars(&self) -> Vec<(String, Option<usize>)> {
        let Some(ref map) = self.scalars else {
            return Vec::new();
        };
        let mut list: Vec<(String, Option<usize>)> = map.keys().cloned().collect();
        list.sort();
        list
    }

    /// Invoke a scalar function (custom overrides built-in).
    /// Returns `(value, produces_json_subtype)`.
    pub fn call_scalar(
        &self,
        name: &str,
        args: &[SqlValue],
        ctx: &FunctionContext<'_>,
    ) -> SqlResult<(SqlValue, bool)> {
        if let Some(ref map) = self.scalars {
            if !map.is_empty() {
                let lower = name.to_ascii_lowercase();
                if let Some(f) = map
                    .get(&(lower.clone(), Some(args.len())))
                    .or_else(|| map.get(&(lower, None)))
                {
                    return Ok((f(args)?, false));
                }
            }
        }
        let mut stack_buf = [0u8; 40];
        let owned;
        let lower: &str = if let Some(s) = ascii_lower_stack(name, &mut stack_buf) {
            s
        } else {
            owned = name.to_ascii_lowercase();
            &owned
        };
        if let Some(val) = core::call_core_scalar(lower, args, ctx)? {
            return Ok((val, core::returns_json_argument(lower, args, ctx)));
        }
        if let Some(val) = math::call_math(lower, args)? {
            return Ok((val, false));
        }
        if let Some(val) = date::call_date(lower, args, ctx)? {
            return Ok((val, false));
        }
        if let Some(res) = json::call_json_scalar(lower, args, ctx)? {
            return Ok(res);
        }
        Err(SqlError::runtime(format!("no such function: {name}")))
    }

    /// Returns true if `(name, arity, star)` resolves to an aggregate function.
    #[inline]
    pub fn is_aggregate(&self, name: &str, arity: usize, star: bool) -> bool {
        if !star && self.has_custom_scalar(name, arity) {
            return false;
        }
        let mut stack_buf = [0u8; 40];
        if let Some(lower) = ascii_lower_stack(name, &mut stack_buf) {
            return aggregates::is_builtin_aggregate(lower, arity, star);
        }
        let lower = name.to_ascii_lowercase();
        aggregates::is_builtin_aggregate(&lower, arity, star)
    }

    /// Create an aggregate accumulator for `(name, arity, star)`.
    pub fn create_aggregate(
        &self,
        name: &str,
        arity: usize,
        star: bool,
    ) -> SqlResult<Box<dyn AggregateAcc>> {
        let mut stack_buf = [0u8; 40];
        let owned;
        let lower: &str = if let Some(s) = ascii_lower_stack(name, &mut stack_buf) {
            s
        } else {
            owned = name.to_ascii_lowercase();
            &owned
        };
        aggregates::make_builtin_aggregate(lower, arity, star)?
            .ok_or_else(|| SqlError::runtime(format!("no such aggregate function: {name}")))
    }

    /// Validate that `(name, arity, star, is_window)` refers to an existing function with valid
    /// arity, without invoking custom scalar callbacks or mutating PRNG state.
    pub fn validate_function_call(
        &self,
        name: &str,
        arity: usize,
        star: bool,
        is_window: bool,
    ) -> SqlResult<()> {
        let mut stack_buf = [0u8; 40];
        let owned;
        let lower: &str = if let Some(s) = ascii_lower_stack(name, &mut stack_buf) {
            s
        } else {
            owned = name.to_ascii_lowercase();
            &owned
        };
        if is_window {
            if is_builtin_window_only(lower) {
                let ok = match lower {
                    "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist" => {
                        arity == 0 && !star
                    }
                    "ntile" | "first_value" | "last_value" => arity == 1 && !star,
                    "nth_value" => arity == 2 && !star,
                    "lag" | "lead" => (1..=3).contains(&arity) && !star,
                    _ => true,
                };
                if !ok {
                    return Err(SqlError::runtime(format!(
                        "wrong number of arguments to function {name}()"
                    )));
                }
                return Ok(());
            }
            if self.is_aggregate(name, arity, star) {
                return Ok(());
            }
            return Err(SqlError::runtime(format!(
                "{name}() may not be used as a window function"
            )));
        }
        if self.is_aggregate(name, arity, star) {
            return Ok(());
        }
        if is_builtin_window_only(lower) {
            return Err(SqlError::runtime(format!(
                "misuse of window function {name}()"
            )));
        }
        if star {
            if aggregates::is_builtin_aggregate(lower, 1, false)
                || aggregates::is_builtin_aggregate(lower, 0, true)
                || self.has_custom_scalar(name, arity)
            {
                return Err(SqlError::runtime(format!(
                    "wrong number of arguments to function {name}()"
                )));
            }
            return Err(SqlError::runtime(format!("no such function: {name}")));
        }
        if self.has_custom_scalar(name, arity) {
            return Ok(());
        }
        match lower {
            "coalesce" => {
                if arity < 2 {
                    return Err(SqlError::runtime(format!(
                        "wrong number of arguments to function {name}()"
                    )));
                }
                return Ok(());
            }
            "ifnull" | "likelihood" => {
                if arity != 2 {
                    return Err(SqlError::runtime(format!(
                        "wrong number of arguments to function {name}()"
                    )));
                }
                return Ok(());
            }
            "iif" | "if" => {
                if arity < 2 {
                    return Err(SqlError::runtime(format!(
                        "wrong number of arguments to function {name}()"
                    )));
                }
                return Ok(());
            }
            "random" => {
                if arity != 0 {
                    return Err(SqlError::runtime(format!(
                        "wrong number of arguments to function {name}()"
                    )));
                }
                return Ok(());
            }
            "randomblob" => {
                if arity != 1 {
                    return Err(SqlError::runtime(format!(
                        "wrong number of arguments to function {name}()"
                    )));
                }
                return Ok(());
            }
            _ => {}
        }
        let dummy_args = vec![SqlValue::Null; arity];
        let dummy_ctx = FunctionContext::new(None, 0);
        fn check<T>(res: SqlResult<Option<T>>) -> SqlResult<bool> {
            match res {
                Ok(Some(_)) => Ok(true),
                Ok(None) => Ok(false),
                Err(SqlError::Runtime(msg))
                    if msg.starts_with("wrong number of arguments")
                        || msg.starts_with("no such function:") =>
                {
                    Err(SqlError::Runtime(msg))
                }
                Err(_) => Ok(true),
            }
        }
        if check(core::call_core_scalar(lower, &dummy_args, &dummy_ctx))?
            || check(math::call_math(lower, &dummy_args))?
            || check(date::call_date(lower, &dummy_args, &dummy_ctx))?
            || check(json::call_json_scalar(lower, &dummy_args, &dummy_ctx))?
        {
            return Ok(());
        }
        if aggregates::is_builtin_aggregate(lower, 1, false)
            || aggregates::is_builtin_aggregate(lower, 2, false)
            || aggregates::is_builtin_aggregate(lower, 0, true)
        {
            return Err(SqlError::runtime(format!(
                "wrong number of arguments to function {name}()"
            )));
        }
        Err(SqlError::runtime(format!("no such function: {name}")))
    }
}

/// Default Julian-day milliseconds (`2026-01-01 00:00:00.000 UTC` on WASM or current system time on native).
pub fn current_julian_ms() -> i64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Ok(dur) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            return 210_866_760_000_000i64.saturating_add(dur.as_millis() as i64);
        }
    }
    // Deterministic fallback for wasm32-unknown-unknown (2026-01-01 00:00:00 UTC)
    210_866_760_000_000i64 + 1_767_225_600_000i64
}
