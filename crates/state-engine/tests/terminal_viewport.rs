use state_engine::TerminalViewport;

#[test]
fn typical_120_column_build_row_compresses_and_preserves_styles() {
    let mut view = TerminalViewport::new(24, 120).unwrap();
    view.feed(b"\x1b[1;38;2;20;200;70m    Finished\x1b[0m \x1b[3mdev profile\x1b[0m in \x1b[4m0.42s\x1b[0m");
    let snapshot = view.snapshot();
    let row = &snapshot.rows[0];
    assert!((2..=6).contains(&row.len()), "{row:?}");
    assert_eq!(row.iter().map(|run| run.text.len()).sum::<usize>(), 120);
    assert_eq!(row[0].foreground, [20, 200, 70]);
    assert!(row[0].bold);
    assert!(
        row.iter()
            .any(|run| run.italic && run.text == "dev profile")
    );
    assert!(row.iter().any(|run| run.underline && run.text == "0.42s"));
    eprintln!("120-column build row compressed to {} spans", row.len());
}

#[test]
fn tracks_cursor_visibility_and_fragmented_escapes_on_independent_screens() {
    let mut left = TerminalViewport::new(4, 12).unwrap();
    let right = TerminalViewport::new(4, 12).unwrap();
    for bytes in [b"\x1b[2;" as &[u8], b"9H\x1b[?", b"25l"] {
        left.feed(bytes);
    }
    let hidden = left.snapshot();
    assert_eq!(
        (hidden.cursor_x, hidden.cursor_y, hidden.cursor_visible),
        (8, 1, false)
    );
    assert_eq!(
        (
            right.snapshot().cursor_x,
            right.snapshot().cursor_y,
            right.snapshot().cursor_visible
        ),
        (0, 0, true)
    );
    left.feed(b"\x1b[?25h");
    assert!(left.snapshot().cursor_visible);
    eprintln!("cursor (8, 1) hidden then shown without changing the other ticket");
}

#[test]
fn preserves_wide_and_combining_text_and_resolves_inverted_indexed_colors() {
    let mut view = TerminalViewport::new(3, 6).unwrap();
    view.feed(b"\x1b[38;5;196;48;5;244;7m");
    let utf8 = "黄e\u{0301}".as_bytes();
    view.feed(&utf8[..1]);
    view.feed(&utf8[1..]);
    let snapshot = view.snapshot();
    assert_eq!(snapshot.rows[0][0].text, "黄e\u{0301}");
    assert_eq!(snapshot.rows[0][0].foreground, [128; 3]);
    assert_eq!(snapshot.rows[0][0].background, [255, 0, 0]);
    assert_eq!(snapshot.rows[0][1].text, "   ");
    assert_eq!(snapshot.cursor_x, 3);
}

#[test]
fn splits_a_huge_equal_style_run_only_at_the_wire_byte_limit() {
    let mut view = TerminalViewport::new(1, 10_000).unwrap();
    let text = "e\u{0301}\u{0301}\u{0301}".repeat(10_000);
    view.feed(text.as_bytes());
    let rows = view.snapshot().rows;
    assert_eq!(rows[0].len(), 2);
    assert!(
        rows[0]
            .iter()
            .all(|run| run.text.len() <= usize::from(u16::MAX))
    );
    assert_eq!(
        rows[0]
            .iter()
            .map(|run| run.text.as_str())
            .collect::<String>(),
        text
    );
}

#[test]
fn pending_wrap_cursor_does_not_point_outside_the_viewport() {
    let mut view = TerminalViewport::new(2, 4).unwrap();
    view.feed(b"ABCD");
    assert_eq!((view.snapshot().cursor_x, view.snapshot().cursor_y), (3, 0));
    view.feed(b"E");
    assert_eq!((view.snapshot().cursor_x, view.snapshot().cursor_y), (1, 1));
}

#[test]
fn alternate_screen_restores_original_and_resize_validates_before_mutating() {
    let mut view = TerminalViewport::new(4, 8).unwrap();
    view.feed(b"primary\x1b[?1049h\x1b[Halt");
    assert!(view.snapshot().rows[0][0].text.starts_with("alt"));
    view.feed(b"\x1b[?1049l");
    assert!(view.snapshot().rows[0][0].text.starts_with("primary"));
    assert!(view.resize(0, 80).is_err());
    assert!(view.resize(u16::MAX, u16::MAX).is_err());
    assert_eq!(view.snapshot().rows.len(), 4);
    view.resize(5, 10).unwrap();
    assert_eq!(view.snapshot().rows.len(), 5);
    assert_eq!(view.snapshot().rows[0][0].text.len(), 10);
}
