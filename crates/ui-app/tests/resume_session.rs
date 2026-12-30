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
#[cfg(any(unix, windows))]
#[allow(dead_code)]
#[path = "support/raw_pty.rs"]
mod raw_pty;
#[path = "support/mod.rs"]
mod support;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::OsString,
    rc::Rc,
    time::{Duration, Instant},
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, RequestError, ServerEvent, TaskTicket, TicketLane,
};
use daemon::local_ipc::viewport::ViewportServer;
use dioxus::{
    core::{AttributeValue, Mutation},
    prelude::*,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
    time::{sleep, timeout},
};
use ui_app::{
    badges::{DETACHED_BADGE_COLOR, DETACHED_BADGE_LABEL, DETACHED_DOT, TicketStatusBadge},
    drawer_footer::{
        DrawerActionFooter, FOOTER_RESUME_CLASS, FOOTER_RESUME_ID, FooterButtonStates,
        ResumeActionOutcome,
        TriageActionError::{ConnectFailed, InvalidRequest, Rejected, ReplyLost},
        can_resume_ticket, evaluate_button_states, evaluate_resume_enabled, format_resume_error,
        format_resume_request_error,
    },
    inspection_drawer::InspectionContext,
    modal_router::canvas_session_mount_key,
    ticket_board::{ActiveLane, BoardView, TicketBoard, TicketRowProps},
    ticket_row::render_ticket_row,
    viewport_stream::ViewportStreamStatus,
};

use fixture::{MountedApp, by_id, find, flush, seed_project};
use ipc::{DEADLINE, private_endpoint, start_server, ticket};
use support::render;

#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(windows)]
use tokio::net::windows::named_pipe::ServerOptions;

#[test]
fn tc_116_10_detached_badge_and_css_boundary_invariant() {
    let mut detached_dom = VirtualDom::new_with_props(
        TicketStatusBadge,
        ui_app::badges::TicketStatusBadgeProps {
            lane: TicketLane::Working {
                activity_summary: Some("editing".into()),
            },
            detached: true,
        },
    );
    let edits = detached_dom.rebuild_to_vec().edits;
    assert!(find(&detached_dom, &[("data-detached", "true")]).is_some());
    let mut classes = Vec::new();
    let mut texts = Vec::new();
    for edit in edits {
        match edit {
            Mutation::SetAttribute {
                name: "class",
                value: AttributeValue::Text(val),
                ..
            } => classes.push(val),
            Mutation::CreateTextNode { value, .. } => texts.push(value),
            _ => {}
        }
    }
    assert!(texts.iter().any(|t| t == DETACHED_BADGE_LABEL));
    assert!(!texts.iter().any(|t| t == "Working"));
    let joined_classes = classes.join(" ");
    assert!(joined_classes.contains(DETACHED_BADGE_COLOR));
    assert!(joined_classes.contains(DETACHED_DOT));
    assert!(!joined_classes.contains("motion-safe:animate-pulse"));
    assert!(!joined_classes.contains("motion-safe:animate-spin"));

    let live_dom = VirtualDom::new_with_props(
        TicketStatusBadge,
        ui_app::badges::TicketStatusBadgeProps {
            lane: TicketLane::Working {
                activity_summary: None,
            },
            detached: false,
        },
    );
    let (live_classes, live_texts) = render(live_dom);
    assert!(live_texts.iter().any(|t| t == "Working"));
    assert!(live_classes.join(" ").contains("motion-safe:animate-pulse"));

    // Verify all reused Tailwind classes exist in assets/fleet.css
    for class_list in [DETACHED_BADGE_COLOR, DETACHED_DOT, FOOTER_RESUME_CLASS] {
        for class in class_list.split_whitespace() {
            css::assert_class(class);
        }
    }

    // Verify ipc.rs #[cfg(test)] remains pinned at line 218
    let ipc_src =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/ipc.rs")).unwrap();
    let cfg_test_line = ipc_src
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("#[cfg(test)]"))
        .map(|(idx, _)| idx + 1);
    assert_eq!(cfg_test_line, Some(218));
}

#[test]
fn tc_116_11_ticket_board_detached_grouping_and_transition_to_working() {
    let mut tickets = BTreeMap::new();
    let live_work = ticket(
        1,
        TicketLane::Working {
            activity_summary: None,
        },
    );
    let mut det_work = ticket(
        2,
        TicketLane::Working {
            activity_summary: None,
        },
    );
    det_work.detached = true;
    let mut det_needs = ticket(
        3,
        TicketLane::NeedsYou {
            reason: "Approval".into(),
            prompt_id: Some("p-1".into()),
            pending_command: None,
        },
    );
    det_needs.detached = true;
    let ready = ticket(4, TicketLane::ReadyToMerge);
    let failed = ticket(
        5,
        TicketLane::Failed {
            error: "boom".into(),
        },
    );
    let merged = ticket(6, TicketLane::Merged);

    for t in [live_work, det_work, det_needs, ready, failed, merged] {
        tickets.insert(t.id.clone(), t);
    }

    let board = BoardView::from_tickets(&tickets);
    assert_eq!(board.tickets(ActiveLane::Working), &["T-001"]);
    assert!(board.tickets(ActiveLane::NeedsYou).is_empty());
    assert_eq!(board.detached(None), &["T-002", "T-003"]);
    assert!(board.detached(Some(ActiveLane::Working)).is_empty());
    assert_eq!(board.total(), 5);
    assert_eq!(
        board.visible_ticket_ids(None, [false; 4]),
        vec!["T-001", "T-004", "T-002", "T-003", "T-005"]
    );

    #[component]
    fn BoardHost(tickets: BTreeMap<String, TaskTicket>) -> Element {
        let tickets_sig = use_signal(|| tickets);
        let selected = use_signal(|| None::<String>);
        rsx! {
            TicketBoard {
                tickets: tickets_sig,
                selected_ticket: selected,
                on_select: move |_| {},
                render_row: Callback::new(|props: TicketRowProps| render_ticket_row(props)),
            }
        }
    }
    let mut dom = VirtualDom::new_with_props(
        BoardHost,
        BoardHostProps {
            tickets: tickets.clone(),
        },
    );
    let _ = dom.rebuild_to_vec();
    assert!(find(&dom, &[("id", "ticket-board-detached")]).is_some());

    // Flip detached -> false on T-002 and T-003
    tickets.get_mut("T-002").unwrap().detached = false;
    tickets.get_mut("T-003").unwrap().detached = false;
    let board_after = BoardView::from_tickets(&tickets);
    assert!(board_after.detached(None).is_empty());
    assert_eq!(
        board_after.tickets(ActiveLane::Working),
        &["T-001", "T-002"]
    );
    assert_eq!(board_after.tickets(ActiveLane::NeedsYou), &["T-003"]);

    let mut dom_after = VirtualDom::new_with_props(BoardHost, BoardHostProps { tickets });
    let _ = dom_after.rebuild_to_vec();
    assert!(find(&dom_after, &[("id", "ticket-board-detached")]).is_none());
}

#[test]
fn tc_116_12_drawer_footer_button_matrix_and_error_formatting() {
    let mut det_needs = ticket(
        1,
        TicketLane::NeedsYou {
            reason: "Approve".into(),
            prompt_id: Some("p-1".into()),
            pending_command: None,
        },
    );
    det_needs.detached = true;
    assert_eq!(
        evaluate_button_states(Some(&det_needs), true, false),
        FooterButtonStates {
            approve: false,
            reject: false,
            abort: false,
        }
    );
    assert!(can_resume_ticket(Some(&det_needs)));
    assert!(evaluate_resume_enabled(Some(&det_needs), true, false));
    assert!(!evaluate_resume_enabled(Some(&det_needs), false, false));
    assert!(!evaluate_resume_enabled(Some(&det_needs), true, true));

    let live_work = ticket(
        2,
        TicketLane::Working {
            activity_summary: None,
        },
    );
    assert!(!can_resume_ticket(Some(&live_work)));

    let mut failed_with_wt = ticket(
        3,
        TicketLane::Failed {
            error: "err".into(),
        },
    );
    assert!(!can_resume_ticket(Some(&failed_with_wt)));
    failed_with_wt.worktree_path = Some("/tmp/wt".into());
    assert!(can_resume_ticket(Some(&failed_with_wt)));

    let mut ready_with_wt = ticket(4, TicketLane::ReadyToMerge);
    assert!(!can_resume_ticket(Some(&ready_with_wt)));
    ready_with_wt.worktree_path = Some("/tmp/wt".into());
    assert!(can_resume_ticket(Some(&ready_with_wt)));

    let mut merged = ticket(5, TicketLane::Merged);
    merged.worktree_path = Some("/tmp/wt".into());
    merged.detached = true;
    assert!(!can_resume_ticket(Some(&merged)));

    let msgs = [
        format_resume_request_error(RequestError::HarnessUnavailable),
        format_resume_request_error(RequestError::Busy),
        format_resume_request_error(RequestError::NotFound),
        format_resume_request_error(RequestError::InvalidRequest),
        format_resume_request_error(RequestError::UnsupportedRequest),
        format_resume_request_error(RequestError::SessionIo),
        format_resume_error(&ConnectFailed),
        format_resume_error(&ReplyLost),
        format_resume_error(&InvalidRequest),
        format_resume_error(&Rejected(RequestError::Busy)),
    ];
    for m in msgs {
        assert!(!m.is_empty());
    }
    assert_ne!(
        format_resume_request_error(RequestError::HarnessUnavailable),
        format_resume_request_error(RequestError::Busy)
    );
}

#[test]
fn tc_116_13_drawer_footer_resume_single_flight_error_retry_and_switch_isolation() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    rt.block_on(local.run_until(async {
        let (_dir, endpoint) = private_endpoint();
        #[cfg(unix)]
        let listener = UnixListener::bind(&endpoint).unwrap();
        #[cfg(windows)]
        let mut listener = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&endpoint)
            .unwrap();

        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<ClientRequest>();
        let (reply_tx, mut reply_rx) = mpsc::unbounded_channel::<ControlReply>();

        #[cfg(windows)]
        let server_endpoint = endpoint.clone();
        let server_task = tokio::task::spawn_local(async move {
            loop {
                #[cfg(unix)]
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                #[cfg(windows)]
                let stream = {
                    if listener.connect().await.is_err() {
                        break;
                    }
                    let connected = listener;
                    listener = ServerOptions::new().create(&server_endpoint).unwrap();
                    connected
                };
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let msg: ControlMessage<ClientRequest> = serde_json::from_str(&line).unwrap();
                let _ = req_tx.send(msg.payload);
                if let Some(reply) = reply_rx.recv().await {
                    let mut wire = serde_json::to_vec(&ControlMessage::new(reply)).unwrap();
                    wire.push(b'\n');
                    let _ = reader.into_inner().write_all(&wire).await;
                }
            }
        });

        #[component]
        fn FooterHost(
            endpoint: OsString,
            ticket_id: Signal<String>,
            ticket: Signal<Option<TaskTicket>>,
            outcomes: Rc<RefCell<Vec<ResumeActionOutcome>>>,
        ) -> Element {
            rsx! {
                DrawerActionFooter {
                    endpoint,
                    ticket_id: ticket_id(),
                    ticket: ticket(),
                    daemon_connected: true,
                    on_resume_result: move |o| outcomes.borrow_mut().push(o),
                }
            }
        }

        let mut t1 = ticket(
            1,
            TicketLane::Working {
                activity_summary: None,
            },
        );
        t1.detached = true;
        let mut t2 = ticket(
            2,
            TicketLane::Working {
                activity_summary: None,
            },
        );
        t2.detached = true;

        let outcomes = Rc::new(RefCell::new(Vec::new()));

        #[component]
        fn Wrapper(
            endpoint: OsString,
            t1: TaskTicket,
            outcomes: Rc<RefCell<Vec<ResumeActionOutcome>>>,
            out_id: Rc<RefCell<Option<Signal<String>>>>,
            out_ticket: Rc<RefCell<Option<Signal<Option<TaskTicket>>>>>,
        ) -> Element {
            let id_sig = use_signal(|| t1.id.clone());
            let t_sig = use_signal(|| Some(t1));
            *out_id.borrow_mut() = Some(id_sig);
            *out_ticket.borrow_mut() = Some(t_sig);
            rsx! {
                FooterHost {
                    endpoint,
                    ticket_id: id_sig,
                    ticket: t_sig,
                    outcomes,
                }
            }
        }

        let id_cell = Rc::new(RefCell::new(None));
        let t_cell = Rc::new(RefCell::new(None));
        let mut dom = VirtualDom::new_with_props(
            Wrapper,
            WrapperProps {
                endpoint: endpoint.clone(),
                t1: t1.clone(),
                outcomes: Rc::clone(&outcomes),
                out_id: Rc::clone(&id_cell),
                out_ticket: Rc::clone(&t_cell),
            },
        );
        let _ = dom.rebuild_to_vec();
        let mut ticket_id_sig = (*id_cell.borrow()).unwrap();
        let mut ticket_sig = (*t_cell.borrow()).unwrap();

        // Click #drawer-action-resume twice rapidly
        let btn = by_id(&dom, FOOTER_RESUME_ID).element_id(&dom);
        events::click(&dom, btn);
        flush(&mut dom);
        events::click(&dom, btn);
        flush(&mut dom);

        let req = timeout(DEADLINE, req_rx.recv()).await.unwrap().unwrap();
        assert_eq!(
            req,
            ClientRequest::ResumeTicket {
                ticket_id: t1.id.clone()
            }
        );
        // Second click must not send a second request
        assert!(req_rx.try_recv().is_err());

        // Reply with HarnessUnavailable
        reply_tx
            .send(ControlReply::Error {
                code: RequestError::HarnessUnavailable,
            })
            .unwrap();
        let deadline = Instant::now() + DEADLINE;
        while outcomes.borrow().is_empty() && Instant::now() < deadline {
            tokio::select! {
                _ = dom.wait_for_work() => flush(&mut dom),
                _ = sleep(Duration::from_millis(10)) => {}
            }
        }
        assert_eq!(outcomes.borrow().len(), 1);
        assert_eq!(
            outcomes.borrow()[0].result,
            Err(Rejected(RequestError::HarnessUnavailable))
        );

        // Retry and switch ticket while in flight -> stale completion must not clobber T-002
        let btn2 = by_id(&dom, FOOTER_RESUME_ID).element_id(&dom);
        events::click(&dom, btn2);
        flush(&mut dom);
        let _ = timeout(DEADLINE, req_rx.recv()).await.unwrap().unwrap();

        ticket_id_sig.set(t2.id.clone());
        ticket_sig.set(Some(t2.clone()));
        flush(&mut dom);

        reply_tx
            .send(ControlReply::Ok {
                ticket_id: Some(t1.id.clone()),
            })
            .unwrap();
        sleep(Duration::from_millis(50)).await;
        flush(&mut dom);
        assert_eq!(outcomes.borrow().len(), 1);

        server_task.abort();
    }));
}

#[test]
fn tc_116_14_and_15_app_resume_reattaches_viewport_and_remounts_canvas() {
    assert_eq!(canvas_session_mount_key("T-001", 2, 0), "T-001-2-0");
    assert_eq!(canvas_session_mount_key("T-001", 2, 1), "T-001-2-1");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    rt.block_on(local.run_until(async {
        let (_dir, endpoint) = private_endpoint();
        let mut det = ticket(
            1,
            TicketLane::Working {
                activity_summary: None,
            },
        );
        det.detached = true;
        det.worktree_path = Some("/tmp/wt-1".into());
        let det_clone = det.clone();

        let server = start_server(&endpoint, move |events| {
            seed_project(events, Some("repo-a"));
            let _ = events.publish(ServerEvent::ActiveWorktreeCount { count: 0 });
            events.publish_current_ticket(det_clone).unwrap();
        });
        let viewport = ViewportServer::bind(&endpoint).unwrap();
        let registry = viewport.registry();
        let (stop_vp_tx, mut stop_vp_rx) = tokio::sync::watch::channel(false);
        let vp_task = tokio::task::spawn_local(viewport.run(async move {
            let _ = stop_vp_rx.wait_for(|v| *v).await;
        }));

        let mut app = MountedApp::mount(endpoint.clone());
        let _guard = dioxus::core::RuntimeGuard::new(app.dom.runtime());
        let fleet = app.fleet;
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            let ready = app.dom.in_scope(ScopeId::ROOT, || {
                fleet.project_ready() && fleet.tickets.peek().contains_key(&det.id)
            });
            if ready {
                break;
            }
            tokio::select! {
                _ = app.dom.wait_for_work() => flush(&mut app.dom),
                _ = sleep(Duration::from_millis(10)) => {}
            }
        }
        assert!(
            app.dom
                .in_scope(ScopeId::ROOT, || fleet.tickets.peek().contains_key(&det.id))
        );

        // Open drawer for T-001
        app.click_row(&det.id);
        let ctx = app
            .dom
            .in_scope(ScopeId::APP, consume_context::<InspectionContext>);

        // First viewport connection gets EOF (no live PTY) -> ViewportStreamStatus::Closed
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            let closed = app.dom.in_scope(ScopeId::ROOT, || {
                matches!(*ctx.stream_status.read(), ViewportStreamStatus::Closed)
            });
            if closed {
                break;
            }
            tokio::select! {
                _ = app.dom.wait_for_work() => flush(&mut app.dom),
                _ = sleep(Duration::from_millis(10)) => {}
            }
        }
        assert_eq!(
            app.dom
                .in_scope(ScopeId::ROOT, || ctx.stream_status.read().clone()),
            ViewportStreamStatus::Closed
        );
        flush(&mut app.dom);
        app.assert_inspected(Some(&det.id));
        assert!(find(&app.dom, &[("id", FOOTER_RESUME_ID)]).is_some());

        // TC-116-15: External resume (TicketUpdated detached=false, lane=Working) auto-reattaches
        let vp_input = registry.register(&det.id, 24, 80).unwrap();
        vp_input.feed(b"RESUMED_VIEWPORT_OK\r\n").unwrap();
        let mut live = det.clone();
        live.detached = false;
        let _ = server
            .events
            .publish(ServerEvent::ActiveWorktreeCount { count: 1 });
        let _ = server
            .events
            .publish(ServerEvent::TicketUpdated { ticket: live });

        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            let live_ready = app.dom.in_scope(ScopeId::ROOT, || {
                matches!(*ctx.stream_status.read(), ViewportStreamStatus::Live)
                    && ctx.snapshot.read().is_some()
            });
            if live_ready {
                break;
            }
            tokio::select! {
                _ = app.dom.wait_for_work() => flush(&mut app.dom),
                _ = sleep(Duration::from_millis(10)) => {}
            }
        }
        assert_eq!(
            app.dom
                .in_scope(ScopeId::ROOT, || ctx.stream_status.read().clone()),
            ViewportStreamStatus::Live
        );
        let snap = app
            .dom
            .in_scope(ScopeId::ROOT, || ctx.snapshot.read().clone())
            .expect("resumed snapshot");
        let text: String = snap
            .rows
            .iter()
            .flat_map(|r| r.iter().map(|s| s.text.as_str()))
            .collect();
        assert!(text.contains("RESUMED_VIEWPORT_OK"), "snapshot was: {text}");
        let _ = stop_vp_tx.send(true);
        let _ = vp_task.await;
        drop(vp_input);
        drop(server);
    }));
}
