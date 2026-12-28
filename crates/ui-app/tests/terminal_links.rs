use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    rc::Rc,
    sync::Arc,
};

use core_protocol::{MAX_TERMINAL_URL_BYTES, REJECTED_HYPERLINK, StyledRun, Vt100Snapshot};
use daemon::local_ipc::viewport::{ViewportInput, ViewportServer};
use dioxus::{html::input_data::MouseButton, prelude::*};
use tokio::{sync::oneshot, time::timeout};
use ui_app::{
    terminal_canvas::{TERMINAL_LINK_CLASS, Vt100TerminalCanvas, format_link_run_style},
    terminal_links::{
        LinkOpener, UrlOpenError, extract_snapshot_links, is_link_open_click, validate_external_url,
    },
    viewport_stream::{ViewportStreamStatus, ViewportSubscription},
};

#[path = "support/css.rs"]
mod css;
#[allow(dead_code)]
#[path = "support/click.rs"]
mod events;
#[allow(dead_code)]
#[path = "support/inspection.rs"]
mod inspection;
#[allow(dead_code)]
#[path = "support/ipc.rs"]
mod ipc;

#[path = "support/terminal.rs"]
mod terminal;
use terminal::plain;

const TICKET: &str = "T-113";
const TARGET: &str = "https://auth.example.com/device";

fn snapshot(rows: Vec<Vec<StyledRun>>, wrapped_rows: Vec<u16>) -> Vt100Snapshot {
    Vt100Snapshot {
        cursor_x: 0,
        cursor_y: 0,
        cursor_visible: false,
        rows,
        wrapped_rows: (!wrapped_rows.is_empty()).then_some(wrapped_rows),
    }
}

struct ViewportFixture {
    _socket_dir: tempfile::TempDir,
    input: ViewportInput,
    client: ViewportSubscription,
    stop: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl ViewportFixture {
    fn start((rows, cols): (u16, u16), bytes: &[u8]) -> Self {
        let (_socket_dir, endpoint) = ipc::private_endpoint();
        let server = ViewportServer::bind(&endpoint).unwrap();
        let input = server.registry().register(TICKET, rows, cols).unwrap();
        input.feed(bytes).unwrap();
        let (stop, shutdown) = oneshot::channel();
        let server = tokio::spawn(server.run(async {
            let _ = shutdown.await;
        }));
        let client = ViewportSubscription::connect(endpoint, TICKET.into()).unwrap();
        Self {
            _socket_dir,
            input,
            client,
            stop,
            server,
        }
    }

    async fn snapshot(&mut self) -> Vt100Snapshot {
        timeout(ipc::DEADLINE, async {
            loop {
                self.client.changed().await.unwrap();
                let received = self.client.borrow_and_update();
                assert!(
                    matches!(
                        received.status,
                        ViewportStreamStatus::Connecting | ViewportStreamStatus::Live
                    ),
                    "{:?}",
                    received.status
                );
                if let Some(snapshot) = &received.snapshot {
                    break snapshot.clone();
                }
            }
        })
        .await
        .expect("daemon did not send the viewport")
    }

    async fn stop(self) {
        drop(self.client);
        self.stop.send(()).unwrap();
        timeout(ipc::DEADLINE, self.server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn snapshot_from_pty_bytes(bytes: &[u8], size: (u16, u16)) -> Vt100Snapshot {
    let mut viewport = ViewportFixture::start(size, bytes);
    let snapshot = viewport.snapshot().await;
    viewport.stop().await;
    snapshot
}

#[derive(Clone)]
struct Fixture {
    snapshot: Vt100Snapshot,
    clicks: Rc<Cell<usize>>,
    outer_clicks: Rc<Cell<usize>>,
}

fn fixture_app() -> Element {
    let Fixture {
        snapshot,
        clicks,
        outer_clicks,
    } = use_context();
    let snapshot = use_signal(|| Some(snapshot));
    rsx! {
        section {
            onclick: move |_| outer_clicks.set(outer_clicks.get() + 1),
            Vt100TerminalCanvas {
                snapshot,
                ticket_id: TICKET,
                endpoint: OsString::new(),
                on_click: move |_| clicks.set(clicks.get() + 1),
            }
        }
    }
}

struct MountedLinks {
    dom: VirtualDom,
    fixture: Fixture,
    opened: Rc<RefCell<Vec<String>>>,
}

impl MountedLinks {
    fn mount(snapshot: Vt100Snapshot) -> Self {
        let mut dom = VirtualDom::new(fixture_app);
        let fixture = Fixture {
            snapshot,
            clicks: Rc::default(),
            outer_clicks: Rc::default(),
        };
        let opened = Rc::new(RefCell::new(Vec::new()));
        let recorder = Rc::clone(&opened);
        dom.provide_root_context(fixture.clone());
        dom.provide_root_context(LinkOpener::from_fn(move |url| {
            recorder.borrow_mut().push(url.to_owned());
            Ok(())
        }));
        dom.rebuild_in_place();
        Self {
            dom,
            fixture,
            opened,
        }
    }

    fn link_on_row(&self, row: usize, url: &str) -> inspection::DomNode<'_> {
        inspection::find(&self.dom, &[("data-terminal-row", &row.to_string())])
            .expect("missing terminal row")
            .find(&self.dom, &|node| {
                node.attr("data-terminal-link") == Some("true")
                    && node.attr("data-link-url") == Some(url)
            })
            .expect("missing terminal link")
    }

    fn check_click(&self, row: usize, url: &str, modifiers: Modifiers, should_open: bool) {
        let id = self.link_on_row(row, url).element_id(&self.dom);
        let before = self.opened.borrow().len();
        let clicks = self.fixture.clicks.get();
        let outer = self.fixture.outer_clicks.get();
        let press = events::dispatch(&self.dom, id, "mousedown", modifiers, true);
        assert_eq!(press.default_action_enabled(), !should_open);
        let click = events::click_with_modifiers(&self.dom, id, modifiers);
        assert_eq!(click.default_action_enabled(), !should_open);
        assert_eq!(click.propagates(), !should_open);
        assert_eq!(
            self.fixture.clicks.get(),
            clicks + usize::from(!should_open)
        );
        assert_eq!(
            self.fixture.outer_clicks.get(),
            outer + usize::from(!should_open)
        );
        let opened = self.opened.borrow();
        assert_eq!(opened.len(), before + usize::from(should_open));
        if should_open {
            assert_eq!(opened.last().unwrap(), url);
        }
    }
}

#[tokio::test]
async fn tc_113_01_single_line_urls_preserve_style_and_sentence_punctuation() {
    let frame = snapshot_from_pty_bytes(
        b"Use (https://example.com/\x1b[1;3;4;38;2;20;30;40;48;2;5;6;7ma\x1b[0m). http://localhost:8080/ https://en.wikipedia.org/wiki/Rust_(lang).\r\nno link",
        (3, 120),
    ).await;
    let links = extract_snapshot_links(&frame);
    let linked: Vec<_> = links[0]
        .iter()
        .filter_map(|part| Some((part.run.text.as_str(), part.url.as_deref()?)))
        .collect();
    assert_eq!(
        linked,
        [
            ("https://example.com/", "https://example.com/a"),
            ("a", "https://example.com/a"),
            ("http://localhost:8080/", "http://localhost:8080/"),
            (
                "https://en.wikipedia.org/wiki/Rust_(lang)",
                "https://en.wikipedia.org/wiki/Rust_(lang)"
            ),
        ]
    );
    assert!(links[1].is_empty());

    let style = "color:rgb(20,30,40);background-color:rgb(5,6,7);font-weight:700;font-style:italic;text-decoration:underline;cursor:pointer;";
    assert_eq!(
        format_link_run_style(
            &links[0]
                .iter()
                .find(|segment| segment.run.text == "a")
                .unwrap()
                .run
        ),
        style
    );
    let app = MountedLinks::mount(frame);
    assert!(
        inspection::find(
            &app.dom,
            &[("data-link-url", "https://example.com/a"), ("style", style)]
        )
        .is_some()
    );
    assert!(inspection::canvas_has_text(&app.dom, "no link"));
}

#[tokio::test]
async fn tc_113_02_wraps_reconstruct_the_same_oauth_target_on_every_row() {
    let suffix = "&redirect_uri=https%3A%2F%2Fapp.example%2Fcallback&scope=openid+profile#device";
    let oauth = format!(
        "{TARGET}?client_id={}{suffix}",
        "a".repeat(180 - TARGET.len() - 11 - suffix.len())
    );
    assert_eq!(oauth.len(), 180);
    let frame = snapshot_from_pty_bytes(oauth.as_bytes(), (6, 60)).await;
    assert_eq!(frame.wrapped_rows.as_deref(), Some(&[0, 1][..]));

    let mut legacy = frame.clone();
    legacy.wrapped_rows = None;
    for candidate in [&frame, &legacy] {
        let links = extract_snapshot_links(candidate);
        for row in &links[..3] {
            assert_eq!(row[0].url.as_deref(), Some(oauth.as_str()));
        }
        assert!(links[3..].iter().all(Vec::is_empty));
    }

    let app = MountedLinks::mount(frame);
    for row in 0..3 {
        app.check_click(row, &oauth, Modifiers::CONTROL, true);
    }

    let hard_wrap = snapshot(
        vec![vec![plain(format!("{TARGET} "))], vec![plain("path")]],
        vec![],
    );
    let links = extract_snapshot_links(&hard_wrap);
    assert_eq!(links[0][0].url.as_deref(), Some(TARGET));
    assert!(links[1].is_empty());
}

#[test]
fn tc_113_03_scheme_can_cross_row_and_style_boundaries() {
    let url = "https://auth.example.com/device?code=ABCD-1234";
    for wrapped in [vec![0], vec![]] {
        let frame = snapshot(
            vec![
                vec![plain("Open https:")],
                vec![plain("/"), plain(&url[7..])],
            ],
            wrapped,
        );
        let links = extract_snapshot_links(&frame);
        for row in &links {
            assert!(row.iter().any(|part| part.url.as_deref() == Some(url)));
        }
    }
    let frame = snapshot(
        vec![vec![plain("Open https:"), plain("/"), plain(&url[7..])]],
        vec![],
    );
    assert_eq!(
        extract_snapshot_links(&frame)[0][1].url.as_deref(),
        Some(url)
    );
}

#[tokio::test]
async fn tc_113_07_osc8_label_uses_its_own_target() {
    let input = format!("\x1b]8;id=device;{TARGET}\x1b\\Authorize device\x1b]8;;\x07");
    let frame = snapshot_from_pty_bytes(input.as_bytes(), (2, 60)).await;
    let app = MountedLinks::mount(frame);
    assert!(inspection::canvas_has_text(&app.dom, "Authorize device"));
    assert_eq!(
        app.link_on_row(0, TARGET).attr("title"),
        Some("Ctrl+Click to open: https://auth.example.com/device")
    );
    app.check_click(0, TARGET, Modifiers::CONTROL, true);

    let frame = snapshot(
        vec![vec![StyledRun {
            hyperlink: Some(TARGET.into()),
            ..plain("https://display.example")
        }]],
        vec![],
    );
    let extracted = extract_snapshot_links(&frame);
    assert_eq!(extracted[0][0].url.as_deref(), Some(TARGET));
}

#[test]
fn tc_113_08_modified_primary_clicks_open_and_ordinary_clicks_bubble() {
    let app = MountedLinks::mount(snapshot(vec![vec![plain(TARGET)]], vec![]));
    for modifiers in [
        Modifiers::CONTROL,
        Modifiers::CONTROL | Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK | Modifiers::SCROLL_LOCK,
        Modifiers::META,
        Modifiers::SUPER,
    ] {
        app.check_click(0, TARGET, modifiers, true);
    }
    for modifiers in [
        Modifiers::empty(),
        Modifiers::SHIFT,
        Modifiers::ALT,
        Modifiers::CONTROL | Modifiers::SHIFT,
        Modifiers::CONTROL | Modifiers::ALT_GRAPH,
        Modifiers::META | Modifiers::ALT,
    ] {
        app.check_click(0, TARGET, modifiers, false);
    }
    for button in [
        None,
        Some(MouseButton::Secondary),
        Some(MouseButton::Auxiliary),
    ] {
        assert!(!is_link_open_click(Modifiers::CONTROL, button));
    }
}

#[test]
fn tc_113_10_disallowed_targets_never_reach_the_opener() {
    let oversized = format!("https://example.com/{}", "a".repeat(MAX_TERMINAL_URL_BYTES));
    let invalid = [
        "file:///etc/passwd",
        "file://C:/Windows/win.ini",
        "javascript:alert(1)",
        "data:text/html,<h1>x</h1>",
        "mailto:a@b.com",
        "ftp://example.com",
        "ssh://example.com",
        "vscode://example.com",
        "//example.com",
        "https://",
        "https://-foo",
        "https://:80",
        "https://example.com:0",
        "https://example.com:99999",
        "https://example.com:+80",
        "https://example.com:",
        "https://[not-v6]",
        "https://exa\0mple.com",
        "https://\rexample.com",
        "https://\nexample.com",
        "https://\texample.com",
        "https://\u{2003}example.com",
        "https://exa\u{0081}mple.com",
        "https:// example.com",
        "https://example.com/`id`",
        "https://example.com/\"$(id)\"",
        "https://example.com/<script>",
        "https://example.com/|",
        "https://example.com/\\",
        "https://example.com/^{x}",
        &oversized,
    ];
    let opener = LinkOpener::from_fn(|_| panic!("invalid target reached the backend"));
    for raw in invalid {
        assert!(validate_external_url(raw).is_err(), "{raw:?}");
        assert!(opener.open(raw).is_err(), "{raw:?}");
        let frame = snapshot(vec![vec![plain(raw)]], vec![]);
        let plain_links = extract_snapshot_links(&frame);
        if raw == "https://example.com:" {
            // The plain scanner treats a sentence-final colon as punctuation.
            assert_eq!(
                plain_links[0][0].url.as_deref(),
                Some("https://example.com")
            );
        } else {
            assert!(plain_links[0].is_empty(), "{raw:?}");
        }
    }
    let invalid_osc = snapshot(
        invalid
            .into_iter()
            .map(|raw| {
                vec![StyledRun {
                    hyperlink: Some(raw.to_owned()),
                    ..plain(TARGET)
                }]
            })
            .collect(),
        vec![],
    );
    let app = MountedLinks::mount(invalid_osc);
    assert!(inspection::find(&app.dom, &[("data-terminal-link", "true")]).is_none());

    assert_eq!(
        validate_external_url("HTTPS://[::1]:443/authorize;v=1?q=a+b&url=https%3A%2F%2Fa#ok"),
        Ok("https://[::1]:443/authorize;v=1?q=a+b&url=https%3A%2F%2Fa#ok".into()),
    );
    let upper = MountedLinks::mount(snapshot(vec![vec![plain("HTTP://example.com")]], vec![]));
    upper.check_click(0, "http://example.com", Modifiers::CONTROL, true);
    assert_eq!(
        opener.open("file:///tmp"),
        Err(UrlOpenError::DisallowedScheme)
    );
}

#[test]
fn tc_113_11_checked_in_css_and_link_hover_attributes() {
    let app = MountedLinks::mount(snapshot(vec![vec![plain(TARGET)]], vec![]));
    let link = app.link_on_row(0, TARGET);
    assert_eq!(link.attr("class"), Some(TERMINAL_LINK_CLASS));
    assert_eq!(link.attr("style"), Some("cursor:pointer;"));
    assert_eq!(
        link.attr("title"),
        Some("Ctrl+Click to open: https://auth.example.com/device")
    );
    for class in TERMINAL_LINK_CLASS.split_whitespace() {
        css::assert_class(class);
    }
}

#[cfg(not(feature = "desktop"))]
#[test]
fn tc_113_12_headless_native_opener_validates_before_reporting_unavailable() {
    use ui_app::terminal_links::open_external_url;
    assert_eq!(open_external_url(TARGET), Err(UrlOpenError::Unavailable));
    assert_eq!(
        open_external_url("file:///tmp"),
        Err(UrlOpenError::DisallowedScheme)
    );
}

#[tokio::test]
async fn tc_113_02_full_width_url_keeps_the_following_hard_line_separate() {
    let url = "https://example.com";
    let frame = snapshot_from_pty_bytes(b"https://example.com\r\nNext", (2, 19)).await;
    assert_eq!(frame.wrapped_rows, Some(Vec::new()));
    let app = MountedLinks::mount(frame);
    app.check_click(0, url, Modifiers::CONTROL, true);
    assert!(inspection::canvas_has_text(&app.dom, "Next"));
    assert!(inspection::find(&app.dom, &[("data-link-url", "https://example.comNext")]).is_none());
}

#[tokio::test]
async fn tc_113_06_excess_hyperlink_metadata_keeps_the_subscriber_connected() {
    let target = format!(
        "{TARGET}{}",
        "a".repeat(MAX_TERMINAL_URL_BYTES - TARGET.len())
    );
    let mut viewport = ViewportFixture::start((4, 128), b"");
    viewport.snapshot().await;

    // Each character has a separate style and would otherwise repeat the full URI.
    let label = format!("{TARGET:<256}");
    let mut bytes = format!("\x1b]8;;{target}\x07");
    for (index, ch) in label.chars().enumerate() {
        let color = if index % 2 == 0 { 31 } else { 32 };
        use std::fmt::Write as _;
        write!(bytes, "\x1b[{color}m{ch}").unwrap();
    }
    bytes.push_str("\x1b]8;;\x07\x1b[0m");
    viewport.input.feed(bytes.as_bytes()).unwrap();
    let frame = viewport.snapshot().await;
    let tagged: Vec<_> = frame
        .rows
        .iter()
        .flatten()
        .filter_map(|run| run.hyperlink.as_deref())
        .collect();
    assert_eq!(tagged.len(), 256);
    assert!(tagged.contains(&target.as_str()));
    assert!(tagged.contains(&REJECTED_HYPERLINK));
    assert_eq!(
        frame.rows[..2]
            .iter()
            .flatten()
            .map(|run| run.text.as_str())
            .collect::<String>(),
        label
    );

    viewport.input.feed(b"\r\nStill connected").unwrap();
    let updated = viewport.snapshot().await;
    assert!(
        updated.rows[2]
            .iter()
            .any(|run| run.text.starts_with("Still connected"))
    );
    viewport.stop().await;
}

#[tokio::test]
async fn tc_113_10_rejected_osc_targets_block_url_shaped_labels() {
    let oversized = format!("{TARGET}{}", "a".repeat(MAX_TERMINAL_URL_BYTES));
    let saturated = format!("{TARGET}{}tail", ";".repeat(14));
    let input = [
        format!("\x1b]8;;{oversized}\x07{TARGET}\x1b]8;;\x07\r\n").into_bytes(),
        format!("\x1b]8;;{saturated}\x07{TARGET}\x1b]8;;\x07\r\n").into_bytes(),
        [
            b"\x1b]8;;https://example.com/\xff\x07".as_slice(),
            TARGET.as_bytes(),
            b"\x1b]8;;\x07\r\n",
        ]
        .concat(),
        format!("\x1b]8;;{TARGET}\nrejected\x07{TARGET}\x1b]8;;\x07\r\n").into_bytes(),
        format!("\x1b]8;;{TARGET}\x1b[0m{TARGET}\x1b]8;;\x07\r\n").into_bytes(),
        TARGET.as_bytes().to_vec(),
    ]
    .concat();
    let frame = snapshot_from_pty_bytes(&input, (6, 60)).await;
    for row in &frame.rows[..5] {
        assert_eq!(row[0].text, TARGET);
        assert_eq!(row[0].hyperlink.as_deref(), Some(REJECTED_HYPERLINK));
    }
    let segments = extract_snapshot_links(&frame);
    assert!(segments[..5].iter().all(Vec::is_empty));
    MountedLinks::mount(frame).check_click(5, TARGET, Modifiers::CONTROL, true);
}

fn assert_link_targets(frame: &Vt100Snapshot, expected: &[&str]) {
    let segments = extract_snapshot_links(frame);
    let targets: Vec<_> = segments
        .iter()
        .flatten()
        .filter_map(|segment| segment.url.as_deref())
        .collect();
    assert_eq!(targets, expected);
}

#[test]
fn tc_113_02_styled_wrap_fragments_share_one_destination() {
    let prefix = "https://example.com/";
    let target = format!(
        "{prefix}{}",
        "x".repeat(MAX_TERMINAL_URL_BYTES - prefix.len())
    );
    let rows: Vec<_> = target
        .as_bytes()
        .chunks(80)
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(index, &byte)| StyledRun {
                    bold: index % 2 == 0,
                    ..plain(char::from(byte).to_string())
                })
                .collect()
        })
        .collect();
    let wraps = (0..rows.len() as u16 - 1).collect();
    let segments = extract_snapshot_links(&snapshot(rows, wraps));
    let urls: Vec<_> = segments
        .iter()
        .flatten()
        .filter_map(|segment| segment.url.as_ref())
        .collect();
    assert_eq!(urls.len(), MAX_TERMINAL_URL_BYTES);
    assert_eq!(urls[0].as_ref(), target);
    assert!(urls.iter().all(|url| Arc::ptr_eq(urls[0], url)));
}

#[tokio::test]
async fn tc_113_05_downward_edits_block_lost_wrap_continuations_until_redraw() {
    let cut = "https://example.com";
    let full = "https://example.com.test/device";
    let intact = "https://ok.io";
    let redrawn = "https://example.org";
    for edit in ["\x1b[H\x1bM", "\x1b[H\x1b[T", "\x1b[2;1H\x1b[L"] {
        let frame = snapshot_from_pty_bytes(format!("\r\n{full}{edit}").as_bytes(), (3, 19)).await;
        assert!(
            extract_snapshot_links(&frame).iter().all(Vec::is_empty),
            "{edit:?}"
        );

        let col = intact.len() + 2;
        let mut viewport = ViewportFixture::start(
            (3, (col - 1 + cut.len()) as u16),
            format!("\r\n{intact} {full}").as_bytes(),
        );
        viewport.snapshot().await;
        viewport.input.feed(edit.as_bytes()).unwrap();
        let frame = viewport.snapshot().await;
        assert_link_targets(&frame, &[intact]);
        MountedLinks::mount(frame).check_click(2, intact, Modifiers::CONTROL, true);

        viewport
            .input
            .feed(format!("\x1b[3;{col}H{redrawn}\x1b[K").as_bytes())
            .unwrap();
        let canvas = MountedLinks::mount(viewport.snapshot().await);
        canvas.check_click(2, redrawn, Modifiers::CONTROL, true);
        viewport.stop().await;
    }
}

#[tokio::test]
async fn tc_113_05_line_edits_on_the_continuation_block_detached_tokens() {
    let intact = "https://ok.io";
    let target = "https://example.com.test/device";
    for edit in ["\x1b[L", "\x1b[M"] {
        let frame =
            snapshot_from_pty_bytes(format!("{target}\x1b[2;1H{edit}").as_bytes(), (3, 19)).await;
        assert_link_targets(&frame, &[]);

        let mut viewport = ViewportFixture::start(
            (4, 20),
            format!("https://example.com/https://trap.io\r\n\r\n{intact}").as_bytes(),
        );
        viewport.snapshot().await;
        viewport
            .input
            .feed(format!("\x1b[1;3r\x1b[2;1H{edit}").as_bytes())
            .unwrap();
        let frame = viewport.snapshot().await;
        assert_link_targets(&frame, &[intact]);
        MountedLinks::mount(frame).check_click(3, intact, Modifiers::CONTROL, true);

        // Redraw just the edited region, leaving the independent link in place.
        viewport
            .input
            .feed(format!("\x1b[H\x1b[2K\x1b[2;1H\x1b[2K\x1b[3;1H\x1b[2K\x1b[H{target}").as_bytes())
            .unwrap();
        let canvas = MountedLinks::mount(viewport.snapshot().await);
        canvas.check_click(0, target, Modifiers::CONTROL, true);
        canvas.check_click(3, intact, Modifiers::CONTROL, true);
        viewport.stop().await;
    }
}

#[tokio::test]
async fn tc_113_05_continuation_column_edits_and_erasures_block_fragments() {
    let target = "https://example.com.test/device";
    let intact = "https://ok.io";
    for command in ['@', 'P', 'K', 'J', 'X'] {
        let frame = snapshot_from_pty_bytes(
            format!("{target}\x1b[2;1H\x1b[{command}").as_bytes(),
            (3, 19),
        )
        .await;
        assert_link_targets(&frame, &[]);

        let mut viewport = ViewportFixture::start(
            (4, 20),
            format!("{intact}\r\nhttps://example.com/https://trap.io/abc").as_bytes(),
        );
        viewport.snapshot().await;
        viewport
            .input
            .feed(format!("\x1b[3;1H\x1b[{command}").as_bytes())
            .unwrap();
        let frame = viewport.snapshot().await;
        assert_link_targets(&frame, &[intact]);
        MountedLinks::mount(frame).check_click(0, intact, Modifiers::CONTROL, true);

        viewport
            .input
            .feed(format!("\x1b[2;1H\x1b[2K\x1b[3;1H\x1b[2K\x1b[2;1H{target}").as_bytes())
            .unwrap();
        MountedLinks::mount(viewport.snapshot().await).check_click(
            1,
            target,
            Modifiers::CONTROL,
            true,
        );
        viewport.stop().await;
    }
}

#[tokio::test]
async fn tc_113_05_printable_scrolls_block_detached_continuations_until_redraw() {
    let intact = "https://ok.io";
    let exact = "https://example.com/https://trap.io/abcde";
    let repeated = "https://example.com/https://trap.io/xxxxhttps://evil.io/xxxxz";
    let rep = "https://example.com/https://trap.io/abcd\x1b[b";
    let partial_prefix = "https://ok.io\x1b[2;3r";
    for (prefix, input, retained_prefix) in [
        ("", exact, "https://trap.io/"),
        ("", repeated, "https://evil.io/"),
        (partial_prefix, repeated, "https://evil.io/"),
        ("", rep, "https://trap.io/"),
        (partial_prefix, rep, "https://trap.io/"),
    ] {
        let partial = !prefix.is_empty();
        let top = usize::from(partial);
        let mut viewport = ViewportFixture::start(
            (if partial { 4 } else { 2 }, 20),
            format!("{prefix}{input}").as_bytes(),
        );
        let frame = viewport.snapshot().await;
        let retained: String = frame.rows[top]
            .iter()
            .map(|run| run.text.as_str())
            .collect();
        assert!(retained.starts_with(retained_prefix));
        let expected = partial.then_some(intact);
        assert_link_targets(&frame, expected.as_slice());

        let row = top + 1;
        let next = row + 1;
        let target = "https://example.org";
        viewport
            .input
            .feed(
                format!("\x1b[{row};1H\x1b[2K\x1b[{next};1H\x1b[2K\x1b[{row};1H{target}")
                    .as_bytes(),
            )
            .unwrap();
        let canvas = MountedLinks::mount(viewport.snapshot().await);
        canvas.check_click(top, target, Modifiers::CONTROL, true);
        if partial {
            canvas.check_click(0, intact, Modifiers::CONTROL, true);
        }
        viewport.stop().await;
    }
}

#[tokio::test]
async fn tc_113_05_printable_overwrites_block_both_fragments_until_redraw() {
    let target = "https://example.com.test/device";
    let frame =
        snapshot_from_pty_bytes(b"https://example.com.test/device\x1b[2;1H ", (3, 19)).await;
    assert_link_targets(&frame, &[]);

    let intact = "https://ok.io";
    for (position, space) in [("3;1", " "), ("3;1", "\u{3000}"), ("2;20", " ")] {
        let mut viewport = ViewportFixture::start(
            (4, 20),
            format!("{intact}\r\nhttps://example.com/https://trap.io/abc").as_bytes(),
        );
        viewport.snapshot().await;
        viewport
            .input
            .feed(format!("\x1b[{position}H{space}").as_bytes())
            .unwrap();
        let frame = viewport.snapshot().await;
        assert_link_targets(&frame, &[intact]);
        MountedLinks::mount(frame).check_click(0, intact, Modifiers::CONTROL, true);

        viewport
            .input
            .feed(format!("\x1b[2;1H\x1b[2K\x1b[3;1H\x1b[2K\x1b[2;1H{target}").as_bytes())
            .unwrap();
        let redrawn = MountedLinks::mount(viewport.snapshot().await);
        redrawn.check_click(0, intact, Modifiers::CONTROL, true);
        redrawn.check_click(1, target, Modifiers::CONTROL, true);
        viewport.stop().await;
    }
}

#[tokio::test]
async fn tc_113_02_shrinking_keeps_complete_tokens_clickable() {
    let intact = "https://ok.io";
    for (width, text) in [
        (19, "additional-output-here"),
        (33, "https://example.com.test/device"),
    ] {
        let mut viewport = ViewportFixture::start((3, 60), format!("{intact} {text}").as_bytes());
        viewport.snapshot().await;
        viewport.input.resize(3, width).unwrap();
        let frame = viewport.snapshot().await;
        assert_link_targets(&frame, &[intact]);
        MountedLinks::mount(frame).check_click(0, intact, Modifiers::CONTROL, true);
        viewport.stop().await;
    }

    let full = "https://example.com.test/device";
    let width = (intact.len() + 1 + "https://example.com".len()) as u16;
    let mut viewport =
        ViewportFixture::start((3, width), format!("{intact} {full}\x1b[H").as_bytes());
    viewport.snapshot().await;
    viewport.input.resize(1, width).unwrap();
    let frame = viewport.snapshot().await;
    assert_link_targets(&frame, &[intact]);
    MountedLinks::mount(frame).check_click(0, intact, Modifiers::CONTROL, true);
    viewport.stop().await;
}

#[tokio::test]
async fn tc_113_02_resize_never_opens_a_truncated_wrapped_target() {
    let url = "https://example.com/device";
    for width in [16, 24] {
        let mut viewport = ViewportFixture::start((3, 18), url.as_bytes());
        let before = MountedLinks::mount(viewport.snapshot().await);
        before.check_click(0, url, Modifiers::CONTROL, true);

        viewport.input.resize(3, width).unwrap();
        let resized = viewport.snapshot().await;
        assert!(resized.rows[0][0].text.starts_with("https://example"));
        let app = MountedLinks::mount(resized);
        assert!(inspection::find(&app.dom, &[("data-terminal-link", "true")]).is_none());

        viewport
            .input
            .feed(format!("\x1b[2J\x1b[H{url}").as_bytes())
            .unwrap();
        let redrawn = MountedLinks::mount(viewport.snapshot().await);
        redrawn.check_click(0, url, Modifiers::CONTROL, true);
        viewport.stop().await;
    }
}

#[tokio::test]
async fn tc_113_02_shrinking_hides_cut_urls_until_redraw() {
    let url = "https://example.com.test/device?code=123";
    for (before, after) in [((3, 60), (3, 19)), ((4, 19), (1, 19))] {
        let mut viewport = ViewportFixture::start(before, format!("{url}\x1b[H").as_bytes());
        MountedLinks::mount(viewport.snapshot().await).check_click(
            0,
            url,
            Modifiers::CONTROL,
            true,
        );

        viewport.input.resize(after.0, after.1).unwrap();
        let resized = viewport.snapshot().await;
        assert!(resized.rows[0][0].text.starts_with("https://example.com"));
        let app = MountedLinks::mount(resized);
        assert!(inspection::find(&app.dom, &[("data-terminal-link", "true")]).is_none());

        let redrawn = "https://example.org";
        viewport
            .input
            .feed(format!("\x1b[2J\x1b[H{redrawn}").as_bytes())
            .unwrap();
        MountedLinks::mount(viewport.snapshot().await).check_click(
            0,
            redrawn,
            Modifiers::CONTROL,
            true,
        );
        viewport.stop().await;
    }
}

#[tokio::test]
async fn tc_113_05_repeat_keeps_links_on_untouched_rows_clickable() {
    let plain = "https://example.com";
    let input = format!("\x1b]8;;{TARGET}\x07sign in\x1b]8;;\x07\r\n{plain}\r\n-\x1b[5b");
    let frame = snapshot_from_pty_bytes(input.as_bytes(), (3, 60)).await;
    let app = MountedLinks::mount(frame);
    app.check_click(0, TARGET, Modifiers::CONTROL, true);
    app.check_click(1, plain, Modifiers::CONTROL, true);
    assert!(inspection::canvas_has_text(&app.dom, "------"));
}

#[tokio::test]
async fn tc_113_02_partial_redraw_keeps_the_entire_truncated_token_blocked() {
    let mut viewport = ViewportFixture::start((3, 60), b"https://example.com.test/device");
    viewport.snapshot().await;
    viewport.input.resize(3, 24).unwrap();
    viewport.snapshot().await;

    viewport.input.feed(b"\rhttps://example.com").unwrap();
    let partial = viewport.snapshot().await;
    let visible: String = partial.rows[0]
        .iter()
        .map(|run| run.text.as_str())
        .collect();
    assert_eq!(visible, "https://example.com.test");
    assert!(extract_snapshot_links(&partial)[0].is_empty());

    let url = "https://example.com.test";
    viewport.input.feed(format!("\r{url}").as_bytes()).unwrap();
    MountedLinks::mount(viewport.snapshot().await).check_click(0, url, Modifiers::CONTROL, true);
    viewport.stop().await;
}

#[tokio::test]
async fn tc_113_05_character_edits_preserve_surviving_osc_and_plain_links() {
    let plain = "https://example.com";
    let input = format!(" \x1b]8;;{TARGET}\x07Sign in\x1b]8;;\x07 {plain}");
    let mut viewport = ViewportFixture::start((2, 60), input.as_bytes());
    viewport.snapshot().await;

    for (edit, label_col) in [(b'P', 0), (b'@', 1)] {
        viewport.input.feed(&[b'\r', 0x1b, b'[', edit]).unwrap();
        let frame = viewport.snapshot().await;
        let visible: String = frame.rows[0].iter().map(|run| run.text.as_str()).collect();
        assert_eq!(visible.find("Sign in"), Some(label_col));
        let app = MountedLinks::mount(frame);
        app.check_click(0, TARGET, Modifiers::CONTROL, true);
        app.check_click(0, plain, Modifiers::CONTROL, true);
    }
    viewport.stop().await;
}

#[tokio::test]
async fn tc_113_02_delete_does_not_promote_a_broken_wrap_prefix() {
    let mut viewport = ViewportFixture::start((3, 20), b" https://example.com.test/device");
    viewport.snapshot().await;
    viewport.input.feed(b"\x1b[H\x1b[P").unwrap();
    let frame = viewport.snapshot().await;
    assert!(frame.rows[0][0].text.starts_with("https://example.com"));
    assert_eq!(
        frame.rows[1][0].hyperlink.as_deref(),
        Some(REJECTED_HYPERLINK)
    );
    assert!(extract_snapshot_links(&frame).iter().all(Vec::is_empty));
    viewport.stop().await;
}

#[tokio::test]
async fn tc_113_02_insert_suppresses_only_the_cut_token_until_redraw() {
    let other = "https://ok.io";
    let cut = "https://example.com.test";
    for wrapped in [false, true] {
        let input = format!("{other} {cut}{}", if wrapped { "/device" } else { "" });
        let width = if wrapped {
            other.len() + 1 + "https://example.com".len()
        } else {
            input.len()
        };
        let mut viewport = ViewportFixture::start((3, width as u16), input.as_bytes());
        let before = viewport.snapshot().await;
        assert_eq!(before.is_row_wrapped(0), wrapped);

        let col = other.len() + 2;
        viewport
            .input
            .feed(format!("\x1b[1;{col}H\x1b[@").as_bytes())
            .unwrap();
        let frame = viewport.snapshot().await;
        assert!(!frame.is_row_wrapped(0));
        if wrapped {
            assert_eq!(
                frame.rows[1][0].hyperlink.as_deref(),
                Some(REJECTED_HYPERLINK)
            );
        }
        let links = extract_snapshot_links(&frame);
        let targets: Vec<_> = links
            .iter()
            .flatten()
            .filter_map(|segment| segment.url.as_deref())
            .collect();
        assert_eq!(targets, [other]);
        MountedLinks::mount(frame).check_click(0, other, Modifiers::CONTROL, true);

        let redrawn = "https://example.com";
        viewport
            .input
            .feed(format!("\x1b[1;{col}H{redrawn}\x1b[K").as_bytes())
            .unwrap();
        let app = MountedLinks::mount(viewport.snapshot().await);
        app.check_click(0, other, Modifiers::CONTROL, true);
        app.check_click(0, redrawn, Modifiers::CONTROL, true);
        viewport.stop().await;
    }
}

#[tokio::test]
async fn tc_113_10_partial_redraw_keeps_invalid_osc_label_nonclickable() {
    let mut viewport = ViewportFixture::start(
        (2, 60),
        b"\x1b]8;;file:///tmp/x\x07https://example.com.test\x1b]8;;\x07",
    );
    viewport.snapshot().await;
    viewport.input.feed(b"\rhttps://example.com").unwrap();
    let app = MountedLinks::mount(viewport.snapshot().await);
    assert!(inspection::find(&app.dom, &[("data-terminal-link", "true")]).is_none());

    let url = "https://example.com.test";
    viewport.input.feed(format!("\r{url}").as_bytes()).unwrap();
    MountedLinks::mount(viewport.snapshot().await).check_click(0, url, Modifiers::CONTROL, true);
    viewport.stop().await;
}
