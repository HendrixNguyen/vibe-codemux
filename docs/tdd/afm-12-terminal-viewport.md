# AFM-12 — VT100 viewport snapshots

Create one `state_engine::TerminalViewport` per ticket. Feed actual PTY bytes with `feed`; incomplete UTF-8 and control sequences can span reads. `resize` updates the parser dimensions. Generation is on demand via `snapshot`, so parsing output does not itself allocate a binary frame. The grid is capped at 16,384 cells and stores no scrollback.

Snapshots merge neighboring cells with the same resolved RGB, bold, italic and underline, splitting only if a run would exceed its wire byte limit. Default colors match the prototype terminal, indexed colors use a fixed ANSI/256 palette, and inverse swaps foreground/background. Styled blank cells retain the layout. Wide continuation cells are not emitted separately; the wide character and any combining marks travel together as UTF-8 text. Coordinates are zero-based, with the cursor clamped to the last displayed column during pending wrap; visibility is explicit.

The AFM-4 binary codec retains exactly the original wire bytes for a visible cursor with no underline. The high bit of the length word opts into an extra header flags byte for hidden cursor and enables the underline run bit. The length is the low 31 bits; legacy and extended frames can be mixed on one stream with the updated decoder. Older decoders do not support the extension.

```sh
cargo test -p state-engine --locked --test terminal_viewport -- --nocapture
cargo test -p core-protocol --locked --test viewport_codec
```

The first command demonstrates a 120-column build-style row compressing to six spans and a hidden cursor at `(8, 1)`, then exercises Unicode, alternate screen and resize. The second covers byte-for-byte AFM-4 frames, extended frames, partial reads, and malformed input.
