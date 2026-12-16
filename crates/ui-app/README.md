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
