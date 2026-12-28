//! Pure safe Rust SQLite 3.54.1 JSON1 functions and table-valued functions (`json_each`,
//! `json_tree`, plus `generate_series`).
//!
//! Zero external dependencies; enforces nesting depth limits (SQLite `JSON_MAX_DEPTH = 1000`)
//! and length limits.

use std::borrow::{Borrow, Cow};
use std::ops::Range;

use xdb_core::value::{atof, int_value, number_to_text, SqlValue};

use crate::errors::{SqlError, SqlResult};
use crate::functions::FunctionContext;
use crate::utf8::text_bytes_of;

const JSON_MAX_DEPTH: usize = 1000;

/// Parsed JSON value preserving object key order and SQLite numeric distinction.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonVal {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    /// A number exactly as the document spells it, so that rewriting the document keeps every
    /// digit (`1.50`, `12345678901234567890`). `integer` numbers do not fit in an `i64`.
    Number {
        text: Box<str>,
        value: f64,
        integer: bool,
    },
    Str(String),
    /// JSON text to be written as it is: a string with escapes (`"caf\u00e9"`), so that rewriting a
    /// document keeps them, or what another JSON function returned.
    Raw(Box<str>),
    Array(Vec<JsonVal>),
    Object(Vec<(JsonName, JsonVal)>),
}

/// The name of a member of an object.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonName {
    text: Box<str>,
    /// How JSON spells it, if it has escapes.
    json: Option<Box<str>>,
}

impl JsonName {
    fn new(token: &StringToken<'_>, keep_spelling: bool) -> Self {
        let has_escapes = keep_spelling && token.spelling != Spelling::Plain;
        Self {
            text: token.text().into(),
            json: has_escapes.then(|| String::from_utf8_lossy(&token.to_json()).into()),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl From<String> for JsonName {
    fn from(text: String) -> Self {
        Self {
            text: text.into(),
            json: None,
        }
    }
}

impl From<JsonName> for String {
    fn from(name: JsonName) -> Self {
        name.text.into()
    }
}

impl std::ops::Deref for JsonName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

impl std::fmt::Display for JsonName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self)
    }
}

impl PartialEq<&str> for JsonName {
    fn eq(&self, other: &&str) -> bool {
        *self.text == **other
    }
}

impl PartialEq<str> for JsonName {
    fn eq(&self, other: &str) -> bool {
        *self.text == *other
    }
}

impl JsonVal {
    pub fn sqlite_type_name(&self) -> &'static str {
        match self {
            JsonVal::Null => "null",
            JsonVal::Bool(true) => "true",
            JsonVal::Bool(false) => "false",
            JsonVal::Int(_) => "integer",
            JsonVal::Number { integer: true, .. } => "integer",
            JsonVal::Real(_) | JsonVal::Number { .. } => "real",
            JsonVal::Str(_) => "text",
            JsonVal::Raw(json) => match json.as_bytes().first() {
                Some(b'[') => "array",
                Some(b'{') => "object",
                _ => "text",
            },
            JsonVal::Array(_) => "array",
            JsonVal::Object(_) => "object",
        }
    }

    /// Convert to SQL value as `json_extract` / `->>` / `json_each.value` returns it.
    pub fn to_sql_extracted(&self) -> SqlValue {
        match self {
            JsonVal::Null => SqlValue::Null,
            JsonVal::Bool(b) => SqlValue::Int(i64::from(*b)),
            JsonVal::Int(i) => SqlValue::Int(*i),
            // Only `-0` is an integer kept as text and still fits an `i64`.
            JsonVal::Number { value, integer: true, .. } if *value == 0.0 => SqlValue::Int(0),
            JsonVal::Real(r) | JsonVal::Number { value: r, .. } => SqlValue::real(*r),
            JsonVal::Str(s) => SqlValue::text(s.as_str()),
            JsonVal::Raw(json) => match json.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                Some(string) => SqlValue::text(unescape(string.as_bytes())),
                None => SqlValue::text(json.as_ref()),
            },
            JsonVal::Array(_) | JsonVal::Object(_) => {
                let mut out = String::new();
                render_json_compact(self, &mut out);
                SqlValue::text(out)
            }
        }
    }

    /// Convert to SQL JSON text (`->` operator).
    pub fn to_sql_json(&self) -> SqlValue {
        let mut out = String::new();
        render_json_compact(self, &mut out);
        SqlValue::text(out)
    }

    /// Atom value for `json_each` / `json_tree` (`NULL` for arrays/objects/null).
    pub fn to_sql_atom(&self) -> SqlValue {
        match self {
            JsonVal::Array(_) | JsonVal::Object(_) => SqlValue::Null,
            other => other.to_sql_extracted(),
        }
    }
}

/// Convert a SQL value to a [`JsonVal`]. If `is_json` is true and `v` is TEXT, parse it as JSON.
pub fn json_value_from_sql(v: &SqlValue, is_json: bool) -> SqlResult<JsonVal> {
    match v {
        SqlValue::Null => Ok(JsonVal::Null),
        SqlValue::Int(i) => Ok(JsonVal::Int(*i)),
        SqlValue::Real(r) => {
            if r.is_nan() {
                Ok(JsonVal::Null)
            } else {
                Ok(JsonVal::Real(*r))
            }
        }
        SqlValue::Text(b) => {
            let s = String::from_utf8_lossy(b);
            if is_json {
                parse_json(&s, true)
            } else {
                Ok(JsonVal::Str(s.into_owned()))
            }
        }
        SqlValue::Blob(_) => Err(SqlError::runtime("JSON cannot hold BLOB values")),
    }
}

// ───────────────────────────── parser (RFC 8259 + JSON5) ─────────────────────────────

/// How a string is written in a document.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spelling {
    /// It stands for itself.
    Plain,
    /// With escapes.
    Escaped,
    /// With something that only JSON5 allows.
    Json5,
}

/// A string or the name of a member, without the quotes.
struct StringToken<'a> {
    raw: &'a [u8],
    spelling: Spelling,
}

impl<'a> StringToken<'a> {
    fn text(&self) -> Cow<'a, str> {
        match self.spelling {
            Spelling::Plain => String::from_utf8_lossy(self.raw),
            _ => Cow::Owned(unescape(self.raw)),
        }
    }

    fn is(&self, text: &str) -> bool {
        match self.spelling {
            Spelling::Plain if self.raw.is_ascii() => self.raw == text.as_bytes(),
            _ => self.text() == text,
        }
    }

    /// The same in JSON.
    fn to_json(&self) -> Cow<'a, [u8]> {
        if self.spelling != Spelling::Json5 {
            return Cow::Borrowed(self.raw);
        }
        let mut out = Vec::with_capacity(self.raw.len() + 8);
        let mut rest = self.raw;
        while let Some(&b) = rest.first() {
            let next = rest.get(1).copied().unwrap_or_default();
            let used = match b {
                b'\\' => match next {
                    b'\'' => {
                        out.push(next);
                        2
                    }
                    b'v' => {
                        out.extend_from_slice(b"\\u000b");
                        2
                    }
                    b'0' => {
                        out.extend_from_slice(b"\\u0000");
                        2
                    }
                    b'x' if rest.len() >= 4 => {
                        out.extend_from_slice(b"\\u00");
                        out.extend_from_slice(&rest[2..4]);
                        4
                    }
                    _ => match line_break_len(&rest[1..]) {
                        0 => {
                            out.extend_from_slice(&rest[..rest.len().min(2)]);
                            2
                        }
                        n => 1 + n,
                    },
                },
                b'"' | 0..=0x1f => {
                    push_escaped_byte(b, &mut out);
                    1
                }
                _ => {
                    out.push(b);
                    1
                }
            };
            rest = rest.get(used..).unwrap_or_default();
        }
        Cow::Owned(out)
    }
}

fn push_escaped_byte(b: u8, out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    match b {
        b'"' | b'\\' => out.extend_from_slice(&[b'\\', b]),
        0x08 => out.extend_from_slice(b"\\b"),
        0x0c => out.extend_from_slice(b"\\f"),
        b'\n' => out.extend_from_slice(b"\\n"),
        b'\r' => out.extend_from_slice(b"\\r"),
        b'\t' => out.extend_from_slice(b"\\t"),
        0..=0x1f => {
            out.extend_from_slice(b"\\u00");
            out.extend_from_slice(&[HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]]);
        }
        _ => out.push(b),
    }
}

/// The length of the line break that `bytes` start with, if they do.
fn line_break_len(bytes: &[u8]) -> usize {
    match bytes {
        [b'\r', b'\n', ..] => 2,
        [b'\r' | b'\n', ..] => 1,
        [0xe2, 0x80, 0xa8 | 0xa9, ..] => 3,
        _ => 0,
    }
}

/// The length of the space outside of ASCII that `bytes` start with, if they do.
fn wide_space_len(bytes: &[u8]) -> usize {
    match bytes {
        [0xc2, 0xa0, ..] => 2,
        [0xe1, 0x9a, 0x80, ..]
        | [0xe2, 0x80, 0x80..=0x8a | 0xa8 | 0xa9 | 0xaf, ..]
        | [0xe2, 0x81, 0x9f, ..]
        | [0xe3, 0x80, 0x80, ..]
        | [0xef, 0xbb, 0xbf, ..] => 3,
        _ => 0,
    }
}

/// The value of `n` hexadecimal digits.
fn hex_value(bytes: &[u8], n: usize) -> Option<u32> {
    let digits = bytes.get(..n)?.iter();
    digits.into_iter().try_fold(0, |v, &b| Some(v * 16 + char::from(b).to_digit(16)?))
}

/// The text of a string with escapes. Those that mean nothing are replaced.
fn unescape(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.iter().position(|&b| b == b'\\') {
        out.push_str(&String::from_utf8_lossy(&rest[..at]));
        rest = &rest[at + 1..];
        let (c, used) = match rest.first() {
            Some(b'b') => (Some('\u{8}'), 1),
            Some(b'f') => (Some('\u{c}'), 1),
            Some(b'n') => (Some('\n'), 1),
            Some(b'r') => (Some('\r'), 1),
            Some(b't') => (Some('\t'), 1),
            Some(b'v') => (Some('\u{b}'), 1),
            Some(b'0') => (Some('\0'), 1),
            Some(&b @ (b'"' | b'\'' | b'/' | b'\\')) => (Some(char::from(b)), 1),
            Some(b'x') => match hex_value(&rest[1..], 2) {
                Some(v) => (char::from_u32(v), 3),
                None => (Some('\u{FFFD}'), 1),
            },
            Some(b'u') => match hex_value(&rest[1..], 4) {
                Some(high @ 0xd800..=0xdbff) => {
                    let low = rest[5..].strip_prefix(b"\\u").and_then(|r| hex_value(r, 4));
                    match low {
                        Some(low @ 0xdc00..=0xdfff) => {
                            let v = 0x1_0000 + ((high - 0xd800) << 10) + (low - 0xdc00);
                            (char::from_u32(v), 11)
                        }
                        _ => (Some('\u{FFFD}'), 5),
                    }
                }
                Some(v) => (Some(char::from_u32(v).unwrap_or('\u{FFFD}')), 5),
                None => (Some('\u{FFFD}'), 1),
            },
            _ => match line_break_len(rest) {
                0 => (Some('\u{FFFD}'), 0),
                n => (None, n),
            },
        };
        out.extend(c);
        rest = &rest[used..];
    }
    out.push_str(&String::from_utf8_lossy(rest));
    out
}

struct JsonParser<'a, 'm> {
    src: &'a [u8],
    pos: usize,
    allow_json5: bool,
    /// Return [`JsonVal::Number`] for numbers that may not survive a round trip through `f64`, and
    /// [`JsonVal::Raw`] for strings with escapes.
    keep_spelling: bool,
    /// What [`Self::find`] found, if anything.
    found: Option<Result<Range<usize>, PathError>>,
    /// The document is known to be well-formed, so that `find` can stop when it is done.
    is_checked: bool,
    depth: usize,
    meter: Option<&'m dyn xdb_core::Meter>,
    mem: crate::utf8::MemoryGuard<'m>,
    limit_err: Option<xdb_core::ResourceLimitError>,
}

impl<'a, 'm> JsonParser<'a, 'm> {
    /// JSON has no infinity; SQLite writes one as a number too large for a double.
    fn infinity(&self, negative: bool) -> JsonVal {
        let value = if negative { f64::NEG_INFINITY } else { f64::INFINITY };
        if !self.keep_spelling {
            return JsonVal::Real(value);
        }
        let text = if negative { "-9e999" } else { "9e999" };
        JsonVal::Number { text: text.into(), value, integer: false }
    }

    fn new(src: &'a str, allow_json5: bool) -> Self {
        Self::with_meter(src, allow_json5, None)
    }

    fn with_meter(
        src: &'a str,
        allow_json5: bool,
        meter: Option<&'m dyn xdb_core::Meter>,
    ) -> Self {
        Self::from_bytes(src.as_bytes(), allow_json5, meter)
    }

    fn from_bytes(
        src: &'a [u8],
        allow_json5: bool,
        meter: Option<&'m dyn xdb_core::Meter>,
    ) -> Self {
        Self {
            src,
            pos: 0,
            allow_json5,
            keep_spelling: false,
            found: None,
            is_checked: false,
            depth: 0,
            meter,
            mem: crate::utf8::MemoryGuard::new(meter),
            limit_err: None,
        }
    }

    #[inline]
    fn charge_node(&mut self, bytes: u64) -> Result<(), usize> {
        if let Some(m) = self.meter {
            if let Err(e) = m.charge_steps(1) {
                self.limit_err = Some(e);
                return Err(self.pos + 1);
            }
            if bytes > 0 {
                if let Err(SqlError::ResourceLimit(e)) = self.mem.reserve(bytes) {
                    self.limit_err = Some(e);
                    return Err(self.pos + 1);
                }
            }
        }
        Ok(())
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    #[inline]
    fn skip_ws(&mut self) -> Result<(), usize> {
        match self.peek() {
            Some(b) if b.is_ascii_graphic() && b != b'/' => Ok(()),
            _ => self.skip_ws_and_comments(),
        }
    }

    fn skip_ws_and_comments(&mut self) -> Result<(), usize> {
        loop {
            while let Some(b) = self.peek() {
                match b {
                    b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                    0x0b | 0x0c if self.allow_json5 => self.pos += 1,
                    0x80.. if self.allow_json5 => match wide_space_len(&self.src[self.pos..]) {
                        0 => break,
                        n => self.pos += n,
                    },
                    _ => break,
                }
            }
            if self.allow_json5 && self.pos + 1 < self.src.len() && self.src[self.pos] == b'/' {
                if self.src[self.pos + 1] == b'/' {
                    self.pos += 2;
                    while self.pos < self.src.len()
                        && line_break_len(&self.src[self.pos..]) == 0
                    {
                        self.pos += 1;
                    }
                    continue;
                } else if self.src[self.pos + 1] == b'*' {
                    let start = self.pos;
                    self.pos += 2;
                    let mut closed = false;
                    while self.pos + 1 < self.src.len() {
                        if self.src[self.pos] == b'*' && self.src[self.pos + 1] == b'/' {
                            self.pos += 2;
                            closed = true;
                            break;
                        }
                        self.pos += 1;
                    }
                    if !closed {
                        return Err(start + 1);
                    }
                    continue;
                }
            }
            break;
        }
        Ok(())
    }

    fn parse_value(&mut self) -> Result<JsonVal, usize> {
        self.skip_ws()?;
        let Some(b) = self.peek() else {
            return Err(self.pos + 1);
        };
        self.charge_node(std::mem::size_of::<JsonVal>() as u64)?;
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' | b'\'' => {
                let s = self.string_token()?;
                self.charge_node(s.raw.len() as u64)?;
                Ok(if self.keep_spelling && s.spelling != Spelling::Plain {
                    JsonVal::Raw(format!("\"{}\"", String::from_utf8_lossy(&s.to_json())).into())
                } else {
                    JsonVal::Str(s.text().into_owned())
                })
            }
            b't' => self.expect_kw(b"true").map(|()| JsonVal::Bool(true)),
            b'f' => self.expect_kw(b"false").map(|()| JsonVal::Bool(false)),
            b'n' => {
                if self.src[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    Ok(JsonVal::Null)
                } else if self.allow_json5 && self.match_kw_ci(b"nan") {
                    Ok(JsonVal::Null)
                } else {
                    Err(self.pos + 1)
                }
            }
            b'N' if self.allow_json5 && self.match_kw_ci(b"nan") => Ok(JsonVal::Null),
            b'q' | b'Q' if self.allow_json5 && self.match_kw_ci(b"qnan") => Ok(JsonVal::Null),
            b's' | b'S' if self.allow_json5 && self.match_kw_ci(b"snan") => Ok(JsonVal::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            b'+' | b'.' if self.allow_json5 => self.parse_number(),
            b'i' | b'I' if self.allow_json5 => {
                if self.match_kw_ci(b"infinity") || self.match_kw_ci(b"inf") {
                    Ok(self.infinity(false))
                } else {
                    Err(self.pos + 1)
                }
            }
            _ => Err(self.pos + 1),
        }
    }

    /// Accept what [`Self::parse_value`] does, without building it.
    fn skip_value(&mut self) -> Result<(), usize> {
        self.skip_ws()?;
        match self.peek() {
            Some(b'{') => self.skip_members(b'}', |p| {
                p.member_name()?;
                p.skip_value()
            }),
            Some(b'[') => self.skip_members(b']', Self::skip_value),
            Some(b'"') => self.string_token().map(drop),
            Some(b'-' | b'0'..=b'9') if self.skip_plain_number() => Ok(()),
            _ => {
                let keep = std::mem::replace(&mut self.keep_spelling, false);
                let parsed = self.parse_value().map(drop);
                self.keep_spelling = keep;
                parsed
            }
        }
    }

    /// Go through the members of an object or array, from its opening bracket to the closing one.
    fn skip_members(
        &mut self,
        close: u8,
        mut member: impl FnMut(&mut Self) -> Result<(), usize>,
    ) -> Result<(), usize> {
        self.depth += 1;
        if self.depth > JSON_MAX_DEPTH {
            return Err(self.pos + 1);
        }
        self.pos += 1;
        self.skip_ws()?;
        if self.peek() == Some(close) {
            self.pos += 1;
            self.depth -= 1;
            return Ok(());
        }
        loop {
            member(self)?;
            self.skip_ws()?;
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws()?;
                    if self.allow_json5 && self.peek() == Some(close) {
                        break;
                    }
                }
                Some(b) if b == close => break,
                _ => return Err(self.pos + 1),
            }
        }
        self.pos += 1;
        self.depth -= 1;
        Ok(())
    }

    /// Go past a string, checking it as SQLite does.
    fn string_token(&mut self) -> Result<StringToken<'a>, usize> {
        let quote = self.src[self.pos];
        if quote != b'"' && !self.allow_json5 {
            return Err(self.pos + 1);
        }
        let start = self.pos + 1;
        let src = self.src;
        let mut spelling = Spelling::Plain;
        let mut i = start;
        loop {
            let rest = src.get(i..).unwrap_or_default();
            let is_special = |&b: &u8| b == b'"' || b == quote || b == b'\\' || b < 0x20;
            i += rest.iter().position(is_special).unwrap_or(rest.len());
            let error = Err(i + 1);
            let next = src.get(i + 1..).unwrap_or_default();
            let used = match src.get(i) {
                None | Some(0) => return error,
                Some(&b) if b == quote => break,
                Some(b'\\') => {
                    let is_standard = match next.first() {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => true,
                        Some(b'u') => hex_value(&next[1..], 4).is_some(),
                        _ => false,
                    };
                    let is_json5 = self.allow_json5
                        && match next.first() {
                            Some(b'\'' | b'v') => true,
                            Some(b'0') => !next.get(1).is_some_and(u8::is_ascii_digit),
                            Some(b'x') => hex_value(&next[1..], 2).is_some(),
                            _ => line_break_len(next) > 0,
                        };
                    if is_standard {
                        if spelling == Spelling::Plain {
                            spelling = Spelling::Escaped;
                        }
                        2
                    } else if is_json5 {
                        spelling = Spelling::Json5;
                        1 + line_break_len(next).max(1)
                    } else {
                        return Err(i + 2);
                    }
                }
                // A control character, or the other kind of quote.
                Some(_) if !self.allow_json5 => return error,
                Some(_) => {
                    spelling = Spelling::Json5;
                    1
                }
            };
            i += used;
        }
        self.pos = i + 1;
        Ok(StringToken {
            raw: &src[start..i],
            spelling,
        })
    }

    /// Go past the name of a member and the colon.
    fn member_name(&mut self) -> Result<StringToken<'a>, usize> {
        self.skip_ws()?;
        let name = match self.peek() {
            Some(b'"' | b'\'') => self.string_token()?,
            Some(_) if self.allow_json5 => self.identifier()?,
            _ => return Err(self.pos + 1),
        };
        self.skip_ws()?;
        if self.peek() != Some(b':') {
            return Err(self.pos + 1);
        }
        self.pos += 1;
        Ok(name)
    }

    /// Go past a name without quotes.
    fn identifier(&mut self) -> Result<StringToken<'a>, usize> {
        let start = self.pos;
        let mut spelling = Spelling::Plain;
        while let Some(b) = self.peek() {
            let rest = &self.src[self.pos..];
            self.pos += match b {
                b'_' | b'$' => 1,
                _ if b.is_ascii_alphabetic() => 1,
                _ if b.is_ascii_digit() && self.pos > start => 1,
                0x80.. if wide_space_len(rest) == 0 => 1,
                b'\\' if rest.get(1) == Some(&b'u') && hex_value(&rest[2..], 4).is_some() => {
                    spelling = Spelling::Escaped;
                    6
                }
                _ => break,
            };
        }
        if self.pos == start {
            return Err(self.pos + 1);
        }
        Ok(StringToken {
            raw: &self.src[start..self.pos],
            spelling,
        })
    }

    /// Skip a number if there is nothing unusual about it.
    fn skip_plain_number(&mut self) -> bool {
        let rest = &self.src[self.pos..];
        let digits = |from: usize| {
            let digits = rest[from..].iter().take_while(|b| b.is_ascii_digit());
            from + digits.count()
        };
        let first = usize::from(rest[0] == b'-');
        let mut end = digits(first);
        if end == first || (rest[first] == b'0' && end > first + 1) {
            return false;
        }
        if rest.get(end) == Some(&b'.') {
            let fraction = end + 1;
            end = digits(fraction);
            if end == fraction {
                return false;
            }
        }
        let is_plain = matches!(rest.get(end), None | Some(b',' | b'}' | b']' | b' ' | b'\n' | b'\r'));
        if is_plain {
            self.pos += end;
        }
        is_plain
    }

    /// Go past a value, noting where in it the rest of a path leads, from `i` on.
    fn find(&mut self, path: &str, mut i: usize, level: usize) -> Result<(), usize> {
        self.skip_ws()?;
        let start = self.pos;
        let opening = self.peek();
        let step = match path.as_bytes().get(i) {
            None => {
                self.skip_value()?;
                self.found = Some(Ok(start..self.pos));
                return if self.is_checked { Err(self.pos) } else { Ok(()) };
            }
            Some(b'[') if opening != Some(b'[') => return self.skip_value(),
            Some(_) => path_step(path, &mut i),
        };
        let descend = |p: &mut Self| {
            if level + 1 >= JSON_MAX_DEPTH {
                p.found = Some(Err(PathError::TooDeep));
                return p.skip_value();
            }
            p.find(path, i, level + 1)
        };
        match (step, opening) {
            (None, _) => {
                self.found = Some(Err(PathError::Bad));
                self.skip_value()
            }
            (Some(PathStep::Name(name)), Some(b'{')) => {
                let wanted = name.text();
                let mut is_over = false;
                self.skip_members(b'}', |p| {
                    if !p.member_name()?.is(&wanted) || is_over {
                        return p.skip_value();
                    }
                    is_over = true;
                    descend(p)
                })
            }
            (Some(PathStep::Index(wanted)), Some(b'[')) => {
                let mut next = 0;
                self.skip_members(b']', |p| {
                    next += 1;
                    if next == wanted.saturating_add(1) {
                        descend(p)
                    } else {
                        p.skip_value()
                    }
                })
            }
            (Some(PathStep::FromEnd(back)), Some(b'[')) => {
                let mut starts = Vec::new();
                self.skip_members(b']', |p| {
                    p.charge_node(8)?;
                    starts.push(p.pos);
                    p.skip_value()
                })?;
                if back > 0 && back <= starts.len() {
                    let end = std::mem::replace(&mut self.pos, starts[starts.len() - back]);
                    descend(self)?;
                    self.pos = end;
                }
                Ok(())
            }
            _ => self.skip_value(),
        }
    }

    fn expect_kw(&mut self, kw: &[u8]) -> Result<(), usize> {
        if self.src[self.pos..].starts_with(kw) {
            self.pos += kw.len();
            Ok(())
        } else {
            Err(self.pos + 1)
        }
    }

    fn match_kw_ci(&mut self, kw: &[u8]) -> bool {
        let rest = &self.src[self.pos..];
        if rest.len() >= kw.len() && rest[..kw.len()].eq_ignore_ascii_case(kw) {
            self.pos += kw.len();
            true
        } else {
            false
        }
    }

    fn parse_object(&mut self) -> Result<JsonVal, usize> {
        self.depth += 1;
        if self.depth > JSON_MAX_DEPTH {
            return Err(self.pos + 1);
        }
        self.pos += 1; // '{'
        self.skip_ws()?;
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonVal::Object(Vec::new()));
        }
        let mut entries = Vec::with_capacity(4);
        loop {
            let name = self.member_name()?;
            self.charge_node(name.raw.len() as u64)?;
            let key = JsonName::new(&name, self.keep_spelling);
            let val = self.parse_value()?;
            self.charge_node(32)?;
            entries.push((key, val));
            self.skip_ws()?;
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws()?;
                    if self.allow_json5 && self.peek() == Some(b'}') {
                        self.pos += 1;
                        break;
                    }
                }
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(self.pos + 1),
            }
        }
        self.depth -= 1;
        Ok(JsonVal::Object(entries))
    }

    fn parse_array(&mut self) -> Result<JsonVal, usize> {
        self.depth += 1;
        if self.depth > JSON_MAX_DEPTH {
            return Err(self.pos + 1);
        }
        self.pos += 1; // '['
        self.skip_ws()?;
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonVal::Array(items));
        }
        loop {
            let val = self.parse_value()?;
            items.push(val);
            self.skip_ws()?;
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws()?;
                    if self.allow_json5 && self.peek() == Some(b']') {
                        self.pos += 1;
                        break;
                    }
                }
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(self.pos + 1),
            }
        }
        self.depth -= 1;
        Ok(JsonVal::Array(items))
    }

    fn parse_number(&mut self) -> Result<JsonVal, usize> {
        let start = self.pos;
        let mut neg = false;
        if self.peek() == Some(b'-') {
            neg = true;
            self.pos += 1;
        } else if self.allow_json5 && self.peek() == Some(b'+') {
            self.pos += 1;
        }
        if self.allow_json5 && (self.match_kw_ci(b"infinity") || self.match_kw_ci(b"inf")) {
            return Ok(self.infinity(neg));
        }
        if self.pos > start && !matches!(self.peek(), Some(b'0'..=b'9' | b'.')) {
            return Err(start + 1);
        }
        // JSON5 hex integer: 0x...
        if self.allow_json5
            && self.pos + 2 <= self.src.len()
            && self.src[self.pos] == b'0'
            && matches!(self.src[self.pos + 1], b'x' | b'X')
        {
            self.pos += 2;
            let hstart = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                self.pos += 1;
            }
            if self.pos == hstart {
                return Err(self.pos + 1);
            }
            let hex_str = std::str::from_utf8(&self.src[hstart..self.pos]).unwrap_or("");
            if let Ok(u) = u64::from_str_radix(hex_str, 16) {
                if !neg && u <= i64::MAX as u64 {
                    return Ok(JsonVal::Int(u as i64));
                }
                if neg && u <= (i64::MAX as u64) + 1 {
                    return Ok(JsonVal::Int(u.wrapping_neg() as i64));
                }
            }
            let f = u128::from_str_radix(hex_str, 16).map(|x| x as f64).unwrap_or(f64::INFINITY);
            return Ok(JsonVal::Real(if neg { -f } else { f }));
        }

        let mut is_float = false;
        let int_start = self.pos;
        if self.peek() == Some(b'0') {
            self.pos += 1;
            if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(start + 2);
            }
        } else if self.peek().is_some_and(|c| (b'1'..=b'9').contains(&c)) {
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
        } else if self.allow_json5 && self.peek() == Some(b'.') {
            // Leading dot allowed in JSON5
        } else {
            return Err(self.pos + 1);
        }

        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            let fstart = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
            if !self.allow_json5 && self.pos == fstart {
                return Err(self.pos + 1);
            }
            if self.pos == fstart && self.pos == int_start + 1 {
                return Err(self.pos + 1);
            }
        }

        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let estart = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == estart {
                return Err(self.pos);
            }
        }

        let slice = &self.src[start..self.pos];
        if !is_float {
            let digits = &self.src[int_start..self.pos];
            if !digits.is_empty() && digits.len() <= 18 {
                let mut acc = 0u64;
                for &d in digits {
                    acc = acc * 10 + u64::from(d - b'0');
                }
                if neg && acc == 0 && self.keep_spelling {
                    return Ok(JsonVal::Number { text: "-0".into(), value: 0.0, integer: true });
                }
                let iv = if neg { -(acc as i64) } else { acc as i64 };
                return Ok(JsonVal::Int(iv));
            }
            let s = std::str::from_utf8(slice).unwrap_or("");
            if let Ok(iv) = s.parse::<i64>() {
                return Ok(JsonVal::Int(iv));
            }
        }
        let value = atof(slice).value;
        if !self.keep_spelling {
            return Ok(JsonVal::Real(value));
        }
        // JSON5 allows `+1.0`, `.5`, `5.` and `5.e3`.
        let mut text = String::with_capacity(slice.len() + 1);
        let digits = slice.strip_prefix(b"+").unwrap_or(slice);
        for (i, &b) in digits.iter().enumerate() {
            if b == b'.' && !text.ends_with(|c: char| c.is_ascii_digit()) {
                text.push('0');
            }
            text.push(char::from(b));
            if b == b'.' && !digits.get(i + 1).is_some_and(u8::is_ascii_digit) {
                text.push('0');
            }
        }
        Ok(JsonVal::Number {
            text: text.into(),
            value,
            integer: !is_float,
        })
    }
}

/// Parse JSON text, returning the 1-based byte error offset on failure.
pub fn parse_json_with_pos(src: &str, allow_json5: bool) -> Result<JsonVal, usize> {
    let mut p = JsonParser::new(src, allow_json5);
    let val = p.parse_value()?;
    p.skip_ws()?;
    if p.pos < p.src.len() {
        return Err(p.pos + 1);
    }
    Ok(val)
}

pub fn parse_json(src: &str, allow_json5: bool) -> SqlResult<JsonVal> {
    parse_json_with_pos(src, allow_json5).map_err(|_| SqlError::runtime("malformed JSON"))
}

// ───────────────────────────── rendering ─────────────────────────────

fn push_json_escaped_str_metered(
    s: &str,
    out: &mut String,
    max_len: usize,
    ctx: Option<&FunctionContext<'_>>,
    mem: &mut crate::utf8::MemoryGuard<'_>,
) -> SqlResult<()> {
    let bytes = s.as_bytes();
    if let Some(c) = ctx {
        if bytes.len() >= 256 {
            c.charge_steps((bytes.len() / 256) as u64)?;
        }
    }
    let mut esc_len: usize = 2; // surrounding quotes
    for &b in bytes {
        let add = match b {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        };
        esc_len = esc_len.saturating_add(add);
    }
    if out.len().saturating_add(esc_len) > max_len {
        return Err(SqlError::too_big());
    }
    mem.reserve(esc_len as u64)?;
    out.reserve(esc_len);
    push_json_escaped_str(s, out);
    Ok(())
}

fn push_json_name(
    name: &JsonName,
    out: &mut String,
    max_len: usize,
    ctx: Option<&FunctionContext<'_>>,
    mem: &mut crate::utf8::MemoryGuard<'_>,
) -> SqlResult<()> {
    let Some(json) = &name.json else {
        return push_json_escaped_str_metered(name, out, max_len, ctx, mem);
    };
    if out.len().saturating_add(json.len() + 2) > max_len {
        return Err(SqlError::too_big());
    }
    mem.reserve(json.len() as u64 + 2)?;
    out.push('"');
    out.push_str(json);
    out.push('"');
    Ok(())
}

fn push_json_escaped_str(s: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let code = c as u8;
                out.push_str("\\u00");
                out.push(HEX[(code >> 4) as usize] as char);
                out.push(HEX[(code & 0x0f) as usize] as char);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn render_json_compact(val: &JsonVal, out: &mut String) {
    let mut mem = crate::utf8::MemoryGuard::new(None);
    let _ = render_json_compact_limited(val, out, usize::MAX, 0, None, &mut mem);
}

/// Parse JSON text while charging per-node steps and cumulative AST memory against `meter`.
/// How things are spelled is not kept: there are no [`JsonVal::Number`] and [`JsonVal::Raw`].
pub fn parse_json_metered_with(
    src: &str,
    allow_json5: bool,
    meter: Option<&dyn xdb_core::Meter>,
) -> SqlResult<JsonVal> {
    parse_json_text(src, allow_json5, false, meter)
}

fn parse_json_text(
    src: &str,
    allow_json5: bool,
    keep_spelling: bool,
    meter: Option<&dyn xdb_core::Meter>,
) -> SqlResult<JsonVal> {
    if let Some(m) = meter {
        if src.len() >= 64 {
            m.charge_steps((src.len() / 64) as u64)?;
        }
    }
    let mut p = JsonParser::with_meter(src, allow_json5, meter);
    p.keep_spelling = keep_spelling;
    let val = match p.parse_value() {
        Ok(v) => v,
        Err(_) => {
            if let Some(e) = p.limit_err {
                return Err(SqlError::ResourceLimit(e));
            }
            return Err(SqlError::runtime("malformed JSON"));
        }
    };
    if p.skip_ws().is_err() || p.pos < p.src.len() {
        if let Some(e) = p.limit_err {
            return Err(SqlError::ResourceLimit(e));
        }
        return Err(SqlError::runtime("malformed JSON"));
    }
    Ok(val)
}

/// Render a [`JsonVal`] to a compact JSON `String`, enforcing `meter` steps & memory.
pub fn render_json_compact_metered(
    val: &JsonVal,
    meter: Option<&dyn xdb_core::Meter>,
) -> SqlResult<String> {
    let mut out = String::new();
    let mut mem = crate::utf8::MemoryGuard::new(meter);
    let ctx = FunctionContext::new(meter, 0);
    render_json_compact_limited(val, &mut out, usize::MAX, 0, Some(&ctx), &mut mem)?;
    Ok(out)
}

/// Render an iterator of `&JsonVal` elements as a JSON array without cloning the elements.
pub fn render_json_array_iter_metered<'a, I>(
    items: I,
    ctx: &FunctionContext<'_>,
) -> SqlResult<SqlValue>
where
    I: IntoIterator<Item = &'a JsonVal>,
{
    let mut out = String::new();
    let mut mem = crate::utf8::MemoryGuard::new(ctx.meter);
    let max_len = ctx.limits.max_length;
    mem.reserve(2)?;
    out.push('[');
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            mem.reserve(1)?;
            out.push(',');
        }
        render_json_compact_limited(item, &mut out, max_len, 1, Some(ctx), &mut mem)?;
    }
    out.push(']');
    if out.len() > max_len {
        return Err(SqlError::too_big());
    }
    Ok(SqlValue::text(out))
}

/// Render an iterator of `(&str, &JsonVal)` pairs as a JSON object without cloning.
pub fn render_json_object_iter_metered<'a, I>(
    entries: I,
    ctx: &FunctionContext<'_>,
) -> SqlResult<SqlValue>
where
    I: IntoIterator<Item = (&'a str, &'a JsonVal)>,
{
    let mut out = String::new();
    let mut mem = crate::utf8::MemoryGuard::new(ctx.meter);
    let max_len = ctx.limits.max_length;
    mem.reserve(2)?;
    out.push('{');
    for (i, (k, v)) in entries.into_iter().enumerate() {
        if i > 0 {
            mem.reserve(1)?;
            out.push(',');
        }
        if out.len().saturating_add(k.len()).saturating_add(3) > max_len {
            return Err(SqlError::too_big());
        }
        push_json_escaped_str_metered(k, &mut out, max_len.saturating_sub(1), Some(ctx), &mut mem)?;
        out.push(':');
        mem.reserve(1)?;
        render_json_compact_limited(v, &mut out, max_len, 1, Some(ctx), &mut mem)?;
    }
    out.push('}');
    if out.len() > max_len {
        return Err(SqlError::too_big());
    }
    Ok(SqlValue::text(out))
}

/// Render a [`JsonVal`] to a SQL `TEXT` value while enforcing `ctx.limits.max_length`
/// and charging cumulative memory + steps against `ctx.meter`.
pub fn render_json_value_metered(val: &JsonVal, ctx: &FunctionContext<'_>) -> SqlResult<SqlValue> {
    let mut out = String::new();
    let mut mem = crate::utf8::MemoryGuard::new(ctx.meter);
    render_json_compact_limited(val, &mut out, ctx.limits.max_length, 0, Some(ctx), &mut mem)?;
    Ok(SqlValue::text(out))
}

fn render_json_extracted_metered(val: &JsonVal, ctx: &FunctionContext<'_>) -> SqlResult<SqlValue> {
    match val {
        JsonVal::Null => Ok(SqlValue::Null),
        JsonVal::Bool(b) => Ok(SqlValue::Int(i64::from(*b))),
        JsonVal::Int(i) => Ok(SqlValue::Int(*i)),
        JsonVal::Number { value, integer: true, .. } if *value == 0.0 => Ok(SqlValue::Int(0)),
        JsonVal::Real(r) | JsonVal::Number { value: r, .. } => Ok(SqlValue::real(*r)),
        JsonVal::Str(_) | JsonVal::Raw(_) => {
            let text = val.to_sql_extracted();
            let len = text_bytes_of(&text).map_or(0, |b| b.len());
            if len > ctx.limits.max_length {
                return Err(SqlError::too_big());
            }
            crate::utf8::MemoryGuard::new(ctx.meter).reserve(len as u64)?;
            Ok(text)
        }
        JsonVal::Array(_) | JsonVal::Object(_) => render_json_value_metered(val, ctx),
    }
}

/// The value for a new document. What is JSON already is not looked into.
fn json_value_from_sql_guarded(
    v: &SqlValue,
    is_json: bool,
    mem: &mut crate::utf8::MemoryGuard<'_>,
) -> SqlResult<JsonVal> {
    match v {
        SqlValue::Null => Ok(JsonVal::Null),
        SqlValue::Int(i) => Ok(JsonVal::Int(*i)),
        SqlValue::Real(r) => {
            if r.is_nan() {
                Ok(JsonVal::Null)
            } else {
                Ok(JsonVal::Real(*r))
            }
        }
        SqlValue::Text(b) => {
            mem.reserve((b.len() as u64).saturating_add(32))?;
            let s = String::from_utf8_lossy(b);
            Ok(if is_json { JsonVal::Raw(s.into()) } else { JsonVal::Str(s.into_owned()) })
        }
        SqlValue::Blob(_) => Err(SqlError::runtime("JSON cannot hold BLOB values")),
    }
}

pub(crate) fn json_value_from_sql_metered(
    v: &SqlValue,
    is_json: bool,
    ctx: &FunctionContext<'_>,
) -> SqlResult<JsonVal> {
    let mut mem = crate::utf8::MemoryGuard::new(ctx.meter);
    json_value_from_sql_guarded(v, is_json, &mut mem)
}

fn malformed() -> SqlError {
    SqlError::runtime("malformed JSON")
}

fn parse_json_bytes_metered(src: &[u8], ctx: &FunctionContext<'_>) -> SqlResult<JsonVal> {
    check_json(src, true, ctx, |p| p.parse_value())?.ok_or_else(malformed)
}

/// Read the whole document with `read`. `None` if it is malformed.
fn check_json<T>(
    src: &[u8],
    json5: bool,
    ctx: &FunctionContext<'_>,
    read: impl FnOnce(&mut JsonParser<'_, '_>) -> Result<T, usize>,
) -> SqlResult<Option<T>> {
    ctx.charge_steps(1 + (src.len() / 64) as u64)?;
    let mut p = JsonParser::from_bytes(src, json5, ctx.meter);
    p.keep_spelling = true;
    let read = read(&mut p).and_then(|v| p.skip_ws().map(|()| v));
    if let Some(e) = p.limit_err {
        return Err(SqlError::ResourceLimit(e));
    }
    Ok(read.ok().filter(|_| p.pos >= p.src.len()))
}

/// Canonicalize JSON / JSON5 raw bytes into compact RFC-8259 JSON while preserving:
/// - `-0` integer sign (`json('-0') -> '-0'`), and
/// - raw non-UTF-8 bytes inside string literals (`json(X'22FF22') -> X'22FF22'`), matching SQLite.
fn canonicalize_json_bytes_metered(
    src: &[u8],
    ctx: &FunctionContext<'_>,
) -> SqlResult<SqlValue> {
    let mut out = crate::utf8::ByteAccum::new(ctx.limits.max_length, false, ctx.meter);
    write_canonical(src, &mut out, ctx)?;
    Ok(SqlValue::Text(out.into_boxed_bytes()))
}

fn write_canonical<'m>(
    src: &[u8],
    out: &mut crate::utf8::ByteAccum<'m>,
    ctx: &FunctionContext<'m>,
) -> SqlResult<()> {
    if src.len() >= 64 {
        ctx.charge_steps((src.len() / 64) as u64)?;
    }
    struct Canon<'a, 'o, 'm> {
        p: JsonParser<'a, 'm>,
        out: &'o mut crate::utf8::ByteAccum<'m>,
    }
    impl<'a> Canon<'a, '_, '_> {
        fn emit_string(&mut self, s: &StringToken<'a>) -> SqlResult<()> {
            self.out.push(b'"')?;
            self.out.push_bytes(&s.to_json())?;
            self.out.push(b'"')
        }

        fn emit_value(&mut self) -> SqlResult<()> {
            let map_err = |p: &JsonParser<'_, '_>| -> SqlError {
                if let Some(e) = p.limit_err {
                    SqlError::ResourceLimit(e)
                } else {
                    SqlError::runtime("malformed JSON")
                }
            };
            self.p.skip_ws().map_err(|_| map_err(&self.p))?;
            self.p.charge_node(0).map_err(|_| map_err(&self.p))?;
            if self.p.depth >= JSON_MAX_DEPTH {
                return Err(SqlError::runtime("malformed JSON"));
            }
            let b = self.p.peek().ok_or_else(|| SqlError::runtime("malformed JSON"))?;
            match b {
                b'{' => {
                    self.p.pos += 1;
                    self.p.depth += 1;
                    self.out.push(b'{')?;
                    self.p.skip_ws().map_err(|_| map_err(&self.p))?;
                    let mut first = true;
                    if self.p.peek() == Some(b'}') {
                        self.p.pos += 1;
                        self.p.depth -= 1;
                        self.out.push(b'}')?;
                        return Ok(());
                    }
                    loop {
                        let name = self.p.member_name().map_err(|_| map_err(&self.p))?;
                        if !first {
                            self.out.push(b',')?;
                        }
                        first = false;
                        self.emit_string(&name)?;
                        self.out.push(b':')?;
                        self.emit_value()?;
                        self.p.skip_ws().map_err(|_| map_err(&self.p))?;
                        match self.p.peek() {
                            Some(b',') => {
                                self.p.pos += 1;
                                self.p.skip_ws().map_err(|_| map_err(&self.p))?;
                                if self.p.allow_json5 && self.p.peek() == Some(b'}') {
                                    self.p.pos += 1;
                                    self.p.depth -= 1;
                                    self.out.push(b'}')?;
                                    return Ok(());
                                }
                            }
                            Some(b'}') => {
                                self.p.pos += 1;
                                self.p.depth -= 1;
                                self.out.push(b'}')?;
                                return Ok(());
                            }
                            _ => return Err(SqlError::runtime("malformed JSON")),
                        }
                    }
                }
                b'[' => {
                    self.p.pos += 1;
                    self.p.depth += 1;
                    self.out.push(b'[')?;
                    self.p.skip_ws().map_err(|_| map_err(&self.p))?;
                    let mut first = true;
                    if self.p.peek() == Some(b']') {
                        self.p.pos += 1;
                        self.p.depth -= 1;
                        self.out.push(b']')?;
                        return Ok(());
                    }
                    loop {
                        if !first {
                            self.out.push(b',')?;
                        }
                        first = false;
                        self.emit_value()?;
                        self.p.skip_ws().map_err(|_| map_err(&self.p))?;
                        match self.p.peek() {
                            Some(b',') => {
                                self.p.pos += 1;
                                self.p.skip_ws().map_err(|_| map_err(&self.p))?;
                                if self.p.allow_json5 && self.p.peek() == Some(b']') {
                                    self.p.pos += 1;
                                    self.p.depth -= 1;
                                    self.out.push(b']')?;
                                    return Ok(());
                                }
                            }
                            Some(b']') => {
                                self.p.pos += 1;
                                self.p.depth -= 1;
                                self.out.push(b']')?;
                                return Ok(());
                            }
                            _ => return Err(SqlError::runtime("malformed JSON")),
                        }
                    }
                }
                b'"' | b'\'' => {
                    let s = self.p.string_token().map_err(|_| map_err(&self.p))?;
                    self.emit_string(&s)
                }
                _ => {
                    let start = self.p.pos;
                    let val = self.p.parse_value().map_err(|_| map_err(&self.p))?;
                    let slice = &self.p.src[start..self.p.pos];
                    if matches!(val, JsonVal::Int(0)) && slice.first() == Some(&b'-') {
                        self.out.push_bytes(b"-0")
                    } else {
                        let mut tmp = String::new();
                        render_json_compact(&val, &mut tmp);
                        self.out.push_str(&tmp)
                    }
                }
            }
        }
    }
    let mut p = JsonParser::from_bytes(src, true, ctx.meter);
    p.keep_spelling = true;
    let mut c = Canon { p, out };
    c.emit_value()?;
    let skip_ok = c.p.skip_ws().is_ok() && c.p.pos >= c.p.src.len();
    if let Some(e) = c.p.limit_err {
        return Err(SqlError::ResourceLimit(e));
    }
    if !skip_ok {
        return Err(SqlError::runtime("malformed JSON"));
    }
    Ok(())
}

fn render_json_compact_limited(
    val: &JsonVal,
    out: &mut String,
    max_len: usize,
    depth: usize,
    ctx: Option<&FunctionContext<'_>>,
    mem: &mut crate::utf8::MemoryGuard<'_>,
) -> SqlResult<()> {
    if depth > JSON_MAX_DEPTH {
        return Err(SqlError::runtime("JSON nesting depth exceeded"));
    }
    if let Some(c) = ctx {
        c.charge_steps(1)?;
    }
    let before = out.len();
    match val {
        JsonVal::Null => out.push_str("null"),
        JsonVal::Bool(true) => out.push_str("true"),
        JsonVal::Bool(false) => out.push_str("false"),
        JsonVal::Int(i) => out.push_str(&i.to_string()),
        JsonVal::Number { text, .. } => out.push_str(text),
        JsonVal::Raw(json) => {
            if out.len().saturating_add(json.len()) > max_len {
                return Err(SqlError::too_big());
            }
            if let Some(c) = ctx {
                c.charge_steps((json.len() / 256) as u64)?;
            }
            out.push_str(json);
        }
        JsonVal::Real(r) => {
            if !r.is_finite() {
                if r.is_nan() {
                    out.push_str("null");
                } else if r.is_sign_negative() {
                    out.push_str("-9.0e+999");
                } else {
                    out.push_str("9.0e+999");
                }
            } else if let Some(s) = number_to_text(&SqlValue::Real(*r)) {
                out.push_str(&s);
            }
        }
        JsonVal::Str(s) => {
            push_json_escaped_str_metered(s, out, max_len, ctx, mem)?;
            return Ok(());
        }
        JsonVal::Array(items) => {
            mem.reserve(2)?;
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    mem.reserve(1)?;
                    out.push(',');
                }
                render_json_compact_limited(item, out, max_len, depth + 1, ctx, mem)?;
            }
            out.push(']');
        }
        JsonVal::Object(entries) => {
            mem.reserve(2)?;
            out.push('{');
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    mem.reserve(1)?;
                    out.push(',');
                }
                if out.len().saturating_add(k.len()).saturating_add(3) > max_len {
                    return Err(SqlError::too_big());
                }
                push_json_name(k, out, max_len.saturating_sub(1), ctx, mem)?;
                out.push(':');
                mem.reserve(1)?;
                render_json_compact_limited(v, out, max_len, depth + 1, ctx, mem)?;
            }
            out.push('}');
        }
    }
    if out.len() > max_len {
        return Err(SqlError::too_big());
    }
    if out.len() > before && !matches!(val, JsonVal::Array(_) | JsonVal::Object(_)) {
        mem.reserve((out.len() - before) as u64)?;
    }
    Ok(())
}

fn render_json_pretty(
    val: &JsonVal,
    indent: &str,
    level: usize,
    out: &mut String,
    ctx: &FunctionContext<'_>,
    mem: &mut crate::utf8::MemoryGuard<'_>,
) -> SqlResult<()> {
    if level > JSON_MAX_DEPTH {
        return Err(SqlError::runtime("JSON nesting depth exceeded"));
    }
    ctx.charge_steps(1)?;
    let max_len = ctx.limits.max_length;
    match val {
        JsonVal::Array(items) if !items.is_empty() => {
            mem.reserve(2)?;
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                let indent_bytes = indent.len().saturating_mul(level + 1);
                if out.len().saturating_add(indent_bytes) > max_len {
                    return Err(SqlError::too_big());
                }
                mem.reserve(indent_bytes as u64)?;
                if indent_bytes >= 256 {
                    ctx.charge_steps((indent_bytes / 256) as u64)?;
                }
                for _ in 0..=level {
                    out.push_str(indent);
                }
                render_json_pretty(item, indent, level + 1, out, ctx, mem)?;
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
                mem.reserve(2)?;
                if out.len() > max_len {
                    return Err(SqlError::too_big());
                }
            }
            let indent_bytes = indent.len().saturating_mul(level);
            if out.len().saturating_add(indent_bytes).saturating_add(1) > max_len {
                return Err(SqlError::too_big());
            }
            mem.reserve((indent_bytes + 1) as u64)?;
            for _ in 0..level {
                out.push_str(indent);
            }
            out.push(']');
        }
        JsonVal::Object(entries) if !entries.is_empty() => {
            mem.reserve(2)?;
            out.push_str("{\n");
            for (i, (k, v)) in entries.iter().enumerate() {
                let indent_bytes = indent.len().saturating_mul(level + 1);
                if out.len().saturating_add(indent_bytes).saturating_add(2) > max_len {
                    return Err(SqlError::too_big());
                }
                mem.reserve((indent_bytes + 2) as u64)?;
                if indent_bytes >= 256 {
                    ctx.charge_steps((indent_bytes / 256) as u64)?;
                }
                for _ in 0..=level {
                    out.push_str(indent);
                }
                push_json_name(k, out, max_len.saturating_sub(2), Some(ctx), mem)?;
                out.push_str(": ");
                render_json_pretty(v, indent, level + 1, out, ctx, mem)?;
                if i + 1 < entries.len() {
                    out.push(',');
                }
                out.push('\n');
                mem.reserve(2)?;
                if out.len() > max_len {
                    return Err(SqlError::too_big());
                }
            }
            let indent_bytes = indent.len().saturating_mul(level);
            if out.len().saturating_add(indent_bytes).saturating_add(1) > max_len {
                return Err(SqlError::too_big());
            }
            mem.reserve((indent_bytes + 1) as u64)?;
            for _ in 0..level {
                out.push_str(indent);
            }
            out.push('}');
        }
        other => render_json_compact_limited(other, out, max_len, level, Some(ctx), mem)?,
    }
    if out.len() > max_len {
        return Err(SqlError::too_big());
    }
    Ok(())
}

// ───────────────────────────── JSON paths ─────────────────────────────

#[derive(Clone, Copy)]
enum PathError {
    Bad,
    TooDeep,
}

impl PathError {
    fn in_path(self, path: &str) -> SqlError {
        match self {
            PathError::Bad => bad_path(path),
            PathError::TooDeep => SqlError::runtime("JSON path too deep"),
        }
    }
}

fn bad_path(path: &str) -> SqlError {
    SqlError::runtime(format!("bad JSON path: '{}'", path.replace('\'', "''")))
}

enum PathStep<'p> {
    Name(StringToken<'p>),
    Index(usize),
    /// `[#-N]`. `[#]` is 0.
    FromEnd(usize),
}

/// The step of a path that starts at `i`, which is moved past it. `None` if it is not a valid one.
fn path_step<'p>(path: &'p str, i: &mut usize) -> Option<PathStep<'p>> {
    let rest = &path.as_bytes()[*i..];
    let number = |start: usize| {
        let len = rest[start..].iter().take_while(|b| b.is_ascii_digit()).count();
        let end = start + len;
        let is_closed = len > 0 && rest.get(end) == Some(&b']');
        let digits = std::str::from_utf8(&rest[start..end]).ok()?;
        is_closed.then(|| (digits.parse().unwrap_or(usize::MAX), end + 1))
    };
    let (step, len) = match rest {
        [b'.', b'"', quoted @ ..] => {
            let mut is_escaped = false;
            let end = quoted.iter().position(|&b| {
                let ends = b == b'"' && !is_escaped;
                is_escaped = b == b'\\' && !is_escaped;
                ends
            })?;
            let raw = &quoted[..end];
            let spelling = if raw.contains(&b'\\') { Spelling::Json5 } else { Spelling::Plain };
            (PathStep::Name(StringToken { raw, spelling }), end + 3)
        }
        [b'.', name @ ..] => {
            let end = name.iter().position(|b| matches!(b, b'.' | b'[')).unwrap_or(name.len());
            let raw = &name[..end];
            let name = StringToken {
                raw,
                spelling: Spelling::Plain,
            };
            (!raw.is_empty()).then_some((PathStep::Name(name), end + 1))?
        }
        [b'[', b'#', b']', ..] => (PathStep::FromEnd(0), 3),
        [b'[', b'#', b'-', ..] => number(3).map(|(n, len)| (PathStep::FromEnd(n), len))?,
        [b'[', ..] => number(1).map(|(n, len)| (PathStep::Index(n), len))?,
        _ => return None,
    };
    *i += len;
    Some(step)
}

/// Normalize SQLite `->` / `->>` RHS label into a JSON path.
fn arrow_rhs_to_path(rhs: &SqlValue) -> Option<String> {
    match rhs {
        SqlValue::Null => None,
        SqlValue::Int(i) => {
            if *i < 0 {
                Some(format!("$[#-{}]", i.unsigned_abs()))
            } else {
                Some(format!("$[{i}]"))
            }
        }
        _ => {
            let bytes = text_bytes_of(rhs)?;
            let s = String::from_utf8_lossy(&bytes);
            Some(if s.starts_with('$') {
                s.into_owned()
            } else if s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                format!("$.{s}")
            } else if s.len() >= 3 && s.starts_with('[') && s.ends_with(']') {
                format!("${s}")
            } else {
                format!("$.\"{s}\"")
            })
        }
    }
}

/// Walk a SQLite JSON path string directly against `root` without allocating `Vec<PathStep>`,
/// matching SQLite `json.c:jsonLookupStep` semantics (including returning `Ok(None)` when
/// stepping `[...]` into a non-array or `.key` into a non-object, while still rejecting
/// invalid path syntax such as `$a`, `$.`, or `[foo]` on an array).
/// Where `path` leads to in `doc`, if anywhere. The document is checked, unless `is_checked`. Errors
/// show the path as `given`.
fn find_in_json(
    doc: &[u8],
    path: &str,
    given: &str,
    is_checked: bool,
    ctx: &FunctionContext<'_>,
) -> SqlResult<Option<Range<usize>>> {
    ctx.charge_steps(1 + (doc.len() / 64) as u64 + (path.len() / 64) as u64)?;
    let mut p = JsonParser::from_bytes(doc, true, ctx.meter);
    p.is_checked = is_checked;
    let read = if path.starts_with('$') {
        p.find(path, 1, 0)
    } else {
        p.found = Some(Err(PathError::Bad));
        p.skip_value()
    };
    let is_valid = read.and_then(|()| p.skip_ws()).is_ok() && p.pos >= doc.len();
    if let Some(e) = p.limit_err {
        return Err(SqlError::ResourceLimit(e));
    }
    if !is_valid && !is_checked {
        return Err(malformed());
    }
    p.found.transpose().map_err(|e| e.in_path(given))
}

/// A value of a checked document as `json_extract` returns it, and whether it is JSON.
fn extracted(value: &[u8], ctx: &FunctionContext<'_>) -> SqlResult<(SqlValue, bool)> {
    if matches!(value.first(), Some(b'{' | b'[')) {
        return Ok((canonicalize_json_bytes_metered(value, ctx)?, true));
    }
    let value = parse_json_bytes_metered(value, ctx)?;
    Ok((render_json_extracted_metered(&value, ctx)?, false))
}

/// The type of a value of a checked document.
fn type_name(value: &[u8], ctx: &FunctionContext<'_>) -> SqlResult<&'static str> {
    Ok(match value.first() {
        Some(b'{') => "object",
        Some(b'[') => "array",
        _ => parse_json_bytes_metered(value, ctx)?.sqlite_type_name(),
    })
}

/// The length of an array of a checked document. 0 for other values.
fn array_length(value: &[u8], ctx: &FunctionContext<'_>) -> SqlResult<usize> {
    let mut len = 0;
    if value.first() == Some(&b'[') {
        let count = |p: &mut JsonParser<'_, '_>| {
            p.skip_members(b']', |p| {
                len += 1;
                p.skip_value()
            })
        };
        check_json(value, true, ctx, count)?;
    }
    Ok(len)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditMode {
    Insert,
    Replace,
    Set,
    Remove,
}

fn member_mut(node: &mut JsonVal, at: usize) -> &mut JsonVal {
    match node {
        JsonVal::Array(items) => &mut items[at],
        JsonVal::Object(entries) => &mut entries[at].1,
        other => other,
    }
}

/// Put `value` where `path` leads, or remove what is there. Returns true if that is the whole
/// document.
fn edit_json(
    root: &mut JsonVal,
    path: &str,
    value: JsonVal,
    mode: EditMode,
    ctx: &FunctionContext<'_>,
) -> SqlResult<bool> {
    if !path.starts_with('$') {
        return Err(bad_path(path));
    }
    if path.len() == 1 {
        if matches!(mode, EditMode::Replace | EditMode::Set) {
            *root = value;
        }
        return Ok(mode == EditMode::Remove);
    }
    let mut cur = root;
    let mut i = 1;
    for level in 1.. {
        ctx.charge_steps(1)?;
        if path[i..].starts_with('[') && !matches!(cur, JsonVal::Array(_)) {
            break;
        }
        let step = path_step(path, &mut i).ok_or_else(|| bad_path(path))?;
        let is_last = i == path.len();
        let (at, may_add) = match (&step, &*cur) {
            (PathStep::Name(name), JsonVal::Object(entries)) => {
                let name = name.text();
                (entries.iter().position(|(k, _)| **k == *name), true)
            }
            (PathStep::Index(n), JsonVal::Array(items)) => {
                (Some(*n).filter(|n| *n < items.len()), *n == items.len())
            }
            (PathStep::FromEnd(n), JsonVal::Array(items)) => {
                (items.len().checked_sub(*n).filter(|_| *n > 0), *n == 0)
            }
            _ => break,
        };
        match at {
            Some(_) if level >= JSON_MAX_DEPTH => {
                return Err(PathError::TooDeep.in_path(path));
            }
            Some(at) if !is_last => cur = member_mut(cur, at),
            Some(at) => {
                match (mode, cur) {
                    (EditMode::Insert, _) => {}
                    (EditMode::Remove, JsonVal::Array(items)) => drop(items.remove(at)),
                    (EditMode::Remove, JsonVal::Object(entries)) => drop(entries.remove(at)),
                    (_, cur) => *member_mut(cur, at) = value,
                }
                break;
            }
            None => {
                if may_add && matches!(mode, EditMode::Insert | EditMode::Set) {
                    let new = create_on_path(path, i, value, level, ctx)?;
                    match (cur, step, new) {
                        (JsonVal::Object(entries), PathStep::Name(name), Some(new)) => {
                            entries.push((JsonName::new(&name, true), new));
                        }
                        (JsonVal::Array(items), _, Some(new)) => items.push(new),
                        _ => {}
                    }
                }
                break;
            }
        }
    }
    Ok(false)
}

/// The value to add for `value` to be where the rest of `path` leads, from `i` on, if there is one.
fn create_on_path(
    path: &str,
    mut i: usize,
    value: JsonVal,
    level: usize,
    ctx: &FunctionContext<'_>,
) -> SqlResult<Option<JsonVal>> {
    if i == path.len() {
        return Ok(Some(value));
    }
    if level >= JSON_MAX_DEPTH {
        return Err(PathError::TooDeep.in_path(path));
    }
    ctx.charge_steps(1)?;
    let step = path_step(path, &mut i).ok_or_else(|| bad_path(path))?;
    if matches!(step, PathStep::Index(1..) | PathStep::FromEnd(1..)) {
        return Ok(None);
    }
    let new = create_on_path(path, i, value, level + 1, ctx)?;
    Ok(new.map(|new| match step {
        PathStep::Name(name) => JsonVal::Object(vec![(JsonName::new(&name, true), new)]),
        _ => JsonVal::Array(vec![new]),
    }))
}

fn merge_patch(
    target: JsonVal,
    patch: JsonVal,
    depth: usize,
    ctx: &FunctionContext<'_>,
) -> SqlResult<JsonVal> {
    if depth > JSON_MAX_DEPTH {
        return Err(SqlError::runtime("JSON nesting depth exceeded"));
    }
    ctx.charge_steps(1)?;
    let JsonVal::Object(patch_entries) = patch else {
        return Ok(patch);
    };
    let mut base = match target {
        JsonVal::Object(entries) => entries,
        _ => Vec::new(),
    };
    if base.len().saturating_mul(patch_entries.len()) > 256 {
        let mut mem = crate::utf8::MemoryGuard::new(ctx.meter);
        mem.reserve((base.len() as u64).saturating_mul(48))?;
        let mut slots: Vec<Option<(JsonName, JsonVal)>> = base.into_iter().map(Some).collect();
        let mut key_positions: std::collections::HashMap<String, std::collections::VecDeque<usize>> =
            std::collections::HashMap::with_capacity(slots.len());
        for (idx, entry) in slots.iter().enumerate() {
            ctx.charge_steps(1)?;
            if let Some((bk, _)) = entry {
                key_positions.entry(bk.to_string()).or_default().push_back(idx);
            }
        }
        for (k, v) in patch_entries {
            ctx.charge_steps(1)?;
            if matches!(v, JsonVal::Null) {
                if let Some(positions) = key_positions.get_mut(&*k) {
                    if let Some(pos) = positions.pop_front() {
                        slots[pos] = None;
                        if positions.is_empty() {
                            key_positions.remove(&*k);
                        }
                    }
                }
            } else if let Some(positions) = key_positions.get(&*k) {
                if let Some(&pos) = positions.front() {
                    if let Some((_, ref mut slot_val)) = slots[pos] {
                        let old = std::mem::replace(slot_val, JsonVal::Null);
                        *slot_val = merge_patch(old, v, depth + 1, ctx)?;
                    }
                }
            } else {
                let cleaned = merge_patch(JsonVal::Object(Vec::new()), v, depth + 1, ctx)?;
                let idx = slots.len();
                mem.reserve((k.len() as u64).saturating_add(48))?;
                key_positions.entry(k.to_string()).or_default().push_back(idx);
                slots.push(Some((k, cleaned)));
            }
        }
        base = slots.into_iter().flatten().collect();
    } else {
        for (k, v) in patch_entries {
            ctx.charge_steps(1)?;
            if matches!(v, JsonVal::Null) {
                if let Some(pos) = base.iter().position(|(bk, _)| **bk == *k) {
                    base.remove(pos);
                }
            } else if let Some(pos) = base.iter().position(|(bk, _)| **bk == *k) {
                let old = std::mem::replace(&mut base[pos].1, JsonVal::Null);
                base[pos].1 = merge_patch(old, v, depth + 1, ctx)?;
            } else {
                let cleaned = merge_patch(JsonVal::Object(Vec::new()), v, depth + 1, ctx)?;
                base.push((k, cleaned));
            }
        }
    }
    Ok(JsonVal::Object(base))
}

/// Evaluate SQLite JSON arrow operators (`->` when `extract_text == false`, `->>` when true).
pub fn eval_json_arrow(lhs: &SqlValue, rhs: &SqlValue, extract_text: bool) -> SqlResult<SqlValue> {
    let ctx = FunctionContext::new(None, 0);
    eval_json_arrow_metered(lhs, rhs, extract_text, &ctx)
}

/// Metered variant of [`eval_json_arrow`] respecting `ctx.limits` and `ctx.meter`.
pub fn eval_json_arrow_metered(
    lhs: &SqlValue,
    rhs: &SqlValue,
    extract_text: bool,
    ctx: &FunctionContext<'_>,
) -> SqlResult<SqlValue> {
    let Some(doc) = text_bytes_of(lhs) else {
        return Ok(SqlValue::Null);
    };
    let Some(path) = arrow_rhs_to_path(rhs) else {
        check_document(&doc, ctx)?;
        return Ok(SqlValue::Null);
    };
    let given = text_bytes_of(rhs).unwrap_or_default();
    let Some(place) = find_in_json(&doc, &path, &String::from_utf8_lossy(&given), false, ctx)?
    else {
        return Ok(SqlValue::Null);
    };
    if extract_text {
        extracted(&doc[place], ctx).map(|(v, _)| v)
    } else {
        canonicalize_json_bytes_metered(&doc[place], ctx)
    }
}

/// Raise an error if a document is malformed.
fn check_document(doc: &[u8], ctx: &FunctionContext<'_>) -> SqlResult<()> {
    check_json(doc, true, ctx, |p| p.skip_value())?.ok_or_else(malformed)
}

/// The path in an argument. `None` if it is NULL, but the document is checked even then.
fn path_argument<'p>(
    doc: &[u8],
    path: &'p SqlValue,
    ctx: &FunctionContext<'_>,
) -> SqlResult<Option<Cow<'p, str>>> {
    match text_bytes_of(path) {
        Some(Cow::Borrowed(path)) => Ok(Some(String::from_utf8_lossy(path))),
        Some(Cow::Owned(path)) => {
            Ok(Some(Cow::Owned(String::from_utf8_lossy(&path).into_owned())))
        }
        None => check_document(doc, ctx).map(|()| None),
    }
}

/// The value that an optional path leads to, without the space around it.
fn json_argument<'d>(
    doc: &'d [u8],
    path: Option<&SqlValue>,
    ctx: &FunctionContext<'_>,
) -> SqlResult<Option<&'d [u8]>> {
    let path = match path {
        Some(path) => path_argument(doc, path, ctx)?,
        None => Some(Cow::Borrowed("$")),
    };
    let Some(path) = path else {
        return Ok(None);
    };
    Ok(find_in_json(doc, &path, &path, false, ctx)?.map(|place| &doc[place]))
}

/// `json_extract` with one path. The second result tells if it is JSON.
pub(crate) fn json_extract_one(
    doc: &SqlValue,
    path: &SqlValue,
    ctx: &FunctionContext<'_>,
) -> SqlResult<(SqlValue, bool)> {
    let Some(b) = text_bytes_of(doc) else {
        return Ok((SqlValue::Null, false));
    };
    let Some(path) = path_argument(&b, path, ctx)? else {
        return Ok((SqlValue::Null, false));
    };
    match find_in_json(&b, &path, &path, false, ctx)? {
        Some(place) => extracted(&b[place], ctx),
        None => Ok((SqlValue::Null, false)),
    }
}

/// Dispatch any SQLite JSON1 scalar function by lowercase ASCII name.
/// Returns `Ok(None)` if not a JSON scalar function; `Ok(Some((val, is_json_subtype)))` otherwise.
pub fn call_json_scalar(
    lower_name: &str,
    args: &[SqlValue],
    ctx: &FunctionContext<'_>,
) -> SqlResult<Option<(SqlValue, bool)>> {
    let res: (SqlValue, bool) = match lower_name {
        "json" => {
            if args.len() != 1 {
                return Err(SqlError::runtime(
                    "wrong number of arguments to function json()",
                ));
            }
            match text_bytes_of(&args[0]) {
                None => (SqlValue::Null, false),
                Some(b) => (canonicalize_json_bytes_metered(&b, ctx)?, true),
            }
        }
        "json_valid" => {
            if args.is_empty() || args.len() > 2 {
                return Err(SqlError::runtime(
                    "wrong number of arguments to function json_valid()",
                ));
            }
            let flags = if args.len() == 2 {
                let f = int_value(&args[1]);
                if !(1..=15).contains(&f) {
                    return Err(SqlError::runtime(
                        "FLAGS parameter to json_valid() must be between 1 and 15",
                    ));
                }
                f
            } else {
                1
            };
            let v = match &args[0] {
                SqlValue::Null => SqlValue::Null,
                other => {
                    let Some(b) = text_bytes_of(other) else {
                        return Ok(Some((SqlValue::Null, false)));
                    };
                    let json5 = (flags & 2) != 0;
                    let ok = (flags & 3) != 0
                        && check_json(&b, json5, ctx, |p| p.skip_value())?.is_some();
                    SqlValue::Int(i64::from(ok))
                }
            };
            (v, false)
        }
        "json_error_position" => {
            if args.len() != 1 {
                return Err(SqlError::runtime(
                    "wrong number of arguments to function json_error_position()",
                ));
            }
            let v = match text_bytes_of(&args[0]) {
                None => SqlValue::Null,
                Some(b) => {
                    ctx.charge_steps((b.len() / 64) as u64)?;
                    let mut p = JsonParser::from_bytes(&b, true, ctx.meter);
                    let read = p.skip_value().and_then(|()| p.skip_ws());
                    if let Some(e) = p.limit_err {
                        return Err(SqlError::ResourceLimit(e));
                    }
                    let error = match read {
                        Err(at) => at,
                        Ok(()) if p.pos >= b.len() => 0,
                        // SQLite does not tell where the document should have ended.
                        Ok(()) => 1,
                    };
                    let before = &b[..error.saturating_sub(1).min(b.len())];
                    let chars = before.iter().filter(|&&byte| (byte & 0xc0) != 0x80).count();
                    SqlValue::Int(if error == 0 { 0 } else { chars as i64 + 1 })
                }
            };
            (v, false)
        }
        "json_type" => {
            if args.is_empty() || args.len() > 2 {
                return Err(SqlError::runtime(
                    "wrong number of arguments to function json_type()",
                ));
            }
            let Some(b) = text_bytes_of(&args[0]) else {
                return Ok(Some((SqlValue::Null, false)));
            };
            let v = match json_argument(&b, args.get(1), ctx)? {
                Some(value) => SqlValue::text(type_name(value, ctx)?),
                None => SqlValue::Null,
            };
            (v, false)
        }
        "json_array_length" => {
            if args.is_empty() || args.len() > 2 {
                return Err(SqlError::runtime(
                    "wrong number of arguments to function json_array_length()",
                ));
            }
            let Some(b) = text_bytes_of(&args[0]) else {
                return Ok(Some((SqlValue::Null, false)));
            };
            let v = match json_argument(&b, args.get(1), ctx)? {
                Some(value) => SqlValue::Int(array_length(value, ctx)? as i64),
                None => SqlValue::Null,
            };
            (v, false)
        }
        "json_extract" => {
            if args.len() < 2 {
                return Err(SqlError::runtime(
                    "wrong number of arguments to function json_extract()",
                ));
            }
            if let [doc, path] = args {
                return json_extract_one(doc, path, ctx).map(Some);
            }
            let Some(b) = text_bytes_of(&args[0]) else {
                return Ok(Some((SqlValue::Null, false)));
            };
            let mut out = crate::utf8::ByteAccum::new(ctx.limits.max_length, false, ctx.meter);
            for (i, path) in args[1..].iter().enumerate() {
                let Some(path) = path_argument(&b, path, ctx)? else {
                    return Ok(Some((SqlValue::Null, false)));
                };
                out.push(if i == 0 { b'[' } else { b',' })?;
                match find_in_json(&b, &path, &path, i > 0, ctx)? {
                    Some(place) => write_canonical(&b[place], &mut out, ctx)?,
                    None => out.push_bytes(b"null")?,
                }
            }
            out.push(b']')?;
            (SqlValue::Text(out.into_boxed_bytes()), true)
        }
        "json_array" => {
            let mut mem = crate::utf8::MemoryGuard::new(ctx.meter);
            mem.reserve((args.len() as u64).saturating_mul(32))?;
            let mut items = Vec::with_capacity(args.len());
            for (idx, arg) in args.iter().enumerate() {
                items.push(json_value_from_sql_guarded(
                    arg,
                    ctx.arg_is_json(idx),
                    &mut mem,
                )?);
            }
            (render_json_value_metered(&JsonVal::Array(items), ctx)?, true)
        }
        "json_object" => {
            if !args.len().is_multiple_of(2) {
                return Err(SqlError::runtime(
                    "json_object() requires an even number of arguments",
                ));
            }
            let mut mem = crate::utf8::MemoryGuard::new(ctx.meter);
            mem.reserve(((args.len() / 2) as u64).saturating_mul(48))?;
            let mut entries = Vec::with_capacity(args.len() / 2);
            let mut i = 0;
            while i < args.len() {
                let SqlValue::Text(ref kb) = args[i] else {
                    return Err(SqlError::runtime("json_object() labels must be TEXT"));
                };
                mem.reserve((kb.len() as u64).saturating_add(24))?;
                let key = JsonName::from(String::from_utf8_lossy(kb).into_owned());
                let val = json_value_from_sql_guarded(
                    &args[i + 1],
                    ctx.arg_is_json(i + 1),
                    &mut mem,
                )?;
                entries.push((key, val));
                i += 2;
            }
            (
                render_json_value_metered(&JsonVal::Object(entries), ctx)?,
                true,
            )
        }
        "json_quote" => {
            if args.len() != 1 {
                return Err(SqlError::runtime(
                    "wrong number of arguments to function json_quote()",
                ));
            }
            let jv = json_value_from_sql_metered(&args[0], ctx.arg_is_json(0), ctx)?;
            (render_json_value_metered(&jv, ctx)?, true)
        }
        "json_insert" | "json_replace" | "json_set" => {
            if args.is_empty() || args.len().is_multiple_of(2) {
                return Err(SqlError::runtime(format!(
                    "wrong number of arguments to function {lower_name}()"
                )));
            }
            let Some(b) = text_bytes_of(&args[0]) else {
                return Ok(Some((SqlValue::Null, false)));
            };
            let mut doc = parse_json_bytes_metered(&b, ctx)?;
            let mut mem = crate::utf8::MemoryGuard::new(ctx.meter);
            mem.reserve(b.len() as u64)?;
            let mode = match lower_name {
                "json_insert" => EditMode::Insert,
                "json_replace" => EditMode::Replace,
                _ => EditMode::Set,
            };
            let mut i = 1;
            while i + 1 < args.len() {
                if let Some(pb) = text_bytes_of(&args[i]) {
                    let ps = String::from_utf8_lossy(&pb);
                    let new = &args[i + 1];
                    // Later paths may lead into it.
                    let val = match text_bytes_of(new).filter(|_| ctx.arg_is_json(i + 1)) {
                        Some(json) => parse_json_bytes_metered(&json, ctx)?,
                        None => json_value_from_sql_guarded(new, false, &mut mem)?,
                    };
                    edit_json(&mut doc, &ps, val, mode, ctx)?;
                }
                i += 2;
            }
            (render_json_value_metered(&doc, ctx)?, true)
        }
        "json_remove" => {
            if args.is_empty() {
                return Err(SqlError::runtime(
                    "wrong number of arguments to function json_remove()",
                ));
            }
            let Some(b) = text_bytes_of(&args[0]) else {
                return Ok(Some((SqlValue::Null, false)));
            };
            let mut doc = parse_json_bytes_metered(&b, ctx)?;
            for arg in &args[1..] {
                let Some(pb) = text_bytes_of(arg) else {
                    return Ok(Some((SqlValue::Null, false)));
                };
                let ps = String::from_utf8_lossy(&pb);
                if edit_json(&mut doc, &ps, JsonVal::Null, EditMode::Remove, ctx)? {
                    return Ok(Some((SqlValue::Null, false)));
                }
            }
            (render_json_value_metered(&doc, ctx)?, true)
        }
        "json_patch" => {
            if args.len() != 2 {
                return Err(SqlError::runtime(
                    "wrong number of arguments to function json_patch()",
                ));
            }
            let (Some(b1), Some(b2)) = (text_bytes_of(&args[0]), text_bytes_of(&args[1])) else {
                return Ok(Some((SqlValue::Null, false)));
            };
            let d1 = parse_json_bytes_metered(&b1, ctx)?;
            let d2 = parse_json_bytes_metered(&b2, ctx)?;
            let merged = merge_patch(d1, d2, 0, ctx)?;
            (render_json_value_metered(&merged, ctx)?, true)
        }
        "json_pretty" => {
            if args.is_empty() || args.len() > 2 {
                return Err(SqlError::runtime(
                    "wrong number of arguments to function json_pretty()",
                ));
            }
            let Some(b) = text_bytes_of(&args[0]) else {
                return Ok(Some((SqlValue::Null, false)));
            };
            let doc = parse_json_bytes_metered(&b, ctx)?;
            let indent = if args.len() == 2 {
                text_bytes_of(&args[1])
                    .map(|ib| String::from_utf8_lossy(&ib).into_owned())
                    .unwrap_or_else(|| "    ".to_string())
            } else {
                "    ".to_string()
            };
            let mut out = String::new();
            let mut mem = crate::utf8::MemoryGuard::new(ctx.meter);
            render_json_pretty(&doc, &indent, 0, &mut out, ctx, &mut mem)?;
            (SqlValue::text(out), true)
        }
        _ => return Ok(None),
    };
    Ok(Some(res))
}

// ───────────────────────────── Table-Valued Functions ─────────────────────────────

/// Output of a built-in table-valued function (`json_each`, `json_tree`, `generate_series`).
#[derive(Debug, Clone)]
pub struct TableValuedResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqlValue>>,
}

/// Evaluate a built-in table-valued function (`json_each`, `json_tree`, `generate_series`).
/// Returns `Ok(None)` if not a built-in TVF.
pub fn call_builtin_tvf(
    lower_name: &str,
    args: &[SqlValue],
    ctx: &FunctionContext<'_>,
) -> SqlResult<Option<TableValuedResult>> {
    call_builtin_tvf_with_limit(lower_name, args, ctx, None, None)
}

/// Columns that are not among the `needed` ones may be NULL.
pub(crate) fn call_builtin_tvf_with_limit(
    lower_name: &str,
    args: &[SqlValue],
    ctx: &FunctionContext<'_>,
    row_cap: Option<usize>,
    needed: Option<&[&str]>,
) -> SqlResult<Option<TableValuedResult>> {
    match lower_name {
        "json_each" | "json_tree" => Ok(Some(TableValuedResult {
            rows: each_rows(lower_name == "json_tree", args, ctx, needed)?,
            columns: each_columns(),
        })),
        "generate_series" => Ok(Some(eval_generate_series(args, ctx, row_cap)?)),
        _ => Ok(None),
    }
}

const EACH_COLUMNS: [&str; 8] = ["key", "value", "type", "atom", "id", "parent", "fullkey", "path"];

/// The columns of `json_each` and `json_tree`.
pub(crate) fn each_columns() -> Vec<String> {
    EACH_COLUMNS.map(String::from).to_vec()
}

/// Is a column of a table-valued function the `value` of `json_each` or `json_tree`?
pub(crate) fn is_each_value(columns: &[String], index: usize) -> bool {
    index == 1 && columns == EACH_COLUMNS
}

/// The rows of `json_each` and `json_tree`.
struct EachRows<'c, 'm> {
    ctx: &'c FunctionContext<'m>,
    is_tree: bool,
    needs: [bool; EACH_COLUMNS.len()],
    /// The path of the value at hand.
    path: String,
    next_id: i64,
    rows: Vec<Vec<SqlValue>>,
    mem: crate::utf8::MemoryGuard<'m>,
    error: Option<SqlError>,
}

impl EachRows<'_, '_> {
    /// Keep an error, for the parser to stop.
    fn check<T>(&mut self, result: SqlResult<T>, p: &JsonParser<'_, '_>) -> Result<T, usize> {
        result.map_err(|e| {
            self.error = Some(e);
            p.pos
        })
    }

    /// Add the value at hand. Its container has the first `container` bytes of the path.
    fn value(
        &mut self,
        p: &mut JsonParser<'_, '_>,
        key: SqlValue,
        parent: Option<i64>,
        container: usize,
    ) -> Result<(), usize> {
        let step = self.ctx.charge_steps(1);
        self.check(step, p)?;
        p.skip_ws()?;
        let start = p.pos;
        let is_container = matches!(p.peek(), Some(b'{' | b'['));
        let scalar = if is_container { None } else { Some(p.parse_value()?) };
        let id = self.next_id;
        self.next_id += 1;

        let ctx = self.ctx;
        let [_, needs_value, needs_type, needs_atom, _, _, needs_fullkey, needs_path] = self.needs;
        let when = |is_needed: bool, value: &dyn Fn() -> SqlValue| match is_needed {
            true => value(),
            false => SqlValue::Null,
        };
        let kind = match (&scalar, p.src[start]) {
            (Some(scalar), _) => scalar.sqlite_type_name(),
            (None, b'{') => "object",
            (None, _) => "array",
        };
        let atom = match &scalar {
            Some(scalar) if needs_value || needs_atom => {
                let atom = render_json_extracted_metered(scalar, ctx);
                self.check(atom, p)?
            }
            _ => SqlValue::Null,
        };
        let row = vec![
            key,
            when(needs_value, &|| atom.clone()),
            when(needs_type || (needs_value && is_container), &|| SqlValue::text(kind)),
            when(needs_atom, &|| atom.clone()),
            SqlValue::Int(id),
            parent.map_or(SqlValue::Null, SqlValue::Int),
            when(needs_fullkey, &|| SqlValue::text(self.path.as_str())),
            when(needs_path, &|| SqlValue::text(&self.path[..container])),
        ];
        let size = self.mem.reserve(crate::utf8::estimate_row_bytes(&row));
        self.check(size, p)?;
        let at = self.rows.len();
        self.rows.push(row);
        if is_container {
            if self.is_tree {
                self.members(p, Some(id))?;
            } else {
                p.skip_value()?;
            }
            if needs_value {
                let json = canonicalize_json_bytes_metered(&p.src[start..p.pos], ctx);
                let json = self.check(json, p)?;
                let size = self.mem.reserve((p.pos - start) as u64);
                self.check(size, p)?;
                self.rows[at][1] = json;
            }
        }
        Ok(())
    }

    /// Add the members of the object or array at hand.
    fn members(&mut self, p: &mut JsonParser<'_, '_>, parent: Option<i64>) -> Result<(), usize> {
        let container = self.path.len();
        let needs_key = self.needs[0];
        let needs_path = self.needs[6] || (self.is_tree && self.needs[7]);
        if p.peek() == Some(b'[') {
            let mut index = 0i64;
            return p.skip_members(b']', |p| {
                if needs_path {
                    self.path.push_str(&format!("[{index}]"));
                }
                self.value(p, SqlValue::Int(index), parent, container)?;
                self.path.truncate(container);
                index += 1;
                Ok(())
            });
        }
        p.skip_members(b'}', |p| {
            let name = p.member_name()?;
            if needs_path {
                let is_plain = name.raw.first().is_some_and(u8::is_ascii_alphabetic)
                    && name.raw.iter().all(u8::is_ascii_alphanumeric);
                let quote = if is_plain { "" } else { "\"" };
                self.path.push('.');
                self.path.push_str(quote);
                self.path.push_str(&String::from_utf8_lossy(name.raw));
                self.path.push_str(quote);
            }
            let key = match needs_key {
                true => SqlValue::text(name.text().as_ref()),
                false => SqlValue::Null,
            };
            self.value(p, key, parent, container)?;
            self.path.truncate(container);
            Ok(())
        })
    }
}

/// The rows of `json_each` or `json_tree`. Columns that are not among the `needed` ones may be NULL.
pub(crate) fn each_rows<V: Borrow<SqlValue>>(
    is_tree: bool,
    args: &[V],
    ctx: &FunctionContext<'_>,
    needed: Option<&[&str]>,
) -> SqlResult<Vec<Vec<SqlValue>>> {
    if args.len() > 2 {
        return Err(SqlError::runtime(format!(
            "wrong number of arguments to function {}()",
            if is_tree { "json_tree" } else { "json_each" }
        )));
    }
    let is_needed = |name: &str| {
        needed.is_none_or(|needed| needed.iter().any(|n| n.eq_ignore_ascii_case(name)))
    };
    let mut each = EachRows {
        ctx,
        is_tree,
        needs: EACH_COLUMNS.map(is_needed),
        path: "$".to_string(),
        next_id: 0,
        rows: Vec::new(),
        mem: crate::utf8::MemoryGuard::new(ctx.meter),
        error: None,
    };
    if let Some(doc) = args.first().and_then(|doc| text_bytes_of(doc.borrow())) {
        let path = match args.get(1) {
            Some(path) => path_argument(&doc, path.borrow(), ctx)?,
            None => Some(Cow::Borrowed("$")),
        };
        if let Some(path) = path {
            each_row_of(&doc, &path, &mut each)?;
        }
    }
    Ok(each.rows)
}

fn each_row_of(doc: &[u8], path: &str, each: &mut EachRows<'_, '_>) -> SqlResult<()> {
    let ctx = each.ctx;
    let mut value = doc;
    let mut key = SqlValue::Null;
    let mut container = path.len();
    if path != "$" {
        let Some(place) = find_in_json(doc, path, path, false, ctx)? else {
            return Ok(());
        };
        value = &doc[place];
        each.path = path.to_string();
        if each.is_tree {
            // The key is the last step.
            let mut i = 1;
            while i < path.len() {
                container = i;
                key = match path_step(path, &mut i) {
                    _ if i < path.len() => continue,
                    None => break,
                    Some(PathStep::Name(name)) => SqlValue::text(name.text().as_ref()),
                    Some(PathStep::Index(n)) => SqlValue::Int(n as i64),
                    Some(PathStep::FromEnd(n)) => {
                        let place = find_in_json(doc, &path[..container], path, true, ctx)?;
                        let len = array_length(&doc[place.unwrap_or_default()], ctx)?;
                        SqlValue::Int(len as i64 - n as i64)
                    }
                };
            }
        }
    }
    let mut read = |p: &mut JsonParser<'_, '_>| {
        p.skip_ws()?;
        if !each.is_tree && matches!(p.peek(), Some(b'{' | b'[')) {
            each.next_id = 1;
            each.members(p, None)
        } else {
            each.value(p, key.clone(), None, container)
        }
    };
    let read = check_json(value, true, ctx, |p| Ok(read(p)))?;
    if let Some(e) = each.error.take() {
        return Err(e);
    }
    match read {
        Some(Ok(())) => Ok(()),
        _ => Err(malformed()),
    }
}

fn eval_generate_series(
    args: &[SqlValue],
    ctx: &FunctionContext<'_>,
    row_cap: Option<usize>,
) -> SqlResult<TableValuedResult> {
    if args.is_empty() || args.len() > 3 {
        return Err(SqlError::runtime(
            "wrong number of arguments to function generate_series()",
        ));
    }
    let columns = vec!["value".to_string()];
    if args.iter().any(SqlValue::is_null) || row_cap == Some(0) {
        return Ok(TableValuedResult {
            columns,
            rows: Vec::new(),
        });
    }
    let start = int_value(&args[0]);
    let stop = if args.len() >= 2 {
        int_value(&args[1])
    } else {
        i64::MAX
    };
    let step = if args.len() == 3 {
        let s = int_value(&args[2]);
        if s == 0 {
            1
        } else {
            s
        }
    } else {
        1
    };

    let mut rows = Vec::new();
    let mut cur = start;
    let mut reserved: u64 = 0;
    loop {
        if (step > 0 && cur > stop) || (step < 0 && cur < stop) {
            break;
        }
        if row_cap.is_some_and(|cap| rows.len() >= cap) {
            break;
        }
        ctx.charge_steps(1)?;
        if let Some(m) = ctx.meter {
            if let Err(e) = m.reserve_memory(48) {
                if reserved > 0 {
                    m.release_memory(reserved);
                }
                return Err(e.into());
            }
            reserved += 48;
        }
        rows.push(vec![SqlValue::Int(cur)]);
        match cur.checked_add(step) {
            Some(next) => cur = next,
            None => break,
        }
    }
    if reserved > 0 {
        if let Some(m) = ctx.meter {
            m.release_memory(reserved);
        }
    }
    Ok(TableValuedResult { columns, rows })
}
