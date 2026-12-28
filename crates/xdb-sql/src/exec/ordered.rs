//! Scans that deliver rows in `ORDER BY` order, so that a `LIMIT` can end them early.

use std::cmp::Ordering;

use xdb_core::value::{mem_compare, Collation};

use super::planner::LOOKUP_COST_ROWS;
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

impl QueryExec<'_> {
    /// Does a walk by `hint`, which has the order of the first term, have the order of all `terms`
    /// too? The terms after the first have to be the next columns of its index. Rows that are equal
    /// by all terms have to come in table order, or there must be none because the rowid or all of
    /// the primary key are terms.
    pub(super) fn walk_has_order(
        &self,
        core: &SelectCore,
        terms: &[OrderingTerm],
        tmeta: &TableMeta,
        pk: Option<&IndexMeta>,
        alias: &str,
        hint: &TableScanHint,
    ) -> bool {
        let (name, fixed) = match hint {
            TableScanHint::FullScan => match pk {
                Some(pk) => (&pk.name, 0),
                None => return false,
            },
            TableScanHint::IndexOrder { index_name, .. }
            | TableScanHint::IndexRange { index_name, .. } => (index_name, 0),
            TableScanHint::IndexEq { index_name, values }
            | TableScanHint::IndexEqRange {
                index_name, values, ..
            } => (index_name, values.len()),
            _ => return false,
        };
        let Some(ix) = tmeta.indexes.iter().chain(pk).find(|ix| ix.name == *name) else {
            return false;
        };
        if ix.partial || !tmeta.has_rowid && pk.is_none() {
            return false;
        }
        let is_pk = pk.is_some_and(|pk| std::ptr::eq(pk, ix));
        let mut backward = None;
        for (at, term) in (fixed..).zip(terms) {
            let Some(term) = self.order_term(core, term) else {
                return false;
            };
            // The rowid follows the last key column.
            let is_last = at == ix.key_columns.len();
            if is_last && is_pk {
                return true;
            }
            let key = ix.key_columns.get(at).copied();
            let against = term.desc != ix.key_desc.get(at).copied().unwrap_or(false);
            if *backward.get_or_insert(against) != against {
                return false;
            }
            if tmeta.has_rowid && is_rowid_column_ref(term.expr, tmeta, alias) {
                return is_last || key.is_some_and(|key| key.is_some() && is_rowid(tmeta, key));
            }
            let Some(column) = match_table_col_ref(term.expr, tmeta, alias) else {
                return false;
            };
            let collation = term
                .collation
                .unwrap_or(tmeta.columns[column].collation.as_str());
            let is_builtin = matches!(
                self.options.collations.find(collation),
                Some(Collation::Builtin { .. })
            );
            if key != Some(Some(column))
                || !ix.key_collations[at].eq_ignore_ascii_case(collation)
                || !is_builtin
                || term.nulls_first == term.desc
            {
                return false;
            }
        }
        fixed + terms.len() == ix.key_columns.len() && (is_pk || backward == Some(false))
    }

    /// The walk of a whole index that has the order of all `terms`, of which there are several.
    pub(super) fn index_with_order(
        &self,
        core: &SelectCore,
        terms: &[OrderingTerm],
        tmeta: &TableMeta,
        pk: Option<&IndexMeta>,
        alias: &str,
    ) -> Option<TableScanHint> {
        if terms.len() < 2 {
            return None;
        }
        let of_index = tmeta.indexes.iter().map(|ix| TableScanHint::IndexOrder {
            index_name: ix.name.clone(),
            desc: false,
            limit: usize::MAX,
        });
        pk.map(|_| TableScanHint::FullScan)
            .into_iter()
            .chain(of_index)
            .find(|hint| self.walk_has_order(core, terms, tmeta, pk, alias, hint))
    }
}

/// Is this column (`None` for the rowid itself) the rowid?
pub(super) fn is_rowid(tmeta: &TableMeta, column: Option<usize>) -> bool {
    column.is_none() || column == tmeta.ipk_column
}

/// The scan that yields the rows of `hint` in the given order, if there is one. A table without
/// rowids needs its primary key for that: `FullScan` is a walk of it then.
pub(super) fn hint_in_order(
    tmeta: &TableMeta,
    pk: Option<&IndexMeta>,
    hint: &TableScanHint,
    order: &RowOrder<'_>,
) -> Option<TableScanHint> {
    if !tmeta.has_rowid && pk.is_none() {
        return None;
    }
    let by_rowid = tmeta.has_rowid && is_rowid(tmeta, order.column);
    // Is column `n` of the index the one to sort by? The rowid follows the last key column.
    let sorts = |ix: &IndexMeta, n: usize| match ix.key_columns.get(n) {
        Some(key) => {
            key.is_some()
                && *key == order.column
                && ix.key_collations[n].eq_ignore_ascii_case(order.collation)
        }
        None => by_rowid && n > 0,
    };
    let named = |name: &str| tmeta.indexes.iter().chain(pk).find(|ix| ix.name == *name);
    match hint {
        TableScanHint::FullScan if pk.is_some_and(|pk| sorts(pk, 0)) => Some(hint.clone()),
        TableScanHint::FullScan
        | TableScanHint::RowidRange { .. }
        | TableScanHint::RowidIn { .. }
            if by_rowid =>
        {
            Some(hint.clone())
        }
        // Without rowids, there is no way back to the order of the table between equal keys.
        TableScanHint::FullScan => index_in_order(tmeta, order, !tmeta.has_rowid),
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
                .chain(pk)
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

/// The walk of a whole index that yields all rows in the given order.
pub(super) fn index_in_order(
    tmeta: &TableMeta,
    order: &RowOrder<'_>,
    has_one_column: bool,
) -> Option<TableScanHint> {
    tmeta
        .indexes
        .iter()
        .filter(|ix| {
            !ix.partial
                && order.column.is_some()
                && ix.key_columns.first() == Some(&order.column)
                && ix.key_collations[0].eq_ignore_ascii_case(order.collation)
                && (ix.key_columns.len() == 1 || !has_one_column)
        })
        .min_by_key(|ix| ix.key_columns.len())
        .map(|ix| TableScanHint::IndexOrder {
            index_name: ix.name.clone(),
            desc: order.desc,
            limit: usize::MAX,
        })
}

/// If a walk of this whole index is given up, a table scan and a sort take its place, and rows with
/// equal keys have to come in the same order: other `OFFSET`s of the same query may not give up.
/// In an index on the sorted column alone they are in table order. Returns whether it is reversed,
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

/// The column an index lookup sorts its rows by before the rowid, if any, with the collation and
/// whether that is descending.
pub(super) type LookupOrder<'t> = Option<(usize, &'t Collation, bool)>;

impl QueryExec<'_> {
    /// The order of the rows `hint` finds in an index. `None` if it is not simple, or if `hint`
    /// looks for a single value of the column of `order`.
    pub(super) fn order_of_lookup(
        &self,
        tmeta: &TableMeta,
        hint: &TableScanHint,
        order: &RowOrder<'_>,
    ) -> Option<LookupOrder<'_>> {
        if !tmeta.has_rowid {
            return None;
        }
        let (name, fixed, has_range) = match hint {
            TableScanHint::IndexEq { index_name, values } => (index_name, values.len(), false),
            TableScanHint::IndexRange { index_name, .. } => (index_name, 0, true),
            TableScanHint::IndexEqRange {
                index_name, values, ..
            } => (index_name, values.len(), true),
            _ => return None,
        };
        let ix = tmeta.indexes.iter().find(|ix| ix.name == *name)?;
        let (fixed, rest) = ix.key_columns.split_at_checked(fixed)?;
        if order.column.is_some() && fixed.contains(&order.column) {
            return None;
        }
        let n = fixed.len();
        match rest {
            [] => Some(None),
            [Some(column)] if has_range => {
                let collation = self.options.collations.find(&ix.key_collations[n])?;
                Some(Some((*column, collation, ix.key_desc[n])))
            }
            _ => None,
        }
    }
}

/// Put rows in the order of a lookup.
pub(super) fn sort_like_lookup(
    order: &LookupOrder<'_>,
    rowids: Vec<Option<i64>>,
    rows: Vec<Vec<SqlValue>>,
) -> Vec<Vec<SqlValue>> {
    let mut rows: Vec<_> = rowids.into_iter().zip(rows).collect();
    rows.sort_unstable_by(|(a_id, a), (b_id, b)| {
        let by_key = order.map_or(Ordering::Equal, |(column, collation, desc)| {
            let by_key = mem_compare(&a[column], &b[column], Some(collation));
            if desc {
                by_key.reverse()
            } else {
                by_key
            }
        });
        by_key.then(a_id.cmp(b_id))
    });
    rows.into_iter().map(|(_, row)| row).collect()
}

/// Rows to visit at most in a walk of the whole table by `walk`, if the other way is to read the
/// `found` rows an index lookup gives and to sort them. 0 if that looks like the better way.
pub(super) fn walk_budget_instead(walk: &TableScanHint, found: u64, all: u64, cap: usize) -> u64 {
    let cost_of_lookup = match walk {
        TableScanHint::IndexOrder { .. } => found,
        _ => found.saturating_mul(LOOKUP_COST_ROWS),
    };
    let expected = (cap as u64).saturating_mul(all) / found.max(1);
    if expected.saturating_add(expected / 4) > cost_of_lookup {
        return 0;
    }
    // The rows may all be at the far end: do not go on for much longer than expected.
    cost_of_lookup.min(expected.saturating_mul(4).max(64))
}
