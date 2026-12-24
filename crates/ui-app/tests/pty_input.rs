use std::{
    any::Any,
    ffi::OsString,
    future::{Future, poll_fn},
    io,
    rc::Rc,
    task::Poll,
    time::Duration,
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, MAX_CONTROL_EVENT_BYTES,
    MAX_CONTROL_REQUEST_BYTES, PROTOCOL_VERSION, RequestError, ServerEvent,
};
use dioxus::prelude::*;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    time::timeout,
};
use ui_app::pty_input::{
    DEFAULT_INPUT_TIMEOUT, DEFAULT_QUEUE_CAPACITY, MAX_PTY_INPUT_BYTES, PtyInputConfig,
    PtyInputDispatcher, PtyInputError, encode_key, encode_keyboard_event, is_passthrough_exit,
};

const NONE: Modifiers = Modifiers::empty();
const SHIFT: Modifiers = Modifiers::SHIFT;
const CTRL: Modifiers = Modifiers::CONTROL;
const ALT: Modifiers = Modifiers::ALT;
const ALT_GRAPH: Modifiers = Modifiers::ALT_GRAPH;
const TICKET: &str = "T-34";
const ARROWS: [(Key, &[u8]); 4] = [
    (Key::ArrowUp, b"\x1b[A"),
    (Key::ArrowDown, b"\x1b[B"),
    (Key::ArrowRight, b"\x1b[C"),
    (Key::ArrowLeft, b"\x1b[D"),
];

fn character(text: &str) -> Key {
    Key::Character(text.into())
}

fn assert_key(key: &Key, modifiers: Modifiers, expected: Option<&[u8]>) {
    assert_eq!(
        encode_key(key, modifiers, false).as_deref(),
        expected,
        "{key:?} with {modifiers:?}"
    );
}

#[test]
fn tc_34_01_printable_ascii() {
    for byte in b' '..=b'~' {
        assert_key(
            &Key::Character(char::from(byte).to_string()),
            NONE,
            Some(&[byte]),
        );
    }
}

#[test]
fn tc_34_02_shift_preserves_supplied_text() {
    for text in ["A", "!", "a"] {
        assert_key(&character(text), SHIFT, Some(text.as_bytes()));
    }
}

#[test]
fn tc_34_03_utf8() {
    for text in ["é", "Tiếng Việt", "漢字", "λ"] {
        assert_key(&character(text), NONE, Some(text.as_bytes()));
    }
}

#[test]
fn tc_34_04_emoji_and_combining_characters() {
    for text in ["🙂", "👩🏽‍💻", "e\u{301}"] {
        assert_key(&character(text), NONE, Some(text.as_bytes()));
    }
}

#[test]
fn tc_34_05_basic_named_keys() {
    for (key, bytes) in [
        (Key::Enter, b"\r"),
        (Key::Backspace, b"\x7f"),
        (Key::Tab, b"\t"),
        (Key::Escape, b"\x1b"),
    ] {
        assert_key(&key, NONE, Some(bytes));
    }
}

#[test]
fn tc_34_06_reverse_tab() {
    assert_key(&Key::Tab, SHIFT, Some(&[27, 91, 90]));
}

#[test]
fn tc_34_07_normal_arrows() {
    for (key, bytes) in ARROWS {
        assert_key(&key, NONE, Some(bytes));
    }
}

#[test]
fn tc_34_08_navigation_keys() {
    for (key, bytes) in [
        (Key::Home, &b"\x1b[H"[..]),
        (Key::End, b"\x1b[F"),
        (Key::Insert, b"\x1b[2~"),
        (Key::Delete, b"\x1b[3~"),
        (Key::PageUp, b"\x1b[5~"),
        (Key::PageDown, b"\x1b[6~"),
    ] {
        assert_key(&key, NONE, Some(bytes));
    }
}

#[test]
fn tc_34_09_modified_arrows() {
    for (key, unmodified) in ARROWS {
        for (modifiers, parameter) in [
            (SHIFT, b'2'),
            (ALT, b'3'),
            (ALT | SHIFT, b'4'),
            (CTRL, b'5'),
            (CTRL | SHIFT, b'6'),
        ] {
            assert_key(
                &key,
                modifiers,
                Some(&[27, b'[', b'1', b';', parameter, unmodified[2]]),
            );
        }
    }
}

fn assert_ctrl_alphabet(alphabet: std::ops::RangeInclusive<u8>, modifiers: Modifiers) {
    for (letter, expected) in alphabet.zip(1..=26) {
        assert_key(
            &Key::Character(char::from(letter).to_string()),
            modifiers,
            Some(&[expected]),
        );
    }
}

#[test]
fn tc_34_10_lowercase_ctrl_letters() {
    assert_ctrl_alphabet(b'a'..=b'z', CTRL);
}

#[test]
fn tc_34_11_uppercase_ctrl_letters() {
    assert_ctrl_alphabet(b'A'..=b'Z', CTRL);
}

#[test]
fn tc_34_12_ctrl_shift_letters() {
    assert_ctrl_alphabet(b'a'..=b'z', CTRL | SHIFT);
    assert_ctrl_alphabet(b'A'..=b'Z', CTRL | SHIFT);
    assert_key(&character("A"), CTRL | SHIFT, Some(&[1]));
    assert_key(&character("C"), CTRL | SHIFT, Some(&[3]));
}

#[test]
fn tc_34_13_alt_printable() {
    for (key, modifiers, bytes) in [
        ("a", ALT, &b"\x1ba"[..]),
        ("é", ALT, b"\x1b\xc3\xa9"),
        ("!", ALT | SHIFT, b"\x1b!"),
    ] {
        assert_key(&character(key), modifiers, Some(bytes));
    }
}

#[test]
fn tc_34_14_explicit_alt_graph() {
    for modifiers in [ALT_GRAPH, ALT_GRAPH | CTRL | ALT] {
        for key in ["@", "€", " "] {
            assert_key(&character(key), modifiers, Some(key.as_bytes()));
        }
    }
}

#[test]
fn tc_34_15_ambiguous_ctrl_alt() {
    for modifiers in [CTRL | ALT, CTRL | ALT | SHIFT] {
        for key in [
            character("@"),
            character("c"),
            character("€"),
            Key::ArrowRight,
        ] {
            assert_key(&key, modifiers, None);
        }
    }
}

#[test]
fn tc_34_16_os_modifiers() {
    for os in [
        Modifiers::META,
        Modifiers::SUPER,
        Modifiers::HYPER,
        Modifiers::META | Modifiers::SUPER | Modifiers::HYPER,
    ] {
        assert_key(&character("a"), os, None);
        assert_key(&character("c"), os | CTRL, None);
        assert_key(&Key::Escape, os, None);
    }
}

#[test]
fn tc_34_17_composition() {
    for (key, modifiers) in [
        (character("あ"), NONE),
        (character("c"), CTRL),
        (Key::Escape, NONE),
        (Key::ArrowUp, NONE),
        (character(" "), CTRL),
        (character("\\"), CTRL),
    ] {
        assert_eq!(encode_key(&key, modifiers, true), None, "{key:?}");
    }
}

#[test]
fn tc_34_18_keyboard_states_and_modifier_keys() {
    for key in [
        Key::Dead,
        Key::Process,
        Key::Unidentified,
        Key::Alt,
        Key::AltGraph,
        Key::CapsLock,
        Key::Control,
        Key::Fn,
        Key::FnLock,
        Key::Hyper,
        Key::Meta,
        Key::NumLock,
        Key::ScrollLock,
        Key::Shift,
        Key::Super,
        Key::Symbol,
        Key::SymbolLock,
    ] {
        assert_key(&key, NONE, None);
    }
}

#[test]
fn tc_34_19_exact_exit_chords() {
    for text in ["\\", " "] {
        assert!(is_passthrough_exit(&character(text), CTRL));
        assert_key(&character(text), CTRL, None);
    }
}

#[test]
fn tc_34_20_exit_near_misses() {
    for text in ["\\", " "] {
        let key = character(text);
        for lock in [
            Modifiers::CAPS_LOCK,
            Modifiers::NUM_LOCK,
            Modifiers::SCROLL_LOCK,
        ] {
            assert!(is_passthrough_exit(&key, CTRL | lock));
            assert_key(&key, CTRL | lock, None);
        }
        for modifier in [
            SHIFT,
            ALT,
            Modifiers::META,
            Modifiers::SUPER,
            Modifiers::HYPER,
            Modifiers::FN,
        ] {
            assert!(!is_passthrough_exit(&key, CTRL | modifier));
            assert_key(&key, CTRL | modifier, None);
        }
        for modifiers in [NONE, CTRL | ALT_GRAPH] {
            assert!(!is_passthrough_exit(&key, modifiers));
            assert_key(&key, modifiers, Some(text.as_bytes()));
        }
    }
    assert!(!is_passthrough_exit(&Key::Escape, NONE));
    assert_key(&Key::Escape, NONE, Some(b"\x1b"));
}

#[test]
fn tc_34_21_unsupported_ctrl_combinations() {
    for text in ["2", "[", "?", "@", "é", "ab"] {
        assert_key(&character(text), CTRL, None);
    }
    for key in [Key::Enter, Key::Tab] {
        assert_key(&key, CTRL, None);
    }
}

#[test]
fn tc_34_22_invalid_character_payloads() {
    for text in [
        "", "\0", "\r", "\n", "a\x1b", "\x7f", "\u{80}", "\u{9b}", "\u{9f}",
    ] {
        for modifiers in [NONE, SHIFT, ALT, ALT_GRAPH, CTRL] {
            assert_key(&character(text), modifiers, None);
        }
    }
}

#[test]
fn tc_34_23_unsupported_named_keys() {
    for (key, modifiers) in [
        (Key::F1, NONE),
        (Key::MediaPlayPause, NONE),
        (Key::Enter, SHIFT),
        (Key::Backspace, ALT),
        (Key::Escape, ALT),
        (Key::Home, SHIFT),
        (Key::End, CTRL),
        (Key::ArrowUp, ALT_GRAPH),
    ] {
        assert_key(&key, modifiers, None);
    }
}

#[test]
fn tc_34_24_lock_and_unsupported_flags() {
    let locks = Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK | Modifiers::SCROLL_LOCK;
    assert_key(&character("A"), locks | SHIFT, Some(b"A"));
    assert_key(&character("c"), locks | CTRL, Some(&[3]));
    assert_key(&Key::ArrowLeft, locks, Some(b"\x1b[D"));
    for modifier in [
        Modifiers::FN,
        Modifiers::FN_LOCK,
        Modifiers::SYMBOL,
        Modifiers::SYMBOL_LOCK,
    ] {
        assert_key(&character("a"), modifier, None);
        assert_key(&Key::ArrowLeft, modifier, None);
    }
}

struct TestKeyboardData {
    key: Key,
    modifiers: Modifiers,
    composing: bool,
    repeating: bool,
}

impl ModifiersInteraction for TestKeyboardData {
    fn modifiers(&self) -> Modifiers {
        self.modifiers
    }
}

impl HasKeyboardData for TestKeyboardData {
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

fn event(key: Key, modifiers: Modifiers, composing: bool, repeating: bool) -> KeyboardEvent {
    Event::new(
        Rc::new(KeyboardData::new(TestKeyboardData {
            key,
            modifiers,
            composing,
            repeating,
        })),
        true,
    )
}

#[test]
fn tc_34_25_logical_key_delegation() {
    for (key, modifiers) in [
        (character("漢"), NONE),
        (character("c"), CTRL),
        (Key::Escape, NONE),
        (Key::ArrowUp, NONE),
        (Key::ArrowLeft, SHIFT),
        (Key::Tab, SHIFT),
        (character("é"), ALT),
    ] {
        let expected = encode_key(&key, modifiers, false);
        assert!(expected.is_some());
        assert_eq!(
            encode_keyboard_event(&event(key, modifiers, false, false)),
            expected
        );
    }
}

#[test]
fn tc_34_26_composition_forwarding() {
    for (key, modifiers) in [
        (character("あ"), NONE),
        (character("c"), CTRL),
        (Key::Escape, NONE),
    ] {
        assert_eq!(
            encode_keyboard_event(&event(key, modifiers, true, false)),
            None
        );
    }
}

#[test]
fn tc_34_27_repeat_acceptance() {
    for key in [character("a"), Key::Backspace, Key::ArrowRight] {
        let normal = encode_keyboard_event(&event(key.clone(), NONE, false, false));
        assert!(normal.is_some());
        assert_eq!(
            encode_keyboard_event(&event(key, NONE, false, true)),
            normal
        );
    }
}

#[test]
fn tc_34_28_event_ownership() {
    for (key, modifiers) in [(Key::Escape, NONE), (Key::F1, NONE), (character(" "), CTRL)] {
        let input = event(key, modifiers, false, false);
        assert!(input.default_action_enabled() && input.propagates());
        let _ = encode_keyboard_event(&input);
        assert!(input.default_action_enabled() && input.propagates());

        input.prevent_default();
        input.stop_propagation();
        let _ = encode_keyboard_event(&input);
        assert!(!input.default_action_enabled() && !input.propagates());
    }
}

#[test]
fn tc_34_29_modifier_forwarding() {
    for modifiers in [
        ALT_GRAPH | CTRL | ALT,
        CTRL | ALT,
        Modifiers::META,
        Modifiers::SUPER,
        Modifiers::HYPER,
    ] {
        let key = character("€");
        let expected = encode_key(&key, modifiers, false);
        assert_eq!(
            encode_keyboard_event(&event(key, modifiers, false, false)),
            expected
        );
    }
}

const MOCK_DEADLINE: Duration = Duration::from_secs(5);
const NO_CONNECTION: Duration = Duration::from_millis(200);
const LIFECYCLE_DEADLINE: Duration = Duration::from_secs(15);
const CANCELLATION_TIMEOUT: Duration = Duration::from_secs(30);
const OK: ControlReply = ControlReply::Ok { ticket_id: None };

#[cfg(unix)]
type Stream = tokio::net::UnixStream;
#[cfg(windows)]
type Stream = tokio::net::windows::named_pipe::NamedPipeServer;

fn private_endpoint() -> (tempfile::TempDir, OsString) {
    let mut builder = tempfile::Builder::new();
    builder.prefix("afm34-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let temp = builder.tempdir().unwrap();
    #[cfg(unix)]
    let endpoint = temp.path().join("ctl.sock").into_os_string();
    #[cfg(windows)]
    let endpoint = format!(
        r"\\.\pipe\fleet-ui-{}-{}",
        std::process::id(),
        temp.path().file_name().unwrap().to_string_lossy()
    )
    .into();
    (temp, endpoint)
}

struct MockIpc {
    _temp: tempfile::TempDir,
    endpoint: OsString,
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
    #[cfg(windows)]
    listener: Stream,
    connections: usize,
    requests: Vec<ClientRequest>,
}

impl MockIpc {
    fn new() -> Self {
        let (temp, endpoint) = private_endpoint();
        Self::bind(temp, endpoint)
    }

    fn bind(temp: tempfile::TempDir, endpoint: OsString) -> Self {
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
            connections: 0,
            requests: Vec::new(),
        }
    }

    fn dispatcher(&self) -> PtyInputDispatcher {
        PtyInputDispatcher::new(self.endpoint.clone(), TICKET.into()).unwrap()
    }

    fn configured(&self, config: PtyInputConfig) -> PtyInputDispatcher {
        PtyInputDispatcher::with_config(self.endpoint.clone(), TICKET.into(), config).unwrap()
    }

    async fn accept(&mut self) -> io::Result<Stream> {
        #[cfg(unix)]
        let stream = self.listener.accept().await?.0;
        #[cfg(windows)]
        let stream = {
            self.listener.connect().await?;
            let next =
                tokio::net::windows::named_pipe::ServerOptions::new().create(&self.endpoint)?;
            std::mem::replace(&mut self.listener, next)
        };
        self.connections += 1;
        Ok(stream)
    }

    async fn request(&mut self) -> Exchange {
        let mut stream = BufReader::new(bounded("accept", self.accept()).await.unwrap());
        let mut raw = Vec::new();
        bounded(
            "request read",
            (&mut stream)
                .take(MAX_CONTROL_REQUEST_BYTES as u64 + 1)
                .read_until(b'\n', &mut raw),
        )
        .await
        .unwrap();
        assert_eq!(raw.last(), Some(&b'\n'));
        let value: Value = serde_json::from_slice(&raw).unwrap();
        let message: ControlMessage<ClientRequest> = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(message.protocol_version, PROTOCOL_VERSION);
        assert!(matches!(
            message.payload,
            ClientRequest::PtyInputBytes { .. }
        ));
        self.requests.push(message.payload.clone());
        Exchange {
            stream,
            raw,
            value,
            request: message.payload,
        }
    }

    async fn no_connection(&mut self) {
        assert!(
            timeout(NO_CONNECTION, self.accept()).await.is_err(),
            "unexpected connection"
        );
    }

    async fn acknowledge(&mut self, expected: &[u8]) {
        let request = self.request().await;
        request.assert_input(TICKET, expected);
        request.reply(OK).await;
    }
}

struct Exchange {
    stream: BufReader<Stream>,
    raw: Vec<u8>,
    value: Value,
    request: ClientRequest,
}

impl Exchange {
    fn assert_input(&self, ticket: &str, bytes: &[u8]) {
        assert_eq!(self.request, input(ticket, bytes));
    }

    async fn send(&mut self, bytes: &[u8]) {
        bounded("reply write", self.stream.write_all(bytes))
            .await
            .unwrap();
    }

    async fn event(&mut self, event: ServerEvent) {
        self.send(&frame(json!(ControlMessage::new(event)))).await;
    }

    async fn reply(self, reply: ControlReply) {
        self.reply_bytes(&frame(json!(ControlMessage::new(reply))))
            .await;
    }

    async fn reply_bytes(mut self, bytes: &[u8]) {
        self.send(bytes).await;
        self.disconnected().await;
    }

    async fn disconnected(mut self) {
        match bounded("peer disconnect", self.stream.read_u8()).await {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                ) => {}
            other => panic!("expected peer disconnect after one request, got {other:?}"),
        }
    }

    async fn no_extra_input(&mut self) {
        assert!(
            timeout(NO_CONNECTION, self.stream.read_u8()).await.is_err(),
            "client sent more data or closed its write side before the reply"
        );
    }
}

fn input(ticket: &str, bytes: &[u8]) -> ClientRequest {
    ClientRequest::PtyInputBytes {
        ticket_id: ticket.into(),
        raw_bytes: bytes.to_vec(),
    }
}

fn input_bytes(request: &ClientRequest) -> &[u8] {
    match request {
        ClientRequest::PtyInputBytes { raw_bytes, .. } => raw_bytes,
        other => panic!("expected PTY input, got {other:?}"),
    }
}

fn frame(value: Value) -> Vec<u8> {
    let mut bytes = value.to_string().into_bytes();
    bytes.push(b'\n');
    bytes
}

fn rejected(code: RequestError) -> ControlReply {
    ControlReply::Error { code }
}

async fn bounded<T>(phase: &str, future: impl Future<Output = T>) -> T {
    timeout(MOCK_DEADLINE, future)
        .await
        .unwrap_or_else(|_| panic!("timed out during {phase}"))
}

async fn flush(dispatcher: &PtyInputDispatcher) -> Result<(), PtyInputError> {
    bounded("flush", dispatcher.flush()).await
}

async fn shutdown(dispatcher: PtyInputDispatcher) -> Result<(), PtyInputError> {
    bounded("shutdown", dispatcher.shutdown()).await
}

async fn assert_pending<F: Future>(mut future: std::pin::Pin<&mut F>) {
    poll_fn(|cx| {
        assert!(
            future.as_mut().poll(cx).is_pending(),
            "operation finished before its gate"
        );
        Poll::Ready(())
    })
    .await;
}

fn enqueue(dispatcher: &PtyInputDispatcher, bytes: &[u8]) {
    dispatcher.try_enqueue(bytes.to_vec()).unwrap();
}

#[test]
fn tc_34_30_configuration_without_a_runtime() {
    let (temp, endpoint) = private_endpoint();
    assert_eq!(MAX_PTY_INPUT_BYTES, 4_096);
    assert_eq!(DEFAULT_QUEUE_CAPACITY, 64);
    assert_eq!(DEFAULT_INPUT_TIMEOUT, Duration::from_secs(3));
    let defaults = PtyInputConfig {
        queue_capacity: 64,
        timeout: Duration::from_secs(3),
    };
    assert_eq!(PtyInputConfig::default(), defaults);
    for (endpoint, ticket, config) in [
        (
            endpoint.clone(),
            TICKET,
            PtyInputConfig {
                queue_capacity: 0,
                ..defaults
            },
        ),
        (
            endpoint.clone(),
            TICKET,
            PtyInputConfig {
                queue_capacity: tokio::sync::Semaphore::MAX_PERMITS + 1,
                ..defaults
            },
        ),
        (
            endpoint.clone(),
            TICKET,
            PtyInputConfig {
                timeout: Duration::ZERO,
                ..defaults
            },
        ),
        (OsString::new(), TICKET, defaults),
        (endpoint.clone(), "", defaults),
    ] {
        assert!(matches!(
            PtyInputDispatcher::with_config(endpoint, ticket.into(), config),
            Err(PtyInputError::InvalidInput)
        ));
    }
    let dispatcher = PtyInputDispatcher::new(endpoint, TICKET.into()).unwrap();
    assert_eq!(dispatcher.last_error(), None);
    drop(dispatcher);
    drop(temp);
}

#[tokio::test]
async fn tc_34_31_wire_envelope() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    enqueue(&dispatcher, &[0, 3, 27, 255]);
    let request = wire.request().await;
    assert_eq!(
        request.value,
        json!({
            "protocol_version": 1,
            "request": "pty_input_bytes",
            "ticket_id": TICKET,
            "raw_bytes": [0, 3, 27, 255]
        })
    );
    let line = request.raw.strip_suffix(b"\n").unwrap();
    assert!(!line.contains(&b'\n') && !line.contains(&b'\r'));
    request.reply(OK).await;
    assert_eq!(shutdown(dispatcher).await, Ok(()));
}

#[tokio::test]
async fn tc_34_32_preceding_events() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    enqueue(&dispatcher, b"a");
    let mut request = wire.request().await;
    request
        .event(ServerEvent::ActiveWorktreeCount { count: 1 })
        .await;
    request
        .event(ServerEvent::ProjectChanged {
            project: None,
            recent_projects: vec![],
            revision: 1,
        })
        .await;
    request.reply(OK).await;
    assert_eq!(flush(&dispatcher).await, Ok(()));
    wire.no_connection().await;
    assert_eq!(wire.connections, 1);
    assert_eq!(shutdown(dispatcher).await, Ok(()));
}

#[tokio::test]
async fn tc_34_33_empty_input() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    assert_eq!(
        dispatcher.try_enqueue(vec![]),
        Err(PtyInputError::InvalidInput)
    );
    wire.no_connection().await;
    enqueue(&dispatcher, b"a");
    wire.acknowledge(b"a").await;
    assert_eq!(flush(&dispatcher).await, Ok(()));
    assert_eq!(wire.requests, [input(TICKET, b"a")]);
}

#[tokio::test]
async fn tc_34_34_inclusive_raw_limit() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    let bytes = vec![255; 4_096];
    enqueue(&dispatcher, &bytes);
    let request = wire.request().await;
    request.assert_input(TICKET, &bytes);
    assert!(request.raw.len() <= MAX_CONTROL_REQUEST_BYTES + 1);
    request.reply(OK).await;
    assert_eq!(flush(&dispatcher).await, Ok(()));
}

#[tokio::test]
async fn tc_34_35_oversized_raw_input() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    assert_eq!(
        dispatcher.try_enqueue(vec![255; 4_097]),
        Err(PtyInputError::InvalidInput)
    );
    assert_eq!(flush(&dispatcher).await, Ok(()));
    wire.no_connection().await;
}

#[tokio::test]
async fn tc_34_36_oversized_wire_envelope() {
    let mut wire = MockIpc::new();
    let dispatcher =
        PtyInputDispatcher::new(wire.endpoint.clone(), "x".repeat(MAX_CONTROL_REQUEST_BYTES))
            .unwrap();
    enqueue(&dispatcher, b"a");
    assert_fatal(dispatcher, PtyInputError::InvalidInput).await;
    wire.no_connection().await;
}

#[tokio::test]
async fn tc_34_37_queue_saturation() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.configured(PtyInputConfig {
        queue_capacity: 1,
        ..Default::default()
    });
    enqueue(&dispatcher, b"a");
    let first = wire.request().await;
    first.assert_input(TICKET, b"a");
    enqueue(&dispatcher, b"b");
    assert_eq!(
        dispatcher.try_enqueue(b"c".to_vec()),
        Err(PtyInputError::QueueFull)
    );
    assert_eq!(dispatcher.last_error(), None);
    first.reply(OK).await;
    wire.acknowledge(b"b").await;
    assert_eq!(flush(&dispatcher).await, Ok(()));
    enqueue(&dispatcher, b"d");
    wire.acknowledge(b"d").await;
    assert_eq!(shutdown(dispatcher).await, Ok(()));
    assert_eq!(
        wire.requests,
        [
            input(TICKET, b"a"),
            input(TICKET, b"b"),
            input(TICKET, b"d")
        ]
    );
}

#[tokio::test]
async fn tc_34_38_one_request_per_connection() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    for bytes in [b"a", b"b", b"c"] {
        enqueue(&dispatcher, bytes);
        let mut request = wire.request().await;
        request.assert_input(TICKET, bytes);
        request.no_extra_input().await;
        request.reply(OK).await;
        assert_eq!(flush(&dispatcher).await, Ok(()));
    }
    assert_eq!(wire.connections, 3);
    assert_eq!(shutdown(dispatcher).await, Ok(()));
}

#[tokio::test]
async fn tc_34_39_delayed_acknowledgement() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    enqueue(&dispatcher, b"A");
    let first = wire.request().await;
    first.assert_input(TICKET, b"A");
    enqueue(&dispatcher, b"B");
    enqueue(&dispatcher, b"C");
    wire.no_connection().await;
    first.reply(OK).await;
    wire.acknowledge(b"BC").await;
    assert_eq!(flush(&dispatcher).await, Ok(()));
    assert_eq!(ordered_bytes(&wire.requests), b"ABC");
}

fn ordered_bytes(requests: &[ClientRequest]) -> Vec<u8> {
    requests.iter().flat_map(input_bytes).copied().collect()
}

async fn assert_batches(chunks: &[&[u8]], batches: &[&[u8]]) {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    enqueue(&dispatcher, b"start");
    let sentinel = wire.request().await;
    sentinel.assert_input(TICKET, b"start");
    for chunk in chunks {
        enqueue(&dispatcher, chunk);
    }
    sentinel.reply(OK).await;
    for batch in batches {
        wire.acknowledge(batch).await;
    }
    assert_eq!(shutdown(dispatcher).await, Ok(()));
    assert_eq!(wire.connections, 1 + batches.len());
}

#[tokio::test]
async fn tc_34_40_immediate_batching() {
    assert_batches(&[b"a", b"b", b"c"], &[b"abc"]).await;
}

#[tokio::test]
async fn tc_34_41_exact_capacity_batching() {
    let a = vec![b'A'; 3_000];
    let b = vec![b'B'; 1_096];
    let d = vec![b'D'; 4_095];
    assert_batches(
        &[&a, &b, b"C", &d, b"E"],
        &[
            &[a.as_slice(), &b].concat(),
            &[&b"C"[..], &d].concat(),
            b"E",
        ],
    )
    .await;
}

#[tokio::test]
async fn tc_34_42_overflow_remainder() {
    let a = vec![b'A'; 3_000];
    let b = vec![b'B'; 1_500];
    let c = vec![b'C'; 100];
    assert_batches(&[&a, &b, &c], &[&a, &[b.as_slice(), &c].concat()]).await;
}

#[tokio::test]
async fn tc_34_43_complete_chunks() {
    let ascii = vec![b'a'; 4_095];
    let arrow = b"\x1b[A";
    assert_batches(&[&ascii, arrow], &[&ascii, arrow]).await;
}

#[tokio::test]
async fn tc_34_44_flush_boundary() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    enqueue(&dispatcher, b"A");
    let first = wire.request().await;
    first.assert_input(TICKET, b"A");
    enqueue(&dispatcher, b"B");
    {
        let mut barrier = std::pin::pin!(dispatcher.flush());
        assert_pending(barrier.as_mut()).await;
        enqueue(&dispatcher, b"C");
        first.reply(OK).await;
        wire.acknowledge(b"B").await;
        let later = wire.request().await;
        later.assert_input(TICKET, b"C");
        assert_eq!(bounded("B barrier", barrier).await, Ok(()));
        later.reply(OK).await;
    }
    assert_eq!(shutdown(dispatcher).await, Ok(()));
}

#[tokio::test]
async fn tc_34_45_empty_flush() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    assert_eq!(flush(&dispatcher).await, Ok(()));
    assert_eq!(flush(&dispatcher).await, Ok(()));
    wire.no_connection().await;
    assert_eq!(shutdown(dispatcher).await, Ok(()));
}

#[tokio::test]
async fn tc_34_46_sustained_ordering() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.configured(PtyInputConfig {
        queue_capacity: 256,
        ..Default::default()
    });
    let chunks: Vec<_> = (0..256u16).map(|index| [index as u8; 40]).collect();
    for chunk in &chunks {
        enqueue(&dispatcher, chunk);
    }
    let expected: Vec<_> = chunks.into_iter().flatten().collect();
    let mut received = 0;
    while received < expected.len() {
        let request = wire.request().await;
        let batch = input_bytes(&request.request);
        assert!((1..=4_096).contains(&batch.len()));
        received += batch.len();
        request.reply(OK).await;
    }
    assert_eq!(shutdown(dispatcher).await, Ok(()));
    assert_eq!(ordered_bytes(&wire.requests), expected);
    wire.no_connection().await;
}

async fn assert_fatal(dispatcher: PtyInputDispatcher, expected: PtyInputError) {
    assert_eq!(flush(&dispatcher).await, Err(expected));
    assert_eq!(dispatcher.last_error(), Some(expected));
    assert_eq!(
        dispatcher.try_enqueue(b"late".to_vec()),
        Err(PtyInputError::Closed)
    );
    assert_eq!(shutdown(dispatcher).await, Err(expected));
}

async fn assert_recovery(code: RequestError, refused: &[u8]) {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    let error = PtyInputError::Rejected(code);
    enqueue(&dispatcher, refused);
    let request = wire.request().await;
    request.assert_input(TICKET, refused);
    request.reply(rejected(code)).await;
    assert_eq!(flush(&dispatcher).await, Err(error));
    assert_eq!(dispatcher.last_error(), Some(error));
    enqueue(&dispatcher, b"fresh");
    wire.acknowledge(b"fresh").await;
    assert_eq!(flush(&dispatcher).await, Ok(()));
    assert_eq!(dispatcher.last_error(), Some(error));
    assert_eq!(shutdown(dispatcher).await, Ok(()));
    assert_eq!(
        wire.requests,
        [input(TICKET, refused), input(TICKET, b"fresh")]
    );
    wire.no_connection().await;
}

#[tokio::test]
async fn tc_34_47_invalid_request_and_recovery() {
    let ctrl_c = encode_key(&character("c"), CTRL, false).unwrap();
    assert_recovery(RequestError::InvalidRequest, &ctrl_c).await;
}

#[tokio::test]
async fn tc_34_48_busy_and_recovery() {
    assert_recovery(RequestError::Busy, b"a").await;
}

#[tokio::test]
async fn tc_34_49_recoverable_error_accounting() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    for (bytes, reply) in [
        (b"A", rejected(RequestError::Busy)),
        (b"B", rejected(RequestError::InvalidRequest)),
        (b"C", OK),
    ] {
        enqueue(&dispatcher, bytes);
        let request = wire.request().await;
        request.assert_input(TICKET, bytes);
        request.reply(reply).await;
    }
    assert_eq!(
        flush(&dispatcher).await,
        Err(PtyInputError::Rejected(RequestError::Busy))
    );
    assert_eq!(
        dispatcher.last_error(),
        Some(PtyInputError::Rejected(RequestError::InvalidRequest))
    );
    assert_eq!(flush(&dispatcher).await, Ok(()));
    assert_eq!(shutdown(dispatcher).await, Ok(()));
    assert_eq!(ordered_bytes(&wire.requests), b"ABC");
}

async fn assert_fatal_rejection(code: RequestError) {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    enqueue(&dispatcher, b"A");
    let request = wire.request().await;
    request.assert_input(TICKET, b"A");
    enqueue(&dispatcher, b"B");
    request.reply(rejected(code)).await;
    assert_fatal(dispatcher, PtyInputError::Rejected(code)).await;
    wire.no_connection().await;
    assert_eq!(wire.connections, 1);
}

#[tokio::test]
async fn tc_34_50_not_found() {
    assert_fatal_rejection(RequestError::NotFound).await;
}

#[tokio::test]
async fn tc_34_51_session_io() {
    assert_fatal_rejection(RequestError::SessionIo).await;
}

#[tokio::test]
async fn tc_34_52_other_fatal_rejections() {
    for code in [
        RequestError::UnsupportedVersion,
        RequestError::UnsupportedRequest,
        RequestError::HarnessUnavailable,
        RequestError::AdmissionCleanupFailed,
    ] {
        assert_fatal_rejection(code).await;
    }
}

#[tokio::test]
async fn tc_34_53_connection_failure() {
    let (temp, endpoint) = private_endpoint();
    let dispatcher = PtyInputDispatcher::new(endpoint.clone(), TICKET.into()).unwrap();
    enqueue(&dispatcher, b"A");
    assert_eq!(flush(&dispatcher).await, Err(PtyInputError::ConnectFailed));
    let mut wire = MockIpc::bind(temp, endpoint);
    wire.no_connection().await;
    assert_fatal(dispatcher, PtyInputError::ConnectFailed).await;
}

#[tokio::test]
async fn tc_34_54_reply_eof() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    enqueue(&dispatcher, b"A");
    let request = wire.request().await;
    request.assert_input(TICKET, b"A");
    enqueue(&dispatcher, b"B");
    drop(request);
    assert_fatal(dispatcher, PtyInputError::ReplyLost).await;
    wire.no_connection().await;
}

#[tokio::test]
async fn tc_34_55_malformed_replies() {
    let mut wire = MockIpc::new();
    let mut oversized = vec![b' '; MAX_CONTROL_EVENT_BYTES + 1];
    oversized.extend(frame(json!(ControlMessage::new(OK))));
    for (bytes, eof) in [
        (b"{\n".to_vec(), false),
        (
            frame(json!({"protocol_version": 99, "response": "ok"})),
            false,
        ),
        (
            frame(json!({"protocol_version": 1, "event": "unknown"})),
            false,
        ),
        (
            json!(ControlMessage::new(OK)).to_string().into_bytes(),
            true,
        ),
        (oversized, false),
        (
            frame(json!(ControlMessage::new(ControlReply::Ok {
                ticket_id: Some(TICKET.into())
            }))),
            false,
        ),
    ] {
        let dispatcher = wire.dispatcher();
        enqueue(&dispatcher, b"A");
        let mut request = wire.request().await;
        request.assert_input(TICKET, b"A");
        if bytes.len() > MAX_CONTROL_EVENT_BYTES {
            // The client stops reading at its frame bound and may close during this write.
            let written = bounded("oversized reply", request.stream.write_all(&bytes)).await;
            assert!(
                written.is_ok()
                    || matches!(
                        written.unwrap_err().kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    )
            );
            request.disconnected().await;
        } else if eof {
            request.send(&bytes).await;
            drop(request);
        } else {
            request.reply_bytes(&bytes).await;
        }
        assert_fatal(dispatcher, PtyInputError::ReplyLost).await;
    }
    wire.no_connection().await;
    assert_eq!(wire.connections, 6);
}

#[tokio::test]
async fn tc_34_56_reply_timeout() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.configured(PtyInputConfig {
        timeout: Duration::from_millis(250),
        ..Default::default()
    });
    enqueue(&dispatcher, b"A");
    let request = wire.request().await;
    request.assert_input(TICKET, b"A");
    assert_fatal(dispatcher, PtyInputError::ReplyLost).await;
    request.disconnected().await;
    wire.no_connection().await;
}

#[tokio::test]
async fn tc_34_57_fatal_error_with_overflow_and_waiting_barriers() {
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    enqueue(&dispatcher, b"sentinel");
    let sentinel = wire.request().await;
    sentinel.reply(rejected(RequestError::Busy)).await;
    enqueue(&dispatcher, b"gate");
    let gate = wire.request().await;
    gate.assert_input(TICKET, b"gate");
    let large = vec![b'A'; 3_000];
    enqueue(&dispatcher, &large);
    enqueue(&dispatcher, &vec![b'B'; 1_500]);
    let error = PtyInputError::Rejected(RequestError::SessionIo);
    {
        let mut first = std::pin::pin!(dispatcher.flush());
        let mut second = std::pin::pin!(dispatcher.flush());
        assert_pending(first.as_mut()).await;
        assert_pending(second.as_mut()).await;
        gate.reply(OK).await;
        let batch = wire.request().await;
        batch.assert_input(TICKET, &large);
        batch.reply(rejected(RequestError::SessionIo)).await;
        assert_eq!(bounded("first fatal barrier", first).await, Err(error));
        assert_eq!(bounded("second fatal barrier", second).await, Err(error));
    }
    assert_fatal(dispatcher, error).await;
    wire.no_connection().await;
    assert_eq!(wire.connections, 3);
}

#[tokio::test]
async fn tc_34_58_error_formatting_and_polling() {
    use PtyInputError::*;
    for error in [
        InvalidInput,
        QueueFull,
        Closed,
        ConnectFailed,
        ReplyLost,
        Cancelled,
        Rejected(RequestError::InvalidRequest),
        Rejected(RequestError::Busy),
        Rejected(RequestError::NotFound),
        Rejected(RequestError::SessionIo),
        Rejected(RequestError::UnsupportedVersion),
        Rejected(RequestError::UnsupportedRequest),
        Rejected(RequestError::HarnessUnavailable),
        Rejected(RequestError::AdmissionCleanupFailed),
    ] {
        let error: &dyn std::error::Error = &error;
        assert!(!error.to_string().is_empty());
    }
    let mut wire = MockIpc::new();
    let dispatcher = wire.dispatcher();
    assert_eq!(dispatcher.last_error(), None);
    enqueue(&dispatcher, b"A");
    wire.request()
        .await
        .reply(rejected(RequestError::Busy))
        .await;
    let error = Rejected(RequestError::Busy);
    assert_eq!(flush(&dispatcher).await, Err(error));
    assert_eq!(dispatcher.last_error(), Some(error));
    assert_eq!(dispatcher.last_error(), Some(error));
    assert_eq!(dispatcher.try_enqueue(vec![]), Err(InvalidInput));
    enqueue(&dispatcher, b"B");
    wire.acknowledge(b"B").await;
    assert_eq!(flush(&dispatcher).await, Ok(()));
    assert_eq!(dispatcher.last_error(), Some(error));
    assert_eq!(shutdown(dispatcher).await, Ok(()));
}

async fn lifecycle(test: impl Future<Output = ()>) {
    timeout(LIFECYCLE_DEADLINE, test)
        .await
        .expect("mock lifecycle deadline");
}

async fn prompt_drop<T: Send + 'static>(value: T) {
    let (done, completed) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        drop(value);
        let _ = done.send(());
    });
    timeout(Duration::from_secs(1), completed)
        .await
        .expect("Drop waited for command timeout")
        .expect("Drop thread panicked");
}

fn cancellation_dispatcher(wire: &MockIpc) -> PtyInputDispatcher {
    wire.configured(PtyInputConfig {
        timeout: CANCELLATION_TIMEOUT,
        ..Default::default()
    })
}

#[tokio::test]
async fn tc_34_59_idle_drop() {
    lifecycle(async {
        let mut wire = MockIpc::new();
        prompt_drop(cancellation_dispatcher(&wire)).await;
        wire.no_connection().await;
    })
    .await;
}

#[tokio::test]
async fn tc_34_60_in_flight_cancellation() {
    lifecycle(async {
        let mut wire = MockIpc::new();
        for during_shutdown in [false, true] {
            let dispatcher = cancellation_dispatcher(&wire);
            enqueue(&dispatcher, b"A");
            let request = wire.request().await;
            request.assert_input(TICKET, b"A");
            enqueue(&dispatcher, b"B");
            if during_shutdown {
                let mut shutdown = Box::pin(dispatcher.shutdown());
                assert_pending(shutdown.as_mut()).await;
                prompt_drop(shutdown).await;
            } else {
                prompt_drop(dispatcher).await;
            }
            request.disconnected().await;
            wire.no_connection().await;
        }
        assert_eq!(wire.requests, [input(TICKET, b"A"), input(TICKET, b"A")]);
    })
    .await;
}

#[tokio::test]
async fn tc_34_61_idle_drop_after_completed_request() {
    lifecycle(async {
        let mut wire = MockIpc::new();
        let dispatcher = cancellation_dispatcher(&wire);
        enqueue(&dispatcher, b"A");
        wire.acknowledge(b"A").await;
        assert_eq!(flush(&dispatcher).await, Ok(()));
        prompt_drop(dispatcher).await;
        wire.no_connection().await;
    })
    .await;
}

#[tokio::test]
async fn tc_34_62_graceful_drain() {
    lifecycle(async {
        let mut wire = MockIpc::new();
        let dispatcher = wire.dispatcher();
        enqueue(&dispatcher, b"A");
        let first = wire.request().await;
        first.assert_input(TICKET, b"A");
        enqueue(&dispatcher, b"B");
        enqueue(&dispatcher, b"C");
        let mut shutting_down = std::pin::pin!(dispatcher.shutdown());
        assert_pending(shutting_down.as_mut()).await;
        first.reply(OK).await;
        let last = wire.request().await;
        last.assert_input(TICKET, b"BC");
        assert_pending(shutting_down.as_mut()).await;
        last.reply(OK).await;
        assert_eq!(bounded("graceful drain", shutting_down).await, Ok(()));
        assert_eq!(ordered_bytes(&wire.requests), b"ABC");
        wire.no_connection().await;
    })
    .await;
}

#[tokio::test]
async fn tc_34_63_shutdown_reports_unflushed_rejection() {
    lifecycle(async {
        let mut wire = MockIpc::new();
        let dispatcher = wire.dispatcher();
        enqueue(&dispatcher, b"A");
        let first = wire.request().await;
        enqueue(&dispatcher, b"B");
        let mut shutting_down = std::pin::pin!(dispatcher.shutdown());
        assert_pending(shutting_down.as_mut()).await;
        first.assert_input(TICKET, b"A");
        first.reply(OK).await;
        let last = wire.request().await;
        last.assert_input(TICKET, b"B");
        last.reply(rejected(RequestError::Busy)).await;
        assert_eq!(
            bounded("shutdown after rejection", shutting_down).await,
            Err(PtyInputError::Rejected(RequestError::Busy))
        );
        wire.no_connection().await;
    })
    .await;
}

#[tokio::test]
async fn tc_34_64_fatal_failure_during_shutdown() {
    lifecycle(async {
        let mut wire = MockIpc::new();
        let dispatcher = wire.dispatcher();
        enqueue(&dispatcher, b"A");
        let first = wire.request().await;
        first.assert_input(TICKET, b"A");
        enqueue(&dispatcher, b"B");
        let mut shutting_down = std::pin::pin!(dispatcher.shutdown());
        assert_pending(shutting_down.as_mut()).await;
        first.reply(rejected(RequestError::NotFound)).await;
        assert_eq!(
            bounded("shutdown after fatal failure", shutting_down).await,
            Err(PtyInputError::Rejected(RequestError::NotFound))
        );
        wire.no_connection().await;
    })
    .await;
}

#[tokio::test]
async fn tc_34_65_abandoned_flush() {
    lifecycle(async {
        let mut wire = MockIpc::new();
        let dispatcher = wire.dispatcher();
        enqueue(&dispatcher, b"A");
        let request = wire.request().await;
        {
            let mut abandoned = std::pin::pin!(dispatcher.flush());
            assert_pending(abandoned.as_mut()).await;
        }
        request.reply(rejected(RequestError::Busy)).await;
        assert_eq!(
            flush(&dispatcher).await,
            Err(PtyInputError::Rejected(RequestError::Busy))
        );
        assert_eq!(flush(&dispatcher).await, Ok(()));
        assert_eq!(shutdown(dispatcher).await, Ok(()));
        wire.no_connection().await;
    })
    .await;
}

#[tokio::test]
async fn tc_34_66_repeated_lifecycle() {
    lifecycle(async {
        let mut wires = Vec::new();
        for number in 0..25 {
            let mut wire = MockIpc::new();
            let ticket = format!("T-34-{number}");
            let dispatcher =
                PtyInputDispatcher::new(wire.endpoint.clone(), ticket.clone()).unwrap();
            enqueue(&dispatcher, &[number]);
            let request = wire.request().await;
            request.assert_input(&ticket, &[number]);
            request.reply(OK).await;
            assert_eq!(flush(&dispatcher).await, Ok(()));
            assert_eq!(shutdown(dispatcher).await, Ok(()));
            assert_eq!(wire.connections, 1);
            wires.push(wire);
        }
        let mut checks = tokio::task::JoinSet::new();
        for mut wire in wires {
            checks.spawn(async move { wire.no_connection().await });
        }
        while let Some(completed) = checks.join_next().await {
            completed.unwrap();
        }
    })
    .await;
}

#[cfg(any(unix, windows))]
mod live {
    use super::*;
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use daemon::{
        local_ipc::{IpcServer, RoutedRequest, viewport::ViewportRegistry},
        project_state::ProjectState,
        session_dispatch::{self, DispatchConfig},
        ticket_session::{SessionOptions, TicketSession},
    };
    use tokio::{
        sync::{mpsc, watch},
        task::JoinHandle,
        time::sleep,
    };

    const LIVE_OVERALL: Duration = Duration::from_secs(120);
    const LIVE_READY: Duration = Duration::from_secs(30);
    const LIVE_RESULT: Duration = Duration::from_secs(20);
    const LIVE_DISPATCH: Duration = Duration::from_secs(12);
    const LIVE_TEARDOWN: Duration = Duration::from_secs(10);
    const MISSING: &str = "T-MISSING";
    const GOLDEN: &[u8] = b"\x03\x1b\x1b[A\x1b[B\x1b[C\x1b[D";
    const GOLDEN_CHUNKS: &[&[u8]] = &[b"\x03", b"\x1b", b"\x1b[A", b"\x1b[B", b"\x1b[C", b"\x1b[D"];

    #[cfg(unix)]
    fn native_harness(workspace: &Path, count: usize) -> (&'static str, Vec<String>) {
        let script = workspace.join("fixture.sh");
        fs::write(
            &script,
            r#"set -eu
stty raw -echo min 1 time 0
: > ready
timeout --foreground 20s dd bs=1 count="$1" of=observed.tmp status=none
[ "$(wc -c < observed.tmp)" -eq "$1" ]
mv observed.tmp observed
timeout 30s sh -c 'until [ -f release ]; do sleep 0.05; done'
"#,
        )
        .unwrap();
        (
            "/bin/sh",
            vec![script.to_str().unwrap().into(), count.to_string()],
        )
    }

    #[cfg(windows)]
    fn native_harness(workspace: &Path, count: usize) -> (&'static str, Vec<String>) {
        let script = workspace.join("fixture.ps1");
        fs::write(&script, r#"param([int]$Count)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Threading;

public static class FleetRawPty {
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr GetStdHandle(int which);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetConsoleMode(IntPtr handle, out uint mode);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool SetConsoleMode(IntPtr handle, uint mode);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool ReadFile(IntPtr handle, [Out] byte[] buffer,
        uint requested, out uint read, IntPtr overlapped);

    public static IntPtr Configure() {
        IntPtr input = GetStdHandle(-10);
        if (input == IntPtr.Zero || input == new IntPtr(-1))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "GetStdHandle");
        uint mode;
        if (!GetConsoleMode(input, out mode))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "GetConsoleMode");
        uint raw = (mode & ~0x0007u) | 0x0200u;
        if (!SetConsoleMode(input, raw))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "SetConsoleMode");
        if (!GetConsoleMode(input, out mode))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "GetConsoleMode readback");
        if (mode != raw)
            throw new InvalidOperationException("Console did not retain the requested raw mode");
        return input;
    }

    public static byte[] ReadExact(IntPtr input, int count) {
        byte[] observed = new byte[count];
        Exception failure = null;
        Thread reader = new Thread(delegate() {
            try {
                byte[] buffer = new byte[count];
                for (int offset = 0; offset < count;) {
                    uint read;
                    if (!ReadFile(input, buffer, (uint)(count - offset), out read, IntPtr.Zero))
                        throw new Win32Exception(Marshal.GetLastWin32Error(), "ReadFile");
                    if (read == 0)
                        throw new InvalidOperationException("PTY input ended before the expected bytes");
                    Array.Copy(buffer, 0, observed, offset, (int)read);
                    offset += (int)read;
                }
            } catch (Exception error) {
                failure = error;
            }
        });
        reader.IsBackground = true;
        reader.Start();
        if (!reader.Join(TimeSpan.FromSeconds(20)))
            throw new TimeoutException("Timed out reading raw ConPTY input");
        if (failure != null)
            throw new InvalidOperationException("Reading raw ConPTY input failed", failure);
        return observed;
    }
}
'@
$inputHandle = [FleetRawPty]::Configure()
[IO.File]::WriteAllText((Join-Path $PSScriptRoot 'ready'), '')
$bytes = [FleetRawPty]::ReadExact($inputHandle, $Count)
$partial = Join-Path $PSScriptRoot 'observed.tmp'
[IO.File]::WriteAllBytes($partial, $bytes)
[IO.File]::Move($partial, (Join-Path $PSScriptRoot 'observed'))
$timer = [Diagnostics.Stopwatch]::StartNew()
while (-not [IO.File]::Exists((Join-Path $PSScriptRoot 'release'))) {
    if ($timer.Elapsed.TotalSeconds -ge 30) { throw 'Fixture release timed out' }
    Start-Sleep -Milliseconds 50
}
"#).unwrap();
        let args = [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain([script.to_str().unwrap().into(), count.to_string()])
        .collect();
        ("powershell.exe", args)
    }

    async fn wait_for_marker(path: &Path, deadline: Duration) {
        timeout(deadline, async {
            while !path.is_file() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("native fixture timed out waiting for {}", path.display()));
    }

    async fn stop_when_signaled(mut stop: watch::Receiver<bool>) {
        let _ = stop.wait_for(|stopped| *stopped).await;
    }

    async fn record_requests(
        mut requests: mpsc::Receiver<RoutedRequest>,
        forward: mpsc::Sender<RoutedRequest>,
        observed: mpsc::UnboundedSender<ClientRequest>,
        stop: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let shutdown = stop_when_signaled(stop);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                command = requests.recv() => {
                    let Some(command) = command else { return Ok(()) };
                    if matches!(command.request, ClientRequest::PtyInputBytes { .. }) {
                        let _ = observed.send(command.request.clone());
                    }
                    tokio::select! {
                        biased;
                        () = &mut shutdown => return Ok(()),
                        result = forward.send(command) => {
                            result.map_err(|_| io::Error::other("live router stopped receiving"))?;
                        }
                    }
                }
            }
        }
    }

    struct LiveDaemon {
        _temp: tempfile::TempDir,
        workspace: PathBuf,
        endpoint: OsString,
        stop: watch::Sender<bool>,
        tasks: [(&'static str, JoinHandle<io::Result<()>>); 3],
        observed: mpsc::UnboundedReceiver<ClientRequest>,
    }

    impl LiveDaemon {
        async fn start(count: usize) -> Self {
            let (temp, endpoint) = private_endpoint();
            let workspace = temp.path().join("workspace");
            let state = temp.path().join("state");
            fs::create_dir_all(workspace.join(".fleet")).unwrap();
            fs::create_dir(&state).unwrap();
            let (binary, args) = native_harness(&workspace, count);
            fs::write(workspace.join(".fleet/harnesses.toml"), format!(
                "[harnesses.fixture]\nbinary = {}\ninteractive_args = {}\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n",
                json!(binary), json!(args)
            )).unwrap();

            let server = IpcServer::bind(&endpoint).unwrap();
            let events = server.publisher();
            let registry = ViewportRegistry::default();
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

            let (to_relay, from_server) = mpsc::channel(8);
            let (to_router, from_relay) = mpsc::channel(8);
            let (record, observed) = mpsc::unbounded_channel();
            let (stop, stopped) = watch::channel(false);
            let relay = tokio::spawn(record_requests(
                from_server,
                to_router,
                record,
                stopped.clone(),
            ));
            let server_task = tokio::spawn(
                server.run_with_requests(stop_when_signaled(stopped.clone()), Some(to_relay)),
            );
            let router = tokio::spawn(session_dispatch::run(
                Some(session),
                DispatchConfig {
                    projects,
                    worktree_root: temp.path().join("worktrees"),
                    ipc_endpoint: endpoint.clone(),
                },
                registry,
                from_relay,
                events,
                stop_when_signaled(stopped),
            ));
            let fixture = Self {
                _temp: temp,
                workspace,
                endpoint,
                stop,
                observed,
                tasks: [
                    ("IPC server", server_task),
                    ("session router", router),
                    ("request relay", relay),
                ],
            };
            wait_for_marker(&fixture.workspace.join("ready"), LIVE_READY).await;
            fixture
        }

        fn dispatcher(&self, ticket: &str) -> PtyInputDispatcher {
            PtyInputDispatcher::with_config(
                self.endpoint.clone(),
                ticket.into(),
                PtyInputConfig {
                    timeout: Duration::from_secs(5),
                    ..Default::default()
                },
            )
            .unwrap()
        }

        async fn observed_bytes(&self) -> Vec<u8> {
            let observed = self.workspace.join("observed");
            wait_for_marker(&observed, LIVE_RESULT).await;
            fs::read(observed).unwrap()
        }

        fn requests(&mut self) -> Vec<ClientRequest> {
            std::iter::from_fn(|| self.observed.try_recv().ok()).collect()
        }

        fn signal_shutdown(&self) {
            let _ = fs::write(self.workspace.join("release"), []);
            self.stop.send_replace(true);
        }

        async fn stop(mut self) {
            self.signal_shutdown();
            for (phase, task) in &mut self.tasks {
                if let Ok(result) = timeout(LIVE_TEARDOWN, task).await {
                    result
                        .unwrap_or_else(|error| panic!("{phase} task failed: {error}"))
                        .unwrap_or_else(|error| panic!("{phase} shut down with error: {error}"));
                } else {
                    let failed = *phase;
                    for (_, task) in &self.tasks {
                        task.abort();
                    }
                    panic!("{failed} did not shut down within {LIVE_TEARDOWN:?}");
                }
            }
        }
    }

    impl Drop for LiveDaemon {
        fn drop(&mut self) {
            self.signal_shutdown();
        }
    }

    async fn live_test(test: impl Future<Output = ()>) {
        timeout(LIVE_OVERALL, test)
            .await
            .expect("live daemon PTY deadline");
    }

    async fn live_flush(dispatcher: &PtyInputDispatcher) -> Result<(), PtyInputError> {
        timeout(LIVE_DISPATCH, dispatcher.flush())
            .await
            .expect("live flush deadline")
    }

    async fn live_shutdown(dispatcher: PtyInputDispatcher) -> Result<(), PtyInputError> {
        timeout(LIVE_DISPATCH, dispatcher.shutdown())
            .await
            .expect("live dispatcher shutdown deadline")
    }

    fn encoded_keys() -> impl Iterator<Item = Vec<u8>> {
        [(character("c"), CTRL), (Key::Escape, NONE)]
            .into_iter()
            .chain(ARROWS.into_iter().map(|(key, _)| (key, NONE)))
            .map(|(key, modifiers)| encode_key(&key, modifiers, false).unwrap())
    }

    async fn send_escape(dispatcher: &PtyInputDispatcher) {
        enqueue(dispatcher, &encode_key(&Key::Escape, NONE, false).unwrap());
        assert_eq!(live_flush(dispatcher).await, Ok(()));
    }

    #[tokio::test]
    async fn tc_34_67_distinct_acknowledged_commands() {
        live_test(async {
            let mut live = LiveDaemon::start(GOLDEN.len()).await;
            let dispatcher = live.dispatcher(TICKET);
            for bytes in encoded_keys() {
                enqueue(&dispatcher, &bytes);
                assert_eq!(live_flush(&dispatcher).await, Ok(()));
            }
            assert_eq!(live.observed_bytes().await, GOLDEN);
            let expected: Vec<_> = GOLDEN_CHUNKS
                .iter()
                .map(|bytes| input(TICKET, bytes))
                .collect();
            assert_eq!(live.requests(), expected);
            assert_eq!(live_shutdown(dispatcher).await, Ok(()));
            live.stop().await;
        })
        .await;
    }

    #[tokio::test]
    async fn tc_34_68_burst_submission() {
        live_test(async {
            let mut live = LiveDaemon::start(GOLDEN.len()).await;
            let dispatcher = live.dispatcher(TICKET);
            for bytes in encoded_keys() {
                enqueue(&dispatcher, &bytes);
            }
            assert_eq!(live_flush(&dispatcher).await, Ok(()));
            assert_eq!(live.observed_bytes().await, GOLDEN);
            let requests = live.requests();
            assert!((1..=6).contains(&requests.len()));
            for request in &requests {
                assert!(
                    matches!(request, ClientRequest::PtyInputBytes { ticket_id, raw_bytes }
                    if ticket_id == TICKET && (1..=4_096).contains(&raw_bytes.len()))
                );
            }
            assert_eq!(ordered_bytes(&requests), GOLDEN);
            assert_eq!(live_shutdown(dispatcher).await, Ok(()));
            live.stop().await;
        })
        .await;
    }

    #[tokio::test]
    async fn tc_34_69_standalone_escape() {
        live_test(async {
            let mut live = LiveDaemon::start(1).await;
            let dispatcher = live.dispatcher(TICKET);
            send_escape(&dispatcher).await;
            assert_eq!(live.observed_bytes().await, b"\x1b");
            assert_eq!(live.requests(), [input(TICKET, b"\x1b")]);
            assert_eq!(live_shutdown(dispatcher).await, Ok(()));
            live.stop().await;
        })
        .await;
    }

    #[tokio::test]
    async fn tc_34_70_missing_live_ticket() {
        live_test(async {
            let mut live = LiveDaemon::start(1).await;
            let missing = live.dispatcher(MISSING);
            let bytes = encode_key(&character("x"), NONE, false).unwrap();
            enqueue(&missing, &bytes);
            let error = PtyInputError::Rejected(RequestError::NotFound);
            assert_eq!(live_flush(&missing).await, Err(error));
            assert_eq!(missing.try_enqueue(vec![b'y']), Err(PtyInputError::Closed));
            assert_eq!(live_shutdown(missing).await, Err(error));
            assert_eq!(live.requests(), [input(MISSING, b"x")]);
            assert!(timeout(NO_CONNECTION, live.observed_bytes()).await.is_err());

            let dispatcher = live.dispatcher(TICKET);
            send_escape(&dispatcher).await;
            assert_eq!(live.observed_bytes().await, b"\x1b");
            assert_eq!(live.requests(), [input(TICKET, b"\x1b")]);
            assert_eq!(live_shutdown(dispatcher).await, Ok(()));
            live.stop().await;
        })
        .await;
    }
}
