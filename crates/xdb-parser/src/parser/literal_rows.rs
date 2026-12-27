//! Rows of literals in a multi-row `VALUES`, read without the LALR tables.
//!
//! An `INSERT` of many rows is mostly numbers and strings, each of which takes the tables several
//! shifts and reductions. After the `,` that follows a row the parser can only go on with another
//! row, so if that consists of literals it is built here, with the same syntax tree and the same
//! charges. Any other row is left to the tables, before anything has been changed.

use super::Parser;
use crate::actions::{hex_bytes, mvalues_append_in_place, variable_number, SemVal};
use crate::ast::{BlobLiteral, Expr, NumberLiteral, Span, StringLiteral, UnaryOp, VariableExpr};
use crate::text::dequote;
use crate::tokens::tk;

/// After this many rows in a row with something else in them the rest of the statement is left to
/// the tables.
const MAX_MISSES: u8 = 4;

/// A value of the row being read.
#[derive(Clone, Copy)]
pub(super) struct RowValue {
    kind: u16,
    start: usize,
    end: usize,
    /// A string with doubled quotes in it.
    doubled_quote: bool,
    /// A sign and its place.
    sign: Option<(UnaryOp, usize)>,
}

#[derive(Default)]
pub(super) struct LiteralRows {
    /// The state of the tables after a row other than the first, once there has been one.
    pub(super) after_row: Option<u16>,
    misses: u8,
    values: Vec<RowValue>,
}

impl LiteralRows {
    pub(super) fn reset(&mut self) {
        self.misses = 0;
    }
}

/// Where a row is, and the steps to charge for its tokens.
struct RowExtent {
    start: usize,
    end: usize,
    steps: u64,
}

impl Parser<'_> {
    /// Has the `,` after a row of `VALUES` just been shifted?
    #[inline]
    pub(super) fn at_next_row(&self) -> bool {
        self.top > 1
            && self.literal_rows.after_row == Some(self.state[self.top - 1])
            && self.literal_rows.misses < MAX_MISSES
            && self.err.is_none()
    }

    /// Append the row of literals at `from` and return where it ends. `None`, with nothing done,
    /// if it is anything else.
    pub(super) fn literal_row(&mut self, from: usize) -> Option<usize> {
        // The deepest the tables would get: `VALUES … , ( list , - 1`.
        if self.top + 5 > self.stack_end || self.max_height < 2 {
            return None;
        }
        let Some(row) = self.scan_literal_row(from) else {
            self.literal_rows.misses += 1;
            return None;
        };
        self.literal_rows.misses = 0;

        let values = std::mem::take(&mut self.literal_rows.values);
        let mut items = Vec::with_capacity(values.len());
        let mut height = 1;
        let mut steps = row.steps + 1;
        for value in &values {
            // One to make it an expression, one for the sign and one to add it to the list.
            steps += 2 + u64::from(value.sign.is_some());
            height = height.max(1 + u32::from(value.sign.is_some()));
            let Some(item) = self.literal(value) else {
                break;
            };
            items.push(item);
        }
        self.literal_rows.values = values;
        if self.meter.is_some() {
            self.pending_steps += steps;
            let _ = self.err.is_some()
                || (self.pending_steps >= 64 && !self.flush_steps())
                || !self.charge_ast_mem(192);
        }
        if self.err.is_some() {
            return Some(row.end);
        }

        // As if the tables had shifted all of it.
        let b = self.top - 1;
        self.st[b + 2] = row.start as isize;
        self.v[b + 3] = SemVal::Exprs(items);
        self.h[b + 3] = height;
        self.en[b + 4] = row.end as isize;
        self.high_water = self.high_water.max(b + 3);
        mvalues_append_in_place(self, b);
        self.en[b] = row.end as isize;
        self.top = b;
        Some(row.end)
    }

    /// Find the values of a row, for `literal_rows.values`.
    fn scan_literal_row(&mut self, from: usize) -> Option<RowExtent> {
        self.literal_rows.values.clear();
        let mut i = from;
        let mut steps = 0;
        let mut start = None;
        let mut sign = None;
        let mut after_value = false;
        loop {
            self.scanner.scan(i);
            let kind = self.scanner.kind;
            let end = self.scanner.end;
            steps += (((end - i) as u64) >> 6).max(1);
            match kind {
                tk::SPACE | tk::COMMENT => {}
                tk::LP if start.is_none() => start = Some(i),
                tk::COMMA if after_value => after_value = false,
                tk::RP if after_value => {
                    return Some(RowExtent {
                        start: start?,
                        end,
                        steps,
                    })
                }
                _ if after_value || start.is_none() => return None,
                tk::MINUS if sign.is_none() => sign = Some((UnaryOp::Neg, i)),
                tk::PLUS if sign.is_none() => sign = Some((UnaryOp::Pos, i)),
                tk::INTEGER | tk::FLOAT | tk::STRING | tk::BLOB | tk::NULL | tk::VARIABLE => {
                    let signed = sign.is_some() && kind != tk::INTEGER && kind != tk::FLOAT;
                    if signed || self.sql.as_bytes()[i] == b'#' {
                        return None;
                    }
                    self.literal_rows.values.push(RowValue {
                        kind,
                        start: i,
                        end,
                        doubled_quote: self.scanner.has_doubled_quote,
                        sign: sign.take(),
                    });
                    after_value = true;
                }
                _ => return None,
            }
            i = end;
        }
    }

    /// The expression for one value. `None` if it exceeds a limit.
    fn literal(&mut self, value: &RowValue) -> Option<Expr> {
        let span = Span::new(value.start, value.end);
        let sql = self.sql;
        let text = &sql[value.start..value.end];
        // Long text is charged for before it is copied.
        let charged = match text.len() as u64 {
            len if len >= 256 && value.kind != tk::NULL => len,
            _ => 0,
        };
        if !self.charge_ast_mem(charged) {
            return None;
        }
        let literal = match value.kind {
            tk::INTEGER | tk::FLOAT => {
                let b = text.as_bytes();
                Expr::Number(NumberLiteral {
                    span,
                    text: text.to_string(),
                    is_float: value.kind == tk::FLOAT,
                    is_hex: value.kind == tk::INTEGER
                        && b.len() > 1
                        && b[0] == b'0'
                        && (b[1] | 0x20) == b'x',
                    separators: false,
                })
            }
            tk::STRING => Expr::String(StringLiteral {
                span,
                value: if value.doubled_quote {
                    dequote(text)
                } else {
                    text[1..text.len() - 1].to_string()
                },
            }),
            tk::BLOB => Expr::Blob(BlobLiteral {
                span,
                value: hex_bytes(&text.as_bytes()[2..text.len() - 1]),
            }),
            tk::VARIABLE => {
                let index = variable_number(self, text, value.start, value.end);
                if self.err.is_some() {
                    return None;
                }
                Expr::Variable(VariableExpr {
                    span,
                    text: text.to_string(),
                    index,
                })
            }
            _ => Expr::Null { span },
        };
        if self.meter.is_some() {
            let node = std::mem::size_of::<Expr>() as u64;
            let payload = match &literal {
                Expr::Number(n) => n.text.len(),
                Expr::String(s) => s.value.len(),
                Expr::Blob(b) => b.value.len(),
                Expr::Variable(v) => v.text.len(),
                _ => 0,
            };
            let signed = if value.sign.is_some() { node } else { 0 };
            let in_list = 128;
            let more = (node + payload as u64).saturating_sub(charged) + signed + in_list;
            if !self.charge_ast_mem(more) {
                return None;
            }
        }
        Some(match value.sign {
            None => literal,
            Some((op, start)) => Expr::Unary {
                span: Span::new(start, value.end),
                op,
                operand: Box::new(literal),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ParseOptions, ParsedAt, Parser};
    use super::MAX_MISSES;
    use crate::errors::ParseResult;
    use std::sync::atomic::{AtomicU64, Ordering};
    use crate::Dialect;
    use xdb_core::{Meter, ResourceLimitError};

    #[derive(Debug, Default)]
    struct Counts {
        steps: AtomicU64,
        memory: AtomicU64,
    }

    impl Meter for Counts {
        fn charge_steps(&self, cost: u64) -> Result<(), ResourceLimitError> {
            self.steps.fetch_add(cost, Ordering::Relaxed);
            Ok(())
        }
        fn reserve_memory(&self, bytes: u64) -> Result<(), ResourceLimitError> {
            self.memory.fetch_add(bytes, Ordering::Relaxed);
            Ok(())
        }
        fn release_memory(&self, _bytes: u64) {}
    }

    fn parse(
        sql: &str,
        options: &ParseOptions,
        by_tables: bool,
        meter: Option<&Counts>,
    ) -> ParseResult<ParsedAt> {
        let mut parser = Parser::new(sql, options, meter.map(|m| m as &dyn Meter));
        if by_tables {
            parser.literal_rows.misses = MAX_MISSES;
        }
        parser.parse_at(0)
    }

    /// Both ways to read `sql` have the same outcome and charge the same.
    fn same_both_ways(sql: &str, options: &ParseOptions) {
        for metered in [false, true] {
            let counts = [Counts::default(), Counts::default()];
            let [fast, slow] = [false, true].map(|by_tables| {
                let meter = metered.then(|| &counts[usize::from(by_tables)]);
                parse(sql, options, by_tables, meter)
            });
            assert_eq!(format!("{fast:?}"), format!("{slow:?}"), "{sql}");
            if fast.is_ok() {
                let [fast, slow] = counts.map(|c| (c.steps.into_inner(), c.memory.into_inner()));
                assert_eq!(fast, slow, "steps and memory for {sql}");
            }
        }
    }

    #[test]
    fn literal_rows_are_what_the_tables_make_of_them() {
        let long = format!("'{}'", "long ''text'' ".repeat(60));
        let values = [
            "1", "0", "0x1F", "00", "12345678901234567890", "1.5", ".5e3", "'a'", "''", "'it''s'",
            "'é'", "NULL", "null", "x'0aFF'", "X''", "-1", "+ 2", "-1.5", "- /* c */ 0x10", "?",
            "?7", ":a", "@b", "$c", &long, // The rest is for the tables.
            "- -1", "+-1", "-'a'", "1_000", "1+1", "true", "\"q\"", "abs(1)", "(1)", "CURRENT_DATE",
            "a.b", "(SELECT 1)", "1 COLLATE nocase", "#1", "", "1 2", "'open", "x'0'", "*",
        ];
        let spaces = ["", "", "", " ", "\n", " -- c\n", "/* c */"];
        let mut seed = 7u64;
        let mut pick = move |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as usize) % n
        };
        for case in 0..4000 {
            // Most statements are valid, some have a row that is not all literals.
            let odd = pick(3) == 0;
            let columns = 1 + pick(4);
            let mut sql = String::from(["INSERT INTO t VALUES", "VALUES ", "SELECT * FROM (VALUES"][case % 3]);
            for row in 0..1 + pick(12) {
                if row > 0 {
                    sql.push(',');
                }
                sql.push_str(spaces[pick(spaces.len())]);
                sql.push('(');
                for column in 0..columns {
                    if column > 0 {
                        sql.push(',');
                    }
                    let of = if odd && pick(9) == 0 { values.len() } else { 25 };
                    sql.push_str(spaces[pick(spaces.len())]);
                    sql.push_str(values[pick(of)]);
                    sql.push_str(spaces[pick(spaces.len())]);
                }
                sql.push(')');
                sql.push_str(spaces[pick(spaces.len())]);
            }
            sql.push_str(["", ")", ") AS v"][if case % 3 == 2 { 1 + pick(2) } else { 0 }]);
            sql.push_str(["", ";", " ON CONFLICT DO NOTHING", " ORDER BY 1", ",", " UNION SELECT 1"][pick(6)]);
            let mut options = ParseOptions::default();
            if pick(2) == 0 {
                options.dialect = Dialect::Xdb;
            }
            match pick(8) {
                0 => options.max_variable_number = 5,
                1 => options.max_expr_depth = 1 + pick(3) as u32,
                2 => options.max_parser_depth = 6 + pick(20),
                _ => {}
            }
            same_both_ways(&sql, &options);
        }
    }

    #[test]
    fn literal_rows_skip_the_tables() {
        let sql = "INSERT INTO t VALUES (1), (2), (-3), ('x'), (NULL)";
        let mut parser = Parser::new(sql, &ParseOptions::default(), None);
        parser.parse_at(0).unwrap();
        assert_eq!(parser.literal_rows.values.len(), 1);
        assert_eq!(parser.literal_rows.values[0].start, 45);
    }
}
