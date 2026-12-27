# AFM-109 terminal clipboard and keybindings

While the terminal drawer is in **Passthrough PTY Mode**, paste with the configured shortcuts, right-click the terminal, or use a WebView paste action. Select terminal text before using a copy shortcut. An empty paste does nothing, and copying with no selection preserves the clipboard.

Create `~/.agent-fleet/keybindings.toml` and restart Fleet UI to load it. The default configuration follows.

```toml
[terminal]
paste = ["Ctrl+Shift+V", "Shift+Insert", "Meta+V"]
copy = ["Ctrl+Shift+C", "Meta+C"]
exit_passthrough = ["Ctrl+\\", "Ctrl+Space"]
```

By default, `Ctrl+V` sends the raw PTY byte `0x16`. To make it paste too, add `Ctrl+V` alongside the default shortcuts.

```toml
[terminal]
paste = ["Ctrl+Shift+V", "Shift+Insert", "Meta+V", "Ctrl+V"]
```

Each supplied list replaces that action's defaults. Omitted lists inherit their defaults. Empty `paste` and `copy` lists disable those keyboard shortcuts. The exit list must contain at least one chord.

Chords are case-insensitive and require a modifier. `Control` means `Ctrl`, `Option` means `Alt`, and `Cmd`, `Command`, and `Super` mean `Meta`. Repeated chords within a list count once. Unknown fields, malformed TOML, invalid chords, an empty exit list, and chords shared across actions trigger a status warning and restore all defaults. A missing file uses defaults silently.

Linux desktop uses GTK3 for X11 and Wayland. Windows desktop uses the Win32 clipboard through `windows-sys 0.61`. Headless builds (`--no-default-features`) use injectable clipboard and selection services for testing. Clipboard text is never logged. Paste converts CRLF and LF to CR and sends UTF-8 chunks of up to 4,096 bytes in order. If the queue fills, accepted chunks may still arrive. Fleet UI reports the error and does not retry the rejected remainder.

Each entry into passthrough gets a fresh WebView paste route. Leaving passthrough or replacing the terminal cancels pending WebView paste requests. If the active bridge cannot deliver a paste, the drawer shows a clipboard-safe error and waits for the user's next action.

## Test traceability

| Case | Integration test target | Behavior |
| --- | --- | --- |
| TC-109-01 | `core-protocol/keybindings` | Default chords and raw Ctrl+V reservation |
| TC-109-02 | `core-protocol/keybindings` | Full, partial, and empty paste/copy overrides |
| TC-109-03 | `core-protocol/keybindings` | Silent defaults when the file is missing |
| TC-109-04 | `core-protocol/keybindings` | Parse and read errors warn and restore defaults |
| TC-109-05 | `core-protocol/keybindings` | Unknown fields and invalid chords |
| TC-109-06 | `core-protocol/keybindings` | Required exit chords, conflict detection, and deduplication |
| TC-109-07 | `core-protocol/keybindings` | Modifier aliases and canonical chord names |
| TC-109-08 | `ui-app/terminal_clipboard` | Line endings, empty input, and UTF-8 chunk boundaries |
| TC-109-09 | `ui-app/terminal_clipboard` | Shifted case, lock keys, exact modifiers, and OS aliases |
| TC-109-10 | `ui-app/terminal_clipboard` | FIFO input and queue-full rejection |
| TC-109-11 | `ui-app/terminal_clipboard` | Injectable services, error privacy, and backend audit |
| TC-109-12 | `ui-app/modal_router` | Chord priority, raw Ctrl+V, custom exit, repeat, and IME |
| TC-109-13 | `ui-app/modal_router` | Mounted copy/paste, empty input, and queue-full alert |
| TC-109-14 | `ui-app/modal_router`, `ui-app/desktop_paste_bridge` | Activation and target guards, delayed requests, cancellation, and delivery errors |
| TC-109-15 | `ui-app/modal_router` | Config warning leaves default shortcuts available |
| TC-109-16 | `ui-app/modal_router` | Exact normalized bytes through a real OS PTY, with Unicode reads re-encoded as UTF-8 in the Windows fixture |

Run the native bridge regression on a dedicated Linux display. The fixture uses synthetic clipboard events.

```sh
FLEET_UI_NO_AUTOSTART=1 GDK_BACKEND=x11 xvfb-run -a \
  cargo test -p ui-app --test desktop_paste_bridge --locked --offline -- --ignored
```
