use std::{num::NonZeroU16, ops::Range, sync::Arc};

use core_protocol::{MAX_TERMINAL_URL_BYTES, REJECTED_HYPERLINK};
use vt100::{Callbacks, Cell, Screen, capture::RowContents};

use super::control::InputBoundary;

#[derive(Default)]
struct LinkGrid {
    cells: Vec<Vec<Option<TaggedCell>>>,
    margin: Option<Range<u16>>,
    layout: ResizeLayout,
}

type TokenFragment = (u16, Range<u16>);

struct WrappedToken {
    row: u16,
    tail: Range<u16>,
    head: Range<u16>,
}

impl WrappedToken {
    fn capture(screen: &Screen, row: u16) -> Option<Self> {
        let cols = screen.size().1.get();
        if !screen.row_wrapped(row)
            || !token_cell(screen, row, cols - 1)
            || !token_cell(screen, row + 1, 0)
        {
            return None;
        }
        let head_end = (0..cols)
            .find(|&col| !token_cell(screen, row + 1, col))
            .unwrap_or(cols);
        Some(Self {
            row,
            tail: trailing_token(screen, row, cols),
            head: 0..head_end,
        })
    }

    fn detached(
        self,
        destination: impl Fn(u16) -> Option<u16>,
        still_wrapped: impl FnOnce(u16) -> bool,
    ) -> [Option<TokenFragment>; 2] {
        let tail = destination(self.row);
        let head = destination(self.row + 1);
        if let (Some(tail), Some(head)) = (tail, head)
            && tail + 1 == head
            && still_wrapped(tail)
        {
            return [None, None];
        }
        [
            tail.map(|row| (row, self.tail)),
            head.map(|row| (row, self.head)),
        ]
    }
}

pub(super) enum RowMotion {
    Insert,
    Delete,
    ScrollUp,
    ScrollDown,
}

pub(super) struct RowEdit {
    rows: Range<u16>,
    count: u16,
    up: bool,
    callback_shifts_tags: bool,
    boundaries: [Option<WrappedToken>; 3],
}

impl RowEdit {
    pub(super) fn capture(
        screen: &Screen,
        rows: Range<u16>,
        count: u16,
        motion: RowMotion,
    ) -> Self {
        let up = matches!(motion, RowMotion::Delete | RowMotion::ScrollUp);
        let callback_shifts_tags = matches!(motion, RowMotion::ScrollUp) && rows.start == 0;
        let count = count.min(rows.end - rows.start);
        let discarded_edge = (usize::from(count) < rows.len()).then(|| {
            if up {
                rows.start + count - 1
            } else {
                rows.end - count - 1
            }
        });
        // Only the region edges and the boundary between retained and discarded
        // rows can split a wrapped token.
        let boundaries = [
            rows.start.checked_sub(1),
            discarded_edge,
            rows.end.checked_sub(1),
        ]
        .map(|row| row.and_then(|row| WrappedToken::capture(screen, row)));
        Self {
            rows,
            count,
            up,
            callback_shifts_tags,
            boundaries,
        }
    }

    fn apply(self, screen: &Screen, grid: &mut LinkGrid) {
        if !self.callback_shifts_tags {
            grid.shift(self.rows.clone(), self.count, self.up);
        }
        let destination = |row| {
            if !self.rows.contains(&row) {
                return Some(row);
            }
            let shifted = if self.up {
                row.checked_sub(self.count)?
            } else {
                row + self.count
            };
            self.rows.contains(&shifted).then_some(shifted)
        };
        let detached = self.boundaries.into_iter().flatten().flat_map(|wrapped| {
            wrapped
                .detached(destination, |row| screen.row_wrapped(row))
                .into_iter()
                .flatten()
        });
        grid.reject_fragments(screen.size(), Some(screen), detached);
    }
}

#[derive(Default)]
struct WrapNeighbors {
    incoming: Option<WrappedToken>,
    outgoing: Option<WrappedToken>,
}

impl WrapNeighbors {
    fn capture(screen: &Screen, row: u16) -> Self {
        Self {
            incoming: row
                .checked_sub(1)
                .and_then(|previous| WrappedToken::capture(screen, previous)),
            outgoing: WrappedToken::capture(screen, row),
        }
    }
}

pub(super) fn has_adjacent_wrap(screen: &Screen, row: u16) -> bool {
    screen.row_wrapped(row)
        || row
            .checked_sub(1)
            .is_some_and(|previous| screen.row_wrapped(previous))
}

pub(super) struct ColumnEdit {
    motion: ColumnMotion,
    neighbors: WrapNeighbors,
    clipped_prefix: Option<Range<u16>>,
}

enum ColumnMotion {
    Shift {
        col: u16,
        count: u16,
        insert: bool,
    },
    Erase {
        columns: Range<u16>,
        before: bool,
        after: bool,
    },
}

impl ColumnEdit {
    pub(super) fn capture(screen: &Screen, row: u16, col: u16, count: u16, insert: bool) -> Self {
        let cols = screen.size().1.get();
        let count = count.min(cols.saturating_sub(col));
        let motion = ColumnMotion::Shift { col, count, insert };
        let cut = cols - count;
        let clipped_prefix = (insert
            && cut < cols
            && cut != 0
            && token_cell(screen, row, cut - 1)
            && token_cell(screen, row, cut))
        .then(|| trailing_token(screen, row, cut));
        Self::with_motion(screen, row, motion, clipped_prefix)
    }

    pub(super) fn erase(
        screen: &Screen,
        row: u16,
        col: u16,
        command: u8,
        parameter: u16,
    ) -> Option<Self> {
        let cols = screen.size().1.get();
        let columns = match (command, parameter) {
            (b'X', _) => col..col.saturating_add(parameter.max(1)).min(cols),
            (_, 0) => col..cols,
            (_, 1) => 0..col.saturating_add(1).min(cols),
            (b'K', 2) => 0..cols,
            _ => return None,
        };
        let motion = ColumnMotion::Erase {
            columns,
            before: command == b'J' && parameter == 1,
            after: command == b'J' && parameter == 0,
        };
        Some(Self::with_motion(screen, row, motion, None))
    }

    fn with_motion(
        screen: &Screen,
        row: u16,
        motion: ColumnMotion,
        clipped_prefix: Option<Range<u16>>,
    ) -> Self {
        Self {
            motion,
            neighbors: WrapNeighbors::capture(screen, row),
            clipped_prefix,
        }
    }

    fn overwrite(neighbors: WrapNeighbors, columns: Range<u16>) -> Self {
        Self {
            motion: ColumnMotion::Erase {
                columns,
                before: false,
                after: false,
            },
            neighbors,
            clipped_prefix: None,
        }
    }
}

impl ColumnMotion {
    fn breaks_head(&self, head: &Range<u16>) -> bool {
        match self {
            Self::Shift { col, count, .. } => *count != 0 && *col < head.end,
            Self::Erase {
                columns, before, ..
            } => *before || overlaps(columns, head),
        }
    }

    fn breaks_tail(&self, tail: &Range<u16>) -> bool {
        match self {
            Self::Shift { .. } => false,
            Self::Erase { columns, after, .. } => *after || overlaps(columns, tail),
        }
    }

    fn map_span(&self, token: Range<u16>, cols: u16) -> Range<u16> {
        let Self::Shift { col, count, insert } = *self else {
            return token;
        };
        let boundary = |index: u16| {
            if index < col {
                index
            } else if insert {
                index.saturating_add(count).min(cols)
            } else {
                index - count.min(index - col)
            }
        };
        boundary(token.start)..boundary(token.end)
    }
}

fn overlaps(first: &Range<u16>, second: &Range<u16>) -> bool {
    first.start < second.end && second.start < first.end
}

fn token_cell(screen: &Screen, row: u16, col: u16) -> bool {
    screen.cell(row, col).is_some_and(|cell| {
        let cell = if cell.is_wide_continuation() {
            col.checked_sub(1).and_then(|col| screen.cell(row, col))
        } else {
            Some(cell)
        };
        cell.is_some_and(|cell| !cell.contents().trim().is_empty())
    })
}

fn trailing_token(screen: &Screen, row: u16, end: u16) -> Range<u16> {
    let start = (0..end)
        .rev()
        .find(|&col| !token_cell(screen, row, col))
        .map_or(0, |col| col + 1);
    start..end
}

impl LinkGrid {
    fn margin(&self, height: u16) -> Range<u16> {
        self.margin.clone().unwrap_or(0..height)
    }

    fn shift(&mut self, rows: Range<u16>, count: u16, up: bool) {
        let rows = usize::from(rows.start)..usize::from(rows.end);
        shift_slots(&mut self.cells, rows.clone(), count, up, |row| {
            row.fill_with(|| None)
        });
        shift_slots(&mut self.layout.tokens, rows.clone(), count, up, Vec::clear);
        // A hidden screen can be resized repeatedly before it becomes visible.
        let count = usize::from(count).min(rows.len());
        self.layout.wraps.retain_mut(|row| {
            let index = usize::from(*row);
            if !rows.contains(&index) {
                return true;
            }
            let moved = if up {
                index.checked_sub(count)
            } else {
                Some(index + count)
            };
            if let Some(moved) = moved.filter(|moved| rows.contains(moved)) {
                *row = moved as u16;
                true
            } else {
                false
            }
        });
    }

    fn tag_mut(&mut self, row: u16, col: u16) -> Option<&mut Option<TaggedCell>> {
        self.cells
            .get_mut(usize::from(row))?
            .get_mut(usize::from(col))
    }

    fn shift_columns(&mut self, row: u16, col: u16, count: u16, left: bool) {
        if let Some(cells) = self.cells.get_mut(usize::from(row)) {
            let end = cells.len();
            shift_slots(cells, usize::from(col)..end, count, left, |tag| *tag = None);
        }
    }

    fn apply_column_edit(&mut self, screen: &Screen, row: u16, edit: ColumnEdit) {
        let ColumnEdit {
            motion,
            neighbors,
            clipped_prefix,
        } = edit;
        if let ColumnMotion::Shift { col, count, insert } = motion {
            self.shift_columns(row, col, count, !insert);
        }
        let size = screen.size();
        let cols = size.1.get();
        let clip = clipped_prefix.map(|span| (row, motion.map_span(span, cols)));
        let incoming = neighbors
            .incoming
            .filter(|wrapped| motion.breaks_head(&wrapped.head))
            .map(|mut wrapped| {
                wrapped.head = motion.map_span(wrapped.head, cols);
                wrapped.detached(Some, |_| false)
            });
        let outgoing = neighbors.outgoing.map(|mut wrapped| {
            let broken = motion.breaks_tail(&wrapped.tail);
            wrapped.tail = motion.map_span(wrapped.tail, cols);
            wrapped.detached(Some, |row| !broken && screen.row_wrapped(row))
        });
        let detached = incoming.into_iter().chain(outgoing).flatten().flatten();
        self.reject_fragments(size, Some(screen), detached.chain(clip));
    }

    fn reject_fragments(
        &mut self,
        (rows, cols): (NonZeroU16, NonZeroU16),
        screen: Option<&Screen>,
        fragments: impl IntoIterator<Item = TokenFragment>,
    ) {
        let mut rejected = None::<Arc<str>>;
        for (row, columns) in fragments {
            if columns.is_empty() {
                continue;
            }
            if self.cells.is_empty() {
                resize_grid(&mut self.cells, rows, cols);
            }
            for col in columns {
                // Hidden-screen contents are bound when they become visible.
                let contents = match screen {
                    Some(screen) => {
                        let Some(cell) = screen.cell(row, col).filter(|cell| {
                            !cell.is_wide_continuation() && !cell.contents().trim().is_empty()
                        }) else {
                            continue;
                        };
                        Some(cell.contents())
                    }
                    None => None,
                };
                if let Some(tag @ None) = self.tag_mut(row, col) {
                    let uri = rejected.get_or_insert_with(|| Arc::from(REJECTED_HYPERLINK));
                    *tag = Some(TaggedCell {
                        uri: Arc::clone(uri),
                        contents: contents.map(Into::into),
                    });
                }
            }
        }
    }

    fn write_glyph(
        &mut self,
        screen: &Screen,
        row: u16,
        col: u16,
        cell: &Cell,
        uri: Option<Arc<str>>,
    ) {
        if self.cells.is_empty() {
            if uri.is_none() {
                return;
            }
            let (rows, cols) = screen.size();
            resize_grid(&mut self.cells, rows, cols);
        }
        self.cells[usize::from(row)][usize::from(col)] = uri.map(|uri| TaggedCell {
            uri,
            contents: Some(cell.contents().into()),
        });
    }

    fn retain_variation(
        &mut self,
        screen: &Screen,
        drawn: (u16, u16),
        shifted: Option<(u16, u16)>,
        origin: VariationOrigin,
    ) {
        // On a scrolling wrap, vt100 can retain the widened glyph in the
        // shifted source row. Only transfer ownership to the observed glyph.
        for (row, col) in std::iter::once(drawn).chain(shifted) {
            if let Some(cell) = screen.cell(row, col).filter(|cell| origin.matches(cell))
                && let Some(tag) = self.tag_mut(row, col)
            {
                *tag = origin.uri.map(|uri| TaggedCell {
                    uri,
                    contents: Some(cell.contents().into()),
                });
                break;
            }
        }
    }

    fn block_resized_links(
        &mut self,
        previous: (NonZeroU16, NonZeroU16),
        (rows, cols): (NonZeroU16, NonZeroU16),
        screen: Option<&Screen>,
    ) {
        let (old_rows, old_cols) = previous;
        let kept_start = self
            .layout
            .cursor_row
            .saturating_add(1)
            .saturating_sub(rows.get());
        let kept = kept_start..old_rows.get().min(kept_start + rows.get());
        let clipped = kept.clone().flat_map(|row| {
            self.layout
                .row_tokens(row)
                .iter()
                .filter(move |token| token.start < cols.get() && token.end > cols.get())
                .map(move |token| (row, token.start..cols.get()))
        });
        let detached = self
            .layout
            .wraps
            .iter()
            .filter_map(|&row| self.layout.wrapped_token(row, old_cols.get()))
            .flat_map(|wrapped| {
                wrapped
                    .detached(
                        |row| kept.contains(&row).then_some(row),
                        |_| cols == old_cols,
                    )
                    .into_iter()
                    .flatten()
                    .map(|(row, span)| (row, span.start..span.end.min(cols.get())))
            });
        let fragments: Vec<_> = clipped.chain(detached).collect();
        self.reject_fragments(previous, screen, fragments);
        if cols != old_cols {
            self.layout.wraps.clear();
        }
    }
}

#[derive(Default)]
pub(super) struct ResizeLayout {
    wraps: Vec<u16>,
    tokens: Vec<Vec<Range<u16>>>,
    cursor_row: u16,
}

impl ResizeLayout {
    pub(super) fn capture(screen: &Screen) -> Self {
        let (rows, cols) = screen.size();
        Self {
            wraps: wrap_rows(screen),
            tokens: (0..rows.get())
                .map(|row| {
                    let mut tokens = Vec::new();
                    let mut start = None;
                    for col in 0..=cols.get() {
                        if col < cols.get() && token_cell(screen, row, col) {
                            start.get_or_insert(col);
                        } else if let Some(start) = start.take() {
                            tokens.push(start..col);
                        }
                    }
                    tokens
                })
                .collect(),
            cursor_row: screen.cursor_position().0,
        }
    }

    fn row_tokens(&self, row: u16) -> &[Range<u16>] {
        self.tokens.get(usize::from(row)).map_or(&[], Vec::as_slice)
    }

    fn wrapped_token(&self, row: u16, cols: u16) -> Option<WrappedToken> {
        let tail = self
            .row_tokens(row)
            .last()
            .filter(|token| token.end == cols)?;
        let head = self
            .row_tokens(row + 1)
            .first()
            .filter(|token| token.start == 0)?;
        Some(WrappedToken {
            row,
            tail: tail.clone(),
            head: head.clone(),
        })
    }
}

fn shift_slots<T>(
    grid: &mut [T],
    rows: Range<usize>,
    count: u16,
    toward_start: bool,
    clear: impl FnMut(&mut T),
) {
    let Some(region) = grid.get_mut(rows) else {
        return;
    };
    let count = usize::from(count).min(region.len());
    let cleared = if toward_start {
        region.rotate_left(count);
        let end = region.len();
        &mut region[end - count..]
    } else {
        region.rotate_right(count);
        &mut region[..count]
    };
    cleared.iter_mut().for_each(clear);
}

pub(super) fn wrap_rows(screen: &Screen) -> Vec<u16> {
    (0..screen.size().0.get())
        .filter(|&row| screen.row_wrapped(row))
        .collect()
}

fn cell_before_cursor(screen: &Screen) -> Option<(u16, u16, &Cell)> {
    let (row, cursor_col) = screen.cursor_position();
    let mut col = cursor_col.checked_sub(1)?;
    let mut cell = screen.cell(row, col)?;
    if cell.is_wide_continuation() {
        col = col.checked_sub(1)?;
        cell = screen.cell(row, col)?;
    }
    Some((row, col, cell))
}

pub(super) struct GlyphOrigin {
    position: (u16, u16),
    scroll: Option<RowEdit>,
    variation: Option<VariationOrigin>,
    overwrite: Option<WrapNeighbors>,
}

struct VariationOrigin {
    base: Cell,
    uri: Option<Arc<str>>,
}

impl VariationOrigin {
    fn matches(&self, cell: &Cell) -> bool {
        cell.contents().strip_suffix('\u{fe0f}') == Some(self.base.contents())
    }

    fn shifted_source(&self, screen: &Screen, row: u16, previous_col: u16) -> Option<(u16, u16)> {
        let source = (row.checked_sub(1)?, previous_col.checked_sub(1)?);
        (!self.base.is_wide()
            && screen
                .cell(source.0, source.1)
                .is_some_and(|cell| self.matches(cell))
            && !screen
                .cell(row, source.1)
                .is_some_and(|cell| self.matches(cell)))
        .then_some(source)
    }
}

struct TaggedCell {
    uri: Arc<str>,
    // Resize exclusions also cover cells on the hidden screen. Its contents
    // become observable again on entry, before printable output is processed.
    contents: Option<Box<str>>,
}

impl TaggedCell {
    fn matches(&self, cell: &Cell) -> bool {
        cell.has_contents()
            && !cell.is_wide_continuation()
            && self
                .contents
                .as_deref()
                .is_none_or(|text| text == cell.contents())
    }
}

#[derive(Default)]
pub(super) struct Osc8Tracker {
    primary: LinkGrid,
    alternate: LinkGrid,
    active: Option<Arc<str>>,
    pending: Option<Option<Arc<str>>>,
    primary_scrollback: usize,
    height: u16,
    invalid_osc: bool,
    unhandled_csi: bool,
    glyph_scrolled: bool,
}

impl Osc8Tracker {
    pub(super) fn new(height: u16) -> Self {
        Self {
            height,
            ..Self::default()
        }
    }

    fn grid(&self, alt: bool) -> &LinkGrid {
        if alt { &self.alternate } else { &self.primary }
    }

    fn grid_mut(&mut self, alt: bool) -> &mut LinkGrid {
        if alt {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    pub(super) fn target(&self, alt: bool, row: u16, col: u16) -> Option<&str> {
        self.grid(alt)
            .cells
            .get(usize::from(row))?
            .get(usize::from(col))?
            .as_ref()
            .map(|tag| tag.uri.as_ref())
    }

    pub(super) fn margin(&self, alt: bool, height: u16) -> Range<u16> {
        self.grid(alt).margin(height)
    }

    pub(super) fn handled_control(&self) -> bool {
        !self.unhandled_csi
    }

    pub(super) fn switch_screen(
        &mut self,
        screen: &Screen,
        was_alt: bool,
        layout: Option<ResizeLayout>,
        clears_alternate: bool,
    ) {
        if clears_alternate {
            self.alternate = LinkGrid::default();
        }
        if was_alt != screen.alternate_screen() {
            self.grid_mut(was_alt).layout = layout.unwrap_or_default();
            self.active = None;
            self.prune(screen);
        }
    }

    pub(super) fn apply_column_edit(&mut self, screen: &Screen, row: u16, edit: ColumnEdit) {
        self.grid_mut(screen.alternate_screen())
            .apply_column_edit(screen, row, edit);
    }

    pub(super) fn apply_row_edit(&mut self, screen: &Screen, edit: RowEdit) {
        edit.apply(screen, self.grid_mut(screen.alternate_screen()));
    }

    pub(super) fn set_margin(&mut self, screen: &Screen, first: u16, second: u16) {
        let end = screen.size().0.get();
        let top = screen.cursor_position().0;
        let bottom = if second == 0 { end } else { second.min(end) };
        self.grid_mut(screen.alternate_screen()).margin =
            (first.saturating_sub(1) + 1 < bottom).then_some(top..bottom);
    }

    pub(super) fn clear_scrollback(&mut self) {
        self.primary_scrollback = 0;
    }

    pub(super) fn prepare_resize(&mut self, screen: &Screen, size: (NonZeroU16, NonZeroU16)) {
        let alt = screen.alternate_screen();
        self.grid_mut(alt).layout = ResizeLayout::capture(screen);
        for (grid, visible) in [(&mut self.primary, !alt), (&mut self.alternate, alt)] {
            grid.block_resized_links(screen.size(), size, visible.then_some(screen));
            // vt100 resets margins before emitting resize scroll callbacks.
            grid.margin = None;
        }
    }

    pub(super) fn tracks_writes(&self, screen: &Screen) -> bool {
        self.active.is_some() || !self.grid(screen.alternate_screen()).cells.is_empty()
    }

    pub(super) fn prepare_glyph(&mut self, screen: &Screen, glyph: Option<&str>) -> GlyphOrigin {
        self.glyph_scrolled = false;
        let position = screen.cursor_position();
        let (rows, cols) = screen.size();
        let margin = self.margin(screen.alternate_screen(), rows.get());
        let scroll = (position.0 + 1 == margin.end && position.1 + 1 >= cols.get())
            .then(|| RowEdit::capture(screen, margin, 1, RowMotion::ScrollUp));
        let variation = (glyph == Some("\u{fe0f}"))
            .then(|| self.variation_origin(screen))
            .flatten();
        let overwrite = (position.1 < cols.get()
            && glyph.is_none_or(|glyph| glyph.chars().all(char::is_whitespace))
            && has_adjacent_wrap(screen, position.0))
        .then(|| WrapNeighbors::capture(screen, position.0));
        GlyphOrigin {
            position,
            scroll,
            variation,
            overwrite,
        }
    }

    fn variation_origin(&self, screen: &Screen) -> Option<VariationOrigin> {
        let (row, col, cell) = cell_before_cursor(screen)?;
        let uri = self
            .grid(screen.alternate_screen())
            .cells
            .get(usize::from(row))
            .and_then(|cells| cells.get(usize::from(col)))
            .and_then(Option::as_ref)
            .filter(|tag| tag.matches(cell))
            .map(|tag| Arc::clone(&tag.uri));
        Some(VariationOrigin {
            base: cell.clone(),
            uri,
        })
    }

    pub(super) fn record_glyph(
        &mut self,
        screen: &Screen,
        glyph: Option<&str>,
        origin: GlyphOrigin,
    ) {
        let GlyphOrigin {
            position: before,
            scroll,
            variation,
            overwrite,
        } = origin;
        let Some((row, col, cell)) = cell_before_cursor(screen) else {
            return;
        };
        let after = screen.cursor_position();
        let cols = screen.size().1.get();
        let written = glyph.is_none_or(|glyph| cell.contents() == glyph)
            && (before != after || before.1 == cols);
        let shifted = variation.as_ref().and_then(|origin| {
            (scroll.is_some() && before.1 == cols && after.1 == 2)
                .then(|| origin.shifted_source(screen, row, before.1))
                .flatten()
        });
        let uri = self.active.clone();
        let reported_scroll = self.glyph_scrolled;
        let grid = self.grid_mut(screen.alternate_screen());
        if let Some(edit) = scroll {
            // vt100 omits callbacks for scroll regions below row zero.
            let partial_scroll = !edit.callback_shifts_tags
                && row == before.0
                && (written && col < before.1 || shifted.is_some());
            if reported_scroll || partial_scroll {
                edit.apply(screen, grid);
            }
        }
        if written {
            grid.write_glyph(screen, row, col, cell, uri);
            if let Some(neighbors) = overwrite
                && (row, col) == before
                && cell.contents().trim().is_empty()
            {
                let end = col + 1 + u16::from(cell.is_wide());
                grid.apply_column_edit(screen, row, ColumnEdit::overwrite(neighbors, col..end));
            }
        } else if let Some(origin) = variation {
            grid.retain_variation(screen, (row, col), shifted, origin);
        } else if before == after
            && let Some(tag) = grid.tag_mut(row, col).and_then(Option::as_mut)
            && let Some(previous) = &tag.contents
            && cell.contents().starts_with(previous.as_ref())
            && glyph.is_some_and(|glyph| cell.contents().ends_with(glyph))
        {
            tag.contents = Some(cell.contents().into());
        }
    }

    pub(super) fn prune(&mut self, screen: &Screen) {
        let grid = &mut self.grid_mut(screen.alternate_screen()).cells;
        let mut any = false;
        for (row, cells) in grid.iter_mut().enumerate() {
            for (col, tag) in cells.iter_mut().enumerate() {
                if let Some(previous) = tag {
                    if let Some(cell) = screen
                        .cell(row as u16, col as u16)
                        .filter(|cell| previous.matches(cell))
                    {
                        previous
                            .contents
                            .get_or_insert_with(|| cell.contents().into());
                        any = true;
                    } else {
                        *tag = None;
                    }
                }
            }
        }
        if !any {
            grid.clear();
        }
    }

    pub(super) fn begin_control(&mut self, previous: InputBoundary, next: InputBoundary, byte: u8) {
        if previous == InputBoundary::Osc && byte < b' ' && !matches!(byte, 7 | 0x1b) {
            self.invalid_osc = true;
        } else if next == InputBoundary::Osc && previous != InputBoundary::Osc {
            self.invalid_osc = false;
        }
        self.unhandled_csi = false;
    }

    pub(super) fn finish_control(&mut self, screen: &Screen, previous: InputBoundary, byte: u8) {
        match (previous, byte) {
            (InputBoundary::Osc, 7) | (InputBoundary::OscEnd, b'\\') => self.finish_osc(true),
            (InputBoundary::Escape | InputBoundary::OscEnd, b'c') => {
                *self = Self::new(screen.size().0.get());
            }
            (InputBoundary::Osc, 0x18 | 0x1a) | (InputBoundary::OscEnd, _) => {
                self.finish_osc(false);
            }
            _ => {}
        }
    }

    pub(super) fn resize(&mut self, screen: &Screen, previous_rows: NonZeroU16) {
        let (rows, cols) = screen.size();
        self.height = rows.get();
        // With zero retained scrollback, vt100 pulls blank rows above the
        // primary screen during growth, up to the number previously scrolled.
        let pulled = usize::from(rows.get().saturating_sub(previous_rows.get()))
            .min(self.primary_scrollback);
        self.primary_scrollback -= pulled;
        if !self.primary.cells.is_empty() {
            self.primary
                .cells
                .splice(..0, (0..pulled).map(|_| Vec::new()));
        }
        let layout = &mut self.primary.layout;
        if pulled != 0 {
            layout.tokens.splice(..0, (0..pulled).map(|_| Vec::new()));
            for row in &mut layout.wraps {
                *row += pulled as u16;
            }
            layout.cursor_row += pulled as u16;
        }
        for grid in [&mut self.primary, &mut self.alternate] {
            let layout = &mut grid.layout;
            layout.cursor_row = layout.cursor_row.min(rows.get() - 1);
            layout.wraps.retain(|&row| row + 1 < rows.get());
            layout.tokens.resize_with(usize::from(rows.get()), Vec::new);
            for row in &mut layout.tokens {
                row.retain_mut(|token| {
                    token.end = token.end.min(cols.get());
                    token.start < token.end
                });
            }
            if !grid.cells.is_empty() {
                resize_grid(&mut grid.cells, rows, cols);
            }
        }
        self.prune(screen);
    }

    fn finish_osc(&mut self, valid_terminator: bool) {
        if let Some(active) = self.pending.take() {
            self.active = if valid_terminator {
                active
            } else {
                Some(Arc::from(REJECTED_HYPERLINK))
            };
        }
    }
}

fn resize_grid(grid: &mut Vec<Vec<Option<TaggedCell>>>, rows: NonZeroU16, cols: NonZeroU16) {
    grid.resize_with(usize::from(rows.get()), Vec::new);
    for row in grid {
        row.resize_with(usize::from(cols.get()), || None);
    }
}

impl Callbacks for Osc8Tracker {
    fn unhandled_csi(
        &mut self,
        _: &mut Screen,
        _: Option<u8>,
        _: Option<u8>,
        _: &[&[u16]],
        _: char,
    ) {
        self.unhandled_csi = true;
    }

    fn unhandled_osc(&mut self, _: &mut Screen, params: &[&[u8]]) {
        let [b"8", ..] = params else {
            return;
        };
        // vte exposes sixteen parameters and can truncate the final part.
        self.pending = Some(match params {
            [_, _, b""] if !self.invalid_osc => None,
            [_, _, uri @ ..] if !self.invalid_osc && params.len() < 16 => {
                Some(osc8_uri(uri).unwrap_or_else(|| Arc::from(REJECTED_HYPERLINK)))
            }
            _ => Some(Arc::from(REJECTED_HYPERLINK)),
        });
    }

    fn on_scroll(&mut self, _: RowContents<'_>, alt: bool) {
        self.glyph_scrolled = true;
        if !alt {
            self.primary_scrollback = self.primary_scrollback.saturating_add(1);
        }
        let height = self.height;
        let grid = self.grid_mut(alt);
        let range = grid.margin(height);
        grid.shift(range, 1, true);
    }
}

fn osc8_uri(parts: &[&[u8]]) -> Option<Arc<str>> {
    let len = parts.iter().map(|part| part.len()).sum::<usize>() + parts.len().saturating_sub(1);
    if !(1..=MAX_TERMINAL_URL_BYTES).contains(&len) {
        return None;
    }
    let bytes = parts.join(&b';');
    std::str::from_utf8(&bytes).ok().map(Arc::from)
}
