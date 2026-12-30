use std::{borrow::Cow, ffi::OsString, rc::Rc};

use core_protocol::{LayoutConfig, TaskTicket, Vt100Snapshot};
use dioxus::prelude::*;

use crate::{
    badges::TicketStatusBadge,
    chrome::InputMode,
    fleet_state::ProjectSnapshot,
    layout_split::{
        ActiveDrag, LayoutResizeSync, SPLIT_DRAGGING_CLASS, SplitHandle, SplitterKind,
        apply_splitter_drag, drawer_grid_style,
    },
    ticket_navigation::{has_activation_modifiers, is_activation_key, stop_activation_keydown},
    viewport_stream::ViewportStreamStatus,
};

pub const DRAWER_SHELL_CLASS: &str = "flex min-h-0 min-w-0 flex-col overflow-hidden border-t border-zinc-800 bg-zinc-900/90 md:border-l md:border-t-0";
pub const DRAWER_TOOLBAR_CLASS: &str = "shrink-0 border-b border-zinc-800 px-3 py-2 sm:px-4";
pub const DRAWER_CLOSE_BUTTON_CLASS: &str =
    "rounded px-2 py-1 text-zinc-400 hover:bg-zinc-800 hover:text-zinc-100";
pub const DRAWER_VIEW_GROUP_CLASS: &str =
    "inline-flex flex-wrap gap-1 rounded-md border border-zinc-800 p-1";
pub const DRAWER_VIEW_TAB_CLASS: &str = "rounded px-2 py-1 text-xs text-zinc-400 hover:bg-zinc-800 aria-pressed:bg-zinc-800 aria-pressed:text-zinc-100";
pub const DRAWER_MODE_BADGE_CLASS: &str =
    "rounded border border-zinc-700 px-2 py-1 font-mono text-xs uppercase text-zinc-300";
pub const DRAWER_PASSTHROUGH_BADGE_CLASS: &str = "rounded border border-emerald-500/30 bg-emerald-500/15 px-2 py-1 font-mono text-xs uppercase text-emerald-300";
pub const DRAWER_PANES_SPLIT_CLASS: &str =
    "grid min-h-0 min-w-0 flex-1 overflow-hidden drawer-split-panes";
pub const DRAWER_PANES_SINGLE_CLASS: &str =
    "grid min-h-0 min-w-0 flex-1 grid-rows-1 overflow-hidden";
pub const DRAWER_PLACEHOLDER_PANE_CLASS: &str =
    "min-h-0 min-w-0 overflow-auto p-3 font-mono text-xs text-zinc-400";
pub const DRAWER_DIFF_PLACEHOLDER_CLASS: &str = "border-t border-zinc-800";
pub const DRAWER_FOOTER_CLASS: &str = "shrink-0 border-t border-zinc-800 bg-zinc-900 p-2 sm:px-4";

pub const fn mode_badge_class(mode: InputMode) -> &'static str {
    match mode {
        InputMode::PtyPassthrough => DRAWER_PASSTHROUGH_BADGE_CLASS,
        InputMode::Normal | InputMode::ModalOpen => DRAWER_MODE_BADGE_CLASS,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DrawerView {
    #[default]
    Split,
    Terminal,
    Diff,
}

impl DrawerView {
    pub const ALL: [Self; 3] = [Self::Split, Self::Terminal, Self::Diff];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Split => "Split View",
            Self::Terminal => "Terminal",
            Self::Diff => "Git Diff",
        }
    }

    pub const fn data_view(self) -> &'static str {
        match self {
            Self::Split => "split",
            Self::Terminal => "terminal",
            Self::Diff => "diff",
        }
    }

    pub const fn panes_class(self) -> &'static str {
        match self {
            Self::Split => DRAWER_PANES_SPLIT_CLASS,
            Self::Terminal | Self::Diff => DRAWER_PANES_SINGLE_CLASS,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DrawerKeyAction {
    Ignore,
    Open(String),
    Close,
}

pub fn evaluate_drawer_key(
    mode: InputMode,
    key: &Key,
    modifiers: Modifiers,
    in_text_input: bool,
    selected_ticket: Option<&str>,
    inspected_ticket: Option<&str>,
) -> DrawerKeyAction {
    if mode != InputMode::Normal || in_text_input || has_activation_modifiers(modifiers) {
        return DrawerKeyAction::Ignore;
    }
    if *key == Key::Escape && inspected_ticket.is_some() {
        return DrawerKeyAction::Close;
    }
    if is_activation_key(key)
        && let Some(id) = selected_ticket
    {
        return if inspected_ticket == Some(id) {
            DrawerKeyAction::Close
        } else {
            DrawerKeyAction::Open(id.to_owned())
        };
    }
    DrawerKeyAction::Ignore
}

pub fn worktree_display(ticket: &TaskTicket) -> String {
    ticket.worktree_path.as_ref().map_or_else(
        || "Worktree unavailable".into(),
        |path| path.to_string_lossy().into_owned(),
    )
}

/// Reconcile the drawer against a project snapshot. A missing snapshot means
/// control IPC is offline or has yet to replay its project.
pub fn reconcile_project_change(
    last_project_path: &mut Option<String>,
    snapshot: Option<&ProjectSnapshot>,
    inspected_ticket: &mut Option<String>,
) -> bool {
    let Some(snapshot) = snapshot else {
        return false;
    };
    let path = snapshot.project.as_ref().map(|project| &project.path);
    let changed = last_project_path
        .as_ref()
        .is_some_and(|previous| Some(previous) != path);
    *last_project_path = path.cloned();
    changed && inspected_ticket.take().is_some()
}

#[derive(Clone)]
pub struct InspectionContext {
    /// Native control endpoint for ticket-scoped commands.
    pub endpoint: OsString,
    pub inspected_ticket: ReadSignal<Option<String>>,
    pub view: Signal<DrawerView>,
    pub snapshot: ReadSignal<Option<Vt100Snapshot>>,
    pub stream_status: ReadSignal<ViewportStreamStatus>,
}

#[component]
pub fn DrawerToolbar(
    ticket_id: String,
    ticket: Option<TaskTicket>,
    mode: InputMode,
    view: DrawerView,
    on_view_change: EventHandler<DrawerView>,
    on_close: EventHandler<()>,
    #[props(default)] daemon_connected: bool,
) -> Element {
    let title = ticket.as_ref().map_or(ticket_id.clone(), |ticket| {
        format!("{ticket_id} · {}", ticket.title)
    });
    let path = ticket.as_ref().map_or_else(
        || {
            if daemon_connected {
                "Ticket unavailable".into()
            } else {
                "Daemon disconnected".into()
            }
        },
        worktree_display,
    );
    rsx! {
        div { class: "{DRAWER_TOOLBAR_CLASS}",
            div { class: "flex items-center gap-2",
                h2 { id: "drawer-heading", tabindex: "-1", class: "flex-1 font-semibold", "Inspection drawer" }
                if let Some(ticket) = &ticket {
                    TicketStatusBadge { lane: ticket.lane.clone(), detached: ticket.detached }
                }
                button {
                    id: "drawer-close",
                    r#type: "button",
                    aria_label: "Close inspection drawer",
                    class: "{DRAWER_CLOSE_BUTTON_CLASS}",
                    onclick: move |_| on_close.call(()),
                    "×"
                }
            }
            p { id: "drawer-ticket", class: "truncate font-medium", "{title}" }
            p { id: "drawer-path", title: "{path}", class: "truncate font-mono text-xs text-zinc-400", "{path}" }
            div { class: "mt-2 flex flex-wrap items-center justify-between gap-2",
                div { role: "group", aria_label: "Drawer layout", class: "{DRAWER_VIEW_GROUP_CLASS}",
                    for tab in DrawerView::ALL {
                        button {
                            key: "{tab.data_view()}",
                            r#type: "button",
                            "data-view": "{tab.data_view()}",
                            aria_pressed: "{view == tab}",
                            class: "{DRAWER_VIEW_TAB_CLASS}",
                            onclick: move |_| on_view_change.call(tab),
                            "{tab.label()}"
                        }
                    }
                }
                span { id: "drawer-input-mode", class: "{mode_badge_class(mode)}", "{mode.label()}" }
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct DrawerSplitContext {
    pub config: Signal<LayoutConfig>,
    pub container_height_px: Signal<Option<f64>>,
    pub active_drag: Signal<Option<ActiveDrag>>,
    pub on_drag_start: EventHandler<(SplitterKind, PointerEvent)>,
    pub on_commit: EventHandler<LayoutConfig>,
}

#[component]
pub(crate) fn DrawerSplitSeparator() -> Element {
    let Some(split) = try_use_context::<DrawerSplitContext>() else {
        return rsx! {};
    };
    let active = split
        .active_drag
        .read()
        .is_some_and(|drag| drag.splitter == SplitterKind::DrawerVertical);
    rsx! {
        SplitHandle {
            kind: SplitterKind::DrawerVertical,
            config: (split.config)(),
            container_extent_px: (split.container_height_px)(),
            active,
            on_drag_start: split.on_drag_start,
            on_key_commit: split.on_commit,
            on_reset: split.on_commit,
        }
    }
}

/// The body occupies the view's pane grid. The optional footer sits below it.
#[component]
pub fn InspectionDrawer(
    ticket_id: String,
    ticket: Option<TaskTicket>,
    endpoint: OsString,
    mode: InputMode,
    snapshot: ReadSignal<Option<Vt100Snapshot>>,
    stream_status: ReadSignal<ViewportStreamStatus>,
    view: DrawerView,
    on_view_change: EventHandler<DrawerView>,
    on_close: EventHandler<()>,
    daemon_connected: bool,
    body: Option<Element>,
    footer: Option<Element>,
    #[props(default)] layout_config: Option<Signal<LayoutConfig>>,
    #[props(default)] on_layout_commit: Option<EventHandler<LayoutConfig>>,
) -> Element {
    let local_config = use_signal(LayoutConfig::default);
    let mut config = layout_config.unwrap_or(local_config);
    let mut panes_height_px = use_signal(|| None::<f64>);
    let mut panes_element = use_signal(|| None::<Rc<MountedData>>);
    let mut active_drag = use_signal(|| None::<ActiveDrag>);
    let resize_sync = try_use_context::<LayoutResizeSync>();

    let commit = use_callback(move |next: LayoutConfig| {
        let clamped = next.clamped();
        config.set(clamped);
        if let Some(handler) = on_layout_commit {
            handler.call(clamped);
        } else if let Some(mut sync) = resize_sync {
            sync.trigger();
        }
    });
    let on_drag_start = use_callback(move |(splitter, event): (SplitterKind, PointerEvent)| {
        active_drag.set(Some(ActiveDrag {
            splitter,
            pointer_id: event.data().pointer_id(),
            start_client_pos: event.data().client_coordinates().y,
            start_config: *config.peek(),
            container_extent_px: *panes_height_px.peek(),
        }));
    });
    use_context_provider(|| DrawerSplitContext {
        config,
        container_height_px: panes_height_px,
        active_drag,
        on_drag_start,
        on_commit: commit,
    });

    let panes_class = if active_drag().is_some() {
        format!("{} {SPLIT_DRAGGING_CLASS}", view.panes_class())
    } else {
        view.panes_class().to_owned()
    };
    let panes_style = drawer_grid_style(view, config().drawer);

    rsx! {
        aside {
            id: "inspection-drawer",
            aria_labelledby: "drawer-heading",
            class: "{DRAWER_SHELL_CLASS}",
            onkeydown: stop_activation_keydown,
            DrawerToolbar { ticket_id: ticket_id.clone(), ticket, mode, view, on_view_change, on_close, daemon_connected }
            div {
                id: "drawer-panes",
                "data-view": "{view.data_view()}",
                "data-ticket-id": "{ticket_id}",
                class: "{panes_class}",
                style: panes_style,
                onmounted: move |event: MountedEvent| {
                    let element = event.data();
                    panes_element.set(Some(element.clone()));
                    spawn(async move {
                        if let Ok(rect) = element.get_client_rect().await
                            && rect.height().is_finite()
                            && rect.height() > 0.0
                        {
                            panes_height_px.set(Some(rect.height()));
                        }
                    });
                },
                onresize: move |event: ResizeEvent| {
                    let data = event.data();
                    if let Ok(size) = data
                        .get_content_box_size()
                        .or_else(|_| data.get_border_box_size())
                        && size.height.is_finite()
                        && size.height > 0.0
                    {
                        panes_height_px.set(Some(size.height));
                    }
                },
                onpointermove: move |event: PointerEvent| {
                    let Some(drag) = *active_drag.peek() else {
                        return;
                    };
                    if drag.pointer_id != event.data().pointer_id() {
                        return;
                    }
                    event.prevent_default();
                    let next = apply_splitter_drag(drag, event.data().client_coordinates().y);
                    config.set(next);
                },
                onpointerup: move |event: PointerEvent| {
                    let Some(drag) = *active_drag.peek() else {
                        return;
                    };
                    if drag.pointer_id != event.data().pointer_id() {
                        return;
                    }
                    active_drag.set(None);
                    let final_config = apply_splitter_drag(drag, event.data().client_coordinates().y);
                    if final_config != drag.start_config {
                        commit.call(final_config);
                    } else if let Some(mut sync) = resize_sync {
                        sync.trigger();
                    }
                },
                onpointercancel: move |event: PointerEvent| {
                    let Some(drag) = *active_drag.peek() else {
                        return;
                    };
                    if drag.pointer_id != event.data().pointer_id() {
                        return;
                    }
                    active_drag.set(None);
                    let current = config.peek().clamped();
                    if current != drag.start_config {
                        commit.call(current);
                    } else if let Some(mut sync) = resize_sync {
                        sync.trigger();
                    }
                },
                if let Some(content) = body {
                    {content}
                } else {
                    DrawerPlaceholder { view, snapshot, stream_status, daemon_connected }
                }
            }
            if let Some(footer) = footer {
                div { id: "drawer-footer", class: "{DRAWER_FOOTER_CLASS}", {footer} }
            }
        }
    }
}

pub(crate) fn stream_notice(
    connected: bool,
    status: &ViewportStreamStatus,
) -> Option<Cow<'static, str>> {
    if !connected {
        return Some("Daemon disconnected".into());
    }
    Some(match status {
        ViewportStreamStatus::Idle | ViewportStreamStatus::Connecting => "Connecting…".into(),
        ViewportStreamStatus::Live => return None,
        ViewportStreamStatus::Closed => "Viewport stream closed".into(),
        ViewportStreamStatus::Error(message) => format!("Viewport error: {message}").into(),
    })
}

#[component]
pub(crate) fn DrawerDiffPane(view: DrawerView) -> Element {
    let diff_border = if view == DrawerView::Split {
        DRAWER_DIFF_PLACEHOLDER_CLASS
    } else {
        ""
    };
    rsx! {
        div {
            id: "drawer-diff-pane",
            class: "{DRAWER_PLACEHOLDER_PANE_CLASS} {diff_border}",
            "Git diff unavailable"
        }
    }
}

#[component]
fn DrawerPlaceholder(
    view: DrawerView,
    snapshot: ReadSignal<Option<Vt100Snapshot>>,
    stream_status: ReadSignal<ViewportStreamStatus>,
    daemon_connected: bool,
) -> Element {
    rsx! {
        if view != DrawerView::Diff {
            div { id: "drawer-terminal-pane", class: "{DRAWER_PLACEHOLDER_PANE_CLASS}", role: "status",
                if let Some(message) = stream_notice(daemon_connected, &stream_status.read()) {
                    "{message}"
                } else {
                    "Live viewport"
                    if let Some(frame) = snapshot.read().as_ref() {
                        " · {frame.rows.len()} rows"
                    }
                }
            }
        }
        if view == DrawerView::Split {
            DrawerSplitSeparator {}
        }
        if view != DrawerView::Terminal {
            DrawerDiffPane { view }
        }
    }
}
