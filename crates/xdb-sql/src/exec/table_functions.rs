//! Joins with table-valued functions whose arguments are columns of the other side, above all
//! `FROM t, json_each(t.doc)`.

use xdb_parser::FromFunction;

use super::probe::all_of;
use super::pushdown::may_fail;
use super::*;
use crate::eval::is_row_local;
use crate::functions::{each_columns, each_rows, TableValuedResult};

/// The function and how its rows are joined.
pub(super) struct FunctionJoin<'q> {
    pub function: &'q FromFunction,
    pub is_left: bool,
    pub on: Option<&'q Expr>,
    /// Rows that do not pass this are of no use. It may have names that are not known here.
    pub filter: Option<&'q Expr>,
    /// So many rows are enough.
    pub cap: Option<usize>,
}

impl QueryExec<'_> {
    /// Is this the built-in `json_each` (false) or `json_tree` (true)?
    pub(super) fn each_function(&self, ff: &FromFunction) -> Option<bool> {
        let is_tree = ff.name.name.eq_ignore_ascii_case("json_tree");
        if !is_tree && !ff.name.name.eq_ignore_ascii_case("json_each") {
            return None;
        }
        let schema = ff.schema.as_ref().map(|n| n.name.as_str());
        let of_catalog = self.catalog.call_tvf(schema, &ff.name.name, &[], None);
        matches!(of_catalog, Ok(None)).then_some(is_tree)
    }

    fn call_table_function(
        &self,
        ff: &FromFunction,
        args: &[SqlValue],
        needed: Option<&[&str]>,
        env: &EvalEnv<'_>,
    ) -> SqlResult<TableValuedResult> {
        let schema = ff.schema.as_ref().map(|n| n.name.as_str());
        let name = ff.name.name.as_str();
        let meter = self.options.meter.as_deref();
        if let Some(result) = self.catalog.call_tvf(schema, name, args, meter)? {
            return Ok(result);
        }
        call_builtin_tvf_with_limit(&name.to_ascii_lowercase(), args, &env.fn_ctx, None, needed)?
            .ok_or_else(|| SqlError::runtime(format!("no such table: {name}")))
    }

    pub(super) fn join_table_function(
        &self,
        mut left: Relation,
        join: &FunctionJoin<'_>,
        needed: Option<&[&str]>,
        outer_scopes: &[EvalScope<'_>],
    ) -> SqlResult<Relation> {
        let env = self.make_env();
        let ff = join.function;
        let left_rows = std::mem::take(&mut left.rows);
        let width = left.columns.len();
        let each = self.each_function(ff);
        let arguments = |row: &[SqlValue]| -> SqlResult<Vec<SqlValue>> {
            let mut scopes = outer_scopes.to_vec();
            scopes.push(left.scope(row));
            ff.args
                .iter()
                .map(|a| eval_expr(a, &scopes, &env))
                .collect()
        };

        // The first call tells the columns.
        let mut first = None;
        let names = if left_rows.is_empty() {
            let mut scopes = outer_scopes.to_vec();
            scopes.push(left.scope(&[]));
            for a in &ff.args {
                self.validate_expr_and_subqueries(a, &scopes)?;
            }
            let nulls = vec![SqlValue::Null; ff.args.len()];
            self.call_table_function(ff, &nulls, needed, &env)?.columns
        } else if each.is_some() {
            each_columns()
        } else {
            let result = self.call_table_function(ff, &arguments(&left_rows[0])?, needed, &env)?;
            first = Some(result.rows);
            result.columns
        };
        let alias = ff.alias.as_ref().unwrap_or(&ff.name).name.as_str();
        let source_id = left.source_ids.iter().max().map_or(0, |id| id + 1);
        let right = relation_from_tvf(
            alias,
            TableValuedResult {
                columns: names,
                rows: Vec::new(),
            },
        );
        let mut rel = Relation {
            columns: left.columns.iter().cloned().chain(right.columns).collect(),
            star_hidden: [left.star_hidden.as_slice(), &right.star_hidden].concat(),
            using_hidden: [left.using_hidden.as_slice(), &right.using_hidden].concat(),
            source_ids: left.source_ids.clone(),
            rows: Vec::new(),
        };
        rel.source_ids.resize(rel.columns.len(), source_id);

        let usable = join.filter.and_then(|e| self.conditions_on(&rel, e));
        let mut on = None;
        if let Some(e) = join.on {
            on = self.row_filter(&rel, e, outer_scopes, &env)?;
        }
        let mut filter = None;
        if let Some(e) = &usable {
            filter = self.row_filter(&rel, e, outer_scopes, &env)?;
        }
        let mut mem = self.make_mem_guard();
        let mut rows: Vec<Vec<SqlValue>> = Vec::new();
        let is_enough = |rows: &[Vec<SqlValue>]| join.cap.is_some_and(|cap| rows.len() >= cap);
        for mut row in left_rows {
            if is_enough(&rows) {
                break;
            }
            self.charge_steps(1)?;
            let found = match (first.take(), each) {
                (Some(rows), _) => rows,
                (None, Some(is_tree)) => {
                    each_rows(is_tree, &arguments(&row)?, &env.fn_ctx, needed)?
                }
                (None, None) => {
                    self.call_table_function(ff, &arguments(&row)?, needed, &env)?
                        .rows
                }
            };
            row.resize(rel.columns.len(), SqlValue::Null);
            let passes = |row: &[SqlValue], compiled: &mut Option<_>, e: Option<&Expr>| match e {
                Some(e) => self.keep_row(&rel, compiled, e, row, outer_scopes, &env),
                None => Ok(true),
            };
            let mut is_matched = false;
            for values in found {
                self.charge_steps(1)?;
                row.truncate(width);
                row.extend(values);
                if !passes(&row, &mut on, join.on)? {
                    continue;
                }
                is_matched = true;
                if passes(&row, &mut filter, usable.as_ref())? {
                    mem.reserve(estimate_row_bytes(&row))?;
                    rows.push(row.clone());
                    if is_enough(&rows) {
                        break;
                    }
                }
            }
            if join.is_left && !is_matched {
                row[width..].fill(SqlValue::Null);
                if passes(&row, &mut filter, usable.as_ref())? {
                    mem.reserve(estimate_row_bytes(&row))?;
                    rows.push(row);
                }
            }
        }
        drop((on, filter));
        rel.rows = rows;
        Ok(rel)
    }

    /// The parts of a condition in which every column has the name of its table.
    pub(super) fn parts_naming_tables(&self, condition: &Expr) -> Option<Expr> {
        let mut parts = Vec::new();
        collect_and_conjuncts(condition, &mut parts);
        let names_tables = |e: &Expr| {
            let mut all = true;
            let looked = aliases::rewrite_columns(&mut e.clone(), &mut |c| {
                all &= c.table.is_some();
                Ok(None)
            });
            all && looked.is_ok()
        };
        all_of(
            parts
                .into_iter()
                .filter(|e| is_row_local(e, self.options) && names_tables(e)),
        )
    }

    /// The parts of a condition that depend on nothing but the columns of `rel` and that cannot
    /// raise an error.
    fn conditions_on(&self, rel: &Relation, condition: &Expr) -> Option<Expr> {
        let mut parts = Vec::new();
        collect_and_conjuncts(condition, &mut parts);
        let is_known = |e: &Expr| {
            let mut all = true;
            let looked = aliases::rewrite_columns(&mut e.clone(), &mut |c| {
                all &= resolve_direct_from_col(c, &rel.columns, &rel.using_hidden, &rel.source_ids)
                    .is_some();
                Ok(None)
            });
            all && looked.is_ok()
        };
        all_of(
            parts
                .into_iter()
                .filter(|e| is_row_local(e, self.options) && !may_fail(e) && is_known(e)),
        )
    }
}
