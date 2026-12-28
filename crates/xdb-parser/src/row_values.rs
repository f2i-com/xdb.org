//! Comparisons of row values, spelled out as comparisons of their parts.
//!
//! `(a, b) = (1, 2)` is `a = 1 AND b = 2`, and `(a, b) < (1, 2)` is
//! `a <= 1 AND (a < 1 OR b < 2)`, also if some of the values are `NULL`. Written like that, an
//! index on `a` or on `(a, b)` can be used.

use crate::ast::{BinaryOp, Expr, QuoteStyle, Span};

/// Longer row values, and those with deeply nested parts, are left alone: spelled out they nest
/// deeper than they did.
const MAX_ITEMS: usize = 8;
pub(crate) const MAX_HEIGHT: u32 = 24;

/// `left op right`, spelled out if both are row values that allow it.
pub(crate) fn compare(span: Span, op: BinaryOp, left: Expr, right: Expr) -> Expr {
    if let (Expr::Vector { items: l, .. }, Expr::Vector { items: r, .. }) = (&left, &right) {
        if let Some(e) = spell_out(span, op, l, r) {
            return e;
        }
    }
    binary(span, op, left, right)
}

/// `operand BETWEEN low AND high`, if they are row values that can be spelled out.
pub(crate) fn between(span: Span, operand: &Expr, low: &Expr, high: &Expr) -> Option<Expr> {
    let (
        Expr::Vector { items, .. },
        Expr::Vector { items: low, .. },
        Expr::Vector { items: high, .. },
    ) = (operand, low, high)
    else {
        return None;
    };
    if !items.iter().all(is_plain) {
        return None;
    }
    let from = spell_out(span, BinaryOp::Ge, items, low)?;
    let to = spell_out(span, BinaryOp::Le, items, high)?;
    Some(binary(span, BinaryOp::And, from, to))
}

fn spell_out(span: Span, op: BinaryOp, left: &[Expr], right: &[Expr]) -> Option<Expr> {
    if left.len() != right.len() || !(2..=MAX_ITEMS).contains(&left.len()) {
        return None;
    }
    let is_row = |e: &Expr| matches!(e, Expr::Vector { .. } | Expr::Subquery { .. });
    if left.iter().chain(right).any(is_row) {
        return None;
    }
    let pairs = || left.iter().zip(right);
    match op {
        BinaryOp::Eq => {}
        // `a IS TRUE` is not a comparison with 1.
        BinaryOp::Is if !right.iter().any(is_true_or_false) => {}
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            // All but the last are used twice.
            let mut repeated = pairs().take(left.len() - 1);
            if !repeated.all(|(l, r)| is_plain(l) && is_plain(r)) {
                return None;
            }
            return Some(ordered(span, op, left, right));
        }
        _ => return None,
    }
    pairs()
        .map(|(l, r)| match (op, r) {
            (BinaryOp::Is, Expr::Null { .. }) => Expr::IsNull {
                span,
                operand: Box::new(l.clone()),
                not: false,
            },
            _ => binary(span, op, l.clone(), r.clone()),
        })
        .reduce(|all, next| binary(span, BinaryOp::And, all, next))
}

/// `a <= x AND (a < x OR <the same for the rest>)`
fn ordered(span: Span, op: BinaryOp, left: &[Expr], right: &[Expr]) -> Expr {
    let first = |op| binary(span, op, left[0].clone(), right[0].clone());
    if left.len() == 1 {
        return first(op);
    }
    let (strict, or_equal) = match op {
        BinaryOp::Lt | BinaryOp::Le => (BinaryOp::Lt, BinaryOp::Le),
        _ => (BinaryOp::Gt, BinaryOp::Ge),
    };
    let rest = ordered(span, op, &left[1..], &right[1..]);
    let decided = binary(span, BinaryOp::Or, first(strict), rest);
    binary(span, BinaryOp::And, first(or_equal), decided)
}

fn binary(span: Span, op: BinaryOp, left: Expr, right: Expr) -> Expr {
    Expr::Binary {
        span,
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}

/// Is it a column, a parameter or a literal, which costs nothing to look at twice?
pub fn is_plain(e: &Expr) -> bool {
    match e {
        Expr::Column(_)
        | Expr::Variable(_)
        | Expr::Null { .. }
        | Expr::Number { .. }
        | Expr::String { .. }
        | Expr::Blob { .. } => true,
        Expr::Unary { operand, .. } => matches!(&**operand, Expr::Number { .. }),
        Expr::Collate { operand, .. } => is_plain(operand),
        _ => false,
    }
}

fn is_true_or_false(e: &Expr) -> bool {
    matches!(e, Expr::Column(c) if c.table.is_none()
        && c.column.quote == QuoteStyle::None
        && ["true", "false"].iter().any(|w| c.column.name.eq_ignore_ascii_case(w)))
}
