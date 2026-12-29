use std::ops::Range;

use vt100::Screen;

use super::{
    TerminalViewport,
    links::{ColumnEdit, Osc8Tracker, ResizeLayout, RowEdit, RowMotion},
};

impl TerminalViewport {
    pub(super) fn feed_control(&mut self, byte: u8) {
        let previous = self.advance_control(byte);
        if let InputBoundary::Csi(prefix) = previous
            && byte == b'b'
            && prefix.is_plain()
        {
            self.repeat_glyphs(prefix.count());
            return;
        }

        let screen = self.parser.screen();
        let alt = screen.alternate_screen();
        let margin = self.parser.callbacks().margin(alt, screen.size().0.get());
        let edit = GridEdit::capture(screen, previous, byte, margin);
        let transition = ScreenTransition::capture(screen, previous, byte);
        self.parser
            .callbacks_mut()
            .begin_control(previous, self.input, byte);
        self.parser.process(&[byte]);

        let (screen, tracker) = self.parser.screen_and_callbacks_mut();
        transition.apply(screen, tracker);
        tracker.finish_control(screen, previous, byte);
        if tracker.handled_control() {
            edit.apply(screen, tracker);
        }
    }

    fn advance_control(&mut self, byte: u8) -> InputBoundary {
        self.utf8.clear();
        let previous = self.input;
        self.input = previous.advance(byte);
        match (previous, byte) {
            (InputBoundary::Csi(mut prefix), 0x40..=0x7e) => {
                prefix.finish_parameter();
                InputBoundary::Csi(prefix)
            }
            _ => previous,
        }
    }
}

/// Keep cursor controls out of the printable spans tracked beside vt100. The
/// parser still interprets all sequences, including those divided across feeds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InputBoundary {
    Text,
    Escape,
    EscapeIntermediate,
    Csi(CsiPrefix),
    Osc,
    OscEnd,
    DcsHeader(DcsPrefix),
    DcsPayload,
    ControlString,
}

impl InputBoundary {
    fn advance(self, byte: u8) -> Self {
        use InputBoundary::*;
        match (self, byte) {
            (Osc, 0x1b) => OscEnd,
            (_, 0x1b) => Escape,
            (_, 0x18 | 0x1a) | (Osc, 7) | (DcsPayload, 0x9c) => Text,
            (Escape | OscEnd, b'[') => Csi(CsiPrefix::default()),
            (Escape | OscEnd, b']') => Osc,
            (Escape | OscEnd, b'P') => DcsHeader(DcsPrefix::Entry),
            (Escape | OscEnd, b'X' | b'^' | b'_') => ControlString,
            (Escape | OscEnd, 0x20..=0x2f) => EscapeIntermediate,
            (Escape | OscEnd | EscapeIntermediate, 0x30..=0x7e) | (Csi(_), 0x40..=0x7e) => Text,
            (DcsHeader(prefix), _) => prefix.advance(byte),
            (Csi(mut prefix), 0x20..=0x3f) => {
                prefix.push(byte);
                Csi(prefix)
            }
            _ => self,
        }
    }
}

// vte 0.15 only recognizes raw C1 ST in a hooked DCS payload. Ignored DCS
// headers and SOS/PM/APC strings resume on ESC, CAN or SUB instead.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DcsPrefix {
    Entry,
    Parameters,
    Intermediates,
}

impl DcsPrefix {
    fn advance(self, byte: u8) -> InputBoundary {
        use InputBoundary::{ControlString, DcsHeader, DcsPayload};
        match (self, byte) {
            (Self::Intermediates, 0x30..=0x3f) | (Self::Parameters, 0x3c..=0x3f) => ControlString,
            (_, 0x20..=0x2f) => DcsHeader(Self::Intermediates),
            (_, 0x30..=0x3f) => DcsHeader(Self::Parameters),
            (_, 0x40..=0x7e) => DcsPayload,
            _ => DcsHeader(self),
        }
    }
}

// Retain only the parameters needed to mirror vt100's grid mutations.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct CsiPrefix {
    values: [u16; 2],
    index: usize,
    parameter: u16,
    slots: u8,
    subparameter: bool,
    started: bool,
    private: bool,
    unsupported: bool,
    alternate_mode: bool,
    mode_1049: bool,
}

impl CsiPrefix {
    fn push(&mut self, byte: u8) {
        match byte {
            b'0'..=b'9' if !self.subparameter => {
                self.parameter = self
                    .parameter
                    .saturating_mul(10)
                    .saturating_add(u16::from(byte - b'0'));
            }
            b';' => {
                self.finish_parameter();
                self.index = (self.index + 1).min(self.values.len());
                self.parameter = 0;
                self.subparameter = false;
            }
            b':' => {
                self.slots = self.slots.saturating_add(1);
                self.subparameter = true;
            }
            b'0'..=b'9' => {}
            b'?' if !self.started => self.private = true,
            _ => self.unsupported = true,
        }
        self.started = true;
    }

    fn finish_parameter(&mut self) {
        if let Some(value) = self.values.get_mut(self.index) {
            *value = self.parameter;
        }
        // vte's parameter storage includes subparameters and holds 32 values.
        if self.slots < 32 && !self.subparameter {
            self.alternate_mode |= matches!(self.parameter, 47 | 1049);
            self.mode_1049 |= self.parameter == 1049;
        }
        self.slots = self.slots.saturating_add(1);
    }

    fn is_plain(self) -> bool {
        !self.private && !self.unsupported
    }

    fn count(self) -> u16 {
        self.values[0].max(1)
    }

    fn is_alt_mode(self) -> bool {
        self.private && !self.unsupported && self.alternate_mode
    }
}

struct ScreenTransition {
    was_alt: bool,
    previous_layout: Option<ResizeLayout>,
    clears_alternate: bool,
}

impl ScreenTransition {
    fn capture(screen: &Screen, previous: InputBoundary, byte: u8) -> Self {
        let prefix = match (previous, byte) {
            (InputBoundary::Csi(prefix), b'h' | b'l') if prefix.is_alt_mode() => Some(prefix),
            _ => None,
        };
        Self {
            was_alt: screen.alternate_screen(),
            previous_layout: prefix.map(|_| ResizeLayout::capture(screen)),
            clears_alternate: byte == b'h' && prefix.is_some_and(|prefix| prefix.mode_1049),
        }
    }

    fn apply(self, screen: &Screen, tracker: &mut Osc8Tracker) {
        tracker.switch_screen(
            screen,
            self.was_alt,
            self.previous_layout,
            self.clears_alternate,
        );
    }
}

enum GridEdit {
    None,
    Columns(u16, ColumnEdit),
    Rows(RowEdit),
    SetMargin(u16, u16),
    ClearScrollback,
}

impl GridEdit {
    fn capture(screen: &Screen, previous: InputBoundary, byte: u8, margin: Range<u16>) -> Self {
        let (row, col) = screen.cursor_position();
        match (previous, byte) {
            // Reverse index can scroll on a margin clamp or at physical row zero.
            (InputBoundary::Escape, b'M') if row == margin.start || row == 0 => {
                Self::Rows(RowEdit::capture(screen, margin, 1, RowMotion::ScrollDown))
            }
            (InputBoundary::Csi(prefix), b'J' | b'K' | b'X')
                if !prefix.unsupported && (byte != b'X' || prefix.is_plain()) =>
            {
                match ColumnEdit::erase(screen, row, col, byte, prefix.values[0]) {
                    Some(edit) => Self::Columns(row, edit),
                    None if byte == b'J' && prefix.values[0] == 3 && !screen.alternate_screen() => {
                        Self::ClearScrollback
                    }
                    None => Self::None,
                }
            }
            (InputBoundary::Csi(prefix), 0x40..=0x7e) if prefix.is_plain() => {
                Self::capture_csi(screen, byte, row, col, prefix, margin)
            }
            (
                InputBoundary::Text
                | InputBoundary::Escape
                | InputBoundary::Csi(_)
                | InputBoundary::EscapeIntermediate,
                b'\n' | 0x0b | 0x0c,
            ) if row + 1 == margin.end => {
                Self::Rows(RowEdit::capture(screen, margin, 1, RowMotion::ScrollUp))
            }
            _ => Self::None,
        }
    }

    fn capture_csi(
        screen: &Screen,
        byte: u8,
        row: u16,
        col: u16,
        prefix: CsiPrefix,
        margin: Range<u16>,
    ) -> Self {
        let count = prefix.count();
        match byte {
            b'@' | b'P' => Self::Columns(
                row,
                ColumnEdit::capture(screen, row, col, count, byte == b'@'),
            ),
            b'L' | b'M' if margin.contains(&row) => Self::Rows(RowEdit::capture(
                screen,
                row..margin.end,
                count,
                if byte == b'M' {
                    RowMotion::Delete
                } else {
                    RowMotion::Insert
                },
            )),
            b'S' | b'T' => Self::Rows(RowEdit::capture(
                screen,
                margin,
                count,
                if byte == b'S' {
                    RowMotion::ScrollUp
                } else {
                    RowMotion::ScrollDown
                },
            )),
            b'r' => Self::SetMargin(prefix.values[0], prefix.values[1]),
            _ => Self::None,
        }
    }

    fn apply(self, screen: &Screen, tracker: &mut Osc8Tracker) {
        match self {
            Self::None => {}
            Self::Columns(row, edit) => tracker.apply_column_edit(screen, row, edit),
            Self::Rows(edit) => tracker.apply_row_edit(screen, edit),
            Self::SetMargin(first, second) => tracker.set_margin(screen, first, second),
            Self::ClearScrollback => tracker.clear_scrollback(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_layout_only_for_alternate_screen_modes() {
        let mut view = TerminalViewport::new(128, 128).unwrap();
        view.feed(b"visible contents");
        let mut captures = |sequence: &[u8]| {
            let (&last, prefix) = sequence.split_last().unwrap();
            for &byte in prefix {
                view.advance_control(byte);
            }
            let previous = view.advance_control(last);
            ScreenTransition::capture(view.parser.screen(), previous, last)
                .previous_layout
                .is_some()
        };

        for _ in 0..32 {
            assert!(!captures(b"\x1b[?25l"));
            assert!(!captures(b"\x1b[?25h"));
        }
        assert!(!captures(b"\x1b[?25;1000h"));
        assert!(!captures(b"\x1b[?1049:1h"));
        assert!(!captures(b"\x1b[?1047l"));
        for sequence in [
            b"\x1b[?47h".as_slice(),
            b"\x1b[?25;1049h",
            b"\x1b[?1049;25l",
            b"\x1b[?25;1000;1049h",
        ] {
            assert!(captures(sequence));
        }
    }
}
