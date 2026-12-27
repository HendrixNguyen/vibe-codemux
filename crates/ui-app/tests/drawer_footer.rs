#[path = "support/css.rs"]
mod css;
#[path = "support/click.rs"]
mod events;
#[allow(dead_code)]
#[path = "support/git_fixture.rs"]
mod git_fixture;
#[allow(dead_code)]
#[path = "support/ipc.rs"]
mod ipc;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "support/raw_pty.rs"]
mod raw_pty;

use std::{
    cell::RefCell,
    ffi::{OsStr, OsString},
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, PtyExitOutcome, RequestError, ServerEvent,
    TaskTicket, TicketLane, TriageAction,
};
use daemon::{
    local_ipc::{IpcServer, viewport::ViewportRegistry},
    project_state::ProjectState,
    session_dispatch::{self, DispatchConfig},
    ticket_session::{SessionOptions, TicketSession},
};
use dioxus::{
    core::{
        AttributeValue, DynamicNode, ElementId, ScopeId, TemplateAttribute, TemplateNode, VNode,
    },
    prelude::*,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};
use ui_app::{
    badges::FAILED_TEXT,
    chrome::InputMode,
    drawer_footer::{
        DrawerActionFooter, FOOTER_ABORT_CLASS, FOOTER_ACTIONS_CLASS, FOOTER_APPROVE_CLASS,
        FOOTER_CONTAINER_CLASS, FOOTER_ERROR_BASE_CLASS, FOOTER_REJECT_CLASS, FOOTER_STATUS_CLASS,
        FooterAction::{self, Abort, Approve, Reject},
        FooterButtonStates,
        TriageActionError::{self, ConnectFailed, InvalidRequest, Rejected, ReplyLost},
        TriageActionOutcome, build_triage_action, evaluate_button_states, format_request_error,
        format_triage_error, send_triage_action, send_triage_action_with_timeout,
    },
    inspection_drawer::{DrawerView, InspectionDrawer},
    viewport_stream::ViewportStreamStatus,
};

use git_fixture::init_fixture_repo;
use ipc::{DEADLINE, private_endpoint, ticket};

#[cfg(windows)]
use tokio::net::windows::named_pipe::{NamedPipeClient as Client, NamedPipeServer, ServerOptions};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream as Client};

#[cfg(windows)]
const LIVE_DEADLINE: Duration = Duration::from_secs(20);
#[cfg(unix)]
const LIVE_DEADLINE: Duration = DEADLINE;

const FIRST: &str = "T-001";
const SECOND: &str = "T-002";
const LIVE_TICKET: &str = "T-36";
const REJECT_UNSUPPORTED: &str = "Reject is not yet supported by the running daemon.";
const QUIET_WINDOW: Duration = Duration::from_millis(200);
const OK: ControlReply = ControlReply::Ok { ticket_id: None };

fn needs_you(prompt_id: Option<&str>) -> TicketLane {
    TicketLane::NeedsYou {
        reason: "Confirm?".into(),
        prompt_id: prompt_id.map(str::to_owned),
        pending_command: None,
    }
}

fn working() -> TicketLane {
    TicketLane::Working {
        activity_summary: None,
    }
}

fn failed() -> TicketLane {
    TicketLane::Failed {
        error: "worker failed".into(),
    }
}

fn lane_cases() -> [(TicketLane, [Option<TriageAction>; 3]); 8] {
    use TriageAction::{AbortTicket, ApprovePrompt, RejectTool};
    [
        (
            needs_you(Some("p-1")),
            [
                Some(ApprovePrompt("p-1".into())),
                Some(RejectTool),
                Some(AbortTicket),
            ],
        ),
        (needs_you(None), [None, Some(RejectTool), Some(AbortTicket)]),
        (
            needs_you(Some("")),
            [None, Some(RejectTool), Some(AbortTicket)],
        ),
        (working(), [None, None, Some(AbortTicket)]),
        (
            TicketLane::InReview {
                verifier: "git".into(),
                attempt: 1,
            },
            [None, None, None],
        ),
        (TicketLane::ReadyToMerge, [None, None, None]),
        (TicketLane::Merged, [None, None, None]),
        (failed(), [None, None, None]),
    ]
}

#[test]
fn tc_36_01_button_enable_matrix_across_all_lanes_and_guards() {
    for (lane, expected) in lane_cases() {
        let ticket = ticket(1, lane);
        let [approve, reject, abort] = expected.map(|action| action.is_some());
        assert_eq!(
            evaluate_button_states(Some(&ticket), true, false),
            FooterButtonStates {
                approve,
                reject,
                abort
            },
            "{:?}",
            ticket.lane,
        );
        for (ticket, connected, pending) in [
            (None, true, false),
            (Some(&ticket), false, false),
            (Some(&ticket), true, true),
        ] {
            assert_eq!(
                evaluate_button_states(ticket, connected, pending),
                FooterButtonStates::default(),
            );
        }
    }
}

#[test]
fn tc_36_02_build_triage_action_maps_exact_wire_variants() {
    for (lane, expected) in lane_cases() {
        let ticket = ticket(1, lane);
        assert_eq!(
            FooterAction::ALL.map(|action| build_triage_action(Some(&ticket), action)),
            expected,
            "{:?}",
            ticket.lane,
        );
    }
    assert_eq!(
        FooterAction::ALL.map(|action| build_triage_action(None, action)),
        [None, None, None]
    );
}

#[test]
fn tc_36_03_error_formatting_covers_all_command_and_request_errors() {
    for (error, message) in [
        (InvalidRequest, "Invalid triage request."),
        (
            ConnectFailed,
            "Could not connect to the daemon. Try again when it is connected.",
        ),
        (
            ReplyLost,
            "The daemon did not confirm the action. Check the ticket status before trying again.",
        ),
    ] {
        assert_eq!(format_triage_error(Approve, &error), message);
    }

    for (error, message) in [
        (
            RequestError::InvalidRequest,
            "The prompt changed, was already answered, or the action is invalid for this ticket state.",
        ),
        (
            RequestError::UnsupportedVersion,
            "The UI and daemon use different protocol versions.",
        ),
        (
            RequestError::UnsupportedRequest,
            "This triage action is not supported by the running daemon.",
        ),
        (
            RequestError::NotFound,
            "The ticket session is no longer running or could not be found.",
        ),
        (
            RequestError::Busy,
            "The daemon session queue is busy. Try again shortly.",
        ),
        (
            RequestError::SessionIo,
            "The daemon encountered a session I/O error. Check the terminal before trying again.",
        ),
        (
            RequestError::HarnessUnavailable,
            "The harness for this ticket is unavailable.",
        ),
        (
            RequestError::AdmissionCleanupFailed,
            "The daemon failed to clean up session resources.",
        ),
    ] {
        for action in FooterAction::ALL {
            let expected = if error == RequestError::UnsupportedRequest && action == Reject {
                REJECT_UNSUPPORTED
            } else {
                message
            };
            assert_eq!(format_request_error(action, error), expected);
            assert_eq!(format_triage_error(action, &Rejected(error)), expected);
        }
    }
}

struct MockIpc {
    #[cfg(unix)]
    listener: UnixListener,
    #[cfg(windows)]
    listener: NamedPipeServer,
    #[cfg(windows)]
    endpoint: OsString,
}

impl MockIpc {
    fn bind(endpoint: &OsStr) -> Self {
        #[cfg(unix)]
        let listener = UnixListener::bind(endpoint).unwrap();
        #[cfg(windows)]
        let listener = ServerOptions::new()
            .first_pipe_instance(true)
            .create(endpoint)
            .unwrap();
        Self {
            listener,
            #[cfg(windows)]
            endpoint: endpoint.to_owned(),
        }
    }

    async fn accept(&mut self) -> impl AsyncRead + AsyncWrite + Unpin + use<> {
        #[cfg(unix)]
        {
            self.listener.accept().await.unwrap().0
        }
        #[cfg(windows)]
        {
            self.listener.connect().await.unwrap();
            let next = ServerOptions::new().create(&self.endpoint).unwrap();
            std::mem::replace(&mut self.listener, next)
        }
    }

    async fn request(
        &mut self,
        id: &str,
        action: TriageAction,
    ) -> impl AsyncRead + AsyncWrite + Unpin + use<> {
        let mut client = BufReader::new(
            timeout(DEADLINE, self.accept())
                .await
                .expect("command connection"),
        );
        let line = read_line(&mut client).await;
        let request = serde_json::from_str::<ControlMessage<ClientRequest>>(&line).unwrap();
        assert_eq!(
            request,
            ControlMessage::new(ClientRequest::TriageAction {
                ticket_id: id.into(),
                action
            })
        );
        client.into_inner()
    }

    async fn assert_quiet(&mut self) {
        assert!(
            timeout(QUIET_WINDOW, self.accept()).await.is_err(),
            "unexpected extra command connection"
        );
    }
}

async fn read_line(reader: &mut (impl AsyncBufRead + Unpin)) -> String {
    let mut line = String::new();
    timeout(LIVE_DEADLINE, reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(
        line.ends_with('\n'),
        "expected a complete IPC frame, got {line:?}"
    );
    line
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), message: String) {
    timeout(
        DEADLINE,
        writer.write_all(format!("{message}\n").as_bytes()),
    )
    .await
    .unwrap()
    .unwrap();
}

async fn reply(writer: &mut (impl AsyncWrite + Unpin), response: ControlReply) {
    write_frame(
        writer,
        serde_json::to_string(&ControlMessage::new(response)).unwrap(),
    )
    .await;
}

#[tokio::test]
async fn tc_36_04_send_triage_action_skips_interleaved_events_and_handles_replies() {
    let (_root, endpoint) = private_endpoint();
    assert_eq!(
        send_triage_action_with_timeout(&endpoint, FIRST, TriageAction::AbortTicket, DEADLINE)
            .await,
        Err(ConnectFailed),
    );
    let mut mock = MockIpc::bind(&endpoint);

    let respond = async {
        let mut stream = mock
            .request(FIRST, TriageAction::ApprovePrompt("p-1".into()))
            .await;
        let event = ControlMessage::new(ServerEvent::ActiveWorktreeCount { count: 1 });
        write_frame(&mut stream, serde_json::to_string(&event).unwrap()).await;
        reply(&mut stream, OK).await;
        stream
    };
    let (result, _stream) = tokio::join!(
        send_triage_action(&endpoint, FIRST, TriageAction::ApprovePrompt("p-1".into())),
        respond,
    );
    assert_eq!(result, Ok(()));

    let respond = async {
        let mut stream = mock.request(FIRST, TriageAction::AbortTicket).await;
        reply(
            &mut stream,
            ControlReply::Error {
                code: RequestError::Busy,
            },
        )
        .await;
        stream
    };
    let (result, _stream) = tokio::join!(
        send_triage_action_with_timeout(&endpoint, FIRST, TriageAction::AbortTicket, DEADLINE),
        respond,
    );
    assert_eq!(result, Err(Rejected(RequestError::Busy)));

    let (result, _silent) = tokio::join!(
        send_triage_action_with_timeout(&endpoint, FIRST, TriageAction::RejectTool, QUIET_WINDOW),
        mock.request(FIRST, TriageAction::RejectTool),
    );
    assert_eq!(result, Err(ReplyLost));
    mock.assert_quiet().await;
}

#[derive(Clone, Copy)]
struct Node<'a> {
    vnode: &'a VNode,
    template: &'a TemplateNode,
}

impl<'a> Node<'a> {
    fn attributes(self) -> &'a [TemplateAttribute] {
        match self.template {
            TemplateNode::Element { attrs, .. } => attrs,
            _ => &[],
        }
    }

    fn attr(self, name: &str) -> Option<&'a str> {
        self.attributes().iter().find_map(|attr| match attr {
            TemplateAttribute::Static {
                name: key, value, ..
            } if *key == name => Some(*value),
            TemplateAttribute::Dynamic { id } => self.vnode.dynamic_attrs[*id]
                .iter()
                .filter(|attr| attr.name == name)
                .find_map(|attr| match &attr.value {
                    AttributeValue::Text(value) => Some(value.as_str()),
                    AttributeValue::Bool(true) => Some("true"),
                    AttributeValue::Bool(false) => Some("false"),
                    _ => None,
                }),
            _ => None,
        })
    }

    fn element_id(self, dom: &VirtualDom) -> ElementId {
        self.attributes()
            .iter()
            .find_map(|attr| match attr {
                TemplateAttribute::Dynamic { id } => self.vnode.mounted_dynamic_attribute(*id, dom),
                _ => None,
            })
            .expect("mounted element with dynamic attributes")
    }

    fn text(self) -> Option<&'a str> {
        match self.template {
            TemplateNode::Text { text } => Some(text),
            TemplateNode::Dynamic { id } => match &self.vnode.dynamic_nodes[*id] {
                DynamicNode::Text(text) => Some(&text.value),
                _ => None,
            },
            _ => None,
        }
    }

    fn find(self, dom: &'a VirtualDom, matches: &impl Fn(Self) -> bool) -> Option<Self> {
        if matches(self) {
            return Some(self);
        }
        match self.template {
            TemplateNode::Element { children, .. } => children
                .iter()
                .find_map(|template| Self { template, ..self }.find(dom, matches)),
            TemplateNode::Dynamic { id } => match &self.vnode.dynamic_nodes[*id] {
                DynamicNode::Component(child) => {
                    let scope = child.mounted_scope(*id, self.vnode, dom)?;
                    Self::find_in(scope.root_node(), dom, matches)
                }
                DynamicNode::Fragment(children) => children
                    .iter()
                    .find_map(|child| Self::find_in(child, dom, matches)),
                _ => None,
            },
            TemplateNode::Text { .. } => None,
        }
    }

    fn find_in(
        vnode: &'a VNode,
        dom: &'a VirtualDom,
        matches: &impl Fn(Self) -> bool,
    ) -> Option<Self> {
        vnode
            .template
            .roots
            .iter()
            .find_map(|template| Self { vnode, template }.find(dom, matches))
    }
}

#[derive(Clone)]
struct FooterFixture {
    endpoint: OsString,
    selection: Rc<RefCell<(String, Option<TaskTicket>, bool)>>,
    outcomes: Rc<RefCell<Vec<TriageActionOutcome>>>,
    triggered: Rc<RefCell<Vec<FooterAction>>>,
    keys: Rc<RefCell<Vec<Key>>>,
    in_drawer: bool,
}

fn footer_root(fixture: FooterFixture) -> Element {
    let (ticket_id, ticket, daemon_connected) = fixture.selection.borrow().clone();
    let outcomes = fixture.outcomes;
    let triggered = fixture.triggered;
    let keys = fixture.keys;
    let footer = rsx! {
        DrawerActionFooter {
            endpoint: fixture.endpoint.clone(),
            ticket_id: ticket_id.clone(),
            ticket: ticket.clone(),
            daemon_connected,
            on_action_result: move |outcome| outcomes.borrow_mut().push(outcome),
            on_action_triggered: move |action| triggered.borrow_mut().push(action),
        }
    };
    let snapshot = use_signal(|| None);
    let stream_status = use_signal(|| ViewportStreamStatus::Idle);
    rsx! {
        div {
            onkeydown: move |event: KeyboardEvent| keys.borrow_mut().push(event.key()),
            if fixture.in_drawer {
                InspectionDrawer {
                    ticket_id,
                    ticket,
                    endpoint: fixture.endpoint,
                    mode: InputMode::Normal,
                    snapshot,
                    stream_status,
                    view: DrawerView::Terminal,
                    on_view_change: |_| {},
                    on_close: |_| {},
                    daemon_connected,
                    body: None,
                    footer: Some(footer),
                }
            } else {
                {footer}
            }
        }
    }
}

struct FooterDom {
    dom: VirtualDom,
    fixture: FooterFixture,
}

impl FooterDom {
    fn mount(endpoint: &OsStr, ticket: TaskTicket, connected: bool, in_drawer: bool) -> Self {
        let fixture = FooterFixture {
            endpoint: endpoint.to_owned(),
            selection: Rc::new(RefCell::new((ticket.id.clone(), Some(ticket), connected))),
            outcomes: Rc::default(),
            triggered: Rc::default(),
            keys: Rc::default(),
            in_drawer,
        };
        let mut dom = VirtualDom::new_with_props(footer_root, fixture.clone());
        dom.rebuild_in_place();
        Self { dom, fixture }
    }

    fn select(&mut self, id: &str, ticket: Option<TaskTicket>, connected: bool) {
        *self.fixture.selection.borrow_mut() = (id.into(), ticket, connected);
        self.dom.mark_dirty(ScopeId::APP);
        self.dom.render_immediate_to_vec();
    }

    fn node(&self, id: &str) -> Option<Node<'_>> {
        Node::find_in(self.dom.base_scope().root_node(), &self.dom, &|node| {
            node.attr("id") == Some(id)
        })
    }

    fn element(&self, id: &str) -> Node<'_> {
        self.node(id).unwrap_or_else(|| panic!("missing #{id}"))
    }

    fn click(&mut self, action: FooterAction) {
        events::click(&self.dom, self.element(action.id()).element_id(&self.dom));
        self.dom.render_immediate_to_vec();
    }

    fn assert_enabled(&self, enabled: [bool; 3]) {
        for (action, enabled) in FooterAction::ALL.into_iter().zip(enabled) {
            let button = self.element(action.id());
            assert_eq!(
                button.attr("disabled") != Some("true"),
                enabled,
                "{action:?}"
            );
        }
    }

    fn assert_feedback(&self, role: &str, message: &str) {
        let (id, other) = if role == "alert" {
            ("drawer-action-error", "drawer-action-status")
        } else {
            ("drawer-action-status", "drawer-action-error")
        };
        let node = self.element(id);
        assert_eq!(node.attr("role"), Some(role));
        assert!(
            node.find(&self.dom, &|child| child.text() == Some(message))
                .is_some(),
            "missing {message:?}"
        );
        assert!(self.node(other).is_none());
    }

    fn assert_pending(&self, action: FooterAction) {
        self.assert_enabled([false; 3]);
        self.assert_feedback("status", action.pending_message());
        assert_eq!(self.element(action.id()).attr("aria-busy"), Some("true"));
    }

    async fn during<T>(&mut self, future: impl Future<Output = T>) -> T {
        tokio::pin!(future);
        loop {
            tokio::select! {
                result = &mut future => return result,
                () = self.dom.wait_for_work() => { self.dom.render_immediate_to_vec(); }
            }
        }
    }

    async fn wait_for_outcomes(&mut self, count: usize) {
        let outcomes = self.fixture.outcomes.clone();
        self.during(timeout(LIVE_DEADLINE, async {
            while outcomes.borrow().len() < count {
                sleep(Duration::from_millis(5)).await;
            }
        }))
        .await
        .expect("footer action result");
        self.dom.render_immediate_to_vec();
    }

    fn assert_outcomes(&self, expected: &[TriageActionOutcome]) {
        assert_eq!(self.fixture.outcomes.borrow().as_slice(), expected);
    }
}

fn outcome(
    id: &str,
    action: FooterAction,
    result: Result<(), TriageActionError>,
) -> TriageActionOutcome {
    TriageActionOutcome {
        ticket_id: id.into(),
        action,
        result,
    }
}

#[test]
fn tc_36_05_footer_mounts_standalone_and_in_inspection_drawer_slot() {
    for in_drawer in [false, true] {
        let mut ui = FooterDom::mount(
            OsStr::new("unused"),
            ticket(1, needs_you(Some("p-1"))),
            true,
            in_drawer,
        );
        if in_drawer {
            assert!(
                ui.element("drawer-footer")
                    .find(&ui.dom, &|node| {
                        node.attr("id") == Some("drawer-action-footer")
                    })
                    .is_some()
            );
        }
        for action in FooterAction::ALL {
            let button = ui.element(action.id());
            assert_eq!(button.attr("type"), Some("button"));
            assert_eq!(button.attr("data-action"), Some(action.data_action()));
            assert!(
                button
                    .find(&ui.dom, &|node| node.text() == Some(action.label()))
                    .is_some()
            );
        }
        ui.assert_enabled([true; 3]);

        ui.select(FIRST, Some(ticket(1, working())), true);
        ui.assert_enabled([false, false, true]);
        ui.select(FIRST, Some(ticket(1, failed())), true);
        ui.assert_enabled([false; 3]);
        ui.select(FIRST, Some(ticket(1, needs_you(Some("p-1")))), false);
        ui.assert_enabled([false; 3]);
        ui.select(FIRST, None, true);
        ui.assert_enabled([false; 3]);
        ui.select(SECOND, Some(ticket(1, needs_you(Some("p-1")))), true);
        ui.assert_enabled([false; 3]);
    }
}

#[tokio::test]
async fn tc_36_06_click_approve_sends_approve_prompt_and_renders_status() {
    let (_root, endpoint) = private_endpoint();
    let mut mock = MockIpc::bind(&endpoint);
    let mut ui = FooterDom::mount(
        &endpoint,
        ticket(1, needs_you(Some("prompt-42"))),
        true,
        false,
    );
    ui.click(Approve);
    let mut stream = ui
        .during(mock.request(FIRST, TriageAction::ApprovePrompt("prompt-42".into())))
        .await;
    ui.assert_pending(Approve);
    reply(&mut stream, OK).await;
    ui.wait_for_outcomes(1).await;
    ui.assert_feedback("status", "Approval sent.");
    ui.assert_enabled([true; 3]);
    ui.assert_outcomes(&[outcome(FIRST, Approve, Ok(()))]);
}

#[tokio::test]
async fn tc_36_07_click_reject_handles_ok_and_unsupported_request_honestly() {
    let (_root, endpoint) = private_endpoint();
    let mut mock = MockIpc::bind(&endpoint);
    let mut ui = FooterDom::mount(&endpoint, ticket(1, needs_you(None)), true, false);

    ui.click(Reject);
    let mut stream = ui
        .during(mock.request(FIRST, TriageAction::RejectTool))
        .await;
    ui.assert_pending(Reject);
    reply(&mut stream, OK).await;
    ui.wait_for_outcomes(1).await;
    ui.assert_feedback("status", "Rejection sent.");
    ui.assert_enabled([false, true, true]);

    ui.click(Reject);
    let mut stream = ui
        .during(mock.request(FIRST, TriageAction::RejectTool))
        .await;
    reply(
        &mut stream,
        ControlReply::Error {
            code: RequestError::UnsupportedRequest,
        },
    )
    .await;
    ui.wait_for_outcomes(2).await;
    ui.assert_feedback("alert", REJECT_UNSUPPORTED);
    let class = ui.element("drawer-action-error").attr("class").unwrap();
    assert!(class.split_whitespace().any(|class| class == FAILED_TEXT));
    ui.assert_enabled([false, true, true]);
    ui.assert_outcomes(&[
        outcome(FIRST, Reject, Ok(())),
        outcome(
            FIRST,
            Reject,
            Err(Rejected(RequestError::UnsupportedRequest)),
        ),
    ]);
    ui.during(mock.assert_quiet()).await;
}

#[tokio::test]
async fn tc_36_08_click_abort_sends_abort_ticket_and_surfaces_daemon_errors() {
    let (_root, endpoint) = private_endpoint();
    let mut mock = MockIpc::bind(&endpoint);
    let mut ui = FooterDom::mount(&endpoint, ticket(1, working()), true, false);
    ui.assert_enabled([false, false, true]);

    ui.click(Abort);
    let mut stream = ui
        .during(mock.request(FIRST, TriageAction::AbortTicket))
        .await;
    reply(&mut stream, OK).await;
    ui.wait_for_outcomes(1).await;
    ui.assert_feedback("status", "Abort requested.");

    ui.click(Abort);
    let mut stream = ui
        .during(mock.request(FIRST, TriageAction::AbortTicket))
        .await;
    reply(
        &mut stream,
        ControlReply::Error {
            code: RequestError::NotFound,
        },
    )
    .await;
    ui.wait_for_outcomes(2).await;
    ui.assert_feedback(
        "alert",
        "The ticket session is no longer running or could not be found.",
    );
    ui.assert_enabled([false, false, true]);
    ui.assert_outcomes(&[
        outcome(FIRST, Abort, Ok(())),
        outcome(FIRST, Abort, Err(Rejected(RequestError::NotFound))),
    ]);
}

#[tokio::test]
async fn tc_36_09_double_click_prevention_while_request_in_flight() {
    let (_root, endpoint) = private_endpoint();
    let mut mock = MockIpc::bind(&endpoint);
    let mut ui = FooterDom::mount(&endpoint, ticket(1, needs_you(Some("p-1"))), true, false);
    let approve = ui.element(Approve.id()).element_id(&ui.dom);
    // Dispatch both clicks before the disabled state has rendered.
    events::click(&ui.dom, approve);
    events::click(&ui.dom, approve);
    ui.dom.render_immediate_to_vec();
    let mut stream = ui
        .during(mock.request(FIRST, TriageAction::ApprovePrompt("p-1".into())))
        .await;
    ui.assert_pending(Approve);
    ui.click(Abort);
    ui.during(mock.assert_quiet()).await;

    reply(&mut stream, OK).await;
    ui.wait_for_outcomes(1).await;
    ui.assert_outcomes(&[outcome(FIRST, Approve, Ok(()))]);
    ui.during(mock.assert_quiet()).await;
}

#[tokio::test]
async fn tc_36_10_ticket_switch_isolates_stale_replies_and_per_ticket_pending() {
    let (_root, endpoint) = private_endpoint();
    let mut mock = MockIpc::bind(&endpoint);
    let first_ticket = ticket(1, needs_you(Some("p-1")));
    let second_ticket = ticket(2, working());
    let mut ui = FooterDom::mount(&endpoint, first_ticket.clone(), true, false);
    ui.click(Approve);
    let mut first = ui
        .during(mock.request(FIRST, TriageAction::ApprovePrompt("p-1".into())))
        .await;

    ui.select(SECOND, Some(second_ticket.clone()), true);
    ui.assert_enabled([false, false, true]);
    assert!(ui.node("drawer-action-status").is_none());
    assert!(ui.node("drawer-action-error").is_none());

    ui.select(FIRST, Some(first_ticket.clone()), true);
    ui.assert_pending(Approve);
    ui.click(Approve);
    ui.during(mock.assert_quiet()).await;

    ui.select(SECOND, Some(second_ticket), true);
    ui.click(Abort);
    let mut second = ui
        .during(mock.request(SECOND, TriageAction::AbortTicket))
        .await;
    reply(&mut second, OK).await;
    ui.wait_for_outcomes(1).await;
    ui.assert_feedback("status", "Abort requested.");

    reply(
        &mut first,
        ControlReply::Error {
            code: RequestError::SessionIo,
        },
    )
    .await;
    // Wait for the old connection to close, then process its reply on the UI.
    let mut first = BufReader::new(first);
    let mut line = String::new();
    assert_eq!(
        ui.during(timeout(DEADLINE, first.read_line(&mut line)))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    ui.during(mock.assert_quiet()).await;
    ui.assert_feedback("status", "Abort requested.");
    ui.assert_outcomes(&[outcome(SECOND, Abort, Ok(()))]);
    ui.select(FIRST, Some(first_ticket), true);
    ui.assert_enabled([true; 3]);
    assert!(ui.node("drawer-action-error").is_none());
    assert!(ui.node("drawer-action-status").is_none());
}

#[tokio::test]
async fn tc_36_11_no_auto_retry_on_reply_lost_or_session_io() {
    for (response, expected, message) in [
        (
            None,
            ReplyLost,
            "The daemon did not confirm the action. Check the ticket status before trying again.",
        ),
        (
            Some(ControlReply::Error {
                code: RequestError::SessionIo,
            }),
            Rejected(RequestError::SessionIo),
            "The daemon encountered a session I/O error. Check the terminal before trying again.",
        ),
    ] {
        let (_root, endpoint) = private_endpoint();
        let mut mock = MockIpc::bind(&endpoint);
        let mut ui = FooterDom::mount(&endpoint, ticket(1, needs_you(Some("p-1"))), true, false);
        ui.click(Approve);
        let mut stream = Some(
            ui.during(mock.request(FIRST, TriageAction::ApprovePrompt("p-1".into())))
                .await,
        );
        if let Some(response) = response {
            reply(stream.as_mut().unwrap(), response).await;
        } else {
            drop(stream.take());
        }
        ui.wait_for_outcomes(1).await;
        ui.assert_feedback("alert", message);
        ui.assert_enabled([true; 3]);
        ui.assert_outcomes(&[outcome(FIRST, Approve, Err(expected))]);
        ui.during(mock.assert_quiet()).await;
    }
}

#[test]
fn tc_36_12_stop_activation_keydown_blocks_enter_and_space_but_allows_escape() {
    let ui = FooterDom::mount(
        OsStr::new("unused"),
        ticket(1, needs_you(Some("p-1"))),
        true,
        false,
    );
    let button = ui.element(Approve.id()).element_id(&ui.dom);
    for key in [Key::Enter, Key::Character(" ".into())] {
        events::dispatch(&ui.dom, button, "keydown", key, true);
    }
    assert!(ui.fixture.keys.borrow().is_empty());
    events::dispatch(&ui.dom, button, "keydown", Key::Escape, true);
    assert_eq!(ui.fixture.keys.borrow().as_slice(), [Key::Escape]);
}

#[derive(Clone, Copy)]
enum Worker {
    Prompt,
    Idle,
}

impl Worker {
    #[cfg(unix)]
    fn command(self, _root: &Path) -> (&'static str, Vec<String>) {
        let script = match self {
            Self::Prompt => {
                r#"printf 'worker T-36: continue? [y/N]\n'; IFS= read -r line && printf '%s' "$line" > approved-input.tmp && mv approved-input.tmp approved-input && exec sleep 2"#
            }
            Self::Idle => "exec sleep 60",
        };
        ("/bin/sh", vec!["-c".into(), script.into()])
    }

    #[cfg(windows)]
    fn command(self, root: &Path) -> (&'static str, Vec<String>) {
        let script = match self {
            Self::Prompt => {
                r#"
$ErrorActionPreference = 'Stop'
[Console]::WriteLine('worker T-36: continue? [y/N]')
$line = [Console]::ReadLine()
[IO.File]::WriteAllText((Join-Path $PWD 'approved-input.tmp'), $line)
Move-Item -LiteralPath 'approved-input.tmp' -Destination 'approved-input'
Start-Sleep -Seconds 2
"#
            }
            Self::Idle => "Start-Sleep -Seconds 60",
        };
        let path = root.join("fixture.ps1");
        fs::write(&path, script).unwrap();
        (
            "powershell.exe",
            [
                "-NoLogo",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                path.to_str().unwrap(),
            ]
            .map(str::to_owned)
            .into(),
        )
    }
}

async fn connect_subscriber(endpoint: &OsStr) -> BufReader<Client> {
    BufReader::new(ipc::connect_client(endpoint, LIVE_DEADLINE).await.unwrap())
}

struct LiveDaemon {
    stop_dispatch: oneshot::Sender<()>,
    dispatch: JoinHandle<io::Result<()>>,
    stop_server: oneshot::Sender<()>,
    server: JoinHandle<io::Result<()>>,
    events: BufReader<Client>,
    endpoint: OsString,
    workspace: PathBuf,
    _root: tempfile::TempDir,
}

impl LiveDaemon {
    async fn start(worker: Worker) -> Self {
        let (root, endpoint) = private_endpoint();
        let workspace = root.path().join("workspace");
        let fleet = workspace.join(".fleet");
        fs::create_dir_all(&fleet).unwrap();
        init_fixture_repo(&workspace, "fixture");
        let (binary, args) = worker.command(root.path());
        let args = serde_json::to_string(&args).unwrap();
        fs::write(fleet.join("harnesses.toml"), format!(
            "[harnesses.fixture]\nbinary = '{binary}'\ninteractive_args = {args}\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
        )).unwrap();
        if matches!(worker, Worker::Prompt) {
            fs::write(
                fleet.join("config.toml"),
                "verify_cmd = 'git rev-parse --verify HEAD'\n",
            )
            .unwrap();
        }

        let server = IpcServer::bind(&endpoint).unwrap();
        let publisher = server.publisher();
        let projects =
            ProjectState::initialize(&root.path().join("state"), None, &publisher).unwrap();
        publisher.register_ticket_workspace(LIVE_TICKET, workspace.clone());
        let registry = ViewportRegistry::default();
        let session = TicketSession::start(
            &SessionOptions {
                workspace: workspace.clone(),
                ticket: LIVE_TICKET.into(),
                harness: "fixture".into(),
            },
            registry.clone(),
            &endpoint,
        )
        .unwrap();

        let (send, receive) = mpsc::channel(8);
        let (stop_server, server_stopped) = oneshot::channel();
        let server = tokio::spawn(server.run_with_requests(
            async {
                let _ = server_stopped.await;
            },
            Some(send),
        ));
        let (stop_dispatch, dispatch_stopped) = oneshot::channel();
        let dispatch = tokio::spawn(session_dispatch::run(
            Some(session),
            DispatchConfig {
                projects,
                worktree_root: root.path().join("worktrees"),
                ipc_endpoint: endpoint.clone(),
            },
            registry,
            receive,
            publisher,
            async {
                let _ = dispatch_stopped.await;
            },
        ));
        let events = connect_subscriber(&endpoint).await;
        Self {
            stop_dispatch,
            dispatch,
            stop_server,
            server,
            events,
            endpoint,
            workspace,
            _root: root,
        }
    }

    async fn next<T>(&mut self, mut matching: impl FnMut(ServerEvent) -> Option<T>) -> T {
        timeout(LIVE_DEADLINE, async {
            loop {
                let line = read_line(&mut self.events).await;
                let message = serde_json::from_str::<ControlMessage<ServerEvent>>(&line).unwrap();
                if let Some(value) = matching(message.payload) {
                    return value;
                }
            }
        })
        .await
        .expect("expected a matching live daemon event")
    }

    async fn next_ticket_update(&mut self) -> TaskTicket {
        self.next(|event| match event {
            ServerEvent::TicketUpdated { ticket } if ticket.id == LIVE_TICKET => Some(ticket),
            _ => None,
        })
        .await
    }

    async fn mount_prompt(&mut self) -> FooterDom {
        let ticket = timeout(LIVE_DEADLINE, async {
            loop {
                let ticket = self.next_ticket_update().await;
                if matches!(
                    &ticket.lane,
                    TicketLane::NeedsYou {
                        prompt_id: Some(_),
                        ..
                    }
                ) {
                    return ticket;
                }
            }
        })
        .await
        .expect("live ticket did not reach its approval prompt");
        FooterDom::mount(&self.endpoint, ticket, true, false)
    }

    async fn worktree_count(&mut self, expected: usize) {
        self.next(|event| {
            matches!(event, ServerEvent::ActiveWorktreeCount { count } if count == expected)
                .then_some(())
        })
        .await;
    }

    async fn exit(&mut self) -> PtyExitOutcome {
        self.next(|event| match event {
            ServerEvent::PtyExited { ticket_id, outcome } if ticket_id == LIVE_TICKET => {
                Some(outcome)
            }
            _ => None,
        })
        .await
    }

    async fn abort(&self) -> Result<(), TriageActionError> {
        send_triage_action_with_timeout(
            &self.endpoint,
            LIVE_TICKET,
            TriageAction::AbortTicket,
            LIVE_DEADLINE,
        )
        .await
    }

    async fn shutdown(self) {
        self.stop_dispatch.send(()).unwrap();
        timeout(LIVE_DEADLINE, self.dispatch)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        self.stop_server.send(()).unwrap();
        timeout(LIVE_DEADLINE, self.server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn tc_36_13_live_daemon_approve_unblocks_needs_you_session() {
    let mut live = LiveDaemon::start(Worker::Prompt).await;
    let mut ui = live.mount_prompt().await;
    ui.click(Approve);
    ui.wait_for_outcomes(1).await;
    ui.assert_outcomes(&[outcome(LIVE_TICKET, Approve, Ok(()))]);
    ui.assert_feedback("status", "Approval sent.");

    let updated = live.next_ticket_update().await;
    assert!(
        matches!(updated.lane, TicketLane::Working { .. }),
        "expected approval to publish Working next, got {:?}",
        updated.lane,
    );
    let marker = live.workspace.join("approved-input");
    let input = timeout(LIVE_DEADLINE, async {
        loop {
            match fs::read_to_string(&marker) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    sleep(Duration::from_millis(10)).await
                }
                result => return result.unwrap(),
            }
        }
    })
    .await
    .expect("PTY worker did not receive approval");
    assert_eq!(input.trim(), "y");
    assert_eq!(live.exit().await, PtyExitOutcome::Exited { code: 0 });
    live.shutdown().await;
}

#[tokio::test]
async fn tc_36_14_live_daemon_abort_terminates_and_cleans_up_session() {
    let mut live = LiveDaemon::start(Worker::Idle).await;
    live.worktree_count(1).await;
    let ticket = live.next_ticket_update().await;
    assert!(matches!(ticket.lane, TicketLane::Working { .. }));
    let mut ui = FooterDom::mount(&live.endpoint, ticket, true, false);
    ui.click(Abort);
    ui.wait_for_outcomes(1).await;
    ui.assert_outcomes(&[outcome(LIVE_TICKET, Abort, Ok(()))]);
    ui.assert_feedback("status", "Abort requested.");

    let exit = live.exit().await;
    assert!(
        matches!(
            exit,
            PtyExitOutcome::Signaled { .. } | PtyExitOutcome::Exited { code: 1.. }
        ),
        "{exit:?}"
    );
    live.worktree_count(0).await;
    assert_eq!(live.abort().await, Err(Rejected(RequestError::NotFound)));
    live.shutdown().await;
}

#[tokio::test]
async fn tc_36_15_live_daemon_reject_surfaces_unsupported_request_honestly() {
    let mut live = LiveDaemon::start(Worker::Prompt).await;
    let mut ui = live.mount_prompt().await;
    ui.click(Reject);
    ui.wait_for_outcomes(1).await;
    ui.assert_outcomes(&[outcome(
        LIVE_TICKET,
        Reject,
        Err(Rejected(RequestError::UnsupportedRequest)),
    )]);
    ui.assert_feedback("alert", REJECT_UNSUPPORTED);
    ui.assert_enabled([true; 3]);

    assert_eq!(live.abort().await, Ok(()));
    live.exit().await;
    live.worktree_count(0).await;
    live.shutdown().await;
}

#[test]
fn tc_36_16_css_covers_drawer_footer_and_preserves_existing_animations() {
    for classes in [
        FOOTER_CONTAINER_CLASS,
        FOOTER_ACTIONS_CLASS,
        FOOTER_APPROVE_CLASS,
        FOOTER_REJECT_CLASS,
        FOOTER_ABORT_CLASS,
        FOOTER_STATUS_CLASS,
        FOOTER_ERROR_BASE_CLASS,
        FAILED_TEXT,
    ] {
        classes.split_whitespace().for_each(css::assert_class);
    }
    for rule in [
        "@media (prefers-reduced-motion:no-preference){.ticket-lane-item{animation:ticket-lane-enter .16s ease-out}}",
        "@keyframes ticket-lane-enter",
        "@media (prefers-reduced-motion:no-preference){.terminal-cursor{animation:terminal-cursor-blink 1.1s step-end infinite}}",
        "@keyframes terminal-cursor-blink",
    ] {
        assert_eq!(css::FLEET_CSS.matches(rule).count(), 1, "{rule}");
    }
}

#[tokio::test]
async fn tc_37_01_on_action_triggered_fires_synchronously_on_enabled_clicks() {
    let (_root, endpoint) = private_endpoint();
    let mut mock = MockIpc::bind(&endpoint);
    for (action, wire) in [
        (Approve, TriageAction::ApprovePrompt("p-1".into())),
        (Reject, TriageAction::RejectTool),
        (Abort, TriageAction::AbortTicket),
    ] {
        let mut ui = FooterDom::mount(&endpoint, ticket(1, needs_you(Some("p-1"))), true, false);
        events::click(&ui.dom, ui.element(action.id()).element_id(&ui.dom));
        assert_eq!(ui.fixture.triggered.borrow().as_slice(), [action]);
        ui.assert_outcomes(&[]);
        let mut stream = ui.during(mock.request(FIRST, wire)).await;
        reply(&mut stream, OK).await;
        ui.wait_for_outcomes(1).await;
    }
}

#[tokio::test]
async fn tc_37_02_on_action_triggered_skips_disabled_disconnected_and_pending_clicks() {
    let (_root, endpoint) = private_endpoint();
    let mut mock = MockIpc::bind(&endpoint);
    let prompt = ticket(1, needs_you(Some("p-1")));
    let mut ui = FooterDom::mount(&endpoint, ticket(1, working()), true, false);
    for action in [Approve, Reject] {
        ui.click(action);
    }
    for (snapshot, connected) in [
        (Some(ticket(1, failed())), true),
        (Some(prompt.clone()), false),
        (None, true),
        (Some(ticket(2, needs_you(Some("p-1")))), true),
    ] {
        ui.select(FIRST, snapshot, connected);
        for action in FooterAction::ALL {
            ui.click(action);
        }
    }
    assert!(ui.fixture.triggered.borrow().is_empty());
    ui.during(mock.assert_quiet()).await;

    ui.select(FIRST, Some(prompt), true);
    let approve = ui.element(Approve.id()).element_id(&ui.dom);
    events::click(&ui.dom, approve);
    events::click(&ui.dom, approve);
    let mut stream = ui
        .during(mock.request(FIRST, TriageAction::ApprovePrompt("p-1".into())))
        .await;
    ui.click(Approve);
    assert_eq!(ui.fixture.triggered.borrow().as_slice(), [Approve]);
    ui.during(mock.assert_quiet()).await;
    reply(&mut stream, OK).await;
    ui.wait_for_outcomes(1).await;
}
