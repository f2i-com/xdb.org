//! SQLite 3.54.1 foreign key validation, referential actions (`CASCADE`, `SET NULL`,
//! `SET DEFAULT`, `RESTRICT`, `NO ACTION`), `PRAGMA foreign_key_check`, and `ALTER TABLE`
//! foreign key DDL rewriters.

use xdb_core::value::{apply_affinity, mem_compare, CollationRegistry};
use xdb_core::{Affinity, Meter, SqlValue};
use xdb_parser::{
    parse_statement, ColumnConstraint, ForeignKeyDefinition, ParseOptions, Statement,
    TableConstraint,
};
use xdb_sql::{Bound, QueryOptions, SqlCatalog, TableScanHint};

use crate::database::{ColumnSpec, ScanOptions, SqliteDatabase};
use crate::errors::{SqliteError, SqliteResult};
use crate::keyed_scan::index_has_key;
use crate::schema::{ColumnHiddenKind, IndexInfo, SchemaCatalog, TableInfo};
use crate::sql::{estimate_vals_bytes, live_catalog_for, VirtualColumnPlan};
use crate::write::rename::{replace_names, NewName};
use crate::write::btree::table_contains_rowid;
use crate::write::pager::WritePager;

struct FkMemGuard<'a> {
    meter: Option<&'a dyn Meter>,
    reserved: u64,
}

impl<'a> FkMemGuard<'a> {
    fn new(meter: Option<&'a dyn Meter>) -> Self {
        Self { meter, reserved: 0 }
    }

    fn reserve(&mut self, bytes: u64) -> SqliteResult<()> {
        if bytes > 0 {
            if let Some(m) = self.meter {
                m.reserve_memory(bytes)?;
                self.reserved = self.reserved.saturating_add(bytes);
            }
        }
        Ok(())
    }
}

impl Drop for FkMemGuard<'_> {
    fn drop(&mut self) {
        if self.reserved > 0 {
            if let Some(m) = self.meter {
                m.release_memory(self.reserved);
            }
            self.reserved = 0;
        }
    }
}

/// Resolve the parent table's referenced column indices for `fk`, verifying SQLite's
/// requirement that the parent key columns form the parent's `PRIMARY KEY` or a non-partial
/// `UNIQUE` index with matching column collations and distinct 1-to-1 key columns.
pub(crate) fn resolve_parent_key_cids(
    child_name: &str,
    parent: &TableInfo,
    fk: &ForeignKeyDefinition,
) -> SqliteResult<Vec<usize>> {
    let parent_cids: Vec<usize> = if let Some(ref to_cols) = fk.to {
        if to_cols.len() != fk.from.len() {
            return Err(SqliteError::Sql(format!(
                "foreign key mismatch - \"{child_name}\" referencing \"{}\"",
                parent.name
            )));
        }
        let mut cids = Vec::with_capacity(to_cols.len());
        for col_name in to_cols {
            let Some(cid) = parent
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(col_name))
            else {
                return Err(SqliteError::Sql(format!(
                    "foreign key mismatch - \"{child_name}\" referencing \"{}\"",
                    parent.name
                )));
            };
            cids.push(cid);
        }
        cids
    } else {
        // Implicit parent columns = parent's PRIMARY KEY columns.
        if !parent.primary_key.is_empty() {
            let mut cids = Vec::with_capacity(parent.primary_key.len());
            for &pk_cid in &parent.primary_key {
                if pk_cid < 0 {
                    return Err(SqliteError::Sql(format!(
                        "foreign key mismatch - \"{child_name}\" referencing \"{}\"",
                        parent.name
                    )));
                }
                cids.push(pk_cid as usize);
            }
            if cids.len() != fk.from.len() {
                return Err(SqliteError::Sql(format!(
                    "foreign key mismatch - \"{child_name}\" referencing \"{}\"",
                    parent.name
                )));
            }
            cids
        } else if let Some(ipk) = parent.ipk_column {
            if fk.from.len() != 1 {
                return Err(SqliteError::Sql(format!(
                    "foreign key mismatch - \"{child_name}\" referencing \"{}\"",
                    parent.name
                )));
            }
            vec![ipk]
        } else {
            return Err(SqliteError::Sql(format!(
                "foreign key mismatch - \"{child_name}\" referencing \"{}\"",
                parent.name
            )));
        }
    };

    // Verify parent key columns are covered by IPK or a non-partial UNIQUE/PK index
    // with exact 1-to-1 distinct column bijection and matching collations.
    let covered_by_ipk = parent_cids.len() == 1 && parent.ipk_column == Some(parent_cids[0]);
    let covered_by_unique = covered_by_ipk
        || parent.indexes.iter().any(|ix| {
            if !ix.unique || ix.partial || ix.key_count != parent_cids.len() {
                return false;
            }
            let mut used = vec![false; ix.key_count];
            for &pcid in &parent_cids {
                let pcoll = &parent.columns[pcid].collation;
                let mut found = false;
                for (j, ic) in ix.columns[..ix.key_count].iter().enumerate() {
                    if !used[j]
                        && ic.cid >= 0
                        && ic.cid as usize == pcid
                        && ic.collation.eq_ignore_ascii_case(pcoll)
                    {
                        used[j] = true;
                        found = true;
                        break;
                    }
                }
                if !found {
                    return false;
                }
            }
            true
        });
    if !covered_by_unique {
        return Err(SqliteError::Sql(format!(
            "foreign key mismatch - \"{child_name}\" referencing \"{}\"",
            parent.name
        )));
    }
    Ok(parent_cids)
}

/// The columns of `parent` that `fk` refers to by name or as the primary key, whether or not they
/// can be a parent key. `None` if there are no such columns.
pub(crate) fn named_parent_cids(
    parent: &TableInfo,
    fk: &ForeignKeyDefinition,
) -> Option<Vec<usize>> {
    let column = |name: &String| {
        let mut columns = parent.columns.iter();
        columns.position(|c| c.name.eq_ignore_ascii_case(name))
    };
    match fk.to.as_deref() {
        None | Some([]) => {
            let key = parent.primary_key.iter();
            let cids: Option<Vec<usize>> = key.map(|&cid| usize::try_from(cid).ok()).collect();
            cids.filter(|cids| !cids.is_empty())
        }
        Some(names) => names.iter().map(column).collect(),
    }
}

/// Compare two key tuples using the parent table's column affinities and collations.
pub(crate) fn fk_keys_match(
    parent: &TableInfo,
    parent_cids: &[usize],
    child_vals: &[SqlValue],
    parent_vals: &[SqlValue],
    colls: &CollationRegistry,
) -> SqliteResult<bool> {
    if child_vals.len() != parent_cids.len() || parent_vals.len() != parent_cids.len() {
        return Ok(false);
    }
    for (i, &pcid) in parent_cids.iter().enumerate() {
        let pcol = &parent.columns[pcid];
        let coerced_child = apply_affinity(child_vals[i].clone(), pcol.affinity);
        let coll = colls
            .find(&pcol.collation)
            .ok_or_else(|| SqliteError::UnknownCollation(pcol.collation.clone()))?;
        if mem_compare(&coerced_child, &parent_vals[i], Some(coll)) != std::cmp::Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Populate virtual generated columns in `full` (sized `table.columns.len()`) when present.
pub(crate) fn eval_virtual_cols_in_place(
    table: &TableInfo,
    full: &mut [SqlValue],
    plan: Option<&VirtualColumnPlan<'_>>,
    opts: &QueryOptions,
) -> SqliteResult<()> {
    if let Some(p) = plan {
        p.evaluate(full, opts).map_err(SqliteError::from)?;
    }
    let _ = table;
    Ok(())
}

fn build_virtual_plan_if_needed<'a>(
    table: &'a TableInfo,
    needed_cids: &[usize],
) -> SqliteResult<Option<VirtualColumnPlan<'a>>> {
    let needs_virt = needed_cids
        .iter()
        .any(|&c| table.columns.get(c).is_some_and(|col| col.hidden == ColumnHiddenKind::Virtual));
    if !needs_virt {
        return Ok(None);
    }
    let plan = VirtualColumnPlan::build_for(table, Some(needed_cids)).map_err(SqliteError::from)?;
    Ok(Some(plan))
}

/// Returns true if `parent` currently contains at least one row matching `child_vals` on `parent_cids`.
/// `view` is only called if the database has to be opened for it.
pub(crate) fn parent_has_key<'v>(
    pager: &WritePager,
    view: &dyn Fn() -> SqliteResult<&'v SqliteDatabase>,
    parent: &TableInfo,
    parent_cids: &[usize],
    child_vals: &[SqlValue],
    qopts: &QueryOptions,
) -> SqliteResult<bool> {
    // The rowid can be looked up without `view`.
    if !parent.without_rowid && parent_cids.len() == 1 && parent.ipk_column == Some(parent_cids[0])
    {
        let pcol = &parent.columns[parent_cids[0]];
        let coerced = apply_affinity(child_vals[0].clone(), pcol.affinity);
        let SqlValue::Int(rid) = coerced else {
            return Ok(false);
        };
        return table_contains_rowid(pager, parent.root_page, rid);
    }
    parent_has_key_scan(view()?, parent, parent_cids, child_vals, qopts)
}

/// The unique index over the parent key and the key to look up in it for `child_vals`.
fn parent_key_index<'a>(
    parent: &'a TableInfo,
    parent_cids: &[usize],
    child_vals: &[SqlValue],
) -> Option<(&'a IndexInfo, Vec<SqlValue>)> {
    parent.indexes.iter().find_map(|index| {
        if !index.unique || index.partial || index.key_count != parent_cids.len() {
            return None;
        }
        let key = index.columns[..index.key_count].iter().map(|key| {
            let i = parent_cids
                .iter()
                .position(|&cid| usize::try_from(key.cid) == Ok(cid))?;
            let column = &parent.columns[parent_cids[i]];
            key.collation
                .eq_ignore_ascii_case(&column.collation)
                .then(|| apply_affinity(child_vals[i].clone(), column.affinity))
        });
        Some((index.as_ref(), key.collect::<Option<_>>()?))
    })
}

fn parent_has_key_scan(
    db: &SqliteDatabase,
    parent: &TableInfo,
    parent_cids: &[usize],
    child_vals: &[SqlValue],
    qopts: &QueryOptions,
) -> SqliteResult<bool> {
    let reader = db.table(&parent.name)?;
    let meter = qopts.meter.as_deref();
    if !parent.without_rowid && parent_cids.len() == 1 && parent.ipk_column == Some(parent_cids[0])
    {
        let pcol = &parent.columns[parent_cids[0]];
        let coerced = apply_affinity(child_vals[0].clone(), pcol.affinity);
        let SqlValue::Int(rid) = coerced else {
            return Ok(false);
        };
        // Only whether there is a row matters, and `VIRTUAL` columns could not be read.
        let nothing = ScanOptions {
            columns: Some(Vec::new()),
            rowid: true,
        };
        return Ok(reader.get(rid, Some(&nothing))?.is_some());
    }
    if let Some((index, key)) = parent_key_index(parent, parent_cids, child_vals) {
        if let Some(found) = index_has_key(db, &reader, index, &key, qopts)? {
            return Ok(found);
        }
    }
    if let Some(vplan) = build_virtual_plan_if_needed(parent, parent_cids)? {
        let mut virt_qopts = qopts.clone();
        virt_qopts.in_trigger = false;
        let stored_cids: Vec<usize> = parent
            .columns
            .iter()
            .filter(|c| c.hidden != ColumnHiddenKind::Virtual)
            .map(|c| c.cid)
            .collect();
        let scan_opts = ScanOptions {
            columns: Some(stored_cids.iter().map(|&c| ColumnSpec::Cid(c)).collect()),
            rowid: false,
        };
        let mut cur = reader.cursor(Some(&scan_opts))?;
        let mut pvals = Vec::with_capacity(parent_cids.len());
        while cur.next()? {
            if let Some(m) = meter {
                m.charge_steps(1)?;
            }
            let raw = cur.row()?;
            let mut full = vec![SqlValue::Null; parent.columns.len()];
            for (&cid, val) in stored_cids.iter().zip(raw) {
                full[cid] = val;
            }
            vplan
                .evaluate(&mut full, &virt_qopts)
                .map_err(SqliteError::from)?;
            pvals.clear();
            for &pcid in parent_cids {
                pvals.push(full[pcid].clone());
            }
            if fk_keys_match(parent, parent_cids, child_vals, &pvals, &qopts.collations)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }

    let scan_opts = ScanOptions {
        columns: Some(parent_cids.iter().map(|&c| ColumnSpec::Cid(c)).collect()),
        rowid: false,
    };
    let mut cur = reader.cursor(Some(&scan_opts))?;
    while cur.next()? {
        if let Some(m) = meter {
            m.charge_steps(1)?;
        }
        let pvals = cur.row()?;
        if fk_keys_match(parent, parent_cids, child_vals, &pvals, &qopts.collations)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// How to look up the rows of `child` that refer to the parent key `parent_vals`. `None` if only
/// reading the whole table finds them all: values of the child are converted to the type of the
/// parent before they are compared, which must not change them.
fn child_rows_hint(
    child: &TableInfo,
    fk: &ForeignKeyDefinition,
    parent: &TableInfo,
    parent_cids: &[usize],
    parent_vals: &[SqlValue],
) -> Option<TableScanHint> {
    let whole = |a: Affinity| matches!(a, Affinity::Integer | Affinity::Numeric);
    let stays_same = |i: usize| {
        let of_child = child.columns[fk.from[i]].affinity;
        let of_parent = parent.columns[parent_cids[i]].affinity;
        of_child == of_parent
            || of_parent == Affinity::Blob
            || (whole(of_child) && whole(of_parent))
    };
    if !child.without_rowid {
        let mut keys = fk.from.iter().zip(parent_vals).enumerate();
        let rowid = keys.find_map(|(i, (&cid, value))| match value {
            SqlValue::Int(id) if child.ipk_column == Some(cid) && stays_same(i) => Some(*id),
            _ => None,
        });
        if let Some(id) = rowid {
            let id = Bound::Included(SqlValue::Int(id));
            return Some(TableScanHint::RowidRange {
                low: id.clone(),
                high: id,
            });
        }
    }
    let known_keys = |index: &IndexInfo| -> Vec<SqlValue> {
        let keys = index.columns[..index.key_count].iter();
        keys.map_while(|key| {
            let is_key = |&cid: &usize| usize::try_from(key.cid) == Ok(cid);
            let i = fk.from.iter().position(is_key)?;
            let collation = &parent.columns[parent_cids[i]].collation;
            (stays_same(i) && key.collation.eq_ignore_ascii_case(collation))
                .then(|| parent_vals[i].clone())
        })
        .collect()
    };
    let (index_name, values) = child
        .indexes
        .iter()
        .filter(|index| !index.partial)
        .map(|index| (&index.name, known_keys(index)))
        .max_by_key(|(_, values)| values.len())
        .filter(|(_, values)| !values.is_empty())?;
    // As a union, so that rows come in the order of the table.
    Some(TableScanHint::Union {
        hints: vec![TableScanHint::IndexEq {
            index_name: index_name.clone(),
            values,
        }],
    })
}

/// A row and its rowid, if the table has one.
pub(crate) type RowAndId = (Option<i64>, Vec<SqlValue>);

/// The rows of `child` whose `fk.from` columns match `parent_vals` (using `parent`'s affinity and
/// collation), in the order of the table.
pub(crate) fn matching_child_rows(
    db: &SqliteDatabase,
    child: &TableInfo,
    fk: &ForeignKeyDefinition,
    parent: &TableInfo,
    parent_cids: &[usize],
    parent_vals: &[SqlValue],
    qopts: &QueryOptions,
) -> SqliteResult<Vec<RowAndId>> {
    if parent_vals.iter().any(SqlValue::is_null) {
        return Ok(Vec::new());
    }
    let mut qopts = qopts.clone();
    qopts.in_trigger = false;
    let meter = qopts.meter.as_deref();
    let mut mem = FkMemGuard::new(meter);
    let mut matched = Vec::new();
    let mut child_vals = Vec::with_capacity(fk.from.len());
    let mut offer = |rowid: Option<i64>, row: Vec<SqlValue>| -> SqliteResult<()> {
        child_vals.clear();
        for &cid in &fk.from {
            match row.get(cid) {
                None | Some(SqlValue::Null) => return Ok(()),
                Some(value) => child_vals.push(value.clone()),
            }
        }
        if fk_keys_match(parent, parent_cids, &child_vals, parent_vals, &qopts.collations)? {
            mem.reserve(estimate_vals_bytes(&row).saturating_add(24))?;
            matched.push((rowid, row));
        }
        Ok(())
    };

    if let Some(hint) = child_rows_hint(child, fk, parent, parent_cids, parent_vals) {
        let catalog = live_catalog_for(db, &qopts);
        for row in catalog.scan_table(None, &child.name, &hint, None, meter)? {
            offer(row.rowid, row.values)?;
        }
        return Ok(matched);
    }

    let child_vplan = build_virtual_plan_if_needed(child, &fk.from)?;
    let reader = db.table(&child.name)?;
    let stored_cids: Vec<usize> = child
        .columns
        .iter()
        .filter(|c| c.hidden != ColumnHiddenKind::Virtual)
        .map(|c| c.cid)
        .collect();
    let scan_opts = ScanOptions {
        columns: Some(stored_cids.iter().map(|&c| ColumnSpec::Cid(c)).collect()),
        rowid: false,
    };
    let mut cur = reader.cursor(Some(&scan_opts))?;
    while cur.next()? {
        if let Some(m) = meter {
            m.charge_steps(1)?;
        }
        let rowid = match child.without_rowid {
            true => None,
            false => Some(cur.rowid()?),
        };
        let raw = cur.row()?;
        let mut full = vec![SqlValue::Null; child.columns.len()];
        for (&cid, val) in stored_cids.iter().zip(raw) {
            full[cid] = val;
        }
        eval_virtual_cols_in_place(child, &mut full, child_vplan.as_ref(), &qopts)?;
        offer(rowid, full)?;
    }
    Ok(matched)
}

/// Count the rows [`matching_child_rows`] finds, optionally without a self-referencing row that is
/// being changed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn count_child_refs_matching_parent_key(
    db: &SqliteDatabase,
    child: &TableInfo,
    fk: &ForeignKeyDefinition,
    parent: &TableInfo,
    parent_cids: &[usize],
    parent_vals: &[SqlValue],
    skip_self_rowid: Option<i64>,
    skip_self_wr_pk: Option<&[SqlValue]>,
    qopts: &QueryOptions,
) -> SqliteResult<i64> {
    let key_of_child = child.indexes.iter().find(|ix| ix.without_rowid_primary_key);
    let is_skipped = |rowid: Option<i64>, row: &[SqlValue]| -> SqliteResult<bool> {
        let (true, Some(skip), Some(key)) = (child.without_rowid, skip_self_wr_pk, key_of_child)
        else {
            return Ok(rowid.is_some() && rowid == skip_self_rowid);
        };
        if key.key_count != skip.len() {
            return Ok(false);
        }
        for (column, skip) in key.columns[..key.key_count].iter().zip(skip) {
            let collation = qopts
                .collations
                .find(&column.collation)
                .ok_or_else(|| SqliteError::UnknownCollation(column.collation.clone()))?;
            let value = usize::try_from(column.cid).ok().and_then(|cid| row.get(cid));
            let is_same = |v| mem_compare(v, skip, Some(collation)) == std::cmp::Ordering::Equal;
            if !value.is_some_and(is_same) {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let mut count = 0i64;
    for (rowid, row) in matching_child_rows(db, child, fk, parent, parent_cids, parent_vals, qopts)?
    {
        count += i64::from(!is_skipped(rowid, &row)?);
    }
    Ok(count)
}

/// Collect all foreign-key violations (`table, rowid, parent, fkid`) for `PRAGMA foreign_key_check`.
pub(crate) fn collect_fk_violations_db(
    db: &SqliteDatabase,
    filter_table: Option<&str>,
    qopts: &QueryOptions,
) -> SqliteResult<Vec<Vec<SqlValue>>> {
    let schema = db.schema();
    let meter = qopts.meter.as_deref();
    let mut violations = Vec::new();
    let mut mem = FkMemGuard::new(meter);
    let mut virt_qopts = qopts.clone();
    virt_qopts.in_trigger = false;

    if let Some(tname) = filter_table {
        if schema.table(tname).is_none() {
            if schema.view(tname).is_some() {
                return Ok(Vec::new());
            }
            return Err(SqliteError::Sql(format!("no such table: {tname}")));
        }
    }

    for child in &schema.tables {
        if child.system || child.definition.foreign_keys.is_empty() {
            continue;
        }
        if let Some(ft) = filter_table {
            if !child.name.eq_ignore_ascii_case(ft) {
                continue;
            }
        }
        type FkCheckSpec<'a> = (
            i64,
            &'a ForeignKeyDefinition,
            Option<(&'a TableInfo, Vec<usize>)>,
        );
        // Build reverse-declared FK list matching `PRAGMA foreign_key_list` id numbering (`0..`).
        let mut fk_specs: Vec<FkCheckSpec<'_>> = Vec::new();
        let mut all_fk_cids: Vec<usize> = Vec::new();
        for (fk_id, fk) in child.definition.foreign_keys.iter().rev().enumerate() {
            all_fk_cids.extend_from_slice(&fk.from);
            if let Some(parent) = schema.table(&fk.table) {
                let pcids = resolve_parent_key_cids(&child.name, parent, fk)?;
                fk_specs.push((fk_id as i64, fk, Some((parent.as_ref(), pcids))));
            } else if schema.view(&fk.table).is_some()
                || schema.virtual_table(&fk.table).is_some()
            {
                return Err(SqliteError::Sql(format!(
                    "foreign key mismatch - \"{}\" referencing \"{}\"",
                    child.name, fk.table
                )));
            } else {
                fk_specs.push((fk_id as i64, fk, None));
            }
        }
        let child_vplan = build_virtual_plan_if_needed(child, &all_fk_cids)?;

        // Scan child rows once and test each outgoing FK.
        let reader = db.table(&child.name)?;
        let stored_cids: Vec<usize> = child
            .columns
            .iter()
            .filter(|c| c.hidden != ColumnHiddenKind::Virtual)
            .map(|c| c.cid)
            .collect();
        let scan_opts = ScanOptions {
            columns: Some(stored_cids.iter().map(|&c| ColumnSpec::Cid(c)).collect()),
            rowid: false,
        };
        let mut cur = reader.cursor(Some(&scan_opts))?;
        while cur.next()? {
            if let Some(m) = meter {
                m.charge_steps(1)?;
            }
            let rid_val = if child.without_rowid {
                SqlValue::Null
            } else {
                SqlValue::Int(cur.rowid()?)
            };
            let raw = cur.row()?;
            let mut full = vec![SqlValue::Null; child.columns.len()];
            for (&cid, val) in stored_cids.iter().zip(raw) {
                full[cid] = val;
            }
            eval_virtual_cols_in_place(child, &mut full, child_vplan.as_ref(), &virt_qopts)?;
            for &(fk_id, fk, ref parent_opt) in &fk_specs {
                let mut cvals = Vec::with_capacity(fk.from.len());
                let mut any_null = false;
                for &fcid in &fk.from {
                    let v = full.get(fcid).cloned().unwrap_or(SqlValue::Null);
                    if v.is_null() {
                        any_null = true;
                        break;
                    }
                    cvals.push(v);
                }
                if any_null {
                    continue;
                }
                let matched = if let Some((parent, ref pcids)) = *parent_opt {
                    parent_has_key_scan(db, parent, pcids, &cvals, &virt_qopts)?
                } else {
                    false
                };
                if !matched {
                    mem.reserve(
                        128u64
                            .saturating_add(child.name.len() as u64)
                            .saturating_add(fk.table.len() as u64),
                    )?;
                    violations.push(vec![
                        SqlValue::text(child.name.as_str()),
                        rid_val.clone(),
                        SqlValue::text(fk.table.as_str()),
                        SqlValue::Int(fk_id),
                    ]);
                }
            }
        }
    }
    Ok(violations)
}

/// Check if any child table in `schema` has an outgoing FK pointing to `parent_name`.
/// Matches SQLite's linked-list prepending order (reverse table order, reverse FK declaration order).
pub(crate) fn incoming_fks_for<'a>(
    schema: &'a SchemaCatalog,
    parent_name: &str,
) -> Vec<(String, &'a ForeignKeyDefinition)> {
    let mut out = Vec::new();
    for tbl in schema.tables.iter().rev() {
        if tbl.system {
            continue;
        }
        for fk in tbl.definition.foreign_keys.iter().rev() {
            if fk.table.eq_ignore_ascii_case(parent_name) {
                out.push((tbl.name.clone(), fk));
            }
        }
    }
    out
}

/// Check whether `old_key` and `new_key` are equal under parent's column collations.
pub(crate) fn parent_key_unchanged(
    parent: &TableInfo,
    parent_cids: &[usize],
    old_row: &[SqlValue],
    new_row: &[SqlValue],
    colls: &CollationRegistry,
) -> SqliteResult<bool> {
    for &pcid in parent_cids {
        let cname = &parent.columns[pcid].collation;
        let coll = colls
            .find(cname)
            .ok_or_else(|| SqliteError::UnknownCollation(cname.clone()))?;
        let ov = old_row.get(pcid).unwrap_or(&SqlValue::Null);
        let nv = new_row.get(pcid).unwrap_or(&SqlValue::Null);
        if mem_compare(ov, nv, Some(coll)) != std::cmp::Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

// ───────────────────────────── ALTER TABLE FK DDL rewriters ─────────────────────────────

/// Rewrite `REFERENCES <old_table>` clauses inside a `CREATE TABLE` DDL (including self-references).
pub(crate) fn rewrite_fk_table_name_in_ddl(ddl: &str, old_table: &str, new_table: &str) -> String {
    let Ok(Statement::CreateTable(ct)) = parse_statement(ddl, &ParseOptions::default()) else {
        return ddl.to_string();
    };
    let mut spans = Vec::new();
    for col in &ct.columns {
        for c in &col.constraints {
            if let ColumnConstraint::References { clause, .. } = c {
                if clause.table.name.eq_ignore_ascii_case(old_table) {
                    spans.push(clause.table.span);
                }
            }
        }
    }
    for tc in &ct.constraints {
        if let TableConstraint::ForeignKey { clause, .. } = tc {
            if clause.table.name.eq_ignore_ascii_case(old_table) {
                spans.push(clause.table.span);
            }
        }
    }
    replace_names(ddl, spans, NewName::of_table(new_table))
}

/// Rewrite `REFERENCES <parent_table>(..., <old_col>, ...)` clauses inside a `CREATE TABLE` DDL.
pub(crate) fn rewrite_fk_parent_column_in_ddl(
    ddl: &str,
    parent_table: &str,
    old_col: &str,
    new_col: NewName<'_>,
) -> String {
    let Ok(Statement::CreateTable(ct)) = parse_statement(ddl, &ParseOptions::default()) else {
        return ddl.to_string();
    };
    let mut spans = Vec::new();
    for col in &ct.columns {
        for c in &col.constraints {
            if let ColumnConstraint::References { clause, .. } = c {
                if clause.table.name.eq_ignore_ascii_case(parent_table) {
                    if let Some(ref cols) = clause.columns {
                        for item in cols {
                            if item.name.name.eq_ignore_ascii_case(old_col) {
                                spans.push(item.name.span);
                            }
                        }
                    }
                }
            }
        }
    }
    for tc in &ct.constraints {
        if let TableConstraint::ForeignKey { clause, .. } = tc {
            if clause.table.name.eq_ignore_ascii_case(parent_table) {
                if let Some(ref cols) = clause.columns {
                    for item in cols {
                        if item.name.name.eq_ignore_ascii_case(old_col) {
                            spans.push(item.name.span);
                        }
                    }
                }
            }
        }
    }
    replace_names(ddl, spans, new_col)
}
