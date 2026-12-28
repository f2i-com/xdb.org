//! Access-path selection: turns `WHERE` / `ON` conjuncts into [`TableScanHint`]s.
//!
//! A hint only ever *narrows* the rows a scan returns to a superset of the rows its predicate
//! accepts. Callers still evaluate the predicate itself, so a missed hint costs time, never rows.

use std::cell::OnceCell;

use super::{
    apply_affinity, apply_numeric_affinity, collect_and_conjuncts, comparison_affinity,
    comparison_collation_name, eval_expr, expr_affinity, expr_collation, flip_cmp, mem_compare,
    real_to_exact_i64, tighten_high_bound, tighten_low_bound, Affinity, BinaryOp, Bound,
    CatalogSubqueryRunner, Collation, EvalEnv, EvalScope, Expr, ExprCollation, FromSource,
    truth_keyword, OperandCollation, Ordering, QueryExec, QueryOptions, SelectBody, SelectStmt,
    SqlResult, SqlValue, TableScanHint,
};
use crate::catalog::{IndexMeta, ScannedRow, TableMeta, Tails};
use crate::eval::CachedSelect;
use crate::functions::like::{prefix_bounds, GLOB_INFO, LIKE_CASE_SENSITIVE_INFO, LIKE_INFO};
use crate::utf8::value_byte_len;
use xdb_core::TextEncoding;
use xdb_parser::{ColumnRef, LikeOperator};

/// Below this many (estimated) rows a full scan beats a list of index seeks.
const MIN_ROWS_FOR_SEEK_LIST: u64 = 64;
/// Rough cost of one B-tree seek, measured in rows of a full scan.
const SEEK_COST_ROWS: u64 = 4;
/// Rough cost of finding a row in an index and then reading it from the table, in the same unit.
pub(super) const LOOKUP_COST_ROWS: u64 = 3;
/// Longest seek list used when the catalog cannot estimate the table size.
const MAX_SEEKS_WITHOUT_ESTIMATE: usize = 256;

/// Column of the scanned table that a [`ColumnRef`] names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SeekCol {
    /// `rowid` / `_rowid_` / `oid` when no real column shadows it.
    Rowid,
    Column(usize),
}

/// One `AND`-ed predicate plus a tag handed back to the resolvers of [`SeekTarget`]
/// (joins use it to record which `ON` clause, and therefore which name scope, it came from).
pub(super) type TaggedConj<'q> = (&'q Expr, usize);

/// Table a hint is being chosen for, and how names relate to it.
pub(super) struct SeekTarget<'x> {
    pub tmeta: &'x TableMeta,
    /// Primary-key B-tree of a `WITHOUT ROWID` table.
    pub pk: Option<&'x IndexMeta>,
    /// Resolves a reference to a column of this table; `None` unless that is certain.
    pub col: &'x dyn Fn(&ColumnRef, usize) -> Option<SeekCol>,
    /// True only if a reference cannot name any column of the current `FROM` clause, so its value
    /// is fixed for the whole scan (it belongs to an enclosing query).
    pub outer: &'x dyn Fn(&ColumnRef, usize) -> bool,
    /// Enclosing scopes plus a value-less scope for the current `FROM` clause.
    pub all_scopes: &'x dyn Fn() -> &'x [EvalScope<'x>],
    pub estimated_rows: Option<u64>,
}

#[derive(Clone)]
pub(super) struct SeekVal<'q> {
    expr: &'q Expr,
    pub value: SqlValue,
    aff: Option<Affinity>,
    coll: ExprCollation,
    col_on_left: bool,
    /// Compared with `IS`.
    null_too: bool,
}

#[derive(Clone)]
pub(super) enum TermKind<'q> {
    Eq(SeekVal<'q>),
    /// Comparison normalized to `column op value`.
    Range(BinaryOp, SeekVal<'q>),
    In(Vec<SqlValue>),
}

#[derive(Clone)]
pub(super) struct Term<'q> {
    pub col: SeekCol,
    pub kind: TermKind<'q>,
    /// Which of the conditions it comes from.
    conj: usize,
}

/// Comparisons of columns with constants.
pub(super) struct Constants<'q>(Vec<Term<'q>>);

/// A lookup that is the same for every run of a correlated subquery but for the values.
pub(super) struct FixedSeek {
    pub hint: TableScanHint,
    /// Values of the key that are not constant: place in the key, expression without columns of the
    /// table, and the affinity to compare with. The key is a rowid if the hint is a `RowidRange`.
    pub keys: Vec<(usize, Expr, Affinity)>,
    /// What the bounds of the range are made from, if it has one.
    pub bounds: Vec<(BinaryOp, Expr, Affinity)>,
    /// Collation of the column with the range.
    pub collation: Option<String>,
    /// Which of the conditions, in the order of [`collect_and_conjuncts`], all rows found meet.
    pub covered: Vec<usize>,
}

/// The conditions that are met if all terms with `is_used` are.
fn covered(
    terms: &[Term<'_>],
    conjs: &[TaggedConj<'_>],
    is_used: impl Fn(&Term<'_>) -> bool,
) -> Vec<usize> {
    let is_covered = |&i: &usize| {
        let parts = match conjs[i].0 {
            Expr::Binary { .. } => 1,
            Expr::Between { .. } => 2,
            _ => return false,
        };
        terms.iter().filter(|t| t.conj == i && is_used(t)).count() == parts
    };
    (0..conjs.len()).filter(is_covered).collect()
}

/// Selectivity class of a hint: `0` point lookups, `1` ranges, `2` everything else.
pub(super) fn hint_rank(hint: &TableScanHint) -> u8 {
    match hint {
        TableScanHint::Empty
        | TableScanHint::RowidIn { .. }
        | TableScanHint::IndexEq { .. }
        | TableScanHint::IndexEqRange { .. }
        | TableScanHint::IndexIn { .. }
        | TableScanHint::IndexInKeys { .. }
        | TableScanHint::Union { .. } => 0,
        TableScanHint::RowidRange {
            low: Bound::Included(a),
            high: Bound::Included(b),
        } if mem_compare(a, b, None) == Ordering::Equal => 0,
        TableScanHint::RowidRange { .. } | TableScanHint::IndexRange { .. } => 1,
        _ => 2,
    }
}

/// True if `n` seeks are expected to beat scanning a table of `estimated_rows` rows.
pub(super) fn seek_list_is_cheaper(n: usize, estimated_rows: Option<u64>) -> bool {
    match estimated_rows {
        Some(est) => {
            n <= 1
                || (est >= MIN_ROWS_FOR_SEEK_LIST
                    && (n as u64).saturating_mul(SEEK_COST_ROWS) <= est)
        }
        None => n <= MAX_SEEKS_WITHOUT_ESTIMATE,
    }
}

/// `sqlite3IndexAffinityOk`: can an index over a column of affinity `col_aff` serve a comparison
/// made with affinity `cmp_aff`?
pub(super) fn index_affinity_ok(cmp_aff: Affinity, col_aff: Affinity) -> bool {
    if cmp_aff < Affinity::Text {
        true
    } else if cmp_aff == Affinity::Text {
        col_aff == Affinity::Text
    } else {
        col_aff >= Affinity::Numeric
    }
}

/// Apply comparison affinity `cmp_aff` to a seek value, without the lossy `i64 -> f64` conversion
/// `REAL` affinity would make (B-tree keys compare integers and reals exactly).
pub(super) fn coerce_seek_value(v: SqlValue, cmp_aff: Affinity) -> SqlValue {
    if cmp_aff >= Affinity::Numeric {
        match v {
            SqlValue::Text(ref b) => apply_numeric_affinity(b, false).unwrap_or(v),
            other => other,
        }
    } else if cmp_aff == Affinity::Text {
        apply_affinity(v, Affinity::Text)
    } else {
        v
    }
}

/// The rowid equal to `v`, if any integer is (`5`, `5.0` and `'5'` all name rowid 5).
pub(super) fn rowid_equal_to(v: &SqlValue) -> Option<i64> {
    match v {
        SqlValue::Int(i) => Some(*i),
        SqlValue::Real(r) => real_to_exact_i64(*r),
        SqlValue::Text(b) => match apply_numeric_affinity(b, false) {
            Some(SqlValue::Int(i)) => Some(i),
            Some(SqlValue::Real(r)) => real_to_exact_i64(r),
            _ => None,
        },
        SqlValue::Null | SqlValue::Blob(_) => None,
    }
}

pub(super) fn sort_dedup_keys(keys: &mut Vec<Vec<SqlValue>>, collations: &[Option<&Collation>]) {
    let compare = |a: &Vec<SqlValue>, b: &Vec<SqlValue>| {
        let columns = a.iter().zip(b).zip(collations);
        columns
            .map(|((a, b), c)| mem_compare(a, b, *c))
            .find(|o| *o != Ordering::Equal)
            .unwrap_or(Ordering::Equal)
    };
    keys.sort_by(compare);
    keys.dedup_by(|a, b| compare(a, b) == Ordering::Equal);
}

pub(super) use crate::eval::sort_dedup_values;

/// Deterministic expression whose value cannot change during one scan. Column references are
/// accepted only when `outer` vouches for them.
pub(super) fn expr_is_seek_const(
    expr: &Expr,
    options: &QueryOptions,
    outer: &dyn Fn(&ColumnRef) -> bool,
) -> bool {
    let rec = |e: &Expr| expr_is_seek_const(e, options, outer);
    match expr {
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Null { .. }
        | Expr::Boolean { .. }
        | Expr::Variable(_) => true,
        Expr::Column(c) => outer(c),
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. } => rec(operand),
        Expr::Binary { left, right, .. } => rec(left) && rec(right),
        Expr::Function(f) => {
            let lower = f.name.name.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "random"
                    | "randomblob"
                    | "changes"
                    | "total_changes"
                    | "last_insert_rowid"
                    | "sqlite_offset"
            ) || options.functions.has_custom_scalar(&lower, f.args.len())
            {
                return false;
            }
            f.over.is_none()
                && !options
                    .functions
                    .is_aggregate(&f.name.name, f.args.len(), f.star)
                && f.args.iter().all(rec)
        }
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            operand.as_deref().is_none_or(rec)
                && whens.iter().all(|w| rec(&w.when) && rec(&w.then))
                && else_expr.as_deref().is_none_or(rec)
        }
        _ => false,
    }
}

pub(super) fn is_rowid_name(name: &str) -> bool {
    ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|r| name.eq_ignore_ascii_case(r))
}

fn flatten_or<'q>(expr: &'q Expr, out: &mut Vec<&'q Expr>) {
    if let Expr::Binary {
        op: BinaryOp::Or,
        left,
        right,
        ..
    } = expr
    {
        flatten_or(left, out);
        flatten_or(right, out);
    } else {
        out.push(expr);
    }
}

/// Table read in full by `SELECT col FROM t` (no filter to make its result small).
fn unfiltered_source_table(select: &SelectStmt) -> Option<(Option<&str>, &str)> {
    if select.with.is_some() || select.limit.is_some() {
        return None;
    }
    let SelectBody::Core(core) = &select.body else {
        return None;
    };
    if core.where_clause.is_some() || core.group_by.is_some() || core.having.is_some() {
        return None;
    }
    match &core.from {
        Some(FromSource::Table(ft)) => Some((
            ft.schema.as_ref().map(|n| n.name.as_str()),
            ft.name.name.as_str(),
        )),
        _ => None,
    }
}

/// Does the lookup compare all of `columns`, each of them once?
fn is_row_lookup(hint: &TableScanHint, columns: &[Option<SeekCol>]) -> bool {
    let TableScanHint::IndexInKeys { keys, .. } = hint else {
        return false;
    };
    let is_new = |i: usize| columns[i].is_some() && !columns[..i].contains(&columns[i]);
    keys.iter().all(|key| key.len() == columns.len()) && (0..columns.len()).all(is_new)
}

/// Do two hints made from the same conditions use the same index in the same way?
pub(super) fn same_lookup(a: &TableScanHint, b: &TableScanHint) -> bool {
    use TableScanHint::{IndexEq, IndexEqRange, IndexRange};
    match (a, b) {
        (IndexEq { index_name: a, .. }, IndexEq { index_name: b, .. })
        | (IndexEqRange { index_name: a, .. }, IndexEqRange { index_name: b, .. })
        | (IndexRange { index_name: a, .. }, IndexRange { index_name: b, .. }) => a == b,
        _ => false,
    }
}

impl SeekTarget<'_> {
    pub(super) fn is_rowid(&self, col: SeekCol) -> bool {
        self.tmeta.has_rowid
            && match col {
                SeekCol::Rowid => true,
                SeekCol::Column(i) => self.tmeta.ipk_column == Some(i),
            }
    }

    pub(super) fn indexes(&self) -> impl Iterator<Item = &IndexMeta> {
        self.pk
            .into_iter()
            .chain(&self.tmeta.indexes)
            .filter(|ix| !ix.partial && !ix.key_columns.is_empty())
    }

    /// Comparison affinity of `column cid = val` if key `kpos` of `idx` can serve it.
    pub(super) fn index_accepts(
        &self,
        idx: &IndexMeta,
        kpos: usize,
        cid: usize,
        val: &SeekVal<'_>,
    ) -> Option<Affinity> {
        let col_meta = &self.tmeta.columns[cid];
        let col_coll = Some(OperandCollation {
            name: Some(&col_meta.collation),
            explicit: false,
        });
        let eff_coll = if val.col_on_left {
            comparison_collation_name(col_coll, val.coll.as_operand())
        } else {
            comparison_collation_name(val.coll.as_operand(), col_coll)
        }
        .unwrap_or("BINARY");
        if !idx.key_collations[kpos].eq_ignore_ascii_case(eff_coll) {
            return None;
        }
        let cmp_aff = comparison_affinity(Some(col_meta.affinity), val.aff);
        index_affinity_ok(cmp_aff, col_meta.affinity).then_some(cmp_aff)
    }

    fn leading_index_for_in(&self, cid: usize) -> Option<&IndexMeta> {
        self.indexes().find(|idx| {
            idx.key_columns[0] == Some(cid)
                && idx.key_collations[0].eq_ignore_ascii_case(&self.tmeta.columns[cid].collation)
        })
    }

    /// Longest equality prefix over any index; a fully matched unique index wins, and among equals
    /// one whose next column is bounded.
    fn index_eq_choice<'t, 'q>(
        &self,
        terms: &'t [Term<'q>],
    ) -> Option<(&IndexMeta, Vec<(&'t SeekVal<'q>, Affinity)>)> {
        let mut best: Option<((bool, usize, u8), &IndexMeta, Vec<_>)> = None;
        for idx in self.indexes() {
            let mut prefix = Vec::new();
            for (kpos, key_col) in idx.key_columns.iter().enumerate() {
                let Some(cid) = *key_col else { break };
                let found = terms.iter().find_map(|t| match &t.kind {
                    TermKind::Eq(v) if t.col == SeekCol::Column(cid) => self
                        .index_accepts(idx, kpos, cid, v)
                        .map(|aff| (v, aff)),
                    _ => None,
                });
                match found {
                    Some(v) => prefix.push(v),
                    None => break,
                }
            }
            if prefix.is_empty() {
                continue;
            }
            let unique_hit = idx.unique && prefix.len() == idx.key_columns.len();
            let rank = (
                unique_hit,
                prefix.len(),
                if self.bounds_key(idx, prefix.len(), terms) {
                    2
                } else {
                    u8::from(self.bounds_rowid(idx, prefix.len(), terms))
                },
            );
            if best.as_ref().is_none_or(|(r, _, _)| rank > *r) {
                best = Some((rank, idx, prefix));
            }
        }
        best.map(|(_, idx, prefix)| (idx, prefix))
    }

    /// Which of the conditions, that `terms` come from, all rows meet that `hint` finds in an index.
    fn met_by_index(
        &self,
        hint: &TableScanHint,
        terms: &[Term<'_>],
        conjs: &[TaggedConj<'_>],
    ) -> Vec<usize> {
        let (index_name, n, has_range) = match hint {
            TableScanHint::IndexEq { index_name, values } => (index_name, values.len(), false),
            TableScanHint::IndexEqRange {
                index_name, values, ..
            } => (index_name, values.len(), true),
            TableScanHint::IndexRange { index_name, .. } => {
                let index = self.indexes().find(|idx| idx.name == *index_name);
                return index.map_or_else(Vec::new, |idx| {
                    covered(terms, conjs, |t| self.is_in_range(idx, 0, t))
                });
            }
            _ => return Vec::new(),
        };
        match self.index_eq_choice(terms) {
            Some((idx, prefix)) if idx.name == *index_name && prefix.len() == n => {
                covered(terms, conjs, |t| match &t.kind {
                    TermKind::Eq(v) => prefix.iter().any(|(used, _)| std::ptr::eq(*used, v)),
                    _ => has_range && self.is_in_range(idx, n, t),
                })
            }
            _ => Vec::new(),
        }
    }

    fn index_eq_hint(&self, terms: &[Term<'_>], env: &EvalEnv<'_>) -> Option<TableScanHint> {
        let (idx, prefix) = self.index_eq_choice(terms)?;
        let index_name = idx.name.clone();
        let values: Vec<SqlValue> = prefix
            .into_iter()
            .map(|(v, aff)| coerce_seek_value(v.value.clone(), aff))
            .collect();
        Some(match self.key_range(idx, values.len(), terms, env) {
            Some((low, high)) => TableScanHint::IndexEqRange {
                index_name,
                values,
                low,
                high,
                tails: Tails::default(),
            },
            None => TableScanHint::IndexEq { index_name, values },
        })
    }

    /// Is there a bound on key column `kpos` of the index?
    fn bounds_key(&self, idx: &IndexMeta, kpos: usize, terms: &[Term<'_>]) -> bool {
        let Some(&Some(cid)) = idx.key_columns.get(kpos) else {
            return false;
        };
        terms.iter().any(|t| match &t.kind {
            TermKind::Range(_, v) => {
                t.col == SeekCol::Column(cid) && self.index_accepts(idx, kpos, cid, v).is_some()
            }
            _ => false,
        })
    }

    /// Does the rowid come right after the first `kpos` columns of the index, with more than one
    /// row to choose from?
    pub(super) fn is_rowid_next(&self, idx: &IndexMeta, kpos: usize) -> bool {
        self.tmeta.has_rowid && !idx.unique && kpos == idx.key_columns.len()
    }

    /// The same as [`Self::bounds_key`] for the rowid after the last key column.
    fn bounds_rowid(&self, idx: &IndexMeta, kpos: usize, terms: &[Term<'_>]) -> bool {
        let is_bound = |t: &Term<'_>| matches!(t.kind, TermKind::Range(..)) && self.is_rowid(t.col);
        self.is_rowid_next(idx, kpos) && terms.iter().any(is_bound)
    }

    /// Is it one of the terms [`Self::key_range`] is made from?
    fn is_in_range(&self, idx: &IndexMeta, kpos: usize, t: &Term<'_>) -> bool {
        match (&t.kind, idx.key_columns.get(kpos)) {
            (TermKind::Range(_, v), Some(&Some(cid))) => {
                t.col == SeekCol::Column(cid) && self.index_accepts(idx, kpos, cid, v).is_some()
            }
            (TermKind::Range(..), None) => self.is_rowid_next(idx, kpos) && self.is_rowid(t.col),
            _ => false,
        }
    }

    /// The bounds on the rowid.
    fn bounds_of_rowid(&self, terms: &[Term<'_>]) -> Vec<(BinaryOp, Expr, Affinity)> {
        let bound = |t: &Term<'_>| match &t.kind {
            TermKind::Range(op, v) if self.is_rowid(t.col) => {
                Some((*op, v.expr.clone(), Affinity::Integer))
            }
            _ => None,
        };
        terms.iter().filter_map(bound).collect()
    }

    /// The terms [`Self::key_range`] is made from.
    fn bounds_of_key(
        &self,
        idx: &IndexMeta,
        kpos: usize,
        terms: &[Term<'_>],
    ) -> Vec<(BinaryOp, Expr, Affinity)> {
        if self.is_rowid_next(idx, kpos) {
            return self.bounds_of_rowid(terms);
        }
        let Some(&Some(cid)) = idx.key_columns.get(kpos) else {
            return Vec::new();
        };
        let bound = |t: &Term<'_>| match &t.kind {
            TermKind::Range(op, v) if t.col == SeekCol::Column(cid) => {
                Some((*op, v.expr.clone(), self.index_accepts(idx, kpos, cid, v)?))
            }
            _ => None,
        };
        terms.iter().filter_map(bound).collect()
    }

    /// Bounds on key column `kpos` of an index, or on the rowid after the last one, if there are any.
    fn key_range(
        &self,
        idx: &IndexMeta,
        kpos: usize,
        terms: &[Term<'_>],
        env: &EvalEnv<'_>,
    ) -> Option<(Bound, Bound)> {
        if self.is_rowid_next(idx, kpos) {
            return self.rowid_range(terms);
        }
        let cid = (*idx.key_columns.get(kpos)?)?;
        let coll = env.lookup_collation(&idx.key_collations[kpos]).ok()?;
        let mut low = Bound::Unbounded;
        let mut high = Bound::Unbounded;
        let mut found = false;
        for t in terms {
            let TermKind::Range(op, v) = &t.kind else {
                continue;
            };
            if t.col != SeekCol::Column(cid) {
                continue;
            }
            if let Some(aff) = self.index_accepts(idx, kpos, cid, v) {
                let cv = coerce_seek_value(v.value.clone(), aff);
                narrow_bounds(&mut low, &mut high, *op, cv, Some(coll));
                found = true;
            }
        }
        found.then_some((low, high))
    }

    fn rowid_range(&self, terms: &[Term<'_>]) -> Option<(Bound, Bound)> {
        let mut low = Bound::Unbounded;
        let mut high = Bound::Unbounded;
        let mut found = false;
        for t in terms {
            let TermKind::Range(op, v) = &t.kind else {
                continue;
            };
            if self.is_rowid(t.col) {
                found = true;
                let cv = coerce_seek_value(v.value.clone(), Affinity::Integer);
                narrow_bounds(&mut low, &mut high, *op, cv, None);
            }
        }
        found.then_some((low, high))
    }

    fn rowid_range_hint(&self, terms: &[Term<'_>]) -> Option<TableScanHint> {
        let (low, high) = self.rowid_range(terms)?;
        Some(TableScanHint::RowidRange { low, high })
    }

    /// Range over the leading key of an index, preferring one bounded on both sides.
    fn index_range_hint(&self, terms: &[Term<'_>], env: &EvalEnv<'_>) -> Option<TableScanHint> {
        let mut best: Option<TableScanHint> = None;
        for idx in self.indexes() {
            let Some((low, high)) = self.key_range(idx, 0, terms, env) else {
                continue;
            };
            let bounded = |b: &Bound| !matches!(b, Bound::Unbounded);
            let both = bounded(&low) && bounded(&high);
            if both || best.is_none() {
                best = Some(TableScanHint::IndexRange {
                    index_name: idx.name.clone(),
                    low,
                    high,
                    tails: Tails::default(),
                });
                if both {
                    break;
                }
            }
        }
        best
    }

    fn affinity(&self, col: SeekCol) -> Affinity {
        match col {
            SeekCol::Rowid => Affinity::Integer,
            SeekCol::Column(i) => self.tmeta.columns[i].affinity,
        }
    }

    /// The constant that key column `kpos` of `idx` has to be equal to, ready to be looked up.
    pub(super) fn constant_key(
        &self,
        constants: &Constants<'_>,
        idx: &IndexMeta,
        kpos: usize,
    ) -> Option<SqlValue> {
        let cid = idx.key_columns[kpos]?;
        constants.0.iter().find_map(|t| match &t.kind {
            TermKind::Eq(v) if t.col == SeekCol::Column(cid) && !v.value.is_null() => {
                let aff = self.index_accepts(idx, kpos, cid, v)?;
                Some(coerce_seek_value(v.value.clone(), aff))
            }
            _ => None,
        })
    }

    /// Is it the rowid or the first column of an index?
    fn leads(&self, col: SeekCol) -> bool {
        self.is_rowid(col)
            || matches!(col, SeekCol::Column(i)
                if self.indexes().any(|ix| ix.key_columns[0] == Some(i)))
    }

    /// Hint for `(columns) IN (rows)`: a lookup for each row. A column is `None` if the value
    /// compared is not a column of this table.
    fn row_in_hint(
        &self,
        condition: &Expr,
        columns: &[Option<SeekCol>],
        rhs: &CachedSelect<'_>,
        env: &EvalEnv<'_>,
    ) -> Option<TableScanHint> {
        let mut index = None;
        let mut keys = Vec::new();
        let mut rowids = Vec::new();
        for row in rhs.rows.iter() {
            if row.iter().any(SqlValue::is_null) {
                continue;
            }
            let known = columns.iter().enumerate();
            let terms: Vec<Term<'_>> = known
                .filter_map(|(i, col)| {
                    let value = SeekVal {
                        expr: condition,
                        value: row[i].clone(),
                        aff: rhs.affs.get(i).copied().flatten(),
                        coll: rhs.colls.get(i).cloned().unwrap_or_else(ExprCollation::none),
                        col_on_left: true,
                        null_too: false,
                    };
                    Some(Term {
                        col: (*col)?,
                        kind: TermKind::Eq(value),
                        conj: 0,
                    })
                })
                .collect();
            let of_rowid = columns.iter().position(|c| c.is_some_and(|c| self.is_rowid(c)));
            match of_rowid {
                Some(i) => rowids.extend(rowid_equal_to(&row[i])),
                None => {
                    let TableScanHint::IndexEq { index_name, values } =
                        self.index_eq_hint(&terms, env)?
                    else {
                        return None;
                    };
                    index = Some(index_name);
                    keys.push(values);
                }
            }
        }
        if !rowids.is_empty() {
            rowids.sort_unstable();
            rowids.dedup();
            return Some(TableScanHint::RowidIn { values: rowids });
        }
        Some(match index {
            Some(index_name) => TableScanHint::IndexInKeys { index_name, keys },
            None => TableScanHint::Empty,
        })
    }

    /// Hint for `column IN (values)` compared with affinity `cmp_aff`, if the column can be seeked.
    fn in_hint(
        &self,
        col: SeekCol,
        values: &[SqlValue],
        cmp_aff: Affinity,
        env: &EvalEnv<'_>,
    ) -> Option<TableScanHint> {
        if self.is_rowid(col) {
            let mut rowids: Vec<i64> = values.iter().filter_map(rowid_equal_to).collect();
            rowids.sort_unstable();
            rowids.dedup();
            return Some(TableScanHint::RowidIn { values: rowids });
        }
        let SeekCol::Column(cid) = col else {
            return None;
        };
        let idx = self.leading_index_for_in(cid)?;
        let coll = env.lookup_collation(&idx.key_collations[0]).ok()?;
        if !index_affinity_ok(cmp_aff, self.affinity(col)) {
            return None;
        }
        let mut vals: Vec<SqlValue> = values
            .iter()
            .filter(|v| !v.is_null())
            .map(|v| coerce_seek_value(v.clone(), cmp_aff))
            .collect();
        sort_dedup_values(&mut vals, Some(coll));
        Some(TableScanHint::IndexIn {
            index_name: idx.name.clone(),
            values: vals,
        })
    }
}

pub(super) fn narrow_bounds(
    low: &mut Bound,
    high: &mut Bound,
    op: BinaryOp,
    v: SqlValue,
    coll: Option<&Collation>,
) {
    let take = |b: &mut Bound| std::mem::replace(b, Bound::Unbounded);
    match op {
        BinaryOp::Ge => *low = tighten_low_bound(take(low), Bound::Included(v), coll),
        BinaryOp::Gt => *low = tighten_low_bound(take(low), Bound::Excluded(v), coll),
        BinaryOp::Le => *high = tighten_high_bound(take(high), Bound::Included(v), coll),
        BinaryOp::Lt => *high = tighten_high_bound(take(high), Bound::Excluded(v), coll),
        _ => {}
    }
}

impl CatalogSubqueryRunner<'_> {
    /// Rows of `table` that can satisfy `where_expr`, read through its key or an index and
    /// returned in table order. `None` if nothing but a full scan would find them. Subqueries that
    /// had to run for it are kept in `env`, if it keeps any.
    pub fn candidate_rows(
        &self,
        table: &str,
        alias: &str,
        where_expr: &Expr,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> SqlResult<Option<Vec<ScannedRow>>> {
        let exec = &self.exec;
        let hint = match self.scan_hint(table, alias, where_expr, outer_scopes, env)? {
            TableScanHint::FullScan => return Ok(None),
            TableScanHint::Empty => return Ok(Some(Vec::new())),
            hint => hint,
        };
        exec.catalog
            .scan_table(None, table, &hint, None, exec.options.meter.as_deref())
            .map(Some)
    }
}

impl QueryExec<'_> {
    /// Hint for a query whose `FROM` is a single table (or a prefix of a larger `FROM`, in which
    /// case `names_complete` is false and unknown names are not assumed to be outer columns).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn extract_scan_hint(
        &self,
        schema: Option<&str>,
        tmeta: &TableMeta,
        alias: &str,
        where_expr: &Expr,
        names_complete: bool,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> TableScanHint {
        self.with_seek_target(
            schema,
            tmeta,
            alias,
            where_expr,
            names_complete,
            outer_scopes,
            |target, conjs| self.best_scan_hint(target, conjs, outer_scopes, env),
        )
    }

    /// [`Self::extract_scan_hint`], and which of the conditions, in the order of
    /// [`collect_and_conjuncts`], all rows that the hint describes meet. None for hints that are no
    /// lookup in an index.
    pub(super) fn scan_hint_and_covered(
        &self,
        schema: Option<&str>,
        tmeta: &TableMeta,
        alias: &str,
        where_expr: &Expr,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> (TableScanHint, Vec<usize>) {
        self.with_seek_target(
            schema,
            tmeta,
            alias,
            where_expr,
            true,
            outer_scopes,
            |target, conjs| {
                let mut covered = Vec::new();
                let hint =
                    self.choose_scan_hint(target, conjs, outer_scopes, env, Some(&mut covered));
                (hint, covered)
            },
        )
    }

    /// An index lookup that selects the rows of `where_expr` and no others, if there is one.
    pub(super) fn exact_scan_hint(
        &self,
        schema: Option<&str>,
        tmeta: &TableMeta,
        alias: &str,
        where_expr: &Expr,
        env: &EvalEnv<'_>,
    ) -> Option<TableScanHint> {
        self.with_seek_target(schema, tmeta, alias, where_expr, true, &[], |target, conjs| {
            let mut wanted = 0;
            for (conj, _) in conjs {
                wanted += match conj {
                    Expr::Binary { .. } => 1,
                    Expr::Between { .. } => 2,
                    _ => return None,
                };
            }
            let terms = self.collect_seek_terms(target, conjs, &[], env)?;
            if terms.len() != wanted {
                return None;
            }
            // Every term has to be part of the key.
            let is_eq = |t: &&Term<'_>| matches!(t.kind, TermKind::Eq(_));
            let n = terms.iter().filter(is_eq).count();
            let idx = if n > 0 {
                let (idx, prefix) = target.index_eq_choice(&terms)?;
                // An index may have a column twice, and then use one term for both.
                let keys = idx.key_columns.get(..n)?;
                let repeats = (1..n).any(|i| keys[..i].contains(&keys[i]));
                (prefix.len() == n && !repeats).then_some(idx)?
            } else {
                let accepts = |idx: &&IndexMeta| target.bounds_key(idx, 0, &terms);
                target.indexes().find(accepts)?
            };
            if !terms.iter().all(|t| is_eq(&t) || target.is_in_range(idx, n, t)) {
                return None;
            }
            if n > 0 {
                return target.index_eq_hint(&terms, env);
            }
            let (low, high) = target.key_range(idx, 0, &terms, env)?;
            Some(TableScanHint::IndexRange {
                index_name: idx.name.clone(),
                low,
                high,
                tails: Tails::default(),
            })
        })
    }

    /// The hint [`Self::extract_scan_hint`] would give for every run of a correlated subquery, if
    /// it is a lookup in the table or in one index.
    pub(super) fn fixed_seek(
        &self,
        schema: Option<&str>,
        tmeta: &TableMeta,
        alias: &str,
        where_expr: &Expr,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> Option<FixedSeek> {
        self.with_seek_target(
            schema,
            tmeta,
            alias,
            where_expr,
            true,
            outer_scopes,
            |target, conjs| {
                let terms = self.seek_terms(target, conjs, outer_scopes, env, true)?;
                let on_rowid = terms.iter().find_map(|t| match &t.kind {
                    TermKind::Eq(v) if target.is_rowid(t.col) => Some(v),
                    _ => None,
                });
                if let Some(v) = on_rowid {
                    let rowid = Bound::Included(SqlValue::Null);
                    return (!v.null_too).then(|| FixedSeek {
                        hint: TableScanHint::RowidRange {
                            low: rowid.clone(),
                            high: rowid,
                        },
                        keys: vec![(0, v.expr.clone(), Affinity::Integer)],
                        bounds: Vec::new(),
                        collation: None,
                        covered: covered(&terms, conjs, |t| {
                            matches!(&t.kind, TermKind::Eq(used) if std::ptr::eq(used, v))
                        }),
                    });
                }
                if terms
                    .iter()
                    .any(|t| matches!(t.kind, TermKind::In(_)) && target.is_rowid(t.col))
                {
                    return None;
                }
                if let Some((idx, prefix)) = target.index_eq_choice(&terms) {
                    let mut keys = Vec::new();
                    for (i, (v, aff)) in prefix.iter().enumerate() {
                        let constant = expr_is_seek_const(v.expr, self.options, &|_| false);
                        if v.null_too || (constant && v.value.is_null()) {
                            return None;
                        }
                        if !constant {
                            keys.push((i, v.expr.clone(), *aff));
                        }
                    }
                    return Some(FixedSeek {
                        hint: target.index_eq_hint(&terms, env)?,
                        keys,
                        bounds: target.bounds_of_key(idx, prefix.len(), &terms),
                        collation: idx.key_collations.get(prefix.len()).cloned(),
                        covered: covered(&terms, conjs, |t| match &t.kind {
                            TermKind::Eq(v) => prefix.iter().any(|(used, _)| std::ptr::eq(*used, v)),
                            _ => target.is_in_range(idx, prefix.len(), t),
                        }),
                    });
                }
                // Other conditions may have a better use.
                let simple = |(e, _): &TaggedConj<'_>| match e {
                    Expr::Binary { op, .. } => *op != BinaryOp::Or,
                    Expr::Between { .. } => true,
                    _ => false,
                };
                if !conjs.iter().all(simple) {
                    return None;
                }
                if let Some(hint) = target.rowid_range_hint(&terms) {
                    return Some(FixedSeek {
                        hint,
                        keys: Vec::new(),
                        bounds: target.bounds_of_rowid(&terms),
                        collation: None,
                        covered: covered(&terms, conjs, |t| {
                            matches!(t.kind, TermKind::Range(..)) && target.is_rowid(t.col)
                        }),
                    });
                }
                let hint = target.index_range_hint(&terms, env)?;
                let TableScanHint::IndexRange { index_name, .. } = &hint else {
                    return None;
                };
                let idx = target.indexes().find(|idx| idx.name == *index_name)?;
                Some(FixedSeek {
                    keys: Vec::new(),
                    bounds: target.bounds_of_key(idx, 0, &terms),
                    collation: idx.key_collations.first().cloned(),
                    covered: covered(&terms, conjs, |t| target.is_in_range(idx, 0, t)),
                    hint,
                })
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_seek_target<R>(
        &self,
        schema: Option<&str>,
        tmeta: &TableMeta,
        alias: &str,
        where_expr: &Expr,
        names_complete: bool,
        outer_scopes: &[EvalScope<'_>],
        f: impl FnOnce(&SeekTarget<'_>, &[TaggedConj<'_>]) -> R,
    ) -> R {
        let is_alias = |c: &ColumnRef| {
            c.table
                .as_ref()
                .is_none_or(|t| t.name.eq_ignore_ascii_case(alias))
        };
        let col = |c: &ColumnRef, _: usize| -> Option<SeekCol> {
            if !is_alias(c) {
                return None;
            }
            let name = c.column.name.as_str();
            if let Some(i) = tmeta
                .columns
                .iter()
                .position(|m| m.name.eq_ignore_ascii_case(name))
            {
                return Some(SeekCol::Column(i));
            }
            (tmeta.has_rowid && is_rowid_name(name)).then_some(SeekCol::Rowid)
        };
        let outer = |c: &ColumnRef, _: usize| -> bool {
            if !names_complete || outer_scopes.is_empty() || c.schema.is_some() {
                return false;
            }
            if c.table.is_some() {
                return !is_alias(c);
            }
            let name = c.column.name.as_str();
            !is_rowid_name(name)
                && !tmeta
                    .columns
                    .iter()
                    .any(|m| m.name.eq_ignore_ascii_case(name))
        };
        // Few conditions need them.
        let (local, scopes) = (OnceCell::new(), OnceCell::new());
        let all_scopes = || {
            let scopes = scopes.get_or_init(|| {
                let local = local.get_or_init(|| Self::build_table_rel_meta(tmeta, alias));
                let mut scopes = outer_scopes.to_vec();
                scopes.push(EvalScope::simple(&local.columns, &[]));
                scopes
            });
            scopes.as_slice()
        };
        let pk = if tmeta.has_rowid {
            None
        } else {
            self.catalog
                .get_without_rowid_pk(schema, &tmeta.name)
                .ok()
                .flatten()
        };
        let mut conjuncts = Vec::new();
        collect_and_conjuncts(where_expr, &mut conjuncts);
        let tagged: Vec<TaggedConj<'_>> = conjuncts.into_iter().map(|e| (e, 0)).collect();
        let target = SeekTarget {
            tmeta,
            pk: pk.as_ref(),
            col: &col,
            outer: &outer,
            all_scopes: &all_scopes,
            estimated_rows: self.catalog.estimate_table_rows(schema, &tmeta.name),
        };
        f(&target, &tagged)
    }

    /// Most selective hint implied by the conjunction of `conjs`.
    pub(super) fn best_scan_hint(
        &self,
        target: &SeekTarget<'_>,
        conjs: &[TaggedConj<'_>],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> TableScanHint {
        self.choose_scan_hint(target, conjs, outer_scopes, env, None)
    }

    /// [`Self::best_scan_hint`]. Puts in `met` which of the conditions all rows of a lookup in an
    /// index meet.
    fn choose_scan_hint(
        &self,
        target: &SeekTarget<'_>,
        conjs: &[TaggedConj<'_>],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
        met: Option<&mut Vec<usize>>,
    ) -> TableScanHint {
        let Some(terms) = self.collect_seek_terms(target, conjs, outer_scopes, env) else {
            return TableScanHint::Empty;
        };

        for t in &terms {
            if let (TermKind::Eq(v), true) = (&t.kind, target.is_rowid(t.col)) {
                return match rowid_equal_to(&v.value) {
                    Some(i) => TableScanHint::RowidRange {
                        low: Bound::Included(SqlValue::Int(i)),
                        high: Bound::Included(SqlValue::Int(i)),
                    },
                    None => TableScanHint::Empty,
                };
            }
        }
        for t in &terms {
            if let (TermKind::In(vals), true) = (&t.kind, target.is_rowid(t.col)) {
                if let Some(h) = target.in_hint(t.col, vals, target.affinity(t.col), env) {
                    return h;
                }
            }
        }
        let prefixes = self.prefix_terms(target, conjs, outer_scopes, env);
        let with_prefixes = |hint: &dyn Fn(&[Term<'_>]) -> Option<TableScanHint>| {
            self.hint_with_prefixes(target, &terms, &prefixes, hint)
        };
        if let Some(mut h) = with_prefixes(&|terms| target.index_eq_hint(terms, env)) {
            if let Some(met) = met {
                *met = target.met_by_index(&h, &terms, conjs);
            }
            self.add_tails(&mut h, target, conjs, outer_scopes);
            return h;
        }
        for t in &terms {
            if let TermKind::In(vals) = &t.kind {
                if let Some(h) = target.in_hint(t.col, vals, target.affinity(t.col), env) {
                    if let Some(met) = met {
                        met.push(t.conj);
                    }
                    return h;
                }
            }
        }
        if let Some((h, is_exact)) = self.in_select_hint(target, conjs, env) {
            if let (Some(met), Some(conj)) = (met, is_exact) {
                met.push(conj);
            }
            return h;
        }
        if let Some(h) = self.or_union_hint(target, conjs, outer_scopes, env) {
            return h;
        }
        let range = target
            .rowid_range_hint(&terms)
            .or_else(|| with_prefixes(&|terms| target.index_range_hint(terms, env)));
        if let (Some(met), Some(range)) = (met, &range) {
            *met = target.met_by_index(range, &terms, conjs);
        }
        let mut range = range.unwrap_or(TableScanHint::FullScan);
        self.add_tails(&mut range, target, conjs, outer_scopes);
        range
    }

    /// The hint for `terms`, or for them and `prefixes` if that finds fewer rows.
    fn hint_with_prefixes<'q>(
        &self,
        target: &SeekTarget<'_>,
        terms: &[Term<'q>],
        prefixes: &[Term<'q>],
        hint: &dyn Fn(&[Term<'_>]) -> Option<TableScanHint>,
    ) -> Option<TableScanHint> {
        let plain = hint(terms);
        if prefixes.is_empty() {
            return plain;
        }
        let narrowed = hint(&[terms, prefixes].concat());
        // Patterns match blobs too, which come after all text.
        let (low, high) = (Bound::Included(SqlValue::Blob(Box::new([]))), Bound::Unbounded);
        let blobs = match &narrowed {
            Some(TableScanHint::IndexRange { index_name, .. }) => TableScanHint::IndexRange {
                index_name: index_name.clone(),
                low,
                high,
                tails: Tails::default(),
            },
            Some(TableScanHint::IndexEqRange {
                index_name, values, ..
            }) => TableScanHint::IndexEqRange {
                index_name: index_name.clone(),
                values: values.clone(),
                low,
                high,
                tails: Tails::default(),
            },
            _ => return plain,
        };
        let count = |hint: &TableScanHint| {
            let (name, meter) = (&target.tmeta.name, self.options.meter.as_deref());
            self.catalog.count_hinted_rows(None, name, hint, meter).ok()?
        };
        if count(&blobs) != Some(0) {
            return plain;
        }
        if plain.is_none() {
            let is_most = |n: u64| {
                let all = target.estimated_rows.unwrap_or(0);
                n.saturating_mul(LOOKUP_COST_ROWS) > all.max(MIN_ROWS_FOR_SEEK_LIST)
            };
            if narrowed.as_ref().and_then(count).is_none_or(is_most) {
                return None;
            }
        }
        narrowed
    }

    /// The range of the text that `column LIKE 'abc%'` can match, for every collation that an index
    /// on the column may have.
    fn prefix_terms<'q>(
        &self,
        target: &SeekTarget<'_>,
        conjs: &[TaggedConj<'q>],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> Vec<Term<'q>> {
        let mut terms = Vec::new();
        if env.fn_ctx.encoding != TextEncoding::Utf8 {
            return terms;
        }
        for (i, &(conj, tag)) in conjs.iter().enumerate() {
            let Expr::Like {
                op: op @ (LikeOperator::Like | LikeOperator::Glob),
                not: false,
                left,
                right,
                escape,
                ilike,
                ..
            } = conj
            else {
                continue;
            };
            let col = match left.as_ref() {
                Expr::Column(c) => (target.col)(c, tag),
                _ => None,
            };
            let Some(col @ SeekCol::Column(cid)) = col else {
                continue;
            };
            let is_key = |ix: &IndexMeta| ix.key_columns.contains(&Some(cid));
            if target.affinity(col) != Affinity::Text || !target.indexes().any(is_key) {
                continue;
            }
            let info = match op {
                LikeOperator::Glob if escape.is_some() => continue,
                LikeOperator::Glob => GLOB_INFO,
                _ if *ilike || !self.options.case_sensitive_like => LIKE_INFO,
                _ => LIKE_CASE_SENSITIVE_INFO,
            };
            let constant = |e: &Expr| {
                let is_fixed = expr_is_seek_const(e, self.options, &|c| (target.outer)(c, tag));
                is_fixed.then(|| eval_expr(e, outer_scopes, env).ok()).flatten()
            };
            let Some(pattern) = constant(right) else {
                continue;
            };
            let escape = match escape.as_deref().map(constant) {
                Some(None) => continue,
                Some(escape) => escape,
                None => None,
            };
            if value_byte_len(&pattern) > env.fn_ctx.limits.max_like_pattern_length {
                continue;
            }
            let is_builtin = |name: &&str| {
                let found = self.options.collations.find(name);
                matches!(found, Some(Collation::Builtin { .. }))
            };
            for collation in ["NOCASE", "BINARY"].into_iter().filter(is_builtin) {
                let no_case = collation == "NOCASE";
                let Some((low, high)) = prefix_bounds(&pattern, escape.as_ref(), info, no_case)
                else {
                    continue;
                };
                for (op, value) in [(BinaryOp::Ge, low), (BinaryOp::Lt, high)] {
                    let value = SeekVal {
                        expr: right,
                        value,
                        aff: None,
                        coll: ExprCollation::explicit(collation.to_string()),
                        col_on_left: true,
                        null_too: false,
                    };
                    terms.push(Term {
                        col,
                        kind: TermKind::Range(op, value),
                        conj: i,
                    });
                }
            }
        }
        terms
    }

    /// Comparisons of a column with a scan-constant value. Returns `None` if one of them can
    /// never be true (`x = NULL`).
    pub(super) fn collect_seek_terms<'q>(
        &self,
        target: &SeekTarget<'_>,
        conjs: &[TaggedConj<'q>],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> Option<Vec<Term<'q>>> {
        self.seek_terms(target, conjs, outer_scopes, env, false)
    }

    /// The comparisons with constants among `conjs`; none if one of them can never be true.
    pub(super) fn constants<'q>(
        &self,
        target: &SeekTarget<'_>,
        conjs: &[TaggedConj<'q>],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> Constants<'q> {
        let terms = self.collect_seek_terms(target, conjs, outer_scopes, env);
        Constants(terms.unwrap_or_default())
    }

    /// With `any_value` the values do not matter: those that are NULL now may be others later.
    fn seek_terms<'q>(
        &self,
        target: &SeekTarget<'_>,
        conjs: &[TaggedConj<'q>],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
        any_value: bool,
    ) -> Option<Vec<Term<'q>>> {
        let column = |e: &Expr, tag: usize| match e {
            Expr::Column(c) => (target.col)(c, tag),
            _ => None,
        };
        let seek_val = |e: &'q Expr, tag: usize, col_on_left: bool| -> Option<SeekVal<'q>> {
            if !expr_is_seek_const(e, self.options, &|c| (target.outer)(c, tag)) {
                return None;
            }
            Some(SeekVal {
                expr: e,
                value: eval_expr(e, outer_scopes, env).ok()?,
                aff: expr_affinity(e, outer_scopes),
                coll: expr_collation(e, outer_scopes),
                col_on_left,
                null_too: false,
            })
        };

        let mut terms = Vec::new();
        for (i, &(conj, tag)) in conjs.iter().enumerate() {
            match conj {
                Expr::Binary {
                    op, left, right, ..
                } if matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::Is
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge
                ) =>
                {
                    let as_term = |col_e: &Expr, val_e: &'q Expr, op: BinaryOp, on_left: bool| {
                        let col = column(col_e, tag)?;
                        Some((col, op, seek_val(val_e, tag, on_left)?))
                    };
                    // `x IS TRUE` holds for more than one value.
                    if *op == BinaryOp::Is && truth_keyword(right).is_some() {
                        continue;
                    }
                    let Some((col, op, mut val)) = as_term(left, right, *op, true)
                        .or_else(|| as_term(right, left, flip_cmp(*op), false))
                    else {
                        continue;
                    };
                    if val.value.is_null() && !any_value {
                        if op == BinaryOp::Is {
                            continue;
                        }
                        return None;
                    }
                    val.null_too = op == BinaryOp::Is;
                    let kind = if matches!(op, BinaryOp::Eq | BinaryOp::Is) {
                        TermKind::Eq(val)
                    } else {
                        TermKind::Range(op, val)
                    };
                    terms.push(Term { col, kind, conj: i });
                }
                Expr::Between {
                    not: false,
                    operand,
                    low,
                    high,
                    ..
                } => {
                    let Some(col) = column(operand, tag) else {
                        continue;
                    };
                    for (bound, op) in [(low, BinaryOp::Ge), (high, BinaryOp::Le)] {
                        if let Some(val) = seek_val(bound, tag, true) {
                            if val.value.is_null() && !any_value {
                                return None;
                            }
                            terms.push(Term {
                                col,
                                kind: TermKind::Range(op, val),
                                conj: i,
                            });
                        }
                    }
                }
                Expr::InList {
                    not: false,
                    operand,
                    items,
                    ..
                } if !items.is_empty() => {
                    let Some(col) = column(operand, tag) else {
                        continue;
                    };
                    // `IN (list)` compares with the left operand's affinity and collation alone.
                    let vals: Option<Vec<SqlValue>> = items
                        .iter()
                        .map(|it| {
                            seek_val(it, tag, true)
                                .filter(|v| !v.coll.explicit)
                                .map(|v| v.value)
                        })
                        .collect();
                    if let Some(vals) = vals {
                        if vals.iter().all(SqlValue::is_null) {
                            return None;
                        }
                        terms.push(Term {
                            col,
                            kind: TermKind::In(vals),
                            conj: i,
                        });
                    }
                }
                _ => {}
            }
        }
        Some(terms)
    }

    /// `column IN (SELECT ...)` where the subquery references nothing outside itself. Its rows are
    /// kept in `env`'s subquery cache, which the later `WHERE` evaluation reads. The condition is
    /// returned too if the hint describes the rows that meet it and no others.
    fn in_select_hint(
        &self,
        target: &SeekTarget<'_>,
        conjs: &[TaggedConj<'_>],
        env: &EvalEnv<'_>,
    ) -> Option<(TableScanHint, Option<usize>)> {
        let est = target.estimated_rows?;
        if est < MIN_ROWS_FOR_SEEK_LIST {
            return None;
        }
        for (i, &(conj, tag)) in conjs.iter().enumerate() {
            let Expr::InSelect {
                not: false,
                operand,
                select,
                ..
            } = conj
            else {
                continue;
            };
            let is_too_long = || {
                unfiltered_source_table(select).is_some_and(|(schema, name)| {
                    let inner = self.catalog.estimate_table_rows(schema, name);
                    inner.is_none_or(|n| n.saturating_mul(SEEK_COST_ROWS) > est)
                })
            };
            let c = match operand.as_ref() {
                Expr::Column(c) => c,
                Expr::Vector { items, .. } => {
                    let columns: Vec<Option<SeekCol>> = items
                        .iter()
                        .map(|e| match e {
                            Expr::Column(c) => (target.col)(c, tag),
                            _ => None,
                        })
                        .collect();
                    if !columns.iter().flatten().any(|&c| target.leads(c)) || is_too_long() {
                        continue;
                    }
                    let Ok(Some(rhs)) = env.get_cached_select(select, (target.all_scopes)(), false)
                    else {
                        continue;
                    };
                    if rhs.cols.len() == items.len()
                        && seek_list_is_cheaper(rhs.rows.len(), Some(est))
                    {
                        if let Some(h) = target.row_in_hint(conj, &columns, &rhs, env) {
                            let is_exact = is_row_lookup(&h, &columns)
                                && !rhs.colls.iter().any(|c| c.explicit);
                            return Some((h, is_exact.then_some(i)));
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            let Some(col) = (target.col)(c, tag) else {
                continue;
            };
            let seekable = target.is_rowid(col)
                || matches!(col, SeekCol::Column(i) if target.leading_index_for_in(i).is_some());
            if !seekable || is_too_long() {
                continue;
            }
            let Ok(Some(rhs)) = env.cached_select_column(select, (target.all_scopes)()) else {
                continue;
            };
            if rhs.explicit_collation || !seek_list_is_cheaper(rhs.values.len(), Some(est)) {
                continue;
            }
            let cmp_aff = comparison_affinity(rhs.affinity, Some(target.affinity(col)));
            if let Some(h) = target.in_hint(col, &rhs.values, cmp_aff, env) {
                return Some((h, None));
            }
        }
        None
    }

    /// `a = 1 OR b = 2`: the union of point lookups, if every branch has one.
    fn or_union_hint(
        &self,
        target: &SeekTarget<'_>,
        conjs: &[TaggedConj<'_>],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> Option<TableScanHint> {
        for &(conj, tag) in conjs {
            if !matches!(
                conj,
                Expr::Binary {
                    op: BinaryOp::Or,
                    ..
                }
            ) {
                continue;
            }
            let mut branches = Vec::new();
            flatten_or(conj, &mut branches);
            let hints: Option<Vec<TableScanHint>> = branches
                .into_iter()
                .map(|b| {
                    let mut parts = Vec::new();
                    collect_and_conjuncts(b, &mut parts);
                    let tagged: Vec<TaggedConj<'_>> = parts.into_iter().map(|e| (e, tag)).collect();
                    let h = self.best_scan_hint(target, &tagged, outer_scopes, env);
                    (hint_rank(&h) == 0).then_some(h)
                })
                .collect();
            if let Some(mut hints) = hints {
                hints.retain(|h| !matches!(h, TableScanHint::Empty));
                return Some(match hints.len() {
                    0 => TableScanHint::Empty,
                    1 => hints.remove(0),
                    _ => TableScanHint::Union { hints },
                });
            }
        }
        None
    }
}
