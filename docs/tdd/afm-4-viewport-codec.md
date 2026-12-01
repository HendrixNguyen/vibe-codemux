# AFM-4: VT100 viewport codec TDD evidence

Source: [AFM-4 and its implementation plan](https://www.notion.so/42678aa535978148843af5d8226aa666). The local Research & Technical Specifications export describes the terminal viewport stream and its fields, but does not prescribe a byte layout. AFM-4 defines the layout below; no existing daemon or UI transport is changed.

## Wire contract

All integers are big-endian. The `u32` prefix counts payload bytes, excluding itself. The inclusive default limit is 1 MiB. The payload starts with `u16` cursor column and row (zero-based), then a `u16` row count. Each row starts with a `u16` run count. Per run: three foreground RGB bytes, three background RGB bytes, one flags byte (bit 0 bold, bit 1 italic), a `u16` UTF-8 byte count, and text. Rows and runs retain their order. Unknown flags, invalid UTF-8, inconsistent lengths, and trailing payload bytes are errors. EOF with a partial frame is truncation; malformed frames are not resynchronized.

The [golden fixture](../../crates/core-protocol/tests/viewport_codec.rs) has a 31-byte payload, cursor `(7, 2)` and one row: `A` (bold) and `🙂` (italic) with distinct RGB colors.

## Checkpoints and guarantees

- **RED `dc449e4`:** `cargo test -p core-protocol --test viewport_codec --locked` exited 101, `E0432: unresolved imports` for `StyledRun`, `ViewportCodec`, and `Vt100Snapshot`. Existing ticket and control suites passed separately (12 tests).
- **GREEN `b6d68fb`:** the same command reported `8 passed; 0 failed`. The full `core-protocol` suite also passed.
- **Post-GREEN `8322a66`:** `cargo test -p core-protocol --locked accepts_payload_at_limit_and_rejects_one_byte_over` reported `1 passed; 0 failed`; the full crate suite reported 21 passing tests. This was additional coverage, not RED evidence.

| User journey | Tests | Evidence |
| --- | --- | --- |
| A terminal producer can write an independently specified snapshot wire format. | Golden encode, golden decode, async writer | Exact bytes in both directions; the async writer also emits those bytes. |
| A stream consumer sees each snapshot exactly once and in order. | Every golden-frame split, generated sequences with arbitrary chunk partitions, async EOF/truncation | Only completed frames are emitted, wire boundaries survive combined or partial reads, and EOF distinguishes clean and truncated streams. |
| Bad input causes an error without panicking. | Targeted malformed frames and arbitrary input property test | Invalid prefixes, counts, flags, lengths, text, and trailing bytes are rejected; random inputs exercise framing and bounded payload decoding. |
| The configured maximum is inclusive. | Post-GREEN unit test | An 18-byte payload round-trips at an 18-byte limit; a valid 19-byte payload is rejected by both directions. |

## Verification and limits

Local Linux: workspace format, Clippy (`-D warnings`), locked build, and locked tests passed. Coverage was measured with `RUSTFLAGS=-Cinstrument-coverage cargo test -p core-protocol --locked --lib --test viewport_codec --message-format=json`, followed by `llvm-profdata merge` and `llvm-cov report` for `viewport.rs`: **175/179 lines (97.77%)**, 318/339 regions (93.81%). Branch coverage was not measured. Limits such as deliberately configuring an encoder cap smaller than the fixed header and all platform-width overflow paths were not exhaustively exercised. Async integration is in-memory; daemon IPC and rendering are out of scope. Windows/Linux GitHub CI results are tracked on the PR.
