//! `x IN (SELECT ...)` for rows that come one at a time.

use std::borrow::{Borrow, Cow};
use std::cmp::Ordering;

use xdb_core::value::{
    apply_affinity, comparison_collation_name, in_affinity, is_numeric_affinity, mem_compare,
    Collation,
};
use xdb_core::{Affinity, SqlValue};
use xdb_parser::Expr;

use super::{eval_compare_operand, eval_row_vector, EvalEnv, EvalScope, ExprCollation};
use crate::errors::{SqlError, SqlResult};

struct Operand<'a> {
    value: SqlValue,
    affinity: Affinity,
    collation: Option<&'a Collation>,
}

/// The left side of `IN`, and what the rows so far have shown.
pub(super) struct Membership<'a> {
    operands: Vec<Operand<'a>>,
    found: bool,
    /// Some row might be equal, if its NULLs were known.
    unknown: bool,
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
        let compare = |i: usize, value, affinity, collation| {
            let right = collations.get(i).and_then(ExprCollation::as_operand);
            let affinity = in_affinity(affinity, Some(affinities.get(i).copied().flatten()));
            Ok(Operand {
                value: apply_affinity(value, affinity),
                affinity,
                collation: env.lookup_opt_collation(comparison_collation_name(collation, right))?,
            })
        };
        let operands = if matches!(operand, Expr::Vector { .. } | Expr::Subquery { .. }) {
            let (values, affs, colls) = eval_row_vector(operand, scopes, env)?;
            let left = values.into_iter().zip(affs).zip(&colls).enumerate();
            left.map(|(i, ((value, aff), coll))| compare(i, value, aff, coll.as_operand()))
                .collect::<SqlResult<_>>()?
        } else {
            let (value, aff, coll) = eval_compare_operand(operand, scopes, env)?;
            vec![compare(0, value, aff, coll.as_operand())?]
        };
        if !affinities.is_empty() && affinities.len() != operands.len() {
            return Err(SqlError::runtime(format!(
                "sub-select returns {} columns - expected {}",
                affinities.len(),
                operands.len()
            )));
        }
        Ok(Self {
            operands,
            found: false,
            unknown: false,
        })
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

    pub(super) fn result(&self, not: bool) -> SqlValue {
        if self.unknown && !self.found {
            return SqlValue::Null;
        }
        SqlValue::Int(i64::from(self.found != not))
    }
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
