use bytes::BytesMut;
use core_protocol::{StyledRun, ViewportCodec, Vt100Snapshot};
use futures_util::StreamExt;
use proptest::prelude::*;
use std::io::ErrorKind;
use tokio::io::{AsyncWriteExt, duplex};
use tokio_util::codec::{Decoder, Encoder, FramedRead, FramedWrite};

// 31 payload bytes: cursor, row count, run count, then RGB/flags/text per run.
const GOLDEN: &[u8] = &[
    0, 0, 0, 31, 0, 7, 0, 2, 0, 1, 0, 2, 1, 2, 3, 4, 5, 6, 1, 0, 1, b'A', 7, 8, 9, 10, 11, 12, 2,
    0, 4, 0xf0, 0x9f, 0x99, 0x82,
];

fn snapshot() -> Vt100Snapshot {
    Vt100Snapshot {
        cursor_x: 7,
        cursor_y: 2,
        cursor_visible: true,
        wrapped_rows: None,
        rows: vec![vec![
            StyledRun {
                foreground: [1, 2, 3],
                background: [4, 5, 6],
                bold: true,
                italic: false,
                underline: false,
                hyperlink: None,
                text: "A".into(),
            },
            StyledRun {
                foreground: [7, 8, 9],
                background: [10, 11, 12],
                bold: false,
                italic: true,
                underline: false,
                hyperlink: None,
                text: "🙂".into(),
            },
        ]],
    }
}

#[test]
fn encodes_golden_snapshot() {
    let mut buf = BytesMut::new();
    ViewportCodec::default()
        .encode(snapshot(), &mut buf)
        .unwrap();
    assert_eq!(&buf[..], GOLDEN);
}

#[test]
fn decodes_golden_snapshot() {
    let mut buf = BytesMut::from(GOLDEN);
    assert_eq!(
        ViewportCodec::default().decode(&mut buf).unwrap(),
        Some(snapshot())
    );
    assert!(buf.is_empty());
}

#[test]
fn extended_snapshot_retains_hidden_cursor_and_underline() {
    let mut expected = snapshot();
    expected.cursor_visible = false;
    expected.rows[0][0].underline = true;
    let mut legacy = GOLDEN.to_vec();
    legacy[..4].copy_from_slice(&[128, 0, 0, 32]);
    legacy.insert(10, 1);
    legacy[19] = 5;
    let mut buf = BytesMut::new();
    ViewportCodec::default()
        .encode(expected.clone(), &mut buf)
        .unwrap();
    assert_eq!(&buf[..], legacy);
    let mut bad_flags = buf.clone();
    bad_flags[10] = 128;
    invalid(&bad_flags);
    assert_eq!(
        ViewportCodec::default().decode(&mut buf).unwrap(),
        Some(expected)
    );
    assert!(buf.is_empty());
}

#[test]
fn handles_every_split_of_golden_frame() {
    for split in 0..GOLDEN.len() {
        let mut codec = ViewportCodec::default();
        let mut buf = BytesMut::from(&GOLDEN[..split]);
        assert_eq!(codec.decode(&mut buf).unwrap(), None, "split {split}");
        buf.extend_from_slice(&GOLDEN[split..]);
        assert_eq!(codec.decode(&mut buf).unwrap(), Some(snapshot()));
        assert_eq!(codec.decode_eof(&mut buf).unwrap(), None);
    }
}

fn invalid(bytes: &[u8]) {
    let error = ViewportCodec::default()
        .decode(&mut BytesMut::from(bytes))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
}

#[test]
fn rejects_malformed_complete_frames() {
    invalid(&u32::MAX.to_be_bytes());
    invalid(&[0, 0, 0, 5]);
    for (index, value) in [
        (8, 255),
        (10, 255),
        (18, 4),
        (18, 128),
        (20, 255),
        (21, 255),
    ] {
        let mut bytes = GOLDEN.to_vec();
        bytes[index] = value;
        invalid(&bytes);
    }
    let mut trailing = GOLDEN.to_vec();
    trailing[3] += 1;
    trailing.push(0);
    invalid(&trailing);
}

#[tokio::test]
async fn distinguishes_clean_eof_from_truncation() {
    for complete in [false, true] {
        let (mut writer, reader) = duplex(256);
        let mut frames = FramedRead::new(reader, ViewportCodec::default());
        writer
            .write_all(&[GOLDEN, GOLDEN, &GOLDEN[..7]].concat())
            .await
            .unwrap();
        for _ in 0..2 {
            assert_eq!(frames.next().await.unwrap().unwrap(), snapshot());
        }
        if complete {
            writer.write_all(&GOLDEN[7..]).await.unwrap();
        }
        writer.shutdown().await.unwrap();
        if complete {
            assert_eq!(frames.next().await.unwrap().unwrap(), snapshot());
        } else {
            assert_eq!(
                frames.next().await.unwrap().unwrap_err().kind(),
                ErrorKind::UnexpectedEof
            );
        }
        assert!(frames.next().await.is_none());
    }
}

// Exercise the async writer independently of its reader.
#[tokio::test]
async fn async_writer_emits_golden_frame() {
    use tokio::io::AsyncReadExt;
    let (writer, mut reader) = duplex(128);
    let mut frames = FramedWrite::new(writer, ViewportCodec::default());
    futures_util::SinkExt::send(&mut frames, snapshot())
        .await
        .unwrap();
    let mut bytes = [0; GOLDEN.len()];
    reader.read_exact(&mut bytes).await.unwrap();
    assert_eq!(bytes, GOLDEN);
}

fn snapshots() -> impl Strategy<Value = Vt100Snapshot> {
    let run = (
        any::<[u8; 3]>(),
        any::<[u8; 3]>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        ".{0,16}",
        prop::option::of(".{1,24}"),
    )
        .prop_map(
            |(foreground, background, bold, italic, underline, text, hyperlink)| StyledRun {
                foreground,
                background,
                bold,
                italic,
                underline,
                text,
                hyperlink,
            },
        );
    (
        any::<u16>(),
        any::<u16>(),
        any::<bool>(),
        prop::collection::vec((any::<bool>(), prop::collection::vec(run, 0..4)), 0..12),
    )
        .prop_map(|(cursor_x, cursor_y, cursor_visible, flagged_rows)| {
            let wrapped_rows: Vec<_> = flagged_rows
                .iter()
                .enumerate()
                .filter_map(|(row, (wrapped, _))| wrapped.then_some(row as u16))
                .collect();
            Vt100Snapshot {
                cursor_x,
                cursor_y,
                cursor_visible,
                rows: flagged_rows.into_iter().map(|(_, row)| row).collect(),
                wrapped_rows: (!wrapped_rows.is_empty()).then_some(wrapped_rows),
            }
        })
}

proptest! {
    #[test]
    fn preserves_frames_across_chunk_partitions(
        expected in prop::collection::vec(snapshots(), 1..8),
        sizes in prop::collection::vec(1usize..100, 1..24),
    ) {
        let mut codec = ViewportCodec::default();
        let mut wire = BytesMut::new();
        let mut ends = Vec::new();
        for frame in &expected {
            codec.encode(frame.clone(), &mut wire).unwrap();
            ends.push(wire.len());
        }
        let mut buf = BytesMut::new();
        let mut received = Vec::new();
        let mut offset = 0;
        for n in sizes.into_iter().cycle() {
            let end = (offset + n).min(wire.len());
            buf.extend_from_slice(&wire[offset..end]);
            while let Some(frame) = codec.decode(&mut buf).unwrap() {
                received.push(frame);
            }
            let count = ends.partition_point(|&frame_end| frame_end <= end);
            prop_assert_eq!(&received, &expected[..count]);
            offset = end;
            if offset == wire.len() { break; }
        }
        prop_assert_eq!(codec.decode_eof(&mut buf).unwrap(), None);
    }

    #[test]
    fn arbitrary_input_does_not_panic(bytes in prop::collection::vec(any::<u8>(), 0..192)) {
        // Prefix the same random bytes with a valid length to reach the payload parser, too.
        let mut framed = (bytes.len() as u32).to_be_bytes().to_vec();
        framed.extend_from_slice(&bytes);
        let mut extended = framed.clone();
        extended[0] |= 0x80;
        for input in [&bytes, &framed, &extended] {
            let _ = ViewportCodec::default().decode_eof(&mut BytesMut::from(input.as_slice()));
        }
    }
}

#[test]
fn wraps_and_hyperlinks_round_trip() {
    let mut frame = snapshot();
    frame.rows.resize_with(10, Vec::new);
    frame.wrapped_rows = Some(vec![0, 7, 9]);
    frame.rows[0][0].hyperlink = Some("https://example.com/a;b".into());

    let mut codec = ViewportCodec::default();
    let mut wire = BytesMut::new();
    codec.encode(frame.clone(), &mut wire).unwrap();
    assert_eq!(wire[10], 6);
    assert_eq!(wire[19], 9);
    assert_eq!(&wire[wire.len() - 2..], &[0b1000_0001, 0b10]);
    assert_eq!(codec.decode(&mut wire).unwrap(), Some(frame.clone()));
    assert!(wire.is_empty());
    assert!(frame.is_row_wrapped(9));
    assert!(!frame.is_row_wrapped(8));
    assert!(!frame.is_row_wrapped(usize::MAX));
}

#[test]
fn rejects_malformed_link_and_wrap_metadata() {
    let mut linked = snapshot();
    linked.wrapped_rows = Some(vec![0]);
    linked.rows[0][0].hyperlink = Some("https://example.com".into());
    let mut wire = BytesMut::new();
    let mut codec = ViewportCodec::default();
    codec.encode(linked.clone(), &mut wire).unwrap();
    for (index, value) in [
        (10, 2), // run hyperlink bit without header opt-in
        (10, 0x86),
        (19, 0x89),
        (24, 0),                // zero URI length
        (24, 255),              // truncated URI
        (25, 255),              // invalid UTF-8 URI
        (wire.len() - 1, 0),    // empty wrap bitset
        (wire.len() - 1, 0b11), // nonzero padding
    ] {
        let mut malformed = wire.clone();
        malformed[index] = value;
        invalid(&malformed);
    }
    let mut no_hyperlinks = GOLDEN.to_vec();
    no_hyperlinks[..4].copy_from_slice(&[128, 0, 0, 32]);
    no_hyperlinks.insert(10, 4);
    invalid(&no_hyperlinks);

    for wrapped_rows in [vec![1], vec![0, 0], vec![1, 0]] {
        let invalid = Vt100Snapshot {
            wrapped_rows: Some(wrapped_rows),
            ..linked.clone()
        };
        let mut dst = BytesMut::from(&b"existing"[..]);
        assert_eq!(
            codec.encode(invalid, &mut dst).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(&dst[..], b"existing");
    }
    linked.rows[0][0].hyperlink = Some(String::new());
    assert_eq!(
        codec
            .encode(linked, &mut BytesMut::new())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
}
