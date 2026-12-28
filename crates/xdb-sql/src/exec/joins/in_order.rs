//! Joins that stop early: `ORDER BY` a column of one table, with a `LIMIT`, or just a `LIMIT`.
//!
//! That table, the driver, is read in order, a batch at a time. Without `ORDER BY` it is the first
//! one, in the order that it has in every other join. Each batch is joined to the other
//! tables, which are looked up by the values in the batch where an index allows it, until there
//! are enough rows. The result has the rows that come first; the caller still sorts them.
//!
//! A walk of a whole index may turn out too long. Then everything is joined after all, with rows
//! that `ORDER BY` leaves equal in the order the walk would have given them ([`TieOrder`]): for
//! another `OFFSET` the same query may not give up, and pages must not overlap.

use super::super::ordered::{
    hint_in_order, is_rowid, ties_reversed, walk_budget, walk_budget_instead, FirstRows,
};
use super::*;

/// Rows a lookup by constants may find in a table for that table to be read before the driver.
pub(super) const FEW_ROWS: usize = 64;
/// Without `ORDER BY`, a walk may take one row of the driver for this many rows of all tables, or
/// this many rows, before everything is joined.
const ROWS_PER_WALKED_ROW: u64 = 16;
const MIN_WALK: u64 = 64;
/// How much larger each batch is than the one before.
const BATCH_GROWTH: usize = 4;

/// How many rows of the driver a walk without `ORDER BY` may take, of tables with this many rows.
pub(in crate::exec) fn rows_to_walk(rows_of: impl Iterator<Item = u64>) -> u64 {
    (rows_of.fold(0, u64::saturating_add) / ROWS_PER_WALKED_ROW).max(MIN_WALK)
}

/// Rows that `ORDER BY` leaves equal come in the order of the rowids of one table, and then as
/// nested loops in `FROM` order would find them.
pub(super) struct TieOrder {
    driver: usize,
    reversed: bool,
}

/// Work that is the same for each batch.
struct BatchPlan {
    driver: usize,
    order: Vec<usize>,
    /// Conjuncts that involve a single leaf, by leaf.
    prefilters: Vec<Vec<usize>>,
    steps: Steps,
    /// `WHERE` conjuncts that must not run early.
    last_filters: Vec<usize>,
    /// Leaves read as a whole. The others are looked up again for each batch.
    fixed: u64,
}

impl JoinRun<'_, '_, '_, '_> {
    /// The joined rows that come first in the order of column `key` of the join, with all of
    /// `WHERE` applied. `None`, leaving every other way open, if no table can be read in that
    /// order or if joining everything looks cheaper. With `any_order`, that order is the one of
    /// the first table, and the rows are those that come first in `FROM` order.
    pub(super) fn join_in_order(
        &mut self,
        key: usize,
        first: &FirstRows<'_>,
        any_order: bool,
    ) -> SqlResult<Option<Vec<Vec<SqlValue>>>> {
        let n = self.leaf_count();
        let driver = self.scope.leaf_of[key];
        // A `LEFT JOIN` keeps the order of what is on its left.
        if self.parts[..=driver].iter().any(|p| p.left_join) {
            return Ok(None);
        }
        if first.cap == 0 {
            return Ok(Some(Vec::new()));
        }
        let Some((hint, mut budget)) = self.driver_hint(driver, first, any_order)? else {
            return Ok(None);
        };
        let tables = self.tables;
        let Some(t) = &tables[driver] else {
            return Ok(None);
        };
        // The rows of an index with more columns come in their order. Those with equal keys are
        // all read then, and put in rowid order.
        let mut by_group = false;
        if let TableScanHint::IndexOrder { index_name, .. } = &hint {
            let reversed = ties_reversed(&t.tmeta, index_name, &first.order);
            by_group = reversed.is_none();
            self.ties = Some(TieOrder {
                driver,
                reversed: reversed.unwrap_or(false),
            });
        }
        let first = &FirstRows {
            exact: first.exact && !by_group,
            ..*first
        };
        if first.cap as u64 > budget {
            return Ok(None);
        }

        let done_before: Vec<bool> = self.conjs.iter().map(|c| c.done).collect();
        let fixed_before = self.scanned;
        let prefilters = (0..n)
            .map(|l| match fixed_before & bit(l) {
                0 => self.claim_prefilters(l),
                _ => Vec::new(),
            })
            .collect();
        let order = self.join_order(driver);
        let steps = self.plan_steps(&order);
        let last_filters = (0..self.conjs.len())
            .filter(|&ci| !self.conjs[ci].done && self.conjs[ci].on_of.is_none())
            .collect();
        let mut plan = BatchPlan {
            driver,
            order,
            prefilters,
            steps,
            last_filters,
            fixed: fixed_before,
        };

        let exec = self.exec;
        let mut out: Vec<Vec<SqlValue>> = Vec::new();
        let mut batch = first.cap;
        // How many rows of the driver were joined.
        let mut joined = 0usize;
        let mut tuple = vec![NULL_ROW; n];
        let mut rowids: Vec<Option<i64>> = Vec::new();
        let mut gave_up = false;
        let key_slot = self.scope.slot(key);
        let by_rowid = is_rowid(&t.tmeta, first.order.column);
        let walked = exec.catalog.visit_table_ordered(
            t.ft.schema.as_ref().map(|s| s.name.as_str()),
            &t.ft.name.name,
            &hint,
            &first.order,
            0,
            t.needed.as_deref(),
            exec.options.meter.as_deref(),
            &mut |rowid, vals| {
                if let Some(last) = out.get(first.cap - 1) {
                    // Only rows with the same key as the last one can still matter.
                    if first.exact || by_rowid || first.is_past(&vals[key_slot], &last[key]) {
                        return Ok(false);
                    }
                }
                if budget == 0 {
                    // The rows read so far may do.
                    if first.exact && !self.rows[driver].is_empty() {
                        self.join_batch(&mut plan, first, &mut out)?;
                    }
                    gave_up = !first.exact || out.len() < first.cap;
                    return Ok(false);
                }
                let full = by_group
                    && self.rows[driver].len() >= batch
                    && self.rows[driver]
                        .last()
                        .is_some_and(|last| first.is_past(&vals[key_slot], &last[key_slot]));
                if full {
                    self.sort_group_rows(driver, &mut rowids);
                    self.join_batch(&mut plan, first, &mut out)?;
                    batch = batch.saturating_mul(BATCH_GROWTH);
                }
                budget -= 1;
                exec.charge_steps(1)?;
                let mut row = Vec::with_capacity(vals.len() + t.synth_rowid_slots);
                row.extend_from_slice(vals);
                let rid = rowid.map_or(SqlValue::Null, SqlValue::Int);
                row.extend(std::iter::repeat_n(rid, t.synth_rowid_slots));
                tuple[driver] = self.rows[driver].len() as u32;
                self.rows[driver].push(row);
                rowids.push(rowid);
                for &ci in &plan.prefilters[driver] {
                    if !self.eval_conj(ci, &tuple)? {
                        self.rows[driver].pop();
                        rowids.pop();
                        break;
                    }
                }
                if !by_group && self.rows[driver].len() >= batch {
                    rowids.clear();
                    joined += self.rows[driver].len();
                    self.join_batch(&mut plan, first, &mut out)?;
                    batch = batch.saturating_mul(BATCH_GROWTH);
                    if first.exact && !out.is_empty() {
                        // About as many as it takes if the next ones match as often.
                        let missing = first.cap.saturating_sub(out.len());
                        let expected = missing.saturating_mul(joined) / out.len();
                        batch = batch.min((expected + expected / 4).max(FEW_ROWS));
                    }
                }
                Ok(true)
            },
        )?;
        if walked && !gave_up {
            let is_done = first.exact && out.len() >= first.cap;
            if !self.rows[driver].is_empty() && !is_done {
                if by_group {
                    self.sort_group_rows(driver, &mut rowids);
                }
                self.join_batch(&mut plan, first, &mut out)?;
            }
            return Ok(Some(out));
        }
        for (c, done) in self.conjs.iter_mut().zip(done_before) {
            c.done = done;
        }
        for l in 0..n {
            if fixed_before & bit(l) == 0 {
                self.rows[l] = Vec::new();
                self.forget_rows(l);
            }
        }
        self.scanned = fixed_before;
        Ok(None)
    }

    /// Put the rows read so far, which have these rowids, in table order.
    fn sort_group_rows(&mut self, driver: usize, rowids: &mut Vec<Option<i64>>) {
        let rows = std::mem::take(&mut self.rows[driver]);
        let mut rows: Vec<_> = rowids.drain(..).zip(rows).collect();
        rows.sort_unstable_by_key(|(rowid, _)| *rowid);
        self.rows[driver] = rows.into_iter().map(|(_, row)| row).collect();
    }

    /// Put joined rows, which are in `FROM` order, in the order a walk that was given up would
    /// have left rows with equal keys in.
    pub(super) fn sort_ties(&self, tuples: &mut Vec<u32>) {
        let Some(TieOrder { driver, reversed }) = self.ties else {
            return;
        };
        if driver == 0 && !reversed {
            return;
        }
        let mut sorted: Vec<&[u32]> = tuples.chunks_exact(self.leaf_count()).collect();
        if reversed {
            sorted.sort_by_key(|t| std::cmp::Reverse(t[driver]));
        } else {
            sorted.sort_by_key(|t| t[driver]);
        }
        *tuples = sorted.concat();
    }

    /// How to read `driver` in the given order, and how many of its rows at most, or `None` if
    /// that is not possible or if the other tables narrow it down to a few lookups. Reads the
    /// tables that decide this.
    fn driver_hint(
        &mut self,
        driver: usize,
        first: &FirstRows<'_>,
        any_order: bool,
    ) -> SqlResult<Option<(TableScanHint, u64)>> {
        let order = &first.order;
        let tables = self.tables;
        let Some(t) = &tables[driver] else {
            return Ok(None);
        };
        if t.ft.not_indexed || t.ft.indexed_by.is_some() {
            return Ok(None);
        }
        let own = self.constant_hint(driver);
        let in_order = |hint: &TableScanHint| {
            let found = hint_in_order(&t.tmeta, t.pk.as_ref(), hint, order)?;
            // The order of other indexes of a table without rowids can differ between equal keys.
            let has_table_order =
                t.tmeta.has_rowid || matches!(found, TableScanHint::FullScan);
            (!any_order || has_table_order).then_some(found)
        };
        let own_in_order = in_order(&own);
        let selective = hint_rank(&own) == 0;
        if selective && own_in_order.is_none() {
            return Ok(None);
        }
        for l in 0..self.leaf_count() {
            if self.scanned & bit(l) != 0 || l == driver {
                continue;
            }
            let hint = match &self.tables[l] {
                Some(_) => self.constant_hint(l),
                None => TableScanHint::FullScan,
            };
            if self.tables[l].is_none() || (hint_rank(&hint) == 0 && self.finds_few(l, &hint)?) {
                self.read_leaf(l, &hint)?;
            }
        }
        if let Some((narrowed, _)) = self.narrowing_hint(driver) {
            let hint = in_order(&narrowed).or(own_in_order.filter(|_| selective));
            return Ok(hint.map(|hint| {
                let budget = walk_budget(&hint, t.estimated_rows);
                (hint, budget)
            }));
        }
        let narrows_another = |l: usize| self.scanned & bit(l) == 0 && self.narrowing_hint(l).is_some();
        if !selective && (0..self.leaf_count()).any(narrows_another) {
            return Ok(None);
        }
        let Some(hint) = own_in_order else {
            return self.walk_instead(driver, &own, first, any_order);
        };
        let budget = if any_order && !selective {
            let all = self.tables.iter().flatten().filter_map(|t| t.estimated_rows);
            let budget = rows_to_walk(all);
            // The rows that conditions leave of another table may all be joined to later ones, or
            // there may be none.
            let is_picky =
                |&l: &usize| l != driver && !self.parts[l].left_join && self.has_prefilter(l);
            let picky: Vec<usize> = (0..self.leaf_count()).filter(is_picky).collect();
            if !picky.is_empty() && self.conjs.iter().any(|c| c.waits && !c.done) {
                return Ok(None);
            }
            // They may also lead to those of the driver.
            let has_lookup = |&l: &usize| {
                let joined = self.joined_columns(driver, l);
                joined.iter().any(|j| is_rowid(&t.tmeta, Some(j.column)))
                    || !self.key_lookups(driver, &joined).is_empty()
            };
            if picky.iter().any(has_lookup) {
                (budget / 4).max(MIN_WALK)
            } else {
                budget
            }
        } else {
            walk_budget(&hint, t.estimated_rows)
        };
        Ok(Some((hint, budget)))
    }

    /// A walk of the whole table `driver` instead of `lookup`, which finds rows in another order
    /// than that of the table, if it finds so many that some of the first ones will do.
    fn walk_instead(
        &self,
        driver: usize,
        lookup: &TableScanHint,
        first: &FirstRows<'_>,
        any_order: bool,
    ) -> SqlResult<Option<(TableScanHint, u64)>> {
        let Some(t) = self.tables[driver].as_ref().filter(|t| t.tmeta.has_rowid) else {
            return Ok(None);
        };
        let (true, Some(all)) = (any_order, t.estimated_rows) else {
            return Ok(None);
        };
        let found = self.exec.catalog.count_hinted_rows(
            t.ft.schema.as_ref().map(|s| s.name.as_str()),
            &t.ft.name.name,
            lookup,
            self.exec.options.meter.as_deref(),
        )?;
        let walk = TableScanHint::FullScan;
        Ok(found
            .map(|found| walk_budget_instead(&walk, found, all, first.cap))
            .filter(|&budget| budget > 0)
            .map(|budget| (walk, budget)))
    }

    /// Does a lookup by constants find only a few rows?
    pub(super) fn finds_few(&self, leaf: usize, hint: &TableScanHint) -> SqlResult<bool> {
        let Some(t) = &self.tables[leaf] else {
            return Ok(false);
        };
        match hint {
            TableScanHint::RowidIn { values } => Ok(values.len() <= FEW_ROWS),
            TableScanHint::IndexEq { .. } | TableScanHint::IndexEqRange { .. }
                if t.tmeta.has_rowid =>
            {
                let mut found = 0;
                self.exec.catalog.visit_table(
                    t.ft.schema.as_ref().map(|s| s.name.as_str()),
                    &t.ft.name.name,
                    hint,
                    Some(&[]),
                    self.exec.options.meter.as_deref(),
                    &mut |_, _| {
                        found += 1;
                        Ok(found <= FEW_ROWS)
                    },
                )?;
                Ok(found <= FEW_ROWS)
            }
            // Finding out would take as long as reading them.
            _ => Ok(true),
        }
    }

    /// Join the rows of the driver read so far to the other tables and forget them.
    fn join_batch(
        &mut self,
        plan: &mut BatchPlan,
        first: &FirstRows<'_>,
        out: &mut Vec<Vec<SqlValue>>,
    ) -> SqlResult<()> {
        let n = self.leaf_count();
        let driver = plan.driver;
        self.compute_keys(driver)?;
        self.scanned = plan.fixed | bit(driver);
        let mut fresh = 0u64;
        for &leaf in &plan.order[1..] {
            if plan.fixed & bit(leaf) != 0 {
                continue;
            }
            let hint = match self.narrowing_hint(leaf) {
                Some((hint, _)) => hint,
                None => {
                    plan.fixed |= bit(leaf);
                    self.constant_hint(leaf)
                }
            };
            self.fetch_leaf(leaf, &hint, &plan.prefilters[leaf])?;
            fresh |= bit(leaf);
        }
        for step in &mut plan.steps.steps {
            let hashable = self.hashable_keys(&step.keys);
            if fresh & bit(step.leaf) != 0 || hashable != step.hashable {
                step.table = None;
            }
            step.hashable = hashable;
        }

        let in_from_order = plan.order.iter().enumerate().all(|(i, &l)| i == l);
        // Rows after the last one needed count if later `ORDER BY` terms may put them first.
        let want = if first.exact {
            first.cap - out.len()
        } else {
            usize::MAX
        };
        let mut tuples = vec![NULL_ROW; self.rows[driver].len() * n];
        for (i, t) in tuples.chunks_exact_mut(n).enumerate() {
            t[driver] = i as u32;
        }
        let may_stop = in_from_order && plan.last_filters.is_empty();
        let tuples = self.run_steps(
            tuples,
            &mut plan.steps,
            if may_stop { want } else { usize::MAX },
        )?;
        let mut found: Vec<&[u32]> = tuples.chunks_exact(n).collect();
        if !in_from_order {
            found.sort_unstable_by_key(|t| (t[driver], *t));
        }
        let mut kept: Vec<u32> = Vec::new();
        for t in found {
            if kept.len() / n >= want {
                break;
            }
            let mut keep = true;
            for &ci in &plan.last_filters {
                self.exec.charge_steps(1)?;
                if !self.eval_conj(ci, t)? {
                    keep = false;
                    break;
                }
            }
            if keep {
                kept.extend_from_slice(t);
            }
        }
        out.append(&mut self.materialize(&kept, plan.fixed)?);
        self.rows[driver].clear();
        self.forget_rows(driver);
        Ok(())
    }
}
