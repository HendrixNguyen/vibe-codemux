use bytes::{Buf, BufMut, BytesMut};
use std::io::{Error, ErrorKind};
use tokio_util::codec::{Decoder, Encoder};

const PREFIX_LEN: usize = 4;
const SNAPSHOT_HEADER_LEN: usize = 6;
const RUN_HEADER_LEN: usize = 9;
const BOLD: u8 = 1;
const ITALIC: u8 = 2;
const UNDERLINE: u8 = 4;
const EXTENDED: u32 = 1 << 31;
const LENGTH_MASK: u32 = EXTENDED - 1;
const HIDDEN_CURSOR: u8 = 1;

/// One contiguous run of UTF-8 terminal text with a shared style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledRun {
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub text: String,
}

/// A viewport in row order, with a zero-based cursor (column, row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vt100Snapshot {
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_visible: bool,
    pub rows: Vec<Vec<StyledRun>>,
}

/// A validated frame prefix, excluding the prefix itself from the length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportFrameHeader {
    pub payload_len: usize,
    pub extended: bool,
}

/// Length-prefixed binary viewport frames for Tokio's framed readers and writers.
///
/// All integers are big-endian. The low 31 bits of the `u32` prefix give the
/// payload length; the high bit denotes the extended format. The original
/// header is `u16` cursor x, cursor y, and row count. Extended frames then
/// have a flags byte (bit 0: cursor hidden); original frames have a visible
/// cursor. Each row begins with a `u16` run count. Runs contain foreground
/// RGB, background RGB, flags (bit 0 bold, bit 1 italic, extended bit 2
/// underline), a `u16` UTF-8 byte count, and text. Original frames without
/// underline and with a visible cursor retain their original bytes.
/// Unknown flag bits and trailing payload bytes are invalid. A malformed frame
/// is a stream error; callers should not try to resynchronize after one.
#[derive(Debug, Clone)]
pub struct ViewportCodec {
    max_payload_len: u32,
}

impl Default for ViewportCodec {
    fn default() -> Self {
        Self::new(1024 * 1024)
    }
}

impl ViewportCodec {
    pub const PREFIX_LEN: usize = PREFIX_LEN;

    /// Set the inclusive payload limit (prefix excluded), capped at 2³¹ - 1.
    pub fn new(max_payload_len: u32) -> Self {
        Self {
            max_payload_len: max_payload_len.min(LENGTH_MASK),
        }
    }

    /// Validate a wire prefix before reading the advertised payload.
    pub fn decode_header(&self, prefix: [u8; PREFIX_LEN]) -> Result<ViewportFrameHeader, Error> {
        let prefix = u32::from_be_bytes(prefix);
        let extended = prefix & EXTENDED != 0;
        let size = prefix & LENGTH_MASK;
        if size > self.max_payload_len {
            return Err(too_large(ErrorKind::InvalidData));
        }
        if size < SNAPSHOT_HEADER_LEN as u32 + u32::from(extended) {
            return Err(invalid("viewport payload is shorter than its header"));
        }
        Ok(ViewportFrameHeader {
            payload_len: frame_len(size, ErrorKind::InvalidData)? - PREFIX_LEN,
            extended,
        })
    }

    /// Decode one complete payload using its validated frame header.
    pub fn decode_payload(
        &self,
        header: ViewportFrameHeader,
        payload: &[u8],
    ) -> Result<Vt100Snapshot, Error> {
        if payload.len() != header.payload_len {
            return Err(truncated_frame());
        }
        decode_payload(payload, header.extended)
    }

    fn encoded_size(&self, snapshot: &Vt100Snapshot, extended: bool) -> Result<u32, Error> {
        let limit = self.max_payload_len;
        let mut size = SNAPSHOT_HEADER_LEN as u32 + u32::from(extended);
        if size > limit {
            return Err(too_large(ErrorKind::InvalidInput));
        }
        wire_count(snapshot.rows.len())?;
        for row in &snapshot.rows {
            wire_count(row.len())?;
            size = add_size(size, 2, limit)?;
            for run in row {
                let text_len = u32::from(wire_count(run.text.len())?);
                size = add_size(size, RUN_HEADER_LEN as u32 + text_len, limit)?;
            }
        }
        Ok(size)
    }
}

impl Encoder<Vt100Snapshot> for ViewportCodec {
    type Error = Error;

    fn encode(&mut self, snapshot: Vt100Snapshot, dst: &mut BytesMut) -> Result<(), Error> {
        let extended =
            !snapshot.cursor_visible || snapshot.rows.iter().flatten().any(|run| run.underline);
        let size = self.encoded_size(&snapshot, extended)?;
        let frame_len = frame_len(size, ErrorKind::InvalidInput)?;
        dst.reserve(frame_len);
        dst.put_u32(if extended { size | EXTENDED } else { size });
        dst.put_u16(snapshot.cursor_x);
        dst.put_u16(snapshot.cursor_y);
        // encoded_size checked every count before the destination was changed.
        dst.put_u16(snapshot.rows.len() as u16);
        if extended {
            dst.put_u8(if snapshot.cursor_visible {
                0
            } else {
                HIDDEN_CURSOR
            });
        }
        for row in snapshot.rows {
            dst.put_u16(row.len() as u16);
            for run in row {
                dst.extend_from_slice(&run.foreground);
                dst.extend_from_slice(&run.background);
                let flags = u8::from(run.bold)
                    | (u8::from(run.italic) << 1)
                    | (u8::from(run.underline) << 2);
                dst.put_u8(flags);
                dst.put_u16(run.text.len() as u16);
                dst.extend_from_slice(run.text.as_bytes());
            }
        }
        Ok(())
    }
}

impl Decoder for ViewportCodec {
    type Item = Vt100Snapshot;
    type Error = Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Error> {
        let Some(prefix) = src.first_chunk::<PREFIX_LEN>() else {
            return Ok(None);
        };
        let header = self.decode_header(*prefix)?;
        let end = PREFIX_LEN + header.payload_len;
        // Do not reserve based on the advertised length. Wait for actual bytes.
        let Some(payload) = src.get(PREFIX_LEN..end) else {
            return Ok(None);
        };
        let snapshot = self.decode_payload(header, payload)?;
        src.advance(end);
        Ok(Some(snapshot))
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Error> {
        match self.decode(src)? {
            None if !src.is_empty() => Err(truncated_frame()),
            result => Ok(result),
        }
    }
}

fn decode_payload(mut payload: &[u8], extended: bool) -> Result<Vt100Snapshot, Error> {
    let cursor_x = read_u16(&mut payload)?;
    let cursor_y = read_u16(&mut payload)?;
    let row_count = usize::from(read_u16(&mut payload)?);
    let mut cursor_visible = true;
    if extended {
        let [flags] = read_array(&mut payload)?;
        if flags & !HIDDEN_CURSOR != 0 {
            return Err(invalid("unknown viewport header flags"));
        }
        cursor_visible = flags & HIDDEN_CURSOR == 0;
    }
    let allowed_run_flags = BOLD | ITALIC | if extended { UNDERLINE } else { 0 };
    if row_count > payload.len() / 2 {
        return Err(invalid("viewport row count exceeds remaining payload"));
    }
    let mut rows = Vec::with_capacity(row_count);
    for _ in 0..row_count {
        let run_count = usize::from(read_u16(&mut payload)?);
        if run_count > payload.len() / RUN_HEADER_LEN {
            return Err(invalid("viewport run count exceeds remaining payload"));
        }
        let mut row = Vec::with_capacity(run_count);
        for _ in 0..run_count {
            let foreground = read_array(&mut payload)?;
            let background = read_array(&mut payload)?;
            let [flags] = read_array(&mut payload)?;
            if flags & !allowed_run_flags != 0 {
                return Err(invalid("unknown viewport run flags"));
            }
            let len = usize::from(read_u16(&mut payload)?);
            let (text, rest) = payload
                .split_at_checked(len)
                .ok_or_else(|| invalid("viewport text length exceeds remaining payload"))?;
            let text = std::str::from_utf8(text)
                .map_err(|_| invalid("viewport text is not UTF-8"))?
                .to_owned();
            payload = rest;
            row.push(StyledRun {
                foreground,
                background,
                bold: flags & BOLD != 0,
                italic: flags & ITALIC != 0,
                underline: flags & UNDERLINE != 0,
                text,
            });
        }
        rows.push(row);
    }
    if !payload.is_empty() {
        return Err(invalid("trailing bytes in viewport payload"));
    }
    Ok(Vt100Snapshot {
        cursor_x,
        cursor_y,
        cursor_visible,
        rows,
    })
}

fn read_u16(payload: &mut &[u8]) -> Result<u16, Error> {
    read_array(payload).map(u16::from_be_bytes)
}

fn read_array<const N: usize>(payload: &mut &[u8]) -> Result<[u8; N], Error> {
    let (bytes, rest) = payload
        .split_first_chunk::<N>()
        .ok_or_else(|| invalid("truncated viewport field"))?;
    *payload = rest;
    Ok(*bytes)
}

fn wire_count(len: usize) -> Result<u16, Error> {
    u16::try_from(len)
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "viewport field exceeds u16"))
}

fn add_size(size: u32, extra: u32, limit: u32) -> Result<u32, Error> {
    size.checked_add(extra)
        .filter(|&next| next <= limit)
        .ok_or_else(|| too_large(ErrorKind::InvalidInput))
}

fn frame_len(size: u32, kind: ErrorKind) -> Result<usize, Error> {
    usize::try_from(size)
        .ok()
        .and_then(|size| size.checked_add(PREFIX_LEN))
        .ok_or_else(|| too_large(kind))
}

fn too_large(kind: ErrorKind) -> Error {
    Error::new(kind, "viewport payload exceeds frame size limit")
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorKind::InvalidData, message)
}

fn truncated_frame() -> Error {
    Error::new(ErrorKind::UnexpectedEof, "truncated viewport frame")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_helpers_match_stream_decoder() {
        let mut codec = ViewportCodec::new(7);
        for (prefix, payload, visible) in [
            (6_u32, [0, 1, 0, 2, 0, 0].as_slice(), true),
            (EXTENDED | 7, &[0, 1, 0, 2, 0, 0, HIDDEN_CURSOR], false),
        ] {
            let header = codec.decode_header(prefix.to_be_bytes()).unwrap();
            assert_eq!(header.payload_len, payload.len());
            assert_eq!(header.extended, !visible);
            let mut frame = BytesMut::from(&prefix.to_be_bytes()[..]);
            frame.extend_from_slice(payload);
            let snapshot = codec.decode_payload(header, payload).unwrap();
            assert_eq!(snapshot.cursor_visible, visible);
            assert_eq!(codec.decode(&mut frame).unwrap(), Some(snapshot));
            let truncated = &payload[..payload.len() - 1];
            assert_eq!(
                codec.decode_payload(header, truncated).unwrap_err().kind(),
                ErrorKind::UnexpectedEof
            );
        }

        for prefix in [8_u32, 5, EXTENDED | 6] {
            let prefix = prefix.to_be_bytes();
            let error = codec.decode_header(prefix).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(
                codec
                    .decode(&mut BytesMut::from(&prefix[..]))
                    .unwrap_err()
                    .to_string(),
                error.to_string()
            );
        }
        for (prefix, payload) in [
            (EXTENDED | 7, [0, 0, 0, 0, 0, 0, 2]),
            (7, [0, 0, 0, 0, 0, 0, 0]),
        ] {
            let prefix = prefix.to_be_bytes();
            let error = codec
                .decode_payload(codec.decode_header(prefix).unwrap(), &payload)
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            let mut frame = BytesMut::from(&prefix[..]);
            frame.extend_from_slice(&payload);
            assert_eq!(
                codec.decode(&mut frame).unwrap_err().to_string(),
                error.to_string()
            );
        }
    }

    #[test]
    fn accepts_payload_at_limit_and_rejects_one_byte_over() {
        let snapshot = |text: &str| Vt100Snapshot {
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: true,
            rows: vec![vec![StyledRun {
                foreground: [255, 255, 255],
                background: [0, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                text: text.into(),
            }]],
        };
        let mut codec = ViewportCodec::new(18); // 6 header + 2 row + 9 run + 1 text
        let mut exact = BytesMut::new();
        codec.encode(snapshot("A"), &mut exact).unwrap();
        assert_eq!(&exact[..4], &[0, 0, 0, 18]);
        assert_eq!(codec.decode(&mut exact).unwrap(), Some(snapshot("A")));

        let error = codec.encode(snapshot("AB"), &mut exact).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert!(exact.is_empty());

        let mut oversized = BytesMut::new();
        ViewportCodec::default()
            .encode(snapshot("AB"), &mut oversized)
            .unwrap();
        assert_eq!(&oversized[..4], &[0, 0, 0, 19]);
        let error = codec.decode(&mut oversized).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            "viewport payload exceeds frame size limit"
        );
    }
}
