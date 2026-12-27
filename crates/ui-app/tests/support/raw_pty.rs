use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use core_protocol::ClientRequest;
use daemon::{
    local_ipc::{EventPublisher, IpcServer, RoutedRequest, viewport::ViewportServer},
    project_state::ProjectState,
    session_dispatch::{self, DispatchConfig},
    ticket_session::{SessionOptions, TicketSession},
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};

const LIVE_READY: Duration = Duration::from_secs(30);
const LIVE_RESULT: Duration = Duration::from_secs(20);
const LIVE_TEARDOWN: Duration = Duration::from_secs(10);

#[cfg(unix)]
fn native_harness(workspace: &Path, count: usize) -> (&'static str, Vec<String>) {
    let script = workspace.join("fixture.sh");
    fs::write(
        &script,
        r#"set -eu
stty raw -echo min 1 time 0
printf 'PTY ready\r\n'
: > ready
timeout --foreground 20s dd bs=1 count="$1" of=observed.tmp status=none
[ "$(wc -c < observed.tmp)" -eq "$1" ]
mv observed.tmp observed
timeout 30s sh -c 'until [ -f release ]; do sleep 0.05; done'
"#,
    )
    .unwrap();
    (
        "/bin/sh",
        vec![script.to_str().unwrap().into(), count.to_string()],
    )
}

#[cfg(windows)]
const WINDOWS_RAW_PTY: &str = r#"Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public static class FleetRawPty {
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr GetStdHandle(int which);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetConsoleMode(IntPtr handle, out uint mode);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool SetConsoleMode(IntPtr handle, uint mode);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    private static extern bool ReadConsoleW(IntPtr handle,
        [Out, MarshalAs(UnmanagedType.LPArray, ArraySubType = UnmanagedType.U2)] char[] buffer,
        uint requested, out uint read, IntPtr control);

    public static IntPtr Configure() {
        IntPtr input = GetStdHandle(-10);
        if (input == IntPtr.Zero || input == new IntPtr(-1))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "GetStdHandle");
        uint mode;
        if (!GetConsoleMode(input, out mode))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "GetConsoleMode");
        uint raw = (mode & ~0x0007u) | 0x0200u;
        if (!SetConsoleMode(input, raw))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "SetConsoleMode");
        if (!GetConsoleMode(input, out mode))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "GetConsoleMode readback");
        if (mode != raw)
            throw new InvalidOperationException("Console did not retain the requested raw mode");
        return input;
    }

    public static byte[] ReadExact(IntPtr input, int count) {
        byte[] observed = new byte[count];
        Exception failure = null;
        Thread reader = new Thread(delegate() {
            try {
                // Read UTF-16 directly from ConPTY, regardless of the console code page.
                // Keep one encoder so a surrogate pair can span console reads.
                Encoder encoder = new UTF8Encoding(false, true).GetEncoder();
                char[] buffer = new char[Math.Min(count, 1024)];
                for (int offset = 0; offset < count;) {
                    uint requested = (uint)Math.Min(buffer.Length, count - offset);
                    uint read;
                    if (!ReadConsoleW(input, buffer, requested, out read, IntPtr.Zero))
                        throw new Win32Exception(Marshal.GetLastWin32Error(), "ReadConsoleW");
                    if (read == 0)
                        throw new InvalidOperationException("PTY input ended before the expected bytes");
                    offset += encoder.GetBytes(buffer, 0, (int)read, observed, offset, false);
                }
                encoder.GetBytes(buffer, 0, 0, observed, count, true);
            } catch (Exception error) {
                failure = error;
            }
        });
        reader.IsBackground = true;
        reader.Start();
        if (!reader.Join(TimeSpan.FromSeconds(20)))
            throw new TimeoutException("Timed out reading raw ConPTY input");
        if (failure != null)
            throw new InvalidOperationException("Reading raw ConPTY input failed", failure);
        return observed;
    }
}
'@"#;

#[cfg(windows)]
pub fn with_windows_raw_pty(script: &str) -> String {
    script.replace("# Load FleetRawPty", WINDOWS_RAW_PTY)
}

#[cfg(windows)]
fn native_harness(workspace: &Path, count: usize) -> (&'static str, Vec<String>) {
    let script = workspace.join("fixture.ps1");
    fs::write(
        &script,
        with_windows_raw_pty(
            r#"param([int]$Count)
$ErrorActionPreference = 'Stop'
# Load FleetRawPty
$inputHandle = [FleetRawPty]::Configure()
Write-Output 'PTY ready'
[IO.File]::WriteAllText((Join-Path $PSScriptRoot 'ready'), '')
$bytes = [FleetRawPty]::ReadExact($inputHandle, $Count)
$partial = Join-Path $PSScriptRoot 'observed.tmp'
[IO.File]::WriteAllBytes($partial, $bytes)
[IO.File]::Move($partial, (Join-Path $PSScriptRoot 'observed'))
$timer = [Diagnostics.Stopwatch]::StartNew()
while (-not [IO.File]::Exists((Join-Path $PSScriptRoot 'release'))) {
    if ($timer.Elapsed.TotalSeconds -ge 30) { throw 'Fixture release timed out' }
    Start-Sleep -Milliseconds 50
}
"#,
        ),
    )
    .unwrap();
    let args = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain([script.to_str().unwrap().into(), count.to_string()])
    .collect();
    ("powershell.exe", args)
}

async fn wait_for_marker(path: &Path, deadline: Duration) {
    timeout(deadline, async {
        while !path.is_file() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("native fixture timed out waiting for {}", path.display()));
}

pub async fn stop_when_signaled(mut stop: watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopped| *stopped).await;
}

pub async fn forward_requests(
    mut requests: mpsc::Receiver<RoutedRequest>,
    forward: mpsc::Sender<RoutedRequest>,
    mut observe: impl FnMut(&ClientRequest),
    stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let shutdown = stop_when_signaled(stop);
    tokio::pin!(shutdown);
    loop {
        let request = tokio::select! {
            biased;
            () = &mut shutdown => return Ok(()),
            request = requests.recv() => {
                let Some(request) = request else { return Ok(()) };
                request
            }
        };
        observe(&request.request);
        tokio::select! {
            biased;
            () = &mut shutdown => return Ok(()),
            result = forward.send(request) => {
                result.map_err(|_| io::Error::other("live router stopped receiving"))?;
            }
        }
    }
}

pub struct LiveDaemon {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    pub endpoint: OsString,
    stop: watch::Sender<bool>,
    tasks: [(&'static str, JoinHandle<io::Result<()>>); 4],
    observed: mpsc::UnboundedReceiver<ClientRequest>,
}

impl LiveDaemon {
    pub async fn start(
        (temp, endpoint): (tempfile::TempDir, OsString),
        ticket_id: &str,
        count: usize,
        seed: impl FnOnce(&EventPublisher),
    ) -> Self {
        let workspace = temp.path().join("workspace");
        let state = temp.path().join("state");
        fs::create_dir_all(workspace.join(".fleet")).unwrap();
        fs::create_dir(&state).unwrap();
        let (binary, args) = native_harness(&workspace, count);
        fs::write(workspace.join(".fleet/harnesses.toml"), format!(
            "[harnesses.fixture]\nbinary = {}\ninteractive_args = {}\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n",
            serde_json::json!(binary), serde_json::json!(args)
        )).unwrap();

        let server = IpcServer::bind(&endpoint).unwrap();
        let events = server.publisher();
        let viewport = ViewportServer::bind(&endpoint).unwrap();
        let registry = viewport.registry();
        let projects = ProjectState::initialize(&state, None, &events).unwrap();
        seed(&events);
        let session = TicketSession::start(
            &SessionOptions {
                workspace: workspace.clone(),
                ticket: ticket_id.into(),
                harness: "fixture".into(),
            },
            registry.clone(),
            &endpoint,
        )
        .unwrap();

        let (to_relay, from_server) = mpsc::channel(8);
        let (to_router, from_relay) = mpsc::channel(8);
        let (record, observed) = mpsc::unbounded_channel();
        let (stop, stopped) = watch::channel(false);
        let relay = tokio::spawn(forward_requests(
            from_server,
            to_router,
            move |request| {
                if matches!(request, ClientRequest::PtyInputBytes { .. }) {
                    let _ = record.send(request.clone());
                }
            },
            stopped.clone(),
        ));
        let server_task = tokio::spawn(
            server.run_with_requests(stop_when_signaled(stopped.clone()), Some(to_relay)),
        );
        let viewport_task = tokio::spawn(viewport.run(stop_when_signaled(stopped.clone())));
        let router = tokio::spawn(session_dispatch::run(
            Some(session),
            DispatchConfig {
                projects,
                worktree_root: temp.path().join("worktrees"),
                ipc_endpoint: endpoint.clone(),
            },
            registry,
            from_relay,
            events,
            stop_when_signaled(stopped),
        ));
        let fixture = Self {
            _temp: temp,
            workspace,
            endpoint,
            stop,
            observed,
            tasks: [
                ("IPC server", server_task),
                ("session router", router),
                ("request relay", relay),
                ("viewport server", viewport_task),
            ],
        };
        wait_for_marker(&fixture.workspace.join("ready"), LIVE_READY).await;
        fixture
    }

    pub async fn observed_bytes(&self) -> Vec<u8> {
        let observed = self.workspace.join("observed");
        wait_for_marker(&observed, LIVE_RESULT).await;
        fs::read(observed).unwrap()
    }

    pub fn requests(&mut self) -> Vec<ClientRequest> {
        std::iter::from_fn(|| self.observed.try_recv().ok()).collect()
    }

    #[allow(dead_code)]
    pub async fn assert_quiet(&mut self) {
        assert!(
            timeout(Duration::from_millis(120), self.observed.recv())
                .await
                .is_err()
        );
    }

    fn signal_shutdown(&self) {
        let _ = fs::write(self.workspace.join("release"), []);
        self.stop.send_replace(true);
    }

    pub async fn stop(mut self) {
        self.signal_shutdown();
        for (phase, task) in &mut self.tasks {
            if let Ok(result) = timeout(LIVE_TEARDOWN, task).await {
                result
                    .unwrap_or_else(|error| panic!("{phase} task failed: {error}"))
                    .unwrap_or_else(|error| panic!("{phase} shut down with error: {error}"));
            } else {
                let failed = *phase;
                for (_, task) in &self.tasks {
                    task.abort();
                }
                panic!("{failed} did not shut down within {LIVE_TEARDOWN:?}");
            }
        }
    }
}

impl Drop for LiveDaemon {
    fn drop(&mut self) {
        self.signal_shutdown();
    }
}
