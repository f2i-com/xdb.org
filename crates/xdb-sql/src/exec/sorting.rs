//! What the terms of `ORDER BY` mean, and sorting before the result columns are computed.

use std::vec::IntoIter;

use super::*;

/// Where the values of a term come from.
pub(super) enum OrderTermPlan {
    /// A result column.
    OutCol(usize),
    /// A column of `FROM`.
    FromCol(usize),
    Expr {
        needs_aliases: bool,
    },
}

/// What `ORDER BY` can refer to apart from the result columns.
#[derive(Clone, Copy)]
pub(super) struct FromNames<'r> {
    pub columns: &'r [ScopeColumn],
    pub using_hidden: &'r [bool],
    pub source_ids: &'r [u32],
    /// The result columns whose names come before those of `FROM`.
    pub explicit_aliases: &'r [bool],
}

impl<'r> FromNames<'r> {
    pub fn scope(&self, values: &'r [SqlValue]) -> EvalScope<'r> {
        let mut scope = EvalScope::simple(self.columns, values);
        scope.hidden_unqualified = Some(self.using_hidden);
        scope.source_ids = Some(self.source_ids);
        scope
    }
}

/// Values of result columns that were computed to sort by them, in the order of the rows.
pub(super) type ComputedColumns = Vec<Option<IntoIter<SqlValue>>>;

enum Key<'q> {
    Column(usize),
    /// The values for all rows, and which result column they are, if any.
    Computed(&'q Expr, Option<usize>, Vec<SqlValue>),
}

impl Key<'_> {
    fn of_row<'v>(&'v self, rows: &'v [Vec<SqlValue>], row: usize) -> &'v SqlValue {
        match self {
            Key::Column(c) => &rows[row][*c],
            Key::Computed(_, _, values) => &values[row],
        }
    }
}

impl QueryExec<'_> {
    /// Term number `at` of the `ORDER BY` of a query that is no compound, and how it compares.
    pub(super) fn plan_order_term<'e>(
        &self,
        at: usize,
        term: &OrderingTerm,
        out_cols: &[ScopeColumn],
        from: Option<FromNames<'_>>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'e>,
    ) -> SqlResult<(OrderTermPlan, &'e Collation)> {
        if let Some((ord, collation)) = integer_ordinal_with_collation(&term.expr) {
            if ord < 1 || ord > out_cols.len() {
                return Err(SqlError::runtime(format!(
                    "{} ORDER BY term out of range - should be between 1 and {}",
                    ordinal_label(at + 1),
                    out_cols.len()
                )));
            }
            let collation = collation.unwrap_or(&out_cols[ord - 1].collation);
            return Ok((
                OrderTermPlan::OutCol(ord - 1),
                env.lookup_collation(collation)?,
            ));
        }
        if let Some((name, collation)) = bare_unqualified_col_and_coll(&term.expr) {
            let is_free =
                |i: usize| from.is_none_or(|f| f.explicit_aliases.get(i).copied().unwrap_or(false));
            let mut named = out_cols.iter().enumerate();
            if let Some((i, c)) =
                named.find(|(i, c)| is_free(*i) && c.name.eq_ignore_ascii_case(name))
            {
                let collation = env.lookup_collation(collation.unwrap_or(&c.collation))?;
                return Ok((OrderTermPlan::OutCol(i), collation));
            }
        }

        let mut collation = None;
        if let Some(from) = from {
            let aliases: Vec<(SharedStr, SqlValue, Affinity, SharedStr)> = out_cols
                .iter()
                .map(|c| {
                    (
                        c.name.clone(),
                        SqlValue::Null,
                        c.affinity,
                        c.collation.clone(),
                    )
                })
                .collect();
            let mut scopes = outer_scopes.to_vec();
            let mut scope = from.scope(&[]);
            scope.aliases = Some(&aliases);
            scopes.push(scope);
            collation = expr_collation(&term.expr, &scopes).name;
        }
        if collation.is_none() {
            let mut scopes = outer_scopes.to_vec();
            scopes.push(EvalScope::simple(out_cols, &[]));
            collation = expr_collation(&term.expr, &scopes).name;
        }
        let collation = env.lookup_collation(collation.as_deref().unwrap_or("BINARY"))?;

        let mut inner = &term.expr;
        while let Expr::Collate { operand, .. } = inner {
            inner = operand;
        }
        if let (Expr::Column(c), Some(from)) = (inner, from) {
            if let Some(i) =
                resolve_direct_from_col(c, from.columns, from.using_hidden, from.source_ids)
            {
                return Ok((OrderTermPlan::FromCol(i), collation));
            }
        }
        let mut names = HashSet::new();
        collect_unqualified_col_names(&term.expr, &mut names);
        let needs_aliases = !names.is_empty()
            && (out_cols.iter()).any(|c| names.contains(&c.name.to_ascii_lowercase()));
        Ok((OrderTermPlan::Expr { needs_aliases }, collation))
    }

    /// Sort the rows of `FROM` (or the groups) by the terms of `ORDER BY` and leave only the first
    /// `wanted`, so that the result columns need not be computed for the others.
    ///
    /// `None` if nothing was done. That includes errors, which the ordinary way will find again
    /// and report in the right order.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sort_first_rows(
        &self,
        terms: &[OrderingTerm],
        wanted: usize,
        items: &[ProjectedItem<'_>],
        out_cols: &[ScopeColumn],
        from: FromNames<'_>,
        rows: &mut Vec<Vec<SqlValue>>,
        precomputed: &mut Vec<PrecomputedRow>,
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
    ) -> Option<ComputedColumns> {
        let mut keys = Vec::with_capacity(terms.len());
        let mut collations = Vec::with_capacity(terms.len());
        for (at, term) in terms.iter().enumerate() {
            let (plan, collation) = self
                .plan_order_term(at, term, out_cols, Some(from), outer_scopes, env)
                .ok()?;
            collations.push(collation);
            keys.push(match plan {
                OrderTermPlan::FromCol(c) => Key::Column(c),
                OrderTermPlan::OutCol(i) => match items[i].direct_col {
                    Some(c) => Key::Column(c),
                    None => Key::Computed(&items[i].expr, Some(i), Vec::new()),
                },
                OrderTermPlan::Expr { needs_aliases } => {
                    if needs_aliases && uses_alias(&term.expr, out_cols, from) {
                        return None;
                    }
                    Key::Computed(&term.expr, None, Vec::new())
                }
            });
        }
        let mut mem = self.make_mem_guard();
        self.compute_keys(
            &mut keys,
            from,
            rows,
            precomputed,
            outer_scopes,
            env,
            &mut mem,
        )
        .ok()?;

        let n = rows.len() as u64;
        let depth = u64::from(u64::BITS - n.leading_zeros());
        self.charge_steps((n.saturating_mul(depth) / 4).max(1))
            .ok()?;
        mem.reserve(n.saturating_mul(16)).ok()?;
        let by_keys = |a: &usize, b: &usize| {
            for ((key, term), collation) in keys.iter().zip(terms).zip(&collations) {
                let order = compare_ordered_val(
                    key.of_row(rows, *a),
                    key.of_row(rows, *b),
                    term.order.unwrap_or(SortOrder::Asc),
                    term.nulls,
                    collation,
                );
                if order != Ordering::Equal {
                    return order;
                }
            }
            a.cmp(b)
        };
        let mut first: Vec<usize> = (0..rows.len()).collect();
        if wanted < first.len() {
            first.select_nth_unstable_by(wanted, by_keys);
            first.truncate(wanted);
        }
        first.sort_unstable_by(by_keys);

        let mut computed: ComputedColumns = items.iter().map(|_| None).collect();
        for key in keys {
            if let Key::Computed(_, Some(i), mut values) = key {
                if computed[i].is_none() {
                    let take = |&row: &usize| std::mem::replace(&mut values[row], SqlValue::Null);
                    computed[i] = Some(first.iter().map(take).collect::<Vec<_>>().into_iter());
                }
            }
        }
        *rows = (first.iter().map(|&row| std::mem::take(&mut rows[row]))).collect();
        if !precomputed.is_empty() {
            let take =
                |&row: &usize| std::mem::replace(&mut precomputed[row], PrecomputedRow::new());
            *precomputed = first.iter().map(take).collect();
        }
        Some(computed)
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_keys(
        &self,
        keys: &mut [Key<'_>],
        from: FromNames<'_>,
        rows: &[Vec<SqlValue>],
        precomputed: &[PrecomputedRow],
        outer_scopes: &[EvalScope<'_>],
        env: &EvalEnv<'_>,
        mem: &mut MemoryGuard<'_>,
    ) -> SqlResult<()> {
        let mut to_compute: Vec<_> = keys
            .iter_mut()
            .filter_map(|key| match key {
                Key::Column(_) => None,
                Key::Computed(e, _, values) => Some((&**e, values)),
            })
            .collect();
        self.charge_steps(rows.len() as u64)?;
        if to_compute.is_empty() {
            return Ok(());
        }
        let mut compiled = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            let mut scope = from.scope(row);
            if let Some(p) = precomputed.get(r) {
                scope.precomputed = Some(&p.slots);
                scope.precomputed_json = Some(&p.is_json);
            }
            let mut push = |values: &mut Vec<SqlValue>, v: SqlValue| {
                mem.reserve(estimate_value_bytes(&v))?;
                values.push(v);
                Ok::<_, SqlError>(())
            };
            if outer_scopes.is_empty() && precomputed.is_empty() {
                let scopes = [scope];
                if compiled.is_empty() {
                    compiled = compile_all(to_compute.iter().map(|(e, _)| *e), &scopes, env);
                }
                for ((_, values), e) in to_compute.iter_mut().zip(&compiled) {
                    push(values, e.eval(&scopes, env)?)?;
                }
            } else {
                let mut scopes = outer_scopes.to_vec();
                scopes.push(scope);
                for (e, values) in &mut to_compute {
                    push(values, eval_expr(e, &scopes, env)?)?;
                }
            }
        }
        Ok(())
    }
}

/// Might a name in `e` be that of a result column and of no column of `FROM`?
fn uses_alias(e: &Expr, out_cols: &[ScopeColumn], from: FromNames<'_>) -> bool {
    let mut names = HashSet::new();
    collect_unqualified_col_names(e, &mut names);
    names.iter().any(|name| {
        out_cols.iter().any(|c| c.is_named(name)) && !from.columns.iter().any(|c| c.is_named(name))
    })
}
