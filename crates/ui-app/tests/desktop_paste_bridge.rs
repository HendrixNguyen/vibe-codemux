#![cfg(all(feature = "desktop", target_os = "linux"))]

use std::{
    process::Command,
    thread,
    time::{Duration, Instant},
};

use dioxus::{
    desktop::{
        Config,
        tao::{event_loop::EventLoopBuilder, platform::unix::EventLoopBuilderExtUnix},
    },
    prelude::*,
};
use ui_app::{
    pty_input::PtyTargetKind,
    terminal_canvas::{DomPasteRequest, DomPasteStatus, Vt100TerminalCanvas},
};

const CHILD: &str = "FLEET_TEST_DOM_PASTE_CHILD";

#[test]
#[ignore = "requires an isolated Linux desktop or Xvfb"]
fn native_dom_paste_bridge_lifecycle_and_failures() {
    if std::env::var_os(CHILD).is_some() {
        let event_loop = EventLoopBuilder::with_user_event()
            .with_any_thread(true)
            .build();
        dioxus::LaunchBuilder::desktop()
            .with_cfg(Config::new().with_event_loop(event_loop))
            .launch(BridgeFixture);
        return;
    }

    let data = tempfile::tempdir().unwrap();
    let launch_env = ui_app::launch_env::plan_launch_env(true, |key| std::env::var(key).ok());
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "native_dom_paste_bridge_lifecycle_and_failures",
        ])
        .current_dir(data.path())
        .envs(launch_env)
        .env(CHILD, "1")
        .env("XDG_CONFIG_HOME", data.path())
        .env("XDG_CACHE_HOME", data.path())
        .env("XDG_DATA_HOME", data.path())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(
                status.success(),
                "WebView regression fixture returned {status}"
            );
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("WebView regression fixture did not finish");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[component]
fn BridgeFixture() -> Element {
    let desktop = dioxus::desktop::use_window();
    let mut mounted = use_signal(|| false);
    let snapshot = use_signal(|| None);
    let mut step = use_signal(|| 0_u64);
    let mut failures = use_signal(|| 0_u32);
    let mut received = use_signal(|| 0_u32);
    let target = if step() < 4 { "first" } else { "second" };

    rsx! {
        div {
            id: "fixture-results", "data-errors": "{failures}", "data-received": "{received}",
            onmounted: move |_| {
                mounted.set(true);
                desktop.webview.evaluate_script(SCENARIOS).unwrap();
            },
        }
        button { id: "next", onclick: move |_| *step.write() += 1, "Advance fixture" }
        button { id: "pass", onclick: |_| -> () { std::process::exit(0) }, "Pass fixture" }
        input {
            id: "fixture-error",
            oninput: move |event| -> () {
                eprintln!("WebView paste scenarios failed: {}", event.value());
                std::process::exit(1)
            },
        }
        if mounted() && step() != 3 {
            Vt100TerminalCanvas {
                key: "{target}",
                ticket_id: target,
                canvas_id: (target == "second").then_some("auth-terminal-canvas"),
                target_kind: if target == "second" { PtyTargetKind::AuthSession } else { PtyTargetKind::Ticket },
                endpoint: std::ffi::OsString::new(),
                snapshot,
                passthrough_active: step() != 1,
                paste_epoch: step(),
                on_dom_paste: Some(Callback::new(move |(epoch, request)| {
                    if epoch != step() {
                        return DomPasteStatus::Obsolete;
                    }
                    match request {
                        DomPasteRequest::Payload(bytes) => {
                            if bytes != b"fixture" {
                                return DomPasteStatus::Invalid;
                            }
                            *received.write() += 1;
                        }
                        DomPasteRequest::DeliveryFailed => *failures.write() += 1,
                    }
                    DomPasteStatus::Accepted
                })),
            }
        }
    }
}

const SCENARIOS: &str = r#"
    (() => {
        const delay = () => new Promise(resolve => setTimeout(resolve, 20));
        const waitFor = async (ready) => {
            for (let i = 0; i < 120; i++) {
                const result = ready();
                if (result) return result;
                await delay();
            }
            throw new Error('Timed out');
        };
        const check = (ok) => { if (!ok) throw new Error('Unexpected bridge result'); };
        const click = (name) => document.getElementById(name).click();
        const canvas = () => document.getElementById('vt100-terminal-canvas')
            ?? document.getElementById('auth-terminal-canvas');
        const bridge = () => {
            const path = canvas()?.dataset.fleetPastePath;
            return path && path === window.__fleetPasteAbort?.path ? path : null;
        };
        const count = (kind) => Number(document.getElementById('fixture-results').dataset[kind]);
        const originalFetch = window.fetch.bind(window);
        const paste = () => {
            const data = new DataTransfer();
            data.setData('text/plain', 'fixture');
            check(!canvas().dispatchEvent(new ClipboardEvent('paste', {
                cancelable: true, bubbles: true, clipboardData: data,
            })));
        };
        const request = (path, body) => originalFetch('/' + path, { method: 'POST', body });
        const unreachable = async (path) => {
            try { return !(await request(path, 'fixture')).ok; }
            catch { return true; }
        };
        const failFetch = async (error, errors) => {
            let attempts = 0;
            window.fetch = async () => { attempts++; throw error; };
            paste();
            await waitFor(() => count('errors') === errors);
            await delay();
            check(attempts === 1);
        };
        const holdPaste = () => {
            const held = { attempts: 0, aborted: false };
            window.fetch = (_, options) => {
                held.attempts++;
                return new Promise((_, reject) => {
                    options.signal.addEventListener('abort', () => {
                        held.aborted = true;
                        reject(new DOMException('Cancelled', 'AbortError'));
                    }, { once: true });
                });
            };
            paste();
            check(held.attempts === 1);
            return held;
        };
        (async () => {
            const first = await waitFor(bridge);
            let badRequests = 0;
            let status;
            window.fetch = async (url, options) => {
                badRequests++;
                const response = await originalFetch(url, { ...options, body: new Uint8Array([255]) });
                status = response.status;
                return response;
            };
            paste();
            await waitFor(() => count('errors') === 1);
            check(status === 400 && badRequests === 1 && count('received') === 0);
            await failFetch(new TypeError('Unavailable'), 2);
            await failFetch(new DOMException('Unexpected', 'AbortError'), 3);

            const onExit = holdPaste();
            click('next');
            await waitFor(() => onExit.aborted && !bridge());
            click('next');
            const next = await waitFor(bridge);
            check(next !== first && await unreachable(first));
            const onUnmount = holdPaste();
            click('next');
            await waitFor(() => onUnmount.aborted && !canvas());
            click('next');
            const remounted = await waitFor(bridge);
            check(remounted !== next && await unreachable(next));
            check(onExit.attempts === 1 && onUnmount.attempts === 1 && count('errors') === 3);

            window.fetch = originalFetch;
            check(canvas().id === 'auth-terminal-canvas');
            paste();
            await waitFor(() => count('received') === 1);

            const addListener = document.addEventListener.bind(document);
            document.addEventListener = (name, ...args) => {
                if (name === 'paste') throw new Error('Fixture installation failure');
                return addListener(name, ...args);
            };
            click('next');
            await waitFor(() => count('errors') === 4);
            check(count('received') === 1);
            click('pass');
        })().catch(error => {
            const report = document.getElementById('fixture-error');
            report.value = String(error) + '\n' + error.stack;
            report.dispatchEvent(new Event('input', { bubbles: true }));
        });
    })();
"#;
