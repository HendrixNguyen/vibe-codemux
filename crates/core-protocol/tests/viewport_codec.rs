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
        rows: vec![vec![
            StyledRun {
                foreground: [1, 2, 3],
                background: [4, 5, 6],
                bold: true,
                italic: false,
                underline: false,
                text: "A".into(),
            },
            StyledRun {
                foreground: [7, 8, 9],
                background: [10, 11, 12],
                bold: false,
                italic: true,
                underline: false,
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
    let mut buf = BytesMut::new();
    ViewportCodec::default()
        .encode(expected.clone(), &mut buf)
        .unwrap();
    assert_eq!(&buf[..4], &[128, 0, 0, 32]);
    assert_eq!(buf[10], 1);
    assert_eq!(buf[19], 5);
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
    )
        .prop_map(
            |(foreground, background, bold, italic, underline, text)| StyledRun {
                foreground,
                background,
                bold,
                italic,
                underline,
                text,
            },
        );
    (
        any::<u16>(),
        any::<u16>(),
        any::<bool>(),
        prop::collection::vec(prop::collection::vec(run, 0..4), 0..4),
    )
        .prop_map(|(cursor_x, cursor_y, cursor_visible, rows)| Vt100Snapshot {
            cursor_x,
            cursor_y,
            cursor_visible,
            rows,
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
