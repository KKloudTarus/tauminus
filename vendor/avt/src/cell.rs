use crate::pen::Pen;

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct Cell(char, Occupancy, Pen, [char; 8]);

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
        Cell(ch, occupancy, pen, ['\0'; 8])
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
        std::iter::once(self.char()).chain(self.3.iter().copied().take_while(|&ch| ch != '\0'))
    }

    pub(crate) fn combine(&mut self, ch: char) -> bool {
        if let Some(slot) = self.3.iter_mut().find(|slot| **slot == '\0') {
            *slot = ch;
            true
        } else {
            false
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
