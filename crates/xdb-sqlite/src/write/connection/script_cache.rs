//! The parsed form of the scripts that were run last, by their text.

use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock};

use xdb_parser::ast::Statement;
use xdb_parser::Dialect;

use super::CachedFastDml;

/// Longer scripts are not kept.
pub(super) const LONGEST: usize = 8192;
/// So many scripts are kept.
const MOST: usize = 64;
/// The number of different [`kind_of`] texts.
const KINDS: usize = 1024;

#[derive(Debug)]
pub(super) struct ParsedStmt {
    pub stmt: Arc<Statement>,
    pub raw_start: usize,
    pub raw_end: usize,
    /// Counted when it is first needed.
    pub param_count: OnceLock<usize>,
    /// One more than the number of the schema that all its names were found in, or 0.
    pub checked_in: AtomicU64,
}

#[derive(Debug)]
pub(super) struct Script {
    sql: String,
    dialect: Dialect,
    pub stmts: Arc<Vec<ParsedStmt>>,
    pub fast_dml: Option<Arc<CachedFastDml>>,
}

#[derive(Debug, Default)]
pub(super) struct ScriptCache {
    /// The one used last is at the back.
    scripts: VecDeque<Script>,
    /// How many of them have a text of each kind, once there are any. Most texts that are not
    /// there are of a kind that no other is.
    kinds: Vec<u8>,
}

/// A number for a text that depends on its length and its end. Statements often begin alike.
#[inline]
fn kind_of(sql: &str) -> usize {
    let end = match sql.as_bytes().last_chunk::<8>() {
        Some(end) => u64::from_le_bytes(*end),
        None => 0,
    };
    let mixed = (end ^ sql.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (mixed >> 54) as usize % KINDS
}

impl ScriptCache {
    /// Look for a script with this text, which then is the last one used.
    #[inline]
    pub fn find(&mut self, sql: &str, dialect: Dialect) -> Option<&mut Script> {
        if self.kinds.get(kind_of(sql)).is_none_or(|&count| count == 0) {
            return None;
        }
        let is_it = |script: &Script| script.dialect == dialect && script.sql == sql;
        let at = self.scripts.iter().rposition(is_it)?;
        if at + 1 != self.scripts.len() {
            let script = self.scripts.remove(at)?;
            self.scripts.push_back(script);
        }
        self.scripts.back_mut()
    }

    /// The script that [`Self::find`] found last, if nothing was added since.
    pub fn last_mut(&mut self) -> Option<&mut Script> {
        self.scripts.back_mut()
    }

    /// Add a script that is not there. The one that was not used for the longest time may have to
    /// go.
    pub fn add(&mut self, sql: &str, dialect: Dialect, stmts: Vec<ParsedStmt>) {
        self.kinds.resize(KINDS, 0);
        let oldest = match self.scripts.len() >= MOST {
            true => self.scripts.pop_front(),
            false => None,
        };
        let script = match oldest {
            // Its memory will do for this one.
            Some(mut script) => {
                self.kinds[kind_of(&script.sql)] -= 1;
                script.sql.clear();
                script.sql.push_str(sql);
                script.sql.shrink_to(sql.len().max(256));
                script.dialect = dialect;
                match Arc::get_mut(&mut script.stmts) {
                    Some(old) => *old = stmts,
                    None => script.stmts = Arc::new(stmts),
                }
                script.fast_dml = None;
                script
            }
            None => Script {
                sql: sql.to_string(),
                dialect,
                stmts: Arc::new(stmts),
                fast_dml: None,
            },
        };
        self.kinds[kind_of(sql)] += 1;
        self.scripts.push_back(script);
    }

    pub fn clear(&mut self) {
        self.scripts.clear();
        self.kinds.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_found_until_enough_others_were_used() {
        let mut cache = ScriptCache::default();
        // What the cache is meant to do, without any of its shortcuts.
        let mut expected: Vec<(String, Dialect, usize)> = Vec::new();
        let mut seed = 5u64;
        for step in 0..20_000 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let random = (seed >> 33) as usize;
            // Short and long ones, of which some have the same end or the same length.
            let sql = match random % 4 {
                0 => "x".repeat(random / 4 % 20),
                1 => format!("SELECT {} -- the end", random / 4 % 40),
                2 => format!("SELECT 1 -- run {}", random / 4 % 60),
                _ => format!("{}é", random / 4 % 30),
            };
            let dialect = match random / 1000 % 9 {
                0 => Dialect::Sqlite,
                _ => Dialect::Xdb,
            };
            let at = expected
                .iter()
                .position(|(text, of, _)| (text, *of) == (&sql, dialect));
            let found = cache
                .find(&sql, dialect)
                .map(|script| script.stmts[0].raw_start);
            assert_eq!(found, at.map(|at| expected[at].2), "step {step}: {sql}");
            if let Some(at) = at {
                let script = expected.remove(at);
                expected.push(script);
            } else {
                let stmt = ParsedStmt {
                    stmt: Arc::new(
                        xdb_parser::parse_statement("COMMIT", &Default::default()).unwrap(),
                    ),
                    raw_start: step,
                    raw_end: 0,
                    param_count: OnceLock::new(),
                    checked_in: AtomicU64::new(0),
                };
                cache.add(&sql, dialect, vec![stmt]);
                if expected.len() == MOST {
                    expected.remove(0);
                }
                expected.push((sql, dialect, step));
            }
            if step % 7_000 == 6_999 {
                cache.clear();
                expected.clear();
            }
        }
    }
}
