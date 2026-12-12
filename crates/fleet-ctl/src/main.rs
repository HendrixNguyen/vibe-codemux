mod notify;

use std::process::ExitCode;

fn main() -> ExitCode {
    match notify::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("fleet-ctl: {error}");
            ExitCode::FAILURE
        }
    }
}
