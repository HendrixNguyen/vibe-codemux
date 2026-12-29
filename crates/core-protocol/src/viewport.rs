use bytes::{Buf, BufMut, BytesMut};
use std::io::{Error, ErrorKind};
use tokio_util::codec::{Decoder, Encoder};

const PREFIX_LEN: usize = 4;
const SNAPSHOT_HEADER_LEN: usize = 6;
const RUN_HEADER_LEN: usize = 9;
const BOLD: u8 = 1;
const ITALIC: u8 = 2;
const UNDERLINE: u8 = 4;
const HAS_HYPERLINK: u8 = 8;
const EXTENDED: u32 = 1 << 31;
const LENGTH_MASK: u32 = EXTENDED - 1;
const HIDDEN_CURSOR: u8 = 1;
const HAS_ROW_WRAPS: u8 = 2;
const HAS_HYPERLINKS: u8 = 4;
const ALLOWED_HEADER_FLAGS: u8 = HIDDEN_CURSOR | HAS_ROW_WRAPS | HAS_HYPERLINKS;

/// Prefix the ticket ID with this byte to opt into link metadata. The server
/// echoes it before any frames on the upgraded subscription.
pub const VIEWPORT_LINKS_CAPABILITY: u8 = 1;

pub const MAX_TERMINAL_URL_BYTES: usize = 4096;
/// An explicit OSC-8 span with no launchable destination.
pub const REJECTED_HYPERLINK: &str = ":";

/// One contiguous run of UTF-8 terminal text with a shared style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledRun {
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub text: String,
    pub hyperlink: Option<String>,
}

/// A viewport in row order, with a zero-based cursor (column, row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vt100Snapshot {
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_visible: bool,
    pub rows: Vec<Vec<StyledRun>>,
    /// Sorted, unique soft-wrap indices. The link-capable subscriber treats
    /// an absent wire bitset as an authoritative empty list.
    pub wrapped_rows: Option<Vec<u16>>,
}

impl Vt100Snapshot {
    pub fn is_row_wrapped(&self, row: usize) -> bool {
        self.wrapped_rows.as_ref().is_some_and(|rows| {
            u16::try_from(row).is_ok_and(|row| rows.binary_search(&row).is_ok())
        })
    }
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
/// have a flags byte (bit 0: cursor hidden, bit 1: row wraps, bit 2: hyperlinks).
/// Original frames have a visible cursor. Each row begins with a `u16` run count. Runs contain foreground
/// RGB, background RGB, flags (bit 0 bold, bit 1 italic, extended bit 2
/// underline, bit 3 hyperlink when enabled), a `u16` UTF-8 byte count, and text.
/// A linked run then has a nonzero `u16` byte count and UTF-8 URI. If enabled,
/// row wraps follow the runs as a bitset, least significant bit first in each byte.
/// Frames without wrap or hyperlink metadata retain their original encoding.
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

/// Space left for URI bytes after reserving a rejection marker for each span.
pub struct ViewportHyperlinkBudget(usize);

impl ViewportHyperlinkBudget {
    /// Select a target in wire order, or retain the reserved rejection marker.
    pub fn fit<'a>(&mut self, target: &'a str) -> &'a str {
        let extra = target.len().saturating_sub(REJECTED_HYPERLINK.len());
        if !target.is_empty() && extra <= self.0 && u16::try_from(target.len()).is_ok() {
            self.0 -= extra;
            target
        } else {
            REJECTED_HYPERLINK
        }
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

    /// Reserve frame space for visible text and one marker per explicit link.
    /// Callers may use a marker in place of each URI to avoid allocating it.
    pub fn hyperlink_budget(
        &self,
        snapshot: &Vt100Snapshot,
    ) -> Result<ViewportHyperlinkBudget, Error> {
        if !snapshot
            .rows
            .iter()
            .flatten()
            .any(|run| run.hyperlink.is_some())
        {
            return Ok(ViewportHyperlinkBudget(0));
        }
        let base = self.encoded_size(snapshot, true, |_| REJECTED_HYPERLINK.len())?;
        Ok(ViewportHyperlinkBudget(
            (self.max_payload_len - base) as usize,
        ))
    }

    fn encoded_size(
        &self,
        snapshot: &Vt100Snapshot,
        extended: bool,
        uri_size: impl Fn(&str) -> usize,
    ) -> Result<u32, Error> {
        let limit = self.max_payload_len;
        let mut size = SNAPSHOT_HEADER_LEN as u32 + u32::from(extended);
        if size > limit {
            return Err(too_large(ErrorKind::InvalidInput));
        }
        let row_count = wire_count(snapshot.rows.len())?;
        if let Some(wrapped) = snapshot
            .wrapped_rows
            .as_ref()
            .filter(|rows| !rows.is_empty())
        {
            if wrapped.last().is_some_and(|&last| last >= row_count)
                || wrapped.windows(2).any(|pair| pair[0] >= pair[1])
            {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "invalid viewport wrapped rows",
                ));
            }
            size = add_size(size, u32::from(row_count.div_ceil(8)), limit)?;
        }
        for row in &snapshot.rows {
            wire_count(row.len())?;
            size = add_size(size, 2, limit)?;
            for run in row {
                let text_len = u32::from(wire_count(run.text.len())?);
                size = add_size(size, RUN_HEADER_LEN as u32 + text_len, limit)?;
                if let Some(uri) = &run.hyperlink {
                    if uri.is_empty() {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "empty viewport hyperlink",
                        ));
                    }
                    size = add_size(size, 2 + u32::from(wire_count(uri_size(uri))?), limit)?;
                }
            }
        }
        Ok(size)
    }
}

impl Encoder<Vt100Snapshot> for ViewportCodec {
    type Error = Error;

    fn encode(&mut self, snapshot: Vt100Snapshot, dst: &mut BytesMut) -> Result<(), Error> {
        let row_count = snapshot.rows.len();
        let mut header_flags = u8::from(!snapshot.cursor_visible) * HIDDEN_CURSOR;
        header_flags |= match &snapshot.wrapped_rows {
            Some(wrapped) if !wrapped.is_empty() => HAS_ROW_WRAPS,
            _ => 0,
        };
        if snapshot
            .rows
            .iter()
            .flatten()
            .any(|run| run.hyperlink.is_some())
        {
            header_flags |= HAS_HYPERLINKS;
        }
        let extended = header_flags != 0 || snapshot.rows.iter().flatten().any(|run| run.underline);
        let size = self.encoded_size(&snapshot, extended, str::len)?;
        let frame_len = frame_len(size, ErrorKind::InvalidInput)?;
        dst.reserve(frame_len);
        dst.put_u32(if extended { size | EXTENDED } else { size });
        dst.put_u16(snapshot.cursor_x);
        dst.put_u16(snapshot.cursor_y);
        // encoded_size checked every count before the destination was changed.
        dst.put_u16(row_count as u16);
        if extended {
            dst.put_u8(header_flags);
        }
        for row in snapshot.rows {
            dst.put_u16(row.len() as u16);
            for run in row {
                dst.extend_from_slice(&run.foreground);
                dst.extend_from_slice(&run.background);
                let flags = u8::from(run.bold)
                    | (u8::from(run.italic) << 1)
                    | (u8::from(run.underline) << 2)
                    | (u8::from(run.hyperlink.is_some()) << 3);
                dst.put_u8(flags);
                dst.put_u16(run.text.len() as u16);
                dst.extend_from_slice(run.text.as_bytes());
                if let Some(uri) = run.hyperlink {
                    dst.put_u16(uri.len() as u16);
                    dst.extend_from_slice(uri.as_bytes());
                }
            }
        }
        if let Some(wrapped) = snapshot.wrapped_rows.filter(|rows| !rows.is_empty()) {
            let start = dst.len();
            dst.resize(start + row_count.div_ceil(8), 0);
            for row in wrapped.into_iter().map(usize::from) {
                dst[start + row / 8] |= 1 << (row % 8);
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
    let header_flags = if extended {
        let [flags] = read_array(&mut payload)?;
        if flags & !ALLOWED_HEADER_FLAGS != 0 {
            return Err(invalid("unknown viewport header flags"));
        }
        flags
    } else {
        0
    };
    let has_hyperlinks = header_flags & HAS_HYPERLINKS != 0;
    let allowed_run_flags = BOLD
        | ITALIC
        | if extended { UNDERLINE } else { 0 }
        | if has_hyperlinks { HAS_HYPERLINK } else { 0 };
    if row_count > payload.len() / 2 {
        return Err(invalid("viewport row count exceeds remaining payload"));
    }
    let mut rows = Vec::with_capacity(row_count);
    let mut saw_hyperlink = false;
    for _ in 0..row_count {
        rows.push(decode_row_runs(
            &mut payload,
            allowed_run_flags,
            &mut saw_hyperlink,
        )?);
    }
    if has_hyperlinks && !saw_hyperlink {
        return Err(invalid("viewport hyperlink flag without hyperlinks"));
    }
    let wrapped_rows = if header_flags & HAS_ROW_WRAPS != 0 {
        Some(decode_wrapped_rows(&mut payload, row_count)?)
    } else {
        None
    };
    if !payload.is_empty() {
        return Err(invalid("trailing bytes in viewport payload"));
    }
    Ok(Vt100Snapshot {
        cursor_x,
        cursor_y,
        cursor_visible: header_flags & HIDDEN_CURSOR == 0,
        rows,
        wrapped_rows,
    })
}

fn decode_row_runs(
    payload: &mut &[u8],
    allowed_run_flags: u8,
    saw_hyperlink: &mut bool,
) -> Result<Vec<StyledRun>, Error> {
    let run_count = usize::from(read_u16(payload)?);
    if run_count > payload.len() / RUN_HEADER_LEN {
        return Err(invalid("viewport run count exceeds remaining payload"));
    }
    let mut row = Vec::with_capacity(run_count);
    for _ in 0..run_count {
        let foreground = read_array(payload)?;
        let background = read_array(payload)?;
        let [flags] = read_array(payload)?;
        if flags & !allowed_run_flags != 0 {
            return Err(invalid("unknown viewport run flags"));
        }
        let text = read_text(payload)?;
        let hyperlink = if flags & HAS_HYPERLINK != 0 {
            let uri = read_text(payload)?;
            if uri.is_empty() {
                return Err(invalid("empty viewport hyperlink"));
            }
            *saw_hyperlink = true;
            Some(uri)
        } else {
            None
        };
        row.push(StyledRun {
            foreground,
            background,
            bold: flags & BOLD != 0,
            italic: flags & ITALIC != 0,
            underline: flags & UNDERLINE != 0,
            text,
            hyperlink,
        });
    }
    Ok(row)
}

fn decode_wrapped_rows(payload: &mut &[u8], row_count: usize) -> Result<Vec<u16>, Error> {
    let bits = read_bytes(payload, row_count.div_ceil(8))?;
    let wrapped: Vec<_> = (0..bits.len() * 8)
        .filter(|&row| bits[row / 8] & (1 << (row % 8)) != 0)
        .collect();
    if wrapped.last().is_none_or(|&last| last >= row_count) {
        return Err(invalid("invalid viewport row wrap bitset"));
    }
    Ok(wrapped.into_iter().map(|row| row as u16).collect())
}

fn read_text(payload: &mut &[u8]) -> Result<String, Error> {
    let len = usize::from(read_u16(payload)?);
    std::str::from_utf8(read_bytes(payload, len)?)
        .map(str::to_owned)
        .map_err(|_| invalid("viewport text is not UTF-8"))
}

fn read_bytes<'a>(payload: &mut &'a [u8], len: usize) -> Result<&'a [u8], Error> {
    let (bytes, rest) = payload
        .split_at_checked(len)
        .ok_or_else(|| invalid("viewport field length exceeds remaining payload"))?;
    *payload = rest;
    Ok(bytes)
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
            (EXTENDED | 7, [0, 0, 0, 0, 0, 0, 16]),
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
            wrapped_rows: None,
            rows: vec![vec![StyledRun {
                foreground: [255, 255, 255],
                background: [0, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                text: text.into(),
                hyperlink: None,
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
