//! Expressions compiled for evaluation on many rows.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;

use xdb_core::value::{
    affinity_type, arith_enc, apply_comparison_affinity, boolean_value_enc, cast_value, comparison_affinity,
    comparison_collation_name, integer_literal_value, mem_compare, real_literal_value, Collation,
    ArithOp, CompareOp,
};
use xdb_core::{Affinity, SqlValue, TextEncoding};
use xdb_parser::{BinaryOp, ColumnRef, Expr, LikeOperator, QuoteStyle, UnaryOp};

use super::{
    binary_values, eval_expr_tagged, expr_affinity, expr_collation_ref, find_column,
    is_row_value_expr, negate_match, truth_test, truth_test_value, unary_value, EvalEnv, EvalScope,
};
use crate::errors::SqlResult;
use crate::functions::{
    common_scalar, like_values, returns_json_argument, CompareInfo, FunctionContext, LikePattern,
    ScalarFn,
    GLOB_INFO, LIKE_CASE_SENSITIVE_INFO, LIKE_INFO,
};
use crate::utf8::{estimate_value_bytes, is_large, MemoryGuard};

/// An expression prepared for evaluation on many rows.
///
/// Columns, collations, affinities and functions are looked up and literals converted only once.
/// Results, errors and the steps charged are those of [`eval_expr_tagged`], which also evaluates
/// every part that has no form of its own here.
pub(crate) struct RowExpr<'ast, 'env>(Branch<'ast, 'env>);

/// Part of an expression that is evaluated as a whole or not at all.
struct Branch<'ast, 'env> {
    /// Steps to charge: one for each node, except those below an [`Node::Interpret`] or in a
    /// branch of their own.
    steps: u64,
    node: Node<'ast, 'env>,
}

enum Node<'ast, 'env> {
    /// Anything else. `depth` counts the nodes around it.
    Interpret {
        expr: Cow<'ast, Expr>,
        depth: u32,
    },
    Const(SqlValue),
    Column {
        scope: usize,
        col: usize,
    },
    /// One that [`ScopeColumn::holds_json`].
    JsonColumn {
        scope: usize,
        col: usize,
    },
    Unary(UnaryOp, Box<Self>),
    /// An operator whose operands are always both evaluated.
    Binary(BinaryOp, Box<(Self, Self)>),
    /// The same for `+`, `-`, `*`, `/` and `%`. The flag is set while there were only integers.
    Arithmetic(ArithOp, Cell<bool>, Box<(Self, Self)>),
    /// `AND`, or `OR` if `stop_at` is true.
    Logic {
        stop_at: bool,
        left: Box<Self>,
        right: Box<Branch<'ast, 'env>>,
    },
    Compare(CompareOp, Comparison<'env>, Box<(Self, Self)>),
    /// `IS TRUE` and the like, with the truth value asked for.
    TruthTest(BinaryOp, bool, Box<Self>),
    Between {
        not: bool,
        operand: Box<Self>,
        low: (Comparison<'env>, Box<Self>),
        high: (Comparison<'env>, Box<Self>),
    },
    IsNull {
        not: bool,
        operand: Box<Self>,
    },
    Cast(Affinity, Box<Self>),
    Like {
        not: bool,
        info: CompareInfo,
        /// The string and the pattern.
        operands: Box<(Self, Self)>,
        escape: Option<Box<Self>>,
    },
    /// A string and a constant pattern.
    LikeConst {
        not: bool,
        string: Box<Self>,
        pattern: Box<LikePattern>,
    },
    /// `CASE` without an operand, and `iif()`.
    Search {
        /// Conditions and results.
        whens: Vec<(Branch<'ast, 'env>, Branch<'ast, 'env>)>,
        otherwise: Option<Box<Branch<'ast, 'env>>>,
    },
    /// `CASE` with an operand.
    Match {
        operand: Box<Self>,
        whens: Vec<(Comparison<'env>, Branch<'ast, 'env>, Branch<'ast, 'env>)>,
        otherwise: Option<Box<Branch<'ast, 'env>>>,
    },
    /// `coalesce()` and `ifnull()`.
    FirstNonNull(Vec<Branch<'ast, 'env>>),
    Call(Box<Call<'ast, 'env>>),
}

struct Call<'ast, 'env> {
    name: String,
    /// Registered by the application.
    is_custom: bool,
    /// `None` to go by the name.
    function: Option<ScalarFn>,
    /// For `max()`, true, and for `min()`, false, while there were only integers.
    extreme: Cell<Option<bool>>,
    collation: Option<&'env Collation>,
    args: Vec<Node<'ast, 'env>>,
    /// Values of the arguments; those of constants stay.
    values: RefCell<Vec<SqlValue>>,
}

/// How two operands compare.
#[derive(Clone, Copy)]
struct Comparison<'env> {
    aff: Affinity,
    coll: Option<&'env Collation>,
}

impl Comparison<'_> {
    /// [`xdb_core::value::compare_op`] without taking the operands.
    #[inline]
    fn test(&self, op: CompareOp, l: &SqlValue, r: &SqlValue) -> Option<bool> {
        let is_null = |v: &SqlValue| match v {
            SqlValue::Null => true,
            SqlValue::Real(r) => r.is_nan(),
            _ => false,
        };
        if is_null(l) || is_null(r) {
            let both = is_null(l) && is_null(r);
            return match op {
                CompareOp::Is => Some(both),
                CompareOp::IsNot => Some(!both),
                _ => None,
            };
        }
        let c = if self.converts(l, r) {
            let (l, r) = apply_comparison_affinity(l.clone(), r.clone(), Some(self.aff));
            mem_compare(&l, &r, self.coll)
        } else {
            mem_compare(l, r, self.coll)
        };
        Some(match op {
            CompareOp::Eq | CompareOp::Is => c == Ordering::Equal,
            CompareOp::Ne | CompareOp::IsNot => c != Ordering::Equal,
            CompareOp::Lt => c == Ordering::Less,
            CompareOp::Le => c != Ordering::Greater,
            CompareOp::Gt => c == Ordering::Greater,
            CompareOp::Ge => c != Ordering::Less,
        })
    }

    /// Can the affinity change one of the operands?
    fn converts(&self, l: &SqlValue, r: &SqlValue) -> bool {
        let is_number = |v: &SqlValue| matches!(v, SqlValue::Int(_) | SqlValue::Real(_));
        if self.aff >= Affinity::Numeric {
            l.is_text() || r.is_text()
        } else {
            self.aff == Affinity::Text
                && (is_number(l) && r.is_text() || l.is_text() && is_number(r))
        }
    }
}

/// `None` is NULL.
fn truth(b: Option<bool>) -> SqlValue {
    b.map_or(SqlValue::Null, |b| SqlValue::Int(i64::from(b)))
}

/// A value, and whether it has the JSON subtype.
type Tagged<'r> = (Cow<'r, SqlValue>, bool);

fn plain<'r>(v: SqlValue) -> Tagged<'r> {
    (Cow::Owned(v), false)
}

/// Nesting beyond this is left to [`eval_expr_tagged`].
const MAX_COMPILED_DEPTH: u32 = 100;

struct Compiler<'c, 'e, 'ast, 'env> {
    scopes: &'c [EvalScope<'c>],
    env: &'c EvalEnv<'env>,
    /// Makes the expression of a [`Node::Interpret`].
    keep: fn(&'e Expr) -> Cow<'ast, Expr>,
}

impl<'ast, 'env> RowExpr<'ast, 'env> {
    /// `scopes` are like those the expression will be evaluated in, except for the values.
    pub(crate) fn new(expr: &'ast Expr, scopes: &[EvalScope<'_>], env: &EvalEnv<'env>) -> Self {
        Self::compile(expr, scopes, env, Cow::Borrowed)
    }

    /// Without borrowing from `expr`, which must not have subqueries: their results are cached by
    /// address.
    pub(crate) fn detached(expr: &Expr, scopes: &[EvalScope<'_>], env: &EvalEnv<'env>) -> Self {
        Self::compile(expr, scopes, env, |e| Cow::Owned(e.clone()))
    }

    fn compile<'e>(
        expr: &'e Expr,
        scopes: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
        keep: fn(&'e Expr) -> Cow<'ast, Expr>,
    ) -> Self {
        let compiler = Compiler { scopes, env, keep };
        // Aliases and results computed before may stand for any part of the expression.
        if scopes
            .iter()
            .any(|s| s.aliases.is_some() || s.precomputed.is_some())
        {
            return Self(Branch {
                steps: 0,
                node: compiler.interpret(expr, 0),
            });
        }
        Self(compiler.branch(expr, 0))
    }

    /// The value, if it does not depend on any row.
    pub(crate) fn into_constant(self) -> Option<SqlValue> {
        match self.0.node {
            Node::Const(v) => Some(v),
            _ => None,
        }
    }

    pub(crate) fn eval_tagged(
        &self,
        scopes: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<(SqlValue, bool)> {
        let (v, is_json) = self.eval_ref(scopes, env)?;
        Ok((v.into_owned(), is_json))
    }

    /// Like [`Self::eval_tagged`], without copying the value of a column.
    pub(crate) fn eval_ref<'r>(
        &'r self,
        scopes: &'r [EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<Tagged<'r>> {
        self.0.eval(scopes, env)
    }

    pub(crate) fn eval(
        &self,
        scopes: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<SqlValue> {
        self.eval_tagged(scopes, env).map(|(v, _)| v)
    }

    /// Is the value true, as in a `WHERE` clause?
    pub(crate) fn is_true(
        &self,
        scopes: &[EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<bool> {
        self.0.is_true(scopes, env)
    }
}

impl<'env> Branch<'_, 'env> {
    fn eval<'r>(
        &'r self,
        scopes: &'r [EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<Tagged<'r>> {
        if self.steps > 0 {
            env.fn_ctx.charge_steps(self.steps)?;
        }
        self.node.eval(scopes, env)
    }

    fn is_true(&self, scopes: &[EvalScope<'_>], env: &EvalEnv<'env>) -> SqlResult<bool> {
        let (v, _) = self.eval(scopes, env)?;
        Ok(boolean_value_enc(&v, false, env.options.collations.encoding()))
    }
}

impl<'env> Node<'_, 'env> {
    /// See [`super::may_be_large`].
    fn may_be_large(&self) -> bool {
        match self {
            Self::Const(_) | Self::Column { .. } | Self::JsonColumn { .. } => false,
            Self::Unary(_, operand) => operand.may_be_large(),
            Self::Arithmetic(_, _, operands) => {
                operands.0.may_be_large() || operands.1.may_be_large()
            }
            _ => true,
        }
    }

    /// The value of an operand for which the values in `held` have to wait.
    #[inline]
    fn value_after<'r, const N: usize>(
        &'r self,
        held: [&Cow<'_, SqlValue>; N],
        scopes: &'r [EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<Cow<'r, SqlValue>> {
        let is_owned = |v: &&Cow<'_, SqlValue>| matches!(v, Cow::Owned(v) if is_large(v));
        if held.iter().any(is_owned) && self.may_be_large() {
            let mut mem = MemoryGuard::new(env.fn_ctx.meter);
            for v in held.into_iter().filter(is_owned) {
                mem.reserve(estimate_value_bytes(v))?;
            }
            return self.value(scopes, env);
        }
        self.value(scopes, env)
    }

    fn value<'r>(
        &'r self,
        scopes: &'r [EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<Cow<'r, SqlValue>> {
        self.eval(scopes, env).map(|(v, _)| v)
    }

    fn eval<'r>(
        &'r self,
        scopes: &'r [EvalScope<'_>],
        env: &EvalEnv<'env>,
    ) -> SqlResult<Tagged<'r>> {
        static NULL: SqlValue = SqlValue::Null;
        Ok(match self {
            Self::Interpret { expr, depth } => {
                let outside = env.eval_depth.get();
                env.eval_depth.set(outside + depth);
                let result = eval_expr_tagged(expr, scopes, env);
                env.eval_depth.set(outside);
                let (v, is_json) = result?;
                (Cow::Owned(v), is_json)
            }
            Self::Const(v) => (Cow::Borrowed(v), false),
            Self::Column { scope, col } => {
                let v = scopes[*scope].values.get(*col).unwrap_or(&NULL);
                (Cow::Borrowed(v), false)
            }
            Self::JsonColumn { scope, col } => {
                let scope = &scopes[*scope];
                let v = scope.values.get(*col).unwrap_or(&NULL);
                (Cow::Borrowed(v), scope.is_json(*col))
            }
            Self::Unary(UnaryOp::Pos, operand) => operand.eval(scopes, env)?,
            Self::Unary(op, operand) => {
                let v = operand.value(scopes, env)?;
                plain(unary_value(*op, &v, env))
            }
            Self::Binary(op, operands) => {
                let l = operands.0.value(scopes, env)?;
                let r = operands.1.value_after([&l], scopes, env)?;
                let (v, is_json) = binary_values(*op, &l, &r, env)?;
                (Cow::Owned(v), is_json)
            }
            Self::Arithmetic(op, ints, operands) => {
                if ints.get() {
                    if let Some(i) = self.integer(scopes) {
                        return Ok(plain(SqlValue::Int(i)));
                    }
                    ints.set(false);
                }
                let l = operands.0.value(scopes, env)?;
                let r = operands.1.value_after([&l], scopes, env)?;
                plain(arith_enc(*op, &l, &r, env.options.collations.encoding()))
            }
            Self::Logic {
                stop_at,
                left,
                right,
            } => {
                let enc = env.options.collations.encoding();
                let l = left.value(scopes, env)?;
                if !l.is_null() && boolean_value_enc(&l, false, enc) == *stop_at {
                    return Ok(plain(truth(Some(*stop_at))));
                }
                let (r, _) = right.eval(scopes, env)?;
                if !r.is_null() && boolean_value_enc(&r, false, enc) == *stop_at {
                    return Ok(plain(truth(Some(*stop_at))));
                }
                plain(if l.is_null() || r.is_null() {
                    SqlValue::Null
                } else {
                    truth(Some(!stop_at))
                })
            }
            Self::Compare(op, by, operands) => {
                let l = operands.0.value(scopes, env)?;
                let r = operands.1.value_after([&l], scopes, env)?;
                plain(truth(by.test(*op, &l, &r)))
            }
            Self::TruthTest(op, want, operand) => {
                let v = operand.value(scopes, env)?;
                plain(truth_test_value(*op, &v, *want, env))
            }
            Self::Between {
                not,
                operand,
                low,
                high,
            } => {
                let v = operand.value(scopes, env)?;
                let l = low.1.value_after([&v], scopes, env)?;
                let h = high.1.value_after([&v, &l], scopes, env)?;
                let within = match (
                    low.0.test(CompareOp::Ge, &v, &l),
                    high.0.test(CompareOp::Le, &v, &h),
                ) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                };
                plain(truth(within.map(|w| w != *not)))
            }
            Self::IsNull { not, operand } => {
                let v = operand.value(scopes, env)?;
                plain(truth(Some(v.is_null() != *not)))
            }
            Self::Cast(aff, operand) => {
                let (v, is_json) = operand.eval(scopes, env)?;
                let enc = env.options.collations.encoding();
                let same = matches!(
                    (&*v, aff),
                    (SqlValue::Int(_), Affinity::Integer | Affinity::Numeric)
                        | (SqlValue::Text(_), Affinity::Text)
                );
                if same {
                    (v, is_json)
                } else {
                    let cast = cast_value(v.into_owned(), *aff, enc);
                    plain(cast.expect("a declared type is never FLEXNUM"))
                }
            }
            Self::Like {
                not,
                info,
                operands,
                escape,
            } => {
                let string = operands.0.value(scopes, env)?;
                let pattern = operands.1.value_after([&string], scopes, env)?;
                let escape = match escape {
                    Some(e) => Some(e.value(scopes, env)?),
                    None => None,
                };
                let matched =
                    like_values(&pattern, &string, escape.as_deref(), &env.fn_ctx, *info)?;
                plain(if *not {
                    negate_match(matched, env)
                } else {
                    matched
                })
            }
            Self::LikeConst {
                not,
                string,
                pattern,
            } => {
                let string = string.value(scopes, env)?;
                let matched = pattern.matches(&string, &env.fn_ctx)?;
                plain(truth(matched.map(|m| m != *not)))
            }
            Self::Search { whens, otherwise } => {
                for (when, then) in whens {
                    if when.is_true(scopes, env)? {
                        return then.eval(scopes, env);
                    }
                }
                match otherwise {
                    Some(e) => e.eval(scopes, env)?,
                    None => plain(SqlValue::Null),
                }
            }
            Self::Match {
                operand,
                whens,
                otherwise,
            } => {
                let v = operand.value(scopes, env)?;
                for (by, when, then) in whens {
                    let (w, _) = when.eval(scopes, env)?;
                    if by.test(CompareOp::Eq, &v, &w) == Some(true) {
                        return then.eval(scopes, env);
                    }
                }
                match otherwise {
                    Some(e) => e.eval(scopes, env)?,
                    None => plain(SqlValue::Null),
                }
            }
            Self::FirstNonNull(args) => {
                for arg in args {
                    let (v, is_json) = arg.eval(scopes, env)?;
                    if !v.is_null() {
                        return Ok((v, is_json));
                    }
                }
                plain(SqlValue::Null)
            }
            Self::Call(call) => {
                if call.extreme.get().is_some() {
                    if let Some(i) = self.integer(scopes) {
                        return Ok(plain(SqlValue::Int(i)));
                    }
                    call.extreme.set(None);
                }
                let (v, is_json) = call.eval(scopes, env)?;
                (Cow::Owned(v), is_json)
            }
        })
    }

    /// The value, if it can be computed with nothing but integers, which is quicker.
    fn integer(&self, scopes: &[EvalScope<'_>]) -> Option<i64> {
        match self {
            Self::Const(SqlValue::Int(i)) => Some(*i),
            Self::Column { scope, col } => match scopes[*scope].values.get(*col) {
                Some(SqlValue::Int(i)) => Some(*i),
                _ => None,
            },
            Self::Arithmetic(op, ints, operands) if ints.get() => {
                let l = operands.0.integer(scopes)?;
                let r = operands.1.integer(scopes)?;
                match op {
                    ArithOp::Add => l.checked_add(r),
                    ArithOp::Subtract => l.checked_sub(r),
                    ArithOp::Multiply => l.checked_mul(r),
                    ArithOp::Divide => l.checked_div(r),
                    ArithOp::Remainder => l.checked_rem(r),
                }
            }
            Self::Call(call) => {
                let is_max = call.extreme.get()?;
                let (first, rest) = call.args.split_first()?;
                rest.iter().try_fold(first.integer(scopes)?, |best, arg| {
                    let i = arg.integer(scopes)?;
                    Some(if is_max { best.max(i) } else { best.min(i) })
                })
            }
            _ => None,
        }
    }
}

impl<'env> Call<'_, 'env> {
    /// Does it give the same result for the same arguments throughout a statement? (`'now'` does.)
    fn is_repeatable(&self) -> bool {
        self.function.is_some()
            || (!self.is_custom
                && matches!(
                    self.name.to_ascii_lowercase().as_str(),
                    "date" | "time" | "datetime" | "julianday" | "unixepoch" | "strftime"
                        | "timediff" | "round" | "hex" | "unhex" | "char" | "unicode" | "quote"
                        | "printf" | "format" | "ltrim" | "rtrim" | "concat" | "concat_ws"
                        | "sign"
                ))
    }

    fn eval(&self, scopes: &[EvalScope<'_>], env: &EvalEnv<'env>) -> SqlResult<(SqlValue, bool)> {
        let context = |json_mask| {
            env.fn_ctx
                .with_collation_and_json_flags(self.collation, json_mask, None)
        };
        match (self.function, self.args.as_slice()) {
            (Some(ScalarFn::Two(f)), [a, b]) => {
                let a = a.value(scopes, env)?;
                let b = b.value_after([&a], scopes, env)?;
                return Ok((f(&a, &b, &context(0))?, false));
            }
            (Some(ScalarFn::TwoToJson(f)), [a, b]) => {
                let a = a.value(scopes, env)?;
                let b = b.value_after([&a], scopes, env)?;
                return f(&a, &b, &context(0));
            }
            (Some(ScalarFn::Three(f)), [a, b, c]) => {
                let a = a.value(scopes, env)?;
                let b = b.value_after([&a], scopes, env)?;
                let c = c.value_after([&a, &b], scopes, env)?;
                return Ok((f(&a, &b, &c, &context(0))?, false));
            }
            (_, [arg]) => {
                let (v, is_json) = arg.eval(scopes, env)?;
                return self.call(std::slice::from_ref(&*v), context(u64::from(is_json)), env);
            }
            _ => {}
        }
        let mut values = self.values.borrow_mut();
        let mut json_mask = 0;
        let mut large = env.large_values();
        for (i, arg) in self.args.iter().enumerate() {
            if !matches!(arg, Node::Const(_)) {
                if large.any() && arg.may_be_large() {
                    large.count_first()?;
                }
                let (v, is_json) = arg.eval(scopes, env)?;
                large.add(&v)?;
                values[i] = v.into_owned();
                json_mask |= u64::from(is_json) << i;
            }
        }
        let result = self.call(&values, context(json_mask), env);
        if large.any() {
            // Do not keep them until the next row.
            for (value, arg) in values.iter_mut().zip(&self.args) {
                if !matches!(arg, Node::Const(_)) {
                    *value = SqlValue::Null;
                }
            }
        }
        result
    }

    fn call(
        &self,
        args: &[SqlValue],
        ctx: FunctionContext<'_>,
        env: &EvalEnv<'env>,
    ) -> SqlResult<(SqlValue, bool)> {
        match self.function {
            Some(ScalarFn::Any(f)) => {
                Ok((f(args, &ctx)?, returns_json_argument(&self.name, args, &ctx)))
            }
            _ => env.options.functions.call_scalar(&self.name, args, &ctx),
        }
    }
}

impl<'e, 'ast, 'env> Compiler<'_, 'e, 'ast, 'env> {
    fn interpret(&self, expr: &'e Expr, depth: u32) -> Node<'ast, 'env> {
        Node::Interpret {
            expr: (self.keep)(expr),
            depth,
        }
    }

    fn branch(&self, expr: &'e Expr, depth: u32) -> Branch<'ast, 'env> {
        let mut steps = 0;
        let node = self.node(expr, depth, &mut steps);
        Branch { steps, node }
    }

    fn boxed(&self, expr: &'e Expr, depth: u32, steps: &mut u64) -> Box<Node<'ast, 'env>> {
        Box::new(self.node(expr, depth, steps))
    }

    fn pair(
        &self,
        left: &'e Expr,
        right: &'e Expr,
        depth: u32,
        steps: &mut u64,
    ) -> Box<(Node<'ast, 'env>, Node<'ast, 'env>)> {
        Box::new((
            self.node(left, depth, steps),
            self.node(right, depth, steps),
        ))
    }

    /// Add the steps of the node and of those always evaluated with it to `steps`.
    fn node(&self, expr: &'e Expr, depth: u32, steps: &mut u64) -> Node<'ast, 'env> {
        let mut own = 1;
        let compiled = if depth < MAX_COMPILED_DEPTH {
            self.compiled(expr, depth + 1, &mut own)
        } else {
            None
        };
        match compiled {
            Some(node) => {
                *steps += own;
                self.folded(node)
            }
            None => self.interpret(expr, depth),
        }
    }

    /// Compute an operation on constants now, unless it fails or yields JSON.
    fn folded(&self, node: Node<'ast, 'env>) -> Node<'ast, 'env> {
        let constant = |n: &Node<'_, '_>| matches!(n, Node::Const(_));
        let ready = match &node {
            Node::Unary(_, operand) | Node::Cast(_, operand) => constant(operand),
            Node::Binary(_, operands)
            | Node::Arithmetic(_, _, operands)
            | Node::Compare(_, _, operands) => {
                constant(&operands.0) && constant(&operands.1)
            }
            Node::Call(call) => call.is_repeatable() && call.args.iter().all(constant),
            _ => false,
        };
        let value = if ready {
            node.eval(&[], self.env)
                .ok()
                .filter(|(_, is_json)| !is_json)
                .map(|(v, _)| v.into_owned())
        } else {
            None
        };
        value.map_or(node, Node::Const)
    }

    /// `None` if [`eval_expr_tagged`] has to evaluate `expr`, be it to report an error. `depth` is
    /// that of the operands.
    fn compiled(&self, expr: &'e Expr, depth: u32, steps: &mut u64) -> Option<Node<'ast, 'env>> {
        Some(match expr {
            Expr::Null { .. } => Node::Const(SqlValue::Null),
            Expr::Boolean { value, .. } => Node::Const(SqlValue::Int(i64::from(*value))),
            Expr::String(s) => Node::Const(SqlValue::text(s.value.as_str())),
            Expr::Blob(b) => Node::Const(SqlValue::blob(b.value.clone())),
            Expr::Number(_) => Node::Const(number(expr, false)?),
            Expr::Variable(v) => Node::Const(self.env.params.resolve(v.index, &v.text)),
            Expr::Column(c) => self.column(c)?,
            Expr::Unary {
                op: UnaryOp::Neg,
                operand,
                ..
            } if matches!(**operand, Expr::Number(_)) => Node::Const(number(operand, true)?),
            Expr::Unary { op, operand, .. } => Node::Unary(*op, self.boxed(operand, depth, steps)),
            Expr::Binary {
                op, left, right, ..
            } => self.binary(*op, left, right, depth, steps)?,
            Expr::Between {
                not,
                operand,
                low,
                high,
                ..
            } => {
                let low_by = self.comparison(operand, low)?;
                let high_by = self.comparison(operand, high)?;
                Node::Between {
                    not: *not,
                    operand: self.boxed(operand, depth, steps),
                    low: (low_by, self.boxed(low, depth, steps)),
                    high: (high_by, self.boxed(high, depth, steps)),
                }
            }
            Expr::IsNull { not, operand, .. } => Node::IsNull {
                not: *not,
                operand: self.boxed(operand, depth, steps),
            },
            Expr::Cast {
                operand, type_name, ..
            } => {
                let decl = type_name.as_ref().map_or("", |t| t.text.as_str());
                Node::Cast(
                    affinity_type(decl.as_bytes()),
                    self.boxed(operand, depth, steps),
                )
            }
            Expr::Collate {
                operand, collation, ..
            } => {
                self.env.lookup_collation(&collation.name).ok()?;
                self.node(operand, depth, steps)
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
                let info = match op {
                    LikeOperator::Like if *ilike || !self.env.options.case_sensitive_like => {
                        LIKE_INFO
                    }
                    LikeOperator::Like => LIKE_CASE_SENSITIVE_INFO,
                    LikeOperator::Glob if escape.is_none() => GLOB_INFO,
                    _ => return None,
                };
                let string = self.boxed(left, depth, steps);
                let pattern = self.node(right, depth, steps);
                let escape = escape.as_deref().map(|e| self.node(e, depth, steps));
                match (pattern, escape) {
                    (Node::Const(pattern), None) => Node::LikeConst {
                        not: *not,
                        string,
                        pattern: Box::new(LikePattern::new(pattern, None, info)),
                    },
                    (Node::Const(pattern), Some(Node::Const(escape))) => Node::LikeConst {
                        not: *not,
                        string,
                        pattern: Box::new(LikePattern::new(pattern, Some(escape), info)),
                    },
                    (pattern, escape) => Node::Like {
                        not: *not,
                        info,
                        operands: Box::new((*string, pattern)),
                        escape: escape.map(Box::new),
                    },
                }
            }
            Expr::Case {
                operand: None,
                whens,
                else_expr,
                ..
            } => Node::Search {
                whens: whens
                    .iter()
                    .map(|w| (self.branch(&w.when, depth), self.branch(&w.then, depth)))
                    .collect(),
                otherwise: else_expr
                    .as_deref()
                    .map(|e| Box::new(self.branch(e, depth))),
            },
            Expr::Case {
                operand: Some(operand),
                whens,
                else_expr,
                ..
            } => {
                let comparisons: Option<Vec<_>> = whens
                    .iter()
                    .map(|w| self.comparison(operand, &w.when))
                    .collect();
                Node::Match {
                    operand: self.boxed(operand, depth, steps),
                    whens: comparisons?
                        .into_iter()
                        .zip(whens)
                        .map(|(by, w)| {
                            (by, self.branch(&w.when, depth), self.branch(&w.then, depth))
                        })
                        .collect(),
                    otherwise: else_expr
                        .as_deref()
                        .map(|e| Box::new(self.branch(e, depth))),
                }
            }
            Expr::Function(f) => self.function(f, depth, steps)?,
            _ => return None,
        })
    }

    fn column(&self, c: &ColumnRef) -> Option<Node<'ast, 'env>> {
        let name = c.column.name.as_str();
        for (i, scope) in self.scopes.iter().enumerate().rev() {
            if scope.no_rowid_aliases {
                return None;
            }
            let found = find_column(
                c,
                scope.columns,
                scope.hidden_unqualified.unwrap_or(&[]),
                scope.source_ids.unwrap_or(&[]),
            );
            if let Some(col) = found {
                return Some(match scope.columns[col].holds_json {
                    true => Node::JsonColumn { scope: i, col },
                    false => Node::Column { scope: i, col },
                });
            }
            // It may be ambiguous, or hidden here.
            if scope
                .columns
                .iter()
                .any(|sc| sc.name.eq_ignore_ascii_case(name))
            {
                return None;
            }
        }
        if c.table.is_some() || c.schema.is_some() {
            return None;
        }
        let v = match c.column.quote {
            QuoteStyle::None if name.eq_ignore_ascii_case("true") => SqlValue::Int(1),
            QuoteStyle::None if name.eq_ignore_ascii_case("false") => SqlValue::Int(0),
            QuoteStyle::Double if self.env.dqs => SqlValue::text(name),
            _ => return None,
        };
        Some(Node::Const(v))
    }

    fn binary(
        &self,
        op: BinaryOp,
        left: &'e Expr,
        right: &'e Expr,
        depth: u32,
        steps: &mut u64,
    ) -> Option<Node<'ast, 'env>> {
        let compare = match op {
            BinaryOp::And | BinaryOp::Or => {
                let (left, right) = if self.env.right_goes_first(left, right, self.scopes) {
                    (right, left)
                } else {
                    (left, right)
                };
                return Some(Node::Logic {
                    stop_at: op == BinaryOp::Or,
                    left: self.boxed(left, depth, steps),
                    right: Box::new(self.branch(right, depth)),
                });
            }
            BinaryOp::Eq => CompareOp::Eq,
            BinaryOp::Ne => CompareOp::Ne,
            BinaryOp::Lt => CompareOp::Lt,
            BinaryOp::Le => CompareOp::Le,
            BinaryOp::Gt => CompareOp::Gt,
            BinaryOp::Ge => CompareOp::Ge,
            BinaryOp::Is => CompareOp::Is,
            BinaryOp::IsNot => CompareOp::IsNot,
            _ => {
                let operands = self.pair(left, right, depth, steps);
                let op = match op {
                    BinaryOp::Add => ArithOp::Add,
                    BinaryOp::Sub => ArithOp::Subtract,
                    BinaryOp::Mul => ArithOp::Multiply,
                    BinaryOp::Div => ArithOp::Divide,
                    BinaryOp::Rem => ArithOp::Remainder,
                    _ => return Some(Node::Binary(op, operands)),
                };
                return Some(Node::Arithmetic(op, Cell::new(true), operands));
            }
        };
        if let Some(want) = truth_test(op, right, self.scopes) {
            return Some(Node::TruthTest(op, want, self.boxed(left, depth, steps)));
        }
        let by = self.comparison(left, right)?;
        Some(Node::Compare(
            compare,
            by,
            self.pair(left, right, depth, steps),
        ))
    }

    /// `None` for row values, and for subqueries, whose affinity is known only with their result.
    fn comparison(&self, left: &Expr, right: &Expr) -> Option<Comparison<'env>> {
        let has_affinity = |e: &Expr| {
            let mut e = e;
            while let Expr::Collate { operand, .. } = e {
                e = operand;
            }
            !matches!(e, Expr::Subquery { .. }) && !is_row_value_expr(e)
        };
        if !has_affinity(left) || !has_affinity(right) {
            return None;
        }
        let name = comparison_collation_name(
            expr_collation_ref(left, self.scopes).as_operand(),
            expr_collation_ref(right, self.scopes).as_operand(),
        );
        Some(Comparison {
            aff: comparison_affinity(
                expr_affinity(left, self.scopes),
                expr_affinity(right, self.scopes),
            ),
            coll: self.env.lookup_opt_collation(name).ok()?,
        })
    }

    fn function(
        &self,
        f: &'e xdb_parser::FunctionExpr,
        depth: u32,
        steps: &mut u64,
    ) -> Option<Node<'ast, 'env>> {
        let functions = &self.env.options.functions;
        let n = f.args.len();
        let name = f.name.name.to_ascii_lowercase();
        // `likelihood()` checks how its second argument is written.
        if f.over.is_some()
            || f.filter.is_some()
            || f.order_by.is_some()
            || n > 64
            || name == "likelihood"
            || functions.is_aggregate(&name, n, f.star)
        {
            return None;
        }
        let custom = functions.has_custom_scalar(&name, n);
        if !custom {
            match name.as_str() {
                "coalesce" if n >= 2 => {
                    let args = f.args.iter().map(|a| self.branch(a, depth));
                    return Some(Node::FirstNonNull(args.collect()));
                }
                "ifnull" if n == 2 => {
                    let args = f.args.iter().map(|a| self.branch(a, depth));
                    return Some(Node::FirstNonNull(args.collect()));
                }
                "iif" | "if" if n >= 2 => {
                    let pairs = f.args.chunks_exact(2);
                    let otherwise = pairs.remainder().first();
                    return Some(Node::Search {
                        whens: pairs
                            .map(|p| (self.branch(&p[0], depth), self.branch(&p[1], depth)))
                            .collect(),
                        otherwise: otherwise.map(|e| Box::new(self.branch(e, depth))),
                    });
                }
                "coalesce" | "ifnull" | "iif" | "if" => return None,
                _ => {}
            }
        }
        // The first explicit collation, or else the first of a column.
        let mut explicit = None;
        let mut implicit = None;
        for a in &f.args {
            let c = expr_collation_ref(a, self.scopes);
            if let Some(name) = c.name {
                let found = self.env.lookup_collation(name).ok()?;
                let first = if c.explicit {
                    &mut explicit
                } else {
                    &mut implicit
                };
                first.get_or_insert(found);
            }
        }
        let mut collation = explicit.or(implicit);
        if collation.is_none() && self.env.options.collations.encoding() != TextEncoding::Utf8 {
            collation = Some(self.env.lookup_collation("BINARY").ok()?);
        }
        let args: Vec<_> = f.args.iter().map(|a| self.node(a, depth, steps)).collect();
        let values = args
            .iter()
            .map(|a| match a {
                Node::Const(v) => v.clone(),
                _ => SqlValue::Null,
            })
            .collect();
        let extreme = match name.as_str() {
            "max" if !custom && n > 1 => Some(true),
            "min" if !custom && n > 1 => Some(false),
            _ => None,
        };
        Some(Node::Call(Box::new(Call {
            function: if custom { None } else { common_scalar(&name, n) },
            extreme: Cell::new(extreme),
            is_custom: custom,
            // As written, for errors.
            name: f.name.name.clone(),
            collation,
            args,
            values: RefCell::new(values),
        })))
    }
}

fn number(expr: &Expr, negative: bool) -> Option<SqlValue> {
    match expr {
        Expr::Number(n) if n.is_float => Some(real_literal_value(n.text.as_bytes(), negative)),
        Expr::Number(n) => integer_literal_value(n.text.as_bytes(), negative),
        _ => None,
    }
}
