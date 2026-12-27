//! The input of a target as a script: what happens, step by step, with a few
//! numbers and some bytes for each.
// Not every target asks for everything.
#![allow(dead_code)]

pub struct Script<'a>(pub &'a [u8]);

impl<'a> Script<'a> {
    /// `None` at the end of the script.
    pub fn step(&mut self) -> Option<u8> {
        let (first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(*first)
    }

    pub fn byte(&mut self) -> u8 {
        self.step().unwrap_or_default()
    }

    /// Up to 65,535, small as often as large.
    pub fn number(&mut self) -> usize {
        let byte = usize::from(self.byte());
        match byte.checked_sub(192) {
            Some(more) => more << 10 | usize::from(self.byte()) << 2,
            None => byte,
        }
    }

    /// One of `all`.
    pub fn pick<'b, T>(&mut self, all: &'b [T]) -> Option<&'b T> {
        let n = usize::from(self.byte()).checked_rem(all.len())?;
        all.get(n)
    }

    /// As many bytes as a number says, or what is left.
    pub fn bytes(&mut self) -> &'a [u8] {
        let len = self.number().min(self.0.len());
        let (bytes, rest) = self.0.split_at(len);
        self.0 = rest;
        bytes
    }
}
