use std::io;

use core_protocol::{REJECTED_HYPERLINK, StyledRun, ViewportCodec, Vt100Snapshot};
use vt100::{Cell, Color, Screen};

use super::{
    TerminalViewport,
    links::{Osc8Tracker, wrap_rows},
};

const DEFAULT_FG: [u8; 3] = [212, 212, 216];
const DEFAULT_BG: [u8; 3] = [5, 5, 7];
// One Dark Pro 16-color ANSI palette calibrated for `#050507` dark background.
const ANSI: [[u8; 3]; 16] = [
    [63, 68, 81],    // 0  Black          #3f4451
    [224, 85, 97],   // 1  Red            #e05561
    [140, 194, 101], // 2  Green          #8cc265
    [209, 143, 82],  // 3  Yellow         #d18f52
    [74, 165, 240],  // 4  Blue           #4aa5f0
    [193, 98, 222],  // 5  Magenta        #c162de
    [66, 179, 194],  // 6  Cyan           #42b3c2
    [215, 218, 224], // 7  White          #d7dae0
    [127, 132, 142], // 8  Bright Black   #7f848e
    [255, 97, 110],  // 9  Bright Red     #ff616e
    [165, 224, 117], // 10 Bright Green   #a5e075
    [240, 164, 93],  // 11 Bright Yellow  #f0a45d
    [77, 196, 255],  // 12 Bright Blue    #4dc4ff
    [222, 115, 255], // 13 Bright Magenta #de73ff
    [76, 209, 224],  // 14 Bright Cyan    #4cd1e0
    [240, 242, 245], // 15 Bright White   #f0f2f5
];
const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

impl TerminalViewport {
    /// Captures visible cells (including styled blanks) and the zero-based
    /// physical cursor. Adjacent cells with equal resolved style share a run.
    pub fn snapshot(&self) -> Vt100Snapshot {
        // Even with every visible cell in its own run, text and rejection
        // markers fit the default frame budget under MAX_CELLS.
        self.snapshot_for_codec(&ViewportCodec::default(), true)
            .expect("terminal grid fits the default viewport budget")
    }

    /// Apply the frame's hyperlink budget before copying any targets.
    pub fn snapshot_for_codec(
        &self,
        codec: &ViewportCodec,
        links: bool,
    ) -> io::Result<Vt100Snapshot> {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let (cursor_y, cursor_x) = screen.cursor_position();
        let mut targets = Vec::new();
        let rows = (0..rows.get())
            .map(|row| {
                snapshot_row(
                    screen,
                    self.parser.callbacks(),
                    row,
                    links.then_some(&mut targets),
                )
            })
            .collect();
        let mut snapshot = Vt100Snapshot {
            // The parser reports col == width while a line-wrap is pending.
            cursor_x: cursor_x.min(cols.get() - 1),
            cursor_y,
            cursor_visible: !screen.hide_cursor(),
            rows,
            wrapped_rows: links.then(|| wrap_rows(screen)),
        };
        budget_targets(codec, &mut snapshot, targets)?;
        Ok(snapshot)
    }
}

fn snapshot_row<'a>(
    screen: &Screen,
    tracker: &'a Osc8Tracker,
    row: u16,
    mut targets: Option<&mut Vec<&'a str>>,
) -> Vec<StyledRun> {
    let mut runs: Vec<StyledRun> = Vec::new();
    let mut style = None;
    for col in 0..screen.size().1.get() {
        let cell = screen.cell(row, col);
        if cell.is_some_and(Cell::is_wide_continuation) {
            continue;
        }
        let hyperlink = tracker
            .target(screen.alternate_screen(), row, col)
            .filter(|_| cell.is_some_and(Cell::has_contents));
        let current = Style::of(cell, hyperlink);
        let contents = cell.map_or("", Cell::contents);
        let text = if contents.is_empty() { " " } else { contents };
        if let Some(run) = runs.last_mut().filter(|run| {
            style == Some(current) && run.text.len() + text.len() <= usize::from(u16::MAX)
        }) {
            run.text.push_str(text);
        } else {
            // Keep legacy run boundaries while omitting metadata.
            let target = hyperlink.zip(targets.as_deref_mut()).map(|(uri, targets)| {
                targets.push(uri);
                REJECTED_HYPERLINK.to_owned()
            });
            runs.push(current.run(text, target));
            style = Some(current);
        }
    }
    runs
}

fn budget_targets(
    codec: &ViewportCodec,
    snapshot: &mut Vt100Snapshot,
    targets: Vec<&str>,
) -> io::Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let mut budget = codec.hyperlink_budget(snapshot)?;
    let placeholders = snapshot
        .rows
        .iter_mut()
        .flatten()
        .filter_map(|run| run.hyperlink.as_mut());
    for (placeholder, uri) in placeholders.zip(targets) {
        budget.fit(uri).clone_into(placeholder);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Style<'a> {
    foreground: [u8; 3],
    background: [u8; 3],
    bold: bool,
    italic: bool,
    underline: bool,
    hyperlink: Option<&'a str>,
}

impl<'a> Style<'a> {
    fn of(cell: Option<&Cell>, hyperlink: Option<&'a str>) -> Self {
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
            hyperlink,
        }
    }

    fn run(self, text: &str, hyperlink: Option<String>) -> StyledRun {
        StyledRun {
            foreground: self.foreground,
            background: self.background,
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            text: text.into(),
            hyperlink,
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
