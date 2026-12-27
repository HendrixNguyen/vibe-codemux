mod support;

#[path = "support/css.rs"]
mod css;
#[path = "support/click.rs"]
mod events;
#[path = "support/ipc.rs"]
mod ipc;

use std::any::Any;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use core_protocol::{TaskTicket, TicketLane};
use dioxus::core::{AttributeValue, DynamicNode, ElementId, Mutation, TemplateNode, VNode};
use dioxus::html::{
    Code, HasKeyboardData, KeyboardData, Location, MountedResult, RenderedElementBacking,
    ScrollBehavior, ScrollLogicalPosition, ScrollToOptions,
};
use dioxus::prelude::*;
use tokio::time::timeout;
use ui_app::badges::{
    DIFF_ADDED_TEXT, DIFF_REMOVED_TEXT, FAILED_TEXT, LaneBadgeKind, harness_style,
};
use ui_app::chrome::InputMode;
use ui_app::fleet_state::FleetUiState;
use ui_app::ticket_board::{ActiveLane, BOARD_SCROLL_CLASS, TICKET_ITEM_CLASS, TicketBoard};
use ui_app::ticket_navigation::{
    Direction, NavKeyEvent, TextInputFocus, apply_navigation_key, is_text_input_target,
    move_selection, navigation_direction, reconcile_selection, selected_ticket,
};
use ui_app::ticket_row::{
    TICKET_DIFF_CLASS, TICKET_ROW_BASE_CLASS, TICKET_ROW_SELECTED_CLASS,
    TICKET_ROW_UNSELECTED_CLASS, render_ticket_row, row_scroll_options, scroll_row_into_view,
    scroll_row_into_view_script,
};
use ui_app::{App, ControlEndpoint};

use ipc::{DEADLINE, TestServer, private_endpoint, start_server, ticket};

type Tickets = BTreeMap<String, TaskTicket>;

fn working() -> TicketLane {
    TicketLane::Working {
        activity_summary: None,
    }
}

fn needs_you() -> TicketLane {
    TicketLane::NeedsYou {
        reason: "Approval".into(),
        prompt_id: None,
        pending_command: None,
    }
}

fn ticket_map(tickets: impl IntoIterator<Item = TaskTicket>) -> Tickets {
    tickets
        .into_iter()
        .map(|ticket| (ticket.id.clone(), ticket))
        .collect()
}

#[derive(Clone, Copy)]
struct BoardState {
    tickets: Signal<Tickets>,
    visible: Signal<Vec<String>>,
    selected: Signal<Option<String>>,
}

impl BoardState {
    fn navigate(self, key: &str) -> bool {
        let visible = self.visible.peek();
        let selected = self.selected.peek().clone();
        apply_navigation_key(
            &visible,
            selected.as_deref(),
            self.selected,
            InputMode::Normal,
            nav_key(key),
        )
    }
}

#[component]
fn Fixture(tickets: Tickets, selection: Option<String>, only_row: Option<String>) -> Element {
    let tickets = use_signal(|| tickets);
    let mut selected = use_signal(|| selection);
    let mut visible = use_signal(Vec::new);
    use_context_provider(|| BoardState {
        tickets,
        visible,
        selected,
    });
    let on_select = EventHandler::new(move |id| selected.set(Some(id)));
    if let Some(ticket_id) = only_row {
        return render_ticket_row(ui_app::ticket_board::TicketRowProps {
            ticket_id,
            tickets: tickets.into(),
            selected_ticket: selected.into(),
            on_select,
        });
    }
    rsx! {
        TicketBoard {
            tickets,
            selected_ticket: selected,
            on_select,
            on_visible_change: move |ids: Vec<String>| {
                reconcile_selection(&ids, selected);
                visible.set(ids);
            },
            render_row: Some(Callback::new(render_ticket_row)),
        }
    }
}

fn row_fixture(tickets: Tickets, id: &str, selected: &str) -> VirtualDom {
    VirtualDom::new_with_props(
        Fixture,
        FixtureProps {
            tickets,
            selection: Some(selected.into()),
            only_row: Some(id.into()),
        },
    )
}

fn board_fixture(
    tickets: Tickets,
    selected: Option<&str>,
) -> (VirtualDom, BoardState, Vec<Mutation>) {
    let mut dom = VirtualDom::new_with_props(
        Fixture,
        FixtureProps {
            tickets,
            selection: selected.map(str::to_owned),
            only_row: None,
        },
    );
    let mut edits = dom.rebuild_to_vec().edits;
    edits.extend(flush(&mut dom));
    let state = dom.in_scope(ScopeId::APP, consume_context::<BoardState>);
    (dom, state, edits)
}

// Dioxus queues post-render effects for the next pass.
fn flush(dom: &mut VirtualDom) -> Vec<Mutation> {
    let mut edits = dom.render_immediate_to_vec().edits;
    edits.extend(dom.render_immediate_to_vec().edits);
    edits
}

fn find_node<'a>(
    dom: &'a VirtualDom,
    node: &'a VNode,
    predicate: &impl Fn(&VNode) -> bool,
) -> Option<&'a VNode> {
    if predicate(node) {
        return Some(node);
    }
    node.dynamic_nodes
        .iter()
        .enumerate()
        .find_map(|(index, child)| match child {
            DynamicNode::Component(component) => {
                let scope = component.mounted_scope(index, node, dom)?;
                find_node(dom, scope.root_node(), predicate)
            }
            DynamicNode::Fragment(nodes) => nodes
                .iter()
                .find_map(|node| find_node(dom, node, predicate)),
            _ => None,
        })
}

fn row_node<'a>(dom: &'a VirtualDom, ticket_id: &str) -> Option<&'a VNode> {
    let root = dom.get_scope(ScopeId::APP).unwrap().root_node();
    find_node(dom, root, &|node| {
        attribute_index(node, "data-ticket-id", ticket_id).is_some()
    })
}

fn attribute_index(node: &VNode, name: &str, value: &str) -> Option<usize> {
    node.dynamic_attrs.iter().position(|attrs| {
        attrs.iter().any(|attr| {
            attr.name == name && matches!(&attr.value, AttributeValue::Text(text) if text == value)
        })
    })
}

fn node_has_text(node: &VNode, value: &str) -> bool {
    node.dynamic_nodes
        .iter()
        .any(|child| matches!(child, DynamicNode::Text(text) if text.value == value))
}

fn has_text(dom: &VirtualDom, value: &str) -> bool {
    let root = dom.get_scope(ScopeId::APP).unwrap().root_node();
    find_node(dom, root, &|node| node_has_text(node, value)).is_some()
}

fn assert_row(dom: &VirtualDom, ticket_id: &str, selected: bool) -> ElementId {
    let node = row_node(dom, ticket_id).unwrap_or_else(|| panic!("missing row {ticket_id}"));
    let index = node
        .dynamic_attrs
        .iter()
        .position(|attrs| attrs.iter().any(|attr| attr.name == "aria-current"))
        .unwrap();
    let button = node.mounted_dynamic_attribute(index, dom).unwrap();
    let attribute = |name: &str| {
        node.dynamic_attrs
            .iter()
            .enumerate()
            .find_map(|(index, attrs)| {
                if node.mounted_dynamic_attribute(index, dom) != Some(button) {
                    return None;
                }
                attrs.iter().find_map(|attr| match &attr.value {
                    AttributeValue::Text(value) if attr.name == name => Some(value.as_str()),
                    _ => None,
                })
            })
            .unwrap()
    };
    assert_eq!(attribute("data-ticket-id"), ticket_id);
    assert_eq!(
        attribute("aria-current"),
        if selected { "true" } else { "false" }
    );
    let class = attribute("class");
    for (token, present) in [
        ("border-l-2", true),
        ("border-l-indigo-500", selected),
        ("bg-zinc-800/80", selected),
        ("border-l-transparent", !selected),
        ("min-w-[46rem]", true),
    ] {
        assert_eq!(
            class.split_whitespace().any(|word| word == token),
            present,
            "{ticket_id}: {class}"
        );
    }
    button
}

#[test]
fn selected_row_applies_indigo_left_border_and_aria_current() {
    let rows = ticket_map([ticket(1, working()), ticket(2, working())]);
    let (mut dom, mut state, _) = board_fixture(rows, Some("T-001"));
    let first = assert_row(&dom, "T-001", true);
    let second = assert_row(&dom, "T-002", false);

    state.selected.set(Some("T-002".into()));
    let edits = flush(&mut dom);
    assert_selection_edits(&edits, first, second);
    assert_eq!(assert_row(&dom, "T-001", false), first);
    assert_eq!(assert_row(&dom, "T-002", true), second);
}

fn assert_selection_edits(edits: &[Mutation], previous: ElementId, next: ElementId) {
    assert_eq!(edits.len(), 4, "{edits:?}");
    for (button, accent, current) in [
        (previous, TICKET_ROW_UNSELECTED_CLASS, "false"),
        (next, TICKET_ROW_SELECTED_CLASS, "true"),
    ] {
        let expected_class = format!("{TICKET_ROW_BASE_CLASS} {accent}");
        for (attribute, expected) in [
            ("class", expected_class.as_str()),
            ("aria-current", current),
        ] {
            assert!(
                edits.iter().any(|edit| matches!(
                    edit,
                    Mutation::SetAttribute {
                        name, value: AttributeValue::Text(value), id, ..
                    } if *id == button && *name == attribute && value == expected
                )),
                "{edits:?}"
            );
        }
    }
}

#[test]
fn ticket_row_renders_six_column_grid_and_tabular_diff() {
    let mut row = ticket(42, working());
    row.id = "T-42".into();
    row.branch_name = "fleet/t-42".into();
    row.diff.added = 18;
    row.diff.removed = 5;
    let mut dom = row_fixture(ticket_map([row]), "T-42", "T-42");
    let (classes, texts) = support::render_edits(dom.rebuild_to_vec().edits);
    let row = row_node(&dom, "T-42").unwrap();
    let [
        TemplateNode::Element {
            tag: "li",
            children,
            ..
        },
    ] = row.template.roots
    else {
        panic!("expected a list item");
    };
    let TemplateNode::Element {
        tag: "button",
        children: columns,
        ..
    } = children[0]
    else {
        panic!("expected a row button");
    };
    let [_, _, _, _, TemplateNode::Element { children: diff, .. }, _] = columns else {
        panic!("expected six columns");
    };
    assert!(matches!(
        diff[1],
        TemplateNode::Element {
            children: [TemplateNode::Text { text: "/" }],
            ..
        }
    ));
    for expected in [
        "T-42",
        "Ticket 42",
        "Codex CLI",
        "fleet/t-42",
        "+18",
        "-5",
        "Working",
    ] {
        assert!(texts.iter().any(|text| text == expected), "{texts:?}");
    }
    for expected in [
        TICKET_ITEM_CLASS,
        "min-h-9",
        "min-w-[46rem]",
        "grid-cols-[4.5rem_minmax(8rem,1fr)_7rem_minmax(6rem,1fr)_7rem_8rem]",
        TICKET_DIFF_CLASS,
        DIFF_ADDED_TEXT,
        DIFF_REMOVED_TEXT,
        harness_style("codex").1,
        LaneBadgeKind::Working.color(),
    ] {
        assert!(
            classes.iter().any(|class| class.contains(expected)),
            "{classes:?}"
        );
    }
    assert!(
        TICKET_DIFF_CLASS
            .split_whitespace()
            .any(|token| token == "tabular-nums")
    );
    let (classes, texts) = support::render(row_fixture(Tickets::new(), "missing", "missing"));
    assert!(classes.is_empty() && texts.is_empty());
}

#[test]
fn failed_ticket_row_renders_error_using_shared_failed_text() {
    let error = "Tests failed";
    for (lane, failed) in [
        (
            TicketLane::Failed {
                error: error.into(),
            },
            true,
        ),
        (TicketLane::ReadyToMerge, false),
    ] {
        let (classes, texts) =
            support::render(row_fixture(ticket_map([ticket(1, lane)]), "T-001", "T-001"));
        assert_eq!(texts.iter().any(|text| text == error), failed);
        assert_eq!(texts.iter().any(|text| text == "⚠"), failed);
        assert_eq!(texts.iter().any(|text| text == "Failed"), failed);
        assert_eq!(
            classes
                .iter()
                .any(|class| class == &format!("px-4 pb-1 text-xs {FAILED_TEXT}")),
            failed
        );
    }
}

fn nav_key(key: &str) -> NavKeyEvent<'_> {
    NavKeyEvent {
        key,
        ctrl: false,
        alt: false,
        meta: false,
        is_composing: false,
        in_text_input: false,
    }
}

#[test]
fn supports_navigation_across_more_than_thirty_rows() {
    let ids: Vec<_> = (1..=35).map(|index| format!("T-{index}")).collect();
    let mut current = selected_ticket(&ids, None);
    assert_eq!(current, Some("T-1"));
    let forward = ids.iter().skip(1).chain(ids.last());
    let backward = ids.iter().rev().skip(1).chain(ids.first());
    for (key, target) in ["j", "ArrowDown"]
        .into_iter()
        .cycle()
        .zip(forward)
        .chain(["k", "ArrowUp"].into_iter().cycle().zip(backward))
    {
        let direction = navigation_direction(InputMode::Normal, nav_key(key)).unwrap();
        current = move_selection(&ids, current, direction);
        assert_eq!(current, Some(target.as_str()));
    }
    let empty: [&str; 0] = [];
    assert_eq!(selected_ticket(&empty, current), None);
    assert_eq!(move_selection(&empty, current, Direction::Previous), None);
}

#[test]
fn retains_ticket_identity_after_lane_move_and_recovers_when_filtered() {
    let moved = ["T-2", "T-1", "T-3"];
    let filtered = ["T-1", "T-3"];
    let selected = Some("T-2");
    assert_eq!(selected_ticket(&moved, selected), selected);
    assert_eq!(
        move_selection(&moved, selected, Direction::Next),
        Some("T-1")
    );
    let fallback = selected_ticket(&filtered, selected);
    assert_eq!(fallback, Some("T-1"));
    assert_eq!(
        move_selection(&filtered, fallback, Direction::Next),
        Some("T-3")
    );
}

#[test]
fn navigation_ignores_modifiers_ime_and_unmapped_keys() {
    for (key, direction) in [
        ("j", Direction::Next),
        ("ArrowDown", Direction::Next),
        ("k", Direction::Previous),
        ("ArrowUp", Direction::Previous),
    ] {
        assert_eq!(
            navigation_direction(InputMode::Normal, nav_key(key)),
            Some(direction)
        );
    }
    for event in [
        NavKeyEvent {
            ctrl: true,
            ..nav_key("j")
        },
        NavKeyEvent {
            ctrl: true,
            ..nav_key("k")
        },
        NavKeyEvent {
            alt: true,
            ..nav_key("ArrowDown")
        },
        NavKeyEvent {
            meta: true,
            ..nav_key("ArrowUp")
        },
        NavKeyEvent {
            is_composing: true,
            ..nav_key("j")
        },
        nav_key("J"),
        nav_key("K"),
        nav_key("n"),
        nav_key("Enter"),
        nav_key("Escape"),
    ] {
        assert_eq!(navigation_direction(InputMode::Normal, event), None);
    }
}

#[test]
fn navigation_ignores_events_while_text_input_is_focused() {
    for tag in ["input", "INPUT", "textarea", "select"] {
        assert!(is_text_input_target(Some(tag), false));
    }
    for tag in [Some("button"), Some("div"), Some("main"), None] {
        assert!(!is_text_input_target(tag, false));
    }
    assert!(is_text_input_target(Some("div"), true));
    assert_navigation_guard(InputMode::Normal, true);
}

#[test]
fn navigation_is_suppressed_when_input_mode_is_not_normal() {
    assert_navigation_guard(InputMode::ModalOpen, false);
    assert_navigation_guard(InputMode::PtyPassthrough, false);
}

fn assert_navigation_guard(mode: InputMode, in_text_input: bool) {
    let rows = ticket_map([ticket(1, working()), ticket(2, working())]);
    let (mut dom, state, _) = board_fixture(rows, Some("T-001"));
    for key in ["j", "k", "ArrowDown", "ArrowUp"] {
        let event = NavKeyEvent {
            in_text_input,
            ..nav_key(key)
        };
        assert_eq!(navigation_direction(mode, event), None);
        assert!(!apply_navigation_key(
            state.visible.peek().as_slice(),
            Some("T-001"),
            state.selected,
            mode,
            event
        ));
        assert_eq!(state.selected.peek().as_deref(), Some("T-001"));
    }
    assert!(state.navigate("j"));
    flush(&mut dom);
    assert_row(&dom, "T-002", true);
}

#[derive(Default, Clone)]
struct MountLog {
    scrolls: Rc<RefCell<Vec<ScrollToOptions>>>,
    focus: Rc<RefCell<Vec<bool>>>,
}

impl RenderedElementBacking for MountLog {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn scroll_to(
        &self,
        options: ScrollToOptions,
    ) -> Pin<Box<dyn Future<Output = MountedResult<()>>>> {
        self.scrolls.borrow_mut().push(options);
        Box::pin(async { Ok(()) })
    }

    fn set_focus(&self, focus: bool) -> Pin<Box<dyn Future<Output = MountedResult<()>>>> {
        self.focus.borrow_mut().push(focus);
        Box::pin(async { Ok(()) })
    }
}

impl MountLog {
    fn mount(&self, dom: &mut VirtualDom, id: ElementId) {
        let log = self.clone();
        let payload: Box<dyn Fn() -> MountedData> = Box::new(move || MountedData::new(log.clone()));
        events::dispatch(dom, id, "mounted", payload, false);
        flush(dom);
    }

    fn assert_scrolls(&self, count: usize) {
        let scrolls = self.scrolls.borrow();
        assert_eq!(scrolls.len(), count);
        for options in &*scrolls {
            assert_scroll_options(options);
        }
    }
}

fn assert_scroll_options(options: &ScrollToOptions) {
    assert_eq!(options.behavior, ScrollBehavior::Instant);
    assert!(matches!(options.vertical, ScrollLogicalPosition::Nearest));
    assert!(matches!(options.horizontal, ScrollLogicalPosition::Nearest));
}

#[test]
fn desktop_scroll_script_encodes_ticket_id_and_uses_cssom_options() {
    let id = "T-\"]\\\n'); throw new Error('unexpected')";
    let script = scroll_row_into_view_script(id);
    let target = script
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("const target = ")?
                .strip_suffix(';')
        })
        .expect("encoded ticket ID");
    assert_eq!(serde_json::from_str::<String>(target).unwrap(), id);
    for expected in [
        "document.querySelectorAll('button[data-ticket-id]')",
        "el.getAttribute('data-ticket-id') === target",
        "el.scrollIntoView({ behavior: 'instant', block: 'nearest', inline: 'nearest' })",
    ] {
        assert!(script.contains(expected), "{script}");
    }
    assert!(!script.contains("vertical"));
    assert!(!script.contains("horizontal"));
}

#[tokio::test]
async fn selected_row_scrolls_into_view_with_instant_nearest_options() {
    assert_scroll_options(&row_scroll_options());
    let direct = MountLog::default();
    scroll_row_into_view(&MountedData::new(direct.clone())).await;
    direct.assert_scrolls(1);

    let rows = ticket_map([ticket(1, working()), ticket(2, working())]);
    let (mut dom, mut state, _) = board_fixture(rows, Some("T-001"));
    let first = assert_row(&dom, "T-001", true);
    let second = assert_row(&dom, "T-002", false);
    let selected = MountLog::default();
    let unselected = MountLog::default();
    selected.mount(&mut dom, first);
    unselected.mount(&mut dom, second);
    selected.assert_scrolls(1);
    unselected.assert_scrolls(0);

    assert!(state.navigate("j"));
    flush(&mut dom);
    selected.assert_scrolls(1);
    unselected.assert_scrolls(1);

    state.tickets.write().get_mut("T-002").unwrap().lane = needs_you();
    let edits = flush(&mut dom);
    let remounted = assert_row(&dom, "T-002", true);
    assert!(edits.iter().any(|edit| matches!(
        edit, Mutation::NewEventListener { name, id } if name == "mounted" && *id == remounted
    )));
    let moved = MountLog::default();
    moved.mount(&mut dom, remounted);
    moved.assert_scrolls(1);
    selected.assert_scrolls(1);
    unselected.assert_scrolls(1);
}

#[test]
fn thirty_five_rows_preserve_selection_and_memo_isolation_on_live_updates() {
    let rows = ticket_map((1..=35).map(|number| ticket(number, working())));
    let (mut dom, mut state, _) = board_fixture(rows, Some("T-015"));
    assert_eq!(state.visible.peek().len(), 35);
    let selected = assert_row(&dom, "T-015", true);
    let next = assert_row(&dom, "T-016", false);
    let row = row_node(&dom, "T-002").unwrap();
    let diff = row
        .dynamic_nodes
        .iter()
        .position(|node| {
            matches!(
                node, DynamicNode::Text(text) if text.value == "+0"
            )
        })
        .unwrap();
    let diff_id = row.mounted_dynamic_node(diff, &dom).unwrap();

    state.tickets.write().get_mut("T-002").unwrap().diff.added = 18;
    let edits = flush(&mut dom);
    assert!(
        matches!(
            edits.as_slice(), [Mutation::SetText { id, value }] if *id == diff_id && value == "+18"
        ),
        "{edits:?}"
    );

    state.tickets.write().get_mut("T-003").unwrap().lane = needs_you();
    flush(&mut dom);
    assert_eq!(
        state.visible.peek().first().map(String::as_str),
        Some("T-003")
    );
    for number in 1..=35 {
        assert_row(&dom, &format!("T-{number:03}"), number == 15);
    }
    assert_eq!(assert_row(&dom, "T-015", true), selected);
    assert!(state.navigate("j"));
    let edits = flush(&mut dom);
    assert_selection_edits(&edits, selected, next);
    assert_eq!(assert_row(&dom, "T-016", true), next);
}

#[test]
fn ticket_board_render_row_navigates_active_and_failed_lanes() {
    let rows = ticket_map([
        ticket(1, needs_you()),
        ticket(
            2,
            TicketLane::InReview {
                verifier: "cargo test".into(),
                attempt: 1,
            },
        ),
        ticket(3, working()),
        ticket(4, TicketLane::ReadyToMerge),
        ticket(
            5,
            TicketLane::Failed {
                error: "Tests failed".into(),
            },
        ),
        ticket(6, TicketLane::Merged),
    ]);
    let (mut dom, state, edits) = board_fixture(rows, None);
    assert_eq!(
        *state.visible.peek(),
        ["T-001", "T-002", "T-003", "T-004", "T-005"]
    );
    assert!(edits.iter().any(|edit| matches!(
        edit, Mutation::SetAttribute { name: "class", value: AttributeValue::Text(value), .. }
            if value == BOARD_SCROLL_CLASS
    )));
    for (index, id) in state.visible.peek().iter().enumerate() {
        assert_row(&dom, id, index == 0);
    }
    assert!(row_node(&dom, "T-006").is_none());

    toggle_lane(&mut dom, ActiveLane::InReview);
    assert_eq!(*state.visible.peek(), ["T-001", "T-003", "T-004", "T-005"]);
    assert!(row_node(&dom, "T-002").is_none());

    for (key, expected) in [
        ("j", "T-003"),
        ("j", "T-004"),
        ("j", "T-005"),
        ("k", "T-004"),
    ] {
        assert!(state.navigate(key));
        flush(&mut dom);
        assert_row(&dom, expected, true);
    }
}

fn toggle_lane(dom: &mut VirtualDom, lane: ActiveLane) {
    let list_id = format!("ticket-lane-{}", lane.index());
    let root = dom.get_scope(ScopeId::APP).unwrap().root_node();
    let node = find_node(dom, root, &|node| {
        attribute_index(node, "aria-controls", &list_id).is_some()
    })
    .expect("lane toggle");
    let index = attribute_index(node, "aria-controls", &list_id).unwrap();
    events::click(dom, node.mounted_dynamic_attribute(index, dom).unwrap());
    flush(dom);
}

struct KeyData(Key);

impl ModifiersInteraction for KeyData {
    fn modifiers(&self) -> Modifiers {
        Modifiers::empty()
    }
}

impl HasKeyboardData for KeyData {
    fn key(&self) -> Key {
        self.0.clone()
    }
    fn code(&self) -> Code {
        Code::Unidentified
    }
    fn location(&self) -> Location {
        Location::Standard
    }
    fn is_auto_repeating(&self) -> bool {
        false
    }
    fn is_composing(&self) -> bool {
        false
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn dispatch_key(dom: &VirtualDom, element: ElementId, key: Key) -> bool {
    let payload: Box<dyn Fn() -> KeyboardData> =
        Box::new(move || KeyboardData::new(KeyData(key.clone())));
    !events::dispatch(dom, element, "keydown", payload, true).default_action_enabled()
}

fn press(dom: &mut VirtualDom, element: ElementId, key: Key) -> bool {
    let handled = dispatch_key(dom, element, key);
    flush(dom);
    handled
}

async fn render_until(dom: &mut VirtualDom, mut ready: impl FnMut(&VirtualDom) -> bool) {
    timeout(DEADLINE, async {
        flush(dom);
        while !ready(dom) {
            dom.wait_for_work().await;
            flush(dom);
        }
    })
    .await
    .expect("App did not receive the expected IPC state")
}

struct LiveApp {
    dom: VirtualDom,
    workspace: ElementId,
    fleet: FleetUiState,
    server: TestServer,
    _endpoint_dir: tempfile::TempDir,
}

impl LiveApp {
    async fn hydrate(rows: &Tickets) -> Self {
        let (_endpoint_dir, endpoint) = private_endpoint();
        let server = start_server(&endpoint, |events| {
            for row in rows.values() {
                events.publish_current_ticket(row.clone()).unwrap();
            }
        });
        let mut dom = VirtualDom::new(App);
        dom.provide_root_context(ControlEndpoint(endpoint));
        let edits = dom.rebuild_to_vec().edits;
        assert!(!has_text(&dom, "j / k"));
        let workspace = edits
            .iter()
            .find_map(|edit| match edit {
                Mutation::NewEventListener { name, id } if name == "mounted" => Some(*id),
                _ => None,
            })
            .unwrap();
        let mount = MountLog::default();
        mount.mount(&mut dom, workspace);
        assert_eq!(*mount.focus.borrow(), [true]);

        let fleet = dom.in_scope(ScopeId::APP, consume_context::<FleetUiState>);
        render_until(&mut dom, |dom| {
            *fleet.tickets.peek() == *rows && has_text(dom, "j / k") && has_text(dom, " Navigate")
        })
        .await;
        Self {
            dom,
            workspace,
            fleet,
            server,
            _endpoint_dir,
        }
    }

    async fn move_to_needs_you(&mut self, mut row: TaskTicket) {
        row.lane = needs_you();
        self.server
            .events
            .publish_current_ticket(row.clone())
            .unwrap();
        render_until(&mut self.dom, |_| {
            self.fleet.tickets.peek().get(&row.id) == Some(&row)
        })
        .await;
    }

    async fn shutdown(self) {
        drop(self.dom);
        self.server.shutdown().await;
    }
}

#[tokio::test]
async fn app_hydrates_thirty_plus_rows_and_keeps_selection_on_live_ipc_lane_move() {
    let rows = ticket_map(
        (1..=32).map(|number| ticket(number, if number == 1 { needs_you() } else { working() })),
    );
    let mut app = LiveApp::hydrate(&rows).await;
    let workspace = app.workspace;
    let dom = &mut app.dom;
    for (index, id) in rows.keys().enumerate() {
        assert_row(dom, id, index == 0);
    }

    let TextInputFocus(mut focused) = dom.in_scope(ScopeId::APP, consume_context::<TextInputFocus>);
    let mut mode = dom.in_scope(ScopeId::APP, consume_context::<Signal<InputMode>>);
    focused.set(true);
    assert!(!press(dom, workspace, Key::ArrowDown));
    focused.set(false);
    mode.set(InputMode::ModalOpen);
    assert!(!press(dom, workspace, Key::ArrowDown));
    assert!(!has_text(dom, "j / k"));
    assert_row(dom, "T-001", true);
    mode.set(InputMode::Normal);
    assert!(press(dom, workspace, Key::ArrowDown));
    let selected = assert_row(dom, "T-002", true);

    app.move_to_needs_you(rows["T-003"].clone()).await;
    let dom = &mut app.dom;
    assert_eq!(assert_row(dom, "T-002", true), selected);
    assert!(press(dom, workspace, Key::ArrowUp));
    assert_row(dom, "T-003", true);
    let first = assert_row(dom, "T-001", false);
    events::click(dom, first);
    flush(dom);
    assert_row(dom, "T-001", true);
    assert!(dispatch_key(dom, workspace, Key::Character("j".into())));
    assert!(dispatch_key(dom, workspace, Key::ArrowDown));
    flush(dom);
    assert_eq!(assert_row(dom, "T-002", true), selected);

    app.shutdown().await;
}

#[tokio::test]
async fn automatic_selection_survives_ipc_reorder_and_falls_back_when_collapsed() {
    let rows = ticket_map([ticket(1, working()), ticket(2, working())]);
    let mut app = LiveApp::hydrate(&rows).await;
    let first = assert_row(&app.dom, "T-001", true);
    assert_row(&app.dom, "T-002", false);

    app.move_to_needs_you(rows["T-002"].clone()).await;
    assert_eq!(assert_row(&app.dom, "T-001", true), first);
    assert_row(&app.dom, "T-002", false);
    assert!(press(
        &mut app.dom,
        app.workspace,
        Key::Character("k".into())
    ));
    assert_row(&app.dom, "T-002", true);
    assert_row(&app.dom, "T-001", false);

    toggle_lane(&mut app.dom, ActiveLane::NeedsYou);
    assert!(row_node(&app.dom, "T-002").is_none());
    assert_eq!(assert_row(&app.dom, "T-001", true), first);
    toggle_lane(&mut app.dom, ActiveLane::NeedsYou);
    assert_row(&app.dom, "T-002", false);
    assert_eq!(assert_row(&app.dom, "T-001", true), first);

    app.shutdown().await;
}

#[test]
fn fleet_css_covers_ticket_row_grid_and_selection_classes() {
    for class in [
        TICKET_ROW_BASE_CLASS,
        TICKET_ROW_SELECTED_CLASS,
        TICKET_ROW_UNSELECTED_CLASS,
        TICKET_DIFF_CLASS,
        DIFF_ADDED_TEXT,
        DIFF_REMOVED_TEXT,
        FAILED_TEXT,
        TICKET_ITEM_CLASS,
    ]
    .into_iter()
    .flat_map(str::split_whitespace)
    {
        css::assert_class(class);
    }
}
