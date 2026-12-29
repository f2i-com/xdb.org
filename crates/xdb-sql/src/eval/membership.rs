//! `x IN (SELECT ...)` for rows that come one at a time.

use std::borrow::{Borrow, Cow};
use std::cmp::Ordering;
use std::rc::Rc;

use xdb_core::value::{
    apply_affinity, comparison_collation_name, in_affinity, is_numeric_affinity, mem_compare,
    Collation,
};
use xdb_core::{Affinity, SqlValue};
use xdb_parser::Expr;

use super::{
    estimate_rows_bytes, eval_compare_operand, eval_row_vector, CachedSelect, CollKey, EvalEnv,
    EvalScope, ExprCollation, ScopeColumn,
};
use crate::errors::{SqlError, SqlResult};
use crate::utf8::MemoryGuard;

/// Fewer rows than this are looked at one by one.
const MIN_ROWS_TO_SORT: usize = 8;

struct Operand<'a> {
    value: SqlValue,
    affinity: Affinity,
    collation: Option<&'a Collation>,
    collation_key: CollKey,
}

/// The rows of a subquery, ready to look up row values in.
pub(super) struct SortedRows<'a> {
    /// How each column is compared.
    key: Vec<(Affinity, CollKey)>,
    /// Those without `NULL`, in order.
    rows: Vec<Vec<SqlValue>>,
    with_null: Vec<Vec<SqlValue>>,
    _mem: MemoryGuard<'a>,
}

/// The left side of `IN`, and what the rows so far have shown.
pub(super) struct Membership<'a> {
    operands: Vec<Operand<'a>>,
    found: bool,
    /// Some row might be equal, if its NULLs were known.
    unknown: bool,
    /// How many rows it took.
    looks: u64,
}

/// `(a, b) IN (SELECT ...)` for the columns of many rows.
pub(super) struct ColumnsIn<'a> {
    /// Their places in a row.
    columns: Vec<usize>,
    /// For the row before.
    membership: Option<Membership<'a>>,
}

impl<'a> ColumnsIn<'a> {
    pub(super) fn new(columns: Vec<usize>) -> Self {
        Self {
            columns,
            membership: None,
        }
    }

    /// Is this row with the columns `of` among those that `rows` gives, for the same number of
    /// steps as [`Membership::new`] and [`Membership::offer_cached`]?
    pub(super) fn test(
        &mut self,
        values: &[SqlValue],
        of: &[ScopeColumn],
        rows: impl FnOnce() -> SqlResult<Rc<CachedSelect<'a>>>,
        env: &EvalEnv<'a>,
    ) -> SqlResult<Option<bool>> {
        let steps = 1 + self.columns.len() as u64;
        let mut changed = false;
        if let Some(membership) = &mut self.membership {
            for (operand, &column) in membership.operands.iter_mut().zip(&self.columns) {
                let value = converted(&values[column], operand.affinity);
                if !is_identical(&value, &operand.value) {
                    operand.value = value.into_owned();
                    changed = true;
                }
            }
            if !changed {
                env.fn_ctx.charge_steps(steps + membership.looks)?;
                return Ok(membership.outcome());
            }
        }
        env.fn_ctx.charge_steps(steps)?;
        let rows = rows()?;
        let mut membership = match self.membership.take() {
            Some(membership) => Membership {
                found: false,
                unknown: false,
                looks: 0,
                ..membership
            },
            None => {
                let operand = |&column: &usize| {
                    let c = &of[column];
                    let collation = (!c.collation.is_empty()).then(|| c.collation.clone());
                    let collation = ExprCollation {
                        name: collation,
                        explicit: false,
                    };
                    (values[column].clone(), Some(c.affinity), collation)
                };
                let left = self.columns.iter().map(operand);
                Membership::of_values(left, &rows.affs, &rows.colls, env)?
            }
        };
        membership.offer_cached(&rows, env)?;
        let outcome = membership.outcome();
        self.membership = Some(membership);
        Ok(outcome)
    }
}

impl<'a> Membership<'a> {
    /// `affinities` and `collations` are those of the columns on the right.
    pub(super) fn new(
        operand: &Expr,
        affinities: &[Option<Affinity>],
        collations: &[ExprCollation],
        scopes: &[EvalScope<'_>],
        env: &EvalEnv<'a>,
    ) -> SqlResult<Self> {
        if matches!(operand, Expr::Vector { .. } | Expr::Subquery { .. }) {
            let mut large = env.large_values();
            let (values, affs, colls) = eval_row_vector(operand, scopes, env, &mut large)?;
            let left = values.into_iter().zip(affs).zip(colls);
            let left = left.map(|((value, aff), coll)| (value, aff, coll));
            return Self::of_values(left, affinities, collations, env);
        }
        let (value, aff, coll) = eval_compare_operand(operand, scopes, env)?;
        let coll = ExprCollation {
            name: coll.name.map(Into::into),
            explicit: coll.explicit,
        };
        Self::of_values([(value, aff, coll)], affinities, collations, env)
    }

    /// With values on the left that have these affinities and collations.
    fn of_values(
        left: impl IntoIterator<Item = (SqlValue, Option<Affinity>, ExprCollation)>,
        affinities: &[Option<Affinity>],
        collations: &[ExprCollation],
        env: &EvalEnv<'a>,
    ) -> SqlResult<Self> {
        let compare = |(i, (value, affinity, collation)): (usize, (_, _, ExprCollation))| {
            let right = collations.get(i).and_then(ExprCollation::as_operand);
            let affinity = in_affinity(affinity, Some(affinities.get(i).copied().flatten()));
            let name = comparison_collation_name(collation.as_operand(), right);
            Ok(Operand {
                value: apply_affinity(value, affinity),
                affinity,
                collation: env.lookup_opt_collation(name)?,
                collation_key: CollKey::from_opt(name),
            })
        };
        let left = left.into_iter().enumerate();
        let membership = Self {
            operands: left.map(compare).collect::<SqlResult<_>>()?,
            found: false,
            unknown: false,
            looks: 0,
        };
        if !affinities.is_empty() {
            membership.check_width(affinities.len())?;
        }
        Ok(membership)
    }

    /// Does the right side have as many columns as the left one?
    pub(super) fn check_width(&self, columns: usize) -> SqlResult<()> {
        if columns == self.operands.len() {
            return Ok(());
        }
        Err(SqlError::runtime(format!(
            "sub-select returns {columns} columns - expected {}",
            self.operands.len()
        )))
    }

    /// Look at all the rows of a subquery that is evaluated once.
    pub(super) fn offer_cached(
        &mut self,
        cached: &CachedSelect<'a>,
        env: &EvalEnv<'a>,
    ) -> SqlResult<()> {
        if cached.rows.len() < MIN_ROWS_TO_SORT {
            return self.offer_all(&cached.rows, env);
        }
        let sorted = self.sorted_rows(cached, env)?;
        if self.operands.iter().any(|o| o.value.is_null()) {
            self.offer_all(&sorted.with_null, env)?;
            return match self.unknown {
                true => Ok(()),
                false => self.offer_all(&sorted.rows, env),
            };
        }
        env.fn_ctx.charge_steps(1)?;
        self.looks += 1;
        let search = |row: &Vec<SqlValue>| {
            let columns = row.iter().zip(&self.operands);
            first_difference(columns.map(|(v, o)| (v, &o.value, o.collation)))
        };
        self.found = sorted.rows.binary_search_by(search).is_ok();
        match self.found {
            true => Ok(()),
            false => self.offer_all(&sorted.with_null, env),
        }
    }

    fn offer_all(&mut self, rows: &[Vec<SqlValue>], env: &EvalEnv<'a>) -> SqlResult<()> {
        // With a NULL on the left nothing is equal for certain.
        let has_null = self.operands.iter().any(|o| o.value.is_null());
        for row in rows {
            env.fn_ctx.charge_steps(1)?;
            self.looks += 1;
            if !self.offer(row)? || has_null && self.unknown {
                break;
            }
        }
        Ok(())
    }

    fn sorted_rows(
        &self,
        cached: &CachedSelect<'a>,
        env: &EvalEnv<'a>,
    ) -> SqlResult<Rc<SortedRows<'a>>> {
        let mut kept = cached.sorted_rows.borrow_mut();
        let key = || {
            let operands = self.operands.iter();
            operands.map(|o| (o.affinity, o.collation_key.clone()))
        };
        if let Some(sorted) = kept.as_ref().filter(|s| s.key.iter().cloned().eq(key())) {
            return Ok(Rc::clone(sorted));
        }
        let n = cached.rows.len() as u64;
        env.fn_ctx.charge_steps(n)?;
        let mut mem = MemoryGuard::new(env.fn_ctx.meter);
        mem.reserve(estimate_rows_bytes(&cached.rows))?;
        let mut rows = Vec::with_capacity(cached.rows.len());
        let mut with_null = Vec::new();
        for row in cached.rows.iter() {
            if row.len() != self.operands.len() {
                return Err(SqlError::runtime("row value width mismatch in IN"));
            }
            let values = row.iter().zip(&self.operands);
            let row: Vec<SqlValue> = values
                .map(|(v, o)| apply_affinity(v.clone(), o.affinity))
                .collect();
            match row.iter().any(SqlValue::is_null) {
                true => with_null.push(row),
                false => rows.push(row),
            }
        }
        rows.sort_by(|a, b| {
            let columns = a.iter().zip(b).zip(&self.operands);
            first_difference(columns.map(|((a, b), o)| (a, b, o.collation)))
        });
        let sorted = Rc::new(SortedRows {
            key: key().collect(),
            rows,
            with_null,
            _mem: mem,
        });
        *kept = Some(Rc::clone(&sorted));
        Ok(sorted)
    }

    /// Look at one more row. Returns false if no other can change the result.
    pub(super) fn offer<V: Borrow<SqlValue>>(&mut self, row: &[V]) -> SqlResult<bool> {
        if row.len() != self.operands.len() {
            return Err(SqlError::runtime("row value width mismatch in IN"));
        }
        let mut has_null = false;
        for (left, right) in self.operands.iter().zip(row) {
            let right = converted(right.borrow(), left.affinity);
            if left.value.is_null() || right.is_null() {
                has_null = true;
            } else if mem_compare(&left.value, &right, left.collation) != Ordering::Equal {
                return Ok(!self.found);
            }
        }
        self.found |= !has_null;
        self.unknown |= has_null;
        Ok(!self.found)
    }

    /// `None` if that is not known.
    fn outcome(&self) -> Option<bool> {
        (self.found || !self.unknown).then_some(self.found)
    }

    pub(super) fn result(&self, not: bool) -> SqlValue {
        match self.outcome() {
            Some(found) => SqlValue::Int(i64::from(found != not)),
            None => SqlValue::Null,
        }
    }
}

fn first_difference<'v>(
    mut columns: impl Iterator<Item = (&'v SqlValue, &'v SqlValue, Option<&'v Collation>)>,
) -> Ordering {
    columns
        .find_map(|(a, b, collation)| match mem_compare(a, b, collation) {
            Ordering::Equal => None,
            different => Some(different),
        })
        .unwrap_or(Ordering::Equal)
}

/// [`apply_affinity`], without a copy if that changes nothing.
fn converted(v: &SqlValue, affinity: Affinity) -> Cow<'_, SqlValue> {
    let is_numeric = is_numeric_affinity(Some(affinity));
    let stays = match v {
        SqlValue::Null | SqlValue::Blob(_) => true,
        SqlValue::Int(_) => !matches!(affinity, Affinity::Text | Affinity::Real),
        SqlValue::Real(r) => !r.is_nan() && !is_numeric && affinity != Affinity::Text,
        SqlValue::Text(_) => !is_numeric,
    };
    match stays {
        true => Cow::Borrowed(v),
        false => Cow::Owned(apply_affinity(v.clone(), affinity)),
    }
}

/// Is one the same as the other to every function?
pub(crate) fn is_identical(a: &SqlValue, b: &SqlValue) -> bool {
    match (a, b) {
        (SqlValue::Null, SqlValue::Null) => true,
        (SqlValue::Int(a), SqlValue::Int(b)) => a == b,
        (SqlValue::Real(a), SqlValue::Real(b)) => a.to_bits() == b.to_bits(),
        (SqlValue::Text(a), SqlValue::Text(b)) | (SqlValue::Blob(a), SqlValue::Blob(b)) => a == b,
        _ => false,
    }
}
