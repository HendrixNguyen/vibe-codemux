mod model;

use std::collections::BTreeMap;

use core_protocol::{TaskTicket, TicketLane};
use dioxus::prelude::*;

use crate::badges::{DetachedBadge, FAILED_TEXT, LaneBadge, LaneBadgeKind};
use crate::ticket_navigation::stop_activation_keydown;

pub use model::{ActiveLane, BoardView, toggle_collapsed};

pub const BOARD_SCROLL_CLASS: &str = "min-h-0 min-w-0 flex-1 overflow-x-auto overflow-y-auto";
pub const TICKET_ITEM_CLASS: &str = "ticket-lane-item border-b border-zinc-800/80";

/// Props forwarded to each row, including rows in the Failed section.
#[derive(Clone, PartialEq)]
pub struct TicketRowProps {
    pub ticket_id: String,
    pub tickets: ReadSignal<BTreeMap<String, TaskTicket>>,
    pub selected_ticket: ReadSignal<Option<String>>,
    pub on_select: EventHandler<String>,
}

impl ActiveLane {
    pub const fn label(self) -> &'static str {
        self.badge().label()
    }

    pub const fn badge(self) -> LaneBadgeKind {
        match self {
            Self::NeedsYou => LaneBadgeKind::NeedsYou,
            Self::InReview => LaneBadgeKind::InReview,
            Self::Working => LaneBadgeKind::Working,
            Self::ReadyToMerge => LaneBadgeKind::ReadyToMerge,
        }
    }
}

#[component]
pub fn TicketBoard(
    tickets: ReadSignal<BTreeMap<String, TaskTicket>>,
    selected_ticket: ReadSignal<Option<String>>,
    on_select: EventHandler<String>,
    #[props(default)] filter: Option<Signal<Option<ActiveLane>>>,
    #[props(default)] collapsed: Option<Signal<[bool; 4]>>,
    #[props(default)] on_visible_change: Option<EventHandler<Vec<String>>>,
    #[props(default)] render_row: Option<Callback<TicketRowProps, Element>>,
) -> Element {
    let default_filter = use_signal(|| None);
    let mut filter = filter.unwrap_or(default_filter);
    let default_collapsed = use_signal(|| [false; 4]);
    let collapsed = collapsed.unwrap_or(default_collapsed);
    let projection = use_memo(move || BoardView::from_tickets(&tickets.read()));
    let visible = use_memo(move || projection.read().visible_ticket_ids(filter(), collapsed()));
    use_effect(move || {
        let ids = visible();
        if let Some(on_visible_change) = on_visible_change {
            on_visible_change.call(ids);
        }
    });

    let board = projection.read();
    let selected = filter();
    let detached = board.detached(selected);
    let failed = board.failures(selected);
    rsx! {
        section {
            "aria-label": "Ticket table",
            class: "{BOARD_SCROLL_CLASS}",
            LaneFilterBar {
                active: selected,
                board: board.clone(),
                on_select: move |lane| filter.set(lane),
            }
            for lane in board.lanes(selected) {
                TicketLaneSection {
                    key: "{lane.index()}",
                    lane,
                    ids: board.tickets(lane).to_vec(),
                    tickets,
                    selected_ticket,
                    on_select,
                    render_row,
                    collapsed,
                }
            }
            if !detached.is_empty() {
                section { "aria-labelledby": "ticket-board-detached",
                    h2 { id: "ticket-board-detached", class: "flex items-center gap-2 px-3 py-2",
                        DetachedBadge {}
                        span { class: "font-mono text-xs tabular-nums text-zinc-400", "{detached.len()}" }
                    }
                    ul {
                        TicketBoardRows { ids: detached.to_vec(), tickets, selected_ticket, on_select, render_row }
                    }
                }
            }
            if !failed.is_empty() {
                section { "aria-labelledby": "ticket-board-failed",
                    h2 { id: "ticket-board-failed", class: "flex items-center gap-2 px-3 py-2",
                        LaneBadge { kind: LaneBadgeKind::Failed }
                        span { class: "font-mono text-xs tabular-nums text-zinc-400", "{failed.len()}" }
                    }
                    ul {
                        TicketBoardRows { ids: failed.to_vec(), tickets, selected_ticket, on_select, render_row }
                    }
                }
            }
        }
    }
}

#[component]
fn LaneFilterBar(
    active: Option<ActiveLane>,
    board: BoardView,
    on_select: EventHandler<Option<ActiveLane>>,
) -> Element {
    let options = std::iter::once(None).chain(ActiveLane::ORDER.map(Some));
    rsx! {
        div {
            role: "group",
            "aria-label": "Filter tickets by lane",
            class: "flex flex-wrap gap-1 border-b border-zinc-800/80 bg-zinc-900/90 px-3 py-2",
            onkeydown: stop_activation_keydown,
            for lane in options {
                {
                    let (label, count) = match lane {
                        Some(lane) => (lane.label(), board.tickets(lane).len()),
                        None => ("All", board.total()),
                    };
                    let pressed = active == lane;
                    rsx! {
                        button {
                            key: "{label}",
                            r#type: "button",
                            "aria-pressed": "{pressed}",
                            class: "rounded border border-transparent px-2 py-1 text-xs text-zinc-300 hover:bg-zinc-800 aria-pressed:border-indigo-400/50 aria-pressed:bg-zinc-800 aria-pressed:text-zinc-100",
                            onclick: move |_| on_select.call(lane),
                            "{label} "
                            span { class: "font-mono tabular-nums", "{count}" }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn TicketLaneSection(
    lane: ActiveLane,
    ids: Vec<String>,
    tickets: ReadSignal<BTreeMap<String, TaskTicket>>,
    selected_ticket: ReadSignal<Option<String>>,
    on_select: EventHandler<String>,
    render_row: Option<Callback<TicketRowProps, Element>>,
    mut collapsed: Signal<[bool; 4]>,
) -> Element {
    let index = lane.index();
    let expanded = !collapsed.read()[index];
    let chevron = if expanded { "▾" } else { "▸" };
    let list_id = format!("ticket-lane-{index}");
    rsx! {
        section { "aria-labelledby": "ticket-lane-heading-{index}",
            h2 { id: "ticket-lane-heading-{index}",
                button {
                    r#type: "button",
                    "aria-expanded": "{expanded}",
                    "aria-controls": "{list_id}",
                    class: "flex w-full items-center gap-2 border-b border-zinc-800/80 px-3 py-2 text-left hover:bg-zinc-900/60",
                    onkeydown: stop_activation_keydown,
                    onclick: move |_| toggle_collapsed(&mut collapsed.write(), lane),
                    span { "aria-hidden": "true", class: "w-3 text-zinc-400", "{chevron}" }
                    LaneBadge { kind: lane.badge() }
                    span { class: "font-mono text-xs tabular-nums text-zinc-400", "{ids.len()}" }
                }
            }
            ul { id: "{list_id}", hidden: !expanded,
                if expanded {
                    TicketBoardRows { ids, tickets, selected_ticket, on_select, render_row }
                }
            }
        }
    }
}

#[component]
fn TicketBoardRows(
    ids: Vec<String>,
    tickets: ReadSignal<BTreeMap<String, TaskTicket>>,
    selected_ticket: ReadSignal<Option<String>>,
    on_select: EventHandler<String>,
    render_row: Option<Callback<TicketRowProps, Element>>,
) -> Element {
    rsx! {
        for ticket_id in ids {
            TicketBoardRow {
                key: "{ticket_id}",
                row: TicketRowProps { ticket_id, tickets, selected_ticket, on_select },
                render_row,
            }
        }
    }
}

#[component]
fn TicketBoardRow(
    row: TicketRowProps,
    render_row: Option<Callback<TicketRowProps, Element>>,
) -> Element {
    if let Some(render_row) = render_row {
        return render_row.call(row);
    }

    let TicketRowProps {
        ticket_id,
        tickets,
        selected_ticket,
        on_select,
    } = row;
    rsx! { BoardTicketSummary { ticket_id, tickets, selected_ticket, on_select } }
}

#[component]
fn BoardTicketSummary(
    ticket_id: String,
    tickets: ReadSignal<BTreeMap<String, TaskTicket>>,
    selected_ticket: ReadSignal<Option<String>>,
    on_select: EventHandler<String>,
) -> Element {
    let row_id = ticket_id.clone();
    let ticket = use_memo(move || tickets.read().get(&row_id).cloned());
    let row_id = ticket_id.clone();
    let selected = use_memo(move || selected_ticket.read().as_deref() == Some(row_id.as_str()));
    let ticket = ticket.read();
    let Some(ticket) = ticket.as_ref() else {
        return rsx! {};
    };
    let current = selected();
    rsx! {
        li { class: "{TICKET_ITEM_CLASS}",
            button {
                r#type: "button",
                "aria-current": "{current}",
                class: "block w-full px-4 py-2 text-left hover:bg-zinc-900/60",
                onclick: move |_| on_select.call(ticket_id.clone()),
                span { class: "mr-2 font-mono text-xs text-zinc-400", "{ticket.id}" }
                span { "{ticket.title}" }
                if let TicketLane::Failed { error } = &ticket.lane {
                    p { class: "mt-1 text-xs {FAILED_TEXT}", "{error}" }
                }
            }
        }
    }
}
