//! Which operand of `AND` or `OR` to evaluate first.
//!
//! The result is the same either way, and one operand may be enough to know it. A subquery that
//! runs for each row takes longer than anything else, so an operand without one goes first, like in
//! SQLite. One that runs only once keeps its place: in `id IN (SELECT …) AND json_extract(…) = 1`
//! it may be there to keep bad JSON from the function.

use xdb_parser::{expr_children, Expr, SelectStmt};

use super::{select_key, EvalEnv, EvalScope};

/// Operators to look at in statements that have shown no subquery so far.
const TRIAL_LOOKS: u32 = 16;
/// Parts of an operand to look at. A subquery among more of them is not found.
const MAX_PARTS: u32 = 64;

/// Is `test` true for a subquery in `expr`, not counting those in other subqueries?
fn any_subquery(expr: &Expr, parts: &mut u32, test: &mut dyn FnMut(&SelectStmt) -> bool) -> bool {
    if *parts == 0 {
        return false;
    }
    *parts -= 1;
    match expr {
        Expr::Column(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Variable(_)
        | Expr::Null { .. } => false,
        Expr::Binary { left, right, .. } => {
            any_subquery(left, parts, test) || any_subquery(right, parts, test)
        }
        Expr::Unary { operand, .. } | Expr::IsNull { operand, .. } => {
            any_subquery(operand, parts, test)
        }
        Expr::Subquery { select, .. } | Expr::Exists { select, .. } => test(select),
        Expr::InSelect {
            operand, select, ..
        } => any_subquery(operand, parts, test) || test(select),
        _ => {
            let mut children = expr_children(expr).into_iter();
            children.any(|e| any_subquery(e, parts, test))
        }
    }
}

impl EvalEnv<'_> {
    /// Is `right` to be evaluated before `left`?
    pub(super) fn right_goes_first(
        &self,
        left: &Expr,
        right: &Expr,
        scopes: &[EvalScope<'_>],
    ) -> bool {
        if !self.cache_subqueries {
            return false;
        }
        let is_trial = self.looks.get() < TRIAL_LOOKS;
        if is_trial {
            self.looks.set(self.looks.get() + 1);
        } else if self.subquery_cache.borrow().is_empty() {
            return false;
        }
        let mut runs_for_each_row = |select: &SelectStmt| {
            let key = select_key(select);
            let known = |(k, cached): &(_, Option<_>)| (*k == key).then_some(cached.is_none());
            let known = self.subquery_cache.borrow().iter().find_map(known);
            known.unwrap_or_else(|| is_trial && self.is_correlated(select, scopes))
        };
        !any_subquery(right, &mut { MAX_PARTS }, &mut |_| true)
            && any_subquery(left, &mut { MAX_PARTS }, &mut runs_for_each_row)
    }
}
