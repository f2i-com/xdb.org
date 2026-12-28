//! Bounds on more than one column of an index.
//!
//! `(a, b) > (1, 2)` reaches the planner as `a >= 1 AND (a > 1 OR b > 2)`. The first condition is a
//! range of `a`. Where `a` is 1, the second one can only be met by `b > 2`, so a scan of an index on
//! `a` and `b` can start behind the entry `1, 2` instead of at the first one with `a = 1`.

use super::planner::{coerce_seek_value, SeekCol, SeekTarget, TaggedConj, TermKind};
use super::{
    collect_and_conjuncts, mem_compare, Affinity, BinaryOp, Bound, EvalEnv, EvalScope, Expr,
    Ordering, QueryExec, SqlValue, TableScanHint,
};
use crate::catalog::{BoundTail, IndexMeta};
use xdb_parser::is_plain;

/// Which end of a range is looked at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Low,
    High,
}

/// An index, and what is needed to find bounds on its columns in conditions.
struct Finder<'f, 'a, 't, 'e> {
    exec: &'f QueryExec<'a>,
    target: &'f SeekTarget<'t>,
    index: &'f IndexMeta,
    outer_scopes: &'f [EvalScope<'f>],
    /// Without a meter.
    env: EvalEnv<'e>,
}

impl Finder<'_, '_, '_, '_> {
    /// The value that `condition` compares the column at `place` of the index with, and whether it
    /// allows that value. The rowid comes after the last column.
    fn bound(
        &self,
        (condition, tag): TaggedConj<'_>,
        place: usize,
        end: End,
    ) -> Option<(SqlValue, bool)> {
        use BinaryOp::{Ge, Gt, Le, Lt};
        // Only what costs nothing to look at: these values are read once more than they were.
        match condition {
            Expr::Binary {
                op: Lt | Le | Gt | Ge,
                left,
                right,
                ..
            } if is_plain(left) && is_plain(right) => {}
            _ => return None,
        }
        let conditions = [(condition, tag)];
        let (scopes, env) = (self.outer_scopes, &self.env);
        let mut terms = self
            .exec
            .collect_seek_terms(self.target, &conditions, scopes, env)?;
        let term = terms.pop()?;
        let TermKind::Range(op, value) = term.kind else {
            return None;
        };
        let bounds = match op {
            Gt | Ge => End::Low,
            _ => End::High,
        };
        let affinity = match self.index.key_columns.get(place) {
            Some(&Some(column)) if term.col == SeekCol::Column(column) => self
                .target
                .index_accepts(self.index, place, column, &value)?,
            None if self.target.is_rowid_next(self.index, place)
                && self.target.is_rowid(term.col) =>
            {
                Affinity::Integer
            }
            _ => return None,
        };
        let value = coerce_seek_value(value.value, affinity);
        (bounds == end).then_some((value, matches!(op, Ge | Le)))
    }

    /// Bounds on the columns after `place` that `conditions` make for entries with `value` there.
    fn tail(
        &self,
        conditions: &[TaggedConj<'_>],
        place: usize,
        value: &SqlValue,
        end: End,
    ) -> Option<BoundTail> {
        let name = self.index.key_collations.get(place)?;
        let collation = self.env.lookup_collation(name).ok()?;
        // Both columns have to go in the same direction. The rowid always ascends.
        let is_descending = |place| self.index.key_desc.get(place).copied().unwrap_or(false);
        if is_descending(place) != is_descending(place + 1) {
            return None;
        }
        conditions.iter().find_map(|&(condition, tag)| {
            let Expr::Binary {
                op: BinaryOp::Or,
                left,
                right,
                ..
            } = condition
            else {
                return None;
            };
            // Not true if the column has this very value: then the other side has to be.
            let (beyond, false) = self.bound((left, tag), place, end)? else {
                return None;
            };
            if mem_compare(&beyond, value, Some(collation)) != Ordering::Equal {
                return None;
            }
            let mut others = Vec::new();
            collect_and_conjuncts(right, &mut others);
            let others: Vec<TaggedConj<'_>> = others.into_iter().map(|e| (e, tag)).collect();
            let mut bounds = others
                .iter()
                .filter_map(|&other| self.bound(other, place + 1, end));
            let (next, included) = bounds.next()?;
            let more = match included {
                true => self.tail(&others, place + 1, &next, end),
                false => None,
            };
            let mut tail = BoundTail {
                values: vec![next],
                included,
            };
            if let Some(more) = more {
                tail.values.extend(more.values);
                tail.included = more.included;
            }
            Some(tail)
        })
    }
}

impl QueryExec<'_> {
    /// Look for more bounds in `conditions`, those that `hint` was made from, for entries that have
    /// the first or the last value of its range.
    pub(super) fn add_tails(
        &self,
        hint: &mut TableScanHint,
        target: &SeekTarget<'_>,
        conditions: &[TaggedConj<'_>],
        outer_scopes: &[EvalScope<'_>],
    ) {
        let is_or = |e: &Expr| {
            matches!(
                e,
                Expr::Binary {
                    op: BinaryOp::Or,
                    ..
                }
            )
        };
        if !conditions.iter().any(|(e, _)| is_or(e)) {
            return;
        }
        let (index_name, place, low, high, tails) = match hint {
            TableScanHint::IndexRange {
                index_name,
                low,
                high,
                tails,
            } => (index_name, 0, low, high, tails),
            TableScanHint::IndexEqRange {
                index_name,
                values,
                low,
                high,
                tails,
            } => (index_name, values.len(), low, high, tails),
            _ => return,
        };
        let Some(index) = target.indexes().find(|index| index.name == *index_name) else {
            return;
        };
        let mut env = self.make_env();
        env.fn_ctx.meter = None;
        let finder = Finder {
            exec: self,
            target,
            index,
            outer_scopes,
            env,
        };
        let tail = |bound: &Bound, end| match bound {
            Bound::Included(value) => finder.tail(conditions, place, value, end),
            _ => None,
        };
        tails.low = tail(low, End::Low);
        tails.high = tail(high, End::High);
    }
}
