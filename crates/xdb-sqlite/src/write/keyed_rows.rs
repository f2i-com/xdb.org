//! Finding the rows of an `UPDATE` or `DELETE` in an index without the planner, if its `WHERE`
//! compares the columns of the index with values that are known.

use xdb_core::value::{apply_affinity, apply_numeric_affinity, comparison_affinity};
use xdb_core::{Affinity, SqlValue, TextEncoding};
use xdb_parser::{BinaryOp, Expr};

use crate::access::KeyInfo;
use crate::errors::SqliteResult;
use crate::schema::{IndexInfo, TableInfo};
use crate::write::btree::{index_contains_prefix, index_rowids_with_prefix};
use crate::write::pager::WritePager;

/// The planner reads more rows than this faster.
const MAX_ROWS: usize = 32;

/// What a column is compared with.
pub(crate) struct KnownValue {
    pub value: SqlValue,
    /// The affinity and collation of the column of `OLD` or `NEW` it is from.
    pub column: Option<(Affinity, String)>,
}

/// `column = value`, with the value converted as for the comparison.
struct Equal {
    cid: usize,
    value: SqlValue,
}

/// The rowids of all rows that can satisfy `where_expr`, in ascending order. `None` if there is no
/// index for it, or if the planner should look for them.
pub(crate) fn rowids_by_index(
    pager: &WritePager,
    table: &TableInfo,
    key_infos: &[Option<KeyInfo>],
    alias: &str,
    where_expr: &Expr,
    known: &dyn Fn(&Expr) -> Option<KnownValue>,
) -> SqliteResult<Option<Vec<i64>>> {
    if table.without_rowid || table.indexes.is_empty() || pager.encoding() != TextEncoding::Utf8 {
        return Ok(None);
    }
    let mut terms = Vec::new();
    let all_equal = collect_terms(where_expr, table, alias, known, &mut terms);
    if terms.is_empty() {
        return Ok(None);
    }

    let mut best: Option<(&KeyInfo, &IndexInfo, usize)> = None;
    for (index, key_info) in table.indexes.iter().zip(key_infos) {
        let (Some(key_info), false) = (key_info, index.partial) else {
            continue;
        };
        let fixed = leading_values(table, index, &terms).count();
        if index.unique && fixed == index.key_count {
            best = Some((key_info, index, fixed));
            break;
        }
        // Other conditions may be better to search by.
        if all_equal && fixed == terms.len() && best.is_none() {
            best = Some((key_info, index, fixed));
        }
    }
    let Some((key_info, index, fixed)) = best else {
        return Ok(None);
    };

    let prefix: Vec<SqlValue> = leading_values(table, index, &terms).cloned().collect();
    if prefix.iter().any(SqlValue::is_null) {
        return Ok(Some(Vec::new()));
    }
    if index.unique && fixed == index.key_count {
        let entry = index_contains_prefix(pager, index.root_page, &prefix, key_info)?;
        let rowid = entry.map(|e| e.last().and_then(SqlValue::as_i64));
        return Ok(match rowid {
            None => Some(Vec::new()),
            Some(rowid) => rowid.map(|r| vec![r]),
        });
    }
    let mut rowids = Vec::new();
    if !index_rowids_with_prefix(
        pager,
        index.root_page,
        &prefix,
        key_info,
        MAX_ROWS,
        &mut rowids,
    )? {
        return Ok(None);
    }
    rowids.sort_unstable();
    Ok(Some(rowids))
}

/// The stored record of the only row that can satisfy `where_expr`, if any, in a table `WITHOUT
/// ROWID`, whose key `key_info` is for. `None` if `where_expr` does not name the whole key.
pub(crate) fn record_by_key(
    pager: &WritePager,
    table: &TableInfo,
    key_info: &KeyInfo,
    alias: &str,
    where_expr: &Expr,
    known: &dyn Fn(&Expr) -> Option<KnownValue>,
) -> SqliteResult<Option<Option<Vec<SqlValue>>>> {
    if pager.encoding() != TextEncoding::Utf8 {
        return Ok(None);
    }
    let Some(values) = key_values(table, alias, where_expr, known) else {
        return Ok(None);
    };
    if values.iter().any(SqlValue::is_null) {
        return Ok(Some(None));
    }
    index_contains_prefix(pager, table.root_page, &values, key_info).map(Some)
}

/// The values that `where_expr` has for the key of a table `WITHOUT ROWID`. `None` if it does not
/// name the whole key.
pub(crate) fn key_values(
    table: &TableInfo,
    alias: &str,
    where_expr: &Expr,
    known: &dyn Fn(&Expr) -> Option<KnownValue>,
) -> Option<Vec<SqlValue>> {
    let mut indexes = table.indexes.iter();
    let key = indexes.find(|ix| ix.without_rowid_primary_key)?;
    let mut terms = Vec::new();
    collect_terms(where_expr, table, alias, known, &mut terms);
    let values: Vec<SqlValue> = leading_values(table, key, &terms).cloned().collect();
    (values.len() == key.key_count).then_some(values)
}

/// The values that `terms` have for the first columns of an index.
fn leading_values<'t>(
    table: &'t TableInfo,
    index: &'t IndexInfo,
    terms: &'t [Equal],
) -> impl Iterator<Item = &'t SqlValue> {
    index.columns[..index.key_count].iter().map_while(|key| {
        let mut terms = terms.iter();
        let term = terms.find(|t| usize::try_from(key.cid) == Ok(t.cid))?;
        let collation = &table.columns[term.cid].collation;
        let is_same = key.collation.eq_ignore_ascii_case(collation);
        is_same.then_some(&term.value)
    })
}

/// Find the comparisons in `expr` that an index may help with. The result is `false` if it has
/// other conditions too.
fn collect_terms(
    expr: &Expr,
    table: &TableInfo,
    alias: &str,
    known: &dyn Fn(&Expr) -> Option<KnownValue>,
    out: &mut Vec<Equal>,
) -> bool {
    let Expr::Binary {
        op, left, right, ..
    } = expr
    else {
        return false;
    };
    match op {
        BinaryOp::And => {
            let first = collect_terms(left, table, alias, known, out);
            collect_terms(right, table, alias, known, out) && first
        }
        BinaryOp::Eq => {
            let sides = [(left, right, true), (right, left, false)];
            let term = sides.into_iter().find_map(|(column, value, on_left)| {
                let cid = column_of(column, table, alias)?;
                equal(table, cid, known(value)?, on_left)
            });
            match term {
                Some(t) if out.iter().all(|other| other.cid != t.cid) => {
                    out.push(t);
                    true
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// The column of the table that `expr` names.
fn column_of(expr: &Expr, table: &TableInfo, alias: &str) -> Option<usize> {
    let Expr::Column(c) = expr else {
        return None;
    };
    let qualifier = c.table.as_ref();
    if c.schema.is_some() || qualifier.is_some_and(|t| !t.name.eq_ignore_ascii_case(alias)) {
        return None;
    }
    let mut columns = table.columns.iter();
    columns.position(|col| col.name.eq_ignore_ascii_case(&c.column.name))
}

/// `None` if the comparison is not one that an index over the column makes.
fn equal(table: &TableInfo, cid: usize, known: KnownValue, column_on_left: bool) -> Option<Equal> {
    let column = &table.columns[cid];
    let mut other = None;
    if let Some((affinity, collation)) = &known.column {
        // The collation of the left side counts.
        if !column_on_left && !collation.eq_ignore_ascii_case(&column.collation) {
            return None;
        }
        other = Some(*affinity);
    }
    let value = match comparison_affinity(Some(column.affinity), other) {
        a if a >= Affinity::Numeric => {
            if column.affinity < Affinity::Numeric {
                return None;
            }
            match known.value {
                SqlValue::Text(ref text) => {
                    apply_numeric_affinity(text, false).unwrap_or(known.value)
                }
                v => v,
            }
        }
        Affinity::Text => {
            if column.affinity != Affinity::Text {
                return None;
            }
            apply_affinity(known.value, Affinity::Text)
        }
        _ => known.value,
    };
    Some(Equal { cid, value })
}
