//! `like(PATTERN, STRING[, ESCAPE])`, `glob(PATTERN, STRING)`, and XDB `ILIKE`.
//!
//! Direct port of SQLite 3.54.1 `likeFunc` and `patternCompare` (`func.c:742-985`),
//! linearized to a single backtrack point (zero recursion depth) with metered work.

use xdb_core::SqlValue;

use crate::errors::{SqlError, SqlResult};
use crate::functions::FunctionContext;
use crate::utf8::{c_str_len, text_bytes_of, utf8_char_len_cstr, utf8_read, value_byte_len};

/// SQLite `compareInfo` (`func.c:669`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompareInfo {
    /// `'*'` or `'%'`, or `0` when disabled by an equal `ESCAPE`.
    pub match_all: u32,
    /// `'?'` or `'_'`, or `0` when disabled.
    pub match_one: u32,
    /// `'['` for `GLOB`, `0` for `LIKE`.
    pub match_set: u32,
    /// ASCII case-insensitive (`LIKE` / `ILIKE`).
    pub no_case: bool,
}

pub const GLOB_INFO: CompareInfo = CompareInfo {
    match_all: b'*' as u32,
    match_one: b'?' as u32,
    match_set: b'[' as u32,
    no_case: false,
};

pub const LIKE_INFO: CompareInfo = CompareInfo {
    match_all: b'%' as u32,
    match_one: b'_' as u32,
    match_set: 0,
    no_case: true,
};

pub const LIKE_CASE_SENSITIVE_INFO: CompareInfo = CompareInfo {
    match_all: b'%' as u32,
    match_one: b'_' as u32,
    match_set: 0,
    no_case: false,
};

#[inline]
fn lower_ascii(c: u32) -> u32 {
    if (0x41..=0x5a).contains(&c) {
        c + 0x20
    } else {
        c
    }
}

#[inline]
fn upper_ascii(c: u32) -> u32 {
    if (0x61..=0x7a).contains(&c) {
        c - 0x20
    } else {
        c
    }
}

/// Convert raw UTF-8 bytes up to first NUL into a NUL-terminated `Vec<u32>` via `sqlite3Utf8Read`.
fn to_chars(bytes: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(bytes.len() + 1);
    let mut i = 0;
    loop {
        let (c, next) = utf8_read(bytes, i);
        out.push(c);
        if c == 0 {
            break;
        }
        i = next;
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanKind {
    None,
    Ascii,
    Char,
    Set,
}

/// `patternCompare(zPattern, zString, pInfo, matchOther) == SQLITE_MATCH`.
/// Both slices must be NUL-terminated.
pub fn pattern_match(pat: &[u32], str_chars: &[u32], info: CompareInfo, match_other: u32) -> bool {
    pattern_match_metered(pat, str_chars, info, match_other, None).unwrap_or(false)
}

/// The characters of a string, followed by at least one 0.
trait Chars {
    fn at(&self, i: usize) -> u32;
}

impl Chars for [u32] {
    #[inline(always)]
    fn at(&self, i: usize) -> u32 {
        self[i]
    }
}

/// ASCII text without its terminator.
impl Chars for [u8] {
    #[inline(always)]
    fn at(&self, i: usize) -> u32 {
        self.get(i).map_or(0, |b| u32::from(*b))
    }
}

fn pattern_match_metered<C: Chars + ?Sized>(
    pat: &C,
    str_chars: &C,
    info: CompareInfo,
    match_other: u32,
    meter: Option<&dyn xdb_core::Meter>,
) -> SqlResult<bool> {
    let match_one = info.match_one;
    let match_all = info.match_all;
    let no_case = info.no_case;

    let mut pi: usize = 0;
    let mut si: usize = 0;
    let mut z_escaped: Option<usize> = None;

    let mut scan = ScanKind::None;
    let mut scan_pi: usize = 0;
    let mut scan_si: usize = 0;
    let mut scan_c: u32 = 0;
    let mut scan_c2: u32 = 0;
    let mut ticks: u64 = 0;

    loop {
        let mut matched = false;
        loop {
            ticks += 1;
            if (ticks & 63) == 0 {
                if let Some(m) = meter {
                    m.charge_steps(1)?;
                }
            }
            let mut c = pat.at(pi);
            pi += 1;
            if c == 0 {
                matched = str_chars.at(si) == 0;
                break;
            }
            if c == match_all && match_all != 0 {
                loop {
                    c = pat.at(pi);
                    pi += 1;
                    if c == match_all {
                        continue;
                    }
                    if c == match_one && match_one != 0 {
                        if str_chars.at(si) == 0 {
                            return Ok(false);
                        }
                        si += 1;
                        continue;
                    }
                    break;
                }
                if c == 0 {
                    return Ok(true);
                }
                if c == match_other && match_other != 0 {
                    if info.match_set == 0 {
                        c = pat.at(pi);
                        pi += 1;
                        if c == 0 {
                            return Ok(false);
                        }
                    } else {
                        scan = ScanKind::Set;
                        scan_pi = pi - 1;
                        scan_si = si;
                        break;
                    }
                }
                if c < 0x80 {
                    scan = ScanKind::Ascii;
                    scan_c = if no_case { upper_ascii(c) } else { c };
                    scan_c2 = if no_case { lower_ascii(c) } else { c };
                } else {
                    scan = ScanKind::Char;
                    scan_c = c;
                }
                scan_pi = pi;
                scan_si = si;
                break;
            }
            if c == match_other && match_other != 0 {
                if info.match_set == 0 {
                    c = pat.at(pi);
                    pi += 1;
                    if c == 0 {
                        break;
                    }
                    z_escaped = Some(pi);
                } else {
                    let mut prior_c: u32 = 0;
                    let mut seen = false;
                    let mut invert = false;
                    c = str_chars.at(si);
                    si += 1;
                    if c == 0 {
                        break;
                    }
                    let mut c2 = pat.at(pi);
                    pi += 1;
                    if c2 == b'^' as u32 {
                        invert = true;
                        c2 = pat.at(pi);
                        pi += 1;
                    }
                    if c2 == b']' as u32 {
                        if c == b']' as u32 {
                            seen = true;
                        }
                        c2 = pat.at(pi);
                        pi += 1;
                    }
                    while c2 != 0 && c2 != b']' as u32 {
                        if c2 == b'-' as u32
                            && pat.at(pi) != b']' as u32
                            && pat.at(pi) != 0
                            && prior_c > 0
                        {
                            c2 = pat.at(pi);
                            pi += 1;
                            if c >= prior_c && c <= c2 {
                                seen = true;
                            }
                            prior_c = 0;
                        } else {
                            if c == c2 {
                                seen = true;
                            }
                            prior_c = c2;
                        }
                        c2 = pat.at(pi);
                        pi += 1;
                    }
                    if c2 == 0 || seen == invert {
                        break;
                    }
                    continue;
                }
            }
            let c2 = str_chars.at(si);
            si += 1;
            if c == c2 {
                continue;
            }
            if no_case && c < 0x80 && c2 < 0x80 && lower_ascii(c) == lower_ascii(c2) {
                continue;
            }
            if c == match_one && match_one != 0 && z_escaped != Some(pi) && c2 != 0 {
                continue;
            }
            break;
        }
        if matched {
            return Ok(true);
        }
        match scan {
            ScanKind::Ascii => {
                let mut k = scan_si;
                loop {
                    ticks += 1;
                    if (ticks & 63) == 0 {
                        if let Some(m) = meter {
                            m.charge_steps(1)?;
                        }
                    }
                    let x = str_chars.at(k);
                    if x == 0 {
                        return Ok(false);
                    }
                    if x == scan_c || x == scan_c2 {
                        break;
                    }
                    k += 1;
                }
                scan_si = k + 1;
                si = scan_si;
            }
            ScanKind::Char => {
                let mut k = scan_si;
                loop {
                    ticks += 1;
                    if (ticks & 63) == 0 {
                        if let Some(m) = meter {
                            m.charge_steps(1)?;
                        }
                    }
                    let x = str_chars.at(k);
                    k += 1;
                    if x == 0 {
                        return Ok(false);
                    }
                    if x == scan_c {
                        break;
                    }
                }
                scan_si = k;
                si = scan_si;
            }
            ScanKind::Set => {
                if str_chars.at(scan_si) == 0 {
                    return Ok(false);
                }
                si = scan_si;
                scan_si += 1;
            }
            ScanKind::None => return Ok(false),
        }
        pi = scan_pi;
        z_escaped = None;
    }
}

/// `likeFunc` (`func.c:921`). `args` is `[pattern, string]` or `[pattern, string, escape]`.
pub fn like_invoke(
    args: &[SqlValue],
    ctx: &FunctionContext<'_>,
    info: CompareInfo,
) -> SqlResult<SqlValue> {
    if args.len() < 2 || args.len() > 3 {
        return Err(SqlError::runtime(format!(
            "wrong number of arguments to function {}()",
            if info.match_set != 0 { "glob" } else { "like" }
        )));
    }
    like_values(&args[0], &args[1], args.get(2), ctx, info)
}

/// `string LIKE pattern [ESCAPE escape]`, or `GLOB`, depending on `info`.
pub fn like_values(
    pattern_val: &SqlValue,
    string_val: &SqlValue,
    escape: Option<&SqlValue>,
    ctx: &FunctionContext<'_>,
    mut info: CompareInfo,
) -> SqlResult<SqlValue> {
    if value_byte_len(pattern_val) > ctx.limits.max_like_pattern_length {
        return Err(SqlError::runtime("LIKE or GLOB pattern too complex"));
    }

    let match_other = if let Some(escape) = escape {
        let Some(esc_bytes) = text_bytes_of(escape) else {
            return Ok(SqlValue::Null);
        };
        if utf8_char_len_cstr(&esc_bytes) != 1 {
            return Err(SqlError::runtime(
                "ESCAPE expression must be a single character",
            ));
        }
        let (ec, _) = utf8_read(&esc_bytes, 0);
        if ec == info.match_all {
            info.match_all = 0;
        }
        if ec == info.match_one {
            info.match_one = 0;
        }
        ec
    } else {
        info.match_set
    };

    let Some(pat_bytes) = text_bytes_of(pattern_val) else {
        return Ok(SqlValue::Null);
    };
    let Some(str_bytes) = text_bytes_of(string_val) else {
        return Ok(SqlValue::Null);
    };

    ctx.charge_steps((pat_bytes.len() + str_bytes.len()) as u64 / 16 + 1)?;
    if pat_bytes.is_ascii() && str_bytes.is_ascii() {
        let res = pattern_match_metered(
            &pat_bytes[..c_str_len(&pat_bytes)],
            &str_bytes[..c_str_len(&str_bytes)],
            info,
            match_other,
            ctx.meter,
        );
        return Ok(SqlValue::Int(i64::from(res?)));
    }
    let scratch_bytes = (pat_bytes.len().saturating_add(str_bytes.len()) as u64).saturating_mul(4);
    if let Some(m) = ctx.meter {
        m.reserve_memory(scratch_bytes)?;
    }
    let pat_chars = to_chars(&pat_bytes);
    let str_chars = to_chars(&str_bytes);
    let res = pattern_match_metered(&pat_chars[..], &str_chars[..], info, match_other, ctx.meter);
    if let Some(m) = ctx.meter {
        m.release_memory(scratch_bytes);
    }
    Ok(SqlValue::Int(i64::from(res?)))
}

/// A pattern to match with many strings.
pub(crate) struct LikePattern {
    pattern: SqlValue,
    escape: Option<SqlValue>,
    info: CompareInfo,
    texts: Option<Texts>,
}

/// A pattern of nothing but literal text and "match all": `abc`, `abc%`, `%abc%` and so on.
struct Texts {
    /// The text before, between and after the wildcards, in lower case if case does not matter.
    /// A single one is all of the pattern.
    parts: Vec<Vec<u8>>,
    no_case: bool,
    is_ascii: bool,
}

impl LikePattern {
    pub(crate) fn new(pattern: SqlValue, escape: Option<SqlValue>, info: CompareInfo) -> Self {
        Self {
            texts: Texts::of(&pattern, escape.as_ref(), info),
            pattern,
            escape,
            info,
        }
    }

    /// [`like_values`] as a truth value: `None` is NULL.
    pub(crate) fn matches(
        &self,
        string: &SqlValue,
        ctx: &FunctionContext<'_>,
    ) -> SqlResult<Option<bool>> {
        if let Some(texts) = &self.texts {
            let Some(bytes) = text_bytes_of(string) else {
                return Ok(None);
            };
            let len = texts.parts.iter().map(Vec::len).sum::<usize>();
            if len <= ctx.limits.max_like_pattern_length {
                let bytes = &bytes[..c_str_len(&bytes)];
                // Bytes of invalid text may stand for characters that they are not equal to.
                if texts.is_ascii || std::str::from_utf8(bytes).is_ok() {
                    ctx.charge_steps((len + bytes.len()) as u64 / 16 + 1)?;
                    return texts.matches(bytes, ctx).map(Some);
                }
            }
        }
        let escape = self.escape.as_ref();
        Ok(match like_values(&self.pattern, string, escape, ctx, self.info)? {
            SqlValue::Int(i) => Some(i != 0),
            _ => None,
        })
    }
}

/// The character of an `ESCAPE` clause, if there is one; `None` if it is not a single character.
fn escape_char(escape: Option<&SqlValue>) -> Option<Option<char>> {
    let Some(escape) = escape else {
        return Some(None);
    };
    let bytes = text_bytes_of(escape)?;
    let mut chars = std::str::from_utf8(&bytes).ok()?.chars();
    let c = chars.next().filter(|c| *c != '\0')?;
    chars.next().is_none().then_some(Some(c))
}

/// Bounds `low <= text < high` of all text that can match a pattern like `abc%`, in the order of
/// `NOCASE` or else of `BINARY`. `None` if the pattern does not start with literal text.
pub(crate) fn prefix_bounds(
    pattern: &SqlValue,
    escape: Option<&SqlValue>,
    info: CompareInfo,
    sorts_no_case: bool,
) -> Option<(SqlValue, SqlValue)> {
    let bytes = pattern.as_text_bytes()?;
    let pattern = std::str::from_utf8(&bytes[..c_str_len(bytes)]).ok()?;
    let escape = escape_char(escape)?;
    let mut low = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        let code = u32::from(c);
        let literal = if Some(c) == escape {
            chars.next()
        } else {
            Some(c).filter(|_| ![info.match_all, info.match_one, info.match_set].contains(&code))
        };
        let ends = |c: &char| {
            // Bytes that are no valid text match it as well.
            *c == '\u{fffd}'
                || (info.no_case && !sorts_no_case && c.is_ascii_alphabetic())
        };
        let Some(c) = literal.filter(|c| !ends(c)) else {
            break;
        };
        low.push(if sorts_no_case { c.to_ascii_lowercase() } else { c });
    }
    let mut high = low.clone();
    let next = loop {
        let last = u32::from(high.pop()?);
        if let Some(c) = (last + 1..=u32::from(char::MAX)).find_map(char::from_u32) {
            break c;
        }
    };
    high.push(next);
    Some((SqlValue::from(low), SqlValue::from(high)))
}

impl Texts {
    fn of(pattern: &SqlValue, escape: Option<&SqlValue>, info: CompareInfo) -> Option<Self> {
        let bytes = text_bytes_of(pattern)?;
        let pattern = std::str::from_utf8(&bytes[..c_str_len(&bytes)]).ok()?;
        let escape = escape_char(escape)?;
        let mut parts = vec![Vec::new()];
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            let code = u32::from(c);
            let literal = if Some(c) == escape {
                chars.next()?
            } else if code == info.match_all {
                parts.push(Vec::new());
                continue;
            } else if code == info.match_one || code == info.match_set {
                return None;
            } else {
                c
            };
            // Bytes that are no valid text match it as well.
            if literal == '\u{fffd}' {
                return None;
            }
            let part = parts.last_mut()?;
            part.extend_from_slice(literal.encode_utf8(&mut [0; 4]).as_bytes());
        }
        if info.no_case {
            parts.iter_mut().for_each(|p| p.make_ascii_lowercase());
        }
        let last = parts.len() - 1;
        let mut i = 0;
        parts.retain(|p| {
            i += 1;
            i == 1 || i == last + 1 || !p.is_empty()
        });
        Some(Self {
            is_ascii: parts.iter().all(|p| p.is_ascii()),
            no_case: info.no_case,
            parts,
        })
    }

    fn equal(&self, text: &[u8], part: &[u8]) -> bool {
        if self.no_case {
            text.len() == part.len()
                && text.iter().zip(part).all(|(t, p)| t.to_ascii_lowercase() == *p)
        } else {
            text == part
        }
    }

    fn matches(&self, text: &[u8], ctx: &FunctionContext<'_>) -> SqlResult<bool> {
        let [first, middle @ .., last] = self.parts.as_slice() else {
            return Ok(self.equal(text, &self.parts[0]));
        };
        if text.len() < first.len() + last.len()
            || !self.equal(&text[..first.len()], first)
            || !self.equal(&text[text.len() - last.len()..], last)
        {
            return Ok(false);
        }
        let mut rest = &text[first.len()..text.len() - last.len()];
        for part in middle {
            let Some(at) = self.find(rest, part, ctx)? else {
                return Ok(false);
            };
            rest = &rest[at + part.len()..];
        }
        Ok(true)
    }

    /// Where `part`, which is not empty, first occurs in `text`.
    fn find(
        &self,
        text: &[u8],
        part: &[u8],
        ctx: &FunctionContext<'_>,
    ) -> SqlResult<Option<usize>> {
        let lower = part[0];
        let upper = if self.no_case {
            lower.to_ascii_uppercase()
        } else {
            lower
        };
        let mut compared = 0;
        let mut from = 0;
        while text.len() - from >= part.len() {
            let starts = &text[from..=text.len() - part.len()];
            let Some(i) = starts.iter().position(|&b| b == lower || b == upper) else {
                return Ok(None);
            };
            from += i;
            if self.equal(&text[from..from + part.len()], part) {
                return Ok(Some(from));
            }
            from += 1;
            compared += part.len();
            if compared >= 1024 {
                ctx.charge_steps(compared as u64 / 64)?;
                compared = 0;
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A prepared pattern gives the results of the general matcher.
    #[test]
    fn prepared_patterns_match_the_same_strings() {
        let ctx = FunctionContext::new(None, 0);
        // Pieces of patterns and strings, among them wildcards, case, NUL and invalid UTF-8.
        let pieces: [&[u8]; 16] = [
            b"a", b"A", b"b", b"ab", b"%", b"%", b"*", b"_", b"!", b"[", b"\xc3\xa9", b"\xc3\x89",
            b"\xc3", b"\xe0\x83\xa9", b"\0", b"\xef\xbf\xbd",
        ];
        let mut state = 1u64;
        let mut next = |n: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (state >> 33) as usize % n
        };
        let mut prepared = 0;
        for _ in 0..60_000 {
            let mut text = |max: usize, kinds: usize| {
                let n = next(max);
                let bytes: Vec<u8> = (0..n).flat_map(|_| pieces[next(kinds)]).copied().collect();
                SqlValue::Text(bytes.into())
            };
            let (pattern, string) = (text(6, 16), text(8, 16));
            let escape = [None, None, Some("!"), Some("%"), Some("a")][next(5)];
            let info = [LIKE_INFO, LIKE_CASE_SENSITIVE_INFO, GLOB_INFO][next(3)];
            let escape = escape.filter(|_| info != GLOB_INFO).map(SqlValue::text);
            let expected = match like_values(&pattern, &string, escape.as_ref(), &ctx, info) {
                Ok(SqlValue::Int(i)) => Some(i != 0),
                other => panic!("{other:?}"),
            };
            let like = LikePattern::new(pattern.clone(), escape.clone(), info);
            prepared += u32::from(like.texts.is_some());
            let got = like.matches(&string, &ctx).unwrap();
            assert_eq!(got, expected, "{pattern:?} {string:?} {escape:?} {info:?}");
        }
        assert!(prepared > 10_000);
    }
}
