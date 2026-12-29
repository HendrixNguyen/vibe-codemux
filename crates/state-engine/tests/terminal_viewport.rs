use core_protocol::{MAX_TERMINAL_URL_BYTES, REJECTED_HYPERLINK};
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

#[test]
fn records_soft_wraps_without_joining_explicit_line_breaks() {
    let mut view = TerminalViewport::new(6, 60).unwrap();
    let url = format!(
        "https://auth.example.com/device?client_id={}&scope=openid+profile",
        "a".repeat(117)
    );
    assert_eq!(url.len(), 180);
    view.feed(url.as_bytes());
    view.feed(b"\r\nnext line");
    let snapshot = view.snapshot();
    assert_eq!(snapshot.wrapped_rows.as_deref(), Some(&[0, 1][..]));
    let visible: String = snapshot.rows[..3]
        .iter()
        .flatten()
        .map(|run| run.text.as_str())
        .collect();
    assert_eq!(visible.trim_end(), url);
}

fn linked_text(view: &TerminalViewport) -> Vec<(usize, String, String)> {
    view.snapshot()
        .rows
        .into_iter()
        .enumerate()
        .flat_map(|(row, runs)| {
            runs.into_iter()
                .filter_map(move |run| run.hyperlink.map(|uri| (row, run.text, uri)))
        })
        .collect()
}

#[test]
fn osc8_tracks_bel_st_and_inline_styles_across_rows_and_chunks() {
    let uri = "https://auth.example.com/authorize;a=b";
    let input = format!(
        "> \x1b]8;id=auth;{uri}\x07Sign in \x1b[1mhere\x1b[0m\x1b]8;;\x1b\\.\r\n\x1b]8;;https://other.example\x1b\\Other\x1b]8;;\x07"
    );
    for size in [1, 7, input.len()] {
        let mut view = TerminalViewport::new(4, 10).unwrap();
        for chunk in input.as_bytes().chunks(size) {
            view.feed(chunk);
        }
        assert_eq!(view.snapshot().wrapped_rows.as_deref(), Some(&[0][..]));
        assert_eq!(
            linked_text(&view),
            [
                (0, "Sign in ".into(), uri.into()),
                (1, "here".into(), uri.into()),
                (2, "Other".into(), "https://other.example".into()),
            ]
        );
        assert!(view.snapshot().rows[1][0].bold);
    }
}

#[test]
fn osc8_lifecycle_scroll_erase_resize_and_alternate_screen() {
    let uri = "https://primary.example";
    let mut view = TerminalViewport::new(3, 8).unwrap();
    // Scroll while an OSC-8 span is open, then hard-wrap to another row.
    view.feed(format!("zero\r\n\x1b]8;;{uri}\x07one\r\ntwo\r\nthree\x1b]8;;\x07").as_bytes());
    assert_eq!(
        linked_text(&view),
        [
            (0, "one".into(), uri.into()),
            (1, "two".into(), uri.into()),
            (2, "three".into(), uri.into()),
        ]
    );

    view.feed(b"\x1b[?1049h\x1b]8;;https://alternate.example\x07alt\x1b]8;;\x07");
    assert_eq!(
        linked_text(&view),
        [(0, "alt".into(), "https://alternate.example".into())]
    );
    view.feed(b"\x1b[?1049l");
    assert_eq!(linked_text(&view).len(), 3);
    view.feed(b"\x1b[?1049halt\x1b[?1049l");
    assert_eq!(linked_text(&view).len(), 3);
    view.feed(b"\x1b[?47h");
    assert!(linked_text(&view).is_empty());
    view.feed(b"\x1b[?47l");

    view.resize(2, 4).unwrap();
    assert_eq!(
        linked_text(&view),
        [
            (0, "two".into(), uri.into()),
            (1, "thre".into(), uri.into())
        ]
    );
    view.feed(b"\x1b[1;1Htwo"); // The same label written without an OSC-8 target.
    assert_eq!(linked_text(&view), [(1, "thre".into(), uri.into())]);
    view.feed(b"\x1b[2;3H\x1b[K");
    assert_eq!(linked_text(&view), [(1, "th".into(), uri.into())]);
    view.feed(b"\x1b[2J");
    assert!(linked_text(&view).is_empty());
}

#[test]
fn osc8_lifecycle_excludes_untouched_cells_and_rejects_incomplete_targets() {
    let mut view = TerminalViewport::new(3, 12).unwrap();
    view.feed(b"unchanged\r\x1b]8;;https://example.com\x07\x1b[8GX\x1b]8;;\x07");
    assert_eq!(
        linked_text(&view),
        [(0, "X".into(), "https://example.com".into())]
    );

    let mut view = TerminalViewport::new(3, 20).unwrap();
    view.feed(b"\x1b]8;;https://example.com/\nabc\x07control ");
    view.feed(b"\x1b]8;;https://example.com\x1b[0mwrong terminator ");
    view.feed(
        format!(
            "\x1b]8;;https://example.com/{}\x07too long ",
            "a".repeat(MAX_TERMINAL_URL_BYTES)
        )
        .as_bytes(),
    );
    view.feed(b"\x1b]8;;https://example.com/\xff\x07invalid UTF-8 ");
    view.feed(
        format!(
            "\x1b]8;;https://example.com/{}x\x07truncated ",
            ";".repeat(14)
        )
        .as_bytes(),
    );
    let tags = linked_text(&view);
    assert!(!tags.is_empty());
    assert!(
        tags.iter()
            .all(|(_, _, target)| target == REJECTED_HYPERLINK)
    );
}

#[test]
fn osc8_lifecycle_keeps_wide_and_combining_text_linked() {
    let mut view = TerminalViewport::new(2, 8).unwrap();
    view.feed(b"\x1b]8;;https://example.com\x07");
    for byte in "黄e\u{301}".bytes() {
        view.feed(&[byte]);
    }
    view.feed(b"\x1b]8;;\x07");
    assert_eq!(
        linked_text(&view),
        [(0, "黄e\u{301}".into(), "https://example.com".into())]
    );
}

fn identical_links() -> TerminalViewport {
    let mut view = TerminalViewport::new(4, 8).unwrap();
    for row in 1..=4 {
        view.feed(
            format!("\x1b[{row};1H\x1b]8;;https://example.com/{row}\x07same\x1b]8;;\x07")
                .as_bytes(),
        );
    }
    view
}

fn link_positions(view: &TerminalViewport) -> Vec<(usize, u8)> {
    linked_text(view)
        .into_iter()
        .map(|(row, _, target)| {
            (
                row,
                target
                    .strip_prefix("https://example.com/")
                    .unwrap()
                    .parse()
                    .unwrap(),
            )
        })
        .collect()
}

#[test]
fn osc8_lifecycle_partial_scrolls_move_identical_labels_with_their_targets() {
    for (command, expected) in [
        (b"\x1b[1;3r\x1b[S".as_slice(), &[(0, 2), (1, 3), (3, 4)][..]),
        (b"\x1b[2;4r\x1b[4;1H\n", &[(0, 1), (1, 3), (2, 4)]),
        (b"\x1b[2;3r\x1b[3;8Hxy", &[(0, 1), (1, 3), (3, 4)]),
    ] {
        let mut view = identical_links();
        view.feed(command);
        assert_eq!(link_positions(&view), expected);
    }
}

#[test]
fn osc8_lifecycle_inserting_and_deleting_lines_moves_tags_with_text() {
    for (edit, expected) in [
        (b'L', [(0, 1), (2, 2), (3, 3)]),
        (b'M', [(0, 1), (1, 3), (2, 4)]),
    ] {
        let mut view = identical_links();
        view.feed(b"\x1b[2;1H\x1b[");
        view.feed(&[edit]);
        assert_eq!(link_positions(&view), expected);
    }
}

#[test]
fn osc8_ignored_grid_edit_cannot_move_targets() {
    let mut view = identical_links();
    view.feed(b"\x1b[2;1H\x1b[1?M");
    assert_eq!(link_positions(&view), [(0, 1), (1, 2), (2, 3), (3, 4)]);
}

#[test]
fn osc8_lifecycle_exact_width_writes_with_explicit_margins_keep_links() {
    for (margin, row) in [("1;3", 0), ("2;3", 1)] {
        for text in ["abcdefgh", "黄é黃cde"] {
            let mut view = TerminalViewport::new(3, 8).unwrap();
            view.feed(b"\x1b[3;1H\x1b]8;;https://example.com/other\x07other\x1b]8;;\x07");
            view.feed(format!("\x1b[{margin}r\x1b]8;;https://example.com\x07").as_bytes());
            for byte in text.bytes() {
                view.feed(&[byte]);
            }
            view.feed(b"\x1b]8;;\x07");
            assert_eq!(
                linked_text(&view),
                [
                    (row, text.into(), "https://example.com".into()),
                    (2, "other".into(), "https://example.com/other".into()),
                ]
            );
        }
    }
}

#[test]
fn osc8_lifecycle_wide_wrap_preserves_the_untouched_last_cell() {
    for existing in [false, true] {
        let mut view = TerminalViewport::new(2, 8).unwrap();
        view.feed(b"1234567");
        if existing {
            view.feed(b"\x1b]8;;https://existing.example\x07X\x1b]8;;\x07");
        } else {
            view.feed(b"X");
        }
        view.feed(b"\x1b[8G\x1b]8;;https://example.com\x07");
        view.feed("黄".as_bytes());
        view.feed(b"\x1b]8;;\x07");
        let snapshot = view.snapshot();
        let last = snapshot.rows[0].last().unwrap();
        assert!(last.text.ends_with('X'));
        assert_eq!(
            last.hyperlink.as_deref(),
            existing.then_some("https://existing.example")
        );
        assert_eq!(snapshot.rows[1][0].text, "黄");
        assert_eq!(
            snapshot.rows[1][0].hyperlink.as_deref(),
            Some("https://example.com")
        );
    }
}

#[test]
fn osc8_lifecycle_growing_after_scroll_keeps_shifted_links() {
    for alternate in [false, true] {
        let mut view = identical_links();
        view.feed(b"\r\n");
        if alternate {
            view.feed(b"\x1b[?1049h");
        }
        view.resize(6, 8).unwrap();
        if alternate {
            view.feed(b"\x1b[?1049l");
        }
        assert_eq!(
            linked_text(&view),
            [
                (1, "same".into(), "https://example.com/2".into()),
                (2, "same".into(), "https://example.com/3".into()),
                (3, "same".into(), "https://example.com/4".into()),
            ]
        );
    }
}

#[test]
fn osc8_variation_selectors_keep_the_base_glyph_target() {
    let original = "https://example.com";
    let later = "https://different.example";
    for (width, expected) in [
        (
            8,
            vec![
                (0, "A❤️".into(), original.into()),
                (0, "B".into(), later.into()),
            ],
        ),
        (
            2,
            vec![
                (0, "A".into(), original.into()),
                (1, "❤️".into(), original.into()),
                (2, "B".into(), later.into()),
            ],
        ),
    ] {
        let mut view = TerminalViewport::new(4, width).unwrap();
        let input = format!("\x1b]8;;{original}\x07A❤\x1b]8;;{later}\x07\u{fe0f}B\x1b]8;;\x07");
        for byte in input.bytes() {
            view.feed(&[byte]);
        }
        assert_eq!(linked_text(&view), expected);
    }
}

#[test]
fn osc8_repeat_scroll_moves_existing_links_and_tags_only_the_repeats() {
    for (margin, expected) in [
        ("1;4", vec![(0, 2), (1, 3), (2, 4)]),
        ("2;4", vec![(0, 1), (1, 3), (2, 4)]),
    ] {
        let mut view = identical_links();
        view.feed(format!("\x1b[{margin}r\x1b[4;8H-\x1b[5b").as_bytes());
        assert_eq!(link_positions(&view), expected);

        view.feed(b"\x1b]8;;https://example.com/5\x07\x1b[2b\x1b]8;;\x07");
        assert_eq!(
            linked_text(&view).last(),
            Some(&(3, "--".into(), "https://example.com/5".into()))
        );
    }
}

#[test]
fn osc8_widening_at_scroll_margin_retains_the_visible_owner() {
    let url = "https://example.com";
    for margin in ["1;3", "2;3"] {
        let mut view = TerminalViewport::new(3, 3).unwrap();
        view.feed(format!("\x1b[{margin}r\x1b[3;1H\x1b]8;;{url}\x07ab❤️\x1b]8;;\x07").as_bytes());
        assert!(
            linked_text(&view)
                .iter()
                .any(|(_, text, target)| text.contains("❤️") && target == url)
        );
    }
}

#[test]
fn shrinking_hidden_screen_suppresses_only_the_affected_plain_text() {
    let mut view = TerminalViewport::new(3, 60).unwrap();
    view.feed(b"https://example.com.test/device\r\nhttps://other.test\x1b[?1049h");
    view.resize(3, 19).unwrap();
    view.feed(b"\x1b[?1049l");

    let snapshot = view.snapshot();
    assert_eq!(snapshot.rows[0][0].text, "https://example.com");
    assert_eq!(
        snapshot.rows[0][0].hyperlink.as_deref(),
        Some(REJECTED_HYPERLINK)
    );
    assert!(snapshot.rows[1].iter().all(|run| run.hyperlink.is_none()));
}

#[test]
fn osc8_reentering_alternate_screen_resets_the_scroll_region() {
    for reenter in [b"\x1b[?1049h".as_slice(), b"\x1b[?25;1;1049h"] {
        let mut view = TerminalViewport::new(4, 16).unwrap();
        view.feed(b"\x1b[?1049h\x1b[2;4r\x1b[?1049l");
        view.feed(reenter);
        for row in 1..=4 {
            view.feed(
                format!("\x1b[{row};1H\x1b]8;;https://example.com/{row}\x07sign in\x1b]8;;\x07")
                    .as_bytes(),
            );
        }
        view.feed(b"\r\n");
        assert_eq!(link_positions(&view), [(0, 2), (1, 3), (2, 4)]);
    }
}

#[test]
fn osc8_dcs_termination_tracks_an_identical_plain_overwrite() {
    for terminator in [b"\x9c".as_slice(), b"\x18", b"\x1a", b"\x1b\\"] {
        let input = [b"\r\x1bPq".as_slice(), terminator, b"sign in"].concat();
        for split in 0..=input.len() {
            let mut view = TerminalViewport::new(2, 16).unwrap();
            view.feed(b"\x1b]8;;https://example.com\x07sign in\x1b]8;;\x07");
            view.feed(&input[..split]);
            view.feed(&input[split..]);
            assert_eq!(view.snapshot().rows[0][0].text.trim_end(), "sign in");
            assert!(
                linked_text(&view).is_empty(),
                "{terminator:?} at split {split}"
            );
        }
    }
}

#[test]
fn osc8_reverse_index_at_physical_top_scrolls_the_partial_region() {
    let mut view = identical_links();
    view.feed(b"\x1b[2;4r\x1b[H\x1bM");
    assert_eq!(link_positions(&view), [(0, 1), (2, 2), (3, 3)]);
}

#[test]
fn snapshots_budget_targets_before_copying_and_omit_legacy_metadata() {
    use core_protocol::ViewportCodec;
    use std::fmt::Write as _;

    let long = "https://example.com/".to_owned();
    let long = format!("{long}{}", "a".repeat(MAX_TERMINAL_URL_BYTES - long.len()));
    let mut view = TerminalViewport::new(4, 128).unwrap();
    let mut bytes = format!("\x1b]8;;{long}\x07");
    for index in 0..512 {
        let color = 31 + index % 2;
        write!(bytes, "\x1b[{color}mX").unwrap();
    }
    view.feed(bytes.as_bytes());
    let snapshot = view.snapshot();
    let targets: Vec<_> = snapshot
        .rows
        .iter()
        .flatten()
        .filter_map(|run| run.hyperlink.as_deref())
        .collect();
    assert_eq!(targets.len(), 512);
    assert!(targets.contains(&long.as_str()));
    assert!(targets.contains(&REJECTED_HYPERLINK));
    assert!(targets.iter().map(|uri| uri.len()).sum::<usize>() <= 1024 * 1024);

    let legacy = view
        .snapshot_for_codec(&ViewportCodec::default(), false)
        .unwrap();
    assert!(legacy.wrapped_rows.is_none());
    assert!(
        legacy
            .rows
            .iter()
            .flatten()
            .all(|run| run.hyperlink.is_none())
    );
    assert_eq!(
        legacy.rows.iter().map(Vec::len).collect::<Vec<_>>(),
        snapshot.rows.iter().map(Vec::len).collect::<Vec<_>>()
    );

    let mut small = TerminalViewport::new(1, 3).unwrap();
    small.feed(
        b"\x1b]8;;https://example.com/large\x07A\x1b]8;;https://b\x07B\x1b]8;;https://c\x07C",
    );
    let codec = ViewportCodec::new(64);
    let bounded = small.snapshot_for_codec(&codec, true).unwrap();
    let targets: Vec<_> = bounded.rows[0]
        .iter()
        .map(|run| run.hyperlink.as_deref().unwrap())
        .collect();
    assert_eq!(targets, [REJECTED_HYPERLINK, "https://b", "https://c"]);
}

#[test]
fn osc8_cursor_visibility_and_combined_alternate_screen_modes() {
    let mut view = identical_links();
    let links = link_positions(&view);
    for _ in 0..32 {
        view.feed(b"\x1b[?25l");
        assert!(!view.snapshot().cursor_visible);
        view.feed(b"\x1b[?25h");
        assert!(view.snapshot().cursor_visible);
        assert_eq!(link_positions(&view), links);
    }

    view.feed(b"\x1b[?25;1049h");
    assert!(link_positions(&view).is_empty());
    view.feed(b"\x1b[?1049;25l");
    assert!(!view.snapshot().cursor_visible);
    assert_eq!(link_positions(&view), links);
}

#[test]
fn one_dark_pro_ansi_palette_meets_dark_bg_contrast() {
    fn luminance([r, g, b]: [u8; 3]) -> f64 {
        let lin = |c: u8| {
            let v = f64::from(c) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
    }
    fn contrast(a: [u8; 3], b: [u8; 3]) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    let bg = [5, 5, 7];
    let expected: [[u8; 3]; 16] = [
        [63, 68, 81],
        [224, 85, 97],
        [140, 194, 101],
        [209, 143, 82],
        [74, 165, 240],
        [193, 98, 222],
        [66, 179, 194],
        [215, 218, 224],
        [127, 132, 142],
        [255, 97, 110],
        [165, 224, 117],
        [240, 164, 93],
        [77, 196, 255],
        [222, 115, 255],
        [76, 209, 224],
        [240, 242, 245],
    ];
    for (idx, rgb) in expected.into_iter().enumerate() {
        let code = if idx < 8 { 30 + idx } else { 90 + (idx - 8) };
        let mut view = TerminalViewport::new(1, 4).unwrap();
        view.feed(format!("\x1b[{code}mX").as_bytes());
        let actual = view.snapshot().rows[0][0].foreground;
        assert_eq!(actual, rgb, "ANSI index {idx} (SGR {code})");
        if idx >= 1 {
            let ratio = contrast(actual, bg);
            assert!(
                ratio >= 4.5,
                "ANSI index {idx} contrast {ratio:.2}:1 below 4.5:1"
            );
        }
    }
}
