use std::ffi::OsString;

use core_protocol::RemoveTicketInspection;
use dioxus::prelude::*;

use crate::{
    drawer_footer::{FOOTER_ABORT_CLASS, FOOTER_ACTIONS_CLASS},
    remove_ticket::{
        RemoveCommand, RemoveConfirmation, RemoveModalPhase, cleanup_approval,
        use_remove_confirmation,
    },
    spawn_modal::{
        MODAL_BACKDROP_CLASS, MODAL_CANCEL_CLASS, MODAL_PANEL_CLASS, MODAL_WARNING_CLASS,
    },
    ticket_navigation::stop_activation_keydown,
};

pub const REMOVE_CONTENT_CLASS: &str = "flex flex-col gap-4";
pub const REMOVE_TITLE_CLASS: &str = "text-sm font-semibold";
pub const REMOVE_DETAIL_CLASS: &str = "flex flex-col gap-3 text-xs text-zinc-400";
pub const REMOVE_CONFIRM_CLASS: &str = "flex items-center gap-2 text-sm";

#[component]
pub fn RemoveTicketModal(
    endpoint: OsString,
    ticket_id: String,
    connected: bool,
    phase: Signal<RemoveModalPhase>,
    on_close: EventHandler<()>,
    on_removed: EventHandler<(String, bool)>,
) -> Element {
    let state = use_remove_confirmation(RemoveCommand {
        endpoint,
        ticket_id: ticket_id.clone(),
        connected,
        phase,
        on_removed,
    });
    let RemoveConfirmation {
        inspection,
        mut confirmed,
        alert,
        retry_cleanup,
        submit,
    } = state;
    let current_phase = phase();
    let submitting = current_phase == RemoveModalPhase::Removing;
    let inspected = inspection.read();
    let disabled = !connected || !current_phase.accepts_removal();
    let can_delete = !disabled && cleanup_approval(inspected.as_ref(), confirmed()).is_some();
    let messages = alert.read();
    let close_label = if current_phase == RemoveModalPhase::Finished {
        "Close"
    } else {
        "Cancel"
    };
    let delete_label = if retry_cleanup() {
        "Retry deletion"
    } else {
        "Delete worktree & branch"
    };
    rsx! {
        div { class: MODAL_BACKDROP_CLASS,
            section {
                id: "remove-ticket-modal",
                role: "dialog",
                aria_modal: "true",
                aria_labelledby: "remove-modal-title",
                class: "{MODAL_PANEL_CLASS} {REMOVE_CONTENT_CLASS}",
                h2 { id: "remove-modal-title", class: REMOVE_TITLE_CLASS, "Remove {ticket_id}" }
                p { "Dismiss the ticket and keep its worktree and branch, or delete all three." }
                if current_phase == RemoveModalPhase::Inspecting {
                    p { role: "status", "Inspecting worktree…" }
                }
                if let Some(summary) = inspected.as_ref() {
                    RemovalDetails { summary: summary.clone() }
                    if summary.can_cleanup && summary.requires_force_confirmation() && current_phase != RemoveModalPhase::Finished {
                        if summary.confirmation_token.is_some() {
                            label { class: REMOVE_CONFIRM_CLASS,
                                input {
                                    id: "remove-force-confirm",
                                    r#type: "checkbox",
                                    checked: confirmed(),
                                    disabled,
                                    onchange: move |event| confirmed.set(event.checked()),
                                }
                                "I understand that deleting may discard files or commits."
                            }
                        } else {
                            p { class: MODAL_WARNING_CLASS, "The daemon did not provide a deletion confirmation token." }
                        }
                    }
                }
                if !messages.is_empty() {
                    div { id: "remove-modal-error", role: "alert", class: MODAL_WARNING_CLASS,
                        for message in messages.iter() {
                            p { "{message}" }
                        }
                    }
                }
                if current_phase == RemoveModalPhase::Removing {
                    p { role: "status", "Removing ticket…" }
                }
                div { class: FOOTER_ACTIONS_CLASS, onkeydown: stop_activation_keydown,
                    button {
                        id: "remove-modal-cancel",
                        class: MODAL_CANCEL_CLASS,
                        r#type: "button",
                        disabled: submitting,
                        onclick: move |_| { if *phase.peek() != RemoveModalPhase::Removing { on_close.call(()); } },
                        "{close_label}"
                    }
                    if current_phase != RemoveModalPhase::Finished {
                        button {
                            id: "remove-modal-dismiss",
                            class: MODAL_CANCEL_CLASS,
                            r#type: "button",
                            disabled,
                            onclick: move |_| submit.call(false),
                            "Dismiss only"
                        }
                        button {
                            id: "remove-modal-delete",
                            class: FOOTER_ABORT_CLASS,
                            r#type: "button",
                            disabled: !can_delete,
                            onclick: move |_| submit.call(true),
                            "{delete_label}"
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn RemovalDetails(summary: RemoveTicketInspection) -> Element {
    rsx! {
        div { class: REMOVE_DETAIL_CLASS,
            if let Some(path) = &summary.worktree_path {
                p { "Worktree · {path}" }
            }
            if let Some(branch) = &summary.branch_name {
                p { "Local branch · {branch}" }
            }
            if summary.active_session {
                p { "Removing this ticket stops its running session." }
            }
        }
        for (label, count) in [
            ("Changed files", summary.dirty_files),
            ("Untracked files", summary.untracked_files),
            ("Unmerged commits", summary.unmerged_commits),
        ].into_iter().filter(|(_, count)| *count > 0) {
            p { key: "{label}", class: MODAL_WARNING_CLASS, "{label}: {count}" }
        }
        for warning in summary.warnings.iter().chain(summary.cleanup_blocked_reason.iter()) {
            p { class: MODAL_WARNING_CLASS, "{warning}" }
        }
    }
}
