# AFM-114 ephemeral auth terminal

Open **Harness Setup** for the selected project to refresh readiness and sign in. **New ticket** also offers **Sign in** for an eligible harness with unknown or signed-out readiness. The sign-in overlay keeps the ticket form mounted, including its title and prompt. After login exits, the overlay shows the exit status and the updated readiness.

| Harness | Interactive login |
| --- | --- |
| Codex | `codex login` |
| Claude Code | `claude auth login` |
| Gemini CLI | `agy login --no-browser` |
| OpenCode | `opencode auth login` |
| Kilo Code | `kilo auth login` |

The daemon checks that the configured executable matches the allowlisted vendor name and resolves from an absolute PATH directory outside the checkout. It also checks the canonical directory and executable target so a symlink into the checkout cannot make a binary eligible. Login and readiness probes share a helper PATH filtered to absolute directories outside the checkout, including their canonical targets. Windows accepts `.exe`, `.cmd`, and `.bat`, sets `COMSPEC` to the verified OS-reported System32 `cmd.exe`, and uses it for batch shims. Readiness probes run from the vendor executable's directory with noninteractive settings and a shared deadline. Gemini CLI readiness comes from `agy login --status`.

## Session lifecycle

The daemon hosts one login PTY at a time. It creates an empty, session-owned working directory only after validating that the canonical system temporary root is outside the checkout. Unix creates it with mode `0700`. The daemon removes the inherited `FLEET_TICKET_ID` from the child environment. No ticket, worktree, branch, or hook is created. The `auth:<seq>` stream uses the existing viewport protocol and `VIEWPORT_LINKS_CAPABILITY`. Terminal output and input stay in memory. Readiness probes publish only readiness and eligibility.

Hold **Ctrl** while clicking a sign-in link. Paste a code in the terminal using the configured paste shortcut or the context menu. While the session is running, **Esc** goes to the CLI. **Ctrl+\** or **Close** stops the session. After exit, **Esc** or **Close** dismisses the overlay.

After a fatal input delivery error, the next key or paste in a running session starts a fresh input worker. Unconfirmed bytes from the failed worker are discarded.

Stop and daemon shutdown tear down the PTY. On Unix the supervisor signals the process group with TERM and escalates to KILL after a grace period. The group leader stays unreaped until the final signal so the group ID cannot be reused. On Windows the supervisor creates the ConPTY child suspended, assigns it to a Job Object configured with `KILL_ON_JOB_CLOSE`, then resumes the initial thread. This contains descendants created by the shim as soon as it starts. On teardown the daemon gives existing viewport subscribers a bounded window to receive the final snapshot. It then retires the stream and removes the working directory before acknowledging a successful stop. If the daemon reports a cleanup failure, the matching overlay shows an alert even if it already shows the exit status.

Login startup reserves the auth slot while executable validation and PTY launch run on a blocking worker. Additional starts and project switches return `Busy` during startup and the running session. They also respect ticket removal in progress. If the caller disconnects before startup commits or the daemon shuts down during startup, the daemon joins the launch and tears down any PTY and viewport it created, including the temporary directory. Only a committed start consumes an `auth:<seq>` ID.

On exit the daemon automatically probes the session's harness and broadcasts a new project revision. If a project operation, admission, or removal is already pending, the reprobe starts after that operation finishes. Late subscribers replay a session only while it is running. The UI shows an ended state when the daemon disconnects and resumes a running session when it receives the corresponding replay. Dismissing an exited overlay also dismisses a delayed start reply for that session.

## Verification

| Test IDs | Coverage |
| --- | --- |
| TC-114-01 | Exact v1 JSON tags and legacy harness metadata |
| TC-114-02 | Probe classification, login allowlist, and eligibility |
| TC-114-03–10 | Native daemon IPC, executable refusals, viewport, cleanup, refresh, concurrency, process trees, and replay |
| TC-114-11–14 | Stacked modals, sign-in controls, draft preservation, terminal interaction, recovery, and hotkey isolation |

```sh
cargo test -p core-protocol --locked --offline --test control_json
cargo test -p daemon --locked --offline auth_probe
cargo test -p daemon --locked --offline --test auth_terminal
cargo test -p ui-app --no-default-features --locked --offline --test auth_terminal
```

TC-114-08 requires Unix. TC-114-09 requires native Windows ConPTY. The native Linux DOM paste bridge fixture can also run under Xvfb using the desktop feature.


The QA regressions cover AFM-111 preflight, worker teardown, and cleanup reservations, including a readiness refresh deferred across all three. They also cover TERM-resistant descendants, Windows shim and descendant lifetimes, shell metacharacters in batch paths, and final output from an immediately exiting command. Initial, explicit, and post-login readiness probes exercise trusted helper lookup on Unix and Windows. Dispatcher tests hold auth startup open to check IPC responsiveness, slot reservation, and cleanup after disconnect or shutdown. UI coverage checks both cleanup failure event orders, delayed replies for dismissed or replaced overlays, fresh input after a fatal delivery error, and adoption of another client's session after dismissal. The mounted auth canvas test sends CRLF text through the production DOM paste callback and verifies the exact session ID and normalized bytes on control IPC. The native fixture separately checks DOM paste on `#auth-terminal-canvas`.
