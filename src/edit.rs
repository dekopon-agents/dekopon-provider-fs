use std::fmt;

/// The most lines an edit names.
const LINES: usize = 10;

/// How often a text is in a file, and the first lines it starts on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Places {
    count: u64,
    lines: Vec<u64>,
    more: bool,
}

impl Places {
    pub(crate) const fn count(&self) -> u64 {
        self.count
    }

    fn add(&mut self, line: u64) {
        self.count += 1;
        if self.lines.last() == Some(&line) {
            return;
        }
        if self.lines.len() < LINES {
            self.lines.push(line);
        } else {
            self.more = true;
        }
    }
}

impl fmt::Display for Places {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.lines.len() == 1 {
            "at line "
        } else {
            "at lines "
        })?;
        for (index, line) in self.lines.iter().enumerate() {
            let gap = if index == 0 { "" } else { ", " };
            write!(f, "{gap}{line}")?;
        }
        if self.more {
            f.write_str(" and more")?;
        }
        Ok(())
    }
}

/// A text to find, searched as Knuth, Morris and Pratt do: one pass, places that overlap included.
pub(crate) struct Needle<'a> {
    text: &'a [u8],
    /// For each byte, how much of the text's start also ends there.
    borders: Vec<usize>,
}

impl<'a> Needle<'a> {
    /// `text` is not empty, as `Replacement` holds.
    pub(crate) fn new(text: &'a [u8]) -> Self {
        let mut needle = Self {
            text,
            borders: vec![0; text.len()],
        };
        let mut matched = 0;
        for (at, byte) in text.iter().enumerate().skip(1) {
            matched = needle.step(matched, *byte);
            needle.borders[at] = matched;
        }
        needle
    }

    pub(crate) const fn len(&self) -> u64 {
        self.text.len() as u64
    }

    pub(crate) fn spans_lines(&self) -> bool {
        self.text.contains(&b'\n')
    }

    /// How much of the text is matched after `byte`, when `matched` of it was before.
    fn step(&self, mut matched: usize, byte: u8) -> usize {
        while matched > 0 && self.text[matched] != byte {
            matched = self.borders[matched - 1];
        }
        matched + usize::from(self.text[matched] == byte)
    }

    /// Where the text ends in `file`, each time. `apart` leaves out a place that overlaps the one
    /// taken before it.
    fn ends(&self, file: &[u8], apart: bool) -> impl Iterator<Item = usize> {
        let mut matched = 0;
        file.iter().enumerate().filter_map(move |(at, byte)| {
            matched = self.step(matched, *byte);
            if matched < self.text.len() {
                return None;
            }
            matched = if apart { 0 } else { self.borders[matched - 1] };
            Some(at + 1)
        })
    }

    pub(crate) fn places(&self, file: &[u8], apart: bool) -> Places {
        let mut places = Places {
            count: 0,
            lines: Vec::new(),
            more: false,
        };
        let (mut line, mut at) = (1, 0);
        for end in self.ends(file, apart) {
            let start = end - self.text.len();
            line += file[at..start]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count() as u64;
            at = start;
            places.add(line);
        }
        places
    }

    /// `file` with `new` at every place, left to right.
    pub(crate) fn replaced(&self, file: &[u8], new: &[u8]) -> Vec<u8> {
        let places = self.ends(file, true).count();
        let mut out =
            Vec::with_capacity(file.len() - places * self.text.len() + places * new.len());
        let mut kept = 0;
        for end in self.ends(file, true) {
            out.extend_from_slice(&file[kept..end - self.text.len()]);
            out.extend_from_slice(new);
            kept = end;
        }
        out.extend_from_slice(&file[kept..]);
        out
    }
}
