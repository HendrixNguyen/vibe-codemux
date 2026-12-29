use std::future::{Future, poll_fn};
use std::io::{self, ErrorKind, Write};
use std::pin::pin;
use std::task::Poll;

use bytes::BytesMut;
use core_protocol::{StyledRun, ViewportCodec, Vt100Snapshot};
use futures_util::StreamExt;
use tokio::io::{AsyncWriteExt, DuplexStream, duplex};
use tokio_util::codec::{Encoder, FramedRead};

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    demonstrate(&mut io::stdout()).await
}

async fn demonstrate(output: &mut impl Write) -> io::Result<()> {
    let first = encode("Hello", 7, 2)?;
    let second = encode("Chào", 3, 4)?;
    let hex = first
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>();
    writeln!(output, "Frame 1 hex: {}", hex.join(" "))?;

    // Each demo write fits in the duplex buffer, so the same task can read after writing.
    let (mut writer, reader) = duplex(256);
    let mut frames = FramedRead::new(reader, ViewportCodec::default());

    writer.write_all(&first[..2]).await?;
    expect_pending(&mut frames).await?;
    writeln!(output, "Waiting: incomplete length prefix")?;

    // Send the rest of frame 1 and the start of frame 2 in a single write.
    let chunk = [&first[2..], &second[..7]].concat();
    writer.write_all(&chunk).await?;
    print_frame(output, 1, &mut frames).await?;
    expect_pending(&mut frames).await?;
    writeln!(output, "Waiting: incomplete frame 2 payload")?;

    writer.write_all(&second[7..]).await?;
    print_frame(output, 2, &mut frames).await?;

    writer.write_all(&first[..7]).await?;
    writer.shutdown().await?;
    match frames.next().await {
        Some(Err(error)) if error.kind() == ErrorKind::UnexpectedEof => {
            writeln!(output, "EOF: truncated frame rejected ({:?})", error.kind())
        }
        Some(Err(error)) => Err(error),
        _ => Err(io::Error::other("expected a truncated frame at EOF")),
    }
}

fn encode(text: &str, cursor_x: u16, cursor_y: u16) -> io::Result<BytesMut> {
    let snapshot = Vt100Snapshot {
        cursor_x,
        cursor_y,
        cursor_visible: true,
        wrapped_rows: None,
        rows: vec![vec![StyledRun {
            foreground: [255, 180, 64],
            background: [0, 0, 0],
            bold: true,
            italic: false,
            underline: false,
            text: text.into(),
            hyperlink: None,
        }]],
    };
    let mut bytes = BytesMut::new();
    ViewportCodec::default().encode(snapshot, &mut bytes)?;
    Ok(bytes)
}

async fn expect_pending(frames: &mut FramedRead<DuplexStream, ViewportCodec>) -> io::Result<()> {
    // Poll once to observe Pending without waiting for bytes we have not written yet.
    let mut next = pin!(frames.next());
    match poll_fn(|cx| Poll::Ready(next.as_mut().poll(cx))).await {
        Poll::Pending => Ok(()),
        Poll::Ready(Some(Err(error))) => Err(error),
        Poll::Ready(_) => Err(io::Error::other(
            "expected the decoder to wait for more bytes",
        )),
    }
}

async fn print_frame(
    output: &mut impl Write,
    number: usize,
    frames: &mut FramedRead<DuplexStream, ViewportCodec>,
) -> io::Result<()> {
    let frame = frames
        .next()
        .await
        .ok_or_else(|| io::Error::other("missing demo frame"))??;
    let [row] = frame.rows.as_slice() else {
        return Err(io::Error::other("expected one demo row"));
    };
    let [run] = row.as_slice() else {
        return Err(io::Error::other("expected one demo text run"));
    };
    writeln!(
        output,
        "Decoded frame {number}: {} at ({}, {})",
        run.text, frame.cursor_x, frame.cursor_y
    )
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn reports_waiting_frames_and_truncation_in_order() {
        let mut output = Vec::new();
        super::demonstrate(&mut output).await.unwrap();
        let output = String::from_utf8(output).unwrap();
        let lines: Vec<_> = output.lines().collect();
        assert!(lines[0].starts_with("Frame 1 hex: 00 00"));
        assert_eq!(
            &lines[1..],
            &[
                "Waiting: incomplete length prefix",
                "Decoded frame 1: Hello at (7, 2)",
                "Waiting: incomplete frame 2 payload",
                "Decoded frame 2: Chào at (3, 4)",
                "EOF: truncated frame rejected (UnexpectedEof)",
            ]
        );
    }
}
