//! One streaming VT100 parser per terminal session. Snapshot only when a
//! consumer needs the viewport; processing PTY bytes does not create frames.

mod control;
mod links;
mod snapshot;

use std::{io, num::NonZeroU16};

use vt100::Parser;

use self::{
    control::InputBoundary,
    links::{Osc8Tracker, has_adjacent_wrap},
};

const MAX_CELLS: u32 = 16 * 1024;

pub struct TerminalViewport {
    parser: Parser<Osc8Tracker>,
    input: InputBoundary,
    utf8: Vec<u8>,
}

impl TerminalViewport {
    /// Construct a ticket-local screen (no scrollback). Limits total grid
    /// cells to keep allocations and encoded snapshots bounded.
    pub fn new(rows: u16, cols: u16) -> io::Result<Self> {
        let (rows, cols) = dimensions(rows, cols)?;
        Ok(Self {
            parser: Parser::new_with_callbacks(rows, cols, 0, Osc8Tracker::new(rows.get())),
            input: InputBoundary::Text,
            utf8: Vec::new(),
        })
    }

    /// Accept raw bytes, including incomplete UTF-8 and control sequences.
    pub fn feed(&mut self, mut bytes: &[u8]) {
        while let Some(&first) = bytes.first() {
            if self.input == InputBoundary::Text && first >= b' ' {
                let end = bytes
                    .iter()
                    .position(|&byte| byte < b' ')
                    .unwrap_or(bytes.len());
                self.feed_text(&bytes[..end]);
                bytes = &bytes[end..];
            } else {
                self.feed_control(first);
                bytes = &bytes[1..];
            }
        }
        let (screen, tracker) = self.parser.screen_and_callbacks_mut();
        tracker.prune(screen);
    }

    fn feed_text(&mut self, mut bytes: &[u8]) {
        while let Some((&byte, rest)) = bytes.split_first() {
            let count = self.ascii_chunk(bytes);
            if count != 0 {
                self.parser.process(&bytes[..count]);
                bytes = &bytes[count..];
                continue;
            }
            bytes = rest;

            // Observe complete glyphs while leaving decoding and rendering to vt100.
            if byte.is_ascii() || byte >= 0xc0 {
                self.utf8.clear();
            }
            self.utf8.push(byte);
            match std::str::from_utf8(&self.utf8) {
                Ok(glyph) => process_glyph(&mut self.parser, &[byte], Some(glyph)),
                Err(error) => {
                    self.parser.process(&[byte]);
                    if error.error_len().is_none() {
                        continue;
                    }
                }
            }
            self.utf8.clear();
        }
    }

    fn ascii_chunk(&self, bytes: &[u8]) -> usize {
        let screen = self.parser.screen();
        if !self.utf8.is_empty() || self.parser.callbacks().tracks_writes(screen) {
            return 0;
        }
        // Stop before wrapping or overwriting a potentially wrapped token with a space.
        let (row, col) = screen.cursor_position();
        let remaining = screen.size().1.get().saturating_sub(col);
        let observes_space = has_adjacent_wrap(screen, row);
        bytes
            .iter()
            .take(usize::from(remaining))
            .take_while(|&&byte| (b' '..=b'~').contains(&byte) && !(observes_space && byte == b' '))
            .count()
    }

    fn repeat_glyphs(&mut self, count: u16) {
        // Cancel the original CSI and let vt100 repeat one glyph at a time so
        // the tracker observes the actual destination, including any scroll.
        self.parser.process(b"\x18");
        for _ in 0..count {
            process_glyph(&mut self.parser, b"\x1b[b", None);
        }
    }

    /// Validate a size before changing another component that shares this grid.
    pub fn validate_size(rows: u16, cols: u16) -> io::Result<()> {
        dimensions(rows, cols).map(|_| ())
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> io::Result<()> {
        let (rows, cols) = dimensions(rows, cols)?;
        let previous = self.parser.screen().size();
        if previous != (rows, cols) {
            let (screen, tracker) = self.parser.screen_and_callbacks_mut();
            tracker.prepare_resize(screen, (rows, cols));
            self.parser.set_size(rows, cols);
            let (screen, tracker) = self.parser.screen_and_callbacks_mut();
            tracker.resize(screen, previous.0);
        }
        Ok(())
    }

    /// Plain text from the last nonblank visible row, independent of ANSI styling.
    pub fn last_nonblank_row(&self) -> Option<String> {
        self.last_nonblank_row_with_index().map(|(_, text)| text)
    }

    /// Physical row index and text, for distinguishing new output from an unchanged prompt.
    pub fn last_nonblank_row_with_index(&self) -> Option<(usize, String)> {
        let screen = self.parser.screen();
        screen
            .rows(0, screen.size().1.get())
            .enumerate()
            .filter(|(_, text)| !text.trim().is_empty())
            .last()
    }
}

fn process_glyph(parser: &mut Parser<Osc8Tracker>, bytes: &[u8], glyph: Option<&str>) {
    let (screen, tracker) = parser.screen_and_callbacks_mut();
    let origin = tracker.prepare_glyph(screen, glyph);
    parser.process(bytes);
    let (screen, tracker) = parser.screen_and_callbacks_mut();
    tracker.record_glyph(screen, glyph, origin);
}

fn dimensions(rows: u16, cols: u16) -> io::Result<(NonZeroU16, NonZeroU16)> {
    match (NonZeroU16::new(rows), NonZeroU16::new(cols)) {
        (Some(rows), Some(cols)) if u32::from(rows.get()) * u32::from(cols.get()) <= MAX_CELLS => {
            Ok((rows, cols))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "viewport requires nonzero dimensions and at most 16384 cells",
        )),
    }
}
