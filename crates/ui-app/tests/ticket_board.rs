use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

use core_protocol::{
    ClientRequest, ControlReply, HookEvent, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
use daemon::local_ipc::viewport::ViewportRegistry;
use daemon::local_ipc::{EventPublisher, IpcServer, RoutedRequest};
use daemon::ticket_session::{SessionOptions, TicketSession};
use dioxus::core::{AttributeValue, DynamicNode, Mutation, TemplateAttribute, TemplateNode, VNode};
use dioxus::prelude::*;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use ui_app::ControlEndpoint;
use ui_app::badges::{FAILED_TEXT, LaneBadgeKind};
use ui_app::fleet_state::{FleetUiState, use_fleet_ui_state};
use ui_app::ticket_board::{
    ActiveLane, BOARD_SCROLL_CLASS, BoardView, TICKET_ITEM_CLASS, TicketBoard, TicketRowProps,
    toggle_collapsed,
};

type Tickets = BTreeMap<String, TaskTicket>;
const ALL_IDS: [&str; 5] = ["T-4", "T-3", "T-2", "T-1", "T-5"];
const DEADLINE: Duration = Duration::from_secs(15);

fn working() -> TicketLane {
    TicketLane::Working {
        activity_summary: None,
    }
}

fn review() -> TicketLane {
    TicketLane::InReview {
        verifier: "cargo test".into(),
        attempt: 1,
    }
}

fn needs_you() -> TicketLane {
    TicketLane::NeedsYou {
        reason: "Approval".into(),
        prompt_id: None,
        pending_command: None,
    }
}

fn fixture() -> Tickets {
    [
        ("T-1", TicketLane::ReadyToMerge),
        ("T-2", working()),
        ("T-3", review()),
        ("T-4", needs_you()),
        (
            "T-5",
            TicketLane::Failed {
                error: "Worker failed".into(),
            },
        ),
        ("T-6", TicketLane::Merged),
    ]
    .into_iter()
    .map(|(id, lane)| {
        (
            id.into(),
            TaskTicket {
                id: id.into(),
                parent_id: None,
                title: format!("Fixture {id}"),
                harness_id: "fixture".into(),
                branch_name: "fixture".into(),
                worktree_path: None,
                lane,
                diff: TicketDiff {
                    added: 0,
                    removed: 0,
                    files_changed: 0,
                },
                telemetry: TicketTelemetry {
                    cost_usd: 0.0,
                    cache_hit_ratio: 0.0,
                },
            },
        )
    })
    .collect()
}

#[test]
fn board_order_counters_and_filters_cover_all_six_variants() {
    let board = BoardView::from_tickets(&fixture());
    assert_eq!(
        board.lanes(None).collect::<Vec<_>>(),
        [
            ActiveLane::NeedsYou,
            ActiveLane::InReview,
            ActiveLane::Working,
            ActiveLane::ReadyToMerge
        ],
    );
    for (lane, id) in ActiveLane::ORDER.into_iter().zip(ALL_IDS) {
        assert_eq!(board.tickets(lane), [id]);
        assert_eq!(board.lanes(Some(lane)).collect::<Vec<_>>(), [lane]);
        assert!(board.failures(Some(lane)).is_empty());
    }
    assert_eq!(board.failures(None), ["T-5"]);
    assert_eq!(board.total(), 5);
}

#[test]
fn visible_ticket_ids_tracks_filter_and_collapse_order() {
    let board = BoardView::from_tickets(&fixture());
    let mut collapsed = [false; 4];
    assert_eq!(board.visible_ticket_ids(None, collapsed), ALL_IDS);
    toggle_collapsed(&mut collapsed, ActiveLane::NeedsYou);
    assert_eq!(board.visible_ticket_ids(None, collapsed), ALL_IDS[1..]);
    let filter = Some(ActiveLane::Working);
    assert_eq!(board.visible_ticket_ids(filter, collapsed), ["T-2"]);
    toggle_collapsed(&mut collapsed, ActiveLane::Working);
    assert!(board.visible_ticket_ids(filter, collapsed).is_empty());
}

#[test]
fn board_view_changes_only_on_lane_membership_changes() {
    let mut tickets = fixture();
    let before = BoardView::from_tickets(&tickets);
    tickets.get_mut("T-2").unwrap().diff.added = 3;
    assert_eq!(BoardView::from_tickets(&tickets), before);
    tickets.get_mut("T-2").unwrap().title = "Updated title".into();
    assert_eq!(BoardView::from_tickets(&tickets), before);

    let mut previous = before;
    for (from, to, lane) in [
        (ActiveLane::Working, ActiveLane::InReview, review()),
        (ActiveLane::InReview, ActiveLane::NeedsYou, needs_you()),
    ] {
        tickets.get_mut("T-2").unwrap().lane = lane;
        let board = BoardView::from_tickets(&tickets);
        assert_ne!(board, previous);
        assert!(!board.tickets(from).iter().any(|id| id == "T-2"));
        assert_eq!(board.tickets(to).first().unwrap(), "T-2");
        assert_eq!(board.total(), 5);
        previous = board;
    }
}

#[derive(Clone, Default)]
struct Probe {
    fixture: Tickets,
    custom_rows: bool,
    tickets: Rc<Cell<Option<Signal<Tickets>>>>,
    filter: Rc<Cell<Option<Signal<Option<ActiveLane>>>>>,
    collapsed: Rc<Cell<Option<Signal<[bool; 4]>>>>,
    visible: Rc<RefCell<Vec<Vec<String>>>>,
    fleet: Rc<Cell<Option<FleetUiState>>>,
}

fn fixture_board() -> Element {
    let probe = use_context::<Probe>();
    let tickets = use_signal(|| probe.fixture.clone());
    probe.tickets.set(Some(tickets));
    rsx! { TestBoard { tickets } }
}

fn ipc_board() -> Element {
    let fleet = use_fleet_ui_state(use_context::<ControlEndpoint>().0);
    use_context::<Probe>().fleet.set(Some(fleet));
    rsx! { TestBoard { tickets: fleet.tickets } }
}

#[component]
fn TestBoard(tickets: ReadSignal<Tickets>) -> Element {
    let probe = use_context::<Probe>();
    let filter = use_signal(|| None);
    let collapsed = use_signal(|| [false; 4]);
    let mut selected_ticket = use_signal(|| Some("T-2".to_owned()));
    probe.filter.set(Some(filter));
    probe.collapsed.set(Some(collapsed));
    let render_row = probe.custom_rows.then(|| Callback::new(|row: TicketRowProps| {
        let ticket = row.tickets.read();
        let title = &ticket[&row.ticket_id].title;
        let selected = row.selected_ticket.read().as_deref() == Some(row.ticket_id.as_str());
        rsx! {
            li {
                "data-custom-row": "{row.ticket_id}",
                "aria-current": "{selected}",
                button { onclick: move |_| row.on_select.call(row.ticket_id.clone()), "{title}" }
            }
        }
    }));

    rsx! {
        TicketBoard {
            tickets,
            selected_ticket,
            on_select: move |id| selected_ticket.set(Some(id)),
            filter,
            collapsed,
            on_visible_change: move |ids| probe.visible.borrow_mut().push(ids),
            render_row,
        }
    }
}

fn mount(mut dom: VirtualDom, probe: &Probe) -> VirtualDom {
    dom.provide_root_context(probe.clone());
    let _ = dom.rebuild_to_vec();
    render(&mut dom);
    dom
}

fn render(dom: &mut VirtualDom) {
    let _ = dom.render_immediate_to_vec();
    // Dioxus schedules effects after the render that changes their dependencies.
    let _ = dom.render_immediate_to_vec();
}

fn mount_fixture(custom_rows: bool) -> (VirtualDom, Probe) {
    let probe = Probe {
        fixture: fixture(),
        custom_rows,
        ..Probe::default()
    };
    (mount(VirtualDom::new(fixture_board), &probe), probe)
}

impl Probe {
    fn assert_visible(&self, ids: &[&str]) {
        assert_eq!(self.visible.borrow().last().unwrap(), ids);
    }
}

// Read the mounted tree, including template text and attributes, after each diff.
#[derive(Debug, Default)]
struct Node {
    tag: &'static str,
    attrs: BTreeMap<&'static str, String>,
    children: Vec<Node>,
    text: String,
}

impl Node {
    fn snapshot(dom: &VirtualDom) -> Self {
        Self {
            children: Self::roots(dom, dom.base_scope().root_node()),
            ..Self::default()
        }
    }

    fn roots(dom: &VirtualDom, vnode: &VNode) -> Vec<Self> {
        vnode
            .template
            .roots
            .iter()
            .flat_map(|node| Self::resolve(dom, vnode, node))
            .collect()
    }

    fn resolve(dom: &VirtualDom, vnode: &VNode, node: &TemplateNode) -> Vec<Self> {
        let node = match node {
            TemplateNode::Text { text } => Self {
                text: (*text).to_owned(),
                ..Self::default()
            },
            TemplateNode::Element {
                tag,
                attrs,
                children,
                ..
            } => {
                let mut resolved = Self {
                    tag,
                    children: children
                        .iter()
                        .flat_map(|child| Self::resolve(dom, vnode, child))
                        .collect(),
                    ..Self::default()
                };
                for attr in *attrs {
                    match *attr {
                        TemplateAttribute::Static { name, value, .. } => {
                            resolved.attrs.insert(name, value.to_owned());
                        }
                        TemplateAttribute::Dynamic { id } => {
                            for attr in &vnode.dynamic_attrs[id] {
                                let value = match &attr.value {
                                    AttributeValue::Text(value) => value.clone(),
                                    AttributeValue::Bool(value) => value.to_string(),
                                    _ => continue,
                                };
                                resolved.attrs.insert(attr.name, value);
                            }
                        }
                    }
                }
                resolved
            }
            TemplateNode::Dynamic { id } => match &vnode.dynamic_nodes[*id] {
                DynamicNode::Text(text) => Self {
                    text: text.value.clone(),
                    ..Self::default()
                },
                DynamicNode::Fragment(nodes) => {
                    return nodes
                        .iter()
                        .flat_map(|node| Self::roots(dom, node))
                        .collect();
                }
                DynamicNode::Component(component) => {
                    let scope = component
                        .mounted_scope(*id, vnode, dom)
                        .expect("mounted component");
                    return Self::roots(dom, scope.root_node());
                }
                DynamicNode::Placeholder(_) => return vec![],
            },
        };
        vec![node]
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }

    fn find(&self, name: &str, value: &str) -> Option<&Self> {
        if self.attr(name) == Some(value) {
            return Some(self);
        }
        self.children.iter().find_map(|node| node.find(name, value))
    }

    fn find_tag(&self, tag: &str) -> Option<&Self> {
        if self.tag == tag {
            return Some(self);
        }
        self.children.iter().find_map(|node| node.find_tag(tag))
    }

    fn text(&self) -> String {
        self.children
            .iter()
            .fold(self.text.clone(), |mut text, child| {
                text.push_str(&child.text());
                text
            })
    }

    fn classes<'a>(&'a self, classes: &mut Vec<&'a str>) {
        classes.extend(self.attr("class"));
        for child in &self.children {
            child.classes(classes);
        }
    }

    fn lane_list(&self, lane: ActiveLane) -> Option<&Self> {
        self.find("id", &format!("ticket-lane-{}", lane.index()))
    }

    fn lane_header(&self, lane: ActiveLane) -> &Self {
        self.find("aria-controls", &format!("ticket-lane-{}", lane.index()))
            .unwrap()
    }

    fn assert_lane_count(&self, lane: ActiveLane, count: usize) {
        let counter = self.lane_header(lane).children.last().unwrap();
        assert_eq!(counter.text(), count.to_string());
    }
}

#[test]
fn ticket_updates_row_then_moves_to_top_priority_lane() {
    let mut fixture = fixture();
    fixture.get_mut("T-1").unwrap().lane = working();
    fixture.retain(|id, _| id == "T-1" || id == "T-3");
    let probe = Probe {
        fixture,
        ..Probe::default()
    };
    let mut dom = mount(VirtualDom::new(fixture_board), &probe);
    probe.assert_visible(&["T-3", "T-1"]);
    let before = Node::snapshot(&dom);
    before.assert_lane_count(ActiveLane::NeedsYou, 0);
    before.assert_lane_count(ActiveLane::Working, 1);

    let mut tickets = probe.tickets.get().unwrap();
    tickets.write().get_mut("T-1").unwrap().title = "Updated title".into();
    let edits = dom.render_immediate_to_vec().edits;
    assert!(
        matches!(edits.as_slice(), [Mutation::SetText { value, .. }] if value == "Updated title"),
        "metadata update edited more than the ticket title: {edits:?}",
    );
    assert_eq!(probe.visible.borrow().len(), 1);

    tickets.write().get_mut("T-1").unwrap().lane = needs_you();
    render(&mut dom);
    let after = Node::snapshot(&dom);
    let top = after.lane_list(ActiveLane::NeedsYou).unwrap();
    assert!(top.text().contains("Updated title"));
    assert!(top.find("class", TICKET_ITEM_CLASS).is_some());
    assert!(
        !after
            .lane_list(ActiveLane::Working)
            .unwrap()
            .text()
            .contains("T-1")
    );
    after.assert_lane_count(ActiveLane::NeedsYou, 1);
    after.assert_lane_count(ActiveLane::Working, 0);
    probe.assert_visible(&["T-1", "T-3"]);
    assert_eq!(probe.visible.borrow().len(), 2);
}

#[test]
fn lane_sections_render_spec_indicators_and_failed_alert() {
    let (dom, _) = mount_fixture(false);
    let board = Node::snapshot(&dom);
    for (lane, indicator) in [
        (ActiveLane::NeedsYou, "motion-safe:animate-pulse"),
        (ActiveLane::InReview, "motion-safe:animate-spin"),
        (ActiveLane::Working, "motion-safe:animate-pulse"),
        (ActiveLane::ReadyToMerge, "✓"),
    ] {
        let header = board.lane_header(lane);
        let mut classes = Vec::new();
        header.classes(&mut classes);
        assert!(
            classes
                .iter()
                .any(|class| class.contains(lane.badge().color()))
        );
        assert!(
            header.text().contains(indicator)
                || classes.iter().any(|class| class.contains(indicator))
        );
    }

    let failed = board
        .find("aria-labelledby", "ticket-board-failed")
        .unwrap();
    let mut classes = Vec::new();
    failed.classes(&mut classes);
    assert!(
        classes
            .iter()
            .any(|class| class.contains(LaneBadgeKind::Failed.color()))
    );
    assert!(
        classes
            .iter()
            .any(|class| class.split_whitespace().any(|token| token == FAILED_TEXT))
    );
    assert!(failed.text().contains("⚠"));
    assert!(failed.text().contains("Worker failed"));
    assert!(!board.text().contains("Fixture T-6"));
}

fn assert_filter_buttons(board: &Node, selected: Option<ActiveLane>, counts: [usize; 5]) {
    let bar = board.find("aria-label", "Filter tickets by lane").unwrap();
    let options = std::iter::once(None).chain(ActiveLane::ORDER.map(Some));
    assert_eq!(bar.children.len(), counts.len());
    for ((button, lane), count) in bar.children.iter().zip(options).zip(counts) {
        let label = lane.map_or("All", ActiveLane::label);
        assert_eq!(button.tag, "button");
        assert_eq!(button.text(), format!("{label} {count}"));
        assert_eq!(
            button.attr("aria-pressed"),
            Some(if lane == selected { "true" } else { "false" })
        );
    }
}

#[test]
fn lane_filter_bar_switches_filters_and_preserves_counts() {
    let (mut dom, probe) = mount_fixture(false);
    let mut filter = probe.filter.get().unwrap();
    for (selected, ids) in [
        (None, ALL_IDS.as_slice()),
        (Some(ActiveLane::Working), &["T-2"]),
        (Some(ActiveLane::NeedsYou), &["T-4"]),
        (None, ALL_IDS.as_slice()),
    ] {
        filter.set(selected);
        render(&mut dom);
        let board = Node::snapshot(&dom);
        assert_filter_buttons(&board, selected, [5, 1, 1, 1, 1]);
        for lane in ActiveLane::ORDER {
            assert_eq!(
                board.lane_list(lane).is_some(),
                selected.is_none_or(|active| active == lane)
            );
        }
        assert_eq!(
            board.find("id", "ticket-board-failed").is_some(),
            selected.is_none()
        );
        probe.assert_visible(ids);
    }
    assert_eq!(probe.visible.borrow().len(), 4);
}

#[test]
fn lane_section_collapses_and_expands_rows() {
    let (mut dom, probe) = mount_fixture(false);
    let lane = ActiveLane::NeedsYou;
    let mut collapsed = probe.collapsed.get().unwrap();
    for (index, expanded) in [true, false, true].into_iter().enumerate() {
        if index != 0 {
            toggle_collapsed(&mut collapsed.write(), lane);
            render(&mut dom);
        }
        let board = Node::snapshot(&dom);
        let header = board.lane_header(lane);
        let list = board.lane_list(lane).unwrap();
        assert_eq!(list.tag, "ul");
        assert_eq!(
            header.attr("aria-expanded"),
            Some(if expanded { "true" } else { "false" })
        );
        assert!(header.text().starts_with(if expanded { '▾' } else { '▸' }));
        assert_eq!(list.attr("hidden") == Some("true"), !expanded);
        assert_eq!(list.find("class", TICKET_ITEM_CLASS).is_some(), expanded);
        probe.assert_visible(if expanded { &ALL_IDS } else { &ALL_IDS[1..] });
    }
    assert_eq!(probe.visible.borrow().len(), 3);
}

#[test]
fn custom_row_slot_and_horizontal_scroll_container() {
    let (dom, probe) = mount_fixture(true);
    let board = Node::snapshot(&dom);
    let table = board.find("aria-label", "Ticket table").unwrap();
    assert_eq!(table.tag, "section");
    assert_eq!(table.attr("class"), Some(BOARD_SCROLL_CLASS));
    for overflow in ["overflow-x-auto", "overflow-y-auto"] {
        assert!(
            BOARD_SCROLL_CLASS
                .split_whitespace()
                .any(|class| class == overflow)
        );
    }
    for id in ALL_IDS {
        let row = table.find("data-custom-row", id).unwrap();
        assert_eq!(row.text(), format!("Fixture {id}"));
        assert_eq!(
            row.attr("aria-current"),
            Some(if id == "T-2" { "true" } else { "false" })
        );
    }
    probe.assert_visible(&ALL_IDS);
}

#[test]
fn fleet_css_covers_ticket_board_and_arrival_animation() {
    let css = include_str!("../assets/fleet.css");
    assert!(css.contains("@media (prefers-reduced-motion:no-preference){.ticket-lane-item{animation:ticket-lane-enter .16s ease-out}}"));
    assert!(css.contains("@keyframes ticket-lane-enter"));

    let (dom, _) = mount_fixture(false);
    let board = Node::snapshot(&dom);
    let mut classes = vec![BOARD_SCROLL_CLASS, TICKET_ITEM_CLASS, FAILED_TEXT];
    board.classes(&mut classes);
    let css = css.replace('\\', "");
    for token in classes.into_iter().flat_map(str::split_whitespace) {
        // Pseudo-class and attribute variants append their condition to the selector.
        let selector = format!(".{token}");
        assert!(
            css.match_indices(&selector).any(|(index, _)| {
                css[index + selector.len()..].starts_with(['{', ':', '[', ','])
            }),
            "missing selector for {token}",
        );
    }
    assert!(board.find_tag("style").is_none());
}

struct TestServer {
    _temp: TempDir,
    endpoint: OsString,
    events: EventPublisher,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
}

impl TestServer {
    fn start(requests: Option<mpsc::Sender<RoutedRequest>>) -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("afm29-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let temp = builder.tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = temp.path().join("ipc.sock").into_os_string();
        #[cfg(windows)]
        let endpoint: OsString = format!(
            r"\\.\pipe\afm29-{}-{}",
            std::process::id(),
            temp.path().file_name().unwrap().to_string_lossy(),
        )
        .into();
        let server = IpcServer::bind(&endpoint).unwrap();
        let events = server.publisher();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run_with_requests(shutdown(stopped), requests));
        Self {
            _temp: temp,
            endpoint,
            events,
            stop,
            task,
        }
    }

    fn mount(&self) -> (VirtualDom, Probe, FleetUiState) {
        let probe = Probe::default();
        let dom = VirtualDom::new(ipc_board);
        dom.provide_root_context(ControlEndpoint(self.endpoint.clone()));
        let dom = mount(dom, &probe);
        let state = probe.fleet.get().unwrap();
        (dom, probe, state)
    }

    async fn shutdown(self) {
        self.stop.send(()).unwrap();
        join(self.task).await;
    }
}

async fn shutdown(signal: oneshot::Receiver<()>) {
    let _ = signal.await;
}

async fn join(task: JoinHandle<io::Result<()>>) {
    timeout(DEADLINE, task)
        .await
        .expect("task shutdown timed out")
        .unwrap()
        .unwrap();
}

async fn render_until(dom: &mut VirtualDom, mut ready: impl FnMut() -> bool) {
    timeout(DEADLINE, async {
        loop {
            render(dom);
            if ready() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("UI did not reach expected state");
}

#[tokio::test]
async fn ipc_publisher_hydrates_all_six_lanes_and_moves_ticket_live() {
    let server = TestServer::start(None);
    let mut tickets = fixture();
    for ticket in tickets.values() {
        server
            .events
            .publish_current_ticket(ticket.clone())
            .unwrap();
    }

    let (mut dom, probe, fleet) = server.mount();
    render_until(&mut dom, || *fleet.tickets.peek() == tickets).await;
    assert!(*fleet.daemon_connected.peek());
    let board = Node::snapshot(&dom);
    assert_filter_buttons(&board, None, [5, 1, 1, 1, 1]);
    assert!(board.text().contains("Worker failed"));
    assert!(!board.text().contains("Fixture T-6"));
    assert!(
        board
            .lane_list(ActiveLane::Working)
            .unwrap()
            .text()
            .contains("Fixture T-2")
    );
    probe.assert_visible(&ALL_IDS);

    let ticket = tickets.get_mut("T-2").unwrap();
    ticket.lane = needs_you();
    server
        .events
        .publish_current_ticket(ticket.clone())
        .unwrap();
    render_until(&mut dom, || *fleet.tickets.peek() == tickets).await;
    let board = Node::snapshot(&dom);
    assert!(
        board
            .lane_list(ActiveLane::NeedsYou)
            .unwrap()
            .text()
            .contains("Fixture T-2")
    );
    board.assert_lane_count(ActiveLane::Working, 0);
    board.assert_lane_count(ActiveLane::NeedsYou, 2);
    probe.assert_visible(&["T-2", "T-4", "T-3", "T-1", "T-5"]);
    assert!(*fleet.daemon_connected.peek());

    drop(dom);
    server.shutdown().await;
}

fn git(workspace: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(workspace)
        .args([
            "-c",
            "user.name=AFM-29 Test",
            "-c",
            "user.email=afm29@example.invalid",
            "-c",
            "core.hooksPath=.git/no-hooks",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn session_workspace() -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path();
    git(workspace, &["init", "--initial-branch=main", "--template="]);
    fs::write(workspace.join(".gitignore"), "/exit-now\n/finish-verify\n").unwrap();
    git(workspace, &["add", "--force", ".gitignore"]);
    git(
        workspace,
        &["commit", "--no-gpg-sign", "-m", "Fixture base"],
    );
    git(workspace, &["checkout", "-b", "fleet/t-29-fixture"]);

    let fleet = workspace.join(".fleet");
    fs::create_dir(&fleet).unwrap();
    #[cfg(unix)]
    let (binary, args, script, contents) = (
        "sh",
        &[][..],
        ".fleet/wait-file.sh",
        "for i in $(seq 1 600); do\n  [ -f \"$1\" ] && exit 0\n  sleep 0.1\ndone\nexit 1\n",
    );
    #[cfg(windows)]
    let (binary, args, script, contents) = (
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ][..],
        ".fleet/wait-file.ps1",
        "param([string]$Marker)\nfor ($i = 0; $i -lt 600; $i++) {\n  if (Test-Path -LiteralPath $Marker -PathType Leaf) { exit 0 }\n  Start-Sleep -Milliseconds 100\n}\nexit 1\n",
    );

    fs::write(workspace.join(script), contents).unwrap();
    let worker_args = args
        .iter()
        .copied()
        .chain([script, "exit-now"])
        .collect::<Vec<_>>();
    fs::write(fleet.join("harnesses.toml"), format!(
        "[harnesses.fixture]\nbinary = '{binary}'\ninteractive_args = {worker_args:?}\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n",
    )).unwrap();
    let verify = std::iter::once(binary)
        .chain(args.iter().copied())
        .chain([script, "finish-verify"])
        .collect::<Vec<_>>()
        .join(" ");
    fs::write(
        fleet.join("config.toml"),
        format!("base_branch = 'main'\nverify_cmd = '{verify}'\n"),
    )
    .unwrap();
    git(workspace, &["add", "--force", ".fleet"]);
    git(
        workspace,
        &[
            "commit",
            "--no-gpg-sign",
            "-m",
            "Fixture worker and verifier",
        ],
    );
    temp
}

#[tokio::test]
async fn daemon_stop_keeps_working_until_worker_exit_moves_to_in_review() {
    let workspace = session_workspace();
    let (commands, requests) = mpsc::channel(4);
    let server = TestServer::start(Some(commands.clone()));
    let session = TicketSession::start(
        &SessionOptions {
            workspace: workspace.path().to_owned(),
            ticket: "T-29".into(),
            harness: "fixture".into(),
        },
        ViewportRegistry::default(),
        &server.endpoint,
    )
    .unwrap();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(session.run(requests, server.events.clone(), shutdown(stopped)));
    let (mut dom, probe, fleet) = server.mount();

    let current_lane = || {
        fleet
            .tickets
            .peek()
            .get("T-29")
            .map(|ticket| ticket.lane.clone())
    };
    let assert_location = |dom: &VirtualDom, lane| {
        let board = Node::snapshot(dom);
        for active in ActiveLane::ORDER {
            board.assert_lane_count(active, usize::from(active == lane));
            assert_eq!(
                board.lane_list(active).unwrap().text().contains("T-29"),
                active == lane
            );
        }
        probe.assert_visible(&["T-29"]);
        board
    };
    render_until(&mut dom, || {
        matches!(current_lane(), Some(TicketLane::Working { .. }))
    })
    .await;
    assert_location(&dom, ActiveLane::Working);

    let (reply, response) = oneshot::channel();
    commands
        .send(RoutedRequest {
            request: ClientRequest::HookNotify {
                ticket_id: "T-29".into(),
                hook: HookEvent::Stop,
            },
            reply,
        })
        .await
        .unwrap();
    assert!(matches!(
        timeout(DEADLINE, response).await.unwrap().unwrap(),
        ControlReply::Ok { .. }
    ));
    sleep(Duration::from_millis(150)).await;
    let _ = dom.render_immediate_to_vec();
    assert!(matches!(current_lane(), Some(TicketLane::Working { .. })));
    assert_location(&dom, ActiveLane::Working);

    fs::write(workspace.path().join("exit-now"), "").unwrap();
    render_until(&mut dom, || {
        matches!(current_lane(), Some(TicketLane::InReview { .. }))
    })
    .await;
    let board = assert_location(&dom, ActiveLane::InReview);
    let mut classes = Vec::new();
    board
        .lane_header(ActiveLane::InReview)
        .classes(&mut classes);
    assert!(
        classes
            .iter()
            .any(|class| class.contains("motion-safe:animate-spin"))
    );

    fs::write(workspace.path().join("finish-verify"), "").unwrap();
    render_until(&mut dom, || {
        current_lane() == Some(TicketLane::ReadyToMerge)
    })
    .await;
    let board = assert_location(&dom, ActiveLane::ReadyToMerge);
    assert!(
        board
            .lane_header(ActiveLane::ReadyToMerge)
            .text()
            .contains("✓")
    );

    let _ = stop.send(());
    join(task).await;
    drop(dom);
    server.shutdown().await;
}
