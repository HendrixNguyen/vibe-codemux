//! Resizable workspace (2-pane 30/70, 3-pane 25/50/25) and drawer (55/45) split layout engine.

use std::{path::PathBuf, rc::Rc};

use core_protocol::{
    DrawerLayoutConfig, LayoutConfig, LayoutConfigError, LayoutConfigLoadResult,
    MAX_DRAWER_TERMINAL_RATIO, MAX_TWO_PANE_LEFT_RATIO, MIN_DRAWER_TERMINAL_RATIO,
    MIN_THREE_PANE_CENTER_RATIO, MIN_THREE_PANE_LEFT_RATIO, MIN_THREE_PANE_RIGHT_RATIO,
    MIN_TWO_PANE_LEFT_RATIO, WorkspaceLayoutConfig,
};
use dioxus::{html::input_data::MouseButton, prelude::*};

use crate::{
    chrome::InputMode, inspection_drawer::DrawerView, ticket_navigation::stop_activation_keydown,
};

pub const SPLITTER_TRACK_PX: f64 = 6.0;
pub const MIN_TWO_PANE_WIDTH_PX: f64 = 200.0;
pub const MIN_THREE_PANE_SIDE_WIDTH_PX: f64 = 180.0;
pub const MIN_THREE_PANE_CENTER_WIDTH_PX: f64 = 260.0;
pub const MIN_DRAWER_PANE_HEIGHT_PX: f64 = 96.0;
pub const KEYBOARD_STEP_RATIO: f64 = 0.02;
pub const KEYBOARD_LARGE_STEP_RATIO: f64 = 0.05;

pub const SPLIT_HANDLE_COL_CLASS: &str = "split-handle split-handle-col relative z-10 h-full items-center justify-center bg-zinc-800 hover:bg-indigo-500 focus-visible:outline focus-visible:outline-1 focus-visible:-outline-offset-1 focus-visible:outline-indigo-400";
pub const SPLIT_HANDLE_ROW_CLASS: &str = "split-handle split-handle-row relative z-10 w-full items-center justify-center bg-zinc-800 hover:bg-indigo-500 focus-visible:outline focus-visible:outline-1 focus-visible:-outline-offset-1 focus-visible:outline-indigo-400";
pub const SPLIT_HANDLE_ACTIVE_CLASS: &str = "bg-indigo-600";
pub const SPLIT_DRAGGING_CLASS: &str = "split-dragging";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceColumns {
    Single,
    TwoPane,
    ThreePane,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitterKind {
    WorkspaceTwoPane,
    WorkspaceThreePaneLeft,
    WorkspaceThreePaneRight,
    DrawerVertical,
}

impl SplitterKind {
    pub const fn aria_orientation(self) -> &'static str {
        match self {
            Self::WorkspaceTwoPane
            | Self::WorkspaceThreePaneLeft
            | Self::WorkspaceThreePaneRight => "vertical",
            Self::DrawerVertical => "horizontal",
        }
    }

    pub const fn element_id(self) -> &'static str {
        match self {
            Self::WorkspaceTwoPane => "workspace-splitter-primary",
            Self::WorkspaceThreePaneLeft => "workspace-splitter-left",
            Self::WorkspaceThreePaneRight => "workspace-splitter-right",
            Self::DrawerVertical => "drawer-splitter",
        }
    }

    pub const fn aria_label(self) -> &'static str {
        match self {
            Self::WorkspaceTwoPane => "Resize ticket board and inspection drawer",
            Self::WorkspaceThreePaneLeft => "Resize ticket board and center pane",
            Self::WorkspaceThreePaneRight => "Resize center pane and telemetry panel",
            Self::DrawerVertical => "Resize terminal and git diff panes",
        }
    }

    const fn track_count(self) -> f64 {
        match self {
            Self::WorkspaceThreePaneLeft | Self::WorkspaceThreePaneRight => 2.0,
            Self::WorkspaceTwoPane | Self::DrawerVertical => 1.0,
        }
    }

    const fn class_name(self) -> &'static str {
        match self {
            Self::WorkspaceTwoPane
            | Self::WorkspaceThreePaneLeft
            | Self::WorkspaceThreePaneRight => SPLIT_HANDLE_COL_CLASS,
            Self::DrawerVertical => SPLIT_HANDLE_ROW_CLASS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitterAria {
    pub orientation: &'static str,
    pub value_now: u8,
    pub value_min: u8,
    pub value_max: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ActiveDrag {
    pub splitter: SplitterKind,
    pub pointer_id: i32,
    pub start_client_pos: f64,
    pub start_config: LayoutConfig,
    pub container_extent_px: Option<f64>,
}

/// Shared signal bumped when a split resize settles (drag end, keyboard commit, or reset)
/// so `Vt100TerminalCanvas` performs a final `get_client_rect` measurement sync.
#[derive(Clone, Copy, PartialEq)]
pub struct LayoutResizeSync(pub Signal<u64>);

impl LayoutResizeSync {
    pub fn trigger(&mut self) {
        let next = self.0.peek().wrapping_add(1);
        self.0.set(next);
    }
}

type LayoutLoader = Rc<dyn Fn() -> LayoutConfigLoadResult>;
type LayoutSaver = Rc<dyn Fn(LayoutConfig) -> Result<(), LayoutConfigError>>;

#[derive(Clone)]
pub struct LayoutStorage {
    load: LayoutLoader,
    save: LayoutSaver,
}

impl LayoutStorage {
    pub fn native() -> Self {
        #[cfg(feature = "desktop")]
        if try_consume_context::<dioxus::desktop::DesktopContext>().is_some()
            && let Some(home) = std::env::home_dir()
        {
            return Self::for_home(home);
        }
        Self::from_fns(LayoutConfigLoadResult::default, |_| Ok(()))
    }

    pub fn for_home(home: PathBuf) -> Self {
        let load_home = home.clone();
        Self::from_fns(
            move || core_protocol::load_layout_config(&load_home),
            move |config| core_protocol::save_layout_config(&home, &config),
        )
    }

    pub fn from_fns<L, S>(load: L, save: S) -> Self
    where
        L: Fn() -> LayoutConfigLoadResult + 'static,
        S: Fn(LayoutConfig) -> Result<(), LayoutConfigError> + 'static,
    {
        Self {
            load: Rc::new(load),
            save: Rc::new(save),
        }
    }

    pub fn load(&self) -> LayoutConfigLoadResult {
        (self.load)()
    }

    pub fn save(&self, config: LayoutConfig) -> Result<(), LayoutConfigError> {
        (self.save)(config.clamped())
    }
}

/// Optional right-hand workspace panel slot (used by upcoming telemetry panels AFM-69..AFM-72).
pub type RightPanelRenderer = Rc<dyn Fn(Option<&str>) -> Option<Element>>;

#[derive(Clone)]
pub struct WorkspaceRightPanel(pub RightPanelRenderer);

impl WorkspaceRightPanel {
    pub fn new<F>(render: F) -> Self
    where
        F: Fn(Option<&str>) -> Option<Element> + 'static,
    {
        Self(Rc::new(render))
    }
}

pub fn format_fr(ratio: f64) -> String {
    let pct = (ratio * 10_000.0).round() / 100.0;
    let formatted = format!("{pct:.2}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed}fr")
}

pub fn workspace_grid_style(
    columns: WorkspaceColumns,
    config: WorkspaceLayoutConfig,
) -> Option<String> {
    match columns {
        WorkspaceColumns::Single => None,
        WorkspaceColumns::TwoPane => {
            let (left, right) = config.two_pane_ratios();
            Some(format!(
                "--workspace-left: {}; --workspace-right: {};",
                format_fr(left),
                format_fr(right)
            ))
        }
        WorkspaceColumns::ThreePane => {
            let (left, center, right) = config.three_pane_ratios();
            Some(format!(
                "--workspace-left: {}; --workspace-center: {}; --workspace-right: {};",
                format_fr(left),
                format_fr(center),
                format_fr(right)
            ))
        }
    }
}

pub fn drawer_grid_style(view: DrawerView, config: DrawerLayoutConfig) -> Option<String> {
    match view {
        DrawerView::Split => {
            let (terminal, diff) = config.ratios();
            Some(format!(
                "--drawer-terminal: {}; --drawer-diff: {};",
                format_fr(terminal),
                format_fr(diff)
            ))
        }
        DrawerView::Terminal | DrawerView::Diff => None,
    }
}

fn usable_extent(kind: SplitterKind, container_extent_px: Option<f64>) -> Option<f64> {
    let extent = container_extent_px?;
    if !extent.is_finite() {
        return None;
    }
    let usable = extent - kind.track_count() * SPLITTER_TRACK_PX;
    (usable > 0.0).then_some(usable)
}

fn safe_two_bounds(min_ratio: f64, max_ratio: f64, min_px: f64, usable: Option<f64>) -> (f64, f64) {
    let Some(usable) = usable else {
        return (min_ratio, max_ratio);
    };
    let min_from_px = min_px / usable;
    if min_from_px * 2.0 >= 1.0 {
        return (min_ratio, max_ratio);
    }
    let low = min_ratio.max(min_from_px);
    let high = max_ratio.min(1.0 - min_from_px);
    if low <= high {
        (low, high)
    } else {
        (min_ratio, max_ratio)
    }
}

fn three_pane_min_ratios(usable: Option<f64>) -> (f64, f64, f64) {
    let defaults = (
        MIN_THREE_PANE_LEFT_RATIO,
        MIN_THREE_PANE_CENTER_RATIO,
        MIN_THREE_PANE_RIGHT_RATIO,
    );
    let Some(usable) = usable else {
        return defaults;
    };
    let side_px = MIN_THREE_PANE_SIDE_WIDTH_PX / usable;
    let center_px = MIN_THREE_PANE_CENTER_WIDTH_PX / usable;
    let left = MIN_THREE_PANE_LEFT_RATIO.max(side_px);
    let center = MIN_THREE_PANE_CENTER_RATIO.max(center_px);
    let right = MIN_THREE_PANE_RIGHT_RATIO.max(side_px);
    if left + center + right <= 1.0 {
        (left, center, right)
    } else {
        defaults
    }
}

/// Returns `(min_pos, max_pos)` in `[0.0, 1.0]` combining ratio limits and pixel minimums.
pub fn effective_bounds(
    kind: SplitterKind,
    config: LayoutConfig,
    container_extent_px: Option<f64>,
) -> (f64, f64) {
    let clamped = config.clamped();
    let usable = usable_extent(kind, container_extent_px);
    match kind {
        SplitterKind::WorkspaceTwoPane => safe_two_bounds(
            MIN_TWO_PANE_LEFT_RATIO,
            MAX_TWO_PANE_LEFT_RATIO,
            MIN_TWO_PANE_WIDTH_PX,
            usable,
        ),
        SplitterKind::DrawerVertical => safe_two_bounds(
            MIN_DRAWER_TERMINAL_RATIO,
            MAX_DRAWER_TERMINAL_RATIO,
            MIN_DRAWER_PANE_HEIGHT_PX,
            usable,
        ),
        SplitterKind::WorkspaceThreePaneLeft => {
            let (min_left, min_center, _) = three_pane_min_ratios(usable);
            let right = clamped.workspace.three_pane_right_ratio;
            let max_pos = (1.0 - min_center - right).max(min_left);
            (min_left, max_pos.min(1.0))
        }
        SplitterKind::WorkspaceThreePaneRight => {
            let (_, min_center, min_right) = three_pane_min_ratios(usable);
            let left = clamped.workspace.three_pane_left_ratio;
            let min_pos = (left + min_center).min(1.0 - min_right);
            (min_pos.max(0.0), 1.0 - min_right)
        }
    }
}

fn current_position(kind: SplitterKind, config: LayoutConfig) -> f64 {
    let clamped = config.clamped();
    match kind {
        SplitterKind::WorkspaceTwoPane => clamped.workspace.two_pane_left_ratio,
        SplitterKind::WorkspaceThreePaneLeft => clamped.workspace.three_pane_left_ratio,
        SplitterKind::WorkspaceThreePaneRight => 1.0 - clamped.workspace.three_pane_right_ratio,
        SplitterKind::DrawerVertical => clamped.drawer.terminal_ratio,
    }
}

fn set_position(
    kind: SplitterKind,
    mut config: LayoutConfig,
    position: f64,
    container_extent_px: Option<f64>,
) -> LayoutConfig {
    let (min_pos, max_pos) = effective_bounds(kind, config, container_extent_px);
    let clamped_pos = position.clamp(min_pos, max_pos);
    match kind {
        SplitterKind::WorkspaceTwoPane => config.workspace.set_two_pane_left(clamped_pos),
        SplitterKind::WorkspaceThreePaneLeft => config.workspace.set_three_pane_left(clamped_pos),
        SplitterKind::WorkspaceThreePaneRight => {
            config.workspace.set_three_pane_right(1.0 - clamped_pos);
        }
        SplitterKind::DrawerVertical => config.drawer.set_terminal_ratio(clamped_pos),
    }
    config.clamped()
}

fn to_percent(ratio: f64) -> u8 {
    (ratio * 100.0).round().clamp(0.0, 100.0) as u8
}

pub fn splitter_aria(
    kind: SplitterKind,
    config: LayoutConfig,
    container_extent_px: Option<f64>,
) -> SplitterAria {
    let (min_pos, max_pos) = effective_bounds(kind, config, container_extent_px);
    let pos = current_position(kind, config).clamp(min_pos, max_pos);
    SplitterAria {
        orientation: kind.aria_orientation(),
        value_now: to_percent(pos),
        value_min: to_percent(min_pos),
        value_max: to_percent(max_pos),
    }
}

pub fn apply_splitter_drag(drag: ActiveDrag, client_pos: f64) -> LayoutConfig {
    if !client_pos.is_finite() || !drag.start_client_pos.is_finite() {
        return drag.start_config.clamped();
    }
    let Some(usable) = usable_extent(drag.splitter, drag.container_extent_px) else {
        return drag.start_config.clamped();
    };
    let start_pos = current_position(drag.splitter, drag.start_config);
    let next_pos = start_pos + (client_pos - drag.start_client_pos) / usable;
    set_position(
        drag.splitter,
        drag.start_config,
        next_pos,
        drag.container_extent_px,
    )
}

pub fn apply_splitter_key(
    kind: SplitterKind,
    config: LayoutConfig,
    key: &Key,
    modifiers: Modifiers,
    container_extent_px: Option<f64>,
) -> Option<LayoutConfig> {
    if modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::META) {
        return None;
    }
    let step = if modifiers.contains(Modifiers::SHIFT) {
        KEYBOARD_LARGE_STEP_RATIO
    } else {
        KEYBOARD_STEP_RATIO
    };
    let (min_pos, max_pos) = effective_bounds(kind, config, container_extent_px);
    let current = current_position(kind, config);
    let next_pos = match (kind, key) {
        (_, Key::Home) => min_pos,
        (_, Key::End) => max_pos,
        (
            SplitterKind::WorkspaceTwoPane
            | SplitterKind::WorkspaceThreePaneLeft
            | SplitterKind::WorkspaceThreePaneRight,
            Key::ArrowLeft,
        )
        | (SplitterKind::DrawerVertical, Key::ArrowUp) => current - step,
        (
            SplitterKind::WorkspaceTwoPane
            | SplitterKind::WorkspaceThreePaneLeft
            | SplitterKind::WorkspaceThreePaneRight,
            Key::ArrowRight,
        )
        | (SplitterKind::DrawerVertical, Key::ArrowDown) => current + step,
        _ => return None,
    };
    Some(set_position(kind, config, next_pos, container_extent_px))
}

pub fn reset_splitter(kind: SplitterKind, mut config: LayoutConfig) -> LayoutConfig {
    match kind {
        SplitterKind::WorkspaceTwoPane => config.workspace.reset_two_pane(),
        SplitterKind::WorkspaceThreePaneLeft | SplitterKind::WorkspaceThreePaneRight => {
            config.workspace.reset_three_pane();
        }
        SplitterKind::DrawerVertical => config.drawer.reset(),
    }
    config.clamped()
}

#[cfg(feature = "desktop")]
pub fn capture_pointer(element_id: &str, pointer_id: i32) {
    if let Some(desktop) = try_consume_context::<dioxus::desktop::DesktopContext>() {
        let _ = desktop.webview.evaluate_script(&format!(
            "document.getElementById({element_id:?})?.setPointerCapture?.({pointer_id});"
        ));
    }
}

#[cfg(not(feature = "desktop"))]
pub fn capture_pointer(_element_id: &str, _pointer_id: i32) {}

#[component]
pub fn SplitHandle(
    kind: SplitterKind,
    config: LayoutConfig,
    container_extent_px: Option<f64>,
    #[props(default)] active: bool,
    on_drag_start: EventHandler<(SplitterKind, PointerEvent)>,
    on_key_commit: EventHandler<LayoutConfig>,
    on_reset: EventHandler<LayoutConfig>,
) -> Element {
    let aria = splitter_aria(kind, config, container_extent_px);
    let class = if active {
        format!("{} {SPLIT_HANDLE_ACTIVE_CLASS}", kind.class_name())
    } else {
        kind.class_name().to_owned()
    };

    rsx! {
        div {
            id: "{kind.element_id()}",
            role: "separator",
            tabindex: "0",
            aria_label: "{kind.aria_label()}",
            aria_orientation: "{aria.orientation}",
            aria_valuenow: "{aria.value_now}",
            aria_valuemin: "{aria.value_min}",
            aria_valuemax: "{aria.value_max}",
            class: "{class}",
            onpointerdown: move |event: PointerEvent| {
                if event
                    .trigger_button()
                    .is_some_and(|button| button != MouseButton::Primary)
                {
                    return;
                }
                event.prevent_default();
                event.stop_propagation();
                capture_pointer(kind.element_id(), event.data().pointer_id());
                on_drag_start.call((kind, event));
            },
            ondoubleclick: move |event: MouseEvent| {
                event.prevent_default();
                event.stop_propagation();
                on_reset.call(reset_splitter(kind, config));
            },
            onkeydown: move |event: KeyboardEvent| {
                if try_consume_context::<Signal<InputMode>>()
                    .is_some_and(|mode| *mode.peek() == InputMode::PtyPassthrough)
                {
                    return;
                }
                if let Some(next) = apply_splitter_key(
                    kind,
                    config,
                    &event.key(),
                    event.modifiers(),
                    container_extent_px,
                ) {
                    event.prevent_default();
                    event.stop_propagation();
                    on_key_commit.call(next);
                } else {
                    stop_activation_keydown(event);
                }
            },
        }
    }
}
