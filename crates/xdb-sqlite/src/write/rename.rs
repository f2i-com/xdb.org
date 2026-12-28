//! Replacing names in the SQL text that `sqlite_schema` stores, for `ALTER TABLE … RENAME`.
//!
//! The text comes out as SQLite writes it, since tools compare it.

use xdb_parser::{keyword_code, tk, Name, QuoteStyle, Span};
use xdb_sql::SharedStr;

/// The name that takes the place of another.
#[derive(Clone, Copy)]
pub(crate) struct NewName<'a> {
    name: &'a str,
    quoted: bool,
}

impl<'a> NewName<'a> {
    /// Tables always get quotes.
    pub(crate) fn of_table(name: &'a str) -> Self {
        Self { name, quoted: true }
    }

    /// Columns get quotes if the new name has them in the statement, or where the old one has them
    /// in the text.
    pub(crate) fn of_column(name: &'a Name) -> Self {
        Self {
            name: &name.name,
            quoted: name.quote != QuoteStyle::None,
        }
    }
}

pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `name`, in quotes if it could not be read back without them.
pub(crate) fn quote_ident_if_needed(name: &str) -> String {
    let plain = name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && name.bytes().next().is_some_and(|b| !b.is_ascii_digit())
        && keyword_code(name.as_bytes()) == tk::ID;
    if plain {
        name.to_string()
    } else {
        quote_ident(name)
    }
}

/// `sql` with `new` in place of the names at `spans`.
pub(crate) fn replace_names(sql: &str, spans: Vec<Span>, new: NewName<'_>) -> String {
    let quoted = quote_ident(new.name);
    let bytes = sql.as_bytes();
    replace_spans(sql, spans, |out, Span { start, end }| {
        if !new.quoted && !matches!(bytes[start], b'"' | b'`' | b'[' | b'\'') {
            out.push_str(new.name);
            return;
        }
        // Two quotes in a row would be one inside the name.
        if out.ends_with('"') {
            out.push(' ');
        }
        out.push_str(&quoted);
        if bytes.get(end) == Some(&b'"') {
            out.push(' ');
        }
    })
}

/// `sql` without the text at `spans`.
pub(crate) fn remove_spans(sql: &str, spans: Vec<Span>) -> String {
    replace_spans(sql, spans, |_, _| {})
}

fn replace_spans(
    sql: &str,
    mut spans: Vec<Span>,
    mut write_new: impl FnMut(&mut String, Span),
) -> String {
    spans.sort_unstable_by_key(|s| (s.start, s.end));
    let mut out = String::with_capacity(sql.len() + 16 * spans.len());
    let mut copied = 0;
    for span in spans {
        // The same name may have been found twice.
        if span.start < copied || span.end > sql.len() || span.start >= span.end {
            continue;
        }
        out.push_str(&sql[copied..span.start]);
        write_new(&mut out, span);
        copied = span.end;
    }
    out.push_str(&sql[copied..]);
    out
}

/// The statement stored for `CREATE TABLE name AS …`, given the names and types of the columns.
pub(crate) fn create_table_sql(name: &str, columns: &[(SharedStr, &str)]) -> String {
    let width = |ident: &str| ident.len() + ident.matches('"').count() + 2;
    let total = width(name) + columns.iter().map(|(c, _)| width(c) + 5).sum::<usize>();
    let (before, between, after) = if total < 50 {
        ("", ",", ")")
    } else {
        ("\n  ", ",\n  ", "\n)")
    };
    let columns: Vec<String> = columns
        .iter()
        .map(|(column, ty)| {
            let space = if ty.is_empty() { "" } else { " " };
            format!("{}{space}{ty}", quote_ident_if_needed(column))
        })
        .collect();
    format!(
        "CREATE TABLE {}({before}{}{after}",
        quote_ident_if_needed(name),
        columns.join(between)
    )
}
