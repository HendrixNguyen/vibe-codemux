use core_protocol::ProjectInfo;
use ui_app::{fleet_state::use_fleet_ui_state, spawn_modal::SpawnTicketModal};

use super::*;

const WARNING: &str = "Sign in to this harness interactively before running Headless Full-Auto, or switch to Interactive PTY.";

fn click(dom: &VirtualDom, id: &str) {
    events::click(dom, inspection::by_id(dom, id).element_id(dom));
}

fn has_id(dom: &VirtualDom, id: &str) -> bool {
    inspection::find(dom, &[("id", id)]).is_some()
}

fn submit_disabled(dom: &VirtualDom) -> bool {
    inspection::by_id(dom, "spawn-submit").bool_attr("disabled") == Some(true)
}

fn auth_slot_fixture(endpoint: std::ffi::OsString) -> Element {
    let fleet = use_fleet_ui_state(endpoint.clone());
    let submission = use_signal(Default::default);
    let snapshot = fleet.project_snapshot.read();
    if let Some(project) = snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.project.as_ref())
    {
        rsx! {
            SpawnTicketModal {
                endpoint,
                fleet,
                context: SpawnContext::from_project(project),
                project_revision: fleet.selected_project_revision().unwrap(),
                submission,
                on_close: |_| (),
                on_created: |_| (),
                auth_action_slot: rsx! { span { id: "fixture-sign-in", "Fixture sign in" } },
            }
        }
    } else {
        rsx! {}
    }
}

async fn publish(subscriber: &mut WireStream, project: &ProjectInfo, revision: u64) {
    frame(
        subscriber,
        json!(ControlMessage::new(fixtures::project_event(
            Some(project.clone()),
            vec![],
            revision
        ))),
    )
    .await;
}

#[tokio::test]
async fn headless_guard_blocks_not_signed_in_and_exposes_action_slot() {
    let (_temp, endpoint) = private_endpoint();
    let mut wire = Wire::bind(&endpoint);
    let mut project = fixtures::project_info("fixture", "main");
    let codex = project.harnesses.get_mut("codex").unwrap();
    codex.auth_readiness = AuthReadiness::NotSignedIn;
    let mut missing = codex.clone();
    missing.available = false;
    project.harnesses.insert("claude-code".into(), missing);
    let mut dom = VirtualDom::new_with_props(auth_slot_fixture, endpoint);
    dom.rebuild_to_vec();
    let mut subscriber = timeout(DEADLINE, async {
        tokio::select! {
            stream = wire.accept() => stream,
            () = async { loop {
                dom.wait_for_work().await;
                dom.render_immediate_to_vec();
            } } => unreachable!(),
        }
    })
    .await
    .unwrap();
    publish(&mut subscriber, &project, 1).await;
    let form = timeout(DEADLINE, async {
        loop {
            let edits = dom.render_immediate_to_vec().edits;
            if has_id(&dom, "spawn-submit") {
                break edits;
            }
            dom.wait_for_work().await;
        }
    })
    .await
    .unwrap();
    assert!(has_text(&form, "Codex CLI (Not signed in)"));
    assert!(has_text(&form, "Claude Code (Not installed)"));
    assert!(!submit_disabled(&dom));
    events::dispatch(
        &dom,
        listener(&form, "change", 1),
        "change",
        "headless".to_owned(),
        true,
    );
    let edits = dom.render_immediate_to_vec().edits;
    assert!(has_text(&edits, WARNING));
    for id in [
        "spawn-headless-auth-guard",
        "spawn-auth-action-slot",
        "fixture-sign-in",
    ] {
        assert!(has_id(&dom, id), "missing {id}");
    }
    assert!(submit_disabled(&dom));
    events::dispatch(
        &dom,
        listener(&form, "submit", 0),
        "submit",
        String::new(),
        true,
    );
    assert!(has_text(&dom.render_immediate_to_vec().edits, WARNING));
    assert!(
        timeout(Duration::from_millis(150), wire.accept())
            .await
            .is_err()
    );
}

async fn assert_create_mode(
    wire: &mut Wire,
    app: &mut MountedApp,
    form: &[Mutation],
    expected_mode: CreateTicketMode,
    revision: u64,
) {
    assert!(!submit_disabled(&app.dom));
    app.submit(form);
    app.dom.render_immediate_to_vec();
    let (command, actual) = wire.request().await;
    let ClientRequest::CreateTicket {
        harness_id,
        mode,
        base_branch,
        title,
        prompt,
        expected_project_revision,
        ..
    } = actual
    else {
        panic!("expected CreateTicket, got {actual:?}");
    };
    assert_eq!(harness_id, "opencode");
    assert_eq!(mode, expected_mode);
    assert_eq!(base_branch, "main");
    assert_eq!(title, "Preserve the draft");
    assert_eq!(prompt, PROMPT);
    assert_eq!(expected_project_revision, Some(revision));
    reply(
        command,
        ControlReply::Error {
            code: RequestError::Busy,
        },
    )
    .await;
    app.until(|_, edits| has_text(edits, format_request_error(RequestError::Busy)))
        .await;
}

#[tokio::test]
async fn refresh_auth_and_interactive_switch_unlock_submission() {
    let (_temp, endpoint) = private_endpoint();
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::mount(&endpoint, None, None);
    let mut subscriber = connect_subscription(&mut wire, &mut app).await;
    let mut project = fixtures::project_info("fixture", "main");
    let mut opencode = project.harnesses["codex"].clone();
    opencode.binary = "opencode".into();
    opencode.auth_readiness = AuthReadiness::NotSignedIn;
    project.harnesses.insert("opencode".into(), opencode);
    publish(&mut subscriber, &project, 1).await;
    app.until(|app, _| app.fleet.selected_project_revision() == Some(1))
        .await;
    let form = app.open(false);
    app.fill(&form, "opencode", "Preserve the draft", true);
    app.dom.render_immediate_to_vec();
    assert!(submit_disabled(&app.dom));

    click(&app.dom, "spawn-switch-interactive");
    app.dom.render_immediate_to_vec();
    assert!(!has_id(&app.dom, "spawn-headless-auth-guard"));
    assert_create_mode(&mut wire, &mut app, &form, CreateTicketMode::Interactive, 1).await;
    app.field(listener(&form, "change", 1), "change", "headless");
    app.dom.render_immediate_to_vec();

    click(&app.dom, "spawn-refresh-auth");
    let checking = app.dom.render_immediate_to_vec().edits;
    assert!(has_text(&checking, "Checking…"));
    let (command, actual) = wire.request().await;
    assert_eq!(
        actual,
        ClientRequest::RefreshHarnessAuth {
            harness_id: Some("opencode".into())
        }
    );
    click(&app.dom, "spawn-refresh-auth");
    wire.assert_quiet(&mut app).await;
    project
        .harnesses
        .get_mut("opencode")
        .unwrap()
        .auth_readiness = AuthReadiness::Ready;
    publish(&mut subscriber, &project, 2).await;
    reply(command, ControlReply::Ok { ticket_id: None }).await;
    let refreshed = app
        .until(|app, _| {
            app.fleet.selected_project_revision() == Some(2) && !submit_disabled(&app.dom)
        })
        .await;
    assert!(refreshed.iter().any(|edit| {
        attribute(edit, "data-auth-readiness").is_some_and(|(_, state)| state == "ready")
    }));
    assert!(!has_id(&app.dom, "spawn-headless-auth-guard"));
    assert_create_mode(&mut wire, &mut app, &form, CreateTicketMode::Headless, 2).await;

    project
        .harnesses
        .get_mut("opencode")
        .unwrap()
        .auth_readiness = AuthReadiness::Unknown;
    publish(&mut subscriber, &project, 3).await;
    app.until(|app, _| app.fleet.selected_project_revision() == Some(3))
        .await;
    assert_create_mode(&mut wire, &mut app, &form, CreateTicketMode::Headless, 3).await;
}
