# AFM-37 Phase 1 MVP acceptance

## Test architecture

```mermaid
flowchart LR
    A["Tier 1 · App VirtualDom"] <--> B["In-process daemon · control and viewport IPC"]
    B <--> C["Native PTYs · three linked Git worktrees"]
    D["Tier 2 · fleet-ui native window"] <--> E["Detached fleet-daemon"]
    E <--> F["Native PTYs · three linked Git worktrees"]
```

Tier 1 runs in both the workspace and headless UI suites. Each live case re-executes in a test process with its own `HOME` or `USERPROFILE`, where the `App` and daemon run together. The fixture strips inherited `GIT_*` settings and commits the harness configuration before creating tickets. It admits tickets sequentially and keeps all three PTYs active together. Workers run under `/bin/sh` on Linux and `powershell.exe` under ConPTY on Windows.

Tier 2 is desktop-only and ignored by default. It starts the real detached daemon in a disposable state directory and launches and closes `fleet-ui` twice. Each launch must show a native window owned by its process. A new IPC subscriber checks that the daemon still reports the same three live tickets and worktrees after each close. The test reaps its UI children and waits for the daemon to release its lifecycle lock after `--stop`.

## AFM-36 drawer footer

The inspection drawer binds the footer to the inspected ticket and daemon connection. An enabled and newly admitted action exits PTY passthrough synchronously and returns focus to the workspace. The input worker continues submitting its queued bytes in FIFO order and suppresses delayed alerts from the exited session. A disabled, disconnected, or duplicate click leaves the current input mode in place.

While a prompt is pending, the live daemon rejects raw PTY input with `InvalidRequest`. TC-37-12 verifies that the rejection appears in the drawer during passthrough, and that Approve exits immediately, clears the alert, and delivers exactly `y` to the worker. Pending-prompt raw input is tracked in backlog ticket AFM-107. TC-37-04 and TC-37-06 exercise the production UI router and dispatcher against withheld IPC replies to verify FIFO draining of queued bytes. TC-37-04 also verifies suppression of a delayed `Busy` alert.

## Acceptance matrix

| ID | Test file | Evidence |
| --- | --- | --- |
| TC-37-01 | `drawer_footer.rs` | Approve, Reject, and Abort invoke the trigger synchronously before the command reply. |
| TC-37-02 | `drawer_footer.rs` | Disabled lanes, disconnected and mismatched tickets, and pending clicks skip the trigger. |
| TC-37-03 | `modal_router.rs` | The exit callback preserves Normal and ModalOpen. Exiting passthrough restores focus and clears the input alert. |
| TC-37-04 | `modal_router.rs` | Abort exits while a PTY reply is withheld. Queued bytes drain and a delayed Busy alert stays suppressed. |
| TC-37-05 | `shell.rs` | The App mounts the footer for the inspected ticket. Disabled Approve retains passthrough and enabled Abort exits and dispatches. |
| TC-37-06 | `shell.rs` | Approve exits immediately, dispatches the prompt ID, and drains `abc` in order. |
| TC-37-07 | `mvp_e2e.rs` | Three isolated Git worktrees, two Working tickets, a passive Needs You prompt, and three live PTY viewports. |
| TC-37-08 | `mvp_e2e.rs` | A fresh App recovers all three ticket IDs, exact lanes, worktree paths, and live viewports from the same daemon. |
| TC-37-09 | `mvp_e2e.rs` | A 120-line terminal burst converges to the final marker, delivers the exact input bytes, and keeps key dispatch under 100 ms. Median headless render time fits the 16.67 ms budget over 16 marker-gated updates. The test reports p95. |
| TC-37-10 | `mvp_e2e.rs` | The real footer approves a passive prompt, delivers `y`, and observes Working, a zero exit code, and release of the active slot. |
| TC-37-11 | `mvp_e2e.rs` | Reject shows the unsupported-action alert and re-enables the controls without retrying. Abort then terminates the worker and decrements the active count. |
| TC-37-12 | `mvp_e2e.rs` | Disabled Approve preserves passthrough on a Working ticket. Abort exits immediately, reaps that worker, and releases its active slot. The live prompt rejects raw input with an inline alert. Approve exits immediately, clears the alert, delivers `y`, and returns the ticket to Working. |
| TC-37-13 | `mvp_e2e.rs` | A real daemon keeps three worktrees live through two native UI launches and releases its lock on stop. |
| TC-37-14 | `mvp_e2e.rs` | Dropping the process guard kills and reaps a live child. A failed daemon stop preserves its diagnostic and reports whether the lifecycle lock was released within the deadline. This case runs in headless builds. |

The burst test measures the cost of a headless `VirtualDom` render/flush over 16 marker-gated updates against the daemon's `16_666_667ns` viewport spacing. The samples leave native compositor cadence and intermediate viewport-frame coalescing unmeasured.

## Timeouts

| Operation | Linux | Windows |
| --- | --- | --- |
| Live prompt, viewport, fixture output, and in-process shutdown | 10 s | 20 s |
| Ticket admission or worktree replay | 15 s | 30 s |
| Native window readiness per launch | 45 s | 45 s |
| Detached daemon lifecycle lock release | 10 s | 15 s |

## Linux checklist

- [ ] Run the workspace build and tests and the headless suite.
- [ ] Run Tier 2 on a dedicated Xvfb display with GTK3, WebKitGTK 4.1, Xvfb, `xwininfo`, and `xprop` installed. Confirm both window launches and daemon shutdown.
- [ ] Verify formatting, Clippy, the compiled CSS, and the UI test-source boundary.

```bash
export FLEET_UI_NO_AUTOSTART=1
cargo test -p ui-app --no-default-features --locked --offline --lib --tests
cargo build --workspace --locked --offline && cargo test --workspace --locked --offline
GDK_BACKEND=x11 xvfb-run --auto-servernum --server-args="-screen 0 1920x1080x24" \
  cargo test -p ui-app --locked --offline --test mvp_e2e -- --ignored --nocapture
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
(cd crates/ui-app && npm run build:css && git diff --exit-code -- assets/fleet.css)
grep -rn '#\[cfg(test)\]' crates/ui-app/src/
```

The source check should return `crates/ui-app/src/ipc.rs:218:#[cfg(test)]`.

## Windows PowerShell checklist

- [ ] Run on a native Windows desktop with PowerShell, ConPTY, WebView2, and a disposable checkout on local NTFS.
- [ ] Run the workspace and headless tests. Verify the live prompts, worktree replay, and exact PTY bytes.
- [ ] Run Tier 2 in the desktop session and confirm that both windows appear and the daemon releases its lifecycle lock.

```powershell
$env:FLEET_UI_NO_AUTOSTART = "1"
cargo test -p ui-app --no-default-features --locked --offline --lib --tests
cargo build --workspace --locked --offline
cargo test --workspace --locked --offline
cargo test -p ui-app --locked --offline --test mvp_e2e -- --ignored --nocapture
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
```

CI builds the workspace, runs the workspace and headless tests, then runs the ignored smoke test as `cargo test -p ui-app --locked --test mvp_e2e -- --ignored --nocapture`. The Linux matrix job wraps that command in Xvfb, and the Windows job uses the runner's desktop session.

## Release gate

Create `v0.1.0-mvp` on `main` only after this PR is merged and the user signs off.
