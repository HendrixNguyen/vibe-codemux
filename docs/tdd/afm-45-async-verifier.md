# AFM-45 · TDD Evidence Log (`afm-45/async-verifier`)

- **Base Commit:** `d4213be` (`feat(state-engine,daemon): InReview transition and diff snapshot`)
- **Decisions:** D1–D11 (10 MiB total cap per `verification.log` across all attempts, run verifier even when snapshot is dirty then gate blocks `ReadyToMerge`, OS-aware `valid_verify_cmd` on Windows).

## Red -> Green Summary

1. **Step 0 (Test Scaffolding):** Extracted `TestSession` and helpers into `crates/daemon/tests/support/session_fixture.rs` and verified `in_review_snapshot` passed (`7 passed; 0 failed`).
2. **Step R1 (Config & Log Writer Red):** Added `tc_45_01`–`02` (`core-protocol`), `tc_45_03` (`lanes`), and `tc_45_15`, `16`, `19`, `24` (`artifact_writer`) against skeleton `todo!()` / `#[serde(skip)]` stubs; all failed at runtime for the expected reasons.
3. **Steps R2–R3 (Verifier Runner & Gate Red):** Added `tc_45_04`–`14`, `17`, `18`, `20`–`23`, `25`–`27`, `29`–`32` in `crates/daemon/src/verifier/tests.rs` against `todo!()` stubs; all 23 unit tests failed on `todo!()`.
4. **Step R4 (E2E & Compatibility Red):** Added `crates/daemon/tests/async_verifier.rs` (`tc_45_28`, `33`–`43`) and updated `tc_39_02` / `tc_39_04` for OS shell quoting; 11 new E2E tests failed for missing async verification, missing `verification.log`, missing drift detection, and missing `verify_timeout_secs` field.
5. **Steps G1–G6 & F1 (Green & Refactor):**
   - Implemented `ProjectConfig::verify_timeout_secs` (default `300`), `VerificationLog` with 10 MiB cap + `O_NOFOLLOW` / `FILE_FLAG_OPEN_REPARSE_POINT` symlink/reparse guards, shared containment exports (`auth_probe::contain_suspended`, `pty::stop_job`, `pty::JOB_DRAIN_DEADLINE`, `pty::GROUP_STOP_GRACE`), `verifier::run` / `TailBuffer` / `gate`, and `Lanes` / `TicketSession` async verification + cancellation wiring.
   - Refactored `SnapshotSource` in `lanes.rs` to eliminate duplicate snapshot capture and fixed `inspect()` to rely on `SnapshotSource` + `ManagedHookFilter` for cleanliness so the live-PTY `Stop` path works with `.codex/hooks.json` present.

## Local Verification (Linux)

- `cargo fmt --all --check`: not available in this toolchain (`error: no such command: fmt`).
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: not available in this toolchain (`error: no such command: clippy`).
- `cargo build --workspace --locked`: passed (`exit 0`, 0 warnings).
- `cargo test --workspace --locked`: all unit and integration tests passed across all workspace crates; `core-protocol` doc-tests failed (`exit 127`) because `rustdoc` could not load `libLLVM.so.22.1-rust-1.95.0-stable`.
- `cargo test --workspace --locked --lib --bins --tests`: passed (`exit 0`).
- Targeted AFM-45 suites:
  - `cargo test -p core-protocol --locked --lib project_config`: `7 passed; 0 failed`
  - `cargo test -p daemon --locked --lib artifact_writer::tests::tc_45`: `4 passed; 0 failed`
  - `cargo test -p daemon --locked --lib verifier::tests`: `23 passed; 0 failed; 1 ignored`
  - `cargo test -p daemon --locked --lib ticket_session::lanes::tests::tc_45`: `1 passed; 0 failed`
  - `cargo test -p daemon --locked --lib session_dispatch::tests::tc_39_02`: passed
  - `cargo test -p daemon --locked --lib auth_probe::tests`: passed
  - `cargo test -p daemon --locked --test async_verifier`: `12 passed; 0 failed; 2 ignored`
  - `cargo test -p daemon --locked --test in_review_snapshot`: `7 passed; 0 failed; 2 ignored`
  - `cargo test -p daemon --locked --test lifecycle_commands tc_39_04`: passed

## Windows Verification

- Native Windows (`windows-latest` CI / local Windows VM) has not been executed in this Linux session and remains required before merge per `AGENTS.md`.
