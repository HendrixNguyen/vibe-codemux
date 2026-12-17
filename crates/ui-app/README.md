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

## Mount point and tests

`ui_app::App` in `src/shell.rs` is the root mount point. Register new component modules with `pub mod` in `src/lib.rs` and wire them into `App`.
Use `LaneBadgeKind::color()` and `harness_style()` from `src/badges.rs` for lane and harness colors.
Keep test fixtures in `tests/` because Tailwind scans `src/` for utility classes.

```sh
cargo test --manifest-path crates/ui-app/Cargo.toml --no-default-features --locked --offline --lib --tests
```

## Creating a ticket

Start the daemon with `--trusted-repo <repo>` and launch Fleet UI from that repository.
When the daemon is connected, press `n` or click **+ New Ticket**. Choose a harness,
an execution mode, and the base branch configured in `.fleet/config.toml`. Enter a
title and task prompt, then click **Create Ticket**. Interactive PTY uses the
harness's interactive arguments. Headless Full-Auto uses its headless arguments
with the task prompt substituted for `{prompt}`. A successful submission selects
the ticket in the board.

If the reply is lost, the modal lists possible board matches as unconfirmed.
**Check Status** queries the daemon's receipt by key. A confirmed ticket is
selected and the modal closes. If the receipt is missing or the UI observes a
disconnect, check the board and choose **Dismiss** or **Create as New Ticket**.
Creating again uses a fresh request key.
