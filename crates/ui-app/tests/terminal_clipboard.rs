#[allow(dead_code)]
#[path = "support/ipc.rs"]
mod ipc;

use core_protocol::{ClientRequest, ControlReply, KeyChord};
use dioxus::prelude::{Key, Modifiers};
use ui_app::pty_input::{
    MAX_PTY_INPUT_BYTES, PtyInputConfig, PtyInputDispatcher, PtyInputError, matches_key_chord,
    normalize_and_chunk_paste,
};

#[test]
fn tc_109_08_normalize_and_chunk_paste_line_endings_and_utf8_boundaries() {
    let chunk = |text: &str| normalize_and_chunk_paste(text, MAX_PTY_INPUT_BYTES);
    assert!(chunk("").is_empty());
    assert!(normalize_and_chunk_paste("a", 0).is_empty());
    assert!(chunk("a\r\nb\nc\rd") == [b"a\rb\rc\rd"]);
    let ascii = "a".repeat(9_000);
    let chunks = chunk(&ascii);
    assert_eq!(
        chunks.iter().map(Vec::len).collect::<Vec<_>>(),
        [4096, 4096, 808]
    );
    assert!(chunks.concat() == ascii.as_bytes());

    for scalar in ["é", "ế", "🔑"] {
        let prefix = "a".repeat(MAX_PTY_INPUT_BYTES - 1);
        let text = [prefix.as_str(), scalar, "\r\nend"].concat();
        let expected = [prefix.as_str(), scalar, "\rend"].concat();
        let chunks = chunk(&text);
        assert_eq!(chunks[0].len(), prefix.len());
        assert!(chunks.iter().all(|value| {
            !value.is_empty() && value.len() <= MAX_PTY_INPUT_BYTES && str::from_utf8(value).is_ok()
        }));
        assert!(chunks.concat() == expected.as_bytes());
        assert!(normalize_and_chunk_paste(scalar, 1) == [scalar.as_bytes()]);
    }
}

#[test]
fn tc_109_09_matches_key_chord_shifted_case_locks_and_os_modifiers() {
    let character = |text: &str| Key::Character(text.into());
    let matches = |binding, key, modifiers| {
        matches_key_chord(&KeyChord::parse(binding).unwrap(), &key, modifiers)
    };
    let ctrl = Modifiers::CONTROL;
    let shift = Modifiers::SHIFT;
    let locks = Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK | Modifiers::SCROLL_LOCK;
    for key in ["V", "v"] {
        assert!(matches("Ctrl+Shift+V", character(key), ctrl | shift));
        assert!(matches(
            "Ctrl+Shift+V",
            character(key),
            ctrl | shift | locks
        ));
    }
    for modifiers in [
        ctrl,
        ctrl | shift | Modifiers::ALT,
        ctrl | shift | Modifiers::ALT_GRAPH,
        ctrl | shift | Modifiers::HYPER,
    ] {
        assert!(!matches("Ctrl+Shift+V", character("V"), modifiers));
    }
    assert!(!matches("Ctrl+Shift+V", character("vv"), ctrl | shift));
    assert!(matches("Shift+Insert", Key::Insert, shift));
    assert!(matches("Meta+V", character("v"), Modifiers::META));
    assert!(matches("Meta+V", character("V"), Modifiers::SUPER));
    assert!(matches("Ctrl+\\", character("\\"), ctrl));
    assert!(matches("Ctrl+Space", character(" "), ctrl));
    assert!(matches("Ctrl+Space", character("Space"), ctrl));
}

#[tokio::test]
async fn tc_109_10_multi_chunk_fifo_and_queue_full_error_without_retry() {
    let (_dir, endpoint) = ipc::private_endpoint();
    let mut server = ipc::start_server(&endpoint, |_| {});
    let worker = PtyInputDispatcher::with_config(
        endpoint,
        "T-paste".into(),
        PtyInputConfig {
            queue_capacity: 2,
            ..Default::default()
        },
    )
    .unwrap();

    let input = [
        "a".repeat(4096),
        "b".repeat(4096),
        "c".repeat(4096),
        "\r\nend".into(),
    ]
    .concat();
    let mut chunks = normalize_and_chunk_paste(&input, MAX_PTY_INPUT_BYTES).into_iter();
    worker.try_enqueue(chunks.next().unwrap()).unwrap();
    let held = server.next_request().await;
    worker.try_enqueue(chunks.next().unwrap()).unwrap();
    worker.try_enqueue(chunks.next().unwrap()).unwrap();
    assert_eq!(
        worker.try_enqueue(chunks.next().unwrap()),
        Err(PtyInputError::QueueFull)
    );
    assert!(chunks.next().is_none());

    let mut held = Some(held);
    for expected in [b'a', b'b', b'c'] {
        let command = match held.take() {
            Some(command) => command,
            None => server.next_request().await,
        };
        let ClientRequest::PtyInputBytes {
            ticket_id,
            raw_bytes,
        } = command.request
        else {
            panic!("expected PTY input");
        };
        assert_eq!(ticket_id, "T-paste");
        assert_eq!(raw_bytes.len(), MAX_PTY_INPUT_BYTES);
        assert!(raw_bytes.iter().all(|&byte| byte == expected));
        command
            .reply
            .send(ControlReply::Ok { ticket_id: None })
            .unwrap();
    }
    worker.flush().await.unwrap();
    server.assert_quiet().await;
    worker.shutdown().await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn tc_109_11_clipboard_service_injectable_seam_and_zero_payload_logging() {
    use std::{cell::RefCell, rc::Rc};

    use ui_app::clipboard::{ClipboardAccess, ClipboardError, ClipboardService, SelectionReader};

    const SECRET: &str = "sk-secret-token-9999";

    struct Memory(Rc<RefCell<Option<String>>>);
    impl ClipboardAccess for Memory {
        fn read_text(&self) -> Result<Option<String>, ClipboardError> {
            self.0.borrow().clone().map_or_else(
                || Err(ClipboardError::ReadFailed(SECRET.into())),
                |text| Ok(Some(text)),
            )
        }
        fn write_text(&self, text: &str) -> Result<(), ClipboardError> {
            if text.is_empty() {
                return Err(ClipboardError::WriteFailed(SECRET.into()));
            }
            self.0.replace(Some(text.into()));
            Ok(())
        }
    }

    let clipboard = ClipboardService::from_access(Memory(Rc::default()));
    for error in [
        clipboard.read_text().unwrap_err(),
        clipboard.write_text("").unwrap_err(),
    ] {
        assert!(!error.to_string().contains(SECRET));
        assert!(!format!("{error:?}").contains(SECRET));
    }
    clipboard.write_text(SECRET).unwrap();
    assert!(clipboard.read_text().unwrap().as_deref() == Some(SECRET));
    let reader = SelectionReader::from_fn(|| async { Some(SECRET.into()) });
    assert!(reader.read_selection().await.as_deref() == Some(SECRET));

    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for file in [
        "clipboard.rs",
        "pty_input.rs",
        "modal_router.rs",
        "terminal_canvas.rs",
        "shell.rs",
    ] {
        let code = std::fs::read_to_string(src.join(file)).unwrap();
        for forbidden in ["println!", "eprintln!", "dbg!"] {
            assert!(!code.contains(forbidden), "{file} contains {forbidden}");
        }
    }
    let native = std::fs::read_to_string(src.join("clipboard.rs")).unwrap();
    for primitive in [
        "SELECTION_CLIPBOARD",
        "wait_for_text",
        "set_text",
        "OpenClipboard",
        "GlobalFree",
        "CloseClipboard",
    ] {
        assert!(native.contains(primitive), "missing {primitive}");
    }
}
