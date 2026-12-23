#[path = "support/css.rs"]
mod css;
#[path = "support/click.rs"]
mod events;
#[path = "support/ipc.rs"]
mod fixtures;
#[path = "spawn_modal/project_switch.rs"]
mod project_switch;
mod support;

use std::{collections::BTreeSet, ffi::OsStr, fs, path::Path, process::Command, time::Duration};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, PROTOCOL_VERSION, RequestError,
    ServerEvent, TicketLane,
};
use daemon::{
    Lifecycle,
    admission::TrustedProject,
    local_ipc::{IpcServer, viewport::ViewportRegistry},
    session_dispatch::{self, DispatchConfig},
};
use dioxus::{
    core::{
        AttributeValue, DynamicNode, ElementId, Mutation, TemplateAttribute, TemplateNode, VNode,
    },
    prelude::*,
};
use fixtures::{DEADLINE, private_endpoint, start_server, ticket};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, watch},
    time::{sleep, timeout},
};
use ui_app::{
    App, ControlEndpoint,
    badges::FAILED_TEXT,
    chrome::{InputMode, NEW_TICKET_BUTTON_CLASS},
    create_ticket::{
        CreateTicketError, CreateTicketOutcome, format_request_error, generate_client_request_key,
        send_create_ticket, send_create_ticket_with_timeout,
    },
    fleet_state::FleetUiState,
    spawn_modal::{
        MODAL_BACKDROP_CLASS, MODAL_CANCEL_CLASS, MODAL_INPUT_CLASS, MODAL_PANEL_CLASS,
        MODAL_SUBMIT_CLASS, MODAL_WARNING_CLASS, ModalKeyAction, SpawnContext, SpawnFormDraft,
        evaluate_modal_key,
    },
};

const WORKING: TicketLane = TicketLane::Working {
    activity_summary: None,
};
const PROMPT: &str = "Fix \"quotes\" & preserve {prompt}\nnext line";

#[test]
fn evaluate_modal_key_enforces_mode_modifier_and_input_guards() {
    let n = Key::Character("n".into());
    let none = Modifiers::empty();
    use InputMode::{ModalOpen, Normal};
    use ModalKeyAction::{CloseModal, Ignore, OpenModal};
    for (mode, key, modifiers, editable, connected, submitting, action) in [
        (Normal, &n, none, false, true, false, OpenModal),
        (Normal, &n, Modifiers::CONTROL, false, true, false, Ignore),
        (Normal, &n, Modifiers::META, false, true, false, Ignore),
        (Normal, &n, Modifiers::ALT, false, true, false, Ignore),
        (Normal, &n, Modifiers::SHIFT, false, true, false, Ignore),
        (Normal, &n, none, true, true, false, Ignore),
        (Normal, &n, none, false, false, false, Ignore),
        (ModalOpen, &n, none, true, true, false, Ignore),
        (
            ModalOpen,
            &Key::Escape,
            none,
            true,
            false,
            false,
            CloseModal,
        ),
        (ModalOpen, &Key::Escape, none, true, true, true, Ignore),
    ] {
        assert_eq!(
            evaluate_modal_key(mode, key, modifiers, editable, connected, submitting),
            action
        );
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn seed_repo(repo: &Path) {
    git(repo, &["init", "--initial-branch=main"]);
    git(repo, &["add", ".fleet"]);
    let tree = git(repo, &["write-tree"]);
    let commit = git(
        repo,
        &[
            "-c",
            "user.name=Fleet Test",
            "-c",
            "user.email=fleet@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            &tree,
            "-m",
            "Fixture",
        ],
    );
    git(repo, &["update-ref", "HEAD", &commit]);
}

fn harness_config(id: &str, binary: &str, interactive: &[&str], headless: &[&str]) -> String {
    format!(
        "[harnesses.{id}]\nbinary = {}\ninteractive_args = {}\nheadless_args = {}\nstrengths = []\ncost_tier = 'low'\n",
        json!(binary),
        json!(interactive),
        json!(headless),
    )
}

#[test]
fn spawn_context_hydrates_harnesses_branches_and_validates_form() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let repo = temp.path().join("repo");
    fs::create_dir_all(home.join(".agent-fleet")).unwrap();
    fs::create_dir_all(repo.join(".fleet")).unwrap();
    fs::write(
        home.join(".agent-fleet/harnesses.toml"),
        harness_config("global", "global-exe", &[], &[])
            + &harness_config("codex", "global-codex", &[], &[]),
    )
    .unwrap();
    let config = repo.join(".fleet/config.toml");
    let harnesses = repo.join(".fleet/harnesses.toml");
    fs::write(&config, "base_branch = 'release'\n").unwrap();
    fs::write(
        &harnesses,
        harness_config("codex", "project-codex", &[], &["{prompt}"]),
    )
    .unwrap();
    seed_repo(&repo);
    for branch in ["release", "feature"] {
        git(
            &repo,
            &["update-ref", &format!("refs/heads/{branch}"), "HEAD"],
        );
    }
    let context = SpawnContext::from_dirs(Some(&home), Some(&repo));
    assert_eq!(context.profiles["codex"].binary, "project-codex");
    assert_eq!(context.profiles["global"].binary, "global-exe");
    assert_eq!(context.base_branches, ["release", "feature", "main"]);
    assert!(context.config_warning.is_none());
    let valid = SpawnFormDraft {
        harness_id: "codex".into(),
        base_branch: "release".into(),
        mode: CreateTicketMode::Headless,
        title: " A title ".into(),
        prompt: PROMPT.into(),
    };
    assert!(valid.validate(&context.profiles).is_ok());
    for (field, invalid) in [
        ("title", " ".into()),
        ("title", "é".repeat(129)),
        ("title", "bad\n".into()),
        ("prompt", "\t".into()),
        ("prompt", "bad\0".into()),
        ("prompt", "é".repeat(4097)),
        ("base", "".into()),
        ("base", "bad\t".into()),
        ("harness", "missing".into()),
        ("harness", "global".into()),
    ] {
        let mut draft = valid.clone();
        match field {
            "title" => draft.title = invalid,
            "prompt" => draft.prompt = invalid,
            "base" => draft.base_branch = invalid,
            "harness" => draft.harness_id = invalid,
            _ => unreachable!(),
        }
        assert!(draft.validate(&context.profiles).is_err(), "{field}");
    }
    fs::write(&config, "[").unwrap();
    fs::write(&harnesses, "[").unwrap();
    let invalid = SpawnContext::from_dirs(Some(&home), Some(&repo));
    assert_eq!(
        invalid.profiles,
        core_protocol::project_harnesses(&core_protocol::default_profiles(), &repo)
    );
    assert_eq!(invalid.base_branches, ["main", "feature", "release"]);
    assert!(invalid.config_warning.is_some());
    assert_eq!(SpawnContext::from_dirs(None, None).base_branches, ["main"]);
}

fn with_all_harnesses_available(mut context: SpawnContext) -> SpawnContext {
    for profile in context.profiles.values_mut() {
        profile.available = true;
    }
    context
}

#[test]
fn spawn_context_detects_checkout_relative_harness() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join(".fleet")).unwrap();
    fs::create_dir_all(repo.join("tools")).unwrap();
    let executable = repo.join("tools/afm101-harness.exe");
    fs::write(&executable, "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        repo.join(".fleet/harnesses.toml"),
        harness_config("codex", "./tools/afm101-harness.exe", &[], &[]),
    )
    .unwrap();
    assert!(SpawnContext::from_dirs(Some(temp.path()), Some(&repo)).is_harness_available("codex"));
    fs::remove_file(executable).unwrap();
    assert!(!SpawnContext::from_dirs(Some(temp.path()), Some(&repo)).is_harness_available("codex"));
}

#[test]
fn spawn_draft_prefers_the_first_installed_harness_and_falls_back() {
    let mut context = SpawnContext::from_dirs(None, None);
    context
        .profiles
        .values_mut()
        .for_each(|profile| profile.available = false);
    assert_eq!(
        SpawnFormDraft::for_context(&context).harness_id,
        "claude-code"
    );
    context.profiles.get_mut("codex").unwrap().available = true;
    context.profiles.get_mut("opencode").unwrap().available = true;
    assert_eq!(SpawnFormDraft::for_context(&context).harness_id, "codex");
}

fn attribute<'a>(edit: &'a Mutation, attribute: &str) -> Option<(ElementId, &'a str)> {
    if let Mutation::SetAttribute {
        name,
        value: AttributeValue::Text(value),
        id,
        ..
    } = edit
        && *name == attribute
    {
        Some((*id, value))
    } else {
        None
    }
}

fn listener(edits: &[Mutation], event: &str, index: usize) -> ElementId {
    edits
        .iter()
        .filter_map(|edit| match edit {
            Mutation::NewEventListener { name, id } if *name == event => Some(*id),
            _ => None,
        })
        .nth(index)
        .unwrap_or_else(|| panic!("missing {event} listener at index {index}"))
}

fn has_text(edits: &[Mutation], expected: &str) -> bool {
    edits.iter().any(|edit| match edit {
        Mutation::CreateTextNode { value, .. } | Mutation::SetText { value, .. } => {
            value == expected
        }
        _ => false,
    })
}

fn removes_node(edits: &[Mutation], node: ElementId) -> bool {
    edits.iter().any(|edit| {
        matches!(edit,
            Mutation::Remove { id } | Mutation::ReplaceWith { id, .. } if *id == node
        )
    })
}

fn component_root<'a>(dom: &'a VirtualDom, node: &VNode, name: &str) -> Option<&'a VNode> {
    node.dynamic_nodes
        .iter()
        .enumerate()
        .find_map(|(index, dynamic)| match dynamic {
            DynamicNode::Component(component) if component.name.ends_with(name) => {
                Some(component.mounted_scope(index, node, dom)?.root_node())
            }
            DynamicNode::Fragment(nodes) => nodes
                .iter()
                .find_map(|node| component_root(dom, node, name)),
            _ => None,
        })
}

fn has_static_text(nodes: &[TemplateNode], label: &str) -> bool {
    nodes.iter().any(|node| match node {
        TemplateNode::Text { text } => *text == label,
        TemplateNode::Element { children, .. } => has_static_text(children, label),
        _ => false,
    })
}

struct MountedApp {
    dom: VirtualDom,
    fleet: FleetUiState,
    mode: Signal<InputMode>,
    root: ElementId,
    new_ticket: ElementId,
    project_switcher: ElementId,
}

impl MountedApp {
    fn new(endpoint: &OsStr, context: SpawnContext) -> Self {
        Self::mount(endpoint, Some(context), None)
    }

    fn mount(
        endpoint: &OsStr,
        context: Option<SpawnContext>,
        picker: Option<ui_app::project_picker::ProjectPicker>,
    ) -> Self {
        let mut dom = VirtualDom::new(App);
        dom.provide_root_context(ControlEndpoint(endpoint.into()));
        if let Some(context) = context {
            dom.provide_root_context(context);
        }
        if let Some(picker) = picker {
            dom.provide_root_context(picker);
        }
        let edits = dom.rebuild_to_vec().edits;
        let root = listener(&edits, "keydown", 0);
        let new_ticket = edits
            .iter()
            .filter_map(|edit| attribute(edit, "class"))
            .find(|(_, value)| *value == NEW_TICKET_BUTTON_CLASS)
            .unwrap()
            .0;
        let project_switcher = edits
            .iter()
            .filter_map(|edit| attribute(edit, "class"))
            .find(|(_, value)| *value == ui_app::chrome::PROJECT_TRIGGER_CLASS)
            .unwrap()
            .0;
        let fleet = dom.in_scope(ScopeId::APP, consume_context);
        let mode = dom.in_scope(ScopeId::APP, consume_context);
        assert!(has_text(&edits, "Normal mode"));
        assert!(!has_text(&edits, "Task prompt"));
        Self {
            dom,
            fleet,
            mode,
            root,
            new_ticket,
            project_switcher,
        }
    }

    async fn until(&mut self, ready: impl Fn(&Self, &[Mutation]) -> bool) -> Vec<Mutation> {
        let mut edits = Vec::new();
        timeout(DEADLINE, async {
            loop {
                edits.extend(self.dom.render_immediate_to_vec().edits);
                if ready(self, &edits) {
                    return;
                }
                tokio::select! {
                    () = self.dom.wait_for_work() => {},
                    () = sleep(Duration::from_millis(5)) => {},
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("UI did not reach the expected state. Edits: {edits:?}"));
        edits
    }

    fn key(&self, id: ElementId, key: Key) {
        events::dispatch(&self.dom, id, "keydown", key, true);
    }

    fn open(&mut self, via_key: bool) -> Vec<Mutation> {
        if via_key {
            self.key(self.root, Key::Character("n".into()));
        } else {
            events::click(&self.dom, self.new_ticket);
        }
        let edits = self.dom.render_immediate_to_vec().edits;
        assert_eq!(*self.mode.peek(), InputMode::ModalOpen);
        assert!(has_text(&edits, "Modal open"));
        assert!(has_text(&edits, "Esc"));
        assert!(has_text(&edits, " Close"));
        assert!(!has_text(&edits, "Navigate"));
        for class in [
            MODAL_BACKDROP_CLASS,
            MODAL_PANEL_CLASS,
            MODAL_INPUT_CLASS,
            MODAL_SUBMIT_CLASS,
            MODAL_CANCEL_CLASS,
        ] {
            assert!(
                edits
                    .iter()
                    .filter_map(|edit| attribute(edit, "class"))
                    .any(|(_, value)| value == class)
            );
        }
        edits
    }

    fn field(&self, id: ElementId, event: &str, value: &str) {
        events::dispatch(&self.dom, id, event, value.to_owned(), true);
    }

    fn fill(&self, edits: &[Mutation], harness: &str, title: &str, headless: bool) {
        self.field(listener(edits, "change", 0), "change", harness);
        if headless {
            self.field(listener(edits, "change", 1), "change", "headless");
        }
        self.field(listener(edits, "input", 0), "input", title);
        self.field(listener(edits, "input", 1), "input", PROMPT);
    }

    fn submit(&self, edits: &[Mutation]) {
        self.field(listener(edits, "submit", 0), "submit", "");
    }
}

#[tokio::test]
async fn n_hotkey_and_button_open_modal_and_typing_n_inserts_text_only() {
    let (_temp, endpoint) = private_endpoint();
    let server = start_server(&endpoint, |events| {
        events.publish(creation_project_event()).unwrap();
    });
    let context = with_all_harnesses_available(SpawnContext::from_dirs(None, None));
    let mut app = MountedApp::new(&endpoint, context);
    let connected = app
        .until(|app, _| app.fleet.selected_project_revision().is_some())
        .await;
    assert!(has_text(&connected, "n"));
    assert!(has_text(&connected, " New ticket"));
    server
        .events
        .publish_current_ticket(ticket(2, WORKING))
        .unwrap();
    app.until(|_, edits| has_text(edits, "Ticket 2")).await;

    let edits = app.open(true);
    let root = app.dom.get_scope(ScopeId::APP).unwrap().root_node();
    let modal = component_root(&app.dom, root, "SpawnTicketModal").expect("modal mounted");
    let fields = component_root(&app.dom, modal, "SpawnFormFields").expect("form fields mounted");
    let [
        TemplateNode::Element {
            children: [TemplateNode::Element { attrs, .. }],
            ..
        },
    ] = modal.template.roots
    else {
        panic!("expected the backdrop to contain the dialog");
    };
    for (expected_name, expected_value) in [
        ("role", "dialog"),
        ("aria-modal", "true"),
        ("aria-labelledby", "spawn-ticket-heading"),
    ] {
        assert!(attrs.iter().any(|attr| matches!(
            attr,
            TemplateAttribute::Static { name, value, .. }
                if *name == expected_name && *value == expected_value
        )));
    }
    for label in [
        "Harness",
        "Mode",
        "Interactive PTY",
        "Headless Full-Auto",
        "Base branch",
        "Title",
        "Task prompt",
    ] {
        assert!(
            has_static_text(fields.template.roots, label) || has_text(&edits, label),
            "{label}"
        );
    }

    assert!(has_text(
        &edits,
        "Harness configuration is unavailable. Showing built-in harnesses. Project configuration is unavailable. Using the default base branch."
    ));
    app.submit(&edits);
    let validation = app.dom.render_immediate_to_vec().edits;
    assert!(has_text(
        &validation,
        "Enter a title of up to 256 bytes without control characters."
    ));
    for (index, value) in ["Plan", "Run"].into_iter().enumerate() {
        let field = listener(&edits, "input", index);
        app.field(field, "input", &value[..value.len() - 1]);
        app.dom.render_immediate_to_vec();
        app.key(field, Key::Character("n".into()));
        app.field(field, "input", value);
        let updates = app.dom.render_immediate_to_vec().edits;
        assert!(
            updates
                .iter()
                .any(|edit| attribute(edit, "value") == Some((field, value)))
        );
        assert_eq!(*app.mode.peek(), InputMode::ModalOpen);
    }
    app.key(listener(&edits, "input", 1), Key::Escape);
    let closed = app.dom.render_immediate_to_vec().edits;
    assert!(has_text(&closed, "Normal mode"));
    assert_eq!(*app.mode.peek(), InputMode::Normal);

    let edits = app.open(false);
    events::click(&app.dom, listener(&edits, "click", 0));
    let closed = app.dom.render_immediate_to_vec().edits;
    assert!(has_text(&closed, "Normal mode"));
    drop(app);
    server.shutdown().await;
}

#[cfg(unix)]
type WireListener = tokio::net::UnixListener;
#[cfg(unix)]
type WireStream = tokio::net::UnixStream;

#[cfg(windows)]
struct WireListener {
    endpoint: std::ffi::OsString,
    server: tokio::net::windows::named_pipe::NamedPipeServer,
}
#[cfg(windows)]
type WireStream = tokio::net::windows::named_pipe::NamedPipeServer;

#[cfg(unix)]
fn bind_wire(endpoint: &OsStr) -> WireListener {
    WireListener::bind(endpoint).unwrap()
}

#[cfg(windows)]
fn bind_wire(endpoint: &OsStr) -> WireListener {
    WireListener {
        endpoint: endpoint.into(),
        server: tokio::net::windows::named_pipe::ServerOptions::new()
            .create(endpoint)
            .unwrap(),
    }
}

#[cfg(unix)]
async fn accept_wire(listener: &WireListener) -> WireStream {
    listener.accept().await.unwrap().0
}

#[cfg(windows)]
async fn accept_wire(listener: &mut WireListener) -> WireStream {
    listener.server.connect().await.unwrap();
    std::mem::replace(
        &mut listener.server,
        tokio::net::windows::named_pipe::ServerOptions::new()
            .create(&listener.endpoint)
            .unwrap(),
    )
}

struct Wire(WireListener);

#[cfg(unix)]
impl Drop for Wire {
    fn drop(&mut self) {
        let address = self.0.local_addr().unwrap();
        fs::remove_file(address.as_pathname().unwrap()).unwrap();
    }
}

impl Wire {
    fn bind(endpoint: &OsStr) -> Self {
        Self(bind_wire(endpoint))
    }

    async fn accept(&mut self) -> WireStream {
        #[cfg(unix)]
        let stream = accept_wire(&self.0).await;
        #[cfg(windows)]
        let stream = accept_wire(&mut self.0).await;
        stream
    }

    async fn request(&mut self) -> (WireStream, ClientRequest) {
        self.request_phase("command").await
    }

    async fn request_phase(&mut self, phase: &str) -> (WireStream, ClientRequest) {
        let mut stream = timeout(DEADLINE, self.accept())
            .await
            .unwrap_or_else(|_| panic!("timed out accepting {phase}"));
        let mut line = String::new();
        timeout(DEADLINE, BufReader::new(&mut stream).read_line(&mut line))
            .await
            .unwrap_or_else(|_| panic!("timed out reading {phase} request"))
            .unwrap();
        let message: ControlMessage<ClientRequest> = serde_json::from_str(&line).unwrap();
        assert_eq!(message.protocol_version, PROTOCOL_VERSION);
        (stream, message.payload)
    }

    async fn assert_quiet(&mut self, app: &mut MountedApp) {
        let mut ticking = tokio::time::interval(Duration::from_millis(5));
        assert!(
            timeout(Duration::from_millis(150), async {
                loop {
                    tokio::select! {
                        _ = self.accept() => break,
                        _ = ticking.tick() => { app.dom.render_immediate_to_vec(); }
                    }
                }
            })
            .await
            .is_err(),
            "the UI unexpectedly sent a command"
        );
    }

    fn retire(self, endpoint: &OsStr) {
        #[cfg(windows)]
        let retiring_client = {
            use tokio::net::windows::named_pipe::ClientOptions;

            // Occupy the retiring listening instance before dropping it so the UI
            // cannot connect to it while Mio finishes cancelling its pending accept.
            ClientOptions::new()
                .open(endpoint)
                .expect("connect to retiring command listener")
        };
        drop(self);
        #[cfg(windows)]
        drop(retiring_client);
        #[cfg(not(windows))]
        let _ = endpoint;
    }
}

async fn frame(stream: &mut (impl AsyncWrite + Unpin), value: Value) {
    stream
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}

fn request(key: String, expected_project_revision: Option<u64>) -> ClientRequest {
    ClientRequest::CreateTicket {
        title: "Ticket 1".into(),
        harness_id: "codex".into(),
        base_branch: "main".into(),
        prompt: PROMPT.into(),
        mode: CreateTicketMode::Interactive,
        parent_id: None,
        client_request_key: Some(key),
        expected_project_revision,
    }
}

#[tokio::test]
async fn one_shot_create_ticket_client_handles_events_replies_and_errors() {
    let (_temp, endpoint) = private_endpoint();
    let keys: BTreeSet<_> = (0..128).map(|_| generate_client_request_key()).collect();
    assert_eq!(keys.len(), 128);
    assert!(keys.iter().all(
        |key| (1..=128).contains(&key.len()) && key.bytes().all(|byte| byte.is_ascii_graphic())
    ));
    let request = request(keys.into_iter().next().unwrap(), None);
    assert!(matches!(
        send_create_ticket(&endpoint, request.clone()).await,
        Err(CreateTicketError::ConnectFailed(_))
    ));

    let mut wire = Wire::bind(&endpoint);
    for (response, deadline) in [
        (
            Some(json!({"protocol_version": 1, "response": "ok", "ticket_id": "T-001"})),
            DEADLINE,
        ),
        (
            Some(json!({"protocol_version": 1, "response": "error", "code": "invalid_request"})),
            DEADLINE,
        ),
        (
            Some(json!({"protocol_version": 99, "response": "ok", "ticket_id": "T-001"})),
            DEADLINE,
        ),
        (None, DEADLINE),
        (None, Duration::from_millis(200)),
    ] {
        let exchange = async {
            let (mut stream, observed) = wire.request().await;
            assert_eq!(observed, request);
            if let Some(value) = response.clone() {
                for event in [
                    ServerEvent::ActiveWorktreeCount { count: 1 },
                    ServerEvent::TicketUpdated {
                        ticket: ticket(1, WORKING),
                    },
                ] {
                    frame(&mut stream, json!(ControlMessage::new(event))).await;
                }
                frame(&mut stream, value).await;
                // Let named-pipe clients consume the written reply before teardown.
                let _ = timeout(
                    DEADLINE,
                    tokio::io::copy(&mut stream, &mut tokio::io::sink()),
                )
                .await;
            } else if deadline != DEADLINE {
                sleep(deadline * 2).await;
            }
        };
        let (actual, ()) = tokio::join!(
            send_create_ticket_with_timeout(&endpoint, request.clone(), deadline),
            exchange
        );
        match response {
            Some(value) if value["protocol_version"] == PROTOCOL_VERSION => {
                if value["response"] == "ok" {
                    assert_eq!(
                        actual,
                        Ok(CreateTicketOutcome::Created {
                            ticket_id: "T-001".into()
                        })
                    );
                } else {
                    assert_eq!(
                        actual,
                        Err(CreateTicketError::Rejected(RequestError::InvalidRequest))
                    );
                }
            }
            _ => assert!(matches!(actual, Err(CreateTicketError::ReplyLost(_)))),
        }
    }
}

#[test]
#[ignore = "subprocess fixture"]
fn capture_modal_worker_args() {
    if std::env::var_os("FLEET_CREATE_PROMPT").is_none() {
        return;
    }
    let args: Vec<_> = std::env::args()
        .skip_while(|arg| arg != "--")
        .skip(1)
        .collect();
    fs::write("modal-argv.tmp", serde_json::to_vec(&args).unwrap()).unwrap();
    fs::rename("modal-argv.tmp", "modal-argv.json").unwrap();
    std::thread::sleep(Duration::from_secs(30));
}

async fn stop_when_signaled(mut shutdown: watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stopped| *stopped).await;
}

fn seed_modal_project(repo: &Path, base: &str, harness: &str) {
    fs::create_dir_all(repo.join(".fleet")).unwrap();
    let executable = std::env::current_exe().unwrap();
    let prefix = ["--ignored", "--exact", "capture_modal_worker_args", "--"];
    fs::write(
        repo.join(".fleet/harnesses.toml"),
        harness_config(
            harness,
            executable.to_str().unwrap(),
            &[&prefix[..], &[harness, "interactive", "{prompt}"]].concat(),
            &[&prefix[..], &[harness, "headless", "{prompt}"]].concat(),
        ),
    )
    .unwrap();
    fs::write(
        repo.join(".fleet/config.toml"),
        format!("base_branch = '{base}'"),
    )
    .unwrap();
    seed_repo(repo);
    git(repo, &["branch", "-M", base]);
}

#[tokio::test]
async fn submitting_modal_launches_both_modes_before_and_after_switching_projects() {
    let (temp, endpoint) = private_endpoint();
    let first = temp.path().join("repo");
    let second = temp.path().join("other repo");
    let state = temp.path().join("state");
    fs::create_dir(&state).unwrap();
    seed_modal_project(&first, "main", "aaa-first");
    seed_modal_project(&second, "release", "aaa-second");
    let _lock = Lifecycle::try_acquire(&state).unwrap().unwrap();
    let server = IpcServer::bind_with_ticket_state(&endpoint, &state).unwrap();
    let publisher = server.publisher();
    let projects = daemon::project_state::ProjectState::initialize(
        &state,
        Some(TrustedProject::new(&first).unwrap()),
        &publisher,
    )
    .unwrap();
    let (send, receive) = mpsc::channel(8);
    let (to_dispatch, from_server) = mpsc::channel(8);
    let (observed, mut commands) = mpsc::unbounded_channel();
    let relay = tokio::spawn(async move {
        let mut receive: mpsc::Receiver<daemon::local_ipc::RoutedRequest> = receive;
        while let Some(command) = receive.recv().await {
            if matches!(command.request, ClientRequest::CreateTicket { .. }) {
                observed.send(command.request.clone()).unwrap();
            }
            to_dispatch.send(command).await.unwrap();
        }
        Ok(())
    });
    let (stop, shutdown) = watch::channel(false);
    let server_task =
        tokio::spawn(server.run_with_requests(stop_when_signaled(shutdown.clone()), Some(send)));
    let dispatcher = tokio::spawn(session_dispatch::run(
        None,
        DispatchConfig {
            projects,
            worktree_root: temp.path().join("worktrees"),
            ipc_endpoint: endpoint.clone(),
        },
        ViewportRegistry::default(),
        from_server,
        publisher,
        stop_when_signaled(shutdown),
    ));
    let mut app = MountedApp::mount(&endpoint, None, None);
    app.until(|app, _| app.fleet.selected_project_revision().is_some())
        .await;
    let initial_revision = app.fleet.selected_project_revision().unwrap();

    for (repo, base, harness, revision) in [
        (&first, "main", "aaa-first", initial_revision),
        (&second, "release", "aaa-second", initial_revision + 1),
    ] {
        if repo == &second {
            ui_app::project_switch::send_select_project(&endpoint, repo, DEADLINE)
                .await
                .unwrap();
            app.until(|app, _| app.fleet.selected_project_revision() == Some(revision))
                .await;
        }
        for (headless, mode, expected_prompt) in [
            (false, "interactive", "{prompt}"),
            (true, "headless", PROMPT),
        ] {
            let title = format!("{base} {mode} ticket");
            let form = app.open(false);
            assert!(
                form.iter()
                    .any(|edit| attribute(edit, "value").is_some_and(|(_, value)| value == base))
            );
            app.fill(&form, harness, &title, headless);
            app.submit(&form);
            let edits = app
                .until(|app, edits| {
                    *app.mode.peek() == InputMode::Normal && has_text(edits, &title)
                })
                .await;
            assert!(edits.iter().any(|edit| {
                attribute(edit, "aria-current").is_some_and(|(_, value)| value == "true")
            }));
            let request = timeout(DEADLINE, commands.recv()).await.unwrap().unwrap();
            assert!(matches!(request, ClientRequest::CreateTicket {
                base_branch, harness_id, expected_project_revision: Some(observed), ..
            } if base_branch == base && harness_id == harness && observed == revision));

            let ticket = app
                .fleet
                .tickets
                .peek()
                .values()
                .find(|ticket| ticket.title == title)
                .unwrap()
                .clone();
            assert_eq!(ticket.lane, WORKING);
            let path = ticket.worktree_path.as_ref().unwrap();
            let worktrees = git(repo, &["worktree", "list", "--porcelain"]);
            assert!(
                worktrees
                    .lines()
                    .filter_map(|line| line.strip_prefix("worktree "))
                    .any(|entry| Path::new(entry).canonicalize().ok().as_ref() == Some(path))
            );
            let spec = fs::read_to_string(
                state
                    .join(".fleet/artifacts")
                    .join(ticket.id)
                    .join("spec.md"),
            )
            .unwrap();
            assert!(spec.contains(PROMPT));
            let argv = path.join("modal-argv.json");
            timeout(DEADLINE, async {
                while !argv.is_file() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let actual: Vec<String> = serde_json::from_slice(&fs::read(argv).unwrap()).unwrap();
            assert_eq!(actual, [harness, mode, expected_prompt]);
        }
    }
    drop(app);
    stop.send(true).unwrap();
    for task in [dispatcher, server_task, relay] {
        timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();
    }
}

fn creation_project_event() -> ServerEvent {
    fixtures::project_event(Some(fixtures::project_info("fixture", "main")), vec![], 1)
}

async fn connect_subscription(wire: &mut Wire, app: &mut MountedApp) -> WireStream {
    let (subscriber, _) = tokio::join!(
        timeout(DEADLINE, wire.accept()),
        app.until(|app, _| *app.fleet.daemon_connected.peek())
    );
    subscriber.unwrap()
}

async fn accept_subscription(wire: &mut Wire, app: &mut MountedApp) -> WireStream {
    let mut subscriber = connect_subscription(wire, app).await;
    frame(
        &mut subscriber,
        json!(ControlMessage::new(ServerEvent::ActiveWorktreeCount {
            count: 0
        })),
    )
    .await;
    frame(
        &mut subscriber,
        json!(ControlMessage::new(creation_project_event())),
    )
    .await;
    app.until(|app, _| app.fleet.selected_project_revision().is_some())
        .await;
    subscriber
}

#[tokio::test]
async fn unavailable_harness_warns_and_blocks_submit_until_an_installed_harness_is_selected() {
    let (_temp, endpoint) = private_endpoint();
    let mut context = with_all_harnesses_available(SpawnContext::from_dirs(None, None));
    context.profiles.get_mut("claude-code").unwrap().available = false;
    let mut wire = Wire::bind(&endpoint);
    let mut app = MountedApp::new(&endpoint, context);
    let _subscriber = accept_subscription(&mut wire, &mut app).await;
    let form = app.open(false);
    let harness = listener(&form, "change", 0);
    let codex = form
        .iter()
        .find_map(|edit| match attribute(edit, "value") {
            Some((id, "codex")) => Some(id),
            _ => None,
        })
        .expect("Codex option rendered");
    assert!(form.iter().any(|edit| matches!(
        edit, Mutation::SetAttribute { name: "selected", id, value: AttributeValue::Bool(true), .. }
            if *id == codex
    )));
    assert!(has_text(&form, "Claude Code (Not installed)"));
    assert!(has_text(&form, "Codex CLI"));
    let submit = modal_action_button(&app.dom, &form, "spawn-submit");
    let disabled_is = |edits: &[Mutation], expected| {
        edits.iter().any(|edit| matches!(edit,
            Mutation::SetAttribute { name: "disabled", id, value: AttributeValue::Bool(disabled), .. }
                if *id == submit && *disabled == expected
        ))
    };

    app.fill(&form, "claude-code", "Ticket 1", false);
    let edits = app.dom.render_immediate_to_vec().edits;
    assert!(has_text(
        &edits,
        "The CLI configured for Claude Code (claude) was not found. Install it or choose another harness."
    ));
    let warning = edits
        .iter()
        .find_map(|edit| match attribute(edit, "class") {
            Some((id, MODAL_WARNING_CLASS)) => Some(id),
            _ => None,
        })
        .expect("warning banner rendered");
    assert!(disabled_is(&edits, true));
    app.submit(&form);
    let edits = app.dom.render_immediate_to_vec().edits;
    assert!(has_text(
        &edits,
        "The selected harness CLI is not installed. Install it or choose another harness."
    ));
    wire.assert_quiet(&mut app).await;

    app.field(harness, "change", "codex");
    let edits = app.dom.render_immediate_to_vec().edits;
    assert!(
        removes_node(&edits, warning),
        "warning should be removed: {edits:?}"
    );
    assert!(disabled_is(&edits, false));
    app.submit(&form);
    app.dom.render_immediate_to_vec();
    let (_command, actual) = wire.request().await;
    assert_eq!(actual, request(create_key(actual.clone()), Some(1)));
}

#[tokio::test]
async fn harness_switch_clears_missing_cli_rejection_but_preserves_other_daemon_errors() {
    const MESSAGE: &str = "The selected harness CLI is not installed or could not be found on PATH. Install it or choose another harness.";
    assert_eq!(
        format_request_error(RequestError::HarnessUnavailable),
        MESSAGE
    );
    for (code, clears_on_switch) in [
        (RequestError::HarnessUnavailable, true),
        (RequestError::Busy, false),
    ] {
        let mut fixture = RecoveryFixture::connected().await;
        let form = fixture.app.open(false);
        let harness = listener(&form, "change", 0);
        fixture.app.fill(&form, "codex", "Ticket 1", false);
        let (command, original) = fixture.submit_create(&form).await;
        reply(command, ControlReply::Error { code }).await;
        let message = format_request_error(code);
        let edits = fixture.app.until(|_, edits| has_text(edits, message)).await;
        let alert = edits
            .iter()
            .find_map(|edit| match attribute(edit, "class") {
                Some((id, FAILED_TEXT)) => Some(id),
                _ => None,
            })
            .expect("daemon rejection rendered as an alert");
        assert_eq!(*fixture.app.mode.peek(), InputMode::ModalOpen);

        fixture.app.field(harness, "change", "codex");
        assert!(!removes_node(
            &fixture.app.dom.render_immediate_to_vec().edits,
            alert
        ));
        fixture.app.field(harness, "change", "claude-code");
        let edits = fixture.app.dom.render_immediate_to_vec().edits;
        assert_eq!(removes_node(&edits, alert), clears_on_switch, "{code:?}");
        fixture.wire.assert_quiet(&mut fixture.app).await;

        let (command, retry) = fixture.submit_create(&form).await;
        assert!(
            matches!(&retry, ClientRequest::CreateTicket { harness_id, .. } if harness_id == "claude-code")
        );
        assert_ne!(create_key(original), create_key(retry));
        reply(
            command,
            ControlReply::Ok {
                ticket_id: Some("T-001".into()),
            },
        )
        .await;
        fixture
            .app
            .until(|app, _| *app.mode.peek() == InputMode::Normal)
            .await;
    }
}

fn modal_action_button(dom: &VirtualDom, edits: &[Mutation], expected_id: &str) -> ElementId {
    let root = dom.get_scope(ScopeId::APP).unwrap().root_node();
    let modal = component_root(dom, root, "SpawnTicketModal").expect("modal mounted");
    let actions = component_root(dom, modal, "SpawnModalActions").expect("modal actions mounted");
    // Dioxus stores literal IDs in templates. The conditional action buttons are template roots.
    let has_id = |attr: &TemplateAttribute| matches!(attr, TemplateAttribute::Static { name: "id", value, .. } if *value == expected_id);
    let template_button = actions
        .dynamic_nodes
        .iter()
        .filter_map(|node| match node {
            DynamicNode::Fragment(nodes) => Some(nodes),
            _ => None,
        })
        .flatten()
        .find_map(|node| {
            node.template
                .roots
                .iter()
                .enumerate()
                .find_map(|(index, root)| match root {
                    TemplateNode::Element {
                        tag: "button",
                        attrs,
                        ..
                    } if attrs.iter().any(has_id) => node.mounted_root(index, dom),
                    _ => None,
                })
        });
    edits
        .iter()
        .rev()
        .find_map(|edit| match edit {
            Mutation::LoadTemplate { id, .. } if Some(*id) == template_button => Some(*id),
            _ => attribute(edit, "id")
                .filter(|(_, value)| *value == expected_id)
                .map(|(id, _)| id),
        })
        .unwrap_or_else(|| panic!("missing modal action button {expected_id}"))
}

fn recovery_button(dom: &VirtualDom, edits: &[Mutation]) -> ElementId {
    modal_action_button(dom, edits, "spawn-check-status")
}

fn unselected_board_button(edits: &[Mutation]) -> ElementId {
    edits
        .iter()
        .find_map(|edit| match attribute(edit, "aria-current") {
            Some((id, "false")) => Some(id),
            _ => None,
        })
        .expect("board row rendered unselected")
}

fn create_key(request: ClientRequest) -> String {
    let ClientRequest::CreateTicket {
        client_request_key: Some(key),
        ..
    } = request
    else {
        panic!("expected keyed CreateTicket, got {request:?}");
    };
    key
}

async fn reply(mut command: WireStream, response: ControlReply) {
    frame(&mut command, json!(ControlMessage::new(response))).await;
    // Named pipes can discard unread bytes when the server end closes.
    let _ = timeout(
        DEADLINE,
        tokio::io::copy(&mut command, &mut tokio::io::sink()),
    )
    .await;
}

struct LostCreate {
    key: String,
    check_status: ElementId,
    form: ElementId,
    harness: ElementId,
}

struct RecoveryFixture {
    endpoint: std::ffi::OsString,
    wire: Wire,
    subscriber: WireStream,
    app: MountedApp,
    _temp: tempfile::TempDir,
}

impl RecoveryFixture {
    async fn connected() -> Self {
        let (temp, endpoint) = private_endpoint();
        let mut wire = Wire::bind(&endpoint);
        let context = with_all_harnesses_available(SpawnContext::from_dirs(None, None));
        let mut app = MountedApp::new(&endpoint, context);
        let subscriber = accept_subscription(&mut wire, &mut app).await;
        let mut fixture = Self {
            _temp: temp,
            endpoint,
            wire,
            subscriber,
            app,
        };
        fixture.publish_existing().await;
        fixture
    }

    async fn publish_existing(&mut self) {
        frame(
            &mut self.subscriber,
            json!(ControlMessage::new(ServerEvent::TicketUpdated {
                ticket: ticket(99, WORKING),
            })),
        )
        .await;
        self.app
            .until(|_, edits| {
                has_text(edits, "Ticket 99")
                    && edits
                        .iter()
                        .filter_map(|edit| attribute(edit, "aria-current"))
                        .any(|(_, value)| value == "true")
            })
            .await;
    }

    async fn submit_create(&mut self, form: &[Mutation]) -> (WireStream, ClientRequest) {
        self.app.submit(form);
        self.app.dom.render_immediate_to_vec();
        self.wire.request_phase("initial create").await
    }

    async fn lose_create_reply(&mut self) -> LostCreate {
        let form = self.app.open(false);
        self.app.fill(&form, "codex", "Ticket 1", true);
        self.app.submit(&form);
        let (command, original) = self.submit_create(&form).await;
        drop(command);
        let edits = self
            .app
            .until(|_, edits| has_text(edits, "Check Status"))
            .await;
        self.wire.assert_quiet(&mut self.app).await;
        LostCreate {
            key: create_key(original),
            check_status: recovery_button(&self.app.dom, &edits),
            form: listener(&form, "submit", 0),
            harness: listener(&form, "change", 0),
        }
    }

    async fn check_status(&mut self, button: ElementId, key: String) -> WireStream {
        events::click(&self.app.dom, button);
        self.app.dom.render_immediate_to_vec();
        let (command, request) = self.wire.request_phase("status lookup").await;
        assert_eq!(
            request,
            ClientRequest::LookupCreateTicket {
                client_request_key: key
            }
        );
        command
    }

    async fn publish_match(&mut self, number: usize) -> String {
        let mut ticket = ticket(number, WORKING);
        ticket.title = "Ticket 1".into();
        let id = ticket.id.clone();
        frame(
            &mut self.subscriber,
            json!(ControlMessage::new(ServerEvent::TicketUpdated { ticket })),
        )
        .await;
        id
    }

    async fn expect_advisory_matches(&mut self, ids: &[&str]) -> Vec<Mutation> {
        let hint = format!("Possible board matches (unconfirmed): {}", ids.join(", "));
        let edits = self.app.until(|_, edits| has_text(edits, &hint)).await;
        assert_eq!(*self.app.mode.peek(), InputMode::ModalOpen);
        assert!(
            !edits
                .iter()
                .filter_map(|edit| attribute(edit, "aria-current"))
                .any(|(_, value)| value == "true")
        );
        edits
    }

    async fn expect_selected(&mut self, lookup: WireStream, ticket_id: String, button: ElementId) {
        reply(
            lookup,
            ControlReply::Ok {
                ticket_id: Some(ticket_id),
            },
        )
        .await;
        let edits = self
            .app
            .until(|app, _| *app.mode.peek() == InputMode::Normal)
            .await;
        assert!(
            edits
                .iter()
                .any(|edit| attribute(edit, "aria-current") == Some((button, "true")))
        );
        let root = self.app.dom.get_scope(ScopeId::APP).unwrap().root_node();
        assert!(component_root(&self.app.dom, root, "SpawnTicketModal").is_none());
    }
}

#[tokio::test]
async fn check_status_after_daemon_replacement_cannot_create_a_duplicate() {
    let mut fixture = RecoveryFixture::connected().await;
    let LostCreate {
        key, check_status, ..
    } = fixture.lose_create_reply().await;

    // Replace the command listener while the original event stream is still open.
    // The UI sees the same connection generation when it sends the lookup.
    let RecoveryFixture {
        _temp,
        endpoint,
        wire,
        subscriber,
        app,
    } = fixture;
    wire.retire(&endpoint);
    let wire = Wire::bind(&endpoint);
    let mut fixture = RecoveryFixture {
        _temp,
        endpoint,
        wire,
        subscriber,
        app,
    };
    assert!(*fixture.app.fleet.daemon_connected.peek());

    let lookup = fixture.check_status(check_status, key.clone()).await;
    reply(
        lookup,
        ControlReply::Error {
            code: RequestError::NotFound,
        },
    )
    .await;
    let edits = fixture
        .app
        .until(|_, edits| has_text(edits, "Create as New Ticket"))
        .await;
    assert!(*fixture.app.fleet.daemon_connected.peek());
    assert_eq!(*fixture.app.mode.peek(), InputMode::ModalOpen);
    fixture.wire.assert_quiet(&mut fixture.app).await;

    events::click(&fixture.app.dom, recovery_button(&fixture.app.dom, &edits));
    fixture.app.dom.render_immediate_to_vec();
    let (_, explicit_create) = fixture.wire.request_phase("explicit create").await;
    assert_ne!(create_key(explicit_create), key);
    fixture.wire.assert_quiet(&mut fixture.app).await;
}

#[tokio::test]
async fn lookup_timeout_preserves_pending_key_and_blocks_duplicate_creation() {
    let mut fixture = RecoveryFixture::connected().await;
    let LostCreate {
        key,
        check_status,
        form,
        harness,
    } = fixture.lose_create_reply().await;
    let lookup = fixture.check_status(check_status, key.clone()).await;
    reply(
        lookup,
        ControlReply::Error {
            code: RequestError::SessionIo,
        },
    )
    .await;
    let edits = fixture
        .app
        .until(|_, edits| has_text(edits, "Check Status"))
        .await;
    assert!(has_text(
        &edits,
        "The daemon timed out checking the status. Check status again or dismiss."
    ));
    assert_eq!(*fixture.app.mode.peek(), InputMode::ModalOpen);

    // Even synthetic events on the disabled form cannot bypass receipt recovery.
    fixture.app.field(harness, "change", "claude-code");
    fixture.app.field(form, "submit", "");
    fixture.wire.assert_quiet(&mut fixture.app).await;

    let admitted = fixture.publish_match(1).await;
    let board = fixture.expect_advisory_matches(&[&admitted]).await;
    let admitted_button = unselected_board_button(&board);
    let retry = fixture
        .check_status(recovery_button(&fixture.app.dom, &edits), key)
        .await;
    fixture
        .expect_selected(retry, admitted, admitted_button)
        .await;
    fixture.wire.assert_quiet(&mut fixture.app).await;
}

#[tokio::test]
async fn concurrent_same_title_matches_stay_advisory_until_authoritative_lookup_selects_ticket() {
    let mut fixture = RecoveryFixture::connected().await;
    let LostCreate {
        key, check_status, ..
    } = fixture.lose_create_reply().await;
    let other = fixture.publish_match(2).await;
    fixture.expect_advisory_matches(&[&other]).await;
    let admitted = fixture.publish_match(1).await;
    let edits = fixture.expect_advisory_matches(&[&admitted, &other]).await;
    let admitted_button = unselected_board_button(&edits);
    fixture.wire.assert_quiet(&mut fixture.app).await;

    let lookup = fixture.check_status(check_status, key).await;
    fixture
        .expect_selected(lookup, admitted, admitted_button)
        .await;
}

#[tokio::test]
async fn progressive_reconnect_replay_only_shows_advisory_matches() {
    let mut fixture = RecoveryFixture::connected().await;
    fixture.lose_create_reply().await;
    let RecoveryFixture {
        _temp,
        endpoint,
        wire,
        subscriber,
        mut app,
    } = fixture;
    drop(subscriber);
    drop(wire);
    app.until(|app, edits| {
        !*app.fleet.daemon_connected.peek() && has_text(edits, "Create as New Ticket")
    })
    .await;

    let mut wire = Wire::bind(&endpoint);
    let subscriber = accept_subscription(&mut wire, &mut app).await;
    let mut fixture = RecoveryFixture {
        _temp,
        endpoint,
        wire,
        subscriber,
        app,
    };
    fixture.publish_existing().await;
    let replayed = fixture.publish_match(1).await;
    fixture.expect_advisory_matches(&[&replayed]).await;
    let next = fixture.publish_match(2).await;
    fixture.expect_advisory_matches(&[&replayed, &next]).await;
    fixture.wire.assert_quiet(&mut fixture.app).await;
}
#[test]
fn fleet_css_covers_spawn_modal_classes() {
    let (_endpoint_dir, endpoint) = private_endpoint();
    let dom = VirtualDom::new(App);
    dom.provide_root_context(ControlEndpoint(endpoint));
    let (classes, _) = support::render(dom);
    assert!(classes.iter().any(|class| class == ui_app::SHELL_CLASS));
    for utility in [
        MODAL_BACKDROP_CLASS,
        MODAL_PANEL_CLASS,
        MODAL_INPUT_CLASS,
        MODAL_SUBMIT_CLASS,
        MODAL_CANCEL_CLASS,
        MODAL_WARNING_CLASS,
    ]
    .into_iter()
    .flat_map(str::split_whitespace)
    {
        css::assert_class(utility);
    }
}
