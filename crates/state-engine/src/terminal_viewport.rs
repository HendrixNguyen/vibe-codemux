//! One streaming VT100 parser per terminal session. Snapshot only when a
//! consumer needs the viewport; processing PTY bytes does not create frames.

use std::io;
use std::num::NonZeroU16;

use core_protocol::{StyledRun, Vt100Snapshot};
use vt100::{Cell, Color, Parser};

const MAX_CELLS: u32 = 16 * 1024;
const DEFAULT_FG: [u8; 3] = [212, 212, 216];
const DEFAULT_BG: [u8; 3] = [5, 5, 7];
const ANSI: [[u8; 3]; 16] = [
    [0, 0, 0],
    [128, 0, 0],
    [0, 128, 0],
    [128, 128, 0],
    [0, 0, 128],
    [128, 0, 128],
    [0, 128, 128],
    [192, 192, 192],
    [128, 128, 128],
    [255, 0, 0],
    [0, 255, 0],
    [255, 255, 0],
    [0, 0, 255],
    [255, 0, 255],
    [0, 255, 255],
    [255, 255, 255],
];
const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

pub struct TerminalViewport {
    parser: Parser,
}

impl TerminalViewport {
    /// Construct a ticket-local screen (no scrollback). Limits total grid
    /// cells to keep allocations and encoded snapshots bounded.
    pub fn new(rows: u16, cols: u16) -> io::Result<Self> {
        let (rows, cols) = dimensions(rows, cols)?;
        Ok(Self {
            parser: Parser::new(rows, cols, 0),
        })
    }

    /// Accept raw bytes, including incomplete UTF-8 and control sequences.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    /// Validate a size before changing another component that shares this grid.
    pub fn validate_size(rows: u16, cols: u16) -> io::Result<()> {
        dimensions(rows, cols).map(|_| ())
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> io::Result<()> {
        let (rows, cols) = dimensions(rows, cols)?;
        self.parser.set_size(rows, cols);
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

    /// Captures visible cells (including styled blanks) and the zero-based
    /// physical cursor. Adjacent cells with equal resolved style share a run.
    pub fn snapshot(&self) -> Vt100Snapshot {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let (cursor_y, cursor_x) = screen.cursor_position();
        let rows = (0..rows.get())
            .map(|row| {
                let mut runs: Vec<StyledRun> = Vec::new();
                let mut style = None;
                for col in 0..cols.get() {
                    let cell = screen.cell(row, col);
                    if cell.is_some_and(Cell::is_wide_continuation) {
                        continue;
                    }
                    let current = Style::of(cell);
                    let contents = cell.map_or("", Cell::contents);
                    let text = if contents.is_empty() { " " } else { contents };
                    if let Some(run) = runs.last_mut().filter(|run| {
                        style == Some(current)
                            && run.text.len() + text.len() <= usize::from(u16::MAX)
                    }) {
                        run.text.push_str(text);
                    } else {
                        runs.push(StyledRun {
                            foreground: current.foreground,
                            background: current.background,
                            bold: current.bold,
                            italic: current.italic,
                            underline: current.underline,
                            text: text.into(),
                        });
                        style = Some(current);
                    }
                }
                runs
            })
            .collect();
        Vt100Snapshot {
            // The parser reports col == width while a line-wrap is pending.
            cursor_x: cursor_x.min(cols.get() - 1),
            cursor_y,
            cursor_visible: !screen.hide_cursor(),
            rows,
        }
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct Style {
    foreground: [u8; 3],
    background: [u8; 3],
    bold: bool,
    italic: bool,
    underline: bool,
}

impl Style {
    fn of(cell: Option<&Cell>) -> Self {
        let mut foreground = rgb(cell.map_or(Color::Default, Cell::fgcolor), DEFAULT_FG);
        let mut background = rgb(cell.map_or(Color::Default, Cell::bgcolor), DEFAULT_BG);
        if cell.is_some_and(Cell::inverse) {
            std::mem::swap(&mut foreground, &mut background);
        }
        Self {
            foreground,
            background,
            bold: cell.is_some_and(Cell::bold),
            italic: cell.is_some_and(Cell::italic),
            underline: cell.is_some_and(Cell::underline),
        }
    }
}

fn rgb(color: Color, default: [u8; 3]) -> [u8; 3] {
    match color {
        Color::Default => default,
        Color::Rgb(r, g, b) => [r, g, b],
        Color::Idx(index @ 0..=15) => ANSI[usize::from(index)],
        Color::Idx(index @ 16..=231) => {
            let n = usize::from(index - 16);
            [CUBE[n / 36], CUBE[n / 6 % 6], CUBE[n % 6]]
        }
        Color::Idx(index) => [8 + (index - 232) * 10; 3],
    }
}
