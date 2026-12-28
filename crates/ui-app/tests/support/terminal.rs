use core_protocol::StyledRun;
use ui_app::terminal_canvas::{DEFAULT_BG, DEFAULT_FG};

pub fn plain(text: impl Into<String>) -> StyledRun {
    StyledRun {
        foreground: DEFAULT_FG,
        background: DEFAULT_BG,
        bold: false,
        italic: false,
        underline: false,
        text: text.into(),
        hyperlink: None,
    }
}
