//! `WHERE` conditions on a view, a `FROM` subquery or a CTE, applied inside it.
//!
//! `SELECT * FROM v WHERE id = 5` would otherwise build all of `v` first. The conditions are copied
//! into the inner `SELECT`, where they can use its indexes. They stay in the outer query as well,
//! so what is copied only has to accept every row the original accepts.
//!
//! A condition is copied if it uses nothing but constants and output columns that the inner query
//! selects as they are: those have the same value, affinity and collation inside and outside.
//! Adding it must not change anything but which rows come out, which rules out inner queries with
//! `LIMIT`, window functions or `DISTINCT`. With `GROUP BY`, only comparisons of grouping columns
//! qualify, since they keep or drop whole groups.
//!
//! If nothing else happens to the rows, `ORDER BY ... LIMIT` is copied in the same way.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::aliases::rewrite_columns;
use super::{
    collect_and_conjuncts, derive_column_name, expr_contains_aggregate, expr_contains_window,
    expr_is_uncorrelated_depth, is_valid_schema_name, join_flag, parse_statement_metered,
    Affinity, BinaryOp, EvalScope, Expr, FromSource, LimitClause, OrderingTerm, ParseOptions,
    QueryExec, ResultColumn,
    ScopeColumn, SelectBody, SelectCore, SelectStmt, SqlValue, Statement,
};
use crate::catalog::ViewMeta;
use crate::errors::{SqlError, SqlResult};
use crate::eval::{expr_structural_eq_ci, resolve_column};
use xdb_parser::{
    ColumnRef, Name, NumberLiteral, QuoteStyle, Span, StringLiteral, TypeName, UnaryOp,
};

/// Parsed views, by the SQL that defines them.
pub(super) type ViewCache = Rc<RefCell<HashMap<String, Rc<SelectStmt>>>>;

/// One result column of an inner query.
struct Output {
    name: String,
    /// The column it is, if it is just that.
    source: Option<ColumnRef>,
}

/// What the outer query does with the rows of an inner one.
#[derive(Clone, Copy, Default)]
pub(super) struct Reader<'q> {
    /// What the outer query calls the inner one.
    pub alias: Option<&'q str>,
    /// Rows that fail this are of no use.
    pub filter: Option<&'q Expr>,
    /// `filter` cannot mean columns of other tables next to the inner query.
    pub names_complete: bool,
    /// Where names `filter` takes from enclosing queries are found.
    pub scopes: &'q [EvalScope<'q>],
    /// How many rows that pass are enough, if any will do.
    pub cap: Option<usize>,
    /// How many are enough if they are the first by these terms.
    pub top: Option<(&'q SelectCore, &'q [OrderingTerm], usize)>,
}

/// An inner query changed for its reader.
pub(super) struct Pushed {
    pub select: SelectStmt,
    /// How many of its rows are enough.
    pub cap: Option<usize>,
}

fn quoted(name: &str, span: Span) -> Name {
    Name {
        span,
        name: name.to_string(),
        // Never taken for a string or for `true` / `false`.
        quote: QuoteStyle::Bracket,
    }
}

pub(super) fn is_comparison(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::Is
            | BinaryOp::IsNot
    )
}

pub(super) fn is_constant(e: &Expr) -> bool {
    match e {
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Null { .. }
        | Expr::Boolean { .. }
        | Expr::Variable(_) => true,
        Expr::Unary { operand, .. } | Expr::Cast { operand, .. } => is_constant(operand),
        _ => false,
    }
}

/// Does `e` only compare columns with constants? Equal values then always get the same answer.
fn compares_columns_with_constants(e: &Expr) -> bool {
    let column = |e: &Expr| matches!(e, Expr::Column(_));
    match e {
        Expr::Binary {
            op, left, right, ..
        } => {
            is_comparison(*op)
                && ((column(left) && is_constant(right)) || (is_constant(left) && column(right)))
        }
        Expr::Between {
            operand, low, high, ..
        } => column(operand) && is_constant(low) && is_constant(high),
        Expr::InList { operand, items, .. } => column(operand) && items.iter().all(is_constant),
        Expr::IsNull { operand, .. } => column(operand),
        _ => false,
    }
}

/// Can `e` be evaluated in another query's `WHERE`? Subqueries stay where their names resolve.
fn is_movable(e: &Expr) -> bool {
    match e {
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Null { .. }
        | Expr::Boolean { .. }
        | Expr::CurrentTime { .. }
        | Expr::Variable(_)
        | Expr::Column(_) => true,
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. } => is_movable(operand),
        Expr::Binary { left, right, .. } => is_movable(left) && is_movable(right),
        Expr::Like {
            left,
            right,
            escape,
            ..
        } => is_movable(left) && is_movable(right) && escape.as_deref().is_none_or(is_movable),
        Expr::Between {
            operand, low, high, ..
        } => is_movable(operand) && is_movable(low) && is_movable(high),
        Expr::InList { operand, items, .. } => is_movable(operand) && items.iter().all(is_movable),
        Expr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            operand.as_deref().is_none_or(is_movable)
                && else_expr.as_deref().is_none_or(is_movable)
                && whens.iter().all(|w| is_movable(&w.when) && is_movable(&w.then))
        }
        Expr::Function(f) => {
            f.over.is_none()
                && f.filter.is_none()
                && f.order_by.is_none()
                && f.quantifier.is_none()
                && f.args.iter().all(is_movable)
        }
        _ => false,
    }
}

/// May evaluating `e` raise an error? Then it must not run before a condition that guards it.
fn may_fail(e: &Expr) -> bool {
    match e {
        Expr::Unary { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::Collate { operand, .. } => may_fail(operand),
        Expr::Binary {
            op, left, right, ..
        } => matches!(op, BinaryOp::Ptr | BinaryOp::Ptr2) || may_fail(left) || may_fail(right),
        Expr::Like { .. } | Expr::Function(_) | Expr::Case { .. } => true,
        Expr::Between {
            operand, low, high, ..
        } => may_fail(operand) || may_fail(low) || may_fail(high),
        Expr::InList { operand, items, .. } => may_fail(operand) || items.iter().any(may_fail),
        _ => false,
    }
}

/// The current value of the enclosing query's column `c`, as an expression that compares like it.
pub(super) fn freeze(
    c: &ColumnRef,
    on_the_left: bool,
    outer_scopes: &[EvalScope<'_>],
) -> Option<Expr> {
    let col = resolve_column(c, outer_scopes, false).ok()?;
    stand_in(&col.value, col.affinity, &col.collation, on_the_left, c.span)
}

/// An expression that compares like a column with this value, affinity and collation. `None` if the
/// value is not of the column's usual type.
pub(super) fn stand_in(
    value: &SqlValue,
    affinity: Affinity,
    collation: &str,
    on_the_left: bool,
    span: Span,
) -> Option<Expr> {
    let number = |text: String, is_float| {
        Expr::Number(NumberLiteral {
            span,
            text,
            is_float,
            is_hex: false,
            separators: false,
        })
    };
    let numeric = matches!(
        affinity,
        Affinity::Integer | Affinity::Real | Affinity::Numeric
    );
    // `CAST` gives the constant the affinity the column has.
    let (literal, cast) = match value {
        SqlValue::Null => (Expr::Null { span }, None),
        SqlValue::Int(i) if numeric && *i != i64::MIN => {
            let n = number(i.unsigned_abs().to_string(), false);
            let n = if *i < 0 { negate(n, span) } else { n };
            (n, Some("NUMERIC"))
        }
        SqlValue::Real(r) if numeric && r.is_finite() => {
            let n = number(format!("{:e}", r.abs()), true);
            let n = if r.is_sign_negative() { negate(n, span) } else { n };
            (n, Some("NUMERIC"))
        }
        SqlValue::Text(t) if affinity == Affinity::Text => {
            let value = std::str::from_utf8(t).ok()?.to_string();
            (Expr::String(StringLiteral { span, value }), Some("TEXT"))
        }
        _ => return None,
    };
    let mut e = match cast {
        Some(ty) => Expr::Cast {
            span,
            operand: Box::new(literal),
            type_name: Some(TypeName {
                span,
                text: ty.to_string(),
                args: Vec::new(),
            }),
        },
        None => literal,
    };
    // The left column's collation would have been used.
    if on_the_left {
        let coll = if collation.is_empty() { "BINARY" } else { collation };
        e = Expr::Collate {
            span,
            operand: Box::new(e),
            collation: quoted(coll, span),
        };
    }
    Some(e)
}

fn negate(e: Expr, span: Span) -> Expr {
    Expr::Unary {
        span,
        op: UnaryOp::Neg,
        operand: Box::new(e),
    }
}

/// An `ORDER BY` term of `outer` as one for `core`, whose results `outer` reads. Only for terms that
/// are just a column.
fn order_inside(
    term: &Expr,
    outer: &SelectCore,
    core: &SelectCore,
    outputs: &[Output],
    alias: Option<&str>,
) -> Option<Expr> {
    let aliased = |core: &SelectCore, name: &str| -> Option<Expr> {
        core.columns.iter().find_map(|rc| match rc {
            ResultColumn::Expr(re)
                if re.alias.as_ref().is_some_and(|a| a.name.eq_ignore_ascii_case(name)) =>
            {
                Some(re.expr.clone())
            }
            _ => None,
        })
    };
    let Expr::Column(c) = term else {
        return None;
    };
    let renamed = match &c.table {
        None => aliased(outer, &c.column.name),
        Some(_) => None,
    };
    let c = match &renamed {
        Some(Expr::Column(c)) => c,
        Some(_) => return None,
        None => c,
    };
    if c.schema.is_some()
        || c.table.as_ref().is_some_and(|t| !alias.is_some_and(|a| a.eq_ignore_ascii_case(&t.name)))
    {
        return None;
    }
    let found = outputs.iter().find(|o| o.name.eq_ignore_ascii_case(&c.column.name))?;
    let source = found.source.as_ref()?;
    // In there, the name could mean another result.
    if source.table.is_none() {
        if let Some(e) = aliased(core, &source.column.name) {
            if !expr_structural_eq_ci(&e, &Expr::Column(source.clone())) {
                return None;
            }
        }
    }
    Some(Expr::Column(source.clone()))
}

impl<'a> QueryExec<'a> {
    /// The `SELECT` that defines a view.
    pub(super) fn view_select(&self, view: &ViewMeta) -> SqlResult<Rc<SelectStmt>> {
        if let Some(select) = self.views.borrow().get(&view.select_sql) {
            return Ok(Rc::clone(select));
        }
        let opts = ParseOptions {
            dialect: self.options.dialect,
            ..ParseOptions::default()
        };
        let stmt = match self.options.meter.as_deref() {
            Some(m) => parse_statement_metered(&view.select_sql, &opts, m)?,
            None => xdb_parser::parse_statement(&view.select_sql, &opts)?,
        };
        let select = match stmt {
            Statement::Select(s) => s,
            Statement::CreateView(cv) => cv.select,
            _ => {
                return Err(SqlError::runtime(format!(
                    "invalid view definition for {}",
                    view.name
                )))
            }
        };
        let select: Rc<SelectStmt> = Rc::from(select);
        self.views
            .borrow_mut()
            .insert(view.select_sql.clone(), Rc::clone(&select));
        Ok(select)
    }

    /// Copy what `reader` does into `select`, whose results the reader calls `names` if that is
    /// given. `self` is what will run `select`. `None` if nothing can be copied.
    pub(super) fn push_into(
        &self,
        select: &SelectStmt,
        names: Option<&[String]>,
        reader: &Reader<'_>,
    ) -> Option<Pushed> {
        if reader.filter.is_none() && reader.top.is_none() {
            return None;
        }
        let SelectBody::Core(core) = &select.body else {
            return None;
        };
        if select.limit.is_some()
            || select.with.is_some()
            || core.from.is_none()
            || core.distinct.is_some()
            || core.group_by_all
            || core.windows.is_some()
        {
            return None;
        }
        let ordering = select.order_by.iter().flatten().map(|t| &t.expr);
        let results = core.columns.iter().filter_map(|rc| match rc {
            ResultColumn::Expr(re) => Some(&re.expr),
            ResultColumn::Star(_) => None,
        });
        let mut aggregate = core.having.is_some();
        for e in results.chain(ordering) {
            if expr_contains_window(e) {
                return None;
            }
            aggregate |= expr_contains_aggregate(e, self.options);
        }
        if core.group_by.is_none() && aggregate {
            return None;
        }
        let mut outputs = self.outputs(core)?;
        if let Some(names) = names {
            if names.len() != outputs.len() {
                return None;
            }
            for (o, name) in outputs.iter_mut().zip(names) {
                o.name.clone_from(name);
            }
        }

        let mut conjuncts = Vec::new();
        if let Some(filter) = reader.filter {
            collect_and_conjuncts(filter, &mut conjuncts);
        }
        let mut complete = true;
        let mut added: Vec<Expr> = Vec::new();
        for c in conjuncts {
            // A condition that may fail could rely on the ones before it.
            let moved = (complete || !may_fail(c))
                .then(|| self.move_inside(c, core, &outputs, reader))
                .flatten();
            match moved {
                Some(e) => added.push(e),
                None => complete = false,
            }
        }
        let top = reader.top.filter(|_| {
            complete
                && select.order_by.is_none()
                && select.order_by_all.is_none()
                && core.group_by.is_none()
                && !aggregate
        });
        let top = top.and_then(|(outer, terms, cap)| {
            let terms: Option<Vec<OrderingTerm>> = terms
                .iter()
                .map(|t| {
                    Some(OrderingTerm {
                        expr: order_inside(&t.expr, outer, core, &outputs, reader.alias)?,
                        ..t.clone()
                    })
                })
                .collect();
            Some((terms?, i64::try_from(cap).ok()?))
        });
        if added.is_empty() && top.is_none() {
            return None;
        }

        let mut select = select.clone();
        if let SelectBody::Core(core) = &mut select.body {
            for e in added {
                core.where_clause = Some(match core.where_clause.take() {
                    Some(first) => Expr::Binary {
                        span: e.span(),
                        op: BinaryOp::And,
                        left: Box::new(first),
                        right: Box::new(e),
                    },
                    None => e,
                });
            }
        }
        if let Some((terms, cap)) = top {
            let span = select.span;
            select.order_by = Some(terms);
            select.limit = Some(LimitClause {
                span,
                count: Box::new(Expr::Number(NumberLiteral {
                    span,
                    text: cap.to_string(),
                    is_float: false,
                    is_hex: false,
                    separators: false,
                })),
                offset: None,
                comma_form: false,
            });
        }
        Some(Pushed {
            select,
            cap: reader.cap.filter(|_| complete),
        })
    }

    /// Rewrite a condition on the results of `core` to one on its tables.
    fn move_inside(
        &self,
        cond: &Expr,
        core: &SelectCore,
        outputs: &[Output],
        reader: &Reader<'_>,
    ) -> Option<Expr> {
        if !is_movable(cond)
            || expr_contains_aggregate(cond, self.options)
            || !expr_is_uncorrelated_depth(cond, &[], &[], self.catalog, &self.ctes, self.options, 0)
        {
            return None;
        }
        // `Some(None)`: a column of the inner query, but not one that can be used inside.
        let output = |c: &ColumnRef| -> Option<Option<&ColumnRef>> {
            let ours = match &c.table {
                Some(t) => {
                    c.schema.is_none() && reader.alias.is_some_and(|a| a.eq_ignore_ascii_case(&t.name))
                }
                None => reader.names_complete,
            };
            let found = outputs
                .iter()
                .find(|o| ours && o.name.eq_ignore_ascii_case(&c.column.name))?;
            Some(found.source.as_ref())
        };
        let mut cond = cond.clone();
        if let Expr::Binary {
            op, left, right, ..
        } = &mut cond
        {
            if is_comparison(*op) {
                for (side, on_the_left) in [(left, true), (right, false)] {
                    if let Expr::Column(c) = side.as_ref() {
                        // Without all names it might be a column of a table next to this one.
                        if reader.names_complete && output(c).is_none() {
                            **side = freeze(c, on_the_left, reader.scopes)?;
                        }
                    }
                }
            }
        }
        let mut used = Vec::new();
        rewrite_columns(&mut cond, &mut |c| match output(c).flatten() {
            Some(source) => {
                used.push(source.clone());
                Ok(Some(Expr::Column(source.clone())))
            }
            None => Err(SqlError::runtime("")),
        })
        .ok()?;
        if let Some(keys) = &core.group_by {
            let grouped = |c: &ColumnRef| {
                let c = Expr::Column(c.clone());
                keys.iter().any(|k| expr_structural_eq_ci(k, &c))
            };
            // Equal under the grouping collation must mean equal to the condition.
            let binary = |c: &ColumnRef| {
                self.table_column(core.from.as_ref()?, c)
                    .map(|c| c.collation.is_empty() || c.collation.eq_ignore_ascii_case("BINARY"))
            };
            if used.is_empty()
                || !compares_columns_with_constants(&cond)
                || !used.iter().all(|c| grouped(c) && binary(c) == Some(true))
            {
                return None;
            }
        }
        Some(cond)
    }

    /// Result columns of `core`; `None` if a `*` in it is too hard to follow.
    fn outputs(&self, core: &SelectCore) -> Option<Vec<Output>> {
        let mut out = Vec::with_capacity(core.columns.len());
        let mut tables = None;
        let implied_star = core.columns.is_empty();
        for rc in &core.columns {
            let star = match rc {
                ResultColumn::Expr(re) => {
                    out.push(Output {
                        name: match &re.alias {
                            Some(a) => a.name.clone(),
                            None => derive_column_name(&re.expr, &re.text),
                        },
                        source: match &re.expr {
                            Expr::Column(c) => Some(c.clone()),
                            _ => None,
                        },
                    });
                    continue;
                }
                ResultColumn::Star(star) => star,
            };
            if star.exclude.is_some() || star.replace.is_some() {
                return None;
            }
            if tables.is_none() {
                tables = Some(self.star_columns(core.from.as_ref()?)?);
            }
            let only = star.table.as_ref().map(|t| t.name.as_str());
            for (table, name) in tables.iter().flatten() {
                if only.is_none_or(|t| table.eq_ignore_ascii_case(t)) {
                    out.push(Output {
                        name: name.clone(),
                        source: Some(ColumnRef {
                            span: star.span,
                            schema: None,
                            table: Some(quoted(table, star.span)),
                            column: quoted(name, star.span),
                        }),
                    });
                }
            }
        }
        (!implied_star).then_some(out)
    }

    /// `(table, column)` for each column `*` stands for.
    fn star_columns(&self, source: &FromSource) -> Option<Vec<(String, String)>> {
        match source {
            FromSource::Table(ft) => {
                let alias = &ft.alias.as_ref().unwrap_or(&ft.name).name;
                let schema = ft.schema.as_ref().map(|s| s.name.as_str());
                let with_alias = |names: Vec<String>| {
                    Some(names.into_iter().map(|n| (alias.clone(), n)).collect())
                };
                if schema.is_none() {
                    if let Some(cte) = self.ctes.get(&ft.name.name.to_ascii_lowercase()) {
                        let columns = cte.columns().ok()?;
                        return with_alias(columns.iter().map(|c| c.name.clone()).collect());
                    }
                }
                if let Some(t) = self.catalog.get_table_arc(schema, &ft.name.name).ok()? {
                    let visible = t.columns.iter().filter(|c| !c.is_hidden);
                    return with_alias(visible.map(|c| c.name.clone()).collect());
                }
                let view = self.catalog.get_view(schema, &ft.name.name).ok()??;
                if let Some(names) = view.columns {
                    return with_alias(names);
                }
                let select = self.view_select(&view).ok()?;
                // Deep enough for any sensible nesting, and an end to circular views.
                let inner = self.child_with_ctes(HashMap::new());
                (inner.query_depth < 32).then_some(())?;
                with_alias(inner.output_names(&select.body)?)
            }
            FromSource::Subquery(fs) if fs.select.with.is_none() => {
                let alias = fs.alias.as_ref()?;
                let names = self.output_names(&fs.select.body)?;
                Some(names.into_iter().map(|n| (alias.name.clone(), n)).collect())
            }
            FromSource::Group(g) if g.alias.is_none() => self.star_columns(&g.source),
            FromSource::Join {
                left,
                operator,
                right,
                using: None,
                ..
            } if operator.flags & join_flag::NATURAL == 0 => {
                let mut out = self.star_columns(left)?;
                out.extend(self.star_columns(right)?);
                Some(out)
            }
            _ => None,
        }
    }

    fn output_names(&self, body: &SelectBody) -> Option<Vec<String>> {
        match body {
            SelectBody::Core(core) => Some(self.outputs(core)?.into_iter().map(|o| o.name).collect()),
            SelectBody::Compound { left, .. } => self.output_names(left),
            SelectBody::Values(_) => None,
        }
    }

    /// Definition of `c`, if it certainly is a column of a base table in `source`.
    fn table_column(&self, source: &FromSource, c: &ColumnRef) -> Option<ScopeColumn> {
        fn leaves<'q>(source: &'q FromSource, out: &mut Vec<&'q FromSource>) {
            match source {
                FromSource::Join { left, right, .. } => {
                    leaves(left, out);
                    leaves(right, out);
                }
                other => out.push(other),
            }
        }
        let mut all = Vec::new();
        leaves(source, &mut all);
        let mut found = None;
        for leaf in all {
            let FromSource::Table(ft) = leaf else {
                return None;
            };
            let alias = &ft.alias.as_ref().unwrap_or(&ft.name).name;
            if c.table.as_ref().is_some_and(|t| !t.name.eq_ignore_ascii_case(alias)) {
                continue;
            }
            let schema = ft.schema.as_ref().map(|s| s.name.as_str());
            if !is_valid_schema_name(schema)
                || (schema.is_none() && self.ctes.contains_key(&ft.name.name.to_ascii_lowercase()))
            {
                return None;
            }
            let t = self.catalog.get_table_arc(schema, &ft.name.name).ok()??;
            let rel = Self::build_table_rel_meta(&t, alias);
            for col in rel.columns {
                if col.name.eq_ignore_ascii_case(&c.column.name) && found.replace(col).is_some() {
                    return None;
                }
            }
        }
        found
    }
}
