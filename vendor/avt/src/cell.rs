use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use crate::pen::Pen;

/// Combining scalars stored in the cell itself.
const INLINE_MARKS: usize = 8;

/// The most combining scalars one cell keeps, inline and in overflow
/// together. A further mark is dropped and the checkpoint is declined.
pub const MAX_COMBINING_MARKS: usize = 32;

/// Overflow marks shared by every terminal in the process. Each node holds one
/// mark and its predecessor, so a cluster that grows by one mark adds one node
/// and equal clusters share their nodes. The store is never emptied, because
/// copies of a cell can outlive its terminal, so this fixed count bounds it.
const MAX_OVERFLOW_NODES: usize = 4096;

/// A full cell's last slot refers to an overflow node with a scalar from this
/// range. Plane 15 private use scalars have width 1, so `is_combining` never
/// accepts one and no printed mark is mistaken for a reference.
const OVERFLOW_BASE: u32 = 0xF_0000;

#[derive(Clone, Copy)]
struct Node {
    parent: Option<u16>,
    mark: char,
    /// The marks in this node's chain, itself included.
    depth: u16,
}

#[derive(Default)]
struct Overflow {
    nodes: Vec<Node>,
    index: HashMap<(Option<u16>, char), u16>,
}

impl Overflow {
    fn lock() -> MutexGuard<'static, Self> {
        static STORE: OnceLock<Mutex<Overflow>> = OnceLock::new();
        STORE
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The node for `mark` after `parent`, added if there is room.
    fn intern(&mut self, parent: Option<u16>, mark: char) -> Option<u16> {
        if let Some(&id) = self.index.get(&(parent, mark)) {
            return Some(id);
        }
        if self.nodes.len() >= MAX_OVERFLOW_NODES {
            return None;
        }
        let depth = parent.map_or(1, |parent| self.nodes[usize::from(parent)].depth + 1);
        let id = u16::try_from(self.nodes.len()).ok()?;
        self.nodes.push(Node {
            parent,
            mark,
            depth,
        });
        self.index.insert((parent, mark), id);
        Some(id)
    }

    fn depth(&self, id: u16) -> usize {
        usize::from(self.nodes[usize::from(id)].depth)
    }

    /// The marks of the chain ending at `id`, in the order they were printed.
    fn marks(&self, id: u16) -> Vec<char> {
        let mut marks = Vec::with_capacity(self.depth(id));
        let mut next = Some(id);
        while let Some(id) = next {
            let node = self.nodes[usize::from(id)];
            marks.push(node.mark);
            next = node.parent;
        }
        marks.reverse();
        marks
    }
}

fn reference(id: u16) -> char {
    char::from_u32(OVERFLOW_BASE + u32::from(id)).expect("plane 15 holds every node id")
}

fn referenced(slot: char) -> Option<u16> {
    let id = u32::from(slot).checked_sub(OVERFLOW_BASE)?;
    u16::try_from(id)
        .ok()
        .filter(|&id| usize::from(id) < MAX_OVERFLOW_NODES)
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct Cell(char, Occupancy, Pen, [char; INLINE_MARKS]);

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Occupancy {
    Single,
    WideHead,
    WideTail,
}

impl Occupancy {
    pub(crate) fn width(&self) -> u8 {
        match self {
            Occupancy::Single => 1,
            Occupancy::WideHead => 2,
            Occupancy::WideTail => 0,
        }
    }
}

impl Cell {
    pub(crate) fn new(ch: char, occupancy: Occupancy, pen: Pen) -> Self {
        Cell(ch, occupancy, pen, ['\0'; INLINE_MARKS])
    }

    pub(crate) fn blank(pen: Pen) -> Self {
        Self::new('\0', Occupancy::Single, pen)
    }

    pub(crate) fn is_default(&self) -> bool {
        self.0 == '\0' && self.3[0] == '\0' && self.1 == Occupancy::Single && self.2.is_default()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0 == '\0' && self.3[0] == '\0'
    }

    pub(crate) fn glyph(&self) -> char {
        self.0
    }

    pub(crate) fn with_glyph(mut self, glyph: char) -> Self {
        self.0 = glyph;
        self
    }

    pub fn char(&self) -> char {
        if self.0 == '\0' { ' ' } else { self.0 }
    }

    pub fn chars(&self) -> impl Iterator<Item = char> + '_ {
        // A reference in the last slot stands for that slot's mark and every
        // mark printed after it.
        let (inline, overflow) = match referenced(self.3[INLINE_MARKS - 1]) {
            Some(id) => (INLINE_MARKS - 1, Overflow::lock().marks(id)),
            None => (INLINE_MARKS, Vec::new()),
        };
        std::iter::once(self.char())
            .chain(
                self.3
                    .iter()
                    .copied()
                    .take(inline)
                    .take_while(|&ch| ch != '\0'),
            )
            .chain(overflow)
    }

    /// Adds a combining mark. Returns false when the cluster already holds
    /// `MAX_COMBINING_MARKS` or the overflow store is full; the mark is dropped.
    pub(crate) fn combine(&mut self, ch: char) -> bool {
        if let Some(slot) = self.3.iter_mut().find(|slot| **slot == '\0') {
            *slot = ch;
            return true;
        }
        let last = self.3[INLINE_MARKS - 1];
        let mut store = Overflow::lock();
        let parent = match referenced(last) {
            Some(id) => id,
            None => match store.intern(None, last) {
                Some(id) => id,
                None => return false,
            },
        };
        if INLINE_MARKS - 1 + store.depth(parent) >= MAX_COMBINING_MARKS {
            return false;
        }
        match store.intern(Some(parent), ch) {
            Some(id) => {
                self.3[INLINE_MARKS - 1] = reference(id);
                true
            }
            None => false,
        }
    }

    pub(crate) fn occupancy(&self) -> Occupancy {
        self.1
    }

    pub fn width(&self) -> u8 {
        self.1.width()
    }

    pub fn pen(&self) -> &Pen {
        &self.2
    }

    pub(crate) fn set(&mut self, ch: char, occupancy: Occupancy, pen: Pen) {
        *self = Self::new(ch, occupancy, pen);
    }
}

impl Default for Cell {
    fn default() -> Self {
        Self::blank(Pen::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_references_are_never_combining_marks() {
        for id in 0..MAX_OVERFLOW_NODES {
            let id = u16::try_from(id).unwrap();
            let slot = reference(id);
            assert!(!crate::is_combining(slot), "{slot:?}");
            assert_eq!(referenced(slot), Some(id));
        }
        assert_eq!(referenced('\u{301}'), None);
        assert_eq!(referenced('\0'), None);
    }

    #[test]
    fn a_cell_keeps_every_mark_up_to_the_limit_and_equal_clusters_compare_equal() {
        let marks: Vec<char> = (0..MAX_COMBINING_MARKS)
            .map(|i| char::from_u32(0x300 + u32::try_from(i % 16).unwrap()).unwrap())
            .collect();
        let mut first = Cell::new('x', Occupancy::Single, Pen::default());
        let mut second = first;
        for &mark in &marks {
            assert!(first.combine(mark));
            assert!(second.combine(mark));
        }
        assert_eq!(first, second);
        let expected: Vec<char> = std::iter::once('x').chain(marks.iter().copied()).collect();
        assert_eq!(first.chars().collect::<Vec<_>>(), expected);
        assert!(!first.combine('\u{301}'));
        assert_eq!(first.chars().collect::<Vec<_>>(), expected);
        // Eight marks still fit inline, without a reference.
        let mut inline = Cell::new('y', Occupancy::Single, Pen::default());
        for &mark in &marks[..INLINE_MARKS] {
            assert!(inline.combine(mark));
        }
        assert_eq!(referenced(inline.3[INLINE_MARKS - 1]), None);
        assert_eq!(inline.chars().count(), 1 + INLINE_MARKS);
    }
}
