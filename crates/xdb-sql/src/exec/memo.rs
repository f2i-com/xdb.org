//! What correlated subqueries gave for earlier rows of the enclosing queries.
//!
//! A subquery is the same for all rows with the same values in the columns it uses: `(SELECT
//! max(at) FROM post WHERE uid = u.id)` in a join of `u` and other tables. The last result is
//! always kept, as equal values often come one after the other. If the subquery reads many rows,
//! which takes longer than to look something up here, so are others.

use std::cell::RefCell;

use super::hashing::{charge_looks, finish, hash_value, KeyIndex};
use super::probe::{suits, OuterColumn};
use super::*;
use crate::eval::{Probe, Probed};
use xdb_core::value::BuiltinCollation;

/// Rows a subquery has to read, on average, for more than the last result to be kept.
const ROWS_WORTH_KEEPING: u64 = 4;
/// The most results that are kept, and the bytes they may take.
const MAX_RESULTS: usize = 4096;
const MAX_BYTES: u64 = 1 << 19;
/// Larger values are not kept.
const MAX_VALUE_BYTES: u64 = 1024;
/// After this many runs, or this many times the rows that one reads, at least one in
/// `RUNS_PER_HIT` has to have been spared.
const TRIAL_RUNS: u64 = 64;
const TRIAL_RUNS_PER_ROW: u64 = 128;
const RUNS_PER_HIT: u64 = 8;
/// A run that is not simple counts for this many rows.
pub(super) const ROWS_PER_RUN: u64 = 32;

/// Results by the values of the outer columns.
pub(super) struct Memo<'x> {
    options: &'x QueryOptions,
    /// They are those of `EXISTS`.
    exists: bool,
    /// The values for which the subquery ran last.
    last: Vec<SqlValue>,
    last_result: Option<Probed>,
    index: KeyIndex,
    /// The values of each result in `results`, one after the other.
    keys: Vec<SqlValue>,
    results: Vec<Probed>,
    bytes: u64,
    mem: MemoryGuard<'x>,
    runs: u64,
    hits: u64,
    rows_read: u64,
    /// It does not pay.
    is_off: bool,
}

/// Is one the same as the other to every function?
fn is_identical(a: &SqlValue, b: &SqlValue) -> bool {
    match (a, b) {
        (SqlValue::Null, SqlValue::Null) => true,
        (SqlValue::Int(a), SqlValue::Int(b)) => a == b,
        (SqlValue::Real(a), SqlValue::Real(b)) => a.to_bits() == b.to_bits(),
        (SqlValue::Text(a), SqlValue::Text(b)) | (SqlValue::Blob(a), SqlValue::Blob(b)) => a == b,
        _ => false,
    }
}

fn are_identical<'v>(kept: &[SqlValue], now: impl Iterator<Item = &'v SqlValue>) -> bool {
    kept.iter().zip(now).all(|(a, b)| is_identical(a, b))
}

fn hash_of<'v>(values: impl Iterator<Item = &'v SqlValue>) -> u64 {
    finish(values.fold(0, |h, v| hash_value(h, v, BuiltinCollation::Binary)))
}

/// A subquery can use the aggregates of the enclosing queries as well as their columns.
fn has_aggregates(scopes: &[EvalScope<'_>]) -> bool {
    scopes.iter().any(|s| s.precomputed.is_some())
}

impl<'x> Memo<'x> {
    /// `None` if there is more to a subquery than the values of these columns.
    pub(super) fn new(
        exec: &'x QueryExec<'_>,
        stmt: &SelectStmt,
        outer: &[OuterColumn],
        scopes: &[EvalScope<'_>],
    ) -> Option<Self> {
        let is_plain = |o: &OuterColumn| !o.column.holds_json;
        if has_aggregates(scopes) || !outer.iter().all(is_plain) || !exec.is_deterministic(stmt) {
            return None;
        }
        Some(Self {
            options: exec.options,
            exists: false,
            last: Vec::new(),
            last_result: None,
            index: KeyIndex::default(),
            keys: Vec::new(),
            results: Vec::new(),
            bytes: 0,
            mem: MemoryGuard::new(exec.options.meter.as_deref()),
            runs: 0,
            hits: 0,
            rows_read: 0,
            is_off: false,
        })
    }

    /// The result for the current values of `outer`, if it is known.
    pub(super) fn find(
        &mut self,
        outer: &[OuterColumn],
        scopes: &[EvalScope<'_>],
        exists: bool,
    ) -> SqlResult<Option<Probed>> {
        if self.is_off || has_aggregates(scopes) {
            return Ok(None);
        }
        if self.exists != exists {
            self.forget();
            self.exists = exists;
        }
        let values = || outer.iter().map(|o| o.at.value(scopes));
        let mut found = None;
        if self.last_result.is_some() && are_identical(&self.last, values()) {
            found.clone_from(&self.last_result);
        } else if !self.results.is_empty() {
            let width = outer.len();
            let same = |i: usize| are_identical(&self.keys[i * width..][..width], values());
            let (at, looked) = self.index.find(hash_of(values()), same);
            charge_looks(self.options, looked)?;
            found = at.map(|i| self.results[i].clone());
        }
        self.hits += u64::from(found.is_some());
        Ok(found)
    }

    /// Keep the result of a run that read this many rows.
    pub(super) fn add(
        &mut self,
        outer: &[OuterColumn],
        scopes: &[EvalScope<'_>],
        result: &Probed,
        rows_read: u64,
    ) -> SqlResult<()> {
        if self.is_off || has_aggregates(scopes) {
            return Ok(());
        }
        self.runs += 1;
        self.rows_read = self.rows_read.saturating_add(rows_read);
        let is_full = self.results.len() >= MAX_RESULTS || self.bytes >= MAX_BYTES;
        let rows_per_run = self.rows_read / self.runs;
        let is_tried = self.runs >= TRIAL_RUNS.max(rows_per_run.saturating_mul(TRIAL_RUNS_PER_ROW));
        if (is_tried || is_full) && self.hits < self.runs / RUNS_PER_HIT {
            self.forget();
            self.is_off = true;
            return Ok(());
        }
        let values = || outer.iter().map(|o| o.at.value(scopes));
        let value_bytes = match result {
            Probed::Unsuited => return Ok(()),
            Probed::NoRow => 0,
            Probed::Row(v) => estimate_value_bytes(v),
        };
        let bytes = values().fold(value_bytes, |n, v| n + estimate_value_bytes(v));
        self.last_result = None;
        if bytes > MAX_VALUE_BYTES {
            return Ok(());
        }
        self.last.clear();
        self.last.extend(values().cloned());
        self.last_result = Some(result.clone());
        if self.rows_read >= self.runs.saturating_mul(ROWS_WORTH_KEEPING) && !is_full {
            self.mem.reserve(bytes)?;
            self.bytes += bytes;
            self.index.insert(hash_of(values()));
            self.keys.extend(values().cloned());
            self.results.push(result.clone());
        }
        Ok(())
    }

    /// The tables may have changed.
    pub(super) fn forget(&mut self) {
        self.last_result = None;
        if !self.results.is_empty() {
            self.index = KeyIndex::default();
            self.keys = Vec::new();
            self.results = Vec::new();
            self.mem.release(self.bytes);
            self.bytes = 0;
        }
    }
}

/// A subquery that has to run the ordinary way, but not again for the same values.
struct Remembered<'x, 'a> {
    exec: &'x QueryExec<'a>,
    stmt: SelectStmt,
    outer: Vec<OuterColumn>,
    depth: usize,
    /// Affinities and collations of the result columns.
    result: (Vec<Option<Affinity>>, Vec<ExprCollation>),
    memo: RefCell<Memo<'x>>,
}

impl Probe for Remembered<'_, '_> {
    fn columns(&self) -> (&[Option<Affinity>], &[ExprCollation]) {
        (&self.result.0, &self.result.1)
    }

    fn each_row(
        &self,
        _outer_scopes: &[EvalScope<'_>],
        _f: &mut dyn FnMut(&[std::borrow::Cow<'_, SqlValue>]) -> SqlResult<bool>,
    ) -> SqlResult<bool> {
        Ok(false)
    }

    fn first_row(&self, outer_scopes: &[EvalScope<'_>], exists: bool) -> SqlResult<Probed> {
        // A subquery that is no value is an error.
        if !suits(&self.outer, self.depth, outer_scopes) || !exists && self.result.0.len() != 1 {
            return Ok(Probed::Unsuited);
        }
        let known = self
            .memo
            .borrow_mut()
            .find(&self.outer, outer_scopes, exists)?;
        if let Some(known) = known {
            self.exec.charge_steps(1)?;
            return Ok(known);
        }
        let (.., rows) = self.exec.run_select_first_row(&self.stmt, outer_scopes)?;
        let first = rows.into_iter().next().map(|row| row.into_iter().next());
        let result = match first {
            Some(_) if exists => Probed::Row(SqlValue::Null),
            Some(Some(v)) => Probed::Row(v),
            Some(None) => Probed::Unsuited,
            None => Probed::NoRow,
        };
        let mut memo = self.memo.borrow_mut();
        memo.add(&self.outer, outer_scopes, &result, ROWS_PER_RUN)?;
        Ok(result)
    }

    fn forget(&self) {
        self.memo.borrow_mut().forget();
    }
}

impl QueryExec<'_> {
    /// For a subquery that [`QueryExec::prepare`] has no quicker way for. `None` if its result may
    /// be another one each time.
    ///
    /// [`QueryExec::prepare`]: super::probe
    pub(super) fn remember<'x>(
        &'x self,
        stmt: &SelectStmt,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<Option<std::rc::Rc<dyn Probe + 'x>>> {
        if self.validate_only {
            return Ok(None);
        }
        let Some(used) = self.columns_used(stmt, outer_scopes) else {
            return Ok(None);
        };
        let outer: Vec<OuterColumn> = used
            .into_iter()
            .map(|at| OuterColumn::new(at, outer_scopes))
            .collect();
        let depth = outer_scopes.len();
        if !suits(&outer, depth, outer_scopes) {
            return Ok(None);
        }
        let Some(memo) = Memo::new(self, stmt, &outer, outer_scopes) else {
            return Ok(None);
        };
        let checker = self.child_with_ctes(self.ctes.clone()).with_validate_only();
        let meta = checker.execute_select_stmt_meta(stmt, outer_scopes)?;
        let (_, affinities, collations, _) = split_column_meta(meta);
        Ok(Some(std::rc::Rc::new(Remembered {
            exec: self,
            stmt: stmt.clone(),
            outer,
            depth,
            result: (affinities, collations),
            memo: RefCell::new(memo),
        })))
    }
}
