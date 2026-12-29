# Fleet UI

Run the native Dioxus application from the repository root.

```sh
cargo run --locked -p ui-app --bin fleet-ui
```

On Ubuntu, install the development packages `libgtk-3-dev`, `libwebkit2gtk-4.1-dev`, `libssl-dev`, `libxdo-dev`, `libx11-dev` and `libxrandr-dev`. Windows requires the WebView2 Runtime. CI checks native window launch on both operating systems.

Tailwind scans the Rust components. Rebuild the checked-in stylesheet after changing utility classes.

```sh
cd crates/ui-app
npm ci
npm run build:css
```

The binary embeds the stylesheet and the Inter and JetBrains Mono variable fonts. The font files are from `@fontsource-variable/inter@5.3.2` and `@fontsource-variable/jetbrains-mono@5.3.1`, and their licenses are in `assets/fonts`.

## Opening terminal links

Ctrl-click or Cmd-click an underlined HTTP or HTTPS link to open it in the
system default browser. The tooltip shows the destination, including when a
CLI prints an OSC-8 label in place of the URL. Links that soft-wrap across rows
open the complete URL from any linked fragment. A plain click or drag still
works for terminal focus and text selection.

Linux uses `xdg-open` and Windows uses `ShellExecuteW`. Both receive a validated
URL directly. See the [viewport documentation](../../docs/tdd/afm-12-terminal-viewport.md)
for the OSC-8 parser and wire behavior.

## Starting the daemon

Fleet UI tries once to start the local daemon when the default control endpoint
is unavailable. Install `fleet-daemon` beside `fleet-ui` or add it to `PATH`.
On Windows, use `fleet-daemon.exe`.

When disconnected, choose **Start Daemon** in the header to retry. Set
`FLEET_UI_NO_AUTOSTART=1` to disable automatic startup while keeping manual
startup available. With a custom `FLEET_IPC_ENDPOINT`, start the daemon
configured for that endpoint separately.

The daemon can start without `--trusted-repo`. Use **Open Project** to select
a checkout. Closing Fleet UI leaves the daemon running.

## Mount point and tests

`ui_app::App` in `src/shell.rs` is the root mount point. Register new component modules with `pub mod` in `src/lib.rs` and wire them into `App`.
Use `LaneBadgeKind::color()` and `harness_style()` from `src/badges.rs` for lane and harness colors.
Keep test fixtures in `tests/` because Tailwind scans `src/` for utility classes.

```sh
cargo test --manifest-path crates/ui-app/Cargo.toml --no-default-features --locked --offline --lib --tests
```

## Opening and switching projects

Start `fleet-daemon` without `--trusted-repo` to open an unselected workspace. One
explicit `--trusted-repo <repo>` can bind a checkout at startup. In Fleet UI,
use **Open Project…** in the header, **Open Project** in the empty workspace, or
select a recent path. Choose the root of the primary Git checkout.

A deliberate selection through the same-user local IPC endpoint grants the daemon
authority to run harness readiness checks and admit tickets in that checkout.
Checks use the configured executable paths for supported harnesses. The daemon
stores up to 10 recent checkout paths independently of ticket recovery. At
startup, it reads only bounded regular files for recents and ignores invalid
storage. It validates each recent path again when you select it.

Switching preserves existing workers and their worktrees. The newly selected
project's worker limit applies globally to subsequent admissions. An admission or
another selection or auth refresh in progress can temporarily return `Busy`.
Reselecting the same checkout reloads Fleet configuration and checks harness
availability and auth readiness again.

The header reflects the daemon's latest snapshot, including after reconnecting
following an unconfirmed switch. Upgrade `fleet-daemon` and `fleet-ui` together
for the v0.1 MVP. Older v1 event decoders reject `project_changed`.

The desktop picker uses the XDG desktop portal with a Zenity fallback on Linux
and the system folder picker on Windows. Headless tests use an injected picker.

## Creating a ticket

Once a project is selected, press `n` or click **+ New Ticket**. Choose a harness,
an execution mode, and the base branch configured in `.fleet/config.toml`. Enter a
title and task prompt, then click **Create Ticket**. Interactive PTY uses the
harness's interactive arguments. Headless Full-Auto uses its headless arguments
with the task prompt substituted for `{prompt}`. A successful submission selects
the ticket in the board.

The color-coded status dot beside the **Harness** label indicates **Ready**,
**Not signed in**, **Not installed**, or **Auth unknown** (hover for the label).
If Headless Full-Auto is blocked because the harness is signed
out, sign in through the harness's interactive CLI or choose **Switch to
Interactive PTY**. Use **Refresh auth** after signing in or installing the CLI.
Refreshing the same checkout preserves a valid draft.

If the reply is lost, the modal lists possible board matches as unconfirmed.
**Check Status** queries the daemon's receipt by key. A confirmed ticket is
selected and the modal closes. If the receipt is missing or the UI observes a
disconnect, check the board and choose **Dismiss** or **Create as New Ticket**.
Creating again uses a fresh request key and the execution settings shown in the modal. It requires the original project revision. If the daemon reports incomplete cleanup, the modal keeps the worktree warning visible across project refreshes.
After a project switch, dismiss the recovery prompt to create a ticket in the new project.

## Harness auth readiness IPC

The daemon checks Claude Code, Codex, OpenCode, and Kilo when the profile uses
the vendor's bare command name and the executable resolves through an absolute
entry on the daemon's trusted `PATH`, outside the selected checkout. Installed
executable overrides, Gemini CLI (`agy`), and custom harnesses report `unknown`.
Executable lookup, process launch, and concurrent probes share a four-second
deadline. Timed-out probes terminate their process group on Unix or their Job
Object on Windows.
The daemon publishes readiness values and keeps the diagnostic output out of
logs and IPC. [Claude Code CLI](https://code.claude.com/docs/en/cli-reference),
[Codex CLI](https://learn.chatgpt.com/docs/developer-commands),
[OpenCode CLI](https://opencode.ai/docs/cli/providers/),
[Kilo CLI](https://kilo.ai/docs/code-with-ai/platforms/cli-reference).

Send a v1 `refresh_harness_auth` command with an optional `harness_id`. Omit
the ID to recheck every configured harness in the active project. On success
the daemon increments the project revision, broadcasts one `project_changed`
snapshot, and replies with `ok`. Missing `auth_readiness` fields in v1 snapshots
default to `unknown`.
