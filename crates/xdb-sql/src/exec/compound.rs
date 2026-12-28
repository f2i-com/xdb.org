//! Affinity of the columns of a compound `SELECT`.
//!
//! As a table (view, `FROM` subquery, CTE), a compound has one affinity per column, made from all
//! its branches. As the operand of a comparison (`x IN (SELECT ...)`, `x = (SELECT ...)`) it has
//! those of its last branch.

use super::names::Found;
use super::{
    Affinity, BinaryOp, Expr, QueryExec, ResultColumn, SelectBody, SelectCore, SelectStmt,
    SelectWithMeta, UnaryOp,
};
use crate::errors::SqlResult;
use crate::eval::EvalScope;

const NUMBER: u8 = 1;
const TEXT: u8 = 2;
const BLOB: u8 = 4;
const ANY: u8 = NUMBER | TEXT | BLOB;

/// Affinity of one result column (`sqlite3SubqueryColumnTypes`, `select.c`).
#[derive(Clone, Copy)]
pub(super) struct CompoundAffinity {
    /// That of the first branch that has any.
    affinity: Affinity,
    /// Types the other branches may produce.
    others: u8,
    first_is_cast: bool,
}

impl CompoundAffinity {
    pub(super) fn result(self) -> Affinity {
        let numeric = self.affinity >= Affinity::Numeric;
        if (self.affinity == Affinity::Text && self.others & NUMBER != 0)
            || (numeric && self.others & TEXT != 0)
        {
            Affinity::Blob
        } else if numeric && self.first_is_cast {
            Affinity::Flexnum
        } else {
            self.affinity
        }
    }
}

/// The expression behind each of `width` results, `None` for a column that comes from `*`.
fn result_exprs(core: &SelectCore, width: usize) -> Vec<Option<&Expr>> {
    let exprs = core.columns.iter().map(|rc| match rc {
        ResultColumn::Expr(re) => Some(&re.expr),
        ResultColumn::Star(_) => None,
    });
    let mut out = vec![None; width];
    // Those before the first `*` count from the left, those after the last one from the right.
    for (slot, e) in out.iter_mut().zip(exprs.clone().take_while(Option::is_some)) {
        *slot = e;
    }
    for (slot, e) in out.iter_mut().rev().zip(exprs.rev().take_while(Option::is_some)) {
        *slot = e;
    }
    out
}

fn is_cast(e: &Expr) -> bool {
    matches!(e, Expr::Cast { .. })
}

impl QueryExec<'_> {
    /// Take the next branch, whose own columns have `affinities`, into account.
    pub(super) fn add_branch_affinities(
        &self,
        branch: &SelectBody,
        affinities: impl ExactSizeIterator<Item = Affinity>,
        so_far: &mut Vec<CompoundAffinity>,
    ) {
        let width = affinities.len();
        let exprs = match branch {
            SelectBody::Core(core) => result_exprs(core, width),
            _ => vec![None; width],
        };
        let first = so_far.is_empty();
        for (i, affinity) in affinities.enumerate() {
            let types = || match (branch, exprs[i]) {
                (SelectBody::Values(v), _) => {
                    let column = v.rows.iter().filter_map(|r| r.items.get(i));
                    column.fold(0, |m, e| m | self.possible_types(e, None, Affinity::None))
                }
                (SelectBody::Core(core), Some(e)) => self.possible_types(e, Some(core), affinity),
                _ => types_of_affinity(affinity),
            };
            if first {
                so_far.push(CompoundAffinity {
                    affinity,
                    others: if affinity == Affinity::None { types() } else { 0 },
                    first_is_cast: exprs[i].is_some_and(is_cast),
                });
            } else if let Some(c) = so_far.get_mut(i) {
                if c.affinity == Affinity::None && affinity != Affinity::None {
                    c.affinity = affinity;
                } else {
                    c.others |= types();
                }
            }
        }
    }

    /// Types `e` may produce (`sqlite3ExprDataType`, `expr.c`), `affinity` being its own.
    fn possible_types(&self, e: &Expr, core: Option<&SelectCore>, affinity: Affinity) -> u8 {
        match e {
            Expr::Collate { operand, .. } => self.possible_types(operand, core, affinity),
            Expr::Unary {
                op: UnaryOp::Pos,
                operand,
                ..
            } => {
                let affinity = match operand.as_ref() {
                    Expr::Column(_) => self.column_affinity(operand, core),
                    _ => affinity,
                };
                self.possible_types(operand, core, affinity)
            }
            Expr::Column(c)
                // Only a stored table can have a column with that name.
                if crate::eval::truth_keyword(e).is_some()
                    && !core.is_some_and(|core| {
                        let column = self.sources(core).find(self, None, &c.column.name);
                        matches!(column, Found::Column { .. })
                    }) =>
            {
                NUMBER
            }
            Expr::Null { .. } => 0,
            Expr::String(_) => TEXT,
            Expr::Blob(_) => BLOB,
            Expr::Binary {
                op: BinaryOp::Concat,
                ..
            } => TEXT | BLOB,
            Expr::Binary {
                op: BinaryOp::Ptr | BinaryOp::Ptr2,
                ..
            }
            | Expr::Like { .. }
            | Expr::CurrentTime { .. }
            | Expr::Variable(_)
            | Expr::Function(_) => ANY,
            Expr::Column(_) | Expr::Subquery { .. } | Expr::Cast { .. } | Expr::Vector { .. } => {
                types_of_affinity(affinity)
            }
            Expr::Case {
                whens, else_expr, ..
            } => {
                let results = whens.iter().map(|w| &w.then).chain(else_expr.as_deref());
                results.fold(0, |m, e| {
                    m | self.possible_types(e, core, self.column_affinity(e, core))
                })
            }
            _ => NUMBER,
        }
    }

    /// Affinity of a column or `CAST` inside a result of `core`, if that is easy to tell.
    fn column_affinity(&self, e: &Expr, core: Option<&SelectCore>) -> Affinity {
        let found = match e {
            Expr::Column(c) => core.and_then(|core| {
                let table = c.table.as_ref().map(|t| t.name.as_str());
                match self.sources(core).find(self, table, &c.column.name) {
                    Found::Column { column: None, .. } => Some(Affinity::Integer),
                    _ => Some(self.table_column(core.from.as_ref()?, c)?.affinity),
                }
            }),
            _ => crate::eval::expr_affinity(e, &[]),
        };
        found.unwrap_or(Affinity::None)
    }

    /// If `stmt` is a compound, give its result, which is about to be compared with something, the
    /// affinities and collations of its last branch.
    pub(super) fn as_operand(
        &self,
        stmt: &SelectStmt,
        outer_scopes: &[EvalScope<'_>],
        mut result: SelectWithMeta,
    ) -> SqlResult<SelectWithMeta> {
        if let SelectBody::Compound { right, .. } = &stmt.body {
            let last = SelectStmt {
                span: stmt.span,
                with: stmt.with.clone(),
                body: right.as_ref().clone(),
                order_by: None,
                order_by_all: None,
                limit: None,
            };
            let checker = self.child_with_ctes(self.ctes.clone()).with_validate_only();
            let meta = checker.execute_select_stmt_meta(&last, outer_scopes)?;
            (_, result.1, result.2, _) = super::split_column_meta(meta);
        }
        Ok(result)
    }

    /// Affinity of a result column that is a scalar subquery.
    pub(super) fn subquery_affinity(&self, e: &Expr, scopes: &[EvalScope<'_>]) -> Option<Affinity> {
        match e {
            Expr::Collate { operand, .. } => self.subquery_affinity(operand, scopes),
            Expr::Subquery { select, .. } => {
                let checker = self.child_with_ctes(self.ctes.clone()).with_validate_only();
                let meta = checker.execute_select_stmt_meta(select, scopes).ok()?;
                let result = super::split_column_meta(meta);
                *checker.as_operand(select, scopes, result).ok()?.1.first()?
            }
            _ => None,
        }
    }
}

fn types_of_affinity(affinity: Affinity) -> u8 {
    match affinity {
        Affinity::Text => TEXT | BLOB,
        a if a >= Affinity::Numeric => NUMBER | BLOB,
        _ => ANY,
    }
}
