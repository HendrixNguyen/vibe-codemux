use std::{
    any::Any,
    cell::{Cell, RefCell},
    ffi::{OsStr, OsString},
    future::Future,
    pin::Pin,
    rc::Rc,
    time::{Duration, Instant},
};

use core_protocol::{
    KeybindingsLoadResult, LayoutConfigLoadResult, TaskTicket, TicketLane,
    VIEWPORT_LINKS_CAPABILITY, Vt100Snapshot,
};
use dioxus::{
    core::{
        AttributeValue, DynamicNode, ElementId, Mutations, ScopeId, TemplateAttribute,
        TemplateNode, VNode,
    },
    events::{HasKeyboardData, MountedResult, RenderedElementBacking},
    prelude::*,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    time::{sleep, timeout},
};
use ui_app::{
    App, ControlEndpoint,
    chrome::InputMode,
    clipboard::{ClipboardAccess, ClipboardError, ClipboardService, SelectionReader},
    fleet_state::FleetUiState,
    inspection_drawer::InspectionContext,
    layout_split::LayoutStorage,
    shell::{WORKSPACE_CLOSED_CLASS, WORKSPACE_SPLIT_CLASS},
    viewport_stream::{ViewportStreamStatus, viewport_endpoint},
};

use super::{
    events,
    ipc::{DEADLINE, TestServer, project_event, project_info, start_server, ticket},
};

#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

pub fn working_ticket(number: usize) -> TaskTicket {
    ticket(
        number,
        TicketLane::Working {
            activity_summary: None,
        },
    )
}

pub struct MockViewport {
    #[cfg(unix)]
    listener: UnixListener,
    #[cfg(windows)]
    endpoint: OsString,
    #[cfg(windows)]
    listener: NamedPipeServer,
}

impl MockViewport {
    pub fn bind(control_endpoint: &OsStr) -> Self {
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

    pub async fn accept(&mut self) -> impl AsyncRead + AsyncWrite + Unpin + use<> {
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

    pub async fn subscriber(&mut self, id: &str) -> impl AsyncRead + AsyncWrite + Unpin + use<> {
        let mut client = BufReader::new(timeout(DEADLINE, self.accept()).await.unwrap());
        let mut handshake = String::new();
        timeout(DEADLINE, client.read_line(&mut handshake))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            handshake,
            format!("{}{id}\n", char::from(VIEWPORT_LINKS_CAPABILITY))
        );
        client
            .write_all(&[VIEWPORT_LINKS_CAPABILITY])
            .await
            .unwrap();
        client
    }
}

pub fn snapshot_text(snapshot: Option<&Vt100Snapshot>) -> String {
    snapshot
        .into_iter()
        .flat_map(|frame| frame.rows.iter().flatten())
        .map(|run| run.text.as_str())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

pub fn flush(dom: &mut VirtualDom) {
    render_twice(dom);
}

fn render_twice(dom: &mut VirtualDom) -> [Mutations; 2] {
    [dom.render_immediate_to_vec(), dom.render_immediate_to_vec()]
}

pub async fn with_dom_work<T>(dom: &mut VirtualDom, future: impl Future<Output = T>) -> T {
    tokio::pin!(future);
    loop {
        tokio::select! {
            result = &mut future => return result,
            () = dom.wait_for_work() => flush(dom),
        }
    }
}

pub async fn render_until(dom: &mut VirtualDom, ready: impl Fn(&VirtualDom) -> bool) {
    render_until_with(dom, ready, flush).await;
}

pub async fn render_until_with(
    dom: &mut VirtualDom,
    ready: impl Fn(&VirtualDom) -> bool,
    render: impl FnMut(&mut VirtualDom),
) {
    render_until_with_deadline(
        dom,
        DEADLINE,
        "App did not reach the expected viewport state",
        ready,
        render,
    )
    .await;
}

#[allow(dead_code)]
pub async fn render_until_measured(
    dom: &mut VirtualDom,
    deadline: Duration,
    condition: &str,
    ready: impl Fn(&VirtualDom) -> bool,
) -> (Duration, [Mutations; 2]) {
    render_until_with_deadline(
        dom,
        deadline,
        &format!("timed out waiting for {condition}"),
        ready,
        |dom| {
            let started = Instant::now();
            let edits = render_twice(dom);
            (started.elapsed(), edits)
        },
    )
    .await
}

async fn render_until_with_deadline<T>(
    dom: &mut VirtualDom,
    deadline: Duration,
    failure: &str,
    ready: impl Fn(&VirtualDom) -> bool,
    mut render: impl FnMut(&mut VirtualDom) -> T,
) -> T {
    timeout(deadline, async {
        loop {
            let rendered = render(dom);
            if ready(dom) {
                return rendered;
            }
            // Context signals may change after the components that render them unmount.
            tokio::select! {
                () = dom.wait_for_work() => {}
                () = sleep(Duration::from_millis(5)) => {}
            }
        }
    })
    .await
    .expect(failure)
}

#[derive(Clone, Copy)]
pub struct DomNode<'a> {
    vnode: &'a VNode,
    node: &'a TemplateNode,
}

impl<'a> DomNode<'a> {
    fn attributes(self) -> &'static [TemplateAttribute] {
        match self.node {
            TemplateNode::Element { attrs, .. } => attrs,
            _ => &[],
        }
    }

    fn dynamic_attr(self, id: usize, name: &str) -> Option<&'a AttributeValue> {
        self.vnode.dynamic_attrs[id]
            .iter()
            .find(|attr| attr.name == name)
            .map(|attr| &attr.value)
    }

    pub fn attr(self, name: &str) -> Option<&'a str> {
        self.attributes().iter().find_map(|attr| match attr {
            TemplateAttribute::Static {
                name: key, value, ..
            } if name == *key => Some(*value),
            TemplateAttribute::Dynamic { id } => match self.dynamic_attr(*id, name)? {
                AttributeValue::Text(value) => Some(value.as_str()),
                _ => None,
            },
            _ => None,
        })
    }

    #[allow(dead_code)]
    pub fn bool_attr(self, name: &str) -> Option<bool> {
        self.attributes().iter().find_map(|attr| match attr {
            TemplateAttribute::Dynamic { id } => match self.dynamic_attr(*id, name)? {
                AttributeValue::Bool(value) => Some(*value),
                _ => None,
            },
            _ => None,
        })
    }

    pub fn element_id(self, dom: &VirtualDom) -> ElementId {
        self.attributes()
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

    pub fn find(self, dom: &'a VirtualDom, matches: &impl Fn(Self) -> bool) -> Option<Self> {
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

pub fn find<'a>(dom: &'a VirtualDom, attrs: &[(&str, &str)]) -> Option<DomNode<'a>> {
    find_in_vnode(dom.base_scope().root_node(), dom, &|node| {
        attrs
            .iter()
            .all(|(name, value)| node.attr(name) == Some(*value))
    })
}

pub fn by_id<'a>(dom: &'a VirtualDom, id: &str) -> DomNode<'a> {
    find(dom, &[("id", id)]).unwrap_or_else(|| panic!("missing #{id}"))
}

pub fn has_text(dom: &VirtualDom, expected: &str) -> bool {
    find_in_vnode(dom.base_scope().root_node(), dom, &|node| {
        node.text() == Some(expected)
    })
    .is_some()
}

pub fn canvas_has_text(dom: &VirtualDom, expected: &str) -> bool {
    find(dom, &[("id", "vt100-terminal-canvas")])
        .and_then(|canvas| {
            canvas.find(dom, &|node| {
                node.text().is_some_and(|text| text.trim_end() == expected)
            })
        })
        .is_some()
}

#[derive(Clone)]
pub struct KeyData {
    pub key: Key,
    pub modifiers: Modifiers,
    pub composing: bool,
    pub repeating: bool,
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

pub fn press(dom: &mut VirtualDom, target: ElementId, key: impl Into<KeyData>) -> bool {
    !dispatch_key(dom, target, key).default_action_enabled()
}

pub fn dispatch_key(
    dom: &mut VirtualDom,
    target: ElementId,
    key: impl Into<KeyData>,
) -> Event<dioxus::html::PlatformEventData> {
    let data = key.into();
    let payload: Box<dyn Fn() -> KeyboardData> = Box::new(move || KeyboardData::new(data.clone()));
    let event = events::dispatch(dom, target, "keydown", payload, true);
    flush(dom);
    event
}

#[allow(dead_code)]
pub const CANVAS: &str = "vt100-terminal-canvas";

#[allow(dead_code)]
pub fn dom_id(app: &MountedApp, id: &str) -> ElementId {
    by_id(&app.dom, id).element_id(&app.dom)
}

#[allow(dead_code)]
pub fn input_mode(app: &MountedApp) -> Signal<InputMode> {
    app.dom.in_scope(ScopeId::APP, consume_context)
}

#[allow(dead_code)]
pub fn check_consumed(app: &mut MountedApp, target: ElementId, key: impl Into<KeyData>) {
    let event = dispatch_key(&mut app.dom, target, key);
    assert!(!event.propagates());
    assert!(!event.default_action_enabled());
}

#[allow(dead_code)]
pub fn canvas_key(app: &mut MountedApp, key: impl Into<KeyData>) {
    check_consumed(app, dom_id(app, CANVAS), key);
}

#[derive(Clone, Default)]
pub struct FocusLog(pub Rc<Cell<usize>>);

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

#[allow(dead_code)]
#[derive(Clone)]
pub struct RectElementBacking(pub Rc<Cell<dioxus::html::geometry::PixelsRect>>);

impl RenderedElementBacking for RectElementBacking {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn get_client_rect(
        &self,
    ) -> Pin<Box<dyn Future<Output = MountedResult<dioxus::html::geometry::PixelsRect>>>> {
        let rect = self.0.get();
        Box::pin(async move { Ok(rect) })
    }
}

#[derive(Clone, Default)]
pub struct MemoryClipboard(Rc<RefCell<Option<String>>>);

impl MemoryClipboard {
    pub fn service(&self) -> ClipboardService {
        ClipboardService::from_access(self.clone())
    }

    pub fn text(&self) -> Option<String> {
        self.0.borrow().clone()
    }

    pub fn set(&self, text: Option<String>) {
        self.0.replace(text);
    }
}

impl ClipboardAccess for MemoryClipboard {
    fn read_text(&self) -> Result<Option<String>, ClipboardError> {
        Ok(self.text())
    }

    fn write_text(&self, text: &str) -> Result<(), ClipboardError> {
        self.set(Some(text.into()));
        Ok(())
    }
}

pub fn empty_selection() -> SelectionReader {
    SelectionReader::from_fn(|| std::future::ready(None))
}

pub struct MountedApp {
    pub dom: VirtualDom,
    pub inspection: InspectionContext,
    pub fleet: FleetUiState,
    pub workspace: ElementId,
    pub focus: FocusLog,
}

impl MountedApp {
    pub fn mount(endpoint: OsString) -> Self {
        Self::mount_with_context(endpoint, |_| {})
    }

    pub fn mount_with_context(
        endpoint: OsString,
        provide_context: impl FnOnce(&mut VirtualDom),
    ) -> Self {
        let mut dom = VirtualDom::new(App);
        dom.provide_root_context(ControlEndpoint(endpoint));
        dom.provide_root_context(KeybindingsLoadResult::default());
        dom.provide_root_context(LayoutStorage::from_fns(
            LayoutConfigLoadResult::default,
            |_| Ok(()),
        ));
        dom.provide_root_context(MemoryClipboard::default().service());
        dom.provide_root_context(empty_selection());
        provide_context(&mut dom);
        dom.rebuild_to_vec();
        let workspace = by_id(&dom, "workspace-shell").element_id(&dom);
        let focus = FocusLog::default();
        mount_element(&dom, workspace, focus.clone());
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

    pub async fn hydrate(endpoint: &OsStr, project: Option<&str>) -> (Self, TestServer) {
        let server = start_server(endpoint, |events| seed_project(events, project));
        (Self::connect(endpoint).await, server)
    }

    pub async fn connect(endpoint: &OsStr) -> Self {
        Self::mount(endpoint.to_os_string()).wait_connected().await
    }

    #[allow(dead_code)]
    pub async fn connect_with(
        endpoint: &OsStr,
        keybindings: KeybindingsLoadResult,
        clipboard: ClipboardService,
        selection: SelectionReader,
    ) -> Self {
        Self::mount_with_context(endpoint.to_os_string(), |dom| {
            dom.provide_root_context(keybindings);
            dom.provide_root_context(clipboard);
            dom.provide_root_context(selection);
        })
        .wait_connected()
        .await
    }

    async fn wait_connected(mut self) -> Self {
        let fleet = self.fleet;
        render_until(&mut self.dom, |dom| {
            fleet.project_ready()
                && fleet.tickets.peek().len() == 2
                && find(dom, &[("type", "button"), ("aria-current", "true")]).is_some()
        })
        .await;
        self
    }

    pub fn row(&self, id: &str) -> ElementId {
        find(&self.dom, &[("data-ticket-id", id), ("type", "button")])
            .expect("ticket row")
            .element_id(&self.dom)
    }

    pub fn click(&mut self, target: ElementId) {
        events::click(&self.dom, target);
        flush(&mut self.dom);
    }

    pub fn click_row(&mut self, id: &str) {
        self.click(self.row(id));
    }

    pub fn key(&mut self, key: Key) -> bool {
        press(&mut self.dom, self.workspace, key)
    }

    pub fn assert_inspected(&self, ticket_id: Option<&str>) {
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

    pub async fn wait_for_snapshot(&mut self, text: &str) {
        let inspection = self.inspection.clone();
        render_until(&mut self.dom, |_| {
            *inspection.stream_status.peek() == ViewportStreamStatus::Live
                && snapshot_text(inspection.snapshot.peek().as_ref()) == text
        })
        .await;
    }
}

pub fn mount_element(dom: &VirtualDom, target: ElementId, log: FocusLog) {
    let payload: Box<dyn Fn() -> MountedData> = Box::new(move || MountedData::new(log.clone()));
    events::dispatch(dom, target, "mounted", payload, false);
}

pub fn seed_project(events: &daemon::local_ipc::EventPublisher, project: Option<&str>) {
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
}
