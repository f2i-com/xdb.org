//! `WHERE` conditions compiled for testing many rows.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::cmp::Ordering;
use std::rc::Rc;

use xdb_core::value::{
    apply_affinity, apply_comparison_affinity, compare_op, comparison_affinity,
    comparison_collation_name, in_affinity, integer_literal_value, mem_compare,
    real_literal_value, BuiltinCollation, Collation, CompareOp, OperandCollation,
};
use xdb_core::{Affinity, SqlValue, TextEncoding};
use xdb_parser::{
    any_child, BinaryOp, ColumnRef, Expr, LikeOperator, NumberLiteral, SelectStmt, UnaryOp,
};

use super::{
    build_1col_lookup_from_vals, expr_collation_ref, is_valid_schema_name, membership::ColumnsIn,
    select_key, EvalEnv, EvalScope, ExprCollation,
    InLookupIndex, RowExpr, ScopeColumn, SortedInLookup,
};
use crate::catalog::QueryOptions;
use crate::column_tests::{ColumnCheck, ColumnTest, ColumnTests};
use crate::errors::{SqlError, SqlResult};
use crate::shared_str::SharedStr;
use crate::functions::{
    LikePattern, GLOB_INFO, LIKE_CASE_SENSITIVE_INFO, LIKE_INFO,
};

/// A `WHERE` condition prepared for testing many rows.
///
/// Columns are looked up and constants converted once. Whatever has no form of its own is evaluated
/// by a [`RowExpr`]; only conditions with (most) subqueries, aggregates or row values are not
/// compiled at all.
pub(crate) struct CompiledRowPred<'ast, 'env>(CompiledRowPredKind<'ast, 'env>);

enum CompiledRowPredKind<'ast, 'env> {
    And(Vec<CompiledRowPredKind<'ast, 'env>>),
    Or(Vec<CompiledRowPredKind<'ast, 'env>>),
    ColCmpInt {
        col: usize,
        aff: Affinity,
        coll: Option<&'env Collation>,
        op: CompareOp,
        rhs: i64,
    },
    ColBetweenInt {
        col: usize,
        aff: Affinity,
        coll: Option<&'env Collation>,
        not: bool,
        low: i64,
        high: i64,
    },
    ColCmp {
        by: ColComparison<'env>,
        op: CompareOp,
        rhs: SqlValue,
        /// Where [`CompiledRowPred::bind`] gets `rhs` from, unless it is a constant.
        outer: Option<OuterRef>,
    },
    ColBetween {
        by: ColComparison<'env>,
        not: bool,
        low: SqlValue,
        high: SqlValue,
    },
    ColInList {
        by: ColComparison<'env>,
        not: bool,
        /// Without NULLs.
        items: Vec<SqlValue>,
        has_null: bool,
        /// The items are sorted, and all integers or all text.
        sorted: bool,
    },
    ColIsNull {
        col: usize,
        not: bool,
    },
    ColLike {
        col: usize,
        not: bool,
        pattern: Box<LikePattern>,
    },
    ColInSelect {
        col: usize,
        not: bool,
        state: Box<InSelectPredState<'ast, 'env>>,
    },
    ColsInSelect {
        not: bool,
        select: &'ast SelectStmt,
        shape: Rc<RowShape>,
        test: Box<ColumnsIn<'env>>,
    },
    Other {
        expr: Cow<'ast, Expr>,
        shape: Rc<RowShape>,
        /// Made for the first row.
        prepared: Box<OnceCell<RowExpr<'static, 'env>>>,
    },
}

/// A column of an enclosing query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OuterRef {
    pub scope: usize,
    pub col: usize,
}

impl OuterRef {
    /// Find `c`, which is no column of the innermost query, in the scopes around that.
    pub(crate) fn resolve(c: &ColumnRef, outer: &[EvalScope<'_>]) -> Option<Self> {
        outer.iter().enumerate().rev().find_map(|(scope, s)| {
            let col = find_column(
                c,
                s.columns,
                s.hidden_unqualified.unwrap_or(&[]),
                s.source_ids.unwrap_or(&[]),
            )?;
            Some(Self { scope, col })
        })
    }

    pub(crate) fn value<'s>(&self, outer: &[EvalScope<'s>]) -> &'s SqlValue {
        &outer[self.scope].values[self.col]
    }
}

/// How a column compares with constants.
struct ColComparison<'env> {
    col: usize,
    aff: Affinity,
    coll: Option<&'env Collation>,
}

impl ColComparison<'_> {
    /// Is UTF-8 text compared byte by byte?
    fn is_binary(&self) -> bool {
        self.coll.is_none_or(|collation| {
            matches!(
                collation,
                Collation::Builtin {
                    kind: BuiltinCollation::Binary,
                    encoding: TextEncoding::Utf8,
                }
            )
        })
    }

    /// Convert a constant as far as that does not depend on the other operand.
    fn prepare(&self, constant: SqlValue) -> SqlValue {
        apply_comparison_affinity(SqlValue::Null, constant, Some(self.aff)).1
    }

    /// Compare two values that are not NULL. `rhs` comes from [`Self::prepare`].
    #[inline]
    fn cmp(&self, v: &SqlValue, rhs: &SqlValue) -> Ordering {
        let is_number = |x: &SqlValue| matches!(x, SqlValue::Int(_) | SqlValue::Real(_));
        let as_they_are = if self.aff >= Affinity::Numeric {
            !v.is_text()
        } else if self.aff == Affinity::Text {
            !(is_number(v) && rhs.is_text() || v.is_text() && is_number(rhs))
        } else {
            true
        };
        if as_they_are {
            return mem_compare(v, rhs, self.coll);
        }
        let (l, r) = apply_comparison_affinity(v.clone(), rhs.clone(), Some(self.aff));
        mem_compare(&l, &r, self.coll)
    }

    /// `v <op> rhs`; `None` for NULL.
    #[inline]
    fn test(&self, op: CompareOp, v: &SqlValue, rhs: &SqlValue) -> Option<bool> {
        let is_null = |x: &SqlValue| match x {
            SqlValue::Null => true,
            SqlValue::Real(r) => r.is_nan(),
            _ => false,
        };
        if is_null(v) || is_null(rhs) {
            return None;
        }
        let c = self.cmp(v, rhs);
        Some(match op {
            CompareOp::Eq | CompareOp::Is => c == Ordering::Equal,
            CompareOp::Ne | CompareOp::IsNot => c != Ordering::Equal,
            CompareOp::Lt => c == Ordering::Less,
            CompareOp::Le => c != Ordering::Greater,
            CompareOp::Gt => c == Ordering::Greater,
            CompareOp::Ge => c != Ordering::Less,
        })
    }
}

/// The columns of the rows to test.
struct RowShape {
    columns: Vec<ScopeColumn>,
    using_hidden: Vec<bool>,
    source_ids: Vec<u32>,
}

struct Compiler<'c, 'e, 'env> {
    /// Scopes of the enclosing queries whose columns may be used.
    outer: &'c [EvalScope<'c>],
    columns: &'c [ScopeColumn],
    using_hidden: &'c [bool],
    source_ids: &'c [u32],
    env: &'e EvalEnv<'env>,
    shape: OnceCell<Rc<RowShape>>,
}

/// `IN` lists longer than this are searched by bisection if possible.
const SMALL_IN_LIST: usize = 8;

enum InSelectPredState<'ast, 'env> {
    Pending {
        select: &'ast SelectStmt,
        col_aff: Affinity,
        col_coll: Option<SharedStr>,
    },
    Empty,
    ReadyIntBitset {
        min: i64,
        max: i64,
        has_null: bool,
        bits: Rc<[u64]>,
        eff_aff: Affinity,
        coll: Option<&'env Collation>,
        lookup: Rc<SortedInLookup<'env>>,
    },
    Ready {
        eff_aff: Affinity,
        coll: Option<&'env Collation>,
        lookup: Rc<SortedInLookup<'env>>,
    },
}

/// The column `expr` names, if it is just that.
fn resolve_pred_col(
    expr: &Expr,
    columns: &[ScopeColumn],
    using_hidden: &[bool],
    source_ids: &[u32],
) -> Option<usize> {
    let Expr::Column(c) = expr else {
        return None;
    };
    find_column(c, columns, using_hidden, source_ids)
}

pub(crate) fn find_column(
    c: &ColumnRef,
    columns: &[ScopeColumn],
    using_hidden: &[bool],
    source_ids: &[u32],
) -> Option<usize> {
    if let Some(ref ws) = c.schema {
        if !is_valid_schema_name(Some(ws.name.as_str())) {
            return None;
        }
    }
    let wt = c.table.as_ref().map(|n| n.name.as_str());
    let wc = c.column.name.as_str();
    let mut found: Option<usize> = None;
    for (idx, col) in columns.iter().enumerate() {
        if wt.is_none() && using_hidden.get(idx).copied().unwrap_or(false) {
            continue;
        }
        if let Some(t) = wt {
            if col.table.as_deref().is_none_or(|ct| !ct.eq_ignore_ascii_case(t)) {
                continue;
            }
        }
        if col.name.eq_ignore_ascii_case(wc) {
            if let Some(prev) = found {
                if columns[prev].is_rowid_alias && !col.is_rowid_alias {
                    found = Some(idx);
                } else if !columns[prev].is_rowid_alias && col.is_rowid_alias {
                    // keep real column
                } else {
                    let same_source = source_ids
                        .get(prev)
                        .copied()
                        .is_some_and(|a| source_ids.get(idx).copied() == Some(a));
                    if !same_source {
                        return None;
                    }
                }
            } else {
                found = Some(idx);
            }
        }
    }
    found
}

/// The value of a literal, a parameter or an operation on those. It has no affinity or collation.
fn constant(expr: &Expr, env: &EvalEnv<'_>) -> Option<SqlValue> {
    let number = |n: &NumberLiteral, negative| {
        if n.is_float {
            Some(real_literal_value(n.text.as_bytes(), negative))
        } else {
            integer_literal_value(n.text.as_bytes(), negative)
        }
    };
    match expr {
        Expr::Null { .. } => Some(SqlValue::Null),
        Expr::Boolean { value, .. } => Some(SqlValue::Int(i64::from(*value))),
        Expr::Number(n) => number(n, false),
        Expr::String(s) => Some(SqlValue::text(s.value.as_str())),
        Expr::Blob(b) => Some(SqlValue::blob(b.value.clone())),
        Expr::Variable(v) => Some(env.params.resolve(v.index, &v.text)),
        Expr::Unary {
            op: UnaryOp::Pos,
            operand,
            ..
        } => constant(operand, env),
        Expr::Unary {
            op: UnaryOp::Neg,
            operand,
            ..
        } => match operand.as_ref() {
            Expr::Number(n) => number(n, true),
            _ => None,
        },
        Expr::Binary { .. } | Expr::Function(_) => {
            // Without scopes a column's name would pass for text.
            let computable = !mentions_column(expr) && expr_collation_ref(expr, &[]).name.is_none();
            computable
                .then(|| RowExpr::detached(expr, &[], env).into_constant())
                .flatten()
        }
        _ => None,
    }
}

fn mentions_column(expr: &Expr) -> bool {
    matches!(expr, Expr::Column(_)) || any_child(expr, mentions_column)
}

/// Does `expr` depend on nothing but its row (and the connection)?
pub(crate) fn is_row_local(expr: &Expr, options: &QueryOptions) -> bool {
    let local = |e: &Expr| is_row_local(e, options);
    match expr {
        Expr::Null { .. }
        | Expr::Boolean { .. }
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Variable(_)
        | Expr::CurrentTime { .. }
        | Expr::Column(_) => true,
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. } => local(operand),
        Expr::Binary { left, right, .. } => match (left.as_ref(), right.as_ref()) {
            (Expr::Vector { items: l, .. }, Expr::Vector { items: r, .. }) => {
                l.len() == r.len() && l.iter().chain(r).all(local)
            }
            (left, right) => local(left) && local(right),
        },
        Expr::Like {
            left,
            right,
            escape,
            ..
        } => local(left) && local(right) && escape.as_deref().is_none_or(local),
        Expr::Between {
            operand, low, high, ..
        } => local(operand) && local(low) && local(high),
        Expr::InList { operand, items, .. } => local(operand) && items.iter().all(local),
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            operand.as_deref().is_none_or(local)
                && whens.iter().all(|w| local(&w.when) && local(&w.then))
                && else_expr.as_deref().is_none_or(local)
        }
        Expr::Function(f) => {
            f.over.is_none()
                && f.filter.is_none()
                && f.order_by.is_none()
                && f.quantifier.is_none()
                && !f.star
                && !options
                    .functions
                    .is_aggregate(&f.name.name, f.args.len(), f.star)
                && f.args.iter().all(local)
        }
        _ => false,
    }
}

fn pred_cmp_op(op: BinaryOp) -> Option<CompareOp> {
    match op {
        BinaryOp::Eq => Some(CompareOp::Eq),
        BinaryOp::Ne => Some(CompareOp::Ne),
        BinaryOp::Lt => Some(CompareOp::Lt),
        BinaryOp::Le => Some(CompareOp::Le),
        BinaryOp::Gt => Some(CompareOp::Gt),
        BinaryOp::Ge => Some(CompareOp::Ge),
        _ => None,
    }
}

fn flip_compare_op(op: CompareOp) -> CompareOp {
    match op {
        CompareOp::Lt => CompareOp::Gt,
        CompareOp::Le => CompareOp::Ge,
        CompareOp::Gt => CompareOp::Lt,
        CompareOp::Ge => CompareOp::Le,
        other => other,
    }
}

impl<'ast, 'env> CompiledRowPred<'ast, 'env> {
    pub(crate) fn try_compile(
        expr: &'ast Expr,
        columns: &[ScopeColumn],
        using_hidden: &[bool],
        source_ids: &[u32],
        env: &EvalEnv<'env>,
    ) -> SqlResult<Option<Self>> {
        let compiler = Compiler {
            outer: &[],
            columns,
            using_hidden,
            source_ids,
            env,
            shape: OnceCell::new(),
        };
        compiler.compile(expr).map(|opt| opt.map(CompiledRowPred))
    }

    /// Compile a condition that may use columns of enclosing queries, for the current rows of
    /// those. The names in `expr` have to be known to be right.
    pub(crate) fn try_compile_within(
        expr: &'ast Expr,
        columns: &[ScopeColumn],
        using_hidden: &[bool],
        source_ids: &[u32],
        outer: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<Option<Self>> {
        if outer.iter().any(|s| s.aliases.is_some_and(|a| !a.is_empty())) {
            return Ok(None);
        }
        let compiler = Compiler {
            outer,
            columns,
            using_hidden,
            source_ids,
            env,
            shape: OnceCell::new(),
        };
        let mut compiled = compiler.compile(expr)?;
        if let Some(pred) = &mut compiled {
            pred.bind(outer);
        }
        Ok(compiled.map(CompiledRowPred))
    }

    /// Compile the condition of a correlated subquery for use with many rows of the enclosing
    /// queries: [`Self::bind`] sets the row. The names in `expr` have to be known to be right.
    pub(crate) fn try_compile_correlated(
        expr: &Expr,
        columns: &[ScopeColumn],
        outer: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<Option<CompiledRowPred<'static, 'env>>> {
        let compiler = Compiler {
            outer,
            columns,
            using_hidden: &[],
            source_ids: &[],
            env,
            shape: OnceCell::new(),
        };
        let compiled = compiler.compile(expr)?;
        Ok(compiled
            .and_then(CompiledRowPredKind::detach)
            .map(CompiledRowPred))
    }

    /// Set the current rows of the enclosing queries.
    pub(crate) fn bind(&mut self, outer: &[EvalScope<'_>]) {
        self.0.bind(outer);
    }

    /// Like [`Self::eval_row`], for a condition that uses columns of enclosing queries.
    #[inline]
    pub(crate) fn eval_correlated(
        &mut self,
        values: &[SqlValue],
        outer: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<bool> {
        self.0.eval_row(values, outer, env)
    }

    /// The parts of the condition that storage can check, for a table with `width` columns, up to
    /// the first one that can raise an error.
    pub(crate) fn column_tests(&self, width: usize) -> Vec<ColumnTest> {
        let mut tests = ColumnTests::default();
        self.add_column_tests(width, &mut tests);
        tests.into_tests()
    }

    /// The same for a condition after others.
    pub(crate) fn add_column_tests(&self, width: usize, tests: &mut ColumnTests) {
        let parts = match &self.0 {
            CompiledRowPredKind::And(parts) => parts.as_slice(),
            whole => std::slice::from_ref(whole),
        };
        for part in parts {
            let test = part.column_test().filter(|(column, _)| *column < width);
            let is_last = test.is_none() && !part.is_infallible();
            tests.push(test);
            if is_last {
                break;
            }
        }
    }

    /// Compiling did not check all names in the condition; the caller has to.
    #[inline]
    pub(crate) fn needs_validation(&self) -> bool {
        self.0.needs_validation()
    }

    #[inline]
    pub(crate) fn eval_row(&mut self, values: &[SqlValue], env: &EvalEnv<'env>) -> SqlResult<bool> {
        self.0.eval_row(values, &[], env)
    }

    #[inline]
    pub(crate) fn as_single_int_cmp(&self) -> Option<(usize, CompareOp, i64)> {
        match self.0 {
            CompiledRowPredKind::ColCmpInt {
                col,
                aff,
                op,
                rhs,
                ..
            } if aff != Affinity::Text && aff != Affinity::Real => Some((col, op, rhs)),
            _ => None,
        }
    }
}

impl<'ast, 'env> CompiledRowPredKind<'ast, 'env> {
    fn bind(&mut self, scopes: &[EvalScope<'_>]) {
        match self {
            CompiledRowPredKind::And(parts) | CompiledRowPredKind::Or(parts) => {
                parts.iter_mut().for_each(|p| p.bind(scopes));
            }
            CompiledRowPredKind::ColCmp {
                by,
                rhs,
                outer: Some(outer),
                ..
            } => *rhs = by.prepare(outer.value(scopes).clone()),
            _ => {}
        }
    }

    /// Without borrowing from the statement. `None` if the condition has a subquery.
    fn detach(self) -> Option<CompiledRowPredKind<'static, 'env>> {
        use CompiledRowPredKind as K;
        let detach_all = |parts: Vec<Self>| -> Option<Vec<_>> {
            parts.into_iter().map(Self::detach).collect()
        };
        Some(match self {
            K::And(parts) => K::And(detach_all(parts)?),
            K::Or(parts) => K::Or(detach_all(parts)?),
            K::ColCmpInt {
                col,
                aff,
                coll,
                op,
                rhs,
            } => K::ColCmpInt {
                col,
                aff,
                coll,
                op,
                rhs,
            },
            K::ColBetweenInt {
                col,
                aff,
                coll,
                not,
                low,
                high,
            } => K::ColBetweenInt {
                col,
                aff,
                coll,
                not,
                low,
                high,
            },
            K::ColCmp { by, op, rhs, outer } => K::ColCmp { by, op, rhs, outer },
            K::ColBetween { by, not, low, high } => K::ColBetween { by, not, low, high },
            K::ColInList {
                by,
                not,
                items,
                has_null,
                sorted,
            } => K::ColInList {
                by,
                not,
                items,
                has_null,
                sorted,
            },
            K::ColIsNull { col, not } => K::ColIsNull { col, not },
            K::ColLike {
                col,
                not,
                pattern,
            } => K::ColLike { col, not, pattern },
            K::Other {
                expr,
                shape,
                prepared,
            } => K::Other {
                expr: Cow::Owned(expr.into_owned()),
                shape,
                prepared,
            },
            K::ColInSelect { .. } | K::ColsInSelect { .. } => return None,
        })
    }

    /// Can it be evaluated for any row, for at least one step?
    fn is_infallible(&self) -> bool {
        match self {
            Self::And(parts) | Self::Or(parts) => {
                !parts.is_empty() && parts.iter().all(Self::is_infallible)
            }
            Self::ColCmpInt { .. }
            | Self::ColBetweenInt { .. }
            | Self::ColCmp { .. }
            | Self::ColBetween { .. }
            | Self::ColInList { .. }
            | Self::ColIsNull { .. } => true,
            Self::ColLike { .. }
            | Self::ColInSelect { .. }
            | Self::ColsInSelect { .. }
            | Self::Other { .. } => false,
        }
    }

    /// This condition as one that storage can check, for one step like [`Self::eval_row`].
    fn column_test(&self) -> Option<(usize, ColumnCheck)> {
        let is_null_safe = |op: CompareOp| matches!(op, CompareOp::Is | CompareOp::IsNot);
        Some(match self {
            Self::ColCmpInt {
                col, aff, op, rhs, ..
            } if *aff != Affinity::Text && !is_null_safe(*op) => {
                (*col, ColumnCheck::Integer(*op, *rhs))
            }
            Self::ColBetweenInt {
                col,
                aff,
                not: false,
                low,
                high,
                ..
            } if *aff != Affinity::Text => (*col, ColumnCheck::Between(*low, *high)),
            Self::ColCmp {
                by,
                op,
                rhs: SqlValue::Text(rhs),
                ..
            } if by.aff < Affinity::Numeric && !is_null_safe(*op) && by.is_binary() => {
                (by.col, ColumnCheck::Text(*op, rhs.to_vec()))
            }
            Self::ColCmp {
                by,
                op,
                rhs: SqlValue::Real(rhs),
                ..
            } if by.aff != Affinity::Text && !is_null_safe(*op) => {
                (by.col, ColumnCheck::Real(*op, *rhs))
            }
            Self::ColIsNull { col, not: false } => (*col, ColumnCheck::Null),
            Self::ColIsNull { col, not: true } => (*col, ColumnCheck::NotNull),
            _ => return None,
        })
    }

    #[inline]
    fn needs_validation(&self) -> bool {
        match self {
            CompiledRowPredKind::And(parts) | CompiledRowPredKind::Or(parts) => {
                parts.iter().any(Self::needs_validation)
            }
            CompiledRowPredKind::ColInSelect { .. }
            | CompiledRowPredKind::ColsInSelect { .. }
            | CompiledRowPredKind::Other { .. } => true,
            _ => false,
        }
    }

    #[inline]
    fn eval_row(
        &mut self,
        values: &[SqlValue],
        outer: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<bool> {
        match self {
            CompiledRowPredKind::And(parts) => {
                for p in parts {
                    if !p.eval_row(values, outer, env)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            CompiledRowPredKind::Or(parts) => {
                for p in parts {
                    if p.eval_row(values, outer, env)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            CompiledRowPredKind::ColCmp { by, op, rhs, .. } => {
                env.fn_ctx.charge_steps(1)?;
                Ok(by.test(*op, &values[by.col], rhs) == Some(true))
            }
            CompiledRowPredKind::ColBetween { by, not, low, high } => {
                env.fn_ctx.charge_steps(1)?;
                let v = &values[by.col];
                let lo_ok = by.test(CompareOp::Ge, v, low);
                let hi_ok = by.test(CompareOp::Le, v, high);
                Ok(if *not {
                    lo_ok == Some(false) || hi_ok == Some(false)
                } else {
                    lo_ok == Some(true) && hi_ok == Some(true)
                })
            }
            CompiledRowPredKind::ColInList {
                by,
                not,
                items,
                has_null,
                sorted,
            } => {
                let v = &values[by.col];
                if v.is_null() {
                    env.fn_ctx.charge_steps(1)?;
                    return Ok(false);
                }
                let bisect = *sorted
                    && matches!(
                        (v, &items[0]),
                        (SqlValue::Int(_), SqlValue::Int(_))
                            | (SqlValue::Text(_), SqlValue::Text(_))
                    )
                    && !(v.is_text() && by.aff >= Affinity::Numeric);
                let found = if bisect {
                    env.fn_ctx.charge_steps(1)?;
                    items
                        .binary_search_by(|item| mem_compare(item, v, by.coll))
                        .is_ok()
                } else {
                    env.fn_ctx.charge_steps(1 + items.len() as u64 / 16)?;
                    items.iter().any(|item| by.cmp(v, item) == Ordering::Equal)
                };
                Ok(if found { !*not } else { *not && !*has_null })
            }
            CompiledRowPredKind::ColIsNull { col, not } => {
                env.fn_ctx.charge_steps(1)?;
                Ok(values[*col].is_null() != *not)
            }
            CompiledRowPredKind::ColLike {
                col,
                not,
                pattern,
            } => {
                let v = &values[*col];
                Ok(pattern.matches(v, &env.fn_ctx)?.is_some_and(|m| m != *not))
            }
            CompiledRowPredKind::Other {
                expr,
                shape,
                prepared,
            } => {
                let mut scope = EvalScope::simple(&shape.columns, values);
                scope.hidden_unqualified = Some(&shape.using_hidden);
                scope.source_ids = Some(&shape.source_ids);
                let test = |scopes: &[EvalScope<'_>]| {
                    prepared
                        .get_or_init(|| RowExpr::detached(expr, scopes, env))
                        .is_true(scopes, env)
                };
                match outer {
                    [] => test(&[scope]),
                    [o] => test(&[o.clone(), scope]),
                    _ => {
                        let mut scopes = outer.to_vec();
                        scopes.push(scope);
                        test(&scopes)
                    }
                }
            }
            CompiledRowPredKind::ColCmpInt {
                col,
                aff,
                coll,
                op,
                rhs,
            } => {
                if env.fn_ctx.meter.is_some() {
                    env.fn_ctx.charge_steps(1)?;
                }
                let v = &values[*col];
                if *aff != Affinity::Text && *aff != Affinity::Real {
                    if let SqlValue::Int(a) = *v {
                        return Ok(match op {
                            CompareOp::Eq | CompareOp::Is => a == *rhs,
                            CompareOp::Ne | CompareOp::IsNot => a != *rhs,
                            CompareOp::Lt => a < *rhs,
                            CompareOp::Le => a <= *rhs,
                            CompareOp::Gt => a > *rhs,
                            CompareOp::Ge => a >= *rhs,
                        });
                    }
                }
                if v.is_null() {
                    return Ok(false);
                }
                Ok(compare_op(*op, v.clone(), SqlValue::Int(*rhs), Some(*aff), *coll) == Some(true))
            }
            CompiledRowPredKind::ColBetweenInt {
                col,
                aff,
                coll,
                not,
                low,
                high,
            } => {
                if env.fn_ctx.meter.is_some() {
                    env.fn_ctx.charge_steps(1)?;
                }
                let v = &values[*col];
                if *aff != Affinity::Text && *aff != Affinity::Real {
                    if let SqlValue::Int(a) = *v {
                        return Ok(if *not {
                            a < *low || a > *high
                        } else {
                            a >= *low && a <= *high
                        });
                    }
                }
                if v.is_null() {
                    return Ok(false);
                }
                let lo_ok =
                    compare_op(CompareOp::Ge, v.clone(), SqlValue::Int(*low), Some(*aff), *coll);
                let hi_ok =
                    compare_op(CompareOp::Le, v.clone(), SqlValue::Int(*high), Some(*aff), *coll);
                Ok(if *not {
                    lo_ok == Some(false) || hi_ok == Some(false)
                } else {
                    lo_ok == Some(true) && hi_ok == Some(true)
                })
            }
            CompiledRowPredKind::ColsInSelect {
                not,
                select,
                shape,
                test,
            } => {
                let rows = || {
                    let cached =
                        env.get_cached_select_verified(select, &[], select_key(select), false)?;
                    cached.ok_or_else(|| {
                        SqlError::runtime("unexpected correlated subquery in compiled predicate")
                    })
                };
                let found = test.test(values, &shape.columns, rows, env)?;
                Ok(found.is_some_and(|found| found != *not))
            }
            CompiledRowPredKind::ColInSelect { col, not, state } => {
                if env.fn_ctx.meter.is_some() {
                    env.fn_ctx.charge_steps(1)?;
                }
                loop {
                    match state.as_mut() {
                        InSelectPredState::ReadyIntBitset {
                            min,
                            max,
                            has_null,
                            bits,
                            eff_aff,
                            coll,
                            lookup,
                        } => {
                            let val = &values[*col];
                            if let SqlValue::Int(i) = *val {
                                let found = i >= *min && i <= *max && {
                                    let off = i.wrapping_sub(*min) as u64 as usize;
                                    (bits[off >> 6] >> (off & 63)) & 1 != 0
                                };
                                return Ok(if found {
                                    !*not
                                } else if *has_null {
                                    false
                                } else {
                                    *not
                                });
                            }
                            if val.is_null() {
                                return Ok(false);
                            }
                            let coerced = apply_affinity(val.clone(), *eff_aff);
                            let found = lookup.contains_coerced(&coerced, *coll);
                            return Ok(if found {
                                !*not
                            } else if *has_null {
                                false
                            } else {
                                *not
                            });
                        }
                        InSelectPredState::Ready {
                            eff_aff,
                            coll,
                            lookup,
                        } => {
                            let val = &values[*col];
                            if val.is_null() {
                                return Ok(false);
                            }
                            let found = if *eff_aff != Affinity::Text && *eff_aff != Affinity::Real
                            {
                                match (&lookup.index, val) {
                                    (
                                        InLookupIndex::IntBitset { min, max, bits },
                                        SqlValue::Int(i),
                                    ) => {
                                        *i >= *min && *i <= *max && {
                                            let off = i.wrapping_sub(*min) as u64 as usize;
                                            (bits[off >> 6] >> (off & 63)) & 1 != 0
                                        }
                                    }
                                    (InLookupIndex::IntSorted(sorted), SqlValue::Int(i)) => {
                                        sorted.binary_search(i).is_ok()
                                    }
                                    _ => {
                                        let coerced = apply_affinity(val.clone(), *eff_aff);
                                        lookup.contains_coerced(&coerced, *coll)
                                    }
                                }
                            } else {
                                let coerced = apply_affinity(val.clone(), *eff_aff);
                                lookup.contains_coerced(&coerced, *coll)
                            };
                            return Ok(if found {
                                !*not
                            } else if lookup.has_null {
                                false
                            } else {
                                *not
                            });
                        }
                        InSelectPredState::Empty => return Ok(*not),
                        InSelectPredState::Pending {
                            select,
                            col_aff,
                            col_coll,
                        } => {
                            let select = *select;
                            let col_aff = *col_aff;
                            // Fast streaming 1-column `IN (SELECT col FROM tbl)` builder: skips
                            // `Vec<Vec<SqlValue>>` allocation and full `exec_select_stmt` setup!
                            if let Some((rhs_aff, rhs_coll, vals)) =
                                env.subqueries.try_scan_1col_in_select(select)?
                            {
                                **state = if vals.is_empty() {
                                    InSelectPredState::Empty
                                } else {
                                    let eff_aff = in_affinity(Some(col_aff), Some(rhs_aff));
                                    let lcoll = col_coll.as_deref().map(|n| OperandCollation {
                                        name: Some(n),
                                        explicit: false,
                                    });
                                    let cname =
                                        comparison_collation_name(lcoll, rhs_coll.as_operand());
                                    let coll = env.lookup_opt_collation(cname)?;
                                    let lookup = build_1col_lookup_from_vals(
                                        &vals, eff_aff, cname, coll, env,
                                    )?;
                                    if eff_aff != Affinity::Text && eff_aff != Affinity::Real {
                                        if let InLookupIndex::IntBitset { min, max, ref bits } =
                                            lookup.index
                                        {
                                            InSelectPredState::ReadyIntBitset {
                                                min,
                                                max,
                                                has_null: lookup.has_null,
                                                bits: Rc::clone(bits),
                                                eff_aff,
                                                coll,
                                                lookup,
                                            }
                                        } else {
                                            InSelectPredState::Ready {
                                                eff_aff,
                                                coll,
                                                lookup,
                                            }
                                        }
                                    } else {
                                        InSelectPredState::Ready {
                                            eff_aff,
                                            coll,
                                            lookup,
                                        }
                                    }
                                };
                                continue;
                            }
                            let key = (
                                select as *const SelectStmt as usize,
                                select.span.start,
                                select.span.end,
                            );
                            let cached = env
                                .get_cached_select_verified(select, &[], key, false)?
                                .ok_or_else(|| {
                                    SqlError::runtime(
                                        "unexpected correlated subquery in compiled predicate",
                                    )
                                })?;
                            if cached.cols.len() != 1 {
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
                            **state = if cached.rows.is_empty() {
                                InSelectPredState::Empty
                            } else {
                                let eff_aff = in_affinity(
                                    Some(col_aff),
                                    Some(cached.affs.first().copied().flatten()),
                                );
                                let lcoll = col_coll.as_deref().map(|n| OperandCollation {
                                    name: Some(n),
                                    explicit: false,
                                });
                                let rcoll =
                                    cached.colls.first().and_then(ExprCollation::as_operand);
                                let cname = comparison_collation_name(lcoll, rcoll);
                                let coll = env.lookup_opt_collation(cname)?;
                                let lookup =
                                    cached.get_or_build_1col_lookup(eff_aff, cname, coll, env)?;
                                if eff_aff != Affinity::Text && eff_aff != Affinity::Real {
                                    if let InLookupIndex::IntBitset { min, max, ref bits } =
                                        lookup.index
                                    {
                                        InSelectPredState::ReadyIntBitset {
                                            min,
                                            max,
                                            has_null: lookup.has_null,
                                            bits: Rc::clone(bits),
                                            eff_aff,
                                            coll,
                                            lookup,
                                        }
                                    } else {
                                        InSelectPredState::Ready {
                                            eff_aff,
                                            coll,
                                            lookup,
                                        }
                                    }
                                } else {
                                    InSelectPredState::Ready {
                                        eff_aff,
                                        coll,
                                        lookup,
                                    }
                                }
                            };
                        }
                    }
                }
            }
        }
    }
}

impl<'env> Compiler<'_, '_, 'env> {
    fn column(&self, expr: &Expr) -> Option<usize> {
        resolve_pred_col(expr, self.columns, self.using_hidden, self.source_ids)
    }

    fn comparison(&self, col: usize) -> SqlResult<ColComparison<'env>> {
        let c = &self.columns[col];
        let collation = (!c.collation.is_empty()).then_some(c.collation.as_str());
        Ok(ColComparison {
            col,
            aff: comparison_affinity(Some(c.affinity), None),
            coll: self.env.lookup_opt_collation(collation)?,
        })
    }

    /// `column <op> column of an enclosing query`, or the other way round.
    fn comparison_with_outer<'ast>(
        &self,
        op: CompareOp,
        left: &Expr,
        right: &Expr,
    ) -> SqlResult<Option<CompiledRowPredKind<'ast, 'env>>> {
        let outer = |e: &Expr| match e {
            Expr::Column(c) if self.column(e).is_none() => OuterRef::resolve(c, self.outer),
            _ => None,
        };
        let (col, outer, col_on_left) =
            if let (Some(c), Some(o)) = (self.column(left), outer(right)) {
                (c, o, true)
            } else if let (Some(o), Some(c)) = (outer(left), self.column(right)) {
                (c, o, false)
            } else {
                return Ok(None);
            };
        let here = &self.columns[col];
        let there = &self.outer[outer.scope].columns[outer.col];
        fn collation(c: &ScopeColumn) -> Option<OperandCollation<'_>> {
            let name = Some(c.collation.as_str()).filter(|n| !n.is_empty());
            name.is_some().then_some(OperandCollation {
                name,
                explicit: false,
            })
        }
        let name = if col_on_left {
            comparison_collation_name(collation(here), collation(there))
        } else {
            comparison_collation_name(collation(there), collation(here))
        };
        Ok(Some(CompiledRowPredKind::ColCmp {
            by: ColComparison {
                col,
                aff: comparison_affinity(Some(here.affinity), Some(there.affinity)),
                coll: self.env.lookup_opt_collation(name)?,
            },
            op: if col_on_left { op } else { flip_compare_op(op) },
            rhs: SqlValue::Null,
            outer: Some(outer),
        }))
    }

    /// The operands of a chain of `AND` or of `OR`, in order.
    fn chain<'ast>(
        &self,
        chain: BinaryOp,
        expr: &'ast Expr,
        parts: &mut Vec<CompiledRowPredKind<'ast, 'env>>,
    ) -> SqlResult<bool> {
        if let Expr::Binary {
            op, left, right, ..
        } = expr
        {
            if *op == chain {
                return Ok(self.chain(chain, left, parts)? && self.chain(chain, right, parts)?);
            }
        }
        let part = self.compile(expr)?;
        let compiled = part.is_some();
        parts.extend(part);
        Ok(compiled)
    }

    fn compile<'ast>(
        &self,
        expr: &'ast Expr,
    ) -> SqlResult<Option<CompiledRowPredKind<'ast, 'env>>> {
        if let Expr::Binary {
            op: op @ (BinaryOp::And | BinaryOp::Or),
            ..
        } = expr
        {
            let mut parts = Vec::with_capacity(2);
            if !self.chain(*op, expr, &mut parts)? {
                return Ok(None);
            }
            return Ok(Some(match op {
                BinaryOp::And => CompiledRowPredKind::And(parts),
                _ => CompiledRowPredKind::Or(parts),
            }));
        }
        if let Some(special) = self.compile_test_of_column(expr)? {
            return Ok(Some(special));
        }
        if !is_row_local(expr, self.env.options) {
            return Ok(None);
        }
        Ok(Some(CompiledRowPredKind::Other {
            expr: Cow::Borrowed(expr),
            shape: self.shape(),
            prepared: Box::default(),
        }))
    }

    fn shape(&self) -> Rc<RowShape> {
        let shape = self.shape.get_or_init(|| {
            Rc::new(RowShape {
                columns: self.columns.to_vec(),
                using_hidden: self.using_hidden.to_vec(),
                source_ids: self.source_ids.to_vec(),
            })
        });
        Rc::clone(shape)
    }

    /// The forms that test one column.
    fn compile_test_of_column<'ast>(
        &self,
        expr: &'ast Expr,
    ) -> SqlResult<Option<CompiledRowPredKind<'ast, 'env>>> {
        let env = self.env;
        match expr {
            Expr::Binary {
                op, left, right, ..
            } => {
                let Some(cmp) = pred_cmp_op(*op) else {
                    return Ok(None);
                };
                let (col, op, rhs) =
                    if let (Some(c), Some(v)) = (self.column(left), constant(right, env)) {
                        (c, cmp, v)
                    } else if let (Some(v), Some(c)) = (constant(left, env), self.column(right)) {
                        (c, flip_compare_op(cmp), v)
                    } else {
                        return self.comparison_with_outer(cmp, left, right);
                    };
                let by = self.comparison(col)?;
                Ok(Some(match by.prepare(rhs) {
                    SqlValue::Int(rhs) => CompiledRowPredKind::ColCmpInt {
                        col,
                        aff: by.aff,
                        coll: by.coll,
                        op,
                        rhs,
                    },
                    rhs => CompiledRowPredKind::ColCmp {
                        by,
                        op,
                        rhs,
                        outer: None,
                    },
                }))
            }
            Expr::Between {
                not,
                operand,
                low,
                high,
                ..
            } => {
                let Some(col) = self.column(operand) else {
                    return Ok(None);
                };
                let (Some(low), Some(high)) = (constant(low, env), constant(high, env)) else {
                    return Ok(None);
                };
                let by = self.comparison(col)?;
                Ok(Some(match (by.prepare(low), by.prepare(high)) {
                    (SqlValue::Int(low), SqlValue::Int(high)) => {
                        CompiledRowPredKind::ColBetweenInt {
                            col,
                            aff: by.aff,
                            coll: by.coll,
                            not: *not,
                            low,
                            high,
                        }
                    }
                    (low, high) => CompiledRowPredKind::ColBetween {
                        by,
                        not: *not,
                        low,
                        high,
                    },
                }))
            }
            Expr::InList {
                not,
                operand,
                items,
                ..
            } => {
                let Some(col) = self.column(operand).filter(|_| !items.is_empty()) else {
                    return Ok(None);
                };
                let by = self.comparison(col)?;
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    let Some(v) = constant(item, env) else {
                        return Ok(None);
                    };
                    values.push(by.prepare(v));
                }
                values.retain(|v| !v.is_null());
                let has_null = values.len() < items.len();
                let sorted = values.len() > SMALL_IN_LIST
                    && (values.iter().all(|v| matches!(v, SqlValue::Int(_)))
                        || values.iter().all(SqlValue::is_text));
                if sorted {
                    super::sort_values(&mut values, by.coll);
                }
                Ok(Some(CompiledRowPredKind::ColInList {
                    by,
                    not: *not,
                    items: values,
                    has_null,
                    sorted,
                }))
            }
            Expr::IsNull { not, operand, .. } => Ok(self
                .column(operand)
                .map(|col| CompiledRowPredKind::ColIsNull { col, not: *not })),
            Expr::Like {
                op: op @ (LikeOperator::Like | LikeOperator::Glob),
                not,
                left,
                right,
                escape,
                ilike,
                ..
            } => {
                let is_glob = *op == LikeOperator::Glob;
                let (Some(col), Some(pattern)) = (self.column(left), constant(right, env)) else {
                    return Ok(None);
                };
                let escape = match escape {
                    None => None,
                    Some(e) if !is_glob => match constant(e, env) {
                        Some(v) => Some(v),
                        None => return Ok(None),
                    },
                    Some(_) => return Ok(None),
                };
                let info = if is_glob {
                    GLOB_INFO
                } else if *ilike || !env.options.case_sensitive_like {
                    LIKE_INFO
                } else {
                    LIKE_CASE_SENSITIVE_INFO
                };
                Ok(Some(CompiledRowPredKind::ColLike {
                    col,
                    not: *not,
                    pattern: Box::new(LikePattern::new(pattern, escape, info)),
                }))
            }
            Expr::InSelect {
                not,
                operand,
                select,
                ..
            } => {
                if !env.cache_subqueries {
                    return Ok(None);
                }
                let columns: Option<Vec<usize>> = match operand.as_ref() {
                    Expr::Vector { items, .. } => items.iter().map(|e| self.column(e)).collect(),
                    one => self.column(one).map(|col| vec![col]),
                };
                let Some(columns) = columns else {
                    return Ok(None);
                };
                let mut sample = EvalScope::simple(self.columns, &[]);
                sample.hidden_unqualified = Some(self.using_hidden);
                sample.source_ids = Some(self.source_ids);
                let mut scopes = self.outer.to_vec();
                scopes.push(sample);
                if !env.subqueries.is_select_uncorrelated(select, &scopes) {
                    return Ok(None);
                }
                // Defer subquery execution until the first row actually reaches this predicate
                // (so 0-row tables and short-circuited `AND` branches never evaluate runtime
                // subquery errors; compile-time schema validation is run by callers).
                let &[col] = columns.as_slice() else {
                    return Ok(Some(CompiledRowPredKind::ColsInSelect {
                        not: *not,
                        select: select.as_ref(),
                        shape: self.shape(),
                        test: Box::new(ColumnsIn::new(columns)),
                    }));
                };
                let col_aff = self.columns[col].affinity;
                let col_coll = (!self.columns[col].collation.is_empty())
                    .then(|| self.columns[col].collation.clone());
                Ok(Some(CompiledRowPredKind::ColInSelect {
                    col,
                    not: *not,
                    state: Box::new(InSelectPredState::Pending {
                        select: select.as_ref(),
                        col_aff,
                        col_coll,
                    }),
                }))
            }
            _ => Ok(None),
        }
    }
}
