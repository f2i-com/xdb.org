//! The list of joined rows, which may become longer than there is memory for.

use super::{MemoryGuard, SqlError, SqlResult};

/// How many more row numbers to count at a time once there are many.
const BLOCK: usize = 16 * 1024;

/// The number of a row of each table, for every joined row.
///
/// A join of three tables with a thousand rows each has a billion rows if no condition connects
/// them, so the list is counted as it grows and not when it is complete.
pub(super) struct TupleList<'m> {
    list: Vec<u32>,
    /// How long the list may be before more has to be counted and allocated.
    room: usize,
    mem: MemoryGuard<'m>,
}

impl<'m> TupleList<'m> {
    /// An empty list that is likely to get about as long as `expected`.
    pub(super) fn new(mem: MemoryGuard<'m>, expected: usize) -> SqlResult<Self> {
        let mut list = Vec::new();
        list.try_reserve_exact(expected).map_err(|_| too_long())?;
        Ok(Self { list, room: 0, mem })
    }

    pub(super) fn len(&self) -> usize {
        self.list.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub(super) fn as_slice(&self) -> &[u32] {
        &self.list
    }

    /// The list alone, which does not count any longer.
    pub(super) fn into_vec(self) -> Vec<u32> {
        self.list
    }

    /// Append the row numbers of one or more joined rows.
    #[inline]
    pub(super) fn push(&mut self, tuples: &[u32]) -> SqlResult<()> {
        if self.list.len() + tuples.len() > self.room {
            self.make_room(tuples.len())?;
        }
        self.list.extend_from_slice(tuples);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn make_room(&mut self, needed: usize) -> SqlResult<()> {
        // Little at first: most joins find few rows.
        let more = self.room.clamp(64, BLOCK).max(needed);
        self.mem.reserve(more as u64 * 4)?;
        self.room += more;
        self.list.try_reserve(more).map_err(|_| too_long())
    }

    /// Shorten the list, and count only what is left.
    pub(super) fn truncate(&mut self, len: usize) {
        self.list.truncate(len);
        let len = self.list.len();
        if self.room > len {
            self.mem.release((self.room - len) as u64 * 4);
            self.room = len;
        }
    }

    /// Keep the joined rows of `n` tables for which `keep` is true.
    pub(super) fn retain(
        &mut self,
        n: usize,
        mut keep: impl FnMut(&[u32]) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        let mut kept = 0;
        for at in (0..self.list.len()).step_by(n) {
            if keep(&self.list[at..at + n])? {
                if kept != at {
                    self.list.copy_within(at..at + n, kept);
                }
                kept += n;
            }
        }
        self.truncate(kept);
        Ok(())
    }

    /// Sort the joined rows of `n` tables, leaving equal ones in their order.
    pub(super) fn sort_by(
        &mut self,
        n: usize,
        compare: impl Fn(&[u32], &[u32]) -> std::cmp::Ordering,
    ) {
        let list = &mut self.list;
        let mut from: Vec<usize> = (0..list.len() / n).collect();
        from.sort_unstable_by(|&a, &b| {
            compare(&list[a * n..][..n], &list[b * n..][..n]).then(a.cmp(&b))
        });
        // Row `i` is to be the one at `from[i]`. Follow each circle of moves, so that no second
        // list is necessary.
        let mut first = vec![0; n];
        for start in 0..from.len() {
            if from[start] == start {
                continue;
            }
            first.copy_from_slice(&list[start * n..][..n]);
            let mut to = start;
            loop {
                let next = std::mem::replace(&mut from[to], to);
                if next == start {
                    break;
                }
                list.copy_within(next * n..(next + 1) * n, to * n);
                to = next;
            }
            list[to * n..][..n].copy_from_slice(&first);
        }
    }
}

fn too_long() -> SqlError {
    SqlError::runtime("out of memory")
}

#[cfg(test)]
mod tests {
    use super::*;
    use xdb_core::{BudgetMeter, LimitKind, ResourceLimits};

    fn meter(bytes: u64) -> BudgetMeter {
        BudgetMeter::new(ResourceLimits {
            max_memory_bytes: Some(bytes),
            ..ResourceLimits::UNLIMITED
        })
    }

    #[test]
    fn counts_while_it_grows() {
        let meter = meter(1 << 20);
        let mut list = TupleList::new(MemoryGuard::new(Some(&meter)), 0).unwrap();
        let mut rows = 0u32;
        let error = loop {
            if let Err(e) = list.push(&[rows, rows, rows]) {
                break e;
            }
            rows += 1;
        };
        assert!(matches!(&error, SqlError::ResourceLimit(e) if e.kind == LimitKind::Memory));
        assert!((80_000..=87_382).contains(&rows), "{rows} rows");
        assert_eq!(list.len(), rows as usize * 3);
        drop(list);
        assert_eq!(meter.memory_bytes(), 0);
    }

    #[test]
    fn counts_what_is_left() {
        let meter = meter(1 << 20);
        let mut list = TupleList::new(MemoryGuard::new(Some(&meter)), 10).unwrap();
        for i in 0..1000 {
            list.push(&[i, i + 1]).unwrap();
        }
        assert!(meter.memory_bytes() >= 8000);
        list.retain(2, |t| Ok(t[0] % 3 == 0)).unwrap();
        assert_eq!(list.len(), 668);
        assert_eq!(list.as_slice()[..6], [0, 1, 3, 4, 6, 7]);
        assert_eq!(meter.memory_bytes(), 668 * 4);
        list.truncate(1000);
        list.push(&[7, 8]).unwrap();
        list.truncate(2);
        assert_eq!(list.as_slice(), [0, 1]);
        assert_eq!(meter.memory_bytes(), 8);
        assert_eq!(list.into_vec(), [0, 1]);
        assert_eq!(meter.memory_bytes(), 0);
    }

    #[test]
    fn sorts_in_place() {
        // The same as sorting a list of slices, for many lengths and orders.
        let mut seed = 7u32;
        let mut next = |below: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % below
        };
        for n in 1..5 {
            for rows in [0, 1, 2, 3, 10, 257] {
                let mut list = TupleList::new(MemoryGuard::new(None), 0).unwrap();
                for _ in 0..rows * n {
                    list.push(&[next(9)]).unwrap();
                }
                let before = list.as_slice().to_vec();
                let mut slices: Vec<&[u32]> = before.chunks_exact(n).collect();
                slices.sort();
                list.sort_by(n, |a, b| a.cmp(b));
                assert_eq!(list.as_slice(), slices.concat());

                let mut slices: Vec<&[u32]> = before.chunks_exact(n).collect();
                slices.sort_by_key(|t| std::cmp::Reverse(t[n - 1]));
                let mut list = TupleList::new(MemoryGuard::new(None), 0).unwrap();
                list.push(&before).unwrap();
                list.sort_by(n, |a, b| b[n - 1].cmp(&a[n - 1]));
                assert_eq!(list.as_slice(), slices.concat());
            }
        }
    }
}
