//! Hashes of SQL values under a collation, for joins and groups.

use super::{
    mem_compare, real_to_exact_i64, BuiltinCollation, Collation, Ordering, QueryOptions, SqlResult,
    SqlValue, TextEncoding,
};

/// No key.
const NIL: u32 = u32::MAX;
/// Slots of a hash table that may be looked at without extra charge.
const FREE_LOOKS: u64 = 8;

/// How to tell values apart.
#[derive(Clone, Copy)]
pub(super) struct Equality<'p> {
    pub(super) kind: BuiltinCollation,
    collation: &'p Collation,
}

impl<'p> Equality<'p> {
    /// `None` if values cannot be hashed.
    pub(super) fn new(collation: &'p Collation) -> Option<Self> {
        match collation {
            Collation::Builtin {
                kind,
                encoding: TextEncoding::Utf8,
            } => Some(Self {
                kind: *kind,
                collation,
            }),
            _ => None,
        }
    }

    pub(super) fn same(self, a: &SqlValue, b: &SqlValue) -> bool {
        match (a, b) {
            (SqlValue::Int(a), SqlValue::Int(b)) => a == b,
            (SqlValue::Text(a), SqlValue::Text(b)) if self.kind == BuiltinCollation::Binary => {
                a == b
            }
            _ => mem_compare(a, b, Some(self.collation)) == Ordering::Equal,
        }
    }
}

pub(super) fn mix(h: u64, w: u64) -> u64 {
    (h.rotate_left(5) ^ w).wrapping_mul(0x517c_c1b7_2722_0a95)
}

pub(super) fn finish(mut h: u64) -> u64 {
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^ (h >> 33)
}

fn hash_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    h = mix(h, bytes.len() as u64);
    let words = bytes.chunks_exact(8);
    let rest = words.remainder();
    for w in words {
        h = mix(h, u64::from_le_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]]));
    }
    mix(h, rest.iter().fold(0, |word, &b| word << 8 | u64::from(b)))
}

fn hash_lowercase(mut h: u64, bytes: &[u8]) -> u64 {
    h = mix(h, bytes.len() as u64);
    for part in bytes.chunks(8) {
        let word = part
            .iter()
            .fold(0, |word, b| word << 8 | u64::from(b.to_ascii_lowercase()));
        h = mix(h, word);
    }
    h
}

/// Like [`hash_value`] of a text.
pub(super) fn hash_text(h: u64, b: &[u8], kind: BuiltinCollation) -> u64 {
    let h = h ^ 2;
    match kind {
        BuiltinCollation::Binary => hash_bytes(h, b),
        BuiltinCollation::Nocase => {
            // Text comparison under NOCASE stops at a NUL byte, so nothing after one may count.
            let end = b.iter().position(|&x| x == 0).unwrap_or(b.len());
            hash_lowercase(h, &b[..end])
        }
        BuiltinCollation::Rtrim => {
            let end = b.iter().rposition(|&x| x != b' ').map_or(0, |p| p + 1);
            hash_bytes(h, &b[..end])
        }
    }
}

/// Add a value to the hash `h`, such that any two that are equal under the collation, as `1` and
/// `1.0` are, give the same.
pub(super) fn hash_value(h: u64, v: &SqlValue, kind: BuiltinCollation) -> u64 {
    match v {
        SqlValue::Null => mix(h ^ 4, 0),
        SqlValue::Int(i) => mix(h, *i as u64),
        SqlValue::Real(r) => match real_to_exact_i64(*r) {
            Some(i) => mix(h, i as u64),
            None => mix(h ^ 1, r.to_bits()),
        },
        SqlValue::Text(b) => hash_text(h, b, kind),
        SqlValue::Blob(b) => hash_bytes(h ^ 3, b),
    }
}

/// Finds keys, which are numbered from 0, by their hashes.
#[derive(Debug, Default)]
pub(super) struct KeyIndex {
    /// Numbers of keys, each at the first free place from where its hash points. The length is a
    /// power of two.
    slots: Vec<u32>,
    hashes: Vec<u64>,
}

impl KeyIndex {
    /// The key with this hash that is the `same`, and how many slots were looked at.
    pub(super) fn find(&self, hash: u64, same: impl Fn(usize) -> bool) -> (Option<usize>, u64) {
        let mut looked = 1;
        if self.slots.is_empty() {
            return (None, looked);
        }
        let mask = self.slots.len() - 1;
        let mut slot = hash as usize & mask;
        loop {
            let key = self.slots[slot];
            if key == NIL {
                return (None, looked);
            }
            let key = key as usize;
            if self.hashes[key] == hash && same(key) {
                return (Some(key), looked);
            }
            slot = (slot + 1) & mask;
            looked += 1;
        }
    }

    /// Add a key that is not there yet. Returns its number.
    pub(super) fn insert(&mut self, hash: u64) -> usize {
        let key = self.hashes.len();
        self.hashes.push(hash);
        if self.hashes.len() * 2 > self.slots.len() {
            let size = (self.slots.len() * 2).max(16);
            self.slots.clear();
            self.slots.resize(size, NIL);
            for key in 0..self.hashes.len() {
                self.place(key);
            }
        } else {
            self.place(key);
        }
        key
    }

    fn place(&mut self, key: usize) {
        let mask = self.slots.len() - 1;
        let mut slot = self.hashes[key] as usize & mask;
        while self.slots[slot] != NIL {
            slot = (slot + 1) & mask;
        }
        self.slots[slot] = key as u32;
    }
}

/// Keys can be made up to have hashes that are close to each other.
pub(super) fn charge_looks(options: &QueryOptions, looked: u64) -> SqlResult<()> {
    if looked > FREE_LOOKS {
        super::aggregate::charge_steps(options, looked - FREE_LOOKS)?;
    }
    Ok(())
}
