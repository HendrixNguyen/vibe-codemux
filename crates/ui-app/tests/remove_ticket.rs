#[path = "support/css.rs"]
mod css;
#[path = "support/click.rs"]
mod events;
#[allow(dead_code)]
#[path = "support/inspection.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "support/ipc.rs"]
mod ipc;

use core_protocol::{
    ClientRequest, ControlReply, RemoveRefusalReason, RemoveStatus, RemoveTicketInspection,
    RemoveTicketOutcome, ServerEvent, WorktreeOwnershipStatus,
};
use dioxus::{
    core::{AttributeValue, Mutation},
    prelude::{Key, ReadableExt},
};

use fixture::{
    CANVAS, MountedApp, by_id, dom_id, find, flush, has_text, input_mode, render_until,
    render_until_with, with_dom_work,
};
use ipc::{TestServer, private_endpoint};
use ui_app::chrome::InputMode;

const FIRST: &str = "T-001";
const SECOND: &str = "T-002";
const MODAL: &str = "remove-ticket-modal";
const DISMISS: &str = "remove-modal-dismiss";
const DELETE: &str = "remove-modal-delete";

fn inspection() -> RemoveTicketInspection {
    RemoveTicketInspection {
        ticket_id: FIRST.into(),
        active_session: true,
        worktree_present: true,
        worktree_path: Some("/managed/T-001".into()),
        branch_name: Some("fleet/t-001-ticket".into()),
        base_branch: Some("main".into()),
        ownership: WorktreeOwnershipStatus::Owned,
        can_cleanup: true,
        cleanup_blocked_reason: None,
        dirty_files: 0,
        untracked_files: 0,
        unmerged_commits: 0,
        unmerged_check_indeterminate: false,
        staged_check_indeterminate: false,
        tracked_check_indeterminate: false,
        confirmation_token: Some("reviewed".into()),
        warnings: vec![],
    }
}

fn outcome(status: RemoveStatus, removed: bool) -> RemoveTicketOutcome {
    RemoveTicketOutcome {
        ticket_id: FIRST.into(),
        status,
        state_removed: removed,
        worktree_removed: status == RemoveStatus::Removed,
        branch_deleted: status == RemoveStatus::Removed,
        refusal_reason: None,
        inspection: None,
        warnings: vec![],
        guidance: None,
    }
}

async fn open(app: &mut MountedApp, server: &mut TestServer, inspection: RemoveTicketInspection) {
    app.click(dom_id(app, "drawer-action-remove"));
    assert_eq!(*input_mode(app).peek(), InputMode::ModalOpen);
    by_id(&app.dom, MODAL);
    let request = with_dom_work(&mut app.dom, server.next_request()).await;
    assert_eq!(
        request.request,
        ClientRequest::InspectRemoveTicket {
            ticket_id: FIRST.into()
        }
    );
    request
        .reply
        .send(ControlReply::RemoveInspection { inspection })
        .unwrap();
    render_until(&mut app.dom, |dom| {
        has_text(dom, "Local branch · fleet/t-001-ticket")
    })
    .await;
}

async fn click_remove(
    app: &mut MountedApp,
    server: &mut TestServer,
    cleanup: bool,
    confirmation_token: Option<&str>,
) -> tokio::sync::oneshot::Sender<ControlReply> {
    app.click(dom_id(app, if cleanup { DELETE } else { DISMISS }));
    let request = with_dom_work(&mut app.dom, server.next_request()).await;
    assert_eq!(
        request.request,
        ClientRequest::RemoveTicket {
            ticket_id: FIRST.into(),
            cleanup_worktree: cleanup,
            force: confirmation_token.is_some(),
            confirmation_token: confirmation_token.map(str::to_owned),
        }
    );
    request.reply
}

fn publish_removal(server: &TestServer) {
    server
        .events
        .publish(ServerEvent::TicketRemoved {
            ticket_id: FIRST.into(),
        })
        .unwrap();
    server
        .events
        .publish(ServerEvent::ActiveWorktreeCount { count: 1 })
        .unwrap();
}

#[tokio::test]
async fn tc_111_12_drawer_remove_opens_modal_and_dismisses() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    open(&mut app, &mut server, inspection()).await;
    assert!(has_text(&app.dom, "Worktree · /managed/T-001"));
    assert!(has_text(
        &app.dom,
        "Removing this ticket stops its running session."
    ));

    let reply = click_remove(&mut app, &mut server, false, None).await;
    by_id(&app.dom, MODAL);
    assert!(app.fleet.tickets.peek().contains_key(FIRST));
    publish_removal(&server);
    reply
        .send(ControlReply::RemoveResult {
            outcome: outcome(RemoveStatus::Dismissed, true),
        })
        .unwrap();
    render_until(&mut app.dom, |dom| find(dom, &[("id", MODAL)]).is_none()).await;
    app.assert_inspected(None);
    assert_eq!(*input_mode(&app).peek(), InputMode::Normal);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_111_13_dirty_warning_and_force_checkbox_gate() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    let dirty = RemoveTicketInspection {
        dirty_files: 2,
        untracked_files: 1,
        unmerged_commits: 1,
        ..inspection()
    };
    open(&mut app, &mut server, dirty.clone()).await;
    for warning in [
        "Changed files: 2",
        "Untracked files: 1",
        "Unmerged commits: 1",
    ] {
        assert!(has_text(&app.dom, warning), "missing warning {warning}");
    }
    app.click(dom_id(&app, DELETE));
    server.assert_quiet().await;
    confirm_deletion(&mut app);
    let reply = click_remove(&mut app, &mut server, true, Some("reviewed")).await;
    reply
        .send(ControlReply::RemoveResult {
            outcome: RemoveTicketOutcome {
                refusal_reason: Some(RemoveRefusalReason::RequiresForceConfirmation),
                inspection: Some(RemoveTicketInspection {
                    active_session: false,
                    unmerged_commits: 2,
                    confirmation_token: Some("refreshed".into()),
                    ..dirty
                }),
                ..outcome(RemoveStatus::Refused, false)
            },
        })
        .unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, "Unmerged commits: 2")).await;
    app.click(dom_id(&app, DELETE));
    server.assert_quiet().await;
    confirm_deletion(&mut app);
    let reply = click_remove(&mut app, &mut server, true, Some("refreshed")).await;
    reply
        .send(ControlReply::RemoveResult {
            outcome: outcome(RemoveStatus::Removed, true),
        })
        .unwrap();
    render_until(&mut app.dom, |dom| find(dom, &[("id", MODAL)]).is_none()).await;

    app.click_row(FIRST);
    let blocked = RemoveTicketInspection {
        ownership: WorktreeOwnershipStatus::Legacy,
        can_cleanup: false,
        cleanup_blocked_reason: Some("ownership receipt absent".into()),
        ..inspection()
    };
    open(&mut app, &mut server, blocked).await;
    assert!(has_text(&app.dom, "ownership receipt absent"));
    app.click(dom_id(&app, DELETE));
    server.assert_quiet().await;
    let reply = click_remove(&mut app, &mut server, false, None).await;
    reply
        .send(ControlReply::RemoveResult {
            outcome: outcome(RemoveStatus::Dismissed, true),
        })
        .unwrap();
    render_until(&mut app.dom, |dom| find(dom, &[("id", MODAL)]).is_none()).await;
    server.shutdown().await;
}

fn confirm_deletion(app: &mut MountedApp) {
    events::dispatch(
        &app.dom,
        dom_id(app, "remove-force-confirm"),
        "change",
        "true".to_owned(),
        true,
    );
    flush(&mut app.dom);
}

#[tokio::test]
async fn tc_111_14_ticket_removed_event_updates_board_and_closes_drawer() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, server) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    app.assert_inspected(Some(FIRST));
    app.click(dom_id(&app, CANVAS));
    assert_eq!(*input_mode(&app).peek(), InputMode::PtyPassthrough);
    publish_removal(&server);
    let active_worktree_count = app.fleet.active_worktree_count;
    render_until(&mut app.dom, |dom| {
        *active_worktree_count.peek() == 1
            && find(dom, &[("id", "inspection-drawer")]).is_none()
            && find(
                dom,
                &[
                    ("type", "button"),
                    ("data-ticket-id", SECOND),
                    ("aria-current", "true"),
                ],
            )
            .is_some()
    })
    .await;
    app.assert_inspected(None);
    assert!(!app.fleet.tickets.peek().contains_key(FIRST));
    assert_eq!(*input_mode(&app).peek(), InputMode::Normal);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_111_15_partial_failure_ui_and_modal_guards() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    app.click(dom_id(&app, CANVAS));
    assert_eq!(*input_mode(&app).peek(), InputMode::PtyPassthrough);
    open(&mut app, &mut server, inspection()).await;
    assert!(find(&app.dom, &[("id", "spawn-ticket-modal")]).is_none());
    app.key(Key::Escape);
    assert!(find(&app.dom, &[("id", MODAL)]).is_none());
    assert_eq!(*input_mode(&app).peek(), InputMode::Normal);
    app.assert_inspected(Some(FIRST));

    open(&mut app, &mut server, inspection()).await;
    let reply = click_remove(&mut app, &mut server, true, None).await;
    app.key(Key::Escape);
    by_id(&app.dom, MODAL);
    assert_eq!(*input_mode(&app).peek(), InputMode::ModalOpen);
    show_partial_failure(&mut app, reply).await;
    assert!(has_text(&app.dom, "Retry deletion"));
    let retry = click_remove(&mut app, &mut server, true, None).await;
    show_partial_failure(&mut app, retry).await;
    let dismiss = click_remove(&mut app, &mut server, false, None).await;
    publish_removal(&server);
    dismiss
        .send(ControlReply::RemoveResult {
            outcome: outcome(RemoveStatus::Dismissed, true),
        })
        .unwrap();
    render_until(&mut app.dom, |dom| find(dom, &[("id", MODAL)]).is_none()).await;
    assert_eq!(*input_mode(&app).peek(), InputMode::Normal);
    app.assert_inspected(None);
    server.shutdown().await;
}

async fn show_partial_failure(
    app: &mut MountedApp,
    reply: tokio::sync::oneshot::Sender<ControlReply>,
) {
    let recovery_buttons = [dom_id(app, DELETE), dom_id(app, DISMISS)];
    reply
        .send(ControlReply::RemoveResult {
            outcome: RemoveTicketOutcome {
                warnings: vec!["A worker process holds a file open.".into()],
                guidance: Some("Close the process and retry.".into()),
                ..outcome(RemoveStatus::PartialFailure, false)
            },
        })
        .unwrap();
    let mut enabled = Vec::new();
    render_until_with(
        &mut app.dom,
        |dom| find(dom, &[("id", "remove-modal-error")]).is_some(),
        |dom| {
            enabled.extend(
                dom.render_immediate_to_vec()
                    .edits
                    .into_iter()
                    .filter_map(|edit| match edit {
                        Mutation::SetAttribute {
                            name: "disabled",
                            id,
                            value: AttributeValue::Bool(false),
                            ..
                        } => Some(id),
                        _ => None,
                    }),
            );
        },
    )
    .await;
    assert!(recovery_buttons.iter().all(|id| enabled.contains(id)));
    assert!(has_text(&app.dom, "Close the process and retry."));
}

#[test]
fn tc_111_16_fleet_css_covers_remove_modal_classes() {
    use ui_app::{drawer_footer::*, remove_modal::*, spawn_modal::*};
    for class in [
        MODAL_BACKDROP_CLASS,
        MODAL_PANEL_CLASS,
        MODAL_CANCEL_CLASS,
        MODAL_WARNING_CLASS,
        FOOTER_ACTIONS_CLASS,
        FOOTER_ABORT_CLASS,
        REMOVE_CONTENT_CLASS,
        REMOVE_TITLE_CLASS,
        REMOVE_DETAIL_CLASS,
        REMOVE_CONFIRM_CLASS,
    ]
    .into_iter()
    .flat_map(str::split_whitespace)
    {
        css::assert_class(class);
    }
}

#[tokio::test]
async fn tc_111_15_retained_branch_guidance_survives_either_ipc_order() {
    let branch = "Local branch fleet/t-001-ticket was retained.";
    let guidance = "Review the branch, then run git branch -D fleet/t-001-ticket.";
    for event_first in [true, false] {
        let (_dir, endpoint) = private_endpoint();
        let (mut app, mut server) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
        app.click_row(FIRST);
        open(&mut app, &mut server, inspection()).await;
        let reply = click_remove(&mut app, &mut server, true, None).await;
        if event_first {
            publish_removal(&server);
            let fleet = app.fleet;
            render_until(&mut app.dom, move |_| {
                !fleet.tickets.peek().contains_key(FIRST)
            })
            .await;
        }
        reply
            .send(ControlReply::RemoveResult {
                outcome: RemoveTicketOutcome {
                    worktree_removed: true,
                    warnings: vec![branch.into()],
                    guidance: Some(guidance.into()),
                    ..outcome(RemoveStatus::PartialFailure, true)
                },
            })
            .unwrap();
        render_until(&mut app.dom, |dom| has_text(dom, guidance)).await;
        if !event_first {
            publish_removal(&server);
            let fleet = app.fleet;
            render_until(&mut app.dom, move |_| {
                !fleet.tickets.peek().contains_key(FIRST)
            })
            .await;
        }
        assert!(has_text(&app.dom, branch));
        assert!(has_text(&app.dom, guidance));
        app.assert_inspected(None);
        app.click(dom_id(&app, "remove-modal-cancel"));
        assert!(find(&app.dom, &[("id", MODAL)]).is_none());
        server.shutdown().await;
    }
}
