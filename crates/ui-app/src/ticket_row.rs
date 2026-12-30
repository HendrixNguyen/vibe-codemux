use std::{collections::BTreeMap, rc::Rc};

use core_protocol::{TaskTicket, TicketLane};
use dioxus::{
    events::{ScrollBehavior, ScrollLogicalPosition, ScrollToOptions},
    prelude::*,
};

use crate::badges::{
    DIFF_ADDED_TEXT, DIFF_REMOVED_TEXT, FAILED_TEXT, HarnessPill, TicketStatusBadge,
};
use crate::chrome::InputMode;
use crate::ticket_board::{TICKET_ITEM_CLASS, TicketRowProps as BoardRowProps};
use crate::ticket_navigation::{TextInputFocus, has_activation_modifiers, is_activation_key};

pub const TICKET_ROW_BASE_CLASS: &str = "grid min-h-9 w-full min-w-[46rem] grid-cols-[4.5rem_minmax(8rem,1fr)_7rem_minmax(6rem,1fr)_7rem_8rem] items-center gap-2 border-l-2 px-3 py-1 text-left hover:bg-zinc-900/60 focus-visible:outline focus-visible:outline-1 focus-visible:-outline-offset-1 focus-visible:outline-indigo-400";
pub const TICKET_ROW_SELECTED_CLASS: &str = "border-l-indigo-500 bg-zinc-800/80";
pub const TICKET_ROW_UNSELECTED_CLASS: &str = "border-l-transparent";
pub const TICKET_DIFF_CLASS: &str = "truncate font-mono text-xs tabular-nums";

#[derive(Clone, Copy)]
pub(crate) struct RowFocus(pub Signal<Option<String>>);

pub fn row_scroll_options() -> ScrollToOptions {
    ScrollToOptions {
        behavior: ScrollBehavior::Instant,
        vertical: ScrollLogicalPosition::Nearest,
        horizontal: ScrollLogicalPosition::Nearest,
    }
}

pub async fn scroll_row_into_view(element: &MountedData) {
    let _ = element.scroll_to_with_options(row_scroll_options()).await;
}

pub fn scroll_row_into_view_script(ticket_id: &str) -> String {
    let target = serde_json::to_string(ticket_id).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
    const target = {target};
    for (const el of document.querySelectorAll('button[data-ticket-id]')) {{
        if (el.getAttribute('data-ticket-id') === target) {{
            el.scrollIntoView({{ behavior: 'instant', block: 'nearest', inline: 'nearest' }});
            break;
        }}
    }}
}})();"#
    )
}

pub fn render_ticket_row(props: BoardRowProps) -> Element {
    let BoardRowProps {
        ticket_id,
        tickets,
        selected_ticket,
        on_select,
    } = props;
    rsx! { TicketRow { key: "{ticket_id}", ticket_id, tickets, selected_ticket, on_select } }
}

/// Key each row by ticket ID so its memoized lookups stay bound to that ID.
#[component]
pub fn TicketRow(
    ticket_id: String,
    tickets: ReadSignal<BTreeMap<String, TaskTicket>>,
    selected_ticket: ReadSignal<Option<String>>,
    on_select: EventHandler<String>,
) -> Element {
    let selection_id = ticket_id.clone();
    let selected = use_memo(move || selected_ticket.read().as_ref() == Some(&selection_id));
    let row_id = ticket_id.clone();
    let ticket = use_memo(move || tickets.read().get(&row_id).cloned());
    let mut mounted = use_signal(|| None::<Rc<MountedData>>);
    #[cfg(feature = "desktop")]
    let desktop = try_use_context::<dioxus::desktop::DesktopContext>();
    #[cfg(feature = "desktop")]
    let scroll_id = ticket_id.clone();

    use_effect(move || {
        if selected()
            && let Some(element) = mounted()
        {
            // Dioxus 0.7.10 forwards its Rust option names unchanged. The DOM expects block and inline.
            #[cfg(feature = "desktop")]
            if let Some(desktop) = desktop.clone() {
                let _ = desktop
                    .webview
                    .evaluate_script(&scroll_row_into_view_script(&scroll_id));
                return;
            }
            spawn(async move {
                scroll_row_into_view(&element).await;
            });
        }
    });

    let current = selected();
    let input_mode = try_use_context::<Signal<InputMode>>();
    let text_input_focus = try_use_context::<TextInputFocus>();
    let row_focus = try_use_context::<RowFocus>();
    let focus_id = ticket_id.clone();
    let blur_id = ticket_id.clone();
    let activation_id = ticket_id.clone();
    let selection_class = if current {
        TICKET_ROW_SELECTED_CLASS
    } else {
        TICKET_ROW_UNSELECTED_CLASS
    };
    let ticket = ticket.read();
    let Some(ticket) = ticket.as_ref() else {
        return rsx! {};
    };
    let title = &ticket.title;
    let branch = &ticket.branch_name;
    let added = ticket.diff.added;
    let removed = ticket.diff.removed;

    rsx! {
        li { class: "{TICKET_ITEM_CLASS}",
            button {
                r#type: "button",
                "data-ticket-id": "{ticket.id}",
                "aria-current": "{current}",
                class: "{TICKET_ROW_BASE_CLASS} {selection_class}",
                onmounted: move |event| mounted.set(Some(event.data())),
                onfocus: move |_| {
                    if let Some(RowFocus(mut focused)) = row_focus {
                        focused.set(Some(focus_id.clone()));
                    }
                },
                onblur: move |_| {
                    if let Some(RowFocus(mut focused)) = row_focus
                        && focused.peek().as_ref() == Some(&blur_id)
                    {
                        focused.set(None);
                    }
                },
                onkeydown: move |event: KeyboardEvent| {
                    if !is_activation_key(&event.key()) {
                        return;
                    }
                    if has_activation_modifiers(event.modifiers())
                        || event.is_composing()
                        || event.is_auto_repeating()
                        || input_mode.is_some_and(|mode| *mode.peek() != InputMode::Normal)
                        || text_input_focus.is_some_and(|focus| *focus.0.peek())
                    {
                        // Prevent the browser's synthetic click for an ignored shortcut.
                        event.prevent_default();
                    } else if !current
                        && row_focus.is_some_and(|RowFocus(focused)| {
                            focused.peek().as_ref() == Some(&activation_id)
                        })
                    {
                        event.stop_propagation();
                        event.prevent_default();
                        on_select.call(activation_id.clone());
                    }
                },
                onclick: move |_| on_select.call(ticket_id.clone()),
                span { class: "truncate font-mono text-xs text-zinc-400", "{ticket.id}" }
                span { title: "{title}", class: "truncate text-sm text-zinc-100", "{title}" }
                span { class: "truncate", HarnessPill { harness_id: ticket.harness_id.clone() } }
                span { title: "{branch}", class: "truncate font-mono text-xs text-zinc-400", "{branch}" }
                span { class: "{TICKET_DIFF_CLASS}",
                    span { class: "{DIFF_ADDED_TEXT}", "+{added}" }
                    span { class: "text-zinc-500", "/" }
                    span { class: "{DIFF_REMOVED_TEXT}", "-{removed}" }
                }
                TicketStatusBadge { lane: ticket.lane.clone(), detached: ticket.detached }
            }
            if let TicketLane::Failed { error } = &ticket.lane {
                p { class: "px-4 pb-1 text-xs {FAILED_TEXT}", "{error}" }
            }
        }
    }
}
