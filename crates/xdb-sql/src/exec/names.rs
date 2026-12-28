//! What result columns are called that have no alias.
//!
//! In the result of a statement (`sqlite3GenerateColumnNames`), a plain column has the name it was
//! declared with, and `rowid` the one of the `INTEGER PRIMARY KEY`. Anything else has its text.
//!
//! What acts as a table (`sqlite3ColumnsFromExprList`) also names `x COLLATE y` after `x`, and its
//! names are made unique. In views and `CREATE TABLE AS`, columns are called as they were declared.
//! Subqueries and CTEs get their names before that is known, so there it is as they were written.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::rc::Rc;
use std::sync::Arc;

use xdb_parser::{
    Expr, FromSource, FromTable, JoinOperator, Name, ResultExpr, SelectBody, SelectCore,
    SelectStmt, WithClause,
};

use super::cte::CteTable;
use super::planner::is_rowid_name;
use super::{is_valid_schema_name, join_flag, resolve_direct_from_col, QueryExec};
use crate::catalog::{QueryOptions, TableMeta};
use crate::eval::ScopeColumn;
use crate::shared_str::SharedStr;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Naming {
    /// A subquery or CTE.
    Written,
    /// A view or `CREATE TABLE AS`.
    Declared,
    /// The result of a statement.
    Result,
}

/// What a column reference means.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Found {
    /// Column of table `source` of the `FROM`, `None` being the rowid by whatever name.
    Column {
        source: usize,
        column: Option<usize>,
    },
    /// There is none, or more than one.
    Nothing,
    /// The names in one of the tables are too hard to find out.
    Unknown,
}

/// The tables a `SELECT` reads.
pub(super) struct Sources<'q>(Vec<Source<'q>>);

struct Source<'q> {
    from: &'q FromSource,
    alias: Option<&'q str>,
    /// How it is joined to those before it, unless it is the first one.
    join: Option<(&'q JoinOperator, Option<&'q [Name]>)>,
    /// Unless it is a view or the like.
    table: Option<Arc<TableMeta>>,
    /// If it is.
    names: OnceCell<Option<Vec<String>>>,
}

impl<'q> Sources<'q> {
    fn add(
        &mut self,
        exec: &QueryExec<'_>,
        from: &'q FromSource,
        join: Option<(&'q JoinOperator, Option<&'q [Name]>)>,
    ) {
        let (alias, table) = match from {
            FromSource::Join {
                left,
                operator,
                right,
                using,
                ..
            } => {
                self.add(exec, left, join);
                return self.add(exec, right, Some((operator, using.as_deref())));
            }
            FromSource::Group(g) if g.alias.is_none() => return self.add(exec, &g.source, join),
            FromSource::Table(t) => (
                Some(t.alias.as_ref().unwrap_or(&t.name)),
                exec.stored_table(t),
            ),
            FromSource::Subquery(s) => (s.alias.as_ref(), None),
            FromSource::Function(f) => (Some(f.alias.as_ref().unwrap_or(&f.name)), None),
            FromSource::Group(g) => (g.alias.as_ref(), None),
        };
        self.0.push(Source {
            from,
            alias: alias.map(|a| a.name.as_str()),
            join,
            table,
            names: OnceCell::new(),
        });
    }

    fn called<'s>(
        &'s self,
        alias: Option<&'s str>,
    ) -> impl Iterator<Item = (usize, &'s Source<'q>)> {
        let is_meant = move |s: &Source<'_>| match (alias, s.alias) {
            (Some(want), Some(have)) => have.eq_ignore_ascii_case(want),
            (want, _) => want.is_none(),
        };
        self.0.iter().enumerate().filter(move |(_, s)| is_meant(s))
    }

    /// What `table.name` means (`lookupName`, `resolve.c`).
    pub(super) fn find(&self, exec: &QueryExec<'_>, table: Option<&str>, name: &str) -> Found {
        let (mut found, mut rowid) = (None, None);
        for (source, s) in self.called(table) {
            let column = if let Some(t) = &s.table {
                let column = t
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(name));
                if column.is_none() && t.has_rowid && is_rowid_name(name) {
                    let first = rowid.is_none();
                    let column = Found::Column {
                        source,
                        column: None,
                    };
                    rowid = Some(if first { column } else { Found::Nothing });
                }
                column.map(|at| (t.ipk_column != Some(at)).then_some(at))
            } else {
                let names = s.names.get_or_init(|| {
                    if let FromSource::Subquery(q) = s.from {
                        return exec.names_of(&q.select);
                    }
                    let columns = exec.star_columns(s.from)?;
                    Some(columns.into_iter().map(|(_, name)| name).collect())
                });
                let Some(names) = names else {
                    return Found::Unknown;
                };
                names
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(name))
                    .map(Some)
            };
            let Some(column) = column else {
                continue;
            };
            if found.is_none() {
                found = Some(Found::Column { source, column });
                continue;
            }
            // One name for both of them?
            match s.join {
                Some((op, using))
                    if op.flags & join_flag::NATURAL != 0
                        || using.is_some_and(|u| {
                            u.iter().any(|n| n.name.eq_ignore_ascii_case(name))
                        }) =>
                {
                    if op.flags & join_flag::RIGHT != 0 {
                        return Found::Unknown;
                    }
                }
                _ => return Found::Nothing,
            }
        }
        found.or(rowid).unwrap_or(Found::Nothing)
    }
}

/// The `SELECT` that names the results of `body`: the first one of a compound.
pub(super) fn naming_core(body: &SelectBody) -> Option<&SelectCore> {
    match body {
        SelectBody::Core(core) => Some(core),
        SelectBody::Compound { left, .. } => naming_core(left),
        SelectBody::Values(_) => None,
    }
}

/// Changes `names` to those a table with these columns has in SQLite, where each is there once:
/// `a, a` are `a, a:1`. A column that would be called `true` or `false` is called `column` and its
/// number.
pub fn unique_column_names<'n, T>(names: impl IntoIterator<Item = &'n mut T>)
where
    T: Deref<Target = str> + From<String> + 'n,
{
    let mut names: Vec<&mut T> = names.into_iter().collect();
    let is_bool = |n: &str| n.eq_ignore_ascii_case("true") || n.eq_ignore_ascii_case("false");
    for (i, name) in names.iter_mut().enumerate() {
        if is_bool(name) {
            **name = format!("column{}", i + 1).into();
        }
    }
    let is_unique = if names.len() <= 12 {
        let known = |i: usize| names[..i].iter().any(|n| n.eq_ignore_ascii_case(names[i]));
        !(1..names.len()).any(known)
    } else {
        let mut seen = HashSet::with_capacity(names.len());
        names.iter().all(|n| seen.insert(n.to_ascii_lowercase()))
    };
    if is_unique {
        return;
    }
    let mut taken = HashSet::with_capacity(names.len());
    // The numbers up to these are taken.
    let mut last_number: HashMap<String, usize> = HashMap::new();
    for name in names {
        while !taken.insert(name.to_ascii_lowercase()) {
            let without_number = name
                .trim_end_matches(|c: char| c.is_ascii_digit())
                .strip_suffix(':');
            let base = without_number.unwrap_or(name).to_string();
            let number = last_number.entry(base.to_ascii_lowercase()).or_default();
            *number += 1;
            *name = format!("{base}:{number}").into();
        }
    }
}

/// The part of `expr` that a column of a table made from it is named after: what it is without
/// `COLLATE` and, for a view, `likely()`.
pub fn expr_that_names<'e>(mut expr: &'e Expr, of_view: bool, options: &QueryOptions) -> &'e Expr {
    let is_hint = |name: &str, args: usize| {
        let hint = [("likely", 1), ("unlikely", 1), ("likelihood", 2)]
            .iter()
            .any(|&(hint, count)| name.eq_ignore_ascii_case(hint) && args == count);
        hint && !options.functions.has_custom_scalar(name, args)
    };
    loop {
        expr = match expr {
            Expr::Collate { operand, .. } => operand,
            Expr::Function(f) if of_view && is_hint(&f.name.name, f.args.len()) => &f.args[0],
            _ => return expr,
        };
    }
}

/// The name of the rowid as a result column.
fn rowid_name_in(table: &TableMeta) -> String {
    let key = table.ipk_column.and_then(|key| table.columns.get(key));
    key.map_or("rowid", |key| key.name.as_str()).to_string()
}

impl QueryExec<'_> {
    /// Names the results of `select` that way.
    pub(super) fn naming(self, select: &SelectStmt, naming: Naming) -> Self {
        let core = naming_core(&select.body);
        self.naming
            .set(core.map(|core| (std::ptr::from_ref(core), naming)));
        self
    }

    fn naming_of(&self, core: &SelectCore) -> Naming {
        match self.naming.get() {
            Some((named, naming)) if std::ptr::eq(named, core) => naming,
            _ => Naming::Written,
        }
    }

    /// Runs something with `rewritten` in the place of `core`, which has the same results.
    pub(super) fn with_rewritten<T>(
        &self,
        core: Option<&SelectCore>,
        rewritten: Option<&SelectCore>,
        run: impl FnOnce() -> T,
    ) -> T {
        let before = self.naming.get();
        if let (Some(core), Some(rewritten)) = (core, rewritten) {
            match self.naming_of(core) {
                Naming::Written => {}
                naming => self
                    .naming
                    .set(Some((std::ptr::from_ref(rewritten), naming))),
            }
        }
        let result = run();
        self.naming.set(before);
        result
    }

    fn expr_that_names<'e>(&self, expr: &'e Expr, naming: Naming) -> &'e Expr {
        match naming {
            Naming::Result => expr,
            _ => expr_that_names(expr, naming == Naming::Declared, self.options),
        }
    }

    /// The name of one result of `core`, `columns` being what its `FROM` has.
    pub(super) fn result_name(
        &self,
        core: &SelectCore,
        result: &ResultExpr,
        columns: &[ScopeColumn],
        using_hidden: &[bool],
        source_ids: &[u32],
    ) -> SharedStr {
        if let Some(alias) = &result.alias {
            return SharedStr::from(&alias.name);
        }
        let naming = self.naming_of(core);
        let Expr::Column(c) = self.expr_that_names(&result.expr, naming) else {
            return SharedStr::from(result.text.trim());
        };
        let found = match naming {
            Naming::Written => None,
            _ => resolve_direct_from_col(c, columns, using_hidden, source_ids)
                .map(|at| &columns[at])
                .or_else(|| columns.iter().find(|col| col.is_named(&c.column.name))),
        };
        match found {
            Some(col) if col.is_rowid_alias => self.rowid_name(core, col.table.as_deref()).into(),
            Some(col) => col.name.clone(),
            None => SharedStr::from(&c.column.name),
        }
    }

    /// The table `source` reads from, unless it is a view or the like.
    fn stored_table(&self, source: &FromTable) -> Option<Arc<TableMeta>> {
        let schema = source.schema.as_ref().map(|s| s.name.as_str());
        let is_cte = schema.is_none()
            && self
                .ctes
                .contains_key(&source.name.name.to_ascii_lowercase());
        if is_cte || !is_valid_schema_name(schema) {
            return None;
        }
        self.catalog.get_table_arc(schema, &source.name.name).ok()?
    }

    pub(super) fn sources<'q>(&self, core: &'q SelectCore) -> Sources<'q> {
        let mut sources = Sources(Vec::new());
        core.from
            .iter()
            .for_each(|from| sources.add(self, from, None));
        sources
    }

    /// The names of the results of `select`, if they can be told without running it.
    fn names_of(&self, select: &SelectStmt) -> Option<Vec<String>> {
        match &select.with {
            Some(with) => self.with_names_of(with).output_names(&select.body),
            None => self.output_names(&select.body),
        }
    }

    /// To look up columns where `with` is in effect. Its tables have names, but no rows. Those whose
    /// names are not known seem to have no columns.
    pub(super) fn with_names_of(&self, with: &WithClause) -> Self {
        let mut exec = self.child_with_ctes(self.ctes.clone());
        for cte in &with.ctes {
            let names = match &cte.columns {
                Some(columns) => columns.iter().map(|c| c.name.name.clone()).collect(),
                None => exec.names_of(&cte.select).unwrap_or_default(),
            };
            let table = Rc::new(CteTable::with_names(names));
            exec.ctes.insert(cte.name.name.to_ascii_lowercase(), table);
        }
        exec
    }

    fn rowid_name(&self, core: &SelectCore, alias: Option<&str>) -> String {
        let sources = self.sources(core);
        let mut tables = sources.called(alias).filter_map(|(_, s)| s.table.as_ref());
        let table = tables.find(|t| t.has_rowid);
        table.map_or_else(|| "rowid".to_string(), |t| rowid_name_in(t))
    }

    /// Like [`Self::result_name`] without knowing what `FROM` has, but for upper and lower case.
    /// `None` if that would be necessary.
    pub(super) fn likely_result_name(
        &self,
        core: &SelectCore,
        result: &ResultExpr,
    ) -> Option<String> {
        if let Some(alias) = &result.alias {
            return Some(alias.name.clone());
        }
        let naming = self.naming_of(core);
        match self.expr_that_names(&result.expr, naming) {
            Expr::Column(c) if naming == Naming::Written || !is_rowid_name(&c.column.name) => {
                Some(c.column.name.clone())
            }
            Expr::Column(c) => {
                let sources = self.sources(core);
                let table = c.table.as_ref().map(|t| t.name.as_str());
                match sources.find(self, table, &c.column.name) {
                    Found::Column {
                        source,
                        column: None,
                    } => sources.0[source].table.as_deref().map(rowid_name_in),
                    Found::Column { .. } => Some(c.column.name.clone()),
                    _ => None,
                }
            }
            _ => Some(result.text.trim().to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::unique_column_names;

    #[track_caller]
    fn check(names: &str, expected: &str) {
        let mut names: Vec<String> = names.split(' ').map(str::to_string).collect();
        unique_column_names(&mut names);
        assert_eq!(names.join(" "), expected);
    }

    #[test]
    fn names_become_unique_like_in_sqlite() {
        check("a b c", "a b c");
        check("a a a a", "a a:1 a:2 a:3");
        check("a A", "a A:1");
        check("a:1 a a", "a:1 a a:2");
        check("a:5 a:5 a", "a:5 a:1 a");
        check("a: a: :7 :7", "a: a:1 :7 :1");
        check("1 1 12 12", "1 1:1 12 12:1");
        check("true x False column1", "column1 x column3 column1:1");
        let many = vec!["n"; 40].join(" ");
        let expected: Vec<String> = (0..40)
            .map(|i| if i == 0 { "n".into() } else { format!("n:{i}") })
            .collect();
        check(&many, &expected.join(" "));
    }
}
