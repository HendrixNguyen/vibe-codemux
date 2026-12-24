#[path = "support/css.rs"]
mod css;
#[path = "support/click.rs"]
mod events;
#[path = "support/ipc.rs"]
mod ipc;

use std::{
    any::Any,
    cell::Cell,
    ffi::{OsStr, OsString},
    future::Future,
    io::{self, ErrorKind},
    pin::Pin,
    rc::Rc,
    time::Duration,
};

use core_protocol::{TaskTicket, TicketLane, ViewportCodec, Vt100Snapshot};
use daemon::local_ipc::viewport::{ViewportInput, ViewportRegistry, ViewportServer};
use dioxus::{
    core::{
        AttributeValue, DynamicNode, ElementId, ScopeId, TemplateAttribute, TemplateNode, VNode,
    },
    events::{HasKeyboardData, MountedResult, RenderedElementBacking},
    prelude::*,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};
use ui_app::{
    App, ControlEndpoint,
    badges::LaneBadgeKind,
    chrome::{InputMode, NEW_TICKET_BUTTON_CLASS},
    fleet_state::FleetUiState,
    inspection_drawer::{
        DRAWER_CLOSE_BUTTON_CLASS, DRAWER_DIFF_PLACEHOLDER_CLASS, DRAWER_FOOTER_CLASS,
        DRAWER_MODE_BADGE_CLASS, DRAWER_PANES_SINGLE_CLASS, DRAWER_PANES_SPLIT_CLASS,
        DRAWER_PLACEHOLDER_PANE_CLASS, DRAWER_SHELL_CLASS, DRAWER_TOOLBAR_CLASS,
        DRAWER_VIEW_GROUP_CLASS, DRAWER_VIEW_TAB_CLASS, DrawerKeyAction, DrawerView,
        InspectionContext, InspectionDrawer, evaluate_drawer_key, worktree_display,
    },
    shell::{WORKSPACE_CLOSED_CLASS, WORKSPACE_SPLIT_CLASS},
    ticket_board::BOARD_SCROLL_CLASS,
    ticket_navigation::TextInputFocus,
    viewport_stream::{
        ViewportStreamFrame, ViewportStreamStatus, ViewportSubscription, is_valid_ticket_id,
        read_viewport_frame, viewport_endpoint,
    },
};

use ipc::{
    DEADLINE, TestServer, private_endpoint, project_event, project_info, start_server, ticket,
};

#[cfg(windows)]
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient as Client, NamedPipeServer, ServerOptions,
};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream as Client};

const FIRST: &str = "T-001";
const SECOND: &str = "T-002";
const SLOT_DEADLINE: Duration = Duration::from_secs(1);
const QUIET_WINDOW: Duration = Duration::from_millis(300);
const EMPTY_FRAME: [u8; 10] = [0, 0, 0, 6, 0, 0, 0, 0, 0, 0];

fn working_ticket(number: usize) -> TaskTicket {
    ticket(
        number,
        TicketLane::Working {
            activity_summary: None,
        },
    )
}

async fn connect_client(endpoint: &OsStr) -> Client {
    #[cfg(unix)]
    let result = Client::connect(endpoint).await;
    #[cfg(windows)]
    let result = timeout(DEADLINE, async {
        loop {
            match ClientOptions::new().open(endpoint) {
                Err(error) if error.raw_os_error() == Some(231) => {
                    sleep(Duration::from_millis(5)).await;
                }
                result => return result,
            }
        }
    })
    .await
    .expect("named pipe instance available");
    result.unwrap()
}

async fn raw_subscriber(endpoint: &OsStr, id: &str) -> Client {
    let mut client = connect_client(&viewport_endpoint(endpoint)).await;
    client
        .write_all(format!("{id}\n").as_bytes())
        .await
        .unwrap();
    let snapshot = timeout(
        DEADLINE,
        read_viewport_frame(&mut client, &ViewportCodec::default(), &mut Vec::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        snapshot.is_some(),
        "raw subscriber must receive its initial frame"
    );
    client
}

struct RunningViewport {
    registry: ViewportRegistry,
    stop: oneshot::Sender<()>,
    worker: JoinHandle<io::Result<()>>,
}

impl RunningViewport {
    fn start(endpoint: &OsStr) -> Self {
        let server = ViewportServer::bind(endpoint).unwrap();
        let registry = server.registry();
        let (stop, stopped) = oneshot::channel();
        let worker = tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        Self {
            registry,
            stop,
            worker,
        }
    }

    fn register(&self, id: &str, text: &str) -> ViewportInput {
        let input = self.registry.register(id, 4, 80).unwrap();
        input.feed(text.as_bytes()).unwrap();
        input
    }

    async fn shutdown(self) {
        self.stop.send(()).unwrap();
        timeout(DEADLINE, self.worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

struct MockViewport {
    #[cfg(unix)]
    listener: UnixListener,
    #[cfg(windows)]
    endpoint: OsString,
    #[cfg(windows)]
    listener: NamedPipeServer,
}

impl MockViewport {
    fn bind(control_endpoint: &OsStr) -> Self {
        let endpoint = viewport_endpoint(control_endpoint);
        #[cfg(unix)]
        let listener = UnixListener::bind(&endpoint).unwrap();
        #[cfg(windows)]
        let listener = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&endpoint)
            .unwrap();
        Self {
            #[cfg(windows)]
            endpoint,
            listener,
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

    async fn subscriber(&mut self, id: &str) -> impl AsyncRead + AsyncWrite + Unpin + use<> {
        let mut client = BufReader::new(timeout(DEADLINE, self.accept()).await.unwrap());
        let mut handshake = String::new();
        timeout(DEADLINE, client.read_line(&mut handshake))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(handshake, format!("{id}\n"));
        client
    }
}

async fn stream_frame(
    subscription: &mut ViewportSubscription,
    ready: impl Fn(&ViewportStreamFrame) -> bool,
) -> ViewportStreamFrame {
    timeout(DEADLINE, async {
        loop {
            let frame = subscription.borrow_and_update().clone();
            if ready(&frame) {
                return frame;
            }
            subscription
                .changed()
                .await
                .expect("worker stopped without the expected status");
        }
    })
    .await
    .expect("viewport frame deadline exceeded")
}

fn snapshot_text(snapshot: Option<&Vt100Snapshot>) -> String {
    snapshot
        .into_iter()
        .flat_map(|frame| frame.rows.iter().flatten())
        .map(|run| run.text.as_str())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn flush(dom: &mut VirtualDom) {
    dom.render_immediate_to_vec();
    dom.render_immediate_to_vec();
}

async fn with_dom_work<T>(dom: &mut VirtualDom, future: impl Future<Output = T>) -> T {
    tokio::pin!(future);
    loop {
        tokio::select! {
            result = &mut future => return result,
            () = dom.wait_for_work() => flush(dom),
        }
    }
}

async fn render_until(dom: &mut VirtualDom, ready: impl Fn(&VirtualDom) -> bool) {
    timeout(DEADLINE, async {
        flush(dom);
        while !ready(dom) {
            // Context signals may change after the components that render them unmount.
            tokio::select! {
                () = dom.wait_for_work() => {}
                () = sleep(Duration::from_millis(5)) => {}
            }
            flush(dom);
        }
    })
    .await
    .expect("App did not reach the expected viewport state");
}

#[derive(Clone, Copy)]
struct DomNode<'a> {
    vnode: &'a VNode,
    node: &'a TemplateNode,
}

impl<'a> DomNode<'a> {
    fn attr(self, name: &str) -> Option<&'a str> {
        let TemplateNode::Element { attrs, .. } = self.node else {
            return None;
        };
        attrs.iter().find_map(|attr| match attr {
            TemplateAttribute::Static {
                name: key, value, ..
            } if name == *key => Some(*value),
            TemplateAttribute::Dynamic { id } => {
                self.vnode.dynamic_attrs[*id]
                    .iter()
                    .find_map(|attr| match &attr.value {
                        AttributeValue::Text(value) if name == attr.name => Some(value.as_str()),
                        _ => None,
                    })
            }
            _ => None,
        })
    }

    fn element_id(self, dom: &VirtualDom) -> ElementId {
        let TemplateNode::Element { attrs, .. } = self.node else {
            panic!("expected element")
        };
        attrs
            .iter()
            .find_map(|attr| match attr {
                TemplateAttribute::Dynamic { id } => self.vnode.mounted_dynamic_attribute(*id, dom),
                _ => None,
            })
            .expect("expected a mounted element with a dynamic attribute")
    }

    fn text(self) -> Option<&'a str> {
        match self.node {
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
        match self.node {
            TemplateNode::Element { children, .. } => children
                .iter()
                .find_map(|node| Self { node, ..self }.find(dom, matches)),
            TemplateNode::Dynamic { id } => match &self.vnode.dynamic_nodes[*id] {
                DynamicNode::Component(child) => {
                    let scope = child.mounted_scope(*id, self.vnode, dom)?;
                    find_in_vnode(scope.root_node(), dom, matches)
                }
                DynamicNode::Fragment(children) => children
                    .iter()
                    .find_map(|child| find_in_vnode(child, dom, matches)),
                _ => None,
            },
            TemplateNode::Text { .. } => None,
        }
    }
}

fn find_in_vnode<'a>(
    vnode: &'a VNode,
    dom: &'a VirtualDom,
    matches: &impl Fn(DomNode<'a>) -> bool,
) -> Option<DomNode<'a>> {
    vnode
        .template
        .roots
        .iter()
        .find_map(|node| DomNode { node, vnode }.find(dom, matches))
}

fn find<'a>(dom: &'a VirtualDom, attrs: &[(&str, &str)]) -> Option<DomNode<'a>> {
    find_in_vnode(dom.base_scope().root_node(), dom, &|node| {
        attrs
            .iter()
            .all(|(name, value)| node.attr(name) == Some(*value))
    })
}

fn by_id<'a>(dom: &'a VirtualDom, id: &str) -> DomNode<'a> {
    find(dom, &[("id", id)]).unwrap_or_else(|| panic!("missing #{id}"))
}

fn has_text(dom: &VirtualDom, expected: &str) -> bool {
    find_in_vnode(dom.base_scope().root_node(), dom, &|node| {
        node.text() == Some(expected)
    })
    .is_some()
}

#[derive(Clone)]
struct KeyData {
    key: Key,
    modifiers: Modifiers,
    composing: bool,
    repeating: bool,
}

impl From<Key> for KeyData {
    fn from(key: Key) -> Self {
        Self {
            key,
            modifiers: Modifiers::empty(),
            composing: false,
            repeating: false,
        }
    }
}

impl ModifiersInteraction for KeyData {
    fn modifiers(&self) -> Modifiers {
        self.modifiers
    }
}

impl HasKeyboardData for KeyData {
    fn key(&self) -> Key {
        self.key.clone()
    }
    fn code(&self) -> Code {
        Code::Unidentified
    }
    fn location(&self) -> Location {
        Location::Standard
    }
    fn is_auto_repeating(&self) -> bool {
        self.repeating
    }
    fn is_composing(&self) -> bool {
        self.composing
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn press(dom: &mut VirtualDom, target: ElementId, key: impl Into<KeyData>) -> bool {
    let data = key.into();
    let payload: Box<dyn Fn() -> KeyboardData> = Box::new(move || KeyboardData::new(data.clone()));
    let prevented =
        !events::dispatch(dom, target, "keydown", payload, true).default_action_enabled();
    flush(dom);
    prevented
}

#[derive(Clone, Default)]
struct FocusLog(Rc<Cell<usize>>);

impl RenderedElementBacking for FocusLog {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn set_focus(&self, focus: bool) -> Pin<Box<dyn Future<Output = MountedResult<()>>>> {
        assert!(focus);
        self.0.set(self.0.get() + 1);
        Box::pin(async { Ok(()) })
    }
}

struct MountedApp {
    dom: VirtualDom,
    inspection: InspectionContext,
    fleet: FleetUiState,
    workspace: ElementId,
    focus: FocusLog,
}

impl MountedApp {
    fn mount(endpoint: OsString) -> Self {
        let mut dom = VirtualDom::new(App);
        dom.provide_root_context(ControlEndpoint(endpoint));
        dom.rebuild_to_vec();
        let workspace = by_id(&dom, "workspace-shell").element_id(&dom);
        let focus = FocusLog::default();
        let log = focus.clone();
        let payload: Box<dyn Fn() -> MountedData> = Box::new(move || MountedData::new(log.clone()));
        events::dispatch(&dom, workspace, "mounted", payload, false);
        let (inspection, fleet) =
            dom.in_scope(ScopeId::APP, || (consume_context(), consume_context()));
        Self {
            dom,
            inspection,
            fleet,
            workspace,
            focus,
        }
    }

    async fn hydrate(endpoint: &OsStr, project: Option<&str>) -> (Self, TestServer) {
        let server = start_server(endpoint, |events| {
            events
                .publish(project_event(
                    project.map(|name| project_info(name, "main")),
                    vec![],
                    1,
                ))
                .unwrap();
            for number in 1..=2 {
                events
                    .publish_current_ticket(working_ticket(number))
                    .unwrap();
            }
        });
        let mut app = Self::mount(endpoint.to_os_string());
        let fleet = app.fleet;
        render_until(&mut app.dom, |dom| {
            fleet.project_ready()
                && fleet.tickets.peek().len() == 2
                && find(dom, &[("type", "button"), ("aria-current", "true")]).is_some()
        })
        .await;
        (app, server)
    }

    fn row(&self, id: &str) -> ElementId {
        find(&self.dom, &[("data-ticket-id", id), ("type", "button")])
            .expect("ticket row")
            .element_id(&self.dom)
    }

    fn click(&mut self, target: ElementId) {
        events::click(&self.dom, target);
        flush(&mut self.dom);
    }

    fn click_row(&mut self, id: &str) {
        self.click(self.row(id));
    }

    fn key(&mut self, key: Key) -> bool {
        press(&mut self.dom, self.workspace, key)
    }

    fn assert_inspected(&self, ticket_id: Option<&str>) {
        let drawer = find(&self.dom, &[("id", "inspection-drawer")]);
        assert_eq!(drawer.is_some(), ticket_id.is_some());
        assert_eq!(
            self.inspection.inspected_ticket.peek().as_deref(),
            ticket_id
        );
        assert_eq!(
            by_id(&self.dom, "workspace-shell").attr("class"),
            Some(if ticket_id.is_some() {
                WORKSPACE_SPLIT_CLASS
            } else {
                WORKSPACE_CLOSED_CLASS
            })
        );
        if let Some(id) = ticket_id {
            assert_eq!(
                by_id(&self.dom, "drawer-panes").attr("data-ticket-id"),
                Some(id)
            );
        }
    }

    async fn wait_for_snapshot(&mut self, text: &str) {
        let inspection = self.inspection.clone();
        render_until(&mut self.dom, |_| {
            *inspection.stream_status.peek() == ViewportStreamStatus::Live
                && snapshot_text(inspection.snapshot.peek().as_ref()) == text
        })
        .await;
    }
}

#[test]
fn endpoint_and_handshake_validation() {
    for (control, viewport) in [
        ("/tmp/a.sock", "/tmp/a.sock.viewport"),
        (r"\\.\pipe\agent-fleet", r"\\.\pipe\agent-fleet.viewport"),
    ] {
        assert_eq!(viewport_endpoint(OsStr::new(control)), viewport);
    }
    assert!(is_valid_ticket_id(&"é".repeat(64)));
    for id in ["", "T\n1", "T\u{0}1", "T\u{0085}1", &"é".repeat(65)] {
        assert!(!is_valid_ticket_id(id));
        assert!(matches!(
            ViewportSubscription::connect(OsString::new(), id.to_owned()),
            Err(error) if error.kind() == ErrorKind::InvalidInput
        ));
    }
}

#[tokio::test]
async fn opening_drawer_receives_initial_and_live_frames() {
    let (_dir, endpoint) = private_endpoint();
    let viewport = RunningViewport::start(&endpoint);
    let input = viewport.register(FIRST, "first");
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;

    assert!(app.key(Key::Enter));
    app.assert_inspected(Some(FIRST));
    assert_eq!(app.inspection.endpoint, endpoint);
    app.wait_for_snapshot("first").await;
    input.feed(b"\rsecond-frame").unwrap();
    app.wait_for_snapshot("second-frame").await;
    assert!(has_text(&app.dom, "Live viewport"));

    drop(app);
    control.shutdown().await;
    viewport.shutdown().await;
}

async fn fill_remaining_slots(endpoint: &OsStr) -> Vec<Client> {
    let mut clients = Vec::with_capacity(31);
    for _ in 0..31 {
        clients.push(raw_subscriber(endpoint, FIRST).await);
    }
    clients
}

#[tokio::test]
async fn closing_drawer_immediately_releases_a_full_server_slot() {
    let (_dir, endpoint) = private_endpoint();
    let viewport = RunningViewport::start(&endpoint);
    viewport.register(FIRST, "active");
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    app.wait_for_snapshot("active").await;
    let clients = fill_remaining_slots(&endpoint).await;
    let queued = raw_subscriber(&endpoint, FIRST);
    tokio::pin!(queued);
    assert!(
        timeout(Duration::from_millis(50), &mut queued)
            .await
            .is_err()
    );

    app.click(by_id(&app.dom, "drawer-close").element_id(&app.dom));
    app.assert_inspected(None);
    timeout(SLOT_DEADLINE, queued)
        .await
        .expect("closing the drawer must free a viewport slot");

    drop(clients);
    drop(app);
    control.shutdown().await;
    viewport.shutdown().await;
}

#[tokio::test]
async fn switches_ticket_and_releases_old_subscription() {
    let (_dir, endpoint) = private_endpoint();
    let viewport = RunningViewport::start(&endpoint);
    viewport.register(FIRST, "alpha");
    viewport.register(SECOND, "beta");
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    app.wait_for_snapshot("alpha").await;
    let clients = fill_remaining_slots(&endpoint).await;

    assert!(app.key(Key::Character("j".into())));
    app.assert_inspected(Some(FIRST));
    app.click_row(SECOND);
    app.assert_inspected(Some(SECOND));
    assert!(
        app.inspection.snapshot.peek().is_none(),
        "stale frame survived the switch"
    );
    timeout(SLOT_DEADLINE, app.wait_for_snapshot("beta"))
        .await
        .expect("old subscription held its slot");

    drop(clients);
    drop(app);
    control.shutdown().await;
    viewport.shutdown().await;
}

#[tokio::test]
async fn first_render_of_replacement_ticket_hides_previous_frame() {
    let (_dir, endpoint) = private_endpoint();
    let mut viewport = MockViewport::bind(&endpoint);
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    let mut first = viewport.subscriber(FIRST).await;
    first.write_all(&EMPTY_FRAME).await.unwrap();
    app.wait_for_snapshot("").await;
    assert!(app.inspection.snapshot.peek().is_some());

    events::click(&app.dom, app.row(SECOND));
    app.dom.render_immediate_to_vec();
    app.assert_inspected(Some(SECOND));
    assert!(app.inspection.snapshot.read().is_none());
    assert_eq!(
        *app.inspection.stream_status.read(),
        ViewportStreamStatus::Connecting
    );
    assert!(has_text(&app.dom, "Connecting…"));

    drop(app);
    control.shutdown().await;
}

#[tokio::test]
async fn subscription_keeps_write_direction_open_until_drop() {
    let (_dir, endpoint) = private_endpoint();
    let mut server = MockViewport::bind(&endpoint);
    let mut subscription = ViewportSubscription::connect(endpoint, FIRST.into()).unwrap();
    let mut client = server.subscriber(FIRST).await;
    for column in 1..=2 {
        let mut frame = EMPTY_FRAME;
        frame[5] = column;
        client.write_all(&frame).await.unwrap();
        stream_frame(&mut subscription, |frame| {
            frame.status == ViewportStreamStatus::Live
                && frame
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.cursor_x == u16::from(column))
        })
        .await;
    }
    let mut byte = [0];
    assert!(timeout(QUIET_WINDOW, client.read(&mut byte)).await.is_err());

    drop(subscription);
    assert_eq!(
        timeout(SLOT_DEADLINE, client.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn delivers_latest_snapshot_after_an_unpolled_burst() {
    let (_dir, endpoint) = private_endpoint();
    let viewport = RunningViewport::start(&endpoint);
    let input = viewport.register(FIRST, "initial");
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    app.wait_for_snapshot("initial").await;

    for index in 1..=200 {
        input
            .feed(format!("\r\x1b[2Kupdate-{index}").as_bytes())
            .unwrap();
        sleep(Duration::from_millis(6)).await;
    }
    assert_eq!(
        snapshot_text(app.inspection.snapshot.peek().as_ref()),
        "initial"
    );
    app.wait_for_snapshot("update-200").await;
    assert_eq!(
        *app.inspection.stream_status.peek(),
        ViewportStreamStatus::Live
    );

    drop(app);
    control.shutdown().await;
    viewport.shutdown().await;
}

#[tokio::test]
async fn unknown_and_retired_viewports_close_without_retrying() {
    let (_dir, endpoint) = private_endpoint();
    let viewport = RunningViewport::start(&endpoint);
    let input = viewport.register(FIRST, "live");
    let mut unknown = ViewportSubscription::connect(endpoint.clone(), SECOND.into()).unwrap();
    let closed = |frame: &ViewportStreamFrame| frame.status == ViewportStreamStatus::Closed;
    assert!(stream_frame(&mut unknown, closed).await.snapshot.is_none());

    let mut active = ViewportSubscription::connect(endpoint.clone(), FIRST.into()).unwrap();
    stream_frame(&mut active, |frame| {
        frame.status == ViewportStreamStatus::Live
    })
    .await;
    assert!(viewport.registry.retire(FIRST, &input).unwrap());
    stream_frame(&mut active, closed).await;
    viewport.shutdown().await;

    let (_mock_dir, endpoint) = private_endpoint();
    let mut mock = MockViewport::bind(&endpoint);
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    drop(mock.subscriber(FIRST).await);
    let status = app.inspection.stream_status;
    render_until(&mut app.dom, |_| {
        *status.peek() == ViewportStreamStatus::Closed
    })
    .await;
    let reconnect = timeout(QUIET_WINDOW, with_dom_work(&mut app.dom, mock.accept())).await;
    assert!(reconnect.is_err(), "a second connection was attempted");

    drop(app);
    control.shutdown().await;
}

#[tokio::test]
async fn reads_fragmented_frames_and_rejects_malformed_frames() {
    let (mut writer, mut reader) = tokio::io::duplex(1);
    let writer = tokio::spawn(async move {
        for byte in EMPTY_FRAME {
            writer.write_all(&[byte]).await.unwrap();
        }
    });
    let codec = ViewportCodec::default();
    let mut payload = Vec::new();
    let snapshot = read_viewport_frame(&mut reader, &codec, &mut payload)
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.cursor_visible);
    assert!(snapshot.rows.is_empty());
    writer.await.unwrap();
    assert!(
        read_viewport_frame(&mut reader, &codec, &mut payload)
            .await
            .unwrap()
            .is_none()
    );

    let oversized = (1024 * 1024 + 1_u32).to_be_bytes();
    let flags = [128, 0, 0, 7, 0, 0, 0, 0, 0, 0, 2];
    let trailing = [0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0];
    for (mut data, kind) in [
        (&EMPTY_FRAME[..2], ErrorKind::UnexpectedEof),
        (&EMPTY_FRAME[..9], ErrorKind::UnexpectedEof),
        (&oversized[..], ErrorKind::InvalidData),
        (&flags[..], ErrorKind::InvalidData),
        (&trailing[..], ErrorKind::InvalidData),
    ] {
        assert_eq!(
            read_viewport_frame(&mut data, &codec, &mut payload)
                .await
                .unwrap_err()
                .kind(),
            kind
        );
    }
    let mut payload = Vec::new();
    let max_frame = (1024 * 1024_u32).to_be_bytes();
    let error = read_viewport_frame(&mut max_frame.as_slice(), &codec, &mut payload)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
    assert!(
        payload.capacity() < 1024,
        "advertised payload caused eager allocation"
    );

    let (_dir, endpoint) = private_endpoint();
    let mut mock = MockViewport::bind(&endpoint);
    let mut subscription = ViewportSubscription::connect(endpoint, FIRST.into()).unwrap();
    let mut client = mock.subscriber(FIRST).await;
    client.write_all(&flags).await.unwrap();
    let error = ViewportStreamStatus::Error("unknown viewport header flags".into());
    stream_frame(&mut subscription, |frame| frame.status == error).await;
    assert_eq!(
        timeout(SLOT_DEADLINE, client.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(timeout(QUIET_WINDOW, mock.accept()).await.is_err());
}

#[tokio::test]
async fn enter_space_row_click_and_escape_toggle_the_split() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.assert_inspected(None);
    assert_eq!(app.focus.0.get(), 1);

    let selected_row = app.row(FIRST);
    assert!(press(&mut app.dom, selected_row, Key::Enter));
    app.assert_inspected(Some(FIRST));
    assert!(press(&mut app.dom, selected_row, Key::Enter));
    app.assert_inspected(None);

    assert!(app.key(Key::Character(" ".into())));
    app.assert_inspected(Some(FIRST));
    app.click_row(FIRST);
    app.assert_inspected(Some(FIRST));
    app.click_row(SECOND);
    app.assert_inspected(Some(SECOND));

    let focus_count = app.focus.0.get();
    assert!(app.key(Key::Escape));
    app.assert_inspected(None);
    assert_eq!(app.focus.0.get(), focus_count + 1);

    let tab_focused_row = app.row(FIRST);
    events::dispatch(&app.dom, tab_focused_row, "focus", (), false);
    assert!(press(
        &mut app.dom,
        tab_focused_row,
        Key::Character(" ".into())
    ));
    app.assert_inspected(Some(FIRST));
    assert_eq!(
        find(
            &app.dom,
            &[("data-ticket-id", FIRST), ("aria-current", "true")]
        )
        .unwrap()
        .attr("type"),
        Some("button")
    );

    drop(app);
    control.shutdown().await;
}

#[tokio::test]
async fn navigation_releases_row_focus_and_tab_focus_can_inspect_another_row() {
    const THIRD: &str = "T-003";
    let (_dir, endpoint) = private_endpoint();
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    control
        .events
        .publish_current_ticket(working_ticket(3))
        .unwrap();
    render_until(&mut app.dom, |dom| {
        find(dom, &[("data-ticket-id", THIRD), ("type", "button")]).is_some()
    })
    .await;
    let first_row = app.row(FIRST);
    let third_row = app.row(THIRD);

    events::dispatch(&app.dom, first_row, "focus", (), false);
    assert!(press(&mut app.dom, first_row, Key::Enter));
    app.assert_inspected(Some(FIRST));

    let focus_count = app.focus.0.get();
    assert!(press(&mut app.dom, first_row, Key::Character("j".into())));
    app.assert_inspected(Some(FIRST));
    assert!(press(&mut app.dom, first_row, Key::Enter));
    app.assert_inspected(Some(SECOND));
    assert_eq!(app.focus.0.get(), focus_count + 1);

    events::dispatch(&app.dom, third_row, "focus", (), false);
    events::dispatch(&app.dom, first_row, "blur", (), false);
    assert!(press(&mut app.dom, third_row, Key::Character(" ".into())));
    app.assert_inspected(Some(THIRD));

    drop(app);
    control.shutdown().await;
}

fn assert_activation_guard(app: &mut MountedApp, target: ElementId, inspected: Option<&str>) {
    for key in [Key::Enter, Key::Character(" ".into())] {
        assert!(
            !press(&mut app.dom, target, key),
            "native button activation must stay enabled"
        );
        app.assert_inspected(inspected);
    }
}

#[tokio::test]
async fn drawer_shortcuts_respect_focus_modifiers_and_other_controls() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    let filter = find(&app.dom, &[("aria-pressed", "true"), ("type", "button")])
        .unwrap()
        .element_id(&app.dom);
    let collapse = find(&app.dom, &[("aria-controls", "ticket-lane-2")])
        .unwrap()
        .element_id(&app.dom);
    let project = by_id(&app.dom, "project-switcher").element_id(&app.dom);
    let new_ticket = find(&app.dom, &[("class", NEW_TICKET_BUTTON_CLASS)])
        .unwrap()
        .element_id(&app.dom);
    for target in [filter, collapse, project, new_ticket] {
        assert_activation_guard(&mut app, target, None);
    }

    for modifiers in [
        Modifiers::CONTROL,
        Modifiers::ALT,
        Modifiers::META,
        Modifiers::SHIFT,
    ] {
        assert!(!press(
            &mut app.dom,
            app.workspace,
            KeyData {
                modifiers,
                ..Key::Enter.into()
            }
        ));
        for row in [app.row(FIRST), app.row(SECOND)] {
            assert!(press(
                &mut app.dom,
                row,
                KeyData {
                    modifiers,
                    ..Key::Enter.into()
                }
            ));
        }
    }
    for data in [
        KeyData {
            composing: true,
            ..Key::Enter.into()
        },
        KeyData {
            repeating: true,
            ..Key::Character(" ".into()).into()
        },
    ] {
        assert!(!press(&mut app.dom, app.workspace, data.clone()));
        let row = app.row(SECOND);
        assert!(press(&mut app.dom, row, data));
    }
    let TextInputFocus(mut focus) = app.dom.in_scope(ScopeId::APP, consume_context);
    focus.set(true);
    assert!(!app.key(Key::Enter));
    focus.set(false);
    app.assert_inspected(None);
    assert_eq!(
        evaluate_drawer_key(
            InputMode::Normal,
            &Key::Enter,
            Modifiers::empty(),
            false,
            None,
            None
        ),
        DrawerKeyAction::Ignore
    );

    assert!(app.key(Key::Enter));
    let terminal = find(&app.dom, &[("data-view", "terminal"), ("type", "button")])
        .unwrap()
        .element_id(&app.dom);
    let close = by_id(&app.dom, "drawer-close").element_id(&app.dom);
    for target in [terminal, close] {
        assert_activation_guard(&mut app, target, Some(FIRST));
    }

    app.click(project);
    assert!(find(&app.dom, &[("id", "project-menu")]).is_some());
    assert!(press(&mut app.dom, project, Key::Escape));
    assert!(find(&app.dom, &[("id", "project-menu")]).is_none());
    app.assert_inspected(Some(FIRST));

    assert!(app.key(Key::Character("n".into())));
    assert!(find(&app.dom, &[("role", "dialog")]).is_some());
    assert!(app.key(Key::Escape));
    assert!(find(&app.dom, &[("role", "dialog")]).is_none());
    app.assert_inspected(Some(FIRST));

    drop(app);
    control.shutdown().await;

    let (_dir, endpoint) = private_endpoint();
    let (mut unselected, control) = MountedApp::hydrate(&endpoint, None).await;
    let open = by_id(&unselected.dom, "open-project-empty").element_id(&unselected.dom);
    assert_activation_guard(&mut unselected, open, None);
    drop(unselected);
    control.shutdown().await;
}

#[component]
fn DrawerFixture(ticket: TaskTicket, slots: bool) -> Element {
    let snapshot = use_signal(|| None::<Vt100Snapshot>);
    let status = use_signal(|| ViewportStreamStatus::Connecting);
    let mut view = use_signal(DrawerView::default);
    rsx! {
        InspectionDrawer {
            ticket_id: ticket.id.clone(),
            ticket: Some(ticket),
            endpoint: OsString::new(),
            mode: InputMode::Normal,
            snapshot,
            stream_status: status,
            view: view(),
            on_view_change: move |next| view.set(next),
            on_close: |_| {},
            daemon_connected: true,
            body: slots.then(|| rsx! { div { id: "custom-body", "Terminal content" } }),
            footer: slots.then(|| rsx! { div { id: "custom-footer", "Footer content" } }),
        }
    }
}

fn drawer_fixture(ticket: TaskTicket, slots: bool) -> VirtualDom {
    let mut dom = VirtualDom::new_with_props(DrawerFixture, DrawerFixtureProps { ticket, slots });
    dom.rebuild_to_vec();
    dom
}

#[test]
fn toolbar_exposes_ticket_mode_and_view_tabs_and_drawer_accepts_slots() {
    let mut ticket = working_ticket(1);
    assert_eq!(worktree_display(&ticket), "Worktree unavailable");
    let dom = drawer_fixture(ticket.clone(), false);
    assert_eq!(
        by_id(&dom, "drawer-path").attr("title"),
        Some("Worktree unavailable")
    );

    let path = if cfg!(windows) {
        r"C:\worktrees\first"
    } else {
        "/worktrees/first"
    };
    ticket.worktree_path = Some(path.into());
    assert_eq!(worktree_display(&ticket), path);
    let mut dom = drawer_fixture(ticket.clone(), false);
    assert_eq!(by_id(&dom, "drawer-heading").attr("tabindex"), Some("-1"));
    for text in [
        "Inspection drawer",
        LaneBadgeKind::Working.label(),
        "T-001 · Ticket 1",
        path,
        InputMode::Normal.label(),
    ] {
        assert!(has_text(&dom, text), "missing {text}");
    }
    assert_eq!(
        by_id(&dom, "drawer-close").attr("aria-label"),
        Some("Close inspection drawer")
    );
    assert!(find(&dom, &[("role", "group"), ("aria-label", "Drawer layout")]).is_some());
    assert!(find(&dom, &[("id", "drawer-footer")]).is_none());

    for selected in DrawerView::ALL {
        let tab = find(
            &dom,
            &[("data-view", selected.data_view()), ("type", "button")],
        )
        .unwrap()
        .element_id(&dom);
        events::click(&dom, tab);
        flush(&mut dom);
        let panes = by_id(&dom, "drawer-panes");
        assert_eq!(panes.attr("class"), Some(selected.panes_class()));
        assert_eq!(panes.attr("data-view"), Some(selected.data_view()));
        for tab in DrawerView::ALL {
            assert!(has_text(&dom, tab.label()));
            let button = find(&dom, &[("data-view", tab.data_view()), ("type", "button")]).unwrap();
            assert_eq!(
                button.attr("aria-pressed"),
                Some(if tab == selected { "true" } else { "false" })
            );
        }
        assert_eq!(
            find(&dom, &[("id", "drawer-terminal-pane")]).is_some(),
            selected != DrawerView::Diff
        );
        assert_eq!(
            find(&dom, &[("id", "drawer-diff-pane")]).is_some(),
            selected != DrawerView::Terminal
        );
    }

    let custom = drawer_fixture(ticket, true);
    for (container, content) in [
        ("drawer-panes", "custom-body"),
        ("drawer-footer", "custom-footer"),
    ] {
        assert!(
            by_id(&custom, container)
                .find(&custom, &|node| node.attr("id") == Some(content))
                .is_some()
        );
    }
    assert!(find(&custom, &[("id", "drawer-terminal-pane")]).is_none());
}

#[tokio::test]
async fn drawer_survives_disconnect_and_same_project_replay_then_closes_on_project_switch() {
    let (_dir, endpoint) = private_endpoint();
    let viewport = RunningViewport::start(&endpoint);
    viewport.register(FIRST, "before-restart");
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    app.wait_for_snapshot("before-restart").await;
    control.shutdown().await;
    let status = app.inspection.stream_status;
    let connected = app.fleet.daemon_connected;
    render_until(&mut app.dom, |_| {
        !*connected.peek() && *status.peek() == ViewportStreamStatus::Idle
    })
    .await;
    app.assert_inspected(Some(FIRST));
    assert!(app.inspection.snapshot.peek().is_none());
    assert!(has_text(&app.dom, "Daemon disconnected"));
    viewport.shutdown().await;

    let viewport = RunningViewport::start(&endpoint);
    viewport.register(FIRST, "after-restart");
    let control = start_server(&endpoint, |events| {
        events
            .publish(project_event(
                Some(project_info("repo-a", "main")),
                vec![],
                1,
            ))
            .unwrap();
    });
    app.wait_for_snapshot("after-restart").await;
    assert!(app.fleet.tickets.peek().is_empty());
    app.assert_inspected(Some(FIRST));
    assert!(has_text(&app.dom, "Ticket unavailable"));

    control
        .events
        .publish_current_ticket(working_ticket(1))
        .unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, "T-001 · Ticket 1")).await;
    let clients = fill_remaining_slots(&endpoint).await;
    let queued = raw_subscriber(&endpoint, FIRST);
    tokio::pin!(queued);
    assert!(
        timeout(Duration::from_millis(50), &mut queued)
            .await
            .is_err()
    );

    control
        .events
        .publish(project_event(
            Some(project_info("repo-b", "main")),
            vec![],
            2,
        ))
        .unwrap();
    let inspected = app.inspection.inspected_ticket;
    let changed = timeout(
        SLOT_DEADLINE,
        render_until(&mut app.dom, |_| {
            inspected.peek().is_none() && *status.peek() == ViewportStreamStatus::Idle
        }),
    )
    .await;
    assert!(
        changed.is_ok(),
        "project switch did not clear the drawer (project: {:?}, inspected: {:?}, status: {:?})",
        app.fleet
            .project_snapshot
            .peek()
            .as_ref()
            .and_then(|snap| snap.project.as_ref().map(|p| &p.path)),
        &*inspected.peek(),
        &*status.peek()
    );
    // The drawer can be idle on its first render, while cancellation still needs a render turn.
    timeout(SLOT_DEADLINE, with_dom_work(&mut app.dom, queued))
        .await
        .expect("project switch must free the viewport slot");
    app.assert_inspected(None);

    drop(clients);
    drop(app);
    control.shutdown().await;
    viewport.shutdown().await;
}

#[tokio::test]
async fn unmount_releases_viewport_slot_without_an_explicit_close() {
    let (_dir, endpoint) = private_endpoint();
    let viewport = RunningViewport::start(&endpoint);
    viewport.register(FIRST, "mounted");
    let (mut app, control) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    app.wait_for_snapshot("mounted").await;

    let clients = fill_remaining_slots(&endpoint).await;
    let queued = raw_subscriber(&endpoint, FIRST);
    tokio::pin!(queued);
    assert!(
        timeout(Duration::from_millis(50), &mut queued)
            .await
            .is_err()
    );
    drop(app.dom);
    timeout(SLOT_DEADLINE, queued)
        .await
        .expect("dropping the VDOM must free the viewport slot");

    drop(clients);
    control.shutdown().await;
    viewport.shutdown().await;
}

#[test]
fn css_covers_the_drawer_split_and_bounded_board() {
    for classes in [
        DRAWER_SHELL_CLASS,
        DRAWER_TOOLBAR_CLASS,
        DRAWER_CLOSE_BUTTON_CLASS,
        DRAWER_VIEW_GROUP_CLASS,
        DRAWER_VIEW_TAB_CLASS,
        DRAWER_MODE_BADGE_CLASS,
        DRAWER_PANES_SPLIT_CLASS,
        DRAWER_PANES_SINGLE_CLASS,
        DRAWER_PLACEHOLDER_PANE_CLASS,
        DRAWER_DIFF_PLACEHOLDER_CLASS,
        DRAWER_FOOTER_CLASS,
        WORKSPACE_CLOSED_CLASS,
        WORKSPACE_SPLIT_CLASS,
        BOARD_SCROLL_CLASS,
    ] {
        for class in classes.split_ascii_whitespace() {
            css::assert_class(class);
        }
    }
}
