#[path = "support/click.rs"]
mod click_fixture;
#[path = "support/css.rs"]
mod css;
#[path = "support/ipc.rs"]
mod fixtures;
mod support;

use std::cell::Cell;
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

use core_protocol::{TaskTicket, TicketLane};
use dioxus::core::{AttributeValue, DynamicNode, Mutation, TemplateAttribute, TemplateNode, VNode};
use dioxus::prelude::*;
use tokio::time::{sleep, timeout};
use ui_app::chrome::{
    CONNECTED_COLOR_CLASS, CONNECTION_DOT_CLASS, CONNECTION_PILL_CLASS, DAEMON_ERROR_CLASS,
    DAEMON_STATUS_CLASS, DISCONNECTED_COLOR_CLASS, DaemonConnectionPill, DaemonConnectionPillProps,
    FOOTER_MODE_CLASS, FOOTER_PASSTHROUGH_MODE_CLASS, InputMode, NEW_TICKET_BUTTON_CLASS,
    RepositoryLabel, START_DAEMON_BUTTON_CLASS, STATUS_FOOTER_CLASS, StatusFooterBar,
    StatusFooterBarProps, TOP_HEADER_CLASS, TopCommandHeader, TopCommandHeaderProps,
    WORKTREE_COUNT_CLASS, footer_hints, worktree_count_label,
};
use ui_app::daemon_launch::{DaemonLaunchError, DaemonLaunchState};
use ui_app::fleet_state::FleetUiState;
use ui_app::{App, ControlEndpoint};

use fixtures::{DEADLINE, private_endpoint, start_server, ticket};
use support::render;

fn app_at(endpoint: OsString) -> VirtualDom {
    let dom = VirtualDom::new(App);
    dom.provide_root_context(ControlEndpoint(endpoint));
    dom
}

fn text_edit(edit: &Mutation) -> Option<&str> {
    match edit {
        Mutation::CreateTextNode { value, .. } | Mutation::SetText { value, .. } => Some(value),
        _ => None,
    }
}

// The edit stream can construct later siblings first before inserting them into the DOM.
fn assert_texts(mut actual: Vec<String>, expected: impl IntoIterator<Item = impl Into<String>>) {
    let mut expected: Vec<_> = expected.into_iter().map(Into::into).collect();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

fn class_edit(edit: &Mutation) -> Option<(dioxus::core::ElementId, &str)> {
    match edit {
        Mutation::SetAttribute {
            name: "class",
            value: AttributeValue::Text(value),
            id,
            ..
        } => Some((*id, value)),
        _ => None,
    }
}

struct MountedApp {
    dom: VirtualDom,
    state: FleetUiState,
}

impl MountedApp {
    fn new(endpoint: OsString) -> Self {
        let mut dom = app_at(endpoint);
        let edits = dom.rebuild_to_vec().edits;
        let state = dom.in_scope(ScopeId::APP, consume_context::<FleetUiState>);
        assert!(!*state.daemon_connected.peek());
        assert_eq!(*state.active_worktree_count.peek(), 0);
        assert!(
            edits
                .iter()
                .filter_map(text_edit)
                .any(|text| text == "Daemon disconnected")
        );
        Self { dom, state }
    }

    async fn wait_for(
        &mut self,
        connected: bool,
        worktrees: usize,
        tickets: usize,
    ) -> Vec<Mutation> {
        let mut edits = Vec::new();
        timeout(DEADLINE, async {
            loop {
                edits.extend(self.dom.render_immediate_to_vec().edits);
                if *self.state.daemon_connected.peek() == connected
                    && *self.state.active_worktree_count.peek() == worktrees
                    && self.state.tickets.peek().len() == tickets
                {
                    break;
                }

                // Ticket-only updates may leave the shell clean and waiting for work.
                tokio::select! {
                    () = self.dom.wait_for_work() => {},
                    () = sleep(Duration::from_millis(10)) => {},
                }
            }
        })
        .await
        .expect("shell did not reach the expected connection, worktree count and ticket total");
        edits
    }

    async fn expect_worktrees(&mut self, worktrees: usize, tickets: usize) -> Vec<Mutation> {
        let edits = self.wait_for(true, worktrees, tickets).await;
        let label = worktree_count_label(worktrees);
        assert!(edits.iter().filter_map(text_edit).any(|text| text == label));
        edits
    }
}

fn workspace_ticket(number: usize, dir: &Path) -> TaskTicket {
    let mut ticket = ticket(
        number,
        TicketLane::Working {
            activity_summary: None,
        },
    );
    ticket.worktree_path = Some(dir.join(&ticket.id));
    ticket
}

#[tokio::test]
async fn header_tracks_live_worktree_count_and_excludes_stopped_or_replayed_tickets() {
    let (temp, endpoint) = private_endpoint();
    let mut app = MountedApp::new(endpoint.clone());
    let server = start_server(&endpoint, |events| {
        for number in 0..2 {
            let historical = workspace_ticket(number, temp.path());
            let id = historical.id.clone();
            events.publish_current_ticket(historical).unwrap();
            events.complete_ticket(&id).unwrap();
        }
    });
    app.expect_worktrees(0, 2).await;

    let live = [
        workspace_ticket(2, temp.path()),
        workspace_ticket(3, temp.path()),
    ];
    for (index, ticket) in live.iter().enumerate() {
        server
            .events
            .register_ticket_workspace(&ticket.id, ticket.worktree_path.clone().unwrap());
        server
            .events
            .publish_current_ticket(ticket.clone())
            .unwrap();
        app.expect_worktrees(index + 1, index + 3).await;
    }

    for (remaining, ticket) in live.iter().enumerate().rev() {
        server.events.complete_ticket(&ticket.id).unwrap();
        app.expect_worktrees(remaining, 4).await;
    }
    assert!(app.state.tickets.peek().values().all(|ticket| {
        ticket.worktree_path.is_some() && matches!(ticket.lane, TicketLane::Working { .. })
    }));
    drop(app);
    server.shutdown().await;
}

fn filtered_ticket_list() -> Element {
    let fleet = use_context::<FleetUiState>();
    let rows = fleet.tickets.read();
    let visible = rows
        .values()
        .filter(|ticket| matches!(ticket.lane, TicketLane::Merged))
        .count();
    rsx! { span { "{visible} visible tickets" } }
}

#[tokio::test]
async fn worktree_count_is_filter_independent_and_resets_on_disconnect() {
    let (temp, endpoint) = private_endpoint();
    let live = [
        workspace_ticket(1, temp.path()),
        workspace_ticket(2, temp.path()),
    ];
    let first = start_server(&endpoint, |events| {
        for ticket in &live {
            events.register_ticket_workspace(&ticket.id, ticket.worktree_path.clone().unwrap());
            events.publish_current_ticket(ticket.clone()).unwrap();
        }
    });
    let mut app = MountedApp::new(endpoint.clone());
    let edits = app.expect_worktrees(2, 2).await;
    let (count_id, _) = edits
        .iter()
        .filter_map(class_edit)
        .find(|(_, class)| *class == WORKTREE_COUNT_CLASS)
        .expect("worktree count element");

    let list = VirtualDom::new(filtered_ticket_list);
    list.provide_root_context(app.state);
    let (_, texts) = render(list);
    assert_eq!(texts, ["0 visible tickets"]);
    assert_eq!(*app.state.active_worktree_count.peek(), 2);

    first.shutdown().await;
    let edits = app.wait_for(false, 0, 2).await;
    assert!(
        edits
            .iter()
            .filter_map(text_edit)
            .any(|text| text == "Daemon disconnected")
    );
    assert!(edits.iter().any(|edit| matches!(
        edit,
        Mutation::Remove { id } | Mutation::ReplaceWith { id, .. } if *id == count_id
    )));

    let second = start_server(&endpoint, |events| {
        let ticket = &live[0];
        events.register_ticket_workspace(&ticket.id, ticket.worktree_path.clone().unwrap());
        events.publish_current_ticket(ticket.clone()).unwrap();
    });
    let edits = app.expect_worktrees(1, 1).await;
    assert!(
        edits
            .iter()
            .filter_map(text_edit)
            .any(|text| text == "Daemon connected")
    );
    drop(app);
    second.shutdown().await;
}

#[test]
fn chrome_bars_match_48px_and_28px_layout() {
    let (_temp, endpoint) = private_endpoint();
    let mut dom = app_at(endpoint);
    let edits = dom.rebuild_to_vec().edits;
    let [TemplateNode::Element { children, .. }] = dom
        .get_scope(ScopeId::APP)
        .unwrap()
        .root_node()
        .template
        .roots
    else {
        panic!("expected one shell element");
    };
    let [
        TemplateNode::Dynamic { .. },
        TemplateNode::Dynamic { .. },
        TemplateNode::Dynamic { .. },
        TemplateNode::Dynamic { .. },
        TemplateNode::Element {
            tag: "main",
            attrs,
            children: main_children,
            ..
        },
        TemplateNode::Dynamic { .. },
        TemplateNode::Dynamic { .. },
    ] = *children
    else {
        panic!("expected header and footer around the main workspace");
    };
    assert!(matches!(
        *main_children,
        [TemplateNode::Dynamic { .. }, TemplateNode::Dynamic { .. }]
    ));
    assert!(attrs.iter().any(|attr| matches!(
        attr,
        TemplateAttribute::Static {
            name: "id",
            value: "workspace-shell",
            ..
        }
    )));
    assert!(
        edits
            .iter()
            .filter_map(text_edit)
            .any(|text| text.trim() == "Needs You")
    );

    for (class, height, border) in [
        (TOP_HEADER_CLASS, "h-12", "border-b"),
        (STATUS_FOOTER_CLASS, "h-7", "border-t"),
    ] {
        assert!(
            edits
                .iter()
                .filter_map(class_edit)
                .any(|(_, value)| value == class)
        );
        for token in [
            height,
            border,
            "shrink-0",
            "border-zinc-800",
            "bg-zinc-900/90",
        ] {
            assert!(class.split_whitespace().any(|word| word == token));
        }
    }
}

#[test]
fn daemon_connection_pill_renders_connected_and_disconnected_states() {
    for (active_worktrees, label) in [(0, "0 worktrees"), (1, "1 worktree"), (3, "3 worktrees")] {
        assert_eq!(worktree_count_label(active_worktrees), label);
        let (classes, texts) = render(VirtualDom::new_with_props(
            DaemonConnectionPill,
            DaemonConnectionPillProps {
                connected: true,
                active_worktrees,
            },
        ));
        assert!(classes.iter().any(|class| class == CONNECTED_COLOR_CLASS));
        assert_texts(texts, ["Daemon connected", label]);
    }

    let (classes, texts) = render(VirtualDom::new_with_props(
        DaemonConnectionPill,
        DaemonConnectionPillProps {
            connected: false,
            active_worktrees: 3,
        },
    ));
    assert!(
        classes
            .iter()
            .any(|class| class == DISCONNECTED_COLOR_CLASS)
    );
    assert_eq!(texts, ["Daemon disconnected"]);
}

#[component]
fn HeaderButton(connected: bool, wired: bool, clicks: Rc<Cell<usize>>) -> Element {
    let on_new_ticket = wired.then(|| EventHandler::new(move |_| clicks.set(clicks.get() + 1)));
    rsx! { TopCommandHeader { connected, active_worktrees: 0, can_create: connected, can_switch: false, recent_projects: vec![], on_new_ticket, daemon_local: false, daemon_launch: DaemonLaunchState::Idle } }
}

#[test]
fn new_ticket_button_disables_when_disconnected_or_unwired() {
    for (connected, wired, enabled) in [
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let clicks = Rc::new(Cell::new(0));
        let mut dom = VirtualDom::new_with_props(
            HeaderButton,
            HeaderButtonProps {
                connected,
                wired,
                clicks: clicks.clone(),
            },
        );
        let edits = dom.rebuild_to_vec().edits;
        let (button, _) = edits
            .iter()
            .filter_map(class_edit)
            .find(|(_, class)| *class == NEW_TICKET_BUTTON_CLASS)
            .expect("new ticket button");
        assert!(
            edits
                .iter()
                .filter_map(text_edit)
                .any(|text| text == "+ New Ticket")
        );
        let disabled = edits.iter().any(|edit| matches!(
            edit,
            Mutation::SetAttribute { name: "disabled", id, value: AttributeValue::Bool(true), .. }
                if *id == button
        ));
        assert_eq!(disabled, !enabled);
        click_fixture::click(&dom, button);
        assert_eq!(clicks.get(), usize::from(enabled));
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn header_text(repository: Option<RepositoryLabel>) -> Vec<String> {
    render(VirtualDom::new_with_props(
        TopCommandHeader,
        TopCommandHeaderProps {
            repository,
            connected: false,
            active_worktrees: 0,
            can_create: false,
            can_switch: false,
            recent_projects: vec![],
            on_open_project: None,
            on_select_recent: None,
            on_new_ticket: None,
            daemon_local: false,
            daemon_launch: DaemonLaunchState::Idle,
            daemon_launcher_busy: false,
            on_start_daemon: None,
            can_open_harness_setup: false,
            on_open_harness_setup: None,
        },
    ))
    .1
}

#[test]
fn repository_label_resolves_branch_detached_head_and_non_repo_fallback() {
    let temp = tempfile::tempdir().unwrap();
    assert!(RepositoryLabel::from_dir(temp.path()).is_none());
    assert!(header_text(None).iter().any(|text| text == "No repository"));

    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "--initial-branch=main"]);
    let label = RepositoryLabel::from_dir(&repo).unwrap();
    assert_eq!((label.name(), label.branch()), ("repo", Some("main")));
    let texts = header_text(Some(label));
    assert!(texts.iter().any(|text| text == "repo"));
    assert!(texts.iter().any(|text| text == "main"));

    git(
        &repo,
        &[
            "-c",
            "user.name=Fleet Test",
            "-c",
            "user.email=fleet@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "Initial commit",
        ],
    );
    git(&repo, &["checkout", "--detach", "HEAD"]);
    let sha = git(&repo, &["rev-parse", "--short", "HEAD"]);
    let label = RepositoryLabel::from_dir(&repo).unwrap();
    assert_eq!((label.name(), label.branch()), ("repo", Some(sha.as_str())));
}

#[tokio::test]
async fn repository_label_tracks_project_events_in_the_mounted_app() {
    let (_temp, endpoint) = private_endpoint();
    let first = fixtures::project_info("first repo", "main");
    let server = start_server(&endpoint, |events| {
        events
            .publish(fixtures::project_event(Some(first), vec![], 1))
            .unwrap();
    });
    let mut dom = app_at(endpoint);
    dom.rebuild_in_place();
    for (repo, branch, revision) in [
        ("first repo", Some("main"), 1),
        ("second repo", Some("release"), 2),
        ("detached repo", Some("dcba987"), 3),
        ("branchless repo", None, 4),
    ] {
        if revision > 1 {
            let mut project = fixtures::project_info(repo, "main");
            project.branch = branch.map(str::to_owned);
            server
                .events
                .publish(fixtures::project_event(Some(project), vec![], revision))
                .unwrap();
        }
        timeout(DEADLINE, async {
            let mut found = (false, branch.is_none());
            while !found.0 || !found.1 {
                dom.wait_for_work().await;
                let edits = dom.render_immediate_to_vec().edits;
                for text in edits.iter().filter_map(text_edit) {
                    found.0 |= text == repo;
                    found.1 |= Some(text) == branch;
                }
            }
        })
        .await
        .expect("project label refreshed");
    }
    drop(dom);
    server.shutdown().await;
}

#[test]
fn local_git_helper_hides_the_windows_console() {
    let chrome = include_str!("../src/chrome.rs");
    assert!(chrome.contains("#[cfg(windows)]"));
    assert!(chrome.contains("const CREATE_NO_WINDOW: u32 = 0x0800_0000"));
    assert!(chrome.contains(".creation_flags(CREATE_NO_WINDOW)"));
}

#[test]
fn status_footer_switches_hints_by_input_mode_and_capabilities() {
    for (mode, can_navigate, can_create, label, hints) in [
        (InputMode::Normal, false, false, "Normal mode", &[][..]),
        (
            InputMode::Normal,
            true,
            false,
            "Normal mode",
            &[("j / k", "Navigate")],
        ),
        (
            InputMode::Normal,
            false,
            true,
            "Normal mode",
            &[("n", "New ticket")],
        ),
        (
            InputMode::Normal,
            true,
            true,
            "Normal mode",
            &[("j / k", "Navigate"), ("n", "New ticket")],
        ),
        (
            InputMode::ModalOpen,
            true,
            true,
            "Modal open",
            &[("Esc", "Close")],
        ),
        (
            InputMode::PtyPassthrough,
            true,
            true,
            "PASSTHROUGH PTY MODE",
            &[("Ctrl+\\", "Exit"), ("Ctrl+Space", "Exit")],
        ),
        (
            InputMode::PtyPassthrough,
            false,
            false,
            "PASSTHROUGH PTY MODE",
            &[("Ctrl+\\", "Exit"), ("Ctrl+Space", "Exit")],
        ),
    ] {
        assert_eq!(footer_hints(mode, can_navigate, can_create), hints);
        let (classes, texts) = render(VirtualDom::new_with_props(
            StatusFooterBar,
            StatusFooterBarProps {
                mode,
                can_navigate,
                can_create,
            },
        ));
        let expected = std::iter::once(label.to_owned())
            .chain(
                hints
                    .iter()
                    .flat_map(|(keys, action)| [keys.to_string(), format!(" {action}")]),
            )
            .collect::<Vec<_>>();
        assert_texts(texts, expected);
        assert!(classes.iter().any(|class| class
            == if mode == InputMode::PtyPassthrough {
                FOOTER_PASSTHROUGH_MODE_CLASS
            } else {
                FOOTER_MODE_CLASS
            }));
    }
}

#[test]
fn fleet_css_covers_all_chrome_classes() {
    let classes = [
        TOP_HEADER_CLASS,
        STATUS_FOOTER_CLASS,
        FOOTER_MODE_CLASS,
        FOOTER_PASSTHROUGH_MODE_CLASS,
        NEW_TICKET_BUTTON_CLASS,
        CONNECTED_COLOR_CLASS,
        DISCONNECTED_COLOR_CLASS,
        CONNECTION_PILL_CLASS,
        CONNECTION_DOT_CLASS,
        WORKTREE_COUNT_CLASS,
        START_DAEMON_BUTTON_CLASS,
        DAEMON_STATUS_CLASS,
        DAEMON_ERROR_CLASS,
    ];
    for class in classes.into_iter().flat_map(str::split_whitespace) {
        css::assert_class(class);
    }
    assert!(!include_str!("../src/chrome.rs").contains("#[cfg(test)]"));
}

#[component]
fn RecoveryHeader(
    connected: bool,
    local: bool,
    launch: DaemonLaunchState,
    wired: bool,
    clicks: Rc<Cell<usize>>,
) -> Element {
    let on_start_daemon = wired.then(|| EventHandler::new(move |_| clicks.set(clicks.get() + 1)));
    rsx! {
        TopCommandHeader {
            connected,
            active_worktrees: 1,
            daemon_local: local,
            daemon_launch: launch,
            on_start_daemon,
            can_create: false,
            can_switch: false,
            recent_projects: vec![],
        }
    }
}

fn has_element(dom: &VirtualDom, tag: &str, expected: &[(&str, &str)]) -> bool {
    fn matches(node: &TemplateNode, tag: &str, expected: &[(&str, &str)]) -> bool {
        let TemplateNode::Element {
            tag: actual,
            attrs,
            children,
            ..
        } = node
        else {
            return false;
        };
        (*actual == tag
            && expected.iter().all(|(name, value)| {
                attrs.iter().any(|attr| {
                    matches!(
                        attr,
                        TemplateAttribute::Static { name: actual_name, value: actual_value, .. }
                            if name == actual_name && value == actual_value
                    )
                })
            }))
            || children.iter().any(|node| matches(node, tag, expected))
    }
    fn matches_vnode(vnode: &VNode, tag: &str, expected: &[(&str, &str)]) -> bool {
        vnode
            .template
            .roots
            .iter()
            .any(|node| matches(node, tag, expected))
            || vnode.dynamic_nodes.iter().any(|node| match node {
                DynamicNode::Fragment(children) => children
                    .iter()
                    .any(|child| matches_vnode(child, tag, expected)),
                _ => false,
            })
    }
    (0..)
        .map_while(|id| dom.get_scope(ScopeId(id)))
        .any(|scope| matches_vnode(scope.root_node(), tag, expected))
}

struct RecoveryFixture {
    dom: VirtualDom,
    edits: Vec<Mutation>,
    clicks: Rc<Cell<usize>>,
}

impl RecoveryFixture {
    fn new(connected: bool, local: bool, launch: DaemonLaunchState, wired: bool) -> Self {
        let clicks = Rc::new(Cell::new(0));
        let mut dom = VirtualDom::new_with_props(
            RecoveryHeader,
            RecoveryHeaderProps {
                connected,
                local,
                launch,
                wired,
                clicks: clicks.clone(),
            },
        );
        let edits = dom.rebuild_to_vec().edits;
        Self { dom, edits, clicks }
    }

    fn button(&self) -> Option<dioxus::core::ElementId> {
        self.edits
            .iter()
            .filter_map(class_edit)
            .find_map(|(id, class)| (class == START_DAEMON_BUTTON_CLASS).then_some(id))
    }

    fn text(&self, expected: &str) -> bool {
        self.edits
            .iter()
            .filter_map(text_edit)
            .any(|text| text == expected)
    }

    fn verify_click(&self, enabled: bool) {
        let button = self.button().expect("start daemon button");
        let disabled = self.edits.iter().any(|edit| matches!(
            edit,
            Mutation::SetAttribute { name: "disabled", id, value: AttributeValue::Bool(true), .. }
                if *id == button
        ));
        assert_eq!(disabled, !enabled);
        click_fixture::click(&self.dom, button);
        assert_eq!(self.clicks.get(), usize::from(enabled));
    }
}

#[test]
fn connected_header_hides_recovery() {
    let error = DaemonLaunchError::MissingBinary;
    let f = RecoveryFixture::new(true, true, DaemonLaunchState::Failed(error), true);
    assert!(f.text("Daemon connected"));
    assert!(f.text("1 worktree"));
    assert!(has_element(&f.dom, "div", &[("role", "status")]));
    assert!(!f.text(error.message()));
    assert!(f.button().is_none());
}

#[test]
fn disconnected_header_starts_daemon() {
    let f = RecoveryFixture::new(false, true, DaemonLaunchState::Idle, true);
    assert!(f.text("Daemon disconnected"));
    assert!(f.text("Start Daemon"));
    assert!(has_element(
        &f.dom,
        "button",
        &[
            ("id", "start-daemon"),
            ("type", "button"),
            ("aria-label", "Start Daemon")
        ],
    ));
    assert!(START_DAEMON_BUTTON_CLASS.contains("focus-visible:ring-2"));
    f.verify_click(true);

    let modal = RecoveryFixture::new(false, true, DaemonLaunchState::Idle, false);
    modal.verify_click(false);
}

#[test]
fn pending_daemon_button_is_guarded() {
    for (launch, progress) in [
        (DaemonLaunchState::Starting, "Starting daemon…"),
        (
            DaemonLaunchState::WaitingForConnection,
            "Waiting for daemon connection…",
        ),
    ] {
        let f = RecoveryFixture::new(false, true, launch, true);
        assert!(f.text("Starting…"));
        assert!(f.text(progress));
        assert!(has_element(
            &f.dom,
            "p",
            &[("role", "status"), ("aria-live", "polite")]
        ));
        f.verify_click(false);
    }
}

#[test]
fn disconnected_header_explains_custom_endpoints_and_launch_failures() {
    let f = RecoveryFixture::new(false, false, DaemonLaunchState::Idle, true);
    assert!(f.text("Daemon disconnected"));
    assert!(f.text("Using a custom endpoint. Start the daemon for that endpoint separately."));
    assert!(f.button().is_none());

    for error in [
        DaemonLaunchError::MissingBinary,
        DaemonLaunchError::SpawnFailed,
        DaemonLaunchError::ExitFailed,
        DaemonLaunchError::LaunchTimedOut,
        DaemonLaunchError::ReconnectTimedOut,
    ] {
        let f = RecoveryFixture::new(false, true, DaemonLaunchState::Failed(error), true);
        assert!(f.text(error.message()));
        assert!(has_element(&f.dom, "p", &[("role", "alert")]));
        assert!(f.text("Start Daemon"));
        f.verify_click(true);
    }
}
