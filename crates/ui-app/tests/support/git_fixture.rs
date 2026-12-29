#[path = "../../../daemon/tests/support/vendor_profiles.rs"]
mod vendor_profiles;

use std::{
    ffi::OsStr,
    fmt::Write as _,
    fs,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};

pub fn is_git_env(key: &OsStr) -> bool {
    key.as_encoded_bytes()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"GIT_"))
}

pub fn scrub_git_env(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if is_git_env(&key) {
            command.env_remove(key);
        }
    }
}

pub fn fixture_git(workspace: &Path, args: &[&str], input: Option<&[u8]>) -> Vec<u8> {
    let mut command = Command::new("git");
    scrub_git_env(&mut command);
    let mut git = command
        .current_dir(workspace)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", ".git/no-global-config")
        .args([
            "--git-dir=.git",
            "--work-tree=.",
            "-c",
            "core.hooksPath=.git/no-hooks",
        ])
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(input) = input {
        git.stdin.take().unwrap().write_all(input).unwrap();
    }
    let output = git.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

pub fn init_fixture_repo(workspace: &Path, branch: &str) {
    fixture_git(
        workspace,
        &["init", "--quiet", "--initial-branch", branch, "--template="],
        None,
    );
    let git_dir = fixture_git(workspace, &["rev-parse", "--absolute-git-dir"], None);
    let git_dir = std::str::from_utf8(&git_dir)
        .unwrap()
        .trim_end_matches(['\r', '\n']);
    assert_eq!(
        Path::new(git_dir).canonicalize().unwrap(),
        workspace.canonicalize().unwrap().join(".git"),
        "fixture Git directory must be inside the disposable workspace",
    );
    fixture_git(
        workspace,
        &["fast-import", "--quiet"],
        Some(format!("commit refs/heads/{branch}\ncommitter Fixture <fixture@example.invalid> 1 +0000\ndata 4\ninit\n\n").as_bytes()),
    );
}

#[allow(dead_code)]
pub fn commit_paths(workspace: &Path, branch: &str, files: &[(&str, &str)]) {
    let mut add = vec!["add", "--"];
    for (name, contents) in files {
        let path = workspace.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
        add.push(name);
    }
    fixture_git(workspace, &add, None);
    let tree = fixture_git(workspace, &["write-tree"], None);
    let parent = fixture_git(workspace, &["rev-parse", branch], None);
    let commit = fixture_git(
        workspace,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit-tree",
            git_line(&tree),
            "-p",
            git_line(&parent),
            "-m",
            "Add MVP test harnesses",
        ],
        None,
    );
    fixture_git(
        workspace,
        &[
            "update-ref",
            &format!("refs/heads/{branch}"),
            git_line(&commit),
            git_line(&parent),
        ],
        None,
    );
}

fn git_line(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap().trim_end()
}

#[cfg(unix)]
const HARNESS_BIN: &str = "/bin/sh";
#[cfg(windows)]
const HARNESS_BIN: &str = "powershell.exe";
#[cfg(unix)]
const WORKER_FILE: &str = ".fleet/worker.sh";
#[cfg(windows)]
const WORKER_FILE: &str = ".fleet/worker.ps1";

pub const BURST_SAMPLES: usize = 16;

#[cfg(unix)]
const WORKER_SCRIPT: &str = r#"set -eu
wait_for() { until [ -f "$1" ]; do sleep 0.02; done; }
read_raw() { dd bs=1 count="$1" status=none; }
if [ "$1" = burst ]; then
    stty raw -echo min 1 time 0
fi
printf 'READY:%s\r\n' "$1"
case "$1" in
    idle) wait_for release ;;
    prompt)
        printf 'worker prompt: continue? [y/N]\r\n'
        IFS= read -r line
        printf '%s' "$line" > approved-input.tmp
        mv approved-input.tmp approved-input
        printf 'APPROVED:%s\r\n' "$line"
        sleep 2
        ;;
    burst)
        sample=1
        line=1
        while [ "$sample" -le "$3" ]; do
            wait_for "sample-$sample"
            end=$((sample * 6))
            while [ "$line" -le "$end" ]; do
                printf 'BURST:%03d\r\n' "$line"
                line=$((line + 1))
            done
            printf 'SAMPLE:%02d\r\n' "$sample"
            sample=$((sample + 1))
        done
        wait_for finish-burst
        while [ "$line" -le 120 ]; do
            printf 'BURST:%03d\r\n' "$line"
            line=$((line + 1))
        done
        printf 'BURST_DONE\r\n'
        read_raw "$2" > observed.tmp
        mv observed.tmp observed
        wait_for release
        ;;
esac
"#;

#[cfg(windows)]
const WORKER_SCRIPT: &str = r#"param([string]$Worker, [int]$Count, [int]$Samples)
$ErrorActionPreference = 'Stop'
function Wait-For([string]$Path) {
    while (-not (Test-Path -LiteralPath $Path)) { Start-Sleep -Milliseconds 20 }
}
function Write-Result([string]$Name, [byte[]]$Bytes) {
    [IO.File]::WriteAllBytes((Join-Path $PWD "$Name.tmp"), $Bytes)
    Move-Item -LiteralPath "$Name.tmp" -Destination $Name
}
if ($Worker -eq 'burst') {
# Load FleetRawPty
    $inputHandle = [FleetRawPty]::Configure()
}
[Console]::WriteLine("READY:$Worker")
switch ($Worker) {
    'idle' { Wait-For release }
    'prompt' {
        [Console]::WriteLine('worker prompt: continue? [y/N]')
        $line = [Console]::ReadLine()
        Write-Result 'approved-input' ([Text.Encoding]::UTF8.GetBytes($line))
        [Console]::WriteLine("APPROVED:$line")
        Start-Sleep -Seconds 2
    }
    'burst' {
        $line = 1
        for ($sample = 1; $sample -le $Samples; $sample++) {
            Wait-For "sample-$sample"
            for (; $line -le ($sample * 6); $line++) {
                [Console]::WriteLine(('BURST:{0:D3}' -f $line))
            }
            [Console]::WriteLine(('SAMPLE:{0:D2}' -f $sample))
        }
        Wait-For finish-burst
        for (; $line -le 120; $line++) {
            [Console]::WriteLine(('BURST:{0:D3}' -f $line))
        }
        [Console]::WriteLine('BURST_DONE')
        Write-Result 'observed' ([FleetRawPty]::ReadExact($inputHandle, $Count))
        Wait-For release
    }
}
"#;

#[allow(dead_code)]
pub fn init_mvp_repo(workspace: &Path) {
    fs::create_dir(workspace).unwrap();
    init_fixture_repo(workspace, "main");
    let mut harnesses = vendor_profiles::missing_vendor_profiles(&[]);
    for (worker, count) in [("idle", 0), ("prompt", 0), ("burst", 9)] {
        let count = count.to_string();
        let samples = BURST_SAMPLES.to_string();
        #[cfg(unix)]
        let args = [WORKER_FILE, worker, &count, &samples];
        #[cfg(windows)]
        let args = [
            "-NoLogo",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            WORKER_FILE,
            worker,
            &count,
            &samples,
        ];
        writeln!(
            harnesses,
            "[harnesses.e2e-{worker}]\nbinary = '{HARNESS_BIN}'\ninteractive_args = {}\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\nprompt_patterns = ['\\[y/N\\]$']\n",
            serde_json::json!(args),
        )
        .unwrap();
    }
    #[cfg(windows)]
    let windows_script = crate::raw_pty::with_windows_raw_pty(WORKER_SCRIPT);
    #[cfg(windows)]
    let worker_script = windows_script.as_str();
    #[cfg(unix)]
    let worker_script = WORKER_SCRIPT;
    commit_paths(
        workspace,
        "main",
        &[
            (
                ".fleet/config.toml",
                "base_branch = 'main'\nverify_cmd = 'git rev-parse --verify HEAD'\n",
            ),
            (".fleet/harnesses.toml", &harnesses),
            (WORKER_FILE, worker_script),
        ],
    );
}
