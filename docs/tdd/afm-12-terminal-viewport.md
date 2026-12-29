# AFM-12 — VT100 viewport snapshots

Create one `state_engine::TerminalViewport` per ticket. Feed actual PTY bytes with `feed`; incomplete UTF-8 and control sequences can span reads. `resize` updates the parser dimensions. Generation is on demand via `snapshot`, so parsing output does not itself allocate a binary frame. The grid is capped at 16,384 cells and stores no scrollback.

Snapshots merge neighboring cells with matching RGB colors, text attributes,
and hyperlinks, up to the wire limit for a single run. Indexed colors use a
fixed ANSI/256 palette, and inverse swaps foreground and background. Styled
blanks retain the layout. Wide characters and their combining marks travel
together as UTF-8 text. The cursor uses zero-based coordinates and stays
within the last displayed column during pending wrap. Its visibility is explicit.

The AFM-4 binary codec retains exactly the original wire bytes for a visible cursor with no underline. The high bit of the length word opts into an extra header flags byte for hidden cursor and enables the underline run bit. The length is the low 31 bits; legacy and extended frames can be mixed on one stream with the updated decoder. Older decoders do not support the extension.

## Soft wraps and OSC-8 links

`vt100 0.18.1` exposes soft wraps via `Screen::row_wrapped` and OSC-8 via
`Callbacks::unhandled_osc`. The state engine uses the parser's post-write
cursor and wide-cell markers to locate each glyph, including repeated glyphs
and glyphs widened by an emoji variation selector. Link tags follow the
effective scroll margins, cell and line insertion and deletion, and the blank rows
restored above the primary screen when the viewport grows. When a resize
clips a token or removes its wrap, only the affected token fragments require
a redraw. Character edits and row shifts apply the same rule to both sides
of a broken wrap, including when a printable space or an erasure splits the
continuation row. When printable output or a repeat-character command scrolls
away the start of a wrapped URL, the visible continuation is also suppressed.
A partial redraw leaves a token nonclickable while any of its cells still
carry a rejection marker or a failed explicit OSC-8 target.
Existing explicit OSC-8 targets remain usable where their cells survive.

OSC-8 accepts BEL and ST terminators and preserves semicolons in targets.
Explicit spans with malformed or oversized targets carry a rejection marker.
This includes OSC sequences that reach the parser's 16-parameter limit.
The marker suppresses plain URL detection on the label. Snapshot construction
applies the frame budget before it copies URI strings. Targets that exceed
the remaining budget get a rejection marker, preserving visible text and the
viewport connection. The UI validates all remaining destinations as HTTP(S)
and shares a destination across the styled fragments of each detected link.

Extended header bit 1 adds a row-wrap bitset after the last row. Bit 2
enables run flag bit 3, which adds a length-prefixed UTF-8 URI after the
run text. Frames without wrap or link metadata retain their original bytes,
including hidden-cursor and underline frames.

A subscriber opts in by prefixing its ticket ID with byte `0x01`. The daemon
echoes that byte before sending frames. On this connection, an absent wrap
bit means the daemon found no soft wraps. Legacy subscriptions receive the
original frame format, and the UI falls back to the original handshake and
text-based wrap detection with older daemons.

```sh
cargo test -p state-engine --locked --test terminal_viewport -- --nocapture
cargo test -p core-protocol --locked --test viewport_codec
```

The first command demonstrates a 120-column build-style row compressing to six spans and a hidden cursor at `(8, 1)`, then exercises Unicode, alternate screen and resize. The second covers byte-for-byte AFM-4 frames, extended frames, partial reads, and malformed input.
