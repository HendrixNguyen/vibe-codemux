use std::{
    any::Any,
    cell::RefCell,
    collections::BTreeMap,
    ffi::OsString,
    future::Future,
    io,
    rc::Rc,
    sync::Mutex,
    time::{Duration, Instant},
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, PROTOCOL_VERSION, RequestError, ServerEvent,
    StyledRun, Vt100Snapshot,
};
use dioxus::{
    core::{
        AttributeValue, DynamicNode, ElementId, Mutation, TemplateAttribute, TemplateNode, VNode,
    },
    html::{self, geometry::PixelsSize},
    prelude::*,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    time::timeout,
};
use ui_app::terminal_canvas::{
    CellMetrics, DEFAULT_BG, DEFAULT_FG, MAX_TERMINAL_CELLS, PtyResizeConfig, PtyResizeDispatcher,
    PtyResizeError, TERMINAL_CANVAS_CLASS, TERMINAL_CURSOR_CLASS, TERMINAL_EMPTY_CLASS,
    TERMINAL_GRID_CLASS, TERMINAL_ROW_CLASS, Vt100TerminalCanvas, compute_grid_size,
    cursor_overlay_style, format_run_style, should_render_cursor,
};

#[path = "support/click.rs"]
mod click;
#[path = "support/css.rs"]
mod css;
#[allow(dead_code)]
#[path = "support/ipc.rs"]
mod ipc;
mod support;

use ipc::{DEADLINE, private_endpoint};

const TICKET: &str = "T-33";
const OK: ControlReply = ControlReply::Ok { ticket_id: None };
const FULL: (u16, u16) = (40, 120);
const NO_CONNECTION: Duration = Duration::from_millis(100);
static EVENT_CONVERTER: Mutex<()> = Mutex::new(());

fn plain(text: impl Into<String>) -> StyledRun {
    StyledRun {
        foreground: DEFAULT_FG,
        background: DEFAULT_BG,
        bold: false,
        italic: false,
        underline: false,
        text: text.into(),
    }
}

fn snapshot(rows: Vec<Vec<StyledRun>>) -> Vt100Snapshot {
    Vt100Snapshot {
        cursor_x: 0,
        cursor_y: 0,
        cursor_visible: true,
        rows,
    }
}

fn full_grid() -> Vt100Snapshot {
    snapshot(
        (0..FULL.0)
            .map(|row| {
                vec![
                    plain(format!("{row:02}{}", "a".repeat(28))),
                    StyledRun {
                        foreground: [51, 104, 165],
                        bold: true,
                        ..plain("b".repeat(30))
                    },
                    StyledRun {
                        background: [22, 29, 41],
                        italic: true,
                        ..plain("c".repeat(30))
                    },
                    StyledRun {
                        underline: true,
                        ..plain("d".repeat(30))
                    },
                ]
            })
            .collect(),
    )
}

#[derive(Clone)]
struct CanvasFixture {
    initial: Option<Vt100Snapshot>,
    endpoint: OsString,
    signals: Rc<RefCell<Option<CanvasSignals>>>,
    events: Rc<RefCell<Vec<CanvasEvent>>>,
}

#[derive(Clone, Copy)]
struct CanvasSignals {
    snapshot: Signal<Option<Vt100Snapshot>>,
    ticket_id: Signal<String>,
}

#[derive(Debug, PartialEq)]
enum CanvasEvent {
    Resize((u16, u16)),
    Click,
    Key(html::Key),
}

fn canvas_fixture() -> Element {
    let fixture: CanvasFixture = use_context();
    let snapshot = use_signal(|| fixture.initial.clone());
    let ticket_id = use_signal(|| TICKET.to_owned());
    let ticket = ticket_id();
    *fixture.signals.borrow_mut() = Some(CanvasSignals {
        snapshot,
        ticket_id,
    });

    let resize_events = Rc::clone(&fixture.events);
    let click_events = Rc::clone(&fixture.events);
    rsx! {
        Vt100TerminalCanvas {
            snapshot,
            ticket_id: ticket,
            endpoint: fixture.endpoint,
            cell_metrics: CellMetrics { width_px: 10.0, height_px: 20.0 },
            resize_config: immediate(),
            on_resize: move |size| resize_events.borrow_mut().push(CanvasEvent::Resize(size)),
            on_click: move |_| click_events.borrow_mut().push(CanvasEvent::Click),
            on_keydown: move |event: KeyboardEvent| {
                fixture.events.borrow_mut().push(CanvasEvent::Key(event.key()));
            },
        }
    }
}

fn fixture(initial: Option<Vt100Snapshot>, endpoint: OsString) -> (VirtualDom, CanvasFixture) {
    let fixture = CanvasFixture {
        initial,
        endpoint,
        signals: Rc::default(),
        events: Rc::default(),
    };
    let dom = VirtualDom::new(canvas_fixture);
    dom.provide_root_context(fixture.clone());
    (dom, fixture)
}

fn mount(initial: Option<Vt100Snapshot>) -> (VirtualDom, CanvasSignals, Vec<Mutation>) {
    let (mut dom, fixture) = fixture(initial, OsString::new());
    let edits = dom.rebuild_to_vec().edits;
    let signals = fixture.signals.borrow().unwrap();
    (dom, signals, edits)
}

fn listener(edits: &[Mutation], event: &str) -> ElementId {
    edits
        .iter()
        .find_map(|edit| match edit {
            Mutation::NewEventListener { name, id } if name == event => Some(*id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing {event} listener"))
}

// Resolve static and dynamic template nodes together so the tests see the mounted
// hierarchy, including attributes that never appear in the mutation stream.
#[derive(Default)]
struct Node {
    tag: &'static str,
    attrs: BTreeMap<&'static str, String>,
    children: Vec<Node>,
}

impl Node {
    fn canvas(dom: &VirtualDom) -> Self {
        let mut roots = Self::roots(dom, dom.base_scope().root_node());
        assert_eq!(roots.len(), 1);
        roots.pop().unwrap()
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
        match node {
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
                                if let AttributeValue::Text(value) = &attr.value {
                                    resolved.attrs.insert(attr.name, value.clone());
                                }
                            }
                        }
                    }
                }
                vec![resolved]
            }
            TemplateNode::Dynamic { id } => match &vnode.dynamic_nodes[*id] {
                DynamicNode::Fragment(nodes) => nodes
                    .iter()
                    .flat_map(|node| Self::roots(dom, node))
                    .collect(),
                DynamicNode::Component(component) => {
                    let scope = component.mounted_scope(*id, vnode, dom).unwrap();
                    Self::roots(dom, scope.root_node())
                }
                DynamicNode::Text(_) | DynamicNode::Placeholder(_) => Vec::new(),
            },
            TemplateNode::Text { .. } => Vec::new(),
        }
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }

    fn grid(&self) -> &Self {
        let [grid] = self.children.as_slice() else {
            panic!("expected one terminal grid");
        };
        assert_eq!(grid.attr("data-terminal-grid"), Some("true"));
        grid
    }

    fn rows(&self) -> impl Iterator<Item = &Self> {
        self.grid()
            .children
            .iter()
            .filter(|node| node.attr("data-terminal-row").is_some())
    }

    fn cursor(&self) -> Option<&Self> {
        self.grid()
            .children
            .iter()
            .find(|node| node.attr("data-terminal-cursor") == Some("true"))
    }
}

#[test]
fn tc_33_01_true_color_and_default_style() {
    let colored = StyledRun {
        foreground: [255, 128, 64],
        background: [12, 34, 56],
        ..plain("color")
    };
    let default = plain("default");
    let expected = "color:rgb(255,128,64);background-color:rgb(12,34,56);";
    assert_eq!(format_run_style(&colored).as_deref(), Some(expected));
    assert_eq!(format_run_style(&default), None);

    let (dom, _, _) = mount(Some(snapshot(vec![vec![colored, default]])));
    let canvas = Node::canvas(&dom);
    let spans = &canvas.rows().next().unwrap().children;
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0].tag, "span");
    assert_eq!(spans[0].attr("style"), Some(expected));
    assert_eq!(spans[1].tag, "span");
    assert_eq!(spans[1].attr("style"), None);
}

#[test]
fn tc_33_02_text_attributes_are_independent_and_ordered() {
    let cases = [
        (
            StyledRun {
                bold: true,
                ..plain("bold")
            },
            "font-weight:700;",
        ),
        (
            StyledRun {
                italic: true,
                ..plain("italic")
            },
            "font-style:italic;",
        ),
        (
            StyledRun {
                underline: true,
                ..plain("underline")
            },
            "text-decoration:underline;",
        ),
        (
            StyledRun {
                bold: true,
                italic: true,
                underline: true,
                foreground: [1, 2, 3],
                background: [4, 5, 6],
                ..plain("combined")
            },
            "color:rgb(1,2,3);background-color:rgb(4,5,6);font-weight:700;font-style:italic;text-decoration:underline;",
        ),
    ];
    let runs = cases.iter().map(|(run, _)| run.clone()).collect();
    let (dom, _, _) = mount(Some(snapshot(vec![runs])));
    let canvas = Node::canvas(&dom);
    let spans = &canvas.rows().next().unwrap().children;
    assert_eq!(spans.len(), cases.len());
    for ((run, expected), span) in cases.iter().zip(spans) {
        assert_eq!(format_run_style(run).as_deref(), Some(*expected));
        assert_eq!(span.attr("style"), Some(*expected));
    }
}

#[test]
fn tc_33_03_empty_snapshot_and_preserved_spaces() {
    let (dom, _, _) = mount(None);
    let canvas = Node::canvas(&dom);
    assert_eq!(canvas.grid().children.len(), 1);
    assert_eq!(
        canvas.grid().children[0].attr("data-terminal-empty"),
        Some("true")
    );
    assert_eq!(canvas.rows().count(), 0);
    assert!(canvas.cursor().is_none());

    let (dom, _, _) = mount(Some(snapshot(vec![])));
    assert!(Node::canvas(&dom).grid().children.is_empty());

    let text = "   hello   ";
    let (dom, _) = fixture(Some(snapshot(vec![vec![plain(text)]])), OsString::new());
    let (classes, texts) = support::render(dom);
    assert!(
        classes
            .iter()
            .flat_map(|class| class.split_whitespace())
            .any(|class| class == "whitespace-pre")
    );
    assert_eq!(texts, [text]);
}

#[test]
fn tc_33_04_cursor_position_and_sibling_overlay() {
    assert_eq!(
        cursor_overlay_style(10, 4000),
        "left:10ch;top:72000px;height:18px;"
    );
    for (x, y, top) in [(0, 0, 0), (17, 5, 90), (119, 39, 702)] {
        let mut snap = full_grid();
        snap.cursor_x = x;
        snap.cursor_y = y;
        assert!(should_render_cursor(&snap));
        let (dom, _, _) = mount(Some(snap));
        let canvas = Node::canvas(&dom);
        let overlay = canvas
            .cursor()
            .expect("cursor is a direct child of the grid");
        assert_eq!(canvas.grid().children.len(), 41);
        assert_eq!(overlay.tag, "span");
        assert_eq!(overlay.attr("aria-hidden"), Some("true"));
        assert_eq!(overlay.attr("class"), Some(TERMINAL_CURSOR_CLASS));
        let expected = format!("left:{x}ch;top:{top}px;height:18px;");
        assert_eq!(overlay.attr("style"), Some(expected.as_str()));
    }
}

#[test]
fn tc_33_05_hidden_and_out_of_bounds_cursor() {
    for (visible, row_count, cursor_y) in [
        (false, 1, 0),
        (true, 0, 0),
        (true, 1, 1),
        (true, 1, u16::MAX),
    ] {
        let snap = Vt100Snapshot {
            cursor_visible: visible,
            cursor_y,
            ..snapshot(vec![vec![plain("row")]; row_count])
        };
        assert!(!should_render_cursor(&snap));
        let (dom, _, _) = mount(Some(snap));
        assert!(Node::canvas(&dom).cursor().is_none());
    }
}

#[test]
fn tc_33_06_accessible_focus_target_forwards_events() {
    let (mut dom, fixture) = fixture(None, OsString::new());
    let edits = dom.rebuild_to_vec().edits;
    let canvas = Node::canvas(&dom);
    assert_eq!(canvas.tag, "section");
    for (name, value) in [
        ("id", "vt100-terminal-canvas"),
        ("role", "region"),
        ("aria-label", "Terminal output"),
        ("tabindex", "0"),
        ("data-terminal-canvas", "true"),
        ("data-ticket-id", TICKET),
        ("data-passthrough-target", "true"),
    ] {
        assert_eq!(canvas.attr(name), Some(value));
    }

    let section = listener(&edits, "click");
    assert_eq!(section, listener(&edits, "keydown"));
    assert_ne!(section, listener(&edits, "resize"));
    let _converter = EVENT_CONVERTER.lock().unwrap();
    click::click(&dom, section);
    click::dispatch(&dom, section, "keydown", html::Key::ArrowUp, true);
    assert_eq!(
        *fixture.events.borrow(),
        [CanvasEvent::Click, CanvasEvent::Key(html::Key::ArrowUp)]
    );
}

#[test]
fn tc_33_07_full_grid_uses_one_span_per_run() {
    let (dom, _, _) = mount(Some(full_grid()));
    let canvas = Node::canvas(&dom);
    assert_eq!(canvas.rows().count(), 40);
    let mut span_count = 0;
    for (index, row) in canvas.rows().enumerate() {
        assert_eq!(row.tag, "div");
        assert_eq!(
            row.attr("data-terminal-row"),
            Some(index.to_string().as_str())
        );
        assert_eq!(row.children.len(), 4);
        assert_eq!(row.children[0].attr("style"), None);
        for span in &row.children {
            assert_eq!(span.tag, "span");
            span_count += 1;
        }
    }
    assert_eq!(span_count, 160);
}

fn cursor_id(edits: &[Mutation], x: u16, y: u16) -> ElementId {
    let style = cursor_overlay_style(x, y);
    edits
        .iter()
        .find_map(|edit| match edit {
            Mutation::SetAttribute {
                name: "style",
                value: AttributeValue::Text(value),
                id,
                ..
            } if value == &style => Some(*id),
            _ => None,
        })
        .unwrap()
}

#[test]
fn tc_33_08_only_the_changed_row_and_cursor_produce_edits() {
    let snap = Vt100Snapshot {
        cursor_x: 10,
        cursor_y: 17,
        ..full_grid()
    };
    let original = snap.rows[17][0].text.clone();
    let (mut dom, mut signals, initial) = mount(Some(snap));
    let row_text = initial
        .iter()
        .find_map(|edit| match edit {
            Mutation::CreateTextNode { id, value } if value == &original => Some(*id),
            _ => None,
        })
        .unwrap();
    let cursor = cursor_id(&initial, 10, 17);

    let changed = "x".repeat(30);
    {
        let mut snapshot = signals.snapshot.write();
        let snapshot = snapshot.as_mut().unwrap();
        snapshot.rows[17][0].text.clone_from(&changed);
        snapshot.cursor_x = 11;
    }
    let edits = dom.render_immediate_to_vec().edits;
    assert_eq!(edits.len(), 2, "{edits:?}");
    assert!(edits.contains(&Mutation::SetText {
        id: row_text,
        value: changed
    }));
    assert!(edits.iter().any(|edit| matches!(
        edit,
        Mutation::SetAttribute { name: "style", id, value: AttributeValue::Text(style), .. }
            if *id == cursor && style == "left:11ch;top:306px;height:18px;"
    )));
}

#[test]
fn tc_33_09_cursor_only_updates_and_unmount_leave_rows_untouched() {
    let snap = Vt100Snapshot {
        cursor_x: 11,
        cursor_y: 17,
        ..full_grid()
    };
    let (mut dom, mut signals, initial) = mount(Some(snap));
    let cursor = cursor_id(&initial, 11, 17);
    {
        let mut snapshot = signals.snapshot.write();
        let snapshot = snapshot.as_mut().unwrap();
        snapshot.cursor_x = 25;
        snapshot.cursor_y = 19;
    }
    let edits = dom.render_immediate_to_vec().edits;
    assert!(matches!(edits.as_slice(),
        [Mutation::SetAttribute { name: "style", id, value: AttributeValue::Text(style), .. }]
            if *id == cursor && style == "left:25ch;top:342px;height:18px;"
    ));

    signals.snapshot.write().as_mut().unwrap().cursor_visible = false;
    let edits = dom.render_immediate_to_vec().edits;
    assert!(
        matches!(edits.as_slice(),
            [Mutation::CreatePlaceholder { .. }, Mutation::ReplaceWith { id, m: 1 }] if *id == cursor
        ),
        "{edits:?}"
    );
    let canvas = Node::canvas(&dom);
    assert!(canvas.cursor().is_none());
    assert_eq!(canvas.rows().count(), 40);
}

#[test]
fn tc_33_10_frame_budget() {
    const FRAMES: usize = 20;
    const BUDGET: Duration = Duration::from_micros(16_600);
    let (mut dom, mut signals, _) = mount(Some(full_grid()));
    let mut measure = |rows: usize| {
        let mut elapsed = Duration::ZERO;
        let mut peak = Duration::ZERO;
        for frame in 0..FRAMES + 2 {
            let start = Instant::now();
            {
                let mut snapshot = signals.snapshot.write();
                let snapshot = snapshot.as_mut().unwrap();
                snapshot.cursor_x = frame as u16;
                for row in &mut snapshot.rows[..rows] {
                    for run in row {
                        let text = if frame % 2 == 0 { "x" } else { "y" };
                        run.text.clear();
                        for _ in 0..30 {
                            run.text.push_str(text);
                        }
                    }
                }
            }
            let edits = dom.render_immediate_to_vec().edits;
            assert!(
                edits
                    .iter()
                    .any(|edit| matches!(edit, Mutation::SetText { .. }))
            );
            let elapsed_frame = start.elapsed();
            if frame >= 2 {
                elapsed += elapsed_frame;
                peak = peak.max(elapsed_frame);
            }
        }
        (elapsed / FRAMES as u32, peak)
    };
    let (incremental, incremental_peak) = measure(1);
    let (full, full_peak) = measure(40);
    eprintln!(
        "120×40 (20 measured frames): incremental {:.3} ms/frame (peak {:.3}), full redraw {:.3} ms/frame (peak {:.3})",
        incremental.as_secs_f64() * 1000.0,
        incremental_peak.as_secs_f64() * 1000.0,
        full.as_secs_f64() * 1000.0,
        full_peak.as_secs_f64() * 1000.0,
    );
    assert!(incremental < BUDGET, "{incremental:?}");
    #[cfg(not(debug_assertions))]
    assert!(full <= BUDGET, "{full:?}");
    #[cfg(debug_assertions)]
    assert!(full <= Duration::from_millis(100), "{full:?}");
}

#[test]
fn tc_33_11_grid_flooring_and_invalid_measurements() {
    let metrics = CellMetrics::default();
    assert_eq!(
        metrics,
        CellMetrics {
            width_px: 7.8,
            height_px: 18.0
        }
    );
    for (width, height, expected) in [
        (936.0, 720.0, FULL),
        (624.0, 432.0, (24, 80)),
        (940.0, 735.0, FULL),
        (1.0, 1.0, (1, 1)),
    ] {
        assert_eq!(
            compute_grid_size(width, height, metrics.width_px, metrics.height_px),
            Some(expected)
        );
    }
    for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for index in 0..4 {
            let mut dims = [936.0, 720.0, 7.8, 18.0];
            dims[index] = invalid;
            let [width, height, cell_width, cell_height] = dims;
            assert_eq!(
                compute_grid_size(width, height, cell_width, cell_height),
                None
            );
        }
    }
}

#[test]
fn tc_33_12_grid_respects_cell_cap_and_preserves_proportions() {
    assert_eq!(compute_grid_size(256.0, 128.0, 1.0, 1.0), Some((90, 181)));
    for (width, height, metric) in [
        (1.0, 20_000.0, 1.0),
        (20_000.0, 1.0, 1.0),
        (16_384.0, 16_384.0, 1.0),
        (f64::MAX, f64::MAX, f64::MIN_POSITIVE),
        (f64::MIN_POSITIVE, f64::MAX, f64::MAX),
    ] {
        let (rows, cols) = compute_grid_size(width, height, metric, metric).unwrap();
        assert!(rows >= 1 && cols >= 1);
        assert!(u32::from(rows) * u32::from(cols) <= MAX_TERMINAL_CELLS);
    }
}

#[derive(Clone, Copy)]
struct ResizeMeasurements {
    content: Option<PixelsSize>,
    border: PixelsSize,
}

impl html::HasResizeData for ResizeMeasurements {
    fn get_content_box_size(&self) -> html::ResizeResult<PixelsSize> {
        self.content.ok_or(html::ResizeError::NotSupported)
    }

    fn get_border_box_size(&self) -> html::ResizeResult<PixelsSize> {
        Ok(self.border)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct ResizeEventConverter;

macro_rules! unsupported_events {
    ($($convert:ident -> $data:ident),+ $(,)?) => {
        $(
            fn $convert(&self, _: &html::PlatformEventData) -> html::$data {
                unreachable!("only resize is supported by this fixture")
            }
        )+
    };
}

impl html::HtmlEventConverter for ResizeEventConverter {
    fn convert_resize_data(&self, data: &html::PlatformEventData) -> html::ResizeData {
        html::ResizeData::new(*data.downcast::<ResizeMeasurements>().unwrap())
    }

    unsupported_events! {
        convert_animation_data -> AnimationData,
        convert_cancel_data -> CancelData,
        convert_clipboard_data -> ClipboardData,
        convert_composition_data -> CompositionData,
        convert_drag_data -> DragData,
        convert_focus_data -> FocusData,
        convert_form_data -> FormData,
        convert_image_data -> ImageData,
        convert_keyboard_data -> KeyboardData,
        convert_media_data -> MediaData,
        convert_mounted_data -> MountedData,
        convert_mouse_data -> MouseData,
        convert_pointer_data -> PointerData,
        convert_scroll_data -> ScrollData,
        convert_selection_data -> SelectionData,
        convert_toggle_data -> ToggleData,
        convert_touch_data -> TouchData,
        convert_transition_data -> TransitionData,
        convert_visible_data -> VisibleData,
        convert_wheel_data -> WheelData,
    }
}

fn resize_event(
    dom: &VirtualDom,
    grid: ElementId,
    content: Option<(f64, f64)>,
    border: (f64, f64),
) {
    let _converter = EVENT_CONVERTER.lock().unwrap();
    html::set_event_converter(Box::new(ResizeEventConverter));
    let measurements = ResizeMeasurements {
        content: content.map(|(w, h)| PixelsSize::new(w, h)),
        border: PixelsSize::new(border.0, border.1),
    };
    let event = dioxus::core::Event::new(
        Rc::new(html::PlatformEventData::new(Box::new(measurements))),
        false,
    );
    dom.runtime().handle_event("resize", event.into_any(), grid);
}

#[tokio::test]
async fn tc_33_13_content_box_fallback_and_ticket_switch() {
    let (mut dom, probe) = fixture(None, OsString::new());
    let grid = listener(&dom.rebuild_to_vec().edits, "resize");
    resize_event(&dom, grid, Some((0.0, 0.0)), (800.0, 480.0));
    assert!(probe.events.borrow().is_empty());
    resize_event(&dom, grid, Some((800.0, 480.0)), (1000.0, 600.0));
    resize_event(&dom, grid, Some((809.0, 499.0)), (1000.0, 600.0));
    resize_event(&dom, grid, None, (1000.0, 600.0));
    assert_eq!(
        *probe.events.borrow(),
        [
            CanvasEvent::Resize((24, 80)),
            CanvasEvent::Resize((30, 100))
        ]
    );

    let mut ipc = MockIpc::new();
    let (mut dom, probe) = fixture(None, ipc.endpoint.clone());
    let grid = listener(&dom.rebuild_to_vec().edits, "resize");
    ipc.no_connection().await;

    resize_event(&dom, grid, Some((800.0, 480.0)), (1000.0, 600.0));
    ipc.acknowledge(TICKET, (24, 80)).await;
    resize_event(&dom, grid, Some((809.0, 499.0)), (1000.0, 600.0));
    ipc.no_connection().await;

    resize_event(&dom, grid, None, (1000.0, 600.0));
    ipc.acknowledge(TICKET, (30, 100)).await;

    let mut signals = probe.signals.borrow().unwrap();
    signals.ticket_id.set("T-NEXT".into());
    let _ = dom.render_immediate_to_vec();
    let _ = dom.render_immediate_to_vec();
    ipc.acknowledge("T-NEXT", (30, 100)).await;
    assert_eq!(
        *probe.events.borrow(),
        [
            CanvasEvent::Resize((24, 80)),
            CanvasEvent::Resize((30, 100)),
            CanvasEvent::Resize((30, 100)),
        ]
    );
    drop(dom);
    ipc.no_connection().await;
}

fn immediate() -> PtyResizeConfig {
    PtyResizeConfig {
        debounce: Duration::ZERO,
        ..PtyResizeConfig::default()
    }
}

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(DEADLINE, future)
        .await
        .expect("AFM-33 fixture timed out")
}

fn resize(ticket_id: &str, (rows, cols): (u16, u16)) -> ClientRequest {
    ClientRequest::PtyResize {
        ticket_id: ticket_id.into(),
        rows,
        cols,
    }
}

#[cfg(unix)]
type MockStream = tokio::net::UnixStream;
#[cfg(windows)]
type MockStream = tokio::net::windows::named_pipe::NamedPipeServer;

struct MockIpc {
    _temp: tempfile::TempDir,
    endpoint: OsString,
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
    #[cfg(windows)]
    listener: MockStream,
}

impl MockIpc {
    fn new() -> Self {
        let (temp, endpoint) = private_endpoint();
        #[cfg(unix)]
        let listener = tokio::net::UnixListener::bind(std::path::Path::new(&endpoint)).unwrap();
        #[cfg(windows)]
        let listener = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&endpoint)
            .unwrap();
        Self {
            _temp: temp,
            endpoint,
            listener,
        }
    }

    fn dispatcher(&self, config: PtyResizeConfig) -> PtyResizeDispatcher {
        PtyResizeDispatcher::with_config(self.endpoint.clone(), TICKET.into(), config).unwrap()
    }

    async fn accept(&mut self) -> io::Result<MockStream> {
        #[cfg(unix)]
        let stream = self.listener.accept().await?.0;
        #[cfg(windows)]
        let stream = {
            self.listener.connect().await?;
            let next =
                tokio::net::windows::named_pipe::ServerOptions::new().create(&self.endpoint)?;
            std::mem::replace(&mut self.listener, next)
        };
        Ok(stream)
    }

    async fn request(&mut self, ticket_id: &str, size: (u16, u16)) -> Exchange {
        let mut stream = BufReader::new(bounded(self.accept()).await.unwrap());
        let mut raw = Vec::new();
        bounded(stream.read_until(b'\n', &mut raw)).await.unwrap();
        assert_eq!(raw.last(), Some(&b'\n'));
        let message: ControlMessage<ClientRequest> = serde_json::from_slice(&raw).unwrap();
        assert_eq!(message.protocol_version, PROTOCOL_VERSION);
        assert_eq!(message.payload, resize(ticket_id, size));
        Exchange { stream, raw }
    }

    async fn acknowledge(&mut self, ticket_id: &str, size: (u16, u16)) {
        self.request(ticket_id, size).await.reply(OK).await;
    }

    async fn no_connection(&mut self) {
        assert!(
            timeout(NO_CONNECTION, self.accept()).await.is_err(),
            "unexpected resize connection"
        );
    }
}

struct Exchange {
    stream: BufReader<MockStream>,
    raw: Vec<u8>,
}

impl Exchange {
    async fn write_frame(&mut self, mut bytes: Vec<u8>) {
        bytes.push(b'\n');
        bounded(self.stream.write_all(&bytes)).await.unwrap();
    }

    async fn reply(mut self, reply: ControlReply) {
        self.write_frame(serde_json::to_vec(&ControlMessage::new(reply)).unwrap())
            .await;
        self.disconnected().await;
    }

    async fn disconnected(mut self) {
        let error = bounded(self.stream.read_u8()).await.unwrap_err();
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
            ),
            "expected disconnect after a single request, got {error}"
        );
    }
}

#[test]
fn tc_33_14_default_config_and_local_validation() {
    assert_eq!(
        PtyResizeConfig::default(),
        PtyResizeConfig {
            timeout: Duration::from_secs(3),
            debounce: Duration::from_millis(20),
        }
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ipc = runtime.block_on(async { MockIpc::new() });
    for (endpoint, ticket, config) in [
        (OsString::new(), TICKET, immediate()),
        (ipc.endpoint.clone(), "", immediate()),
        (
            ipc.endpoint.clone(),
            TICKET,
            PtyResizeConfig {
                timeout: Duration::ZERO,
                ..immediate()
            },
        ),
    ] {
        assert!(matches!(
            PtyResizeDispatcher::with_config(endpoint, ticket.into(), config),
            Err(PtyResizeError::InvalidInput)
        ));
    }
    let dispatcher = ipc.dispatcher(immediate());
    for (rows, cols) in [(0, 80), (24, 0), (200, 100)] {
        assert_eq!(
            dispatcher.submit(rows, cols),
            Err(PtyResizeError::InvalidInput)
        );
    }
    runtime.block_on(async {
        assert_eq!(dispatcher.shutdown().await, Ok(()));
        ipc.no_connection().await;
    });
}

#[tokio::test]
async fn tc_33_15_wire_request_and_interleaved_event() {
    let mut ipc = MockIpc::new();
    let dispatcher = ipc.dispatcher(immediate());
    assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(true));
    let mut exchange = ipc.request(TICKET, FULL).await;
    assert_eq!(exchange.raw, b"{\"protocol_version\":1,\"request\":\"pty_resize\",\"ticket_id\":\"T-33\",\"rows\":40,\"cols\":120}\n");
    let event = ControlMessage::new(ServerEvent::ActiveWorktreeCount { count: 1 });
    exchange
        .write_frame(serde_json::to_vec(&event).unwrap())
        .await;
    exchange.reply(OK).await;
    assert_eq!(bounded(dispatcher.flush()).await, Ok(()));
    ipc.no_connection().await;
}

#[tokio::test]
async fn tc_33_16_dedup_pending_active_and_delivered_sizes() {
    let mut ipc = MockIpc::new();
    let dispatcher = ipc.dispatcher(immediate());
    assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(true));
    assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(false));
    ipc.acknowledge(TICKET, FULL).await;
    assert_eq!(bounded(dispatcher.flush()).await, Ok(()));
    assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(false));
    ipc.no_connection().await;

    assert_eq!(dispatcher.submit(30, 100), Ok(true));
    let active = ipc.request(TICKET, (30, 100)).await;
    assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(true));
    assert_eq!(dispatcher.submit(30, 100), Ok(true));
    active.reply(OK).await;
    assert_eq!(bounded(dispatcher.flush()).await, Ok(()));
    ipc.no_connection().await;
}

#[tokio::test]
async fn tc_33_17_latest_wins_during_delivery_and_debounce() {
    let mut ipc = MockIpc::new();
    let dispatcher = ipc.dispatcher(immediate());
    assert_eq!(dispatcher.submit(30, 100), Ok(true));
    let active = ipc.request(TICKET, (30, 100)).await;
    for (r, c) in [(32, 105), (35, 110), FULL] {
        assert_eq!(dispatcher.submit(r, c), Ok(true));
    }
    assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(false));
    active.reply(OK).await;
    ipc.acknowledge(TICKET, FULL).await;
    assert_eq!(bounded(dispatcher.shutdown()).await, Ok(()));
    ipc.no_connection().await;

    let dispatcher = ipc.dispatcher(PtyResizeConfig {
        debounce: Duration::from_millis(40),
        ..immediate()
    });
    for (r, c) in [(25, 80), (30, 90), (36, 110)] {
        assert_eq!(dispatcher.submit(r, c), Ok(true));
    }
    ipc.acknowledge(TICKET, (36, 110)).await;
    assert_eq!(bounded(dispatcher.flush()).await, Ok(()));
    ipc.no_connection().await;
}

#[tokio::test]
async fn tc_33_18_error_reporting_and_no_automatic_retry() {
    let mut ipc = MockIpc::new();
    let dispatcher = ipc.dispatcher(immediate());
    for (code, (rows, cols)) in [
        (RequestError::Busy, FULL),
        (RequestError::InvalidRequest, (36, 110)),
    ] {
        let expected = PtyResizeError::Rejected(code);
        assert!(expected.is_recoverable());
        assert_eq!(dispatcher.submit(rows, cols), Ok(true));
        ipc.request(TICKET, (rows, cols))
            .await
            .reply(ControlReply::Error { code })
            .await;
        assert_eq!(bounded(dispatcher.flush()).await, Err(expected));
        assert_eq!(dispatcher.last_error(), Some(expected));
        assert_eq!(bounded(dispatcher.flush()).await, Ok(()));
        ipc.no_connection().await;

        assert_eq!(dispatcher.submit(rows, cols), Ok(true));
        ipc.acknowledge(TICKET, (rows, cols)).await;
        assert_eq!(bounded(dispatcher.flush()).await, Ok(()));
        assert_eq!(dispatcher.last_error(), Some(expected));
    }

    for code in [RequestError::NotFound, RequestError::SessionIo] {
        let dispatcher = ipc.dispatcher(immediate());
        assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(true));
        let active = ipc.request(TICKET, FULL).await;
        assert_eq!(dispatcher.submit(36, 110), Ok(true));
        let mut flush = std::pin::pin!(dispatcher.flush());
        tokio::select! {
            biased;
            result = &mut flush => panic!("flush completed before the reply: {result:?}"),
            () = std::future::ready(()) => {}
        }
        let expected = PtyResizeError::Rejected(code);
        active.reply(ControlReply::Error { code }).await;
        assert_eq!(bounded(flush).await, Err(expected));
        assert_failed(&dispatcher, expected).await;
        ipc.no_connection().await;
    }

    for reply_timeout in [false, true] {
        let dispatcher = ipc.dispatcher(PtyResizeConfig {
            timeout: Duration::from_millis(500),
            ..immediate()
        });
        assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(true));
        let active = ipc.request(TICKET, FULL).await;
        if reply_timeout {
            assert_failed(&dispatcher, PtyResizeError::ReplyLost).await;
            active.disconnected().await;
        } else {
            drop(active);
            assert_failed(&dispatcher, PtyResizeError::ReplyLost).await;
        }
        ipc.no_connection().await;
    }

    let (_temp, unbound) = private_endpoint();
    let dispatcher = PtyResizeDispatcher::with_config(unbound, TICKET.into(), immediate()).unwrap();
    assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(true));
    assert_failed(&dispatcher, PtyResizeError::ConnectFailed).await;
}

async fn assert_failed(dispatcher: &PtyResizeDispatcher, expected: PtyResizeError) {
    assert!(!expected.is_recoverable());
    assert_eq!(bounded(dispatcher.flush()).await, Err(expected));
    assert_eq!(dispatcher.last_error(), Some(expected));
    assert_eq!(dispatcher.submit(24, 80), Err(PtyResizeError::Closed));
}

#[tokio::test]
async fn tc_33_19_bounded_drop_and_graceful_drain() {
    let mut ipc = MockIpc::new();
    let drop_promptly = |dispatcher: PtyResizeDispatcher| {
        let start = Instant::now();
        drop(dispatcher);
        assert!(start.elapsed() < Duration::from_secs(1));
    };
    drop_promptly(ipc.dispatcher(immediate()));

    let dispatcher = ipc.dispatcher(PtyResizeConfig {
        timeout: Duration::from_secs(30),
        ..immediate()
    });
    assert_eq!(dispatcher.submit(30, 100), Ok(true));
    let active = ipc.request(TICKET, (30, 100)).await;
    assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(true));
    drop_promptly(dispatcher);
    active.disconnected().await;
    ipc.no_connection().await;

    let delayed = PtyResizeConfig {
        debounce: Duration::from_secs(30),
        ..immediate()
    };
    let dispatcher = ipc.dispatcher(delayed);
    assert_eq!(dispatcher.submit(30, 100), Ok(true));
    assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(true));
    let (shutdown, ()) = tokio::join!(
        bounded(dispatcher.shutdown()),
        ipc.acknowledge(TICKET, FULL),
    );
    assert_eq!(shutdown, Ok(()));
    ipc.no_connection().await;

    for _ in 0..5 {
        let dispatcher = ipc.dispatcher(delayed);
        assert_eq!(dispatcher.submit(FULL.0, FULL.1), Ok(true));
        drop_promptly(dispatcher);
    }
    ipc.no_connection().await;
}

#[cfg(any(unix, windows))]
mod live {
    use super::*;
    use std::{
        ffi::OsStr,
        fs,
        path::{Path, PathBuf},
    };

    use daemon::{
        local_ipc::{
            IpcServer, RoutedRequest,
            viewport::{ViewportServer, viewport_endpoint},
        },
        project_state::ProjectState,
        session_dispatch::{self, DispatchConfig},
        ticket_session::{SessionOptions, TicketSession},
    };
    use tokio::{
        io::{AsyncRead, AsyncWrite},
        sync::{mpsc, watch},
        task::JoinHandle,
    };

    #[cfg(unix)]
    fn harness(workspace: &Path) -> (&'static str, Vec<String>) {
        let script = workspace.join("fixture.sh");
        fs::write(
            &script,
            r#"set -eu
printf 'AFM-33 ready\n'
: > ready
for step in $(seq 1 600); do
    [ ! -f release ] || exit 0
    sleep 0.1
done
exit 1
"#,
        )
        .unwrap();
        ("/bin/sh", vec![script.to_str().unwrap().into()])
    }

    #[cfg(windows)]
    fn harness(workspace: &Path) -> (&'static str, Vec<String>) {
        let script = workspace.join("fixture.ps1");
        fs::write(
            &script,
            r#"$ErrorActionPreference = 'Stop'
Write-Output 'AFM-33 ready'
[IO.File]::WriteAllText((Join-Path $PSScriptRoot 'ready'), '')
$timer = [Diagnostics.Stopwatch]::StartNew()
while (-not [IO.File]::Exists((Join-Path $PSScriptRoot 'release'))) {
    if ($timer.Elapsed.TotalSeconds -ge 60) { throw 'Fixture release timed out' }
    Start-Sleep -Milliseconds 100
}
"#,
        )
        .unwrap();
        let mut args = [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ]
        .map(str::to_owned)
        .to_vec();
        args.push(script.to_str().unwrap().into());
        ("powershell.exe", args)
    }

    async fn stopped(mut stop: watch::Receiver<bool>) {
        let _ = stop.wait_for(|stopped| *stopped).await;
    }

    async fn relay(
        mut requests: mpsc::Receiver<RoutedRequest>,
        forward: mpsc::Sender<RoutedRequest>,
        observed: mpsc::UnboundedSender<ClientRequest>,
        stop: watch::Receiver<bool>,
    ) -> io::Result<()> {
        tokio::select! {
            biased;
            () = stopped(stop) => Ok(()),
            () = async {
                while let Some(command) = requests.recv().await {
                    let _ = observed.send(command.request.clone());
                    if forward.send(command).await.is_err() {
                        break;
                    }
                }
            } => Ok(()),
        }
    }

    struct LiveDaemon {
        _temp: tempfile::TempDir,
        workspace: PathBuf,
        endpoint: OsString,
        stop: watch::Sender<bool>,
        observed: mpsc::UnboundedReceiver<ClientRequest>,
        tasks: [JoinHandle<io::Result<()>>; 4],
    }

    impl LiveDaemon {
        async fn start() -> Self {
            let (temp, endpoint) = private_endpoint();
            let workspace = temp.path().join("workspace");
            let state = temp.path().join("state");
            fs::create_dir_all(workspace.join(".fleet")).unwrap();
            fs::create_dir(&state).unwrap();
            let (binary, args) = harness(&workspace);
            fs::write(
                workspace.join(".fleet/harnesses.toml"),
                format!(
                    "[harnesses.fixture]\nbinary = {}\ninteractive_args = {}\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n",
                    serde_json::json!(binary), serde_json::json!(args),
                ),
            ).unwrap();

            let server = IpcServer::bind(&endpoint).unwrap();
            let viewport = ViewportServer::bind(&endpoint).unwrap();
            let registry = viewport.registry();
            let events = server.publisher();
            let projects = ProjectState::initialize(&state, None, &events).unwrap();
            let session = TicketSession::start(
                &SessionOptions {
                    workspace: workspace.clone(),
                    ticket: TICKET.into(),
                    harness: "fixture".into(),
                },
                registry.clone(),
                &endpoint,
            )
            .unwrap();
            let (to_relay, from_server) = mpsc::channel(4);
            let (to_router, from_relay) = mpsc::channel(4);
            let (record, observed) = mpsc::unbounded_channel();
            let (stop, stop_rx) = watch::channel(false);
            let tasks = [
                tokio::spawn(server.run_with_requests(stopped(stop_rx.clone()), Some(to_relay))),
                tokio::spawn(viewport.run(stopped(stop_rx.clone()))),
                tokio::spawn(relay(from_server, to_router, record, stop_rx.clone())),
                tokio::spawn(session_dispatch::run(
                    Some(session),
                    DispatchConfig {
                        projects,
                        worktree_root: temp.path().join("worktrees"),
                        ipc_endpoint: endpoint.clone(),
                    },
                    registry,
                    from_relay,
                    events,
                    stopped(stop_rx),
                )),
            ];
            let daemon = Self {
                _temp: temp,
                workspace,
                endpoint,
                stop,
                observed,
                tasks,
            };
            let ready = daemon.workspace.join("ready");
            timeout(Duration::from_secs(30), async {
                while !ready.is_file() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("native PTY fixture did not start");
            daemon
        }

        fn signal_shutdown(&self) {
            let _ = fs::write(self.workspace.join("release"), []);
            self.stop.send_replace(true);
        }

        async fn shutdown(mut self) {
            self.signal_shutdown();
            for task in &mut self.tasks {
                bounded(task).await.unwrap().unwrap();
            }
        }
    }

    impl Drop for LiveDaemon {
        fn drop(&mut self) {
            self.signal_shutdown();
        }
    }

    async fn subscribe(control_endpoint: &OsStr) -> impl AsyncRead + AsyncWrite + Unpin + use<> {
        let endpoint = viewport_endpoint(control_endpoint);
        #[cfg(unix)]
        let mut stream = tokio::net::UnixStream::connect(std::path::Path::new(&endpoint))
            .await
            .unwrap();
        #[cfg(windows)]
        let mut stream = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&endpoint)
            .unwrap();
        stream
            .write_all(format!("{TICKET}\n").as_bytes())
            .await
            .unwrap();
        stream
    }

    // Read a bounded AFM-4 frame directly so the live wire fixture needs no codec dependencies.
    async fn read_snapshot(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vt100Snapshot> {
        let prefix = stream.read_u32().await?;
        let size = prefix & 0x7fff_ffff;
        assert!(
            (6..=1024 * 1024).contains(&size),
            "invalid viewport frame size {size}"
        );
        let extended = prefix >> 31 != 0;
        let mut payload = vec![0; size as usize];
        stream.read_exact(&mut payload).await?;
        let mut frame = io::Cursor::new(payload);
        let cursor_x = frame.read_u16().await?;
        let cursor_y = frame.read_u16().await?;
        let row_count = frame.read_u16().await?;
        let cursor_visible = !extended || frame.read_u8().await? & 1 == 0;
        let mut rows = Vec::with_capacity(usize::from(row_count));
        for _ in 0..row_count {
            let run_count = frame.read_u16().await?;
            let mut runs = Vec::with_capacity(usize::from(run_count));
            for _ in 0..run_count {
                let mut foreground = [0; 3];
                let mut background = [0; 3];
                frame.read_exact(&mut foreground).await?;
                frame.read_exact(&mut background).await?;
                let flags = frame.read_u8().await?;
                let mut text = vec![0; usize::from(frame.read_u16().await?)];
                frame.read_exact(&mut text).await?;
                runs.push(StyledRun {
                    foreground,
                    background,
                    bold: flags & 1 != 0,
                    italic: flags & 2 != 0,
                    underline: extended && flags & 4 != 0,
                    text: String::from_utf8(text).expect("UTF-8 viewport run"),
                });
            }
            rows.push(runs);
        }
        assert_eq!(frame.position(), u64::from(size));
        Ok(Vt100Snapshot {
            cursor_x,
            cursor_y,
            cursor_visible,
            rows,
        })
    }

    #[tokio::test]
    async fn tc_33_20_live_pty_resize_reaches_viewport_and_canvas() {
        let mut live = LiveDaemon::start().await;
        let mut viewport = bounded(subscribe(&live.endpoint)).await;
        let initial = bounded(read_snapshot(&mut viewport)).await.unwrap();
        assert_eq!(initial.rows.len(), 24);
        let (mut dom, mut signals, _) = mount(Some(initial));
        assert_eq!(Node::canvas(&dom).rows().count(), 24);

        let dispatcher = PtyResizeDispatcher::new(live.endpoint.clone(), TICKET.into()).unwrap();
        assert_eq!(dispatcher.submit(36, 110), Ok(true));
        assert_eq!(bounded(dispatcher.flush()).await, Ok(()));
        assert_eq!(
            bounded(live.observed.recv()).await,
            Some(resize(TICKET, (36, 110)))
        );
        let resized = bounded(async {
            loop {
                let snapshot = read_snapshot(&mut viewport).await.unwrap();
                if snapshot.rows.len() == 36 {
                    break snapshot;
                }
            }
        })
        .await;
        signals.snapshot.set(Some(resized));
        let _ = dom.render_immediate_to_vec();
        assert_eq!(Node::canvas(&dom).rows().count(), 36);
        assert_eq!(bounded(dispatcher.shutdown()).await, Ok(()));

        let missing = PtyResizeDispatcher::new(live.endpoint.clone(), "T-MISSING".into()).unwrap();
        assert_eq!(missing.submit(36, 110), Ok(true));
        assert_failed(&missing, PtyResizeError::Rejected(RequestError::NotFound)).await;
        assert_eq!(
            bounded(live.observed.recv()).await,
            Some(resize("T-MISSING", (36, 110)))
        );
        drop(viewport);
        live.shutdown().await;
    }
}

#[test]
fn tc_33_21_compiled_css_preserves_ticket_animation_and_covers_canvas() {
    let css = css::FLEET_CSS;
    assert!(css.contains("@media (prefers-reduced-motion:no-preference){.ticket-lane-item{animation:ticket-lane-enter .16s ease-out}}"));
    let lane = css.find("@keyframes ticket-lane-enter").unwrap();
    let blink = css.find("@media (prefers-reduced-motion:no-preference){.terminal-cursor{animation:terminal-cursor-blink 1.1s step-end infinite}}").unwrap();
    let keyframes = css.find("@keyframes terminal-cursor-blink").unwrap();
    assert!(lane < blink && blink < keyframes);
    assert_eq!(css.matches("animation:terminal-cursor-blink").count(), 1);

    for class in [
        TERMINAL_CANVAS_CLASS,
        TERMINAL_GRID_CLASS,
        TERMINAL_ROW_CLASS,
        TERMINAL_CURSOR_CLASS,
        TERMINAL_EMPTY_CLASS,
    ]
    .iter()
    .flat_map(|classes| classes.split_whitespace())
    {
        if class == "bg-[#050507]" {
            assert!(css.contains(r".bg-\[\#050507\]{"));
        } else {
            css::assert_class(class);
        }
    }
}
