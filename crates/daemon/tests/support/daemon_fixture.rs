#[path = "vendor_profiles.rs"]
mod vendor_profiles;

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub fn isolated_home(root: &Path) -> PathBuf {
    let home = root.join("daemon-home");
    let config = home.join(".agent-fleet");
    fs::create_dir_all(&config).unwrap();
    // Keep the host's Git and shell tools available to fixture workers.
    fs::write(
        config.join("harnesses.toml"),
        vendor_profiles::missing_vendor_profiles(&[]),
    )
    .unwrap();
    home
}

pub fn command(home: &Path, state: &Path, endpoint: &OsStr) -> Command {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_fleet-daemon"));
    #[cfg(windows)]
    let binary = if binary.is_file() {
        binary
    } else {
        // A cross-built fixture can be copied beside its daemon onto a native VM.
        std::env::current_exe()
            .unwrap()
            .with_file_name("fleet-daemon.exe")
    };
    let mut command = Command::new(binary);
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .arg("--state-dir")
        .arg(state)
        .arg("--ipc-endpoint")
        .arg(endpoint);
    command
}
