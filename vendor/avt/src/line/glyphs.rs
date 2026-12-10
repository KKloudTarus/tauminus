// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::cell::Cell;
use std::collections::{HashMap, hash_map::Entry};
use std::mem::size_of_val;

// A column lookup decodes at most one block. Sequential repaint decodes each
// cell once. Neither operation needs a permanent dense copy of the host row.
const BLOCK: usize = 64;

struct Template {
    cell: Cell,
    glyph_bits: u32,
}

pub(super) struct GlyphSpan {
    templates: Box<[Template]>,
    offsets: Box<[usize]>,
    words: Box<[u32]>,
    len: usize,
    template_bits: u32,
}

impl GlyphSpan {
    pub(super) fn pack(cells: &[Cell]) -> Option<Self> {
        // Group by every part of the cell except the base scalar, so explicit
        // spaces, empty cells, wide tails, pens and combining marks survive.
        let mut by_style = HashMap::new();
        let mut ranges: Vec<(Cell, u32, u32, usize)> = Vec::new();
        let mut styles = Vec::with_capacity(cells.len());
        for &cell in cells {
            let glyph = u32::from(cell.glyph());
            let style = cell.with_glyph('\0');
            let index = match by_style.entry(style) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    let index = u16::try_from(ranges.len()).ok()?;
                    ranges.push((style, glyph, glyph, 0));
                    *entry.insert(index)
                }
            };
            let (_, low, high, count) = &mut ranges[usize::from(index)];
            *low = (*low).min(glyph);
            *high = (*high).max(glyph);
            *count += 1;
            styles.push(index);
        }
        let template_bits = u32::BITS
            - u32::try_from(ranges.len().checked_sub(1)?)
                .ok()?
                .leading_zeros();
        let mut total = cells.len().checked_mul(template_bits as usize)?;
        let mut templates = Vec::with_capacity(ranges.len());
        for (style, low, high, count) in ranges {
            let glyph_bits = u32::BITS - (high - low).leading_zeros();
            total = total.checked_add(count.checked_mul(glyph_bits as usize)?)?;
            templates.push(Template {
                cell: style.with_glyph(char::from_u32(low)?),
                glyph_bits,
            });
        }
        // The sentinel permits one word-crossing read or write at the end.
        let words = total.div_ceil(32) + 1;
        let blocks = cells.len().div_ceil(BLOCK);
        let bytes = size_of::<Self>()
            + words * size_of::<u32>()
            + blocks * size_of::<usize>()
            + size_of_val(templates.as_slice());
        if bytes >= size_of_val(cells) {
            return None;
        }
        let mut words = vec![0; words];
        let mut offsets = Vec::with_capacity(blocks);
        let mut pos = 0;
        for (i, (&cell, index)) in cells.iter().zip(styles).enumerate() {
            if i % BLOCK == 0 {
                offsets.push(pos);
            }
            let template = &templates[usize::from(index)];
            put(&mut words, &mut pos, u32::from(index), template_bits);
            let delta = u32::from(cell.glyph()) - u32::from(template.cell.glyph());
            put(&mut words, &mut pos, delta, template.glyph_bits);
        }
        Some(Self {
            templates: templates.into_boxed_slice(),
            offsets: offsets.into_boxed_slice(),
            words: words.into_boxed_slice(),
            len: cells.len(),
            template_bits,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn bytes(&self) -> usize {
        size_of::<Self>()
            + size_of_val(&*self.templates)
            + size_of_val(&*self.offsets)
            + size_of_val(&*self.words)
    }

    pub(super) fn get(&self, index: usize) -> Option<Cell> {
        if index >= self.len {
            return None;
        }
        let mut pos = self.offsets[index / BLOCK];
        for _ in 0..index % BLOCK {
            let template =
                &self.templates[take(&self.words, &mut pos, self.template_bits) as usize];
            pos += template.glyph_bits as usize;
        }
        Some(self.next(&mut pos))
    }

    pub(super) fn restore(&self, target: &mut [Cell]) {
        let mut pos = 0;
        for cell in &mut target[..self.len] {
            *cell = self.next(&mut pos);
        }
    }

    fn next(&self, pos: &mut usize) -> Cell {
        let template = &self.templates[take(&self.words, pos, self.template_bits) as usize];
        let scalar = u32::from(template.cell.glyph()) + take(&self.words, pos, template.glyph_bits);
        template
            .cell
            .with_glyph(char::from_u32(scalar).expect("stored Unicode scalar"))
    }
}

fn put(words: &mut [u32], pos: &mut usize, value: u32, width: u32) {
    if width != 0 {
        let word = *pos / 32;
        let shifted = u64::from(value) << (*pos % 32);
        words[word] |= shifted as u32;
        words[word + 1] |= (shifted >> 32) as u32;
        *pos += width as usize;
    }
}

fn take(words: &[u32], pos: &mut usize, width: u32) -> u32 {
    if width == 0 {
        return 0;
    }
    let word = *pos / 32;
    let pair = u64::from(words[word]) | (u64::from(words[word + 1]) << 32);
    let value = (pair >> (*pos % 32)) as u32 & ((1 << width) - 1);
    *pos += width as usize;
    value
}
