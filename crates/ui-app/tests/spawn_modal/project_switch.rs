use std::{cell::Cell, rc::Rc};

use ui_app::{
    chrome::PROJECT_ACTION_CLASS, project_picker::ProjectPicker, shell::OPEN_PROJECT_CLASS,
};

use super::*;

async fn publish_project(stream: &mut WireStream, event: ServerEvent) {
    frame(stream, json!(ControlMessage::new(event))).await;
}

fn element_with(edits: &[Mutation], name: &str, expected: &str) -> ElementId {
    edits
        .iter()
        .filter_map(|edit| attribute(edit, name))
        .find(|(_, value)| *value == expected)
        .unwrap_or_else(|| panic!("missing {name}={expected}"))
        .0
}

#[tokio::test]
async fn picker_cancel_and_recent_selection_follow_authoritative_replay() {
    let (_temp, endpoint) = private_endpoint();
    let project = fixtures::project_info("Opened café repo", "release");
    let count = Rc::new(Cell::new(0));
    let picker = ProjectPicker(Rc::new({
        let path = project.path.clone();
        let count = count.clone();
        move || {
            let attempt = count.get();
            count.set(attempt + 1);
            let selected = (attempt != 0).then(|| path.clone().into());
            Box::pin(async move { selected })
        }
    }));
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, None, Some(picker));
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    events::click(&app.dom, app.project_switcher);
    events::click(&app.dom, app.new_ticket);
    assert_eq!(*app.mode.peek(), InputMode::Normal);
    wire.assert_quiet(&mut app).await;

    publish_project(&mut subscriber, fixtures::project_event(None, vec![], 0)).await;
    let edits = app.until(|app, _| app.fleet.project_ready()).await;
    let cta = element_with(&edits, "class", OPEN_PROJECT_CLASS);
    for number in [98, 99] {
        let published = ControlMessage::new(ServerEvent::TicketUpdated {
            ticket: ticket(number, WORKING),
        });
        frame(&mut subscriber, json!(published)).await;
    }
    let rows = app.until(|_, edits| has_text(edits, "Ticket 99")).await;
    let recovered = unselected_board_button(&rows);
    app.key(app.root, Key::Character("n".into()));
    events::click(&app.dom, app.new_ticket);
    assert_eq!(*app.mode.peek(), InputMode::Normal);
    events::click(&app.dom, recovered);
    app.until(|_, edits| {
        edits
            .iter()
            .any(|edit| attribute(edit, "aria-current") == Some((recovered, "true")))
    })
    .await;
    events::click(&app.dom, cta);
    events::click(&app.dom, cta);
    app.until(|_, _| count.get() == 1).await;
    wire.assert_quiet(&mut app).await;
    assert!(app.fleet.selected_project_revision().is_none());

    events::click(&app.dom, app.project_switcher);
    let menu = app.dom.render_immediate_to_vec().edits;
    let open = element_with(&menu, "class", PROJECT_ACTION_CLASS);
    events::click(&app.dom, open);
    app.dom.render_immediate_to_vec();
    let (command, observed) = wire.request().await;
    events::click(&app.dom, app.project_switcher);
    events::click(&app.dom, cta);
    wire.assert_quiet(&mut app).await;
    let path = project.path.clone();
    let expected = ClientRequest::SelectProject { path: path.clone() };
    assert_eq!(observed, expected);
    reply(command, ControlReply::Ok { ticket_id: None }).await;
    wire.assert_quiet(&mut app).await;
    assert!(app.fleet.selected_project_revision().is_none());

    let recent = vec![project.path.clone()];
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(project), recent, 7),
    )
    .await;
    app.until(|app, edits| {
        app.fleet.selected_project_revision() == Some(7) && has_text(edits, "Opened café repo")
    })
    .await;
    wire.assert_quiet(&mut app).await;
    choose_recent(&mut app, &path);
    let (command, observed) = wire.request().await;
    assert_eq!(observed, expected);
    assert_eq!(count.get(), 2);
    reply(
        command,
        ControlReply::Error {
            code: RequestError::InvalidRequest,
        },
    )
    .await;
    app.until(|_, edits| {
        has_text(
            edits,
            "Choose the root of a valid Git checkout with valid Fleet configuration.",
        )
    })
    .await;
    assert_eq!(app.fleet.selected_project_revision(), Some(7));

    choose_recent(&mut app, &path);
    let (command, observed) = wire.request().await;
    assert_eq!(observed, expected);
    drop(command);
    app.until(|_, edits| {
        has_text(
            edits,
            "The daemon did not confirm the switch. Check the current project before trying again.",
        )
    })
    .await;
    assert_eq!(app.fleet.selected_project_revision(), Some(7));
    wire.assert_quiet(&mut app).await;

    let replacement = fixtures::project_info("other project", "main");
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(replacement), vec![path], 8),
    )
    .await;
    app.until(|app, edits| {
        app.fleet.selected_project_revision() == Some(8) && has_text(edits, "other project")
    })
    .await;
    wire.assert_quiet(&mut app).await;
}

#[tokio::test]
async fn project_snapshot_refreshes_mounted_draft_and_binds_the_wire_revision() {
    let (_temp, endpoint) = private_endpoint();
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, None, None);
    let mut subscriber = accept_subscription(&mut wire, &mut app).await;
    let form = app.open(false);
    app.fill(&form, "codex", "Preserve this title", true);
    wire.assert_quiet(&mut app).await;

    let mut next = fixtures::project_info("next", "release");
    let mut profile = next.harnesses.remove("codex").unwrap();
    profile.binary = "next-cli".into();
    profile.supports_headless = false;
    next.harnesses.insert("next-harness".into(), profile);
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(next), vec![], 2),
    )
    .await;
    wait_for_revision_without_render(&mut app, 2).await;
    app.submit(&form);
    app.until(|_, edits| {
        edits
            .iter()
            .any(|edit| attribute(edit, "value").is_some_and(|(_, value)| value == "release"))
    })
    .await;

    wire.assert_quiet(&mut app).await;

    // Neither an older event nor a conflicting event at the same revision can replace the draft.
    let stale = fixtures::project_info("stale", "main");
    for revision in [1, 2] {
        publish_project(
            &mut subscriber,
            fixtures::project_event(Some(stale.clone()), vec![], revision),
        )
        .await;
    }
    wire.assert_quiet(&mut app).await;
    app.submit(&form);
    app.dom.render_immediate_to_vec();
    let (command, request) = wire.request().await;
    let ClientRequest::CreateTicket {
        expected_project_revision,
        title,
        prompt,
        harness_id,
        base_branch,
        mode,
        ..
    } = request
    else {
        panic!("unexpected request {request:?}")
    };
    assert_eq!(expected_project_revision, Some(2));
    assert_eq!(title, "Preserve this title");
    assert_eq!(prompt, PROMPT);
    assert_eq!(harness_id, "next-harness");
    assert_eq!(base_branch, "release");
    assert_eq!(mode, CreateTicketMode::Interactive);
    reply(
        command,
        ControlReply::Ok {
            ticket_id: Some("T-102".into()),
        },
    )
    .await;
    app.until(|app, _| *app.mode.peek() == InputMode::Normal)
        .await;
}

#[tokio::test]
async fn changed_project_preserves_receipt_lookup_without_enabling_create_as_new() {
    let mut fixture = RecoveryFixture::connected().await;
    let LostCreate {
        key, check_status, ..
    } = fixture.lose_create_reply().await;
    let next = fixtures::project_info("elsewhere", "release");
    publish_project(
        &mut fixture.subscriber,
        fixtures::project_event(Some(next), vec![], 2),
    )
    .await;
    fixture
        .app
        .until(|app, _| app.fleet.selected_project_revision() == Some(2))
        .await;
    let lookup = fixture.check_status(check_status, key).await;
    reply(
        lookup,
        ControlReply::Error {
            code: RequestError::NotFound,
        },
    )
    .await;
    fixture
        .app
        .until(|_, edits| has_text(edits, "Create as New Ticket"))
        .await;
    events::click(&fixture.app.dom, check_status);
    fixture.wire.assert_quiet(&mut fixture.app).await;
    assert_eq!(*fixture.app.mode.peek(), InputMode::ModalOpen);
}

#[tokio::test]
async fn same_revision_reconnect_submits_the_displayed_nondefault_headless_draft() {
    let (_temp, endpoint) = private_endpoint();
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, None, None);
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    let mut project = fixtures::project_info("project", "main");
    project
        .harnesses
        .insert("z-agent".into(), project.harnesses["codex"].clone());
    let snapshot = fixtures::project_event(Some(project), vec![], 7);
    publish_project(&mut subscriber, snapshot.clone()).await;
    app.until(|app, _| app.fleet.selected_project_revision() == Some(7))
        .await;

    let form = app.open(false);
    app.fill(&form, "z-agent", "Ticket 1", true);
    app.submit(&form);
    app.dom.render_immediate_to_vec();
    let (command, mut original) = wire.request().await;
    drop(command);
    let check = app.until(|_, edits| has_text(edits, "Check Status")).await;
    let retry_button = recovery_button(&app.dom, &check);
    drop(subscriber);
    drop(wire);
    app.until(|_, edits| has_text(edits, "Create as New Ticket"))
        .await;

    let mut wire = Wire::bind(&endpoint);
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    assert!(app.fleet.selected_project_revision().is_none());
    events::click(&app.dom, retry_button);
    wire.assert_quiet(&mut app).await;
    publish_project(&mut subscriber, snapshot).await;
    let edits = app
        .until(|app, _| app.fleet.selected_project_revision() == Some(7))
        .await;
    let selected_harness = element_with(&edits, "value", "z-agent");
    assert!(edits.iter().any(|edit| matches!(
        edit, Mutation::SetAttribute { name: "selected", id, value: AttributeValue::Bool(true), .. }
            if *id == selected_harness
    )));
    assert!(
        edits.iter().any(
            |edit| attribute(edit, "value") == Some((listener(&form, "change", 1), "headless"))
        )
    );

    events::click(&app.dom, retry_button);
    app.dom.render_immediate_to_vec();
    let (command, retried) = wire.request().await;
    let fresh_key = create_key(retried.clone());
    assert_ne!(fresh_key, create_key(original.clone()));
    let ClientRequest::CreateTicket {
        client_request_key,
        mode,
        harness_id,
        ..
    } = &mut original
    else {
        unreachable!()
    };
    assert_eq!(*mode, CreateTicketMode::Headless);
    assert_eq!(harness_id, "z-agent");
    *client_request_key = Some(fresh_key);
    assert_eq!(retried, original);
    reply(
        command,
        ControlReply::Ok {
            ticket_id: Some("T-fresh".into()),
        },
    )
    .await;
    app.until(|app, _| *app.mode.peek() == InputMode::Normal)
        .await;
}

#[tokio::test]
async fn late_cleanup_failure_from_create_and_lookup_survives_a_project_switch() {
    for lookup in [false, true] {
        let mut fixture = RecoveryFixture::connected().await;
        let command = if lookup {
            let LostCreate {
                key, check_status, ..
            } = fixture.lose_create_reply().await;
            fixture.check_status(check_status, key).await
        } else {
            let form = fixture.app.open(false);
            fixture.app.fill(&form, "codex", "Ticket 1", false);
            fixture.submit_create(&form).await.0
        };
        let next = fixtures::project_info("elsewhere", "release");
        publish_project(
            &mut fixture.subscriber,
            fixtures::project_event(Some(next), vec![], 2),
        )
        .await;
        fixture
            .app
            .until(|app, _| app.fleet.selected_project_revision() == Some(2))
            .await;
        reply(
            command,
            ControlReply::Error {
                code: RequestError::AdmissionCleanupFailed,
            },
        )
        .await;
        let warning = format_request_error(RequestError::AdmissionCleanupFailed);
        fixture.app.until(|_, edits| has_text(edits, warning)).await;
        assert_eq!(*fixture.app.mode.peek(), InputMode::ModalOpen);
        fixture.wire.assert_quiet(&mut fixture.app).await;
    }
}

#[tokio::test]
async fn original_receipt_still_selects_its_ticket_after_a_project_switch() {
    let mut fixture = RecoveryFixture::connected().await;
    let LostCreate {
        key, check_status, ..
    } = fixture.lose_create_reply().await;
    let admitted = fixture.publish_match(1).await;
    let button = unselected_board_button(&fixture.expect_advisory_matches(&[&admitted]).await);
    publish_project(
        &mut fixture.subscriber,
        fixtures::project_event(
            Some(fixtures::project_info("new project", "release")),
            vec![],
            2,
        ),
    )
    .await;
    fixture
        .app
        .until(|app, _| app.fleet.selected_project_revision() == Some(2))
        .await;
    let command = fixture.check_status(check_status, key).await;
    fixture.expect_selected(command, admitted, button).await;
}

#[tokio::test]
async fn stale_form_callback_cannot_send_a_request_and_inflight_rejection_allows_fresh_retry() {
    let mut fixture = RecoveryFixture::connected().await;
    let form = fixture.app.open(false);
    fixture.app.fill(&form, "codex", "Ticket 1", false);
    let (old_command, original) = fixture.submit_create(&form).await;
    let new_project = fixtures::project_info("project B", "release");
    publish_project(
        &mut fixture.subscriber,
        fixtures::project_event(Some(new_project), vec![], 2),
    )
    .await;

    // Poll the subscriber without rendering so this dispatch still invokes A's form callback.
    wait_for_revision_without_render(&mut fixture.app, 2).await;
    fixture.app.submit(&form);
    fixture.wire.assert_quiet(&mut fixture.app).await;

    reply(
        old_command,
        ControlReply::Error {
            code: RequestError::InvalidRequest,
        },
    )
    .await;
    fixture
        .app
        .until(|_, edits| {
            edits.iter().any(|edit| {
                matches!(
                    edit,
                    Mutation::SetAttribute {
                        name: "disabled",
                        value: AttributeValue::Bool(false),
                        ..
                    }
                )
            })
        })
        .await;
    let (new_command, new_request) = fixture.submit_create(&form).await;
    assert!(matches!(&new_request, ClientRequest::CreateTicket {
        expected_project_revision: Some(2), base_branch, ..
    } if base_branch == "release"));
    assert_ne!(create_key(original), create_key(new_request));
    reply(
        new_command,
        ControlReply::Ok {
            ticket_id: Some("T-new".into()),
        },
    )
    .await;
    fixture
        .app
        .until(|app, _| *app.mode.peek() == InputMode::Normal)
        .await;
}

async fn wait_for_revision_without_render(app: &mut MountedApp, revision: u64) {
    timeout(DEADLINE, async {
        while app.fleet.selected_project_revision() != Some(revision) {
            app.dom.process_events();
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}

fn open_menu(app: &mut MountedApp) -> Vec<Mutation> {
    events::click(&app.dom, app.project_switcher);
    app.dom.render_immediate_to_vec().edits
}

fn choose_project_action(app: &mut MountedApp, attribute: &str, value: &str) {
    let menu = open_menu(app);
    events::click(&app.dom, element_with(&menu, attribute, value));
    app.dom.render_immediate_to_vec();
}

fn choose_recent(app: &mut MountedApp, path: &str) {
    choose_project_action(app, "title", path);
}

#[tokio::test]
async fn event_before_reply_reorders_three_recents_and_old_reply_cannot_override_a_new_switch() {
    let (_temp, endpoint) = private_endpoint();
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, None, None);
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    let projects = ["A", "B spécial", "C"].map(|name| fixtures::project_info(name, "main"));
    let [a, b, c] = projects.each_ref().map(|project| project.path.clone());
    publish_project(
        &mut subscriber,
        fixtures::project_event(
            Some(projects[0].clone()),
            vec![a.clone(), b.clone(), c.clone()],
            1,
        ),
    )
    .await;
    app.until(|app, _| app.fleet.selected_project_revision() == Some(1))
        .await;
    wire.assert_quiet(&mut app).await;
    let menu = open_menu(&mut app);
    let recent_at = |index: usize| element_with(&menu, "id", &format!("recent-project-{index}"));
    for (index, path) in [&a, &b, &c].into_iter().enumerate() {
        assert_eq!(recent_at(index), element_with(&menu, "title", path));
    }
    events::click(&app.dom, recent_at(1));
    app.dom.render_immediate_to_vec();
    let (old, observed) = wire.request().await;
    assert_eq!(observed, ClientRequest::SelectProject { path: b.clone() });

    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(projects[1].clone()), vec![b.clone(), a, c.clone()], 2),
    )
    .await;
    app.until(|app, _| app.fleet.selected_project_revision() == Some(2))
        .await;
    wire.assert_quiet(&mut app).await;
    let next_menu = open_menu(&mut app);
    assert_eq!(
        element_with(&next_menu, "id", "recent-project-0"),
        element_with(&next_menu, "title", &b),
    );
    events::click(&app.dom, element_with(&next_menu, "title", &c));
    app.dom.render_immediate_to_vec();
    let (new, observed) = wire.request().await;
    assert_eq!(observed, ClientRequest::SelectProject { path: c });

    reply(
        old,
        ControlReply::Error {
            code: RequestError::InvalidRequest,
        },
    )
    .await;
    wire.assert_quiet(&mut app).await;
    events::click(&app.dom, app.project_switcher);
    assert!(
        !app.dom.render_immediate_to_vec().edits.iter().any(|edit| {
            attribute(edit, "aria-expanded") == Some((app.project_switcher, "true"))
        })
    );
    reply(
        new,
        ControlReply::Error {
            code: RequestError::Busy,
        },
    )
    .await;
    app.until(|_, edits| {
        has_text(
            edits,
            "The daemon is admitting a ticket or switching projects. Try again shortly.",
        )
    })
    .await;
    assert_eq!(app.fleet.selected_project_revision(), Some(2));
}

#[tokio::test]
async fn deferred_picker_is_discarded_after_disconnect_and_modal_open_blocks_activation() {
    let (_temp, endpoint) = private_endpoint();
    let (finish, pick) = tokio::sync::oneshot::channel::<Option<std::path::PathBuf>>();
    let pick = Rc::new(std::cell::RefCell::new(Some(pick)));
    let calls = Rc::new(Cell::new(0));
    let picker = ProjectPicker(Rc::new({
        let calls = calls.clone();
        move || {
            calls.set(calls.get() + 1);
            let pick = pick.borrow_mut().take();
            Box::pin(async move {
                match pick {
                    Some(result) => result.await.unwrap(),
                    None => None,
                }
            })
        }
    }));
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, None, Some(picker));
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    let project = fixtures::project_info("first", "main");
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(project.clone()), vec![], 8),
    )
    .await;
    app.until(|app, _| app.fleet.selected_project_revision() == Some(8))
        .await;
    app.open(false);
    events::click(&app.dom, app.project_switcher);
    assert_eq!(calls.get(), 0);
    app.key(app.root, Key::Escape);
    app.until(|app, _| *app.mode.peek() == InputMode::Normal)
        .await;

    let menu = open_menu(&mut app);
    let action = element_with(&menu, "class", PROJECT_ACTION_CLASS);
    events::click(&app.dom, action);
    events::click(&app.dom, action);
    app.until(|_, _| calls.get() == 1).await;
    drop(subscriber);
    drop(wire);
    app.until(|app, _| !*app.fleet.daemon_connected.peek())
        .await;

    let mut wire = Wire::bind(&endpoint);
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    events::click(&app.dom, app.project_switcher);
    events::click(&app.dom, app.new_ticket);
    assert_eq!(*app.mode.peek(), InputMode::Normal);
    let replacement = fixtures::project_info("replacement", "release");
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(replacement), vec![], 1),
    )
    .await;
    app.until(|app, _| app.fleet.selected_project_revision() == Some(1))
        .await;
    finish.send(Some(project.path.into())).unwrap();
    wire.assert_quiet(&mut app).await;

    let menu = open_menu(&mut app);
    events::click(&app.dom, element_with(&menu, "class", PROJECT_ACTION_CLASS));
    app.until(|_, _| calls.get() == 2).await;
    wire.assert_quiet(&mut app).await;
    let reopened = open_menu(&mut app);
    assert_eq!(
        element_with(&reopened, "aria-expanded", "true"),
        app.project_switcher
    );
    assert_eq!(app.fleet.selected_project_revision(), Some(1));
}

struct FocusProbe(Rc<Cell<usize>>);

impl dioxus::html::RenderedElementBacking for FocusProbe {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn set_focus(
        &self,
        focus: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = dioxus::html::MountedResult<()>>>> {
        if focus {
            self.0.set(self.0.get() + 1);
        }
        Box::pin(async { Ok(()) })
    }
}

fn mount_focus_probe(app: &MountedApp, element: ElementId, focus: &Rc<Cell<usize>>) {
    let focus = focus.clone();
    let backing: Box<dyn Fn() -> MountedData> =
        Box::new(move || MountedData::new(FocusProbe(focus.clone())));
    events::dispatch(&app.dom, element, "mounted", backing, false);
}

fn has_static_attribute(nodes: &[TemplateNode], name: &str, value: &str) -> bool {
    nodes.iter().any(|node| match node {
        TemplateNode::Element {
            attrs, children, ..
        } => {
            attrs.iter().any(|attr| {
                matches!(attr, TemplateAttribute::Static { name: key, value: text, .. }
                    if *key == name && *text == value
                )
            }) || has_static_attribute(children, name, value)
        }
        _ => false,
    })
}

fn has_rendered_attribute(node: &VNode, name: &str, value: &str) -> bool {
    has_static_attribute(node.template.roots, name, value)
        || node.dynamic_nodes.iter().any(|child| match child {
            DynamicNode::Fragment(nodes) => nodes
                .iter()
                .any(|node| has_rendered_attribute(node, name, value)),
            _ => false,
        })
}

#[tokio::test]
async fn menu_focus_moves_to_open_action_returns_on_escape_and_closes_on_departure() {
    let (_temp, endpoint) = private_endpoint();
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, None, None);
    let _subscriber = accept_subscription(&mut wire, &mut app).await;
    let trigger_focus = Rc::new(Cell::new(0));
    mount_focus_probe(&app, app.project_switcher, &trigger_focus);

    let menu = open_menu(&mut app);
    assert_eq!(
        element_with(&menu, "aria-expanded", "true"),
        app.project_switcher
    );
    let action = element_with(&menu, "class", PROJECT_ACTION_CLASS);
    let action_focus = Rc::new(Cell::new(0));
    mount_focus_probe(&app, action, &action_focus);
    app.until(|_, _| action_focus.get() == 1).await;

    let root = app.dom.get_scope(ScopeId::APP).unwrap().root_node();
    let header = component_root(&app.dom, root, "TopCommandHeader").unwrap();
    let switcher = component_root(&app.dom, header, "ProjectSwitcher").unwrap();
    assert!(has_static_attribute(
        switcher.template.roots,
        "aria-controls",
        "project-menu"
    ));
    assert!(has_rendered_attribute(switcher, "id", "project-menu"));
    assert!(has_rendered_attribute(switcher, "role", "group"));
    assert!(has_rendered_attribute(switcher, "aria-label", "Projects"));
    let group = listener(&menu, "focusout", 0);
    events::dispatch(&app.dom, group, "focusout", (), true);
    events::dispatch(&app.dom, group, "focusin", (), true);
    assert!(
        !app.dom.render_immediate_to_vec().edits.iter().any(|edit| {
            attribute(edit, "aria-expanded") == Some((app.project_switcher, "false"))
        })
    );

    app.key(action, Key::Escape);
    let closed = app.until(|_, _| trigger_focus.get() == 1).await;
    assert_eq!(
        element_with(&closed, "aria-expanded", "false"),
        app.project_switcher
    );
    let menu = open_menu(&mut app);
    let group = listener(&menu, "focusout", 0);
    events::dispatch(&app.dom, group, "focusout", (), true);
    let departed = app
        .until(|app, edits| {
            edits.iter().any(|edit| {
                attribute(edit, "aria-expanded") == Some((app.project_switcher, "false"))
            })
        })
        .await;
    assert!(removes_node(&departed, group));
    assert_eq!(trigger_focus.get(), 1);
    wire.assert_quiet(&mut app).await;
}

#[tokio::test]
async fn switching_clears_existing_project_validation_and_missing_harness_feedback() {
    let (_temp, endpoint) = private_endpoint();
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, None, None);
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    let mut project = fixtures::project_info("first", "main");
    let mut missing = project.harnesses["codex"].clone();
    missing.available = false;
    project.harnesses.insert("missing".into(), missing);
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(project), vec![], 1),
    )
    .await;
    app.until(|app, _| app.fleet.selected_project_revision() == Some(1))
        .await;
    let form = app.open(false);
    app.field(listener(&form, "change", 0), "change", "missing");
    app.submit(&form);
    let feedback = app
        .until(|_, edits| {
            has_text(
                edits,
                "The selected harness CLI is not installed. Install it or choose another harness.",
            )
        })
        .await;
    let warning = element_with(&feedback, "class", MODAL_WARNING_CLASS);
    let error = element_with(&feedback, "class", FAILED_TEXT);
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(fixtures::project_info("second", "release")), vec![], 2),
    )
    .await;
    app.until(|_, edits| removes_node(edits, warning) && removes_node(edits, error))
        .await;
    wire.assert_quiet(&mut app).await;
}

#[tokio::test]
async fn selection_transport_preserves_error_codes_for_user_feedback() {
    use ui_app::project_switch::{SelectProjectError, format_selection_error, send_select_project};

    let (_temp, endpoint) = private_endpoint();
    let mut wire = Wire::bind(&endpoint);
    let project = fixtures::project_info("valid-looking", "main");
    for (code, message) in [
        (
            RequestError::Busy,
            "The daemon is admitting a ticket or switching projects. Try again shortly.",
        ),
        (
            RequestError::SessionIo,
            "The daemon could not load or save project settings. The previous project remains active.",
        ),
        (
            RequestError::UnsupportedVersion,
            "Update fleet-daemon and fleet-ui together to open projects.",
        ),
        (
            RequestError::UnsupportedRequest,
            "Update fleet-daemon and fleet-ui together to open projects.",
        ),
        (
            RequestError::NotFound,
            "The daemon rejected the project selection.",
        ),
    ] {
        let respond = async {
            let (command, observed) = wire.request().await;
            assert_eq!(
                observed,
                ClientRequest::SelectProject {
                    path: project.path.clone()
                }
            );
            reply(command, ControlReply::Error { code }).await;
        };
        let (result, ()) = tokio::join!(
            send_select_project(&endpoint, Path::new(&project.path), DEADLINE),
            respond
        );
        let error = result.unwrap_err();
        assert_eq!(error, SelectProjectError::Rejected(code));
        assert_eq!(format_selection_error(&error), message);
    }
}

fn choose_folder(app: &mut MountedApp) {
    choose_project_action(app, "class", PROJECT_ACTION_CLASS);
}

fn shows_message(app: &MountedApp, message: &str) -> bool {
    fn contains(dom: &VirtualDom, node: &VNode, message: &str) -> bool {
        node.dynamic_nodes
            .iter()
            .enumerate()
            .any(|(index, child)| match child {
                DynamicNode::Text(text) => text.value.contains(message),
                DynamicNode::Fragment(children) => {
                    children.iter().any(|child| contains(dom, child, message))
                }
                DynamicNode::Component(component) => component
                    .mounted_scope(index, node, dom)
                    .is_some_and(|scope| contains(dom, scope.root_node(), message)),
                DynamicNode::Placeholder(_) => false,
            })
    }
    let root = app.dom.get_scope(ScopeId::APP).unwrap().root_node();
    contains(&app.dom, root, message)
}

fn unrepresentable_component() -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(vec![0xff])
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xd800])
    }
}

#[tokio::test]
async fn invalid_picker_paths_and_closed_command_endpoint_show_sanitized_errors() {
    let (temp, endpoint) = private_endpoint();
    let project = fixtures::project_info("valid project", "main");
    let paths = Rc::new(std::cell::RefCell::new(
        [
            Path::new("relative-private-path").to_path_buf(),
            temp.path().join(unrepresentable_component()),
            Path::new(&project.path).to_path_buf(),
            Path::new(&project.path).to_path_buf(),
        ]
        .into_iter(),
    ));
    let picker = ProjectPicker(Rc::new({
        let paths = paths.clone();
        move || {
            let path = paths
                .borrow_mut()
                .next()
                .expect("unexpected picker invocation");
            Box::pin(async move { Some(path) })
        }
    }));
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, None, Some(picker));
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    publish_project(&mut subscriber, fixtures::project_event(None, vec![], 0)).await;
    app.until(|app, _| app.fleet.project_ready()).await;

    let invalid = "Choose the root of a valid Git checkout with valid Fleet configuration.";
    for remaining in [3, 2] {
        choose_folder(&mut app);
        app.until(|app, _| paths.borrow().len() == remaining && shows_message(app, invalid))
            .await;
        assert!(!shows_message(&app, "relative-private-path"));
        assert!(!shows_message(&app, &temp.path().display().to_string()));
        assert!(app.fleet.selected_project_revision().is_none());
        wire.assert_quiet(&mut app).await;
    }

    // Keep replay connected while removing the listener for new commands.
    wire.retire(&endpoint);
    let unreachable = "Could not connect to the daemon. Reconnect and try again.";
    choose_folder(&mut app);
    app.until(|app, _| shows_message(app, unreachable)).await;
    assert!(!shows_message(&app, invalid));
    assert!(!shows_message(&app, &endpoint.to_string_lossy()));
    assert!(*app.fleet.daemon_connected.peek());
    assert!(app.fleet.selected_project_revision().is_none());

    let mut wire = Wire::bind(&endpoint);
    choose_folder(&mut app);
    assert!(!shows_message(&app, unreachable));
    let (command, observed) = wire.request().await;
    assert_eq!(
        observed,
        ClientRequest::SelectProject {
            path: project.path.clone()
        }
    );
    reply(command, ControlReply::Ok { ticket_id: None }).await;
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(project), vec![], 1),
    )
    .await;
    app.until(|app, edits| {
        app.fleet.selected_project_revision() == Some(1) && has_text(edits, "valid project")
    })
    .await;
    wire.assert_quiet(&mut app).await;
}

#[tokio::test]
async fn switching_clears_configuration_warning_and_rejects_unsupported_headless_draft() {
    let (_temp, endpoint) = private_endpoint();
    let fixture = with_all_harnesses_available(SpawnContext::from_dirs(None, None));
    let warning_text = fixture.config_warning.clone().unwrap();
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, Some(fixture), None);
    let mut subscriber = accept_subscription(&mut wire, &mut app).await;
    let form = app.open(false);
    assert!(shows_message(&app, &warning_text));
    app.fill(&form, "codex", "Keep this draft", true);
    app.dom.render_immediate_to_vec();

    let mut next = fixtures::project_info("interactive project", "release");
    next.harnesses.get_mut("codex").unwrap().supports_headless = false;
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(next), vec![], 2),
    )
    .await;
    let mode = listener(&form, "change", 1);
    app.until(|app, edits| {
        !shows_message(app, &warning_text)
            && edits
                .iter()
                .any(|edit| attribute(edit, "value") == Some((mode, "interactive")))
    })
    .await;
    wire.assert_quiet(&mut app).await;
    app.field(mode, "change", "headless");
    app.until(|_, edits| {
        edits
            .iter()
            .any(|edit| attribute(edit, "value") == Some((mode, "headless")))
    })
    .await;
    app.submit(&form);
    app.until(|_, edits| has_text(edits, "This harness has no headless arguments configured."))
        .await;
    assert_eq!(*app.mode.peek(), InputMode::ModalOpen);
    wire.assert_quiet(&mut app).await;
}

#[tokio::test]
async fn lost_selection_reply_is_reconciled_by_reconnect_replay_without_resending() {
    let (_temp, endpoint) = private_endpoint();
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, None, None);
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    let old = fixtures::project_info("old project", "main");
    let new = fixtures::project_info("replayed project", "release");
    let recents = vec![new.path.clone()];
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(old), recents.clone(), 1),
    )
    .await;
    app.until(|app, _| app.fleet.selected_project_revision() == Some(1))
        .await;

    choose_recent(&mut app, &new.path);
    let (command, observed) = wire.request().await;
    assert_eq!(
        observed,
        ClientRequest::SelectProject {
            path: new.path.clone()
        }
    );
    drop(command);
    let message =
        "The daemon did not confirm the switch. Check the current project before trying again.";
    app.until(|app, _| shows_message(app, message)).await;
    assert_eq!(app.fleet.selected_project_revision(), Some(1));

    drop(subscriber);
    drop(wire);
    app.until(|app, _| !*app.fleet.daemon_connected.peek() && !shows_message(app, message))
        .await;
    let mut wire = Wire::bind(&endpoint);
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    assert!(!app.fleet.project_ready());
    publish_project(
        &mut subscriber,
        fixtures::project_event(Some(new), recents, 2),
    )
    .await;
    app.until(|app, edits| {
        app.fleet.selected_project_revision() == Some(2) && has_text(edits, "replayed project")
    })
    .await;
    assert!(!shows_message(&app, message));
    assert!(!shows_message(&app, "Opening project…"));
    wire.assert_quiet(&mut app).await;
    let edits = open_menu(&mut app);
    assert_eq!(
        element_with(&edits, "aria-expanded", "true"),
        app.project_switcher
    );
    wire.assert_quiet(&mut app).await;
}
