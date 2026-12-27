//! Scans that deliver rows in `ORDER BY` order, so that a `LIMIT` can end them early.

use xdb_core::value::{mem_compare, Collation};

use super::{
    expr_contains_aggregate, expr_contains_window, is_rowid_column_ref, match_table_col_ref,
    OrderingTerm, QueryExec, RowOrder, SelectCore, SqlValue, TableScanHint,
};
use crate::catalog::{IndexMeta, TableMeta};

/// Rows visited in index order, with a lookup in the table for each, before giving up on a table
/// of unknown size.
const WALK_ROWS_WITHOUT_ESTIMATE: u64 = 1024;
/// Visiting a row through an index costs about as much as this many rows of a full scan.
const WALK_COST_ROWS: u64 = 8;

/// Rows needed from the start of a sorted scan.
pub(super) struct FirstRows<'t> {
    pub order: RowOrder<'t>,
    pub collation: &'t Collation,
    pub cap: usize,
    /// The scan order is all there is to `ORDER BY`. If not, later terms decide between rows with
    /// equal keys, so all rows whose key equals the last one are needed too.
    pub exact: bool,
}

impl FirstRows<'_> {
    /// Does `key` sort after `last`, the key of the last row needed? Keys arrive in order.
    pub fn is_past(&self, key: &SqlValue, last: &SqlValue) -> bool {
        mem_compare(key, last, Some(self.collation)).is_ne()
    }
}

impl QueryExec<'_> {
    /// Collation to sort by, if the scans can: it is built in, and `NULL` sorts as the lowest
    /// value. No later term may need all rows to be computed.
    pub(super) fn scan_order_collation(
        &self,
        terms: &[OrderingTerm],
        name: &str,
        desc: bool,
        nulls_first: bool,
    ) -> Option<&Collation> {
        let needs_all_rows = |t: &OrderingTerm| {
            expr_contains_aggregate(&t.expr, self.options) || expr_contains_window(&t.expr)
        };
        if nulls_first == desc || terms.iter().any(needs_all_rows) {
            return None;
        }
        self.options
            .collations
            .find(name)
            .filter(|c| matches!(c, Collation::Builtin { .. }))
    }

    /// The first `cap` rows by `terms`, as rows of one table in the order of one of its columns.
    pub(super) fn first_rows_of_table<'t>(
        &'t self,
        core: &'t SelectCore,
        terms: &'t [OrderingTerm],
        cap: usize,
        tmeta: &'t TableMeta,
        alias: &str,
    ) -> Option<FirstRows<'t>> {
        let (first, rest) = terms.split_first()?;
        let term = self.order_term(core, first)?;
        let (column, own) = if tmeta.has_rowid && is_rowid_column_ref(term.expr, tmeta, alias) {
            (None, "BINARY")
        } else {
            let cid = match_table_col_ref(term.expr, tmeta, alias)?;
            (Some(cid), tmeta.columns[cid].collation.as_str())
        };
        let order = RowOrder {
            column,
            collation: term.collation.filter(|_| column.is_some()).unwrap_or(own),
            desc: term.desc,
        };
        Some(FirstRows {
            collation: self.scan_order_collation(
                terms,
                order.collation,
                term.desc,
                term.nulls_first,
            )?,
            order,
            cap,
            exact: rest.is_empty() || is_rowid(tmeta, column),
        })
    }
}

/// Is this column (`None` for the rowid itself) the rowid?
pub(super) fn is_rowid(tmeta: &TableMeta, column: Option<usize>) -> bool {
    column.is_none() || column == tmeta.ipk_column
}

/// The scan that yields the rows of `hint` in the given order, if there is one.
pub(super) fn hint_in_order(
    tmeta: &TableMeta,
    hint: &TableScanHint,
    order: &RowOrder<'_>,
) -> Option<TableScanHint> {
    if !tmeta.has_rowid {
        return None;
    }
    let by_rowid = is_rowid(tmeta, order.column);
    // Is column `n` of the index the one to sort by? The rowid follows the last key column.
    let sorts = |ix: &IndexMeta, n: usize| match ix.key_columns.get(n) {
        Some(key) => {
            key.is_some()
                && *key == order.column
                && ix.key_collations[n].eq_ignore_ascii_case(order.collation)
        }
        None => by_rowid && n > 0,
    };
    let named = |name: &str| tmeta.indexes.iter().find(|ix| ix.name == *name);
    match hint {
        TableScanHint::FullScan
        | TableScanHint::RowidRange { .. }
        | TableScanHint::RowidIn { .. }
            if by_rowid =>
        {
            Some(hint.clone())
        }
        TableScanHint::FullScan => tmeta
            .indexes
            .iter()
            .filter(|ix| !ix.partial && sorts(ix, 0))
            .min_by_key(|ix| ix.key_columns.len())
            .map(|ix| TableScanHint::IndexOrder {
                index_name: ix.name.clone(),
                desc: order.desc,
                limit: usize::MAX,
            }),
        TableScanHint::IndexRange { index_name, .. } => named(index_name)
            .is_some_and(|ix| sorts(ix, 0))
            .then(|| hint.clone()),
        TableScanHint::IndexEqRange {
            index_name, values, ..
        } => named(index_name)
            .is_some_and(|ix| sorts(ix, values.len()))
            .then(|| hint.clone()),
        TableScanHint::IndexEq { index_name, values }
        | TableScanHint::IndexIn { index_name, values } => {
            let n = values.len();
            if n == 0 || (n > 1 && matches!(hint, TableScanHint::IndexIn { .. })) {
                return None;
            }
            let chosen = named(index_name)?;
            // Another index may start with the same columns and then have the right one.
            let same_start = |ix: &IndexMeta| {
                !ix.partial
                    && ix.key_columns.len() >= n
                    && ix.key_columns[..n] == chosen.key_columns[..n]
                    && ix.key_collations[..n]
                        .iter()
                        .zip(&chosen.key_collations)
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
            };
            std::iter::once(chosen)
                .chain(&tmeta.indexes)
                .find(|ix| same_start(ix) && sorts(ix, n))
                .map(|ix| TableScanHint::IndexEq {
                    index_name: ix.name.clone(),
                    values: values.clone(),
                })
        }
        _ => None,
    }
}

/// If a walk of this whole index is given up, a table scan and a sort take its place, and rows with
/// equal keys have to come in the same order: other `OFFSET`s of the same query may not give up.
/// In an index on the sorted column alone they are in rowid order. Returns whether it is reversed,
/// or `None` if other columns of the index come before the rowid.
pub(super) fn ties_reversed(
    tmeta: &TableMeta,
    index_name: &str,
    order: &RowOrder<'_>,
) -> Option<bool> {
    let ix = tmeta.indexes.iter().find(|ix| ix.name == *index_name)?;
    (ix.key_columns.len() == 1).then(|| ix.key_desc.first() != Some(&order.desc))
}

/// Rows to visit at most before the unordered way becomes the better bet. Only a walk of a whole
/// index can turn out worse, when few of its rows are wanted.
pub(super) fn walk_budget(hint: &TableScanHint, estimated_rows: Option<u64>) -> u64 {
    match hint {
        TableScanHint::IndexOrder { .. } => {
            estimated_rows.map_or(WALK_ROWS_WITHOUT_ESTIMATE, |n| (n / WALK_COST_ROWS).max(64))
        }
        _ => u64::MAX,
    }
}
