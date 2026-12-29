//! Join planner for `FROM` clauses made of inner, cross, comma and left joins.
//!
//! The rows produced are exactly those of the textbook nested loop in `FROM` order, in the same
//! order. Only the work to find them changes:
//!
//! 1. Each base table is read with the best hint its own predicates allow. Tables already read
//!    then narrow the others: `u.id = p.user_id` with one surviving `u` row becomes an index
//!    lookup on `p.user_id`. A view, subquery or CTE is filtered inside, by its own predicates and
//!    by those that follow from a constant: `WHERE u.id = 5` means `v.user_id = 5` as well.
//!    Conditions on one table that cannot fail are checked while it is read.
//! 2. Tables are joined with hash tables over every available equality, whether it was written in
//!    `ON`, `USING` or `WHERE`. If one side is an expression over a single table (`b.id = a.id + 1`),
//!    its value is added to that table's rows first. Results are kept as tuples of row numbers until the end, so inner
//!    joins can run in any order and be sorted back.
//!
//! With a row cap (`LIMIT` without sorting, `EXISTS`) the first table is joined in growing batches
//! until enough rows have come out. `ORDER BY ... LIMIT` may do the same with a table that can be
//! read in that order, see [`in_order`].
//!
//! A condition that may fail, or that has a subquery, waits: joining more tables may leave fewer rows
//! to check. It waits until there would be more rows after the next table than before. Its result
//! is kept for each row of a table if it depends on only one. Should it fail, everything starts
//! again, and it is not checked before the join is complete.
//!
//! Dropping a table row early is sound because every predicate used for it rejects `NULL`: a row
//! that fails the predicate cannot reach the result, and neither can the null-extended row that a
//! `LEFT JOIN` would produce in its place.

use std::cell::{Cell, OnceCell};
use std::sync::Arc;

use super::planner::{
    coerce_seek_value, hint_rank, index_affinity_ok, rowid_equal_to, seek_list_is_cheaper,
    sort_dedup_keys, sort_dedup_values, SeekCol, SeekTarget, TaggedConj,
};
use super::hashing::{finish, hash_text, hash_value};
use super::ordered::FirstRows;
use super::pushdown::{freeze, is_comparison, is_constant, stand_in};
use super::{
    apply_numeric_affinity, collect_and_conjuncts, compare_op, comparison_affinity,
    comparison_collation_name, estimate_row_bytes, eval_expr, expr_affinity, expr_collation, is_valid_schema_name, join_flag,
    CompiledRowPred,
    resolve_direct_from_col, Affinity, BinaryOp, BuiltinCollation, Collation, CompareOp, EvalEnv,
    EvalScope, Expr, FromSource, LikeOperator, MemoryGuard, OperandCollation, OrderingTerm,
    QueryExec, Relation, RowExpr, RowOrder, ScopeColumn, SelectCore, SelectStmt,
    SqlError, SqlResult, SqlValue, TableScanHint, TextEncoding,
};
use crate::catalog::{IndexMeta, TableMeta};
use crate::column_tests::ColumnTests;
use crate::shared_str::SharedStr;
use crate::utf8::Results;
use xdb_core::value::number_to_text;
use xdb_parser::{expr_children, ColumnRef, FromTable, JoinOperator, Name};

mod in_order;
mod nested;
mod tuples;

pub(super) use in_order::rows_to_walk;
pub(super) use nested::{NestedJoin, NestedLookups};
use tuples::TupleList;

/// Tuple slot of a table that a `LEFT JOIN` null-extended.
const NULL_ROW: u32 = u32::MAX;
/// End of a hash chain.
const NIL: u32 = u32::MAX;
/// Candidate pairs below which comparing directly beats building a hash table.
const MIN_PAIRS_FOR_HASH: usize = 48;
/// How many rows of another table there must be for each row to check a subquery for, if that is to
/// be done before the other table is read.
const MIN_ROWS_SPARED_PER_CHECK: u64 = 8;
/// How many rows to expect at most for each value of several columns of an index.
const MAX_ROWS_PER_LONG_KEY: u64 = 4;
/// For how many keys to count the rows, to tell how many all of them will find.
const KEYS_TO_COUNT: usize = 3;

pub(super) struct PlannedJoin {
    pub rel: Relation,
    /// The rows, if they are not in `rel`.
    pub joined: Option<JoinedRows>,
    /// Every `WHERE` conjunct was already applied to the rows.
    pub where_enforced: bool,
}

/// The result of a join, before its rows are put together. There is at least one.
pub(super) struct JoinedRows {
    /// The rows of each leaf. They may have more values than the leaf has columns.
    leaves: Vec<Vec<Vec<SqlValue>>>,
    /// For each row of the result, the number of its row in every leaf.
    tuples: Vec<u32>,
    /// As in [`JoinScope`].
    base: Vec<usize>,
}

impl JoinedRows {
    pub(super) fn len(&self) -> usize {
        self.tuples.len() / self.leaves.len()
    }

    /// The bit for the leaf that has a column.
    pub(super) fn leaf_bit(&self, column: usize) -> u64 {
        bit(self.base[1..].partition_point(|&end| end <= column))
    }

    /// Call `f` for each row.
    pub(super) fn visit(
        self,
        exec: &QueryExec<'_>,
        f: &mut dyn FnMut(&[SqlValue]) -> SqlResult<()>,
    ) -> SqlResult<()> {
        self.each::<false>(exec, |row, _| f(row))
    }

    /// Call `f` for each row, and with the bits of the leaves whose part of it is not needed again.
    /// It may take the values from there.
    pub(super) fn visit_and_take(
        self,
        exec: &QueryExec<'_>,
        f: &mut dyn FnMut(&mut [SqlValue], u64) -> SqlResult<()>,
    ) -> SqlResult<()> {
        self.each::<true>(exec, f)
    }

    #[inline]
    fn each<const COUNTED: bool>(
        mut self,
        exec: &QueryExec<'_>,
        mut f: impl FnMut(&mut [SqlValue], u64) -> SqlResult<()>,
    ) -> SqlResult<()> {
        let n = self.leaves.len();
        let mut uses = match COUNTED {
            true => count_uses(&self.leaves, &self.tuples, 0),
            false => Vec::new(),
        };
        let mut row = vec![SqlValue::Null; self.base[n]];
        // The values of these rows are in `row`, and its `NULL`s are in their places.
        let mut inside = vec![NULL_ROW; n];
        for tuple in self.tuples.chunks_exact(n) {
            exec.charge_steps(1)?;
            let mut last = 0;
            for (leaf, (now, &r)) in inside.iter_mut().zip(tuple).enumerate() {
                if COUNTED && r != NULL_ROW {
                    let left = &mut uses[leaf][r as usize];
                    *left -= 1;
                    if *left == 0 {
                        last |= bit(leaf);
                    }
                }
                if *now == r {
                    continue;
                }
                let part = &mut row[self.base[leaf]..self.base[leaf + 1]];
                for r in [*now, r] {
                    if r != NULL_ROW {
                        part.swap_with_slice(&mut self.leaves[leaf][r as usize][..part.len()]);
                    }
                }
                *now = r;
            }
            f(&mut row, last)?;
        }
        Ok(())
    }

    pub(super) fn collect(mut self, exec: &QueryExec<'_>) -> SqlResult<Vec<Vec<SqlValue>>> {
        put_together(exec, &mut self.leaves, &self.tuples, &self.base, 0)
    }
}

/// How often each row of a leaf is in `tuples`, except for the leaves in `keep`.
fn count_uses(leaves: &[Vec<Vec<SqlValue>>], tuples: &[u32], keep: u64) -> Vec<Vec<u32>> {
    let counted = |(leaf, rows): (usize, &Vec<Vec<SqlValue>>)| match keep & bit(leaf) {
        0 => vec![0; rows.len()],
        _ => Vec::new(),
    };
    let mut uses: Vec<Vec<u32>> = leaves.iter().enumerate().map(counted).collect();
    for t in tuples.chunks_exact(leaves.len()) {
        for (leaf, &r) in t.iter().enumerate() {
            if r != NULL_ROW && keep & bit(leaf) == 0 {
                uses[leaf][r as usize] += 1;
            }
        }
    }
    uses
}

/// Build the joined rows, moving each row of a leaf into its last use, except for the leaves in
/// `keep`: their rows are left as they are.
fn put_together(
    exec: &QueryExec<'_>,
    leaves: &mut [Vec<Vec<SqlValue>>],
    tuples: &[u32],
    base: &[usize],
    keep: u64,
) -> SqlResult<Vec<Vec<SqlValue>>> {
    let n = leaves.len();
    let mut uses = count_uses(leaves, tuples, keep);
    let mut mem = exec.make_mem_guard();
    let has_meter = exec.options.meter.is_some();
    let mut out = Vec::with_capacity(tuples.len() / n);
    for t in tuples.chunks_exact(n) {
        exec.charge_steps(1)?;
        let mut row: Vec<SqlValue> = Vec::with_capacity(base[n]);
        for (leaf, &r) in t.iter().enumerate() {
            if r == NULL_ROW {
                row.resize(base[leaf + 1], SqlValue::Null);
                continue;
            }
            let r = r as usize;
            // Computed join keys come after the columns.
            let width = base[leaf + 1] - base[leaf];
            let part = &mut leaves[leaf][r];
            if keep & bit(leaf) == 0 {
                uses[leaf][r] -= 1;
                if uses[leaf][r] == 0 {
                    part.truncate(width);
                    row.append(part);
                    continue;
                }
            }
            row.extend_from_slice(&part[..width]);
        }
        if has_meter {
            mem.reserve(estimate_row_bytes(&row))?;
        }
        out.push(row);
    }
    Ok(out)
}

struct JoinPart<'q> {
    source: &'q FromSource,
    left_join: bool,
    on: Option<&'q Expr>,
    using: Option<&'q [Name]>,
}

/// Base table that can be read through an index.
struct TableLeaf<'q> {
    ft: &'q FromTable,
    tmeta: Arc<TableMeta>,
    pk: Option<IndexMeta>,
    needed: Option<Vec<usize>>,
    synth_rowid_slots: usize,
    estimated_rows: Option<u64>,
}

/// All columns of the join, laid out in `FROM` order.
struct JoinScope {
    columns: Vec<ScopeColumn>,
    star_hidden: Vec<bool>,
    using_hidden: Vec<bool>,
    source_ids: Vec<u32>,
    /// Leaf of each column, then of each computed join key.
    leaf_of: Vec<usize>,
    /// First column of each leaf, plus the total width.
    base: Vec<usize>,
    names_complete: bool,
    /// Where in a row of its leaf each computed join key is. These keys count as columns after all
    /// the others.
    computed_slots: Vec<usize>,
}

/// An expression prepared when it is evaluated the first time.
type Compiled<'q, 'e> = OnceCell<RowExpr<'q, 'e>>;

/// A join key that is an expression over one leaf.
struct ComputedKey<'q, 'e> {
    leaf: usize,
    expr: &'q Expr,
    compiled: Compiled<'q, 'e>,
    upto: usize,
    refs: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolved {
    Col(usize),
    Outer,
    Unknown,
}

/// `left = right` between columns or computed keys of two different leaves.
struct Edge<'e> {
    left: usize,
    right: usize,
    aff: Affinity,
    coll: Option<&'e Collation>,
    coll_name: String,
    /// `coll` when it is a built-in UTF-8 collation, i.e. when equal values can share a hash.
    hash_kind: Option<BuiltinCollation>,
}

/// A column of a table that has to be equal to a value of a table already read.
struct JoinedColumn<'j, 'e> {
    column: usize,
    /// Where the value is in the rows of the other table.
    slot: usize,
    edge: &'j Edge<'e>,
}

/// What a key column of an index is equal to.
enum KeyPart<'j, 'e> {
    Joined(&'j JoinedColumn<'j, 'e>),
    Constant(SqlValue),
}

struct Conj<'q, 'e> {
    /// `None` for an equality implied by `USING`.
    expr: Option<&'q Expr>,
    compiled: Compiled<'q, 'e>,
    /// Join whose `ON` / `USING` this came from; `None` for `WHERE`.
    on_of: Option<usize>,
    /// Last leaf whose columns are in scope.
    upto: usize,
    /// Leaves referenced.
    mask: u64,
    refs: Vec<usize>,
    /// Every column reference was resolved.
    resolved: bool,
    /// Cannot fail, has no side effects and contains no subquery, so it may run early.
    pure: bool,
    /// Not `pure`, but gives the same each time, so that it may run once its leaves are joined.
    waits: bool,
    /// For a condition that `waits` and refers to one leaf at most: whether each row of it passes,
    /// as far as that is known. The first is for the null-extended row.
    known: Vec<Option<bool>>,
    edge: Option<Edge<'e>>,
    done: bool,
}

/// Conditions that are checked before the join is complete, though they may fail.
#[derive(Default)]
struct Early {
    /// By number, those that did fail for a row, which may have no part in the result.
    failing: Vec<usize>,
    /// The next one.
    failed: Cell<Option<usize>>,
    /// The join stops at a `LIMIT`, and so may look at rows that the whole join leaves out.
    stops: Cell<bool>,
    /// That failed.
    joins_all: bool,
}

struct ExprFacts {
    /// Look at what subqueries refer to, instead of taking them to be not resolved.
    in_subqueries: bool,
    refs: Vec<usize>,
    resolved: bool,
    pure: bool,
    /// Only column references, literals and operators: nothing that needs separate validation.
    simple: bool,
}

impl ExprFacts {
    fn new(in_subqueries: bool) -> Self {
        Self {
            in_subqueries,
            refs: Vec::new(),
            resolved: true,
            pure: true,
            simple: true,
        }
    }
}

fn bit(leaf: usize) -> u64 {
    1u64 << leaf
}

/// Split a left-deep join into its leaves. `false` if it needs the general join code
/// (`RIGHT`/`FULL`/`NATURAL` joins, or a table-valued function reading earlier columns).
fn flatten_left_deep<'q>(source: &'q FromSource, out: &mut Vec<JoinPart<'q>>) -> bool {
    let mut cur = source;
    while let FromSource::Join {
        left,
        operator,
        right,
        on,
        using,
        ..
    } = cur
    {
        let JoinOperator { flags, .. } = *operator;
        if (flags & (join_flag::RIGHT | join_flag::NATURAL)) != 0 {
            return false;
        }
        if matches!(right.as_ref(), FromSource::Function(f) if f.args.iter().any(super::expr_has_column_ref))
        {
            return false;
        }
        out.push(JoinPart {
            source: right,
            left_join: (flags & join_flag::LEFT) != 0,
            on: on.as_deref(),
            using: using.as_deref(),
        });
        cur = left;
    }
    out.push(JoinPart {
        source: cur,
        left_join: false,
        on: None,
        using: None,
    });
    out.reverse();
    true
}

/// Built-in scalar functions that never raise for the right number of arguments.
fn is_total_function(name: &str, argc: usize) -> bool {
    match name {
        "lower" | "upper" | "length" | "typeof" | "hex" | "unicode" | "quote" | "sign"
        | "json_valid" => argc == 1,
        "trim" | "ltrim" | "rtrim" | "round" => argc == 1 || argc == 2,
        "ifnull" | "nullif" | "instr" => argc == 2,
        "iif" => argc == 3,
        "substr" | "substring" => argc == 2 || argc == 3,
        "coalesce" | "min" | "max" => argc >= 2,
        "date" | "time" | "datetime" | "julianday" | "unixepoch" => argc >= 1,
        _ => false,
    }
}

impl JoinScope {
    fn width(&self) -> usize {
        self.columns.len()
    }

    fn end_of(&self, leaf: usize) -> usize {
        self.base[leaf + 1]
    }

    /// Where the rows of its leaf hold column `i`.
    fn slot(&self, i: usize) -> usize {
        match i.checked_sub(self.width()) {
            Some(k) => self.computed_slots[k],
            None => i - self.base[self.leaf_of[i]],
        }
    }

    fn add_computed(&mut self, leaf: usize) -> usize {
        let before = self.leaf_of[self.width()..].iter().filter(|&&l| l == leaf).count();
        self.computed_slots.push(self.end_of(leaf) - self.base[leaf] + before);
        self.leaf_of.push(leaf);
        self.leaf_of.len() - 1
    }

    /// Resolve a name against leaves `0..=upto`, following the evaluator's lookup rules.
    fn resolve(&self, c: &ColumnRef, upto: usize) -> Resolved {
        if c.schema.is_some() {
            return Resolved::Unknown;
        }
        let name = c.column.name.as_str();
        let table = c.table.as_ref().map(|n| n.name.as_str());
        let mut found: Option<usize> = None;
        let mut table_seen = false;
        for (i, col) in self.columns[..self.end_of(upto)].iter().enumerate() {
            match table {
                Some(t) => {
                    if !col.table.as_deref().is_some_and(|ct| ct.eq_ignore_ascii_case(t)) {
                        continue;
                    }
                    table_seen = true;
                }
                None if self.using_hidden[i] => continue,
                None => {}
            }
            if !col.name.eq_ignore_ascii_case(name) {
                continue;
            }
            match found {
                None => found = Some(i),
                Some(prev) => match (self.columns[prev].is_rowid_alias, col.is_rowid_alias) {
                    (true, false) => found = Some(i),
                    (false, true) => {}
                    _ if self.source_ids[prev] == self.source_ids[i] => {}
                    _ => return Resolved::Unknown,
                },
            }
        }
        if let Some(i) = found {
            return Resolved::Col(i);
        }
        let is_rowid_name = ["rowid", "_rowid_", "oid"]
            .iter()
            .any(|r| name.eq_ignore_ascii_case(r));
        let known_later = self.columns[self.end_of(upto)..].iter().any(|col| {
            table.is_none_or(|t| col.table.as_deref().is_some_and(|ct| ct.eq_ignore_ascii_case(t)))
                && (table.is_some() || col.name.eq_ignore_ascii_case(name))
        });
        if !self.names_complete || table_seen || known_later || (table.is_none() && is_rowid_name) {
            return Resolved::Unknown;
        }
        Resolved::Outer
    }
}

fn walk_facts(exec: &QueryExec<'_>, scope: &JoinScope, e: &Expr, upto: usize, out: &mut ExprFacts) {
    let opaque = |out: &mut ExprFacts| {
        out.resolved = false;
        out.pure = false;
        out.simple = false;
    };
    match e {
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Null { .. }
        | Expr::Boolean { .. }
        | Expr::CurrentTime { .. }
        | Expr::Variable(_) => {}
        Expr::Column(c) => match scope.resolve(c, upto) {
            Resolved::Col(i) => {
                if !out.refs.contains(&i) {
                    out.refs.push(i);
                }
            }
            Resolved::Outer => out.simple = false,
            Resolved::Unknown => opaque(out),
        },
        Expr::Unary { operand, .. } | Expr::IsNull { operand, .. } | Expr::Cast { operand, .. } => {
            walk_facts(exec, scope, operand, upto, out);
        }
        Expr::Collate {
            operand, collation, ..
        } => {
            if BuiltinCollation::from_name(&collation.name).is_none() {
                out.pure = false;
                out.simple = false;
            }
            walk_facts(exec, scope, operand, upto, out);
        }
        Expr::Binary {
            op, left, right, ..
        } => {
            // `->` / `->>` raise on malformed JSON.
            if matches!(op, BinaryOp::Ptr | BinaryOp::Ptr2) {
                out.pure = false;
                out.simple = false;
            }
            walk_facts(exec, scope, left, upto, out);
            walk_facts(exec, scope, right, upto, out);
        }
        Expr::Like {
            op,
            left,
            right,
            escape,
            ..
        } => {
            out.simple = false;
            let name = match op {
                LikeOperator::Like => "like",
                LikeOperator::Glob => "glob",
                LikeOperator::Regexp | LikeOperator::Match => "",
            };
            if name.is_empty()
                || escape.is_some()
                || exec.options.functions.has_custom_scalar(name, 2)
            {
                out.pure = false;
            }
            walk_facts(exec, scope, left, upto, out);
            walk_facts(exec, scope, right, upto, out);
            if let Some(esc) = escape {
                walk_facts(exec, scope, esc, upto, out);
            }
        }
        Expr::Between {
            operand, low, high, ..
        } => {
            for x in [operand, low, high] {
                walk_facts(exec, scope, x, upto, out);
            }
        }
        Expr::InList { operand, items, .. } => {
            walk_facts(exec, scope, operand, upto, out);
            for x in items {
                walk_facts(exec, scope, x, upto, out);
            }
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            for x in operand.iter().chain(else_expr) {
                walk_facts(exec, scope, x, upto, out);
            }
            for w in whens {
                walk_facts(exec, scope, &w.when, upto, out);
                walk_facts(exec, scope, &w.then, upto, out);
            }
        }
        Expr::Vector { items, .. } if out.in_subqueries => {
            out.pure = false;
            out.simple = false;
            for x in items {
                walk_facts(exec, scope, x, upto, out);
            }
        }
        Expr::Subquery { select, .. } | Expr::Exists { select, .. } => {
            walk_subquery(exec, scope, select, upto, out);
        }
        Expr::InSelect {
            operand, select, ..
        } => {
            walk_facts(exec, scope, operand, upto, out);
            walk_subquery(exec, scope, select, upto, out);
        }
        Expr::InTable {
            operand,
            args: None,
            ..
        } if out.in_subqueries => {
            out.pure = false;
            out.simple = false;
            walk_facts(exec, scope, operand, upto, out);
        }
        Expr::Function(f) => {
            out.simple = false;
            let lower = f.name.name.to_ascii_lowercase();
            if f.over.is_some()
                || f.filter.is_some()
                || f.order_by.is_some()
                || f.quantifier.is_some()
                || f.star
            {
                opaque(out);
            } else if !is_total_function(&lower, f.args.len())
                || exec.options.functions.has_custom_scalar(&lower, f.args.len())
            {
                out.pure = false;
            }
            for x in &f.args {
                walk_facts(exec, scope, x, upto, out);
            }
        }
        _ => opaque(out),
    }
}

/// The columns a subquery refers to count as all those of their leaf.
fn walk_subquery(
    exec: &QueryExec<'_>,
    scope: &JoinScope,
    select: &SelectStmt,
    upto: usize,
    out: &mut ExprFacts,
) {
    out.pure = false;
    out.simple = false;
    if !out.in_subqueries {
        out.resolved = false;
        return;
    }
    let columns = |leaf: usize| scope.base[leaf]..scope.end_of(leaf);
    let leaves: Vec<_> = (0..=upto)
        .map(|leaf| EvalScope::simple(&scope.columns[columns(leaf)], &[]))
        .collect();
    let used = exec.scopes_used(select, &leaves);
    for leaf in (0..=upto).filter(|&leaf| used & bit(leaf) != 0) {
        let new = columns(leaf).filter(|i| !out.refs.contains(i)).collect::<Vec<_>>();
        out.refs.extend(new);
    }
}

/// Is `e` `NULL` whenever every column of `leaf` is? (`false` when unsure.)
fn null_with_leaf(scope: &JoinScope, e: &Expr, upto: usize, leaf: usize) -> bool {
    match e {
        Expr::Column(c) => {
            matches!(scope.resolve(c, upto), Resolved::Col(i) if scope.leaf_of[i] == leaf)
        }
        Expr::Unary { operand, .. } | Expr::Cast { operand, .. } | Expr::Collate { operand, .. } => {
            null_with_leaf(scope, operand, upto, leaf)
        }
        Expr::Binary {
            op, left, right, ..
        } => {
            !matches!(
                op,
                BinaryOp::And | BinaryOp::Or | BinaryOp::Is | BinaryOp::IsNot
            ) && (null_with_leaf(scope, left, upto, leaf)
                || null_with_leaf(scope, right, upto, leaf))
        }
        Expr::Between {
            operand, not: false, ..
        } => null_with_leaf(scope, operand, upto, leaf),
        Expr::InList { operand, items, .. } => {
            !items.is_empty() && null_with_leaf(scope, operand, upto, leaf)
        }
        Expr::Like {
            left,
            right,
            escape: None,
            op: LikeOperator::Like | LikeOperator::Glob,
            ..
        } => {
            null_with_leaf(scope, left, upto, leaf) || null_with_leaf(scope, right, upto, leaf)
        }
        _ => false,
    }
}

/// Is `e` false or `NULL` whenever every column of `leaf` is `NULL`?
fn rejects_null_row(scope: &JoinScope, e: &Expr, upto: usize, leaf: usize) -> bool {
    match e {
        Expr::IsNull {
            operand, not: true, ..
        } => null_with_leaf(scope, operand, upto, leaf),
        _ => null_with_leaf(scope, e, upto, leaf),
    }
}

/// Is a column in `e`, outside of subqueries, found among leaves `0..=all` but not in `0..=upto`?
fn mentions_later_leaf(scope: &JoinScope, e: &Expr, upto: usize, all: usize) -> bool {
    match e {
        Expr::Column(c) => {
            scope.resolve(c, upto) == Resolved::Outer
                && matches!(scope.resolve(c, all), Resolved::Col(_))
        }
        _ => expr_children(e)
            .into_iter()
            .any(|x| mentions_later_leaf(scope, x, upto, all)),
    }
}

/// Turn a `LEFT JOIN` whose unmatched rows are certain to be rejected later into an inner join,
/// which can be narrowed from both sides.
fn simplify_left_joins(scope: &JoinScope, parts: &mut [JoinPart<'_>], conjs: &[Conj<'_, '_>]) {
    loop {
        let found = (1..parts.len()).find(|&leaf| {
            parts[leaf].left_join
                && conjs.iter().any(|c| {
                    c.pure
                        && c.on_of.is_none_or(|j| j != leaf && !parts[j].left_join)
                        && c.mask & bit(leaf) != 0
                        && match (&c.edge, c.expr) {
                            (Some(_), _) => true,
                            (None, Some(e)) => rejects_null_row(scope, e, c.upto, leaf),
                            (None, None) => false,
                        }
                })
        });
        match found {
            Some(leaf) => parts[leaf].left_join = false,
            None => return,
        }
    }
}

// ───────────────────────────── hashing ─────────────────────────────

impl Edge<'_> {
    /// Hash such that any two values equal under this comparison collide. `None` for `NULL`,
    /// which equals nothing.
    fn hash(&self, h: u64, v: &SqlValue) -> Option<u64> {
        let kind = self.hash_kind.unwrap_or(BuiltinCollation::Binary);
        Some(match v {
            SqlValue::Null => return None,
            SqlValue::Int(_) | SqlValue::Real(_) if self.aff == Affinity::Text => {
                hash_text(h, number_to_text(v)?.as_bytes(), kind)
            }
            SqlValue::Text(b) => {
                if self.aff >= Affinity::Numeric {
                    if let Some(num) = apply_numeric_affinity(b, false) {
                        return Some(hash_value(h, &num, kind));
                    }
                }
                hash_value(h, v, kind)
            }
            _ => hash_value(h, v, kind),
        })
    }

    fn matches(&self, l: &SqlValue, r: &SqlValue) -> bool {
        match (l, r) {
            (SqlValue::Null, _) | (_, SqlValue::Null) => false,
            (SqlValue::Int(a), SqlValue::Int(b)) => a == b,
            (SqlValue::Text(a), SqlValue::Text(b))
                if self.aff < Affinity::Numeric
                    && self.hash_kind == Some(BuiltinCollation::Binary) =>
            {
                a == b
            }
            _ => {
                compare_op(CompareOp::Eq, l.clone(), r.clone(), Some(self.aff), self.coll)
                    == Some(true)
            }
        }
    }
}

/// Chained hash table over the rows of one leaf; chains list rows in ascending order.
struct RowHash {
    heads: Vec<u32>,
    next: Vec<u32>,
    hashes: Vec<u64>,
}

impl RowHash {
    fn build(n: usize, hash_of: impl Fn(usize) -> Option<u64>) -> Self {
        let size = (n * 2).next_power_of_two().max(16);
        let mut heads = vec![NIL; size];
        let mut next = vec![NIL; n];
        let mut hashes = vec![0u64; n];
        for i in (0..n).rev() {
            if let Some(h) = hash_of(i) {
                let slot = (h as usize) & (size - 1);
                hashes[i] = h;
                next[i] = heads[slot];
                heads[slot] = i as u32;
            }
        }
        Self {
            heads,
            next,
            hashes,
        }
    }

    fn candidates(&self, h: u64) -> impl Iterator<Item = usize> + '_ {
        let mut cur = self.heads[(h as usize) & (self.heads.len() - 1)];
        std::iter::from_fn(move || {
            while cur != NIL {
                let i = cur as usize;
                cur = self.next[i];
                if self.hashes[i] == h {
                    return Some(i);
                }
            }
            None
        })
    }
}

// ───────────────────────────── planner state ─────────────────────────────

/// Equality joining a table to earlier ones: `(conjunct, column of the table, other column)`.
type KeyCols = (usize, usize, usize);

/// Joining one more table to the tuples built so far.
struct Step {
    leaf: usize,
    left_join: bool,
    keys: Vec<KeyCols>,
    /// The subset of `keys` the hash table is built on.
    hashable: Vec<KeyCols>,
    /// Other join conditions.
    residual: Vec<usize>,
    /// Built the first time it pays off, then reused by later batches.
    table: Option<RowHash>,
    /// `WHERE` conjuncts to apply to the joined tuples.
    filters: Vec<usize>,
    /// Those that wait and can be checked from here on, except the ones in `residual`.
    waiting: Vec<usize>,
    /// Are there conditions in `residual` or `filters` that may fail, but do not wait? They must
    /// not see a row that one that waits is going to reject.
    may_fail: bool,
}

/// How to join the tables.
struct Steps {
    /// Conjuncts to apply to the rows of the first table.
    first_filters: Vec<usize>,
    /// Those that wait and need no other table.
    first_waiting: Vec<usize>,
    steps: Vec<Step>,
}

struct JoinRun<'r, 'q, 'x, 'e> {
    exec: &'r QueryExec<'x>,
    env: &'r EvalEnv<'e>,
    outer_scopes: &'r [EvalScope<'r>],
    scope: &'r JoinScope,
    parts: &'r [JoinPart<'q>],
    tables: &'r [Option<TableLeaf<'q>>],
    conjs: Vec<Conj<'q, 'e>>,
    computed: Vec<ComputedKey<'q, 'e>>,
    /// Rows of each leaf read so far.
    rows: Vec<Vec<Vec<SqlValue>>>,
    scanned: u64,
    scratch: Vec<SqlValue>,
    mem: MemoryGuard<'r>,
    /// Counts the rows of the tables until the join is done.
    inputs: Results<'r>,
    early: Option<&'r Early>,
    /// Set if rows with equal `ORDER BY` keys have to come in another order than `FROM` order.
    ties: Option<in_order::TieOrder>,
}

impl<'r, 'q, 'e> JoinRun<'r, 'q, '_, 'e> {
    fn leaf_count(&self) -> usize {
        self.parts.len()
    }

    /// Rejecting this conjunct rejects the row, whatever it was joined with.
    fn is_filter(&self, c: &Conj<'_, '_>) -> bool {
        c.on_of.is_none_or(|j| !self.parts[j].left_join)
    }

    /// May rows of `leaf` that fail `c` be dropped before joining, for a `c` that rejects `NULL`?
    fn may_narrow(&self, c: &Conj<'_, '_>, leaf: usize) -> bool {
        self.is_filter(c) || c.on_of == Some(leaf)
    }

    fn eval_conj(&mut self, ci: usize, tuple: &[u32]) -> SqlResult<bool> {
        if !self.conjs[ci].waits {
            return self.eval_conj_now(ci, tuple);
        }
        let mask = self.conjs[ci].mask;
        let place = match mask.count_ones() {
            0 => Some(0),
            1 => {
                let row = tuple[mask.trailing_zeros() as usize];
                Some(if row == NULL_ROW { 0 } else { row as usize + 1 })
            }
            _ => None,
        };
        if let Some(Some(passes)) = place.and_then(|p| self.conjs[ci].known.get(p)) {
            return Ok(*passes);
        }
        let result = self.eval_conj_now(ci, tuple);
        if let (Err(e), Some(early)) = (&result, self.early) {
            let is_limit = matches!(e, SqlError::ResourceLimit(_));
            early.failed.set((!is_limit).then_some(ci));
        }
        let passes = result?;
        if let Some(p) = place {
            let known = &mut self.conjs[ci].known;
            if known.len() <= p {
                known.resize(p + 1, None);
            }
            known[p] = Some(passes);
        }
        Ok(passes)
    }

    fn eval_conj_now(&mut self, ci: usize, tuple: &[u32]) -> SqlResult<bool> {
        let c = &self.conjs[ci];
        let Some(expr) = c.expr else {
            return Ok(true);
        };
        let refs = c.resolved.then_some(c.refs.as_slice());
        let v = eval_on_tuple(
            self.env,
            self.outer_scopes,
            self.scope,
            &self.rows,
            &mut self.scratch,
            (expr, &c.compiled),
            refs,
            c.upto,
            tuple,
        )?;
        Ok(xdb_core::value::boolean_value_enc(
            &v,
            false,
            self.exec.options.collations.encoding(),
        ))
    }

    /// Append the computed join keys of `leaf` to its rows.
    fn compute_keys(&mut self, leaf: usize) -> SqlResult<()> {
        let mut tuple = vec![NULL_ROW; self.leaf_count()];
        for key in self.computed.iter().filter(|k| k.leaf == leaf) {
            self.exec.charge_steps(self.rows[leaf].len() as u64)?;
            let mut bytes = 0;
            for r in 0..self.rows[leaf].len() {
                tuple[leaf] = r as u32;
                let v = eval_on_tuple(
                    self.env,
                    self.outer_scopes,
                    self.scope,
                    &self.rows,
                    &mut self.scratch,
                    (key.expr, &key.compiled),
                    Some(&key.refs),
                    key.upto,
                    &tuple,
                )?;
                bytes += estimate_row_bytes(std::slice::from_ref(&v));
                self.rows[leaf][r].push(v);
            }
            self.mem.reserve(bytes)?;
        }
        Ok(())
    }

    fn value(&self, tuple: &[u32], col: usize) -> &SqlValue {
        let leaf = self.scope.leaf_of[col];
        match tuple[leaf] {
            NULL_ROW => &SqlValue::Null,
            r => &self.rows[leaf][r as usize][self.scope.slot(col)],
        }
    }

    // ── reading the tables ──

    /// Best hint for `leaf` from predicates comparing its columns with constants.
    fn constant_hint(&self, leaf: usize) -> TableScanHint {
        self.with_seek_target(leaf, |target, conjs| match conjs {
            [] => TableScanHint::FullScan,
            _ => self
                .exec
                .best_scan_hint(target, conjs, self.outer_scopes, self.env),
        })
        .unwrap_or(TableScanHint::FullScan)
    }

    /// Call `f` with the table of `leaf` and the predicates its rows have to pass, without those
    /// implied by `USING`. `None` if it is no table that can be read through an index.
    fn with_seek_target<T>(
        &self,
        leaf: usize,
        f: impl FnOnce(&SeekTarget<'_>, &[TaggedConj<'q>]) -> T,
    ) -> Option<T> {
        let t = self.tables[leaf].as_ref().filter(|t| !t.ft.not_indexed)?;
        let tagged: Vec<TaggedConj<'q>> = self
            .conjs
            .iter()
            .filter(|c| self.may_narrow(c, leaf))
            .filter_map(|c| c.expr.map(|e| (e, c.upto)))
            .collect();
        let base = self.scope.base[leaf];
        let col = |c: &ColumnRef, upto: usize| match self.scope.resolve(c, upto) {
            Resolved::Col(i) if self.scope.leaf_of[i] == leaf => {
                Some(if i - base < t.tmeta.columns.len() {
                    SeekCol::Column(i - base)
                } else {
                    SeekCol::Rowid
                })
            }
            _ => None,
        };
        let outer =
            |c: &ColumnRef, upto: usize| self.scope.resolve(c, upto) == Resolved::Outer;
        let mut all_scopes = self.outer_scopes.to_vec();
        let mut local = EvalScope::simple(&self.scope.columns, &[]);
        local.hidden_unqualified = Some(&self.scope.using_hidden);
        local.source_ids = Some(&self.scope.source_ids);
        all_scopes.push(local);
        let target = SeekTarget {
            tmeta: &t.tmeta,
            pk: t.pk.as_ref(),
            col: &col,
            outer: &outer,
            all_scopes: &|| &all_scopes,
            estimated_rows: t.estimated_rows,
        };
        Some(f(&target, &tagged))
    }

    /// The rows of `leaf` that can match those of a table already read, if they are few enough to
    /// look up: `leaf.column IN (values the joined column takes)`, or the same with several columns
    /// of an index. Returns the hint and its number of seeks.
    fn narrowing_hint(&self, leaf: usize) -> Option<(TableScanHint, usize)> {
        let t = self.tables[leaf].as_ref()?;
        if t.ft.not_indexed {
            return None;
        }
        let limit = t.estimated_rows.map_or(1024, |e| e.min(1 << 20) as usize);
        let mut best: Option<(TableScanHint, usize)> = None;
        let mut offer = |hint: TableScanHint, n: usize, found: usize| {
            // Each row found takes a lookup of its own, about as slow as the seek.
            let is_cheap = seek_list_is_cheaper(n, t.estimated_rows)
                && (n <= 1
                    || seek_list_is_cheaper(found, t.estimated_rows)
                        && self
                            .rows_of_some_keys(t, &hint)
                            .is_none_or(|rows| seek_list_is_cheaper(rows, t.estimated_rows)));
            if is_cheap && best.as_ref().is_none_or(|(_, prev)| n < *prev) {
                best = Some((hint, n));
            }
            is_cheap
        };
        for from in 0..self.leaf_count() {
            let source = &self.rows[from];
            if self.scanned & bit(from) == 0 || source.len() > limit.saturating_mul(4) {
                continue;
            }
            let joined = self.joined_columns(leaf, from);
            for j in &joined {
                let is_rowid = t.tmeta.has_rowid
                    && (j.column >= t.tmeta.columns.len()
                        || t.tmeta.ipk_column == Some(j.column));
                if is_rowid {
                    let values = source.iter().map(|r| &r[j.slot]);
                    let mut ids: Vec<i64> = values.filter_map(rowid_equal_to).collect();
                    ids.sort_unstable();
                    ids.dedup();
                    let n = ids.len();
                    offer(TableScanHint::RowidIn { values: ids }, n, n);
                }
            }
            for (idx, parts) in self.key_lookups(leaf, &joined) {
                if parts.len() > 1 {
                    if let Some(keys) = self.distinct_keys(idx, &parts, source) {
                        let n = keys.len();
                        let index_name = idx.name.clone();
                        let hint = TableScanHint::IndexInKeys { index_name, keys };
                        let per_key = self.rows_per_key(leaf, from, idx, parts.len());
                        if offer(hint, n, n.saturating_mul(per_key)) {
                            continue;
                        }
                    }
                }
                let KeyPart::Joined(j) = &parts[0] else {
                    continue;
                };
                let mut vals: Vec<SqlValue> = source
                    .iter()
                    .map(|r| &r[j.slot])
                    .filter(|v| !v.is_null())
                    .map(|v| coerce_seek_value(v.clone(), j.edge.aff))
                    .collect();
                sort_dedup_values(&mut vals, j.edge.coll);
                let n = vals.len();
                let per_value = self.rows_per_key(leaf, from, idx, 1);
                let hint = TableScanHint::IndexIn {
                    index_name: idx.name.clone(),
                    values: vals,
                };
                offer(hint, n, n.saturating_mul(per_value));
            }
        }
        best
    }

    /// How many rows several keys of an index will find, going by a few of them. `None` if storage
    /// cannot tell.
    fn rows_of_some_keys(&self, t: &TableLeaf<'q>, hint: &TableScanHint) -> Option<usize> {
        let (index_name, n) = match hint {
            TableScanHint::IndexIn { index_name, values } => (index_name, values.len()),
            TableScanHint::IndexInKeys { index_name, keys } => (index_name, keys.len()),
            _ => return None,
        };
        let exec = self.exec;
        let schema = t.ft.schema.as_ref().map(|s| s.name.as_str());
        let mut rows = 0;
        for i in 1..=KEYS_TO_COUNT {
            let at = n * i / (KEYS_TO_COUNT + 1);
            let values = match hint {
                TableScanHint::IndexIn { values, .. } => vec![values[at].clone()],
                TableScanHint::IndexInKeys { keys, .. } => keys[at].clone(),
                _ => return None,
            };
            let one = TableScanHint::IndexEq {
                index_name: index_name.clone(),
                values,
            };
            let meter = exec.options.meter.as_deref();
            let counted = exec.catalog.count_hinted_rows(schema, &t.ft.name.name, &one, meter);
            rows += counted.ok()??;
        }
        Some((rows as usize).saturating_mul(n) / KEYS_TO_COUNT)
    }

    /// The columns of `leaf` that have to be equal to columns or computed keys of `from`.
    fn joined_columns(&self, leaf: usize, from: usize) -> Vec<JoinedColumn<'_, 'e>> {
        let conjs = self.conjs.iter().filter(|c| self.may_narrow(c, leaf));
        let sides = conjs.filter_map(|c| c.edge.as_ref()).filter_map(|edge| {
            let leaf_of = &self.scope.leaf_of;
            if leaf_of[edge.left] == leaf && leaf_of[edge.right] == from {
                Some((edge, edge.left, edge.right))
            } else if leaf_of[edge.right] == leaf && leaf_of[edge.left] == from {
                Some((edge, edge.right, edge.left))
            } else {
                None
            }
        });
        sides
            .filter(|&(_, here, _)| here < self.scope.width())
            .map(|(edge, here, there)| JoinedColumn {
                column: here - self.scope.base[leaf],
                slot: self.scope.slot(there),
                edge,
            })
            .collect()
    }

    /// The indexes to look up joined rows in, one for each column they start with: the one of which
    /// most key columns are known, and what these are equal to. At least one of them is joined.
    fn key_lookups<'j>(
        &self,
        leaf: usize,
        joined: &'j [JoinedColumn<'j, 'e>],
    ) -> Vec<(&IndexMeta, Vec<KeyPart<'j, 'e>>)> {
        let Some(t) = self.tables[leaf].as_ref().filter(|_| !joined.is_empty()) else {
            return Vec::new();
        };
        let mut found: Vec<(&IndexMeta, Vec<KeyPart<'j, 'e>>)> = Vec::new();
        self.with_seek_target(leaf, |target, conjs| {
            let constants = std::cell::OnceCell::new();
            for idx in t.pk.iter().chain(&t.tmeta.indexes).filter(|ix| !ix.partial) {
                let part = |kpos: usize| {
                    let column = idx.key_columns[kpos]?;
                    let of_table = joined.iter().find(|j| {
                        j.column == column
                            && index_affinity_ok(j.edge.aff, t.tmeta.columns[column].affinity)
                            && idx.key_collations[kpos].eq_ignore_ascii_case(&j.edge.coll_name)
                    });
                    if let Some(j) = of_table {
                        return Some(KeyPart::Joined(j));
                    }
                    let constants = constants.get_or_init(|| {
                        self.exec
                            .constants(target, conjs, self.outer_scopes, self.env)
                    });
                    target
                        .constant_key(constants, idx, kpos)
                        .map(KeyPart::Constant)
                };
                let parts: Vec<_> = (0..idx.key_columns.len()).map_while(part).collect();
                if !parts.iter().any(|p| matches!(p, KeyPart::Joined(_))) {
                    continue;
                }
                let rank = |ix: &IndexMeta, known: usize| {
                    let is_unique = ix.unique && known == ix.key_columns.len();
                    (is_unique, known, std::cmp::Reverse(ix.key_columns.len()))
                };
                let same_start = found
                    .iter_mut()
                    .find(|(other, _)| other.key_columns[0] == idx.key_columns[0]);
                match same_start {
                    None => found.push((idx, parts)),
                    Some(other) => {
                        if rank(idx, parts.len()) > rank(other.0, other.1.len()) {
                            *other = (idx, parts);
                        }
                    }
                }
            }
        });
        found
    }

    /// The keys to look up for the rows of `source`, each once.
    fn distinct_keys(
        &self,
        idx: &IndexMeta,
        parts: &[KeyPart<'_, 'e>],
        source: &[Vec<SqlValue>],
    ) -> Option<Vec<Vec<SqlValue>>> {
        let names = &idx.key_collations[..parts.len()];
        let collations: Vec<Option<&Collation>> = names
            .iter()
            .map(|name| self.env.lookup_opt_collation(Some(name)).ok())
            .collect::<Option<_>>()?;
        let key_of = |row: &Vec<SqlValue>| -> Option<Vec<SqlValue>> {
            let value = |part: &KeyPart<'_, 'e>| match part {
                KeyPart::Constant(v) => Some(v.clone()),
                KeyPart::Joined(j) => Some(&row[j.slot])
                    .filter(|v| !v.is_null())
                    .map(|v| coerce_seek_value(v.clone(), j.edge.aff)),
            };
            parts.iter().map(value).collect()
        };
        let mut keys: Vec<Vec<SqlValue>> = source.iter().filter_map(key_of).collect();
        sort_dedup_keys(&mut keys, &collations);
        Some(keys)
    }

    /// How many rows of `leaf` to expect for each value of the first `known` columns of an index
    /// that are joined to table `from`: the usual foreign key has one value for each row there, and
    /// several columns together are seldom shared by many rows.
    fn rows_per_key(&self, leaf: usize, from: usize, index: &IndexMeta, known: usize) -> usize {
        let rows = |l: usize| self.tables[l].as_ref().and_then(|t| t.estimated_rows);
        let most = match known {
            1 => 1 << 20,
            _ => MAX_ROWS_PER_LONG_KEY,
        };
        match (rows(leaf), rows(from)) {
            _ if index.unique && index.key_columns.len() == known => 1,
            (Some(here), Some(there)) => (here / there.max(1)).clamp(1, most) as usize,
            _ => 1,
        }
    }

    /// Is it cheaper to read all of `small`, and to look up its rows in `large`, than to read all
    /// of `large`?
    fn is_better_start(&self, small: usize, large: usize) -> bool {
        let rows = |l: usize| self.tables[l].as_ref().and_then(|t| t.estimated_rows);
        let (Some(t), Some(n), Some(all)) = (&self.tables[large], rows(small), rows(large)) else {
            return false;
        };
        if t.ft.not_indexed {
            return false;
        }
        let joined = self.joined_columns(large, small);
        let is_rowid = |j: &JoinedColumn<'_, '_>| {
            t.tmeta.has_rowid
                && (j.column >= t.tmeta.columns.len() || t.tmeta.ipk_column == Some(j.column))
        };
        let lookups = self.key_lookups(large, &joined);
        let per_key = lookups
            .iter()
            .map(|(idx, parts)| self.rows_per_key(large, small, idx, parts.len()))
            .chain(joined.iter().any(is_rowid).then_some(1))
            .min();
        per_key.is_some_and(|found| {
            let seeks = n.saturating_mul(1 + found as u64);
            seek_list_is_cheaper(usize::try_from(seeks).unwrap_or(usize::MAX), Some(all))
        })
    }

    fn read_leaf(&mut self, leaf: usize, hint: &TableScanHint) -> SqlResult<()> {
        let prefilters = self.claim_prefilters(leaf);
        self.fetch_leaf(leaf, hint, &prefilters)?;
        if self.may_narrow_others(leaf) {
            let ready: Vec<usize> = (0..self.conjs.len())
                .filter(|&ci| {
                    let c = &self.conjs[ci];
                    c.waits && !c.done && c.mask == bit(leaf) && self.is_filter(c)
                })
                .collect();
            for &ci in &ready {
                self.conjs[ci].done = true;
            }
            self.prefilter(leaf, &ready)?;
            self.forget_rows(leaf);
        }
        Ok(())
    }

    /// Is there a much larger table to read, of which fewer rows are needed if `leaf` has fewer?
    fn may_narrow_others(&self, leaf: usize) -> bool {
        let rows = self.rows[leaf].len() as u64;
        rows > 0
            && !self.parts[leaf].left_join
            && self.conjs.iter().any(|c| {
                let other = c.mask & !bit(leaf);
                c.edge.is_some()
                    && c.mask & bit(leaf) != 0
                    && other.count_ones() == 1
                    && other & self.scanned == 0
                    && {
                        let other = other.trailing_zeros() as usize;
                        let table = self.tables[other].as_ref();
                        self.may_narrow(c, other)
                            && (table.and_then(|t| t.estimated_rows))
                                .is_some_and(|n| n / MIN_ROWS_SPARED_PER_CHECK >= rows)
                    }
            })
    }

    /// The rows of `leaf` are others now.
    fn forget_rows(&mut self, leaf: usize) {
        for c in &mut self.conjs {
            if c.mask == bit(leaf) {
                c.known.clear();
            }
        }
    }

    fn fetch_leaf(
        &mut self,
        leaf: usize,
        hint: &TableScanHint,
        prefilters: &[usize],
    ) -> SqlResult<()> {
        let mut prefilters = prefilters;
        if let Some(t) = &self.tables[leaf] {
            self.rows[leaf] = match self.scan_accepted(leaf, t, hint, prefilters)? {
                Some(rows) => {
                    prefilters = &[];
                    rows
                }
                None => self.exec.scan_table_rows(
                    t.ft,
                    hint,
                    t.needed.as_deref(),
                    t.synth_rowid_slots,
                    true,
                )?,
            };
        }
        self.scanned |= bit(leaf);
        self.forget_rows(leaf);
        self.prefilter(leaf, prefilters)?;
        self.compute_keys(leaf)
    }

    /// Read a table in its order and take only the rows that pass the given predicates, none of
    /// which can fail. `None`, having read nothing, if they have to be checked on rows that are
    /// complete.
    fn scan_accepted(
        &self,
        leaf: usize,
        t: &TableLeaf<'q>,
        hint: &TableScanHint,
        conjs: &[usize],
    ) -> SqlResult<Option<Vec<Vec<SqlValue>>>> {
        let in_table_order =
            matches!(hint, TableScanHint::FullScan | TableScanHint::RowidRange { .. });
        if conjs.is_empty() || !in_table_order {
            return Ok(None);
        }
        let width = t.tmeta.columns.len();
        let base = self.scope.base[leaf];
        let columns = base..base + width;
        let mut tests = ColumnTests::default();
        let mut filters = Vec::with_capacity(conjs.len());
        for &ci in conjs {
            let c = &self.conjs[ci];
            let Some(expr) = c.expr.filter(|_| c.resolved) else {
                return Ok(None);
            };
            if !c.refs.iter().all(|i| columns.contains(i)) {
                return Ok(None);
            }
            let compiled = CompiledRowPred::try_compile_within(
                expr,
                &self.scope.columns[columns.clone()],
                &self.scope.using_hidden[columns.clone()],
                &self.scope.source_ids[columns.clone()],
                self.outer_scopes,
                self.env,
            );
            let Ok(Some(filter)) = compiled else {
                return Ok(None);
            };
            filter.add_column_tests(width, &mut tests);
            filters.push(filter);
        }
        let meter = self.exec.options.meter.as_deref();
        let mut mem = MemoryGuard::new(meter);
        let mut rows = Vec::new();
        self.exec.catalog.visit_table_where(
            t.ft.schema.as_ref().map(|n| n.name.as_str()),
            &t.ft.name.name,
            hint,
            &tests.into_tests(),
            t.needed.as_deref(),
            meter,
            &mut |rowid, values| {
                for filter in &mut filters {
                    self.exec.charge_steps(1)?;
                    if !filter.eval_correlated(values, self.outer_scopes, self.env)? {
                        return Ok(true);
                    }
                }
                let mut row = Vec::with_capacity(width + t.synth_rowid_slots);
                row.extend_from_slice(values);
                if t.synth_rowid_slots > 0 {
                    let rowid = rowid.map_or(SqlValue::Null, SqlValue::Int);
                    row.extend(std::iter::repeat_n(rowid, t.synth_rowid_slots));
                }
                if meter.is_some() {
                    mem.reserve(estimate_row_bytes(&row))?;
                }
                rows.push(row);
                Ok(true)
            },
        )?;
        Ok(Some(rows))
    }

    /// Claim the predicates that involve `leaf` alone.
    fn claim_prefilters(&mut self, leaf: usize) -> Vec<usize> {
        let null_extended = self.parts[leaf].left_join;
        let ready: Vec<usize> = (0..self.conjs.len())
            .filter(|&ci| {
                let c = &self.conjs[ci];
                let own_on = c.on_of == Some(leaf) && null_extended;
                !c.done
                    && c.pure
                    && c.edge.is_none()
                    && c.mask == bit(leaf)
                    && (own_on || (self.is_filter(c) && !null_extended))
            })
            .collect();
        for &ci in &ready {
            self.conjs[ci].done = true;
        }
        ready
    }

    /// Keep the rows of `leaf` that pass the given predicates.
    fn prefilter(&mut self, leaf: usize, conjs: &[usize]) -> SqlResult<()> {
        if self.rows[leaf].len() >= NULL_ROW as usize {
            return Err(SqlError::runtime("too many rows in join"));
        }
        let mut tuple = vec![NULL_ROW; self.leaf_count()];
        for &ci in conjs {
            let mut keep = Vec::with_capacity(self.rows[leaf].len());
            for r in 0..self.rows[leaf].len() {
                self.exec.charge_steps(1)?;
                tuple[leaf] = r as u32;
                keep.push(self.eval_conj(ci, &tuple)?);
            }
            let mut flags = keep.into_iter();
            self.rows[leaf].retain(|_| flags.next().unwrap_or(true));
        }
        Ok(())
    }

    fn has_prefilter(&self, leaf: usize) -> bool {
        self.conjs.iter().any(|c| {
            c.pure && c.mask == bit(leaf) && self.may_narrow(c, leaf) && c.edge.is_none()
        })
    }

    /// Read every table, most selective first, so that each can narrow the ones after it.
    fn read_all(&mut self) -> SqlResult<()> {
        let n = self.leaf_count();
        let mut hints: Vec<TableScanHint> = (0..n).map(|l| self.constant_hint(l)).collect();
        for l in 0..n {
            if self.tables[l].is_none() && self.scanned & bit(l) == 0 {
                self.read_leaf(l, &TableScanHint::FullScan)?;
            }
        }
        // With several tables to start with, one that many rows are found in can wait: the others may
        // narrow it down further.
        let mut may_wait = 0u64;
        if hints.iter().filter(|h| hint_rank(h) == 0).count() > 1 {
            for (l, hint) in hints.iter().enumerate() {
                if hint_rank(hint) == 0 && self.scanned & bit(l) == 0 && !self.finds_few(l, hint)? {
                    may_wait |= bit(l);
                }
            }
        }
        loop {
            let pending: Vec<usize> = (0..n).filter(|&l| self.scanned & bit(l) == 0).collect();
            if pending.is_empty() {
                return Ok(());
            }
            let rank = |l: usize| match hint_rank(&hints[l]) {
                0 if may_wait & bit(l) != 0 => 1,
                rank => rank,
            };
            let of_rank = |r: u8| pending.iter().copied().find(|&l| rank(l) == r);
            let (leaf, hint) = if let Some(l) = of_rank(0) {
                (l, std::mem::take(&mut hints[l]))
            } else if let Some((l, h, _)) = pending
                .iter()
                .filter_map(|&l| self.narrowing_hint(l).map(|(h, seeks)| (l, h, seeks)))
                .filter(|&(l, _, seeks)| may_wait & bit(l) == 0 || seeks <= in_order::FEW_ROWS)
                .min_by_key(|&(l, _, seeks)| (seeks, l))
            {
                (l, h)
            } else if let Some(l) = of_rank(1) {
                (l, std::mem::take(&mut hints[l]))
            } else {
                let est = |l: usize| {
                    self.tables[l]
                        .as_ref()
                        .and_then(|t| t.estimated_rows)
                        .unwrap_or(u64::MAX)
                };
                let filtered = pending
                    .iter()
                    .copied()
                    .min_by_key(|&l| (!self.has_prefilter(l), est(l), l))
                    .expect("pending is not empty");
                let small = pending.iter().copied().min_by_key(|&l| (est(l), l));
                let start = small.filter(|&l| l != filtered && self.is_better_start(l, filtered));
                (start.unwrap_or(filtered), TableScanHint::FullScan)
            };
            self.read_leaf(leaf, &hint)?;
            self.inputs.add_rows(&self.rows[leaf])?;
        }
    }

    // ── joining ──

    /// Join order: `FROM` order after `first`, except that a chain of inner joins skips ahead to a
    /// table it has an equality with rather than forming a cross product.
    fn join_order(&self, first: usize) -> Vec<usize> {
        let n = self.leaf_count();
        let mut order = vec![first];
        if self.parts.iter().any(|p| p.left_join) {
            order.extend((0..n).filter(|&l| l != first));
            return order;
        }
        let mut joined = bit(first);
        while order.len() < n {
            let connected = |l: usize| {
                self.conjs.iter().any(|c| {
                    c.edge.is_some() && c.mask & bit(l) != 0 && (c.mask & !bit(l)) & !joined == 0
                })
            };
            let free = || (0..n).filter(|&l| joined & bit(l) == 0);
            let next = free()
                .find(|&l| connected(l))
                .or_else(|| free().min_by_key(|&l| (self.rows[l].len() > 1, l)))
                .expect("a leaf remains");
            order.push(next);
            joined |= bit(next);
        }
        order
    }

    /// Conjuncts to check while joining `leaf` to the leaves in `joined`.
    fn conjs_for_step(&self, leaf: usize, joined: u64) -> Vec<usize> {
        let avail = joined | bit(leaf);
        let left_join = self.parts[leaf].left_join;
        (0..self.conjs.len())
            .filter(|&ci| {
                let c = &self.conjs[ci];
                if c.done || c.mask & !avail != 0 {
                    return false;
                }
                if left_join {
                    c.on_of == Some(leaf)
                } else {
                    self.is_filter(c) && !c.waits && (c.on_of.is_some() || c.pure)
                }
            })
            .collect()
    }

    /// Claim the `WHERE` conjuncts that become checkable once `joined` is complete, and those from
    /// the `ON` of an earlier inner join that had to wait for a table joined later.
    fn claim_filters(&mut self, joined: u64) -> Vec<usize> {
        let ready: Vec<usize> = (0..self.conjs.len())
            .filter(|&ci| {
                let c = &self.conjs[ci];
                let waited = |j| joined & bit(j) != 0 && self.is_filter(c);
                !c.done && !c.waits && c.mask & !joined == 0 && c.on_of.map_or(c.pure, waited)
            })
            .collect();
        for &ci in &ready {
            self.conjs[ci].done = true;
        }
        ready
    }

    /// Claim the conditions that wait for some of the leaves in `joined`, but no other.
    fn claim_waiting(&mut self, joined: u64) -> Vec<usize> {
        let ready: Vec<usize> = (0..self.conjs.len())
            .filter(|&ci| {
                let c = &self.conjs[ci];
                c.waits && !c.done && c.mask & !joined == 0 && self.is_filter(c)
            })
            .collect();
        for &ci in &ready {
            self.conjs[ci].done = true;
        }
        ready
    }

    /// Assign every conjunct to the earliest step that can check it.
    fn plan_steps(&mut self, order: &[usize]) -> Steps {
        let mut joined = bit(order[0]);
        let first_filters = self.claim_filters(joined);
        let first_waiting = self.claim_waiting(joined);
        let mut steps = Vec::with_capacity(order.len() - 1);
        for &leaf in &order[1..] {
            let mut keys = Vec::new();
            let mut residual = Vec::new();
            for ci in self.conjs_for_step(leaf, joined) {
                match &self.conjs[ci].edge {
                    Some(e) if self.scope.leaf_of[e.left] == leaf => {
                        keys.push((ci, e.left, e.right));
                    }
                    Some(e) if self.scope.leaf_of[e.right] == leaf => {
                        keys.push((ci, e.right, e.left));
                    }
                    _ => residual.push(ci),
                }
                self.conjs[ci].done = true;
            }
            joined |= bit(leaf);
            let left_join = self.parts[leaf].left_join;
            let filters = self.claim_filters(joined);
            let may_fail = |ci: &usize| !self.conjs[*ci].pure && !self.conjs[*ci].waits;
            let (last, mut residual): (Vec<_>, Vec<_>) = residual.into_iter().partition(may_fail);
            let now = !last.is_empty();
            let may_fail = now || filters.iter().any(may_fail);
            // Every row of the table is going to be in some tuple if there is no key.
            let (is_last, is_product) = (steps.len() + 2 == order.len(), keys.is_empty());
            let (own, waiting) = self.claim_waiting(joined).into_iter().partition(|&ci| {
                let is_of_leaf = self.conjs[ci].mask == bit(leaf);
                !left_join && (now || is_last || (is_product && is_of_leaf))
            });
            residual.extend::<Vec<_>>(own);
            residual.extend(last);
            steps.push(Step {
                leaf,
                left_join,
                hashable: self.hashable_keys(&keys),
                keys,
                residual,
                table: None,
                filters,
                waiting,
                may_fail,
            });
        }
        Steps {
            first_filters,
            first_waiting,
            steps,
        }
    }

    fn hashable_keys(&self, keys: &[KeyCols]) -> Vec<KeyCols> {
        keys.iter()
            .copied()
            .filter(|&(ci, here, there)| self.edge_is_hashable(ci, here, there))
            .collect()
    }

    fn where_enforced(&self) -> bool {
        self.conjs.iter().all(|c| c.done || c.on_of.is_some())
    }

    /// Tuples of the join in `FROM` order. At most `row_cap` of them, provided no `WHERE`
    /// conjunct is left for the caller to apply.
    fn join_all(&mut self, row_cap: Option<usize>) -> SqlResult<TupleList<'r>> {
        let n = self.leaf_count();
        let order = self.join_order(0);
        let in_order = order.iter().enumerate().all(|(i, &l)| i == l);
        let mut steps = self.plan_steps(&order);
        let cap = row_cap
            .filter(|_| in_order && self.where_enforced())
            .unwrap_or(usize::MAX);
        let first = order[0];
        let total = self.rows[first].len();
        let mut out = TupleList::new(self.exec.make_mem_guard(), 0)?;
        let mut start = 0;
        let mut batch = if cap == usize::MAX { total } else { 1 };
        while start < total && out.len() / n < cap {
            let end = total.min(start.saturating_add(batch));
            let mut tuples = vec![NULL_ROW; (end - start) * n];
            for (i, t) in tuples.chunks_exact_mut(n).enumerate() {
                t[first] = (start + i) as u32;
            }
            let want = cap - out.len() / n;
            let tuples = self.run_steps(&tuples, &mut steps, want)?;
            if out.is_empty() {
                out = tuples;
            } else {
                out.push(tuples.as_slice())?;
            }
            start = end;
            batch = batch.saturating_mul(8);
        }
        out.truncate(cap.saturating_mul(n));
        if !in_order {
            out.sort_by(n, |a, b| a.cmp(b));
        }
        Ok(out)
    }

    /// Join the other tables to `tuples`, which hold rows of the first one. At least `want`
    /// tuples come out, if there are that many.
    fn run_steps(
        &mut self,
        tuples: &[u32],
        Steps {
            first_filters,
            first_waiting,
            steps,
        }: &mut Steps,
        want: usize,
    ) -> SqlResult<TupleList<'r>> {
        let mut list = TupleList::new(self.exec.make_mem_guard(), tuples.len())?;
        list.push(tuples)?;
        let mut tuples = list;
        self.filter_tuples(&mut tuples, first_filters)?;
        let mut waiting = first_waiting.clone();
        let last = steps.len() - 1;
        for (i, step) in steps.iter_mut().enumerate() {
            let mut joined = None;
            if step.may_fail {
                self.filter_tuples(&mut tuples, &waiting)?;
                waiting.clear();
            }
            if !waiting.is_empty() {
                let more = tuples.len() / self.leaf_count() + 1;
                let fewer = self.join_step(step, tuples.as_slice(), more)?;
                if fewer.len() / self.leaf_count() < more {
                    joined = Some(fewer);
                } else {
                    self.filter_tuples(&mut tuples, &waiting)?;
                    waiting.clear();
                }
            }
            let is_filtered = [&step.filters, &step.waiting, &waiting]
                .iter()
                .any(|f| !f.is_empty());
            // Only the final step may stop early, and only if nothing filters its output.
            let want = if i == last && !is_filtered {
                want
            } else {
                usize::MAX
            };
            tuples = match joined {
                Some(joined) => joined,
                None => self.join_step(step, tuples.as_slice(), want)?,
            };
            waiting.extend_from_slice(&step.waiting);
            if step.may_fail {
                self.filter_tuples(&mut tuples, &waiting)?;
                waiting.clear();
            }
            self.filter_tuples(&mut tuples, &step.filters)?;
        }
        self.filter_tuples(&mut tuples, &waiting)?;
        Ok(tuples)
    }

    fn filter_tuples(&mut self, tuples: &mut TupleList<'_>, filters: &[usize]) -> SqlResult<()> {
        let n = self.leaf_count();
        for &ci in filters {
            tuples.retain(n, |t| {
                self.exec.charge_steps(1)?;
                match &self.conjs[ci].edge {
                    Some(e) => Ok(e.matches(self.value(t, e.left), self.value(t, e.right))),
                    None => self.eval_conj(ci, t),
                }
            })?;
        }
        Ok(())
    }

    /// Join one more table to `tuples`, stopping once `want` tuples have been produced.
    fn join_step(
        &mut self,
        step: &mut Step,
        tuples: &[u32],
        want: usize,
    ) -> SqlResult<TupleList<'r>> {
        let n = self.leaf_count();
        let leaf = step.leaf;
        let n_rows = self.rows[leaf].len();
        if step.table.is_none()
            && !step.hashable.is_empty()
            && (tuples.len() / n).saturating_mul(n_rows) >= MIN_PAIRS_FOR_HASH
        {
            self.exec.charge_steps(n_rows as u64)?;
            step.table = Some(RowHash::build(n_rows, |r| {
                self.hash_key(&step.hashable, |here, _| &self.rows[leaf][r][self.scope.slot(here)])
            }));
        }

        let mut out = TupleList::new(self.exec.make_mem_guard(), tuples.len())?;
        let mut candidates: Vec<u32> = Vec::new();
        let mut cur = vec![NULL_ROW; n];
        for t in tuples.chunks_exact(n) {
            if out.len() / n >= want {
                break;
            }
            self.exec.charge_steps(1)?;
            candidates.clear();
            match &step.table {
                Some(table) => {
                    if let Some(h) = self.hash_key(&step.hashable, |_, there| self.value(t, there))
                    {
                        candidates.extend(table.candidates(h).map(|r| r as u32));
                    }
                }
                None => candidates.extend(0..n_rows as u32),
            }
            cur.copy_from_slice(t);
            let mut matched = false;
            for &r in &candidates {
                self.exec.charge_steps(1)?;
                let equal = step.keys.iter().all(|&(ci, here, there)| {
                    let row = &self.rows[leaf][r as usize];
                    self.conjs[ci].edge.as_ref().is_some_and(|e| {
                        if here == e.left {
                            e.matches(&row[self.scope.slot(here)], self.value(t, there))
                        } else {
                            e.matches(self.value(t, there), &row[self.scope.slot(here)])
                        }
                    })
                });
                if !equal {
                    continue;
                }
                cur[leaf] = r;
                let mut ok = true;
                for &ci in &step.residual {
                    if !self.eval_conj(ci, &cur)? {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    matched = true;
                    out.push(&cur)?;
                    if out.len() / n >= want {
                        break;
                    }
                }
            }
            if step.left_join && !matched {
                cur[leaf] = NULL_ROW;
                out.push(&cur)?;
            }
        }
        out.truncate(out.len());
        Ok(out)
    }

    /// Combined hash of all key columns; `None` if one is `NULL` and so equals nothing.
    fn hash_key<'v>(
        &self,
        keys: &[KeyCols],
        value: impl Fn(usize, usize) -> &'v SqlValue,
    ) -> Option<u64> {
        keys.iter()
            .try_fold(0u64, |h, &(ci, here, there)| {
                self.conjs[ci].edge.as_ref()?.hash(h, value(here, there))
            })
            .map(finish)
    }

    /// Equal values must hash equally. Under `TEXT` affinity that fails when both columns hold
    /// numbers: `1` equals `1.0` as numbers, while each equals only its own spelling as text.
    fn edge_is_hashable(&self, ci: usize, here: usize, there: usize) -> bool {
        let Some(e) = &self.conjs[ci].edge else {
            return false;
        };
        if e.hash_kind.is_none() {
            return false;
        }
        let has_number = |col: usize| {
            let leaf = self.scope.leaf_of[col];
            self.rows[leaf].iter().any(|r| {
                matches!(
                    r[self.scope.slot(col)],
                    SqlValue::Int(_) | SqlValue::Real(_)
                )
            })
        };
        e.aff != Affinity::Text || !(has_number(here) && has_number(there))
    }

    /// See [`put_together`].
    fn materialize(&mut self, tuples: &[u32], keep: u64) -> SqlResult<Vec<Vec<SqlValue>>> {
        put_together(self.exec, &mut self.rows, tuples, &self.scope.base, keep)
    }
}

impl QueryExec<'_> {
    /// Plan and run a join, or return `None` to leave it to the general join code. When only
    /// validating, this checks the `ON` clauses and returns no rows.
    ///
    /// `names_complete` is false when `source` is only part of the `FROM` clause; names it does
    /// not define are then left alone instead of being treated as outer-query columns.
    ///
    /// With `apart` the rows may come as [`JoinedRows`], if `WHERE` is done with.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_planned_join(
        &self,
        source: &FromSource,
        where_expr: Option<&Expr>,
        names_complete: bool,
        needed_col_names: Option<&[&str]>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
        row_cap: Option<usize>,
        ordered_cap: Option<(&SelectCore, &[OrderingTerm], usize)>,
        apart: bool,
        depth: usize,
    ) -> SqlResult<Option<PlannedJoin>> {
        if !matches!(source, FromSource::Join { .. }) {
            return Ok(None);
        }
        let plan = |early: Option<&Early>| {
            self.planned_join(
                source,
                where_expr,
                names_complete,
                needed_col_names,
                outer_scopes,
                env,
                row_cap,
                ordered_cap,
                apart,
                depth,
                early,
            )
        };
        if !names_complete || self.validate_only {
            return plan(None);
        }
        let mut early = Early::default();
        loop {
            let result = plan(Some(&early));
            let stops = early.stops.take();
            match (&result, early.failed.take()) {
                (Err(_), Some(failed)) => early.failing.push(failed),
                (Err(e), None) if stops && !matches!(e, SqlError::ResourceLimit(_)) => {
                    early.joins_all = true;
                    early.failing.clear();
                }
                _ => return result,
            }
        }
    }

    /// See [`Self::try_planned_join`].
    #[allow(clippy::too_many_arguments)]
    fn planned_join(
        &self,
        source: &FromSource,
        where_expr: Option<&Expr>,
        names_complete: bool,
        needed_col_names: Option<&[&str]>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
        row_cap: Option<usize>,
        ordered_cap: Option<(&SelectCore, &[OrderingTerm], usize)>,
        apart: bool,
        depth: usize,
        early: Option<&Early>,
    ) -> SqlResult<Option<PlannedJoin>> {
        let mut parts = Vec::new();
        if !flatten_left_deep(source, &mut parts) || !(2..=63).contains(&parts.len()) {
            return Ok(None);
        }
        let n = parts.len();

        // Leaves: base tables get column metadata only; anything else is evaluated right away.
        let mut tables: Vec<Option<TableLeaf<'_>>> = Vec::with_capacity(n);
        let mut known: Vec<Option<Relation>> = Vec::with_capacity(n);
        for p in &parts {
            let leaf = match p.source {
                FromSource::Table(ft) => self.table_leaf(ft, where_expr, needed_col_names)?,
                _ => None,
            };
            let (table, rel) = leaf.unzip();
            tables.push(table);
            known.push(rel);
        }
        let filters: Vec<Option<Expr>> = (0..n)
            .map(|leaf| {
                (known[leaf].is_none() && !self.validate_only).then(|| {
                    self.leaf_filter(&parts, leaf, &known, where_expr, names_complete, outer_scopes, env)
                })?
            })
            .collect();
        let mut rels: Vec<Relation> = Vec::with_capacity(n);
        let mut inputs = Results::new(self.options.meter.as_deref());
        for ((p, rel), filter) in parts.iter().zip(known).zip(&filters) {
            rels.push(match rel {
                Some(rel) => rel,
                None => {
                    let rel = self.eval_from_depth(
                        p.source,
                        filter.as_ref(),
                        false,
                        None,
                        needed_col_names,
                        outer_scopes,
                        depth + 1,
                    )?;
                    inputs.add_rows(&rel.rows)?;
                    rel
                }
            });
        }

        let mut scope = JoinScope {
            columns: Vec::new(),
            star_hidden: Vec::new(),
            using_hidden: Vec::new(),
            source_ids: Vec::new(),
            leaf_of: Vec::new(),
            base: vec![0],
            names_complete,
            computed_slots: Vec::new(),
        };
        let mut rows = Vec::with_capacity(n);
        let mut using_edges: Vec<(usize, usize, usize)> = Vec::new();
        for (leaf, rel) in rels.into_iter().enumerate() {
            let sid_base = scope.source_ids.iter().copied().max().map_or(0, |m| m + 1);
            let base = scope.columns.len();
            let mut using_hidden = rel.using_hidden;
            for name in parts[leaf].using.unwrap_or(&[]) {
                let find = |cols: &[ScopeColumn], hidden: &[bool]| {
                    cols.iter().zip(hidden).position(|(c, &h)| {
                        !c.is_rowid_alias && !h && c.name.eq_ignore_ascii_case(&name.name)
                    })
                };
                let (Some(l), Some(r)) = (
                    find(&scope.columns, &scope.using_hidden),
                    find(&rel.columns, &using_hidden),
                ) else {
                    return Err(SqlError::runtime(format!(
                        "cannot join using column {} - column not present in both tables",
                        name.name
                    )));
                };
                using_edges.push((leaf, l, base + r));
            }
            for &(l, _, r) in &using_edges {
                if l == leaf {
                    using_hidden[r - base] = true;
                }
            }
            scope.leaf_of.resize(base + rel.columns.len(), leaf);
            scope.columns.extend(rel.columns);
            scope.star_hidden.extend(rel.star_hidden);
            scope.using_hidden.extend(using_hidden);
            scope
                .source_ids
                .extend(rel.source_ids.iter().map(|s| s.saturating_add(sid_base)));
            scope.base.push(scope.columns.len());
            rows.push(rel.rows);
        }

        let mut conjs = Vec::new();
        let mut computed: Vec<ComputedKey<'_, '_>> = Vec::new();
        for &(leaf, l, r) in &using_edges {
            conjs.push(Conj {
                expr: None,
                compiled: OnceCell::new(),
                on_of: Some(leaf),
                upto: leaf,
                mask: bit(scope.leaf_of[l]) | bit(leaf),
                refs: vec![l, r],
                resolved: true,
                pure: true,
                waits: false,
                known: Vec::new(),
                edge: Some(make_edge(EdgeSide::column(&scope, l), EdgeSide::column(&scope, r), env)?),
                done: false,
            });
        }
        let clauses = parts
            .iter()
            .enumerate()
            .filter_map(|(j, p)| {
                p.on.map(|e| {
                    let wide = !p.left_join
                        && names_complete
                        && self.on_needs_later_tables(&scope, e, j, outer_scopes);
                    (Some(j), if wide { n - 1 } else { j }, e)
                })
            })
            .chain(where_expr.map(|e| (None, n - 1, e)))
            .collect::<Vec<_>>();
        for (on_of, upto, clause) in clauses {
            let mut exprs = Vec::new();
            collect_and_conjuncts(clause, &mut exprs);
            let mut simple = true;
            for e in exprs {
                let may_wait = early.is_some_and(|early| !early.failing.contains(&conjs.len()));
                let mut facts = ExprFacts::new(may_wait);
                walk_facts(self, &scope, e, upto, &mut facts);
                simple &= facts.simple;
                let mut mask = facts
                    .refs
                    .iter()
                    .fold(0u64, |m, &i| m | bit(scope.leaf_of[i]));
                if !facts.resolved {
                    mask = bit(upto + 1) - 1;
                }
                let edge = match e {
                    Expr::Binary {
                        op: BinaryOp::Eq,
                        left,
                        right,
                        ..
                    } => self.key_edge(
                        &mut scope,
                        &parts,
                        &mut computed,
                        (left, right),
                        upto,
                        facts.resolved && facts.pure,
                        outer_scopes,
                        env,
                    )?,
                    _ => None,
                };
                conjs.push(Conj {
                    expr: Some(e),
                    compiled: OnceCell::new(),
                    on_of,
                    upto,
                    mask,
                    refs: facts.refs,
                    resolved: facts.resolved,
                    pure: facts.pure,
                    waits: may_wait
                        && facts.resolved
                        && !facts.pure
                        && edge.is_none()
                        && self.is_deterministic_expr(e),
                    known: Vec::new(),
                    edge,
                    done: false,
                });
            }
            // Report bad names now: a join without candidate rows never evaluates its `ON`, and a
            // `WHERE` that cannot be resolved must not cost a full join first.
            if !simple && (on_of.is_some() || (names_complete && !self.validate_only)) {
                self.validate_on_leaves(&scope, clause, upto, outer_scopes)?;
            }
        }

        if self.validate_only {
            return Ok(Some(PlannedJoin {
                rel: Relation {
                    columns: scope.columns,
                    star_hidden: scope.star_hidden,
                    using_hidden: scope.using_hidden,
                    source_ids: scope.source_ids,
                    rows: Vec::new(),
                },
                joined: None,
                where_enforced: false,
            }));
        }

        simplify_left_joins(&scope, &mut parts, &conjs);

        let first_rows = ordered_cap
            .and_then(|(core, terms, cap)| self.first_rows_of_join(core, terms, cap, &scope, &tables))
            .or_else(|| {
                let early = early.filter(|early| !early.joins_all)?;
                let first = self.first_rows_in_from_order(row_cap?, &tables)?;
                early.stops.set(true);
                Some(first)
            });
        let mut joined = None;
        let (out_rows, where_enforced) = {
            let mut run = JoinRun {
                exec: self,
                env,
                outer_scopes,
                scope: &scope,
                parts: &parts,
                tables: &tables,
                conjs,
                computed,
                rows,
                scanned: 0,
                scratch: vec![SqlValue::Null; scope.width()],
                mem: self.make_mem_guard(),
                inputs,
                early,
                ties: None,
            };
            let rows_in_order = match &first_rows {
                Some((key, first)) => run.join_in_order(*key, first, ordered_cap.is_none())?,
                None => None,
            };
            if let Some(rows) = rows_in_order {
                (rows, true)
            } else {
                run.read_all()?;
                let mut tuples = run.join_all(row_cap)?;
                run.sort_ties(&mut tuples);
                run.inputs.clear();
                let where_enforced = run.where_enforced();
                if apart && where_enforced && !tuples.is_empty() {
                    joined = Some(JoinedRows {
                        leaves: std::mem::take(&mut run.rows),
                        tuples: tuples.into_vec(),
                        base: scope.base.clone(),
                    });
                    (Vec::new(), true)
                } else {
                    (run.materialize(tuples.as_slice(), 0)?, where_enforced)
                }
            }
        };
        Ok(Some(PlannedJoin {
            rel: Relation {
                columns: scope.columns,
                star_hidden: scope.star_hidden,
                using_hidden: scope.using_hidden,
                source_ids: scope.source_ids,
                rows: out_rows,
            },
            joined,
            where_enforced,
        }))
    }

    /// Check the names in `clause` against leaves `0..=upto`.
    fn validate_on_leaves(
        &self,
        scope: &JoinScope,
        clause: &Expr,
        upto: usize,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<()> {
        let end = scope.end_of(upto);
        let mut scopes = outer_scopes.to_vec();
        let mut sc = EvalScope::simple(&scope.columns[..end], &[]);
        sc.hidden_unqualified = Some(&scope.using_hidden[..end]);
        sc.source_ids = Some(&scope.source_ids[..end]);
        scopes.push(sc);
        self.validate_expr_and_subqueries(clause, &scopes)
    }

    /// The `ON` of an inner join counts as part of `WHERE`, so it may mention tables that are
    /// joined later. Does the `ON` of leaf `j` do that?
    fn on_needs_later_tables(
        &self,
        scope: &JoinScope,
        on: &Expr,
        j: usize,
        outer_scopes: &[EvalScope<'_>],
    ) -> bool {
        let all = scope.base.len() - 2;
        let mut facts = ExprFacts::new(false);
        if j < all {
            walk_facts(self, scope, on, j, &mut facts);
        }
        // Not simple: a name was not found, or there may be one in a subquery.
        !facts.simple
            && (mentions_later_leaf(scope, on, j, all)
                || (self.validate_on_leaves(scope, on, j, outer_scopes).is_err()
                    && self.validate_on_leaves(scope, on, all, outer_scopes).is_ok()))
    }

    /// The first `cap` rows by `terms`, as rows of the join in the order of a column of one of its
    /// tables. Returns that column too.
    fn first_rows_of_join<'t>(
        &'t self,
        core: &'t SelectCore,
        terms: &'t [OrderingTerm],
        cap: usize,
        scope: &'t JoinScope,
        tables: &[Option<TableLeaf<'_>>],
    ) -> Option<(usize, FirstRows<'t>)> {
        let (first, rest) = terms.split_first()?;
        let term = self.order_term(core, first)?;
        let Expr::Column(c) = term.expr else {
            return None;
        };
        let key =
            resolve_direct_from_col(c, &scope.columns, &scope.using_hidden, &scope.source_ids)?;
        let leaf = scope.leaf_of[key];
        let table = tables[leaf].as_ref()?;
        let column = Some(key - scope.base[leaf]).filter(|&i| i < table.tmeta.columns.len());
        let own = scope.columns[key].collation.as_str();
        let collation = term.collation.filter(|_| column.is_some()).unwrap_or(own);
        let first = FirstRows {
            order: RowOrder {
                column,
                collation,
                desc: term.desc,
            },
            collation: self.scan_order_collation(terms, collation, term.desc, term.nulls_first)?,
            cap,
            exact: rest.is_empty(),
        };
        Some((key, first))
    }

    /// The first `cap` rows of the join in the order it has without `ORDER BY`: that of the first
    /// table. Returns the first column too.
    fn first_rows_in_from_order<'t>(
        &'t self,
        cap: usize,
        tables: &'t [Option<TableLeaf<'_>>],
    ) -> Option<(usize, FirstRows<'t>)> {
        let table = tables[0].as_ref()?;
        let order = match &table.pk {
            Some(pk) => RowOrder {
                column: pk.key_columns[0],
                collation: &pk.key_collations[0],
                desc: pk.key_desc[0],
            },
            None => RowOrder {
                column: None,
                collation: "BINARY",
                desc: false,
            },
        };
        let first = FirstRows {
            collation: self.options.collations.find("BINARY")?,
            order,
            cap,
            exact: true,
        };
        Some((0, first))
    }

    /// Metadata of a base table; `None` if the name is a CTE, view or table-valued function.
    fn table_leaf<'q>(
        &self,
        ft: &'q FromTable,
        where_expr: Option<&Expr>,
        needed_col_names: Option<&[&str]>,
    ) -> SqlResult<Option<(TableLeaf<'q>, Relation)>> {
        let schema = ft.schema.as_ref().map(|n| n.name.as_str());
        let name = ft.name.name.as_str();
        if (schema.is_none() && self.ctes.contains_key(&name.to_ascii_lowercase()))
            || !is_valid_schema_name(schema)
        {
            return Ok(None);
        }
        let Some(tmeta) = self.catalog.get_table_arc(schema, name)? else {
            return Ok(None);
        };
        let alias = ft.alias.as_ref().unwrap_or(&ft.name).name.as_str();
        Self::validate_table_indexed_by(&tmeta, ft.indexed_by.as_ref(), where_expr, alias)?;
        let (rel, synth_rowid_slots) = Self::table_relation(&tmeta, alias, needed_col_names);
        let pk = if tmeta.has_rowid {
            None
        } else {
            self.catalog.get_without_rowid_pk(schema, name)?
        };
        let leaf = TableLeaf {
            ft,
            pk,
            needed: Self::needed_column_indices(&tmeta, needed_col_names),
            synth_rowid_slots,
            estimated_rows: self.catalog.estimate_table_rows(schema, name),
            tmeta,
        };
        Ok(Some((leaf, rel)))
    }
}

/// One side of an [`Edge`].
struct EdgeSide {
    index: usize,
    affinity: Option<Affinity>,
    collation: Option<SharedStr>,
    explicit: bool,
}

impl EdgeSide {
    fn column(scope: &JoinScope, index: usize) -> Self {
        let c = &scope.columns[index];
        Self {
            index,
            affinity: Some(c.affinity),
            collation: (!c.collation.is_empty()).then(|| c.collation.clone()),
            explicit: false,
        }
    }

    fn operand(&self) -> Option<OperandCollation<'_>> {
        self.collation.as_deref().map(|name| OperandCollation {
            name: Some(name),
            explicit: self.explicit,
        })
    }
}

fn make_edge<'e>(l: EdgeSide, r: EdgeSide, env: &EvalEnv<'e>) -> SqlResult<Edge<'e>> {
    let coll_name = comparison_collation_name(l.operand(), r.operand())
        .unwrap_or("BINARY")
        .to_string();
    let coll = env.lookup_collation(&coll_name)?;
    let hash_kind = match coll {
        Collation::Builtin {
            kind,
            encoding: TextEncoding::Utf8,
        } => Some(*kind),
        _ => None,
    };
    Ok(Edge {
        left: l.index,
        right: r.index,
        aff: comparison_affinity(l.affinity, r.affinity),
        coll: Some(coll),
        coll_name,
        hash_kind,
    })
}

/// Value of `expr` for a tuple of row numbers. `refs` lists the columns it uses, if known.
#[allow(clippy::too_many_arguments)]
fn eval_on_tuple<'q, 'e>(
    env: &EvalEnv<'e>,
    outer_scopes: &[EvalScope<'_>],
    scope: &JoinScope,
    rows: &[Vec<Vec<SqlValue>>],
    scratch: &mut [SqlValue],
    (expr, compiled): (&'q Expr, &Compiled<'q, 'e>),
    refs: Option<&[usize]>,
    upto: usize,
    tuple: &[u32],
) -> SqlResult<SqlValue> {
    let end = scope.end_of(upto);
    let mut load = |i: usize| {
        let leaf = scope.leaf_of[i];
        scratch[i] = match tuple[leaf] {
            NULL_ROW => SqlValue::Null,
            r => rows[leaf][r as usize][i - scope.base[leaf]].clone(),
        };
    };
    match refs {
        Some(refs) => refs.iter().copied().for_each(&mut load),
        None => (0..end).for_each(&mut load),
    }
    let mut sc = EvalScope::simple(&scope.columns[..end], &scratch[..end]);
    sc.hidden_unqualified = Some(&scope.using_hidden[..end]);
    sc.source_ids = Some(&scope.source_ids[..end]);
    let one = [sc];
    let mut all = Vec::new();
    let scopes: &[EvalScope<'_>] = if outer_scopes.is_empty() {
        &one
    } else {
        all.extend(outer_scopes.iter().chain(&one).cloned());
        &all
    };
    compiled
        .get_or_init(|| RowExpr::new(expr, scopes, env))
        .eval(scopes, env)
}

/// What qualified names call the columns of `source`. `None` if there may be several names.
fn leaf_alias(source: &FromSource) -> Option<&str> {
    let name = match source {
        FromSource::Table(ft) => ft.alias.as_ref().unwrap_or(&ft.name),
        FromSource::Function(ff) => ff.alias.as_ref().unwrap_or(&ff.name),
        // Without an alias its columns cannot be qualified.
        FromSource::Subquery(fs) => return Some(fs.alias.as_ref().map_or("", |a| &a.name)),
        FromSource::Group(fg) => fg.alias.as_ref()?,
        FromSource::Join { .. } => return None,
    };
    Some(&name.name)
}

/// Is `e` a comparison that rejects a row in which all columns of `alias` are `NULL`?
fn rejects_null_leaf(e: &Expr, alias: &str) -> bool {
    let ours = |e: &Expr| {
        matches!(e, Expr::Column(c) if c.table.as_ref().is_some_and(|t| t.name.eq_ignore_ascii_case(alias)))
    };
    match e {
        Expr::Binary {
            op, left, right, ..
        } => {
            is_comparison(*op)
                && !matches!(op, BinaryOp::Is | BinaryOp::IsNot)
                && (ours(left) || ours(right))
        }
        Expr::Between {
            operand, not: false, ..
        } => ours(operand),
        Expr::InList { operand, items, .. } => !items.is_empty() && ours(operand),
        Expr::IsNull {
            operand, not: true, ..
        } => ours(operand),
        _ => false,
    }
}

impl QueryExec<'_> {
    /// Conditions a row of the view, subquery or CTE at `leaf` has to meet to matter, as far as
    /// they use its columns by qualified name.
    #[allow(clippy::too_many_arguments)]
    fn leaf_filter(
        &self,
        parts: &[JoinPart<'_>],
        leaf: usize,
        known: &[Option<Relation>],
        where_expr: Option<&Expr>,
        names_complete: bool,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> Option<Expr> {
        let aliases: Vec<&str> = parts
            .iter()
            .map(|p| leaf_alias(p.source))
            .collect::<Option<_>>()?;
        let part_called = |c: &ColumnRef| -> Option<Option<usize>> {
            let t = c.table.as_ref().filter(|_| c.schema.is_none())?;
            let mut at = (0..parts.len()).filter(|&i| aliases[i].eq_ignore_ascii_case(&t.name));
            match (at.next(), at.next()) {
                (found, None) => Some(found),
                _ => None,
            }
        };
        let alias = aliases[leaf];
        if alias.is_empty() {
            return None;
        }

        // Conditions every row of the result meets, and those of this leaf's own join.
        let mut all: Vec<(&Expr, bool)> = Vec::new();
        let ons = parts.iter().enumerate().filter_map(|(j, p)| {
            (j == leaf || !p.left_join).then_some((p.on?, j == leaf))
        });
        for (clause, own) in ons.chain(where_expr.map(|w| (w, false))) {
            let mut exprs = Vec::new();
            collect_and_conjuncts(clause, &mut exprs);
            all.extend(exprs.into_iter().map(|e| (e, own)));
        }

        // `c` as a constant, if a condition makes it one or it belongs to an enclosing query.
        let constant = |c: &ColumnRef, on_the_left: bool| -> Option<Expr> {
            let Some(part) = part_called(c)? else {
                return names_complete.then(|| freeze(c, on_the_left, outer_scopes))?;
            };
            let mut columns = known[part].as_ref()?.columns.iter();
            let col = columns.find(|k| k.name.eq_ignore_ascii_case(&c.column.name))?;
            if !(col.collation.is_empty() || col.collation.eq_ignore_ascii_case("BINARY")) {
                return None;
            }
            let same = |e: &Expr| {
                matches!(e, Expr::Column(k)
                    if part_called(k) == Some(Some(part))
                        && k.column.name.eq_ignore_ascii_case(&c.column.name))
            };
            all.iter().find_map(|(e, _)| {
                let Expr::Binary {
                    op: BinaryOp::Eq,
                    left,
                    right,
                    ..
                } = e
                else {
                    return None;
                };
                let value = match (left.as_ref(), right.as_ref()) {
                    (l, r) if same(l) && is_constant(r) => r,
                    (l, r) if same(r) && is_constant(l) => l,
                    _ => return None,
                };
                let value = eval_expr(value, outer_scopes, env).ok()?;
                stand_in(&value, col.affinity, &col.collation, on_the_left, c.span)
            })
        };

        let ours = |e: &Expr| matches!(e, Expr::Column(c) if part_called(c) == Some(Some(leaf)));
        let mut out: Option<Expr> = None;
        for &(e, own) in &all {
            if !own && parts[leaf].left_join && !rejects_null_leaf(e, alias) {
                continue;
            }
            let mut e = e.clone();
            if let Expr::Binary {
                op, left, right, ..
            } = &mut e
            {
                let other = match (ours(left), ours(right)) {
                    (true, false) => Some((right, false)),
                    (false, true) => Some((left, true)),
                    _ => None,
                };
                if let (true, Some((side, on_the_left))) = (is_comparison(*op), other) {
                    if let Expr::Column(c) = side.as_ref() {
                        match constant(c, on_the_left) {
                            Some(k) => **side = k,
                            None => continue,
                        }
                    }
                }
            }
            out = Some(match out {
                Some(first) => Expr::Binary {
                    span: e.span(),
                    op: BinaryOp::And,
                    left: Box::new(first),
                    right: Box::new(e),
                },
                None => e,
            });
        }
        out
    }

    /// `left = right` as an edge, if each side is a column or can be computed from the columns of
    /// one leaf. `computable`: it cannot fail, so it may be evaluated for rows that never join.
    #[allow(clippy::too_many_arguments)]
    fn key_edge<'q, 'e>(
        &self,
        scope: &mut JoinScope,
        parts: &[JoinPart<'_>],
        computed: &mut Vec<ComputedKey<'q, 'e>>,
        (left, right): (&'q Expr, &'q Expr),
        upto: usize,
        computable: bool,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'e>,
    ) -> SqlResult<Option<Edge<'e>>> {
        enum Side {
            Column(usize),
            Computed(usize, Vec<usize>),
        }
        let side = |scope: &JoinScope, e: &Expr| -> Option<Side> {
            if let Expr::Column(c) = e {
                return match scope.resolve(c, upto) {
                    Resolved::Col(i) => Some(Side::Column(i)),
                    _ => None,
                };
            }
            let mut facts = ExprFacts::new(false);
            walk_facts(self, scope, e, upto, &mut facts);
            let leaf = scope.leaf_of[*facts.refs.first()?];
            let single = facts.refs.iter().all(|&i| scope.leaf_of[i] == leaf);
            // A null-extended row has no computed value, which is right only if that is `NULL`.
            (computable
                && single
                && (!parts[leaf].left_join || null_with_leaf(scope, e, upto, leaf)))
            .then_some(Side::Computed(leaf, facts.refs))
        };
        let (Some(l), Some(r)) = (side(scope, left), side(scope, right)) else {
            return Ok(None);
        };
        let leaf_of = |s: &Side| match s {
            Side::Column(i) => scope.leaf_of[*i],
            Side::Computed(leaf, _) => *leaf,
        };
        if leaf_of(&l) == leaf_of(&r) {
            return Ok(None);
        }
        let mut finish = |s: Side, expr: &'q Expr| match s {
            Side::Column(i) => EdgeSide::column(scope, i),
            Side::Computed(leaf, refs) => {
                let end = scope.end_of(upto);
                let mut scopes = outer_scopes.to_vec();
                let mut sc = EvalScope::simple(&scope.columns[..end], &[]);
                sc.hidden_unqualified = Some(&scope.using_hidden[..end]);
                sc.source_ids = Some(&scope.source_ids[..end]);
                scopes.push(sc);
                let affinity = expr_affinity(expr, &scopes);
                let collation = expr_collation(expr, &scopes);
                drop(scopes);
                computed.push(ComputedKey {
                    leaf,
                    expr,
                    compiled: OnceCell::new(),
                    upto,
                    refs,
                });
                EdgeSide {
                    index: scope.add_computed(leaf),
                    affinity,
                    collation: collation.name,
                    explicit: collation.explicit,
                }
            }
        };
        let (l, r) = (finish(l, left), finish(r, right));
        make_edge(l, r, env).map(Some)
    }
}
