//! `DISTINCT` and the set operations: telling whether a row was there before.

use super::hashing::{charge_looks, finish, hash_value, Equality, KeyIndex};
use super::aggregate::Visitor;
use super::*;

/// The different rows seen so far, compared with one collation for each column.
///
/// They are found by hashing, unless a collation has no hash: then every row is compared with all
/// of them.
pub(super) struct RowDedup<'a> {
    collations: Vec<&'a Collation>,
    /// `None` if a collation cannot be hashed.
    equalities: Option<Vec<Equality<'a>>>,
    index: KeyIndex,
    /// One row after the other.
    values: Vec<SqlValue>,
    mem: MemoryGuard<'a>,
}

impl<'a> RowDedup<'a> {
    pub(super) fn new(
        collations: &[&'a Collation],
        meter: Option<&'a dyn xdb_core::Meter>,
    ) -> Self {
        Self {
            collations: collations.to_vec(),
            equalities: collations.iter().map(|c| Equality::new(c)).collect(),
            index: KeyIndex::default(),
            values: Vec::new(),
            mem: MemoryGuard::new(meter),
        }
    }

    /// The hash of a row, if it has one, and whether the row is there.
    fn find<'r>(
        &self,
        row: impl Iterator<Item = &'r SqlValue> + Clone,
        options: &QueryOptions,
    ) -> SqlResult<(u64, bool)> {
        let width = self.collations.len();
        let Some(equalities) = &self.equalities else {
            for seen in self.values.chunks_exact(width) {
                aggregate::charge_steps(options, 1)?;
                let mut pairs = seen.iter().zip(row.clone()).zip(&self.collations);
                if pairs.all(|((a, b), c)| mem_compare(a, b, Some(*c)) == Ordering::Equal) {
                    return Ok((0, true));
                }
            }
            return Ok((0, false));
        };
        let hash = row
            .clone()
            .zip(equalities)
            .fold(0, |h, (v, equality)| hash_value(h, v, equality.kind));
        let hash = finish(hash);
        let (found, looked) = self.index.find(hash, |i| {
            let seen = &self.values[i * width..(i + 1) * width];
            let mut pairs = seen.iter().zip(row.clone()).zip(equalities);
            pairs.all(|((a, b), equality)| equality.same(a, b))
        });
        charge_looks(options, looked)?;
        Ok((hash, found.is_some()))
    }

    pub(super) fn contains(&self, row: &[SqlValue], options: &QueryOptions) -> SqlResult<bool> {
        Ok(self.find(row.iter(), options)?.1)
    }

    /// Add a row. Returns `false` if it was there already.
    pub(super) fn insert(&mut self, row: &[SqlValue], options: &QueryOptions) -> SqlResult<bool> {
        self.insert_values(row.iter(), options)
    }

    fn insert_values<'r>(
        &mut self,
        row: impl Iterator<Item = &'r SqlValue> + Clone,
        options: &QueryOptions,
    ) -> SqlResult<bool> {
        let (hash, found) = self.find(row.clone(), options)?;
        if found {
            return Ok(false);
        }
        if self.equalities.is_some() {
            self.index.insert(hash);
        }
        // As `estimate_row_bytes`, but before there are copies.
        let bytes: u64 = row.clone().map(estimate_value_bytes).sum();
        self.mem.reserve(bytes.saturating_add(64))?;
        self.values.extend(row.cloned());
        Ok(true)
    }
}

impl QueryExec<'_> {
    /// The first row for each different result of a `SELECT DISTINCT` from a single table, whose
    /// other rows are not collected. `None`, before any is read, if there is no such way.
    ///
    /// The scan ends as soon as there are `cap` rows.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(super) fn try_distinct_scan<'q>(
        &self,
        core: &'q SelectCore,
        order_by: Option<&[OrderingTerm]>,
        cap: Option<usize>,
        needed_col_names: Option<&[&str]>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> SqlResult<Option<(Relation, Vec<ProjectedItem<'q>>, Vec<Vec<SqlValue>>, Vec<PrecomputedRow>)>>
    {
        if core.group_by.is_some()
            || core.group_by_all
            || core.having.is_some()
            || core.windows.is_some()
            || core.from_first
        {
            return Ok(None);
        }
        let Some(source) = self.scanned_table(core, needed_col_names)? else {
            return Ok(None);
        };
        let rel = &source.rel;
        let expanded = expand_result_columns(self, core, rel)?;
        let order_by = order_by.unwrap_or(&[]).iter().map(|t| &t.expr);
        if expanded.iter().map(|p| &*p.expr).chain(order_by).any(|e| {
            expr_contains_aggregate(e, self.options) || expr_contains_window(e)
        }) {
            return Ok(None);
        }

        let compiled = match &core.where_clause {
            Some(e) => self.row_filter(rel, e, outer_scopes, env)?,
            None => None,
        };
        let mut scopes = outer_scopes.to_vec();
        scopes.push(rel.scope(&[]));
        let mut columns: Vec<usize> = Vec::with_capacity(expanded.len());
        let mut computed: Vec<RowExpr<'_, '_>> = Vec::new();
        let mut collations = Vec::with_capacity(expanded.len());
        let mut computed_collations = Vec::new();
        for item in &expanded {
            if let Some(index) = item.direct_col {
                columns.push(index);
            } else {
                self.validate_expr_and_subqueries(&item.expr, &scopes)?;
                computed.push(RowExpr::new(&item.expr, &scopes, env));
            }
            let collation = expr_collation(&item.expr, &scopes).name;
            let collation = collation.as_deref().filter(|name| !name.is_empty());
            let collation = env.lookup_collation(collation.unwrap_or("BINARY"))?;
            match item.direct_col {
                Some(_) => collations.push(collation),
                None => computed_collations.push(collation),
            }
        }
        collations.append(&mut computed_collations);
        drop(scopes);

        let mut dedup = RowDedup::new(&collations, self.options.meter.as_deref());
        let mut mem = self.make_mem_guard();
        let mut rows: Vec<Vec<SqlValue>> = Vec::new();
        let mut results: Vec<PrecomputedRow> = Vec::new();
        let mut values: Vec<SqlValue> = Vec::with_capacity(computed.len());
        let mut large = self.large_values();
        if cap == Some(0) {
            return Ok(Some((source.rel, expanded, rows, results)));
        }
        let from_index = match (columns.as_slice(), cap) {
            ([column, others @ ..], None)
                if computed.is_empty() && others.iter().all(|c| c == column) =>
            {
                let kind = |c: &&Collation| Equality::new(c).map(|e| e.kind);
                let kinds: Vec<_> = collations.iter().map(kind).collect();
                self.values_of_column(core, &source, *column, &kinds, true, false)?
            }
            _ => None,
        };
        let mut add = |row: &[SqlValue]| {
            self.charge_steps(1)?;
            if !computed.is_empty() {
                let mut scope = rel.scope(&[]);
                scope.values = row;
                let one = [scope];
                let mut all = Vec::new();
                let scopes: &[EvalScope<'_>] = if outer_scopes.is_empty() {
                    &one
                } else {
                    all.extend(outer_scopes.iter().chain(&one).cloned());
                    &all
                };
                values.clear();
                large.clear();
                for e in &computed {
                    let v = e.eval(scopes, env)?;
                    large.add(&v)?;
                    values.push(v);
                }
            }
            // The columns first: the order makes no difference for what is the same.
            let result = columns.iter().map(|&i| &row[i]).chain(&values);
            if !dedup.insert_values(result, self.options)? {
                return Ok(true);
            }
            mem.reserve(estimate_row_bytes(row))?;
            rows.push(row.to_vec());
            if !computed.is_empty() {
                // Evaluating them again could give something else, as with `random()`.
                let mut slots = PrecomputedRow::with_capacity(computed.len());
                let items = expanded.iter().filter(|p| p.direct_col.is_none());
                for (item, v) in items.zip(values.drain(..)) {
                    let span = item.expr.span();
                    slots.push(span.start, span.end, v, false);
                }
                mem.reserve(slots.heap_bytes())?;
                results.push(slots);
            }
            Ok(cap.is_none_or(|cap| rows.len() < cap))
        };
        if let Some((column, different)) = from_index {
            let mut row = vec![SqlValue::Null; rel.columns.len()];
            for v in different {
                row[column] = v.value;
                add(&row)?;
            }
        } else {
            let visitor = Visitor::default();
            self.visit_where(core, &source, compiled, visitor, outer_scopes, env, &mut add)?;
        }
        Ok(Some((source.rel, expanded, rows, results)))
    }
}
