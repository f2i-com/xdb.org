//! Finds what is kept for a page by its number.

/// How many page numbers there are in a [`Part`].
const PART: usize = 256;

/// Where the pages of a run of page numbers are.
#[derive(Debug)]
struct Part {
    /// How many of them there are.
    used: u32,
    /// For each page number its slot plus one, or 0.
    slots: [u32; PART],
}

/// A map from page numbers. They start from 1 and have no large gaps, as a rule.
#[derive(Debug)]
pub(super) struct PageTable<T> {
    /// The page number and what is kept for it.
    entries: Vec<(u32, T)>,
    parts: Vec<Option<Box<Part>>>,
}

impl<T> PageTable<T> {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            parts: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.parts.clear();
    }

    #[inline]
    fn slot(&self, pgno: u32) -> Option<usize> {
        let part = self.parts.get(pgno as usize / PART)?.as_ref()?;
        (part.slots[pgno as usize % PART] as usize).checked_sub(1)
    }

    #[inline]
    pub fn get(&self, pgno: u32) -> Option<&T> {
        let slot = self.slot(pgno)?;
        Some(&self.entries[slot].1)
    }

    #[inline]
    pub fn get_mut(&mut self, pgno: u32) -> Option<&mut T> {
        let slot = self.slot(pgno)?;
        Some(&mut self.entries[slot].1)
    }

    /// Add a page, or replace what is kept for it.
    pub fn insert(&mut self, pgno: u32, value: T) {
        if let Some(old) = self.get_mut(pgno) {
            *old = value;
            return;
        }
        self.entries.push((pgno, value));
        self.remember(pgno, self.entries.len() - 1);
    }

    /// Note that a page is in `slot`.
    fn remember(&mut self, pgno: u32, slot: usize) {
        let i = pgno as usize / PART;
        if i >= self.parts.len() {
            self.parts.resize_with(i + 1, || None);
        }
        let part = self.parts[i].get_or_insert_with(|| {
            Box::new(Part {
                used: 0,
                slots: [0; PART],
            })
        });
        part.used += 1;
        part.slots[pgno as usize % PART] = slot as u32 + 1;
    }

    /// Note that a page is no longer there.
    fn forget(&mut self, pgno: u32) {
        let part = &mut self.parts[pgno as usize / PART];
        if let Some(some) = part {
            some.used -= 1;
            some.slots[pgno as usize % PART] = 0;
            if some.used == 0 {
                *part = None;
            }
        }
    }

    /// Remove the page `old` and add the page `new`, which is not there. Returns what was kept for
    /// the old one.
    pub fn replace(&mut self, old: u32, new: u32, value: T) -> Option<T> {
        let Some(slot) = self.slot(old) else {
            self.insert(new, value);
            return None;
        };
        let before = std::mem::replace(&mut self.entries[slot], (new, value));
        let (old_part, new_part) = (old as usize / PART, new as usize / PART);
        match self.parts.get_mut(old_part) {
            Some(Some(part)) if old_part == new_part => {
                part.slots[old as usize % PART] = 0;
                part.slots[new as usize % PART] = slot as u32 + 1;
            }
            _ => {
                self.forget(old);
                self.remember(new, slot);
            }
        }
        Some(before.1)
    }

    /// Any of the pages.
    pub fn any_page(&self) -> Option<u32> {
        self.entries.first().map(|(pgno, _)| *pgno)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn finds_what_a_map_finds() {
        let mut table = PageTable::new();
        let mut map = HashMap::new();
        let mut n = 7_u32;
        for i in 0..20_000 {
            n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let pgno = (n >> 8) % 3000 + 1;
            match n >> 29 {
                0..=3 => {
                    table.insert(pgno, i);
                    map.insert(pgno, i);
                }
                _ => {
                    let old = (n >> 5) % 3000 + 1;
                    if map.contains_key(&old) && !map.contains_key(&pgno) {
                        assert_eq!(table.replace(old, pgno, i), map.remove(&old));
                        map.insert(pgno, i);
                    }
                }
            }
            let other = (n >> 12) % 3000 + 1;
            assert_eq!(table.get(other), map.get(&other));
            assert_eq!(table.get_mut(pgno), map.get_mut(&pgno));
            assert_eq!(table.len(), map.len());
        }
        assert!(table.any_page().is_some_and(|pgno| map.contains_key(&pgno)));
        let used = table.parts.iter().flatten().map(|part| part.used as usize);
        assert_eq!(used.sum::<usize>(), map.len());
        table.clear();
        assert_eq!((table.len(), table.any_page()), (0, None));
        assert!((1..=3000).all(|pgno| table.get(pgno).is_none()));
        table.insert(5, 1);
        assert_eq!(table.get(5), Some(&1));
    }
}
