mod commands;
mod ipc;
mod mcp;
mod notify;

use std::env;
use std::ffi::OsString;
use std::process::ExitCode;

use commands::{CliError, TOP_LEVEL_USAGE, has_json_flag};

fn main() -> ExitCode {
    let all_args: Vec<OsString> = env::args_os().skip(1).collect();
    let Some((first, rest)) = all_args.split_first() else {
        CliError::invalid_args(false, TOP_LEVEL_USAGE).emit();
        return ExitCode::FAILURE;
    };
    let rest = rest.to_vec();
    match first.to_str() {
        Some("--help" | "-h") => {
            println!("{TOP_LEVEL_USAGE}");
            ExitCode::SUCCESS
        }
        Some("notify") => match notify::run(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("fleet-ctl: {error}");
                ExitCode::FAILURE
            }
        },
        Some("mcp-stdio") => match mcp::run(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                error.emit();
                ExitCode::FAILURE
            }
        },
        Some(
            cmd @ ("list-harnesses" | "status" | "inspect-diff" | "spawn" | "send" | "merge"
            | "abort"),
        ) => match commands::run(cmd, rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                error.emit();
                ExitCode::FAILURE
            }
        },
        _ => {
            let json = has_json_flag(&all_args);
            CliError::invalid_args(json, TOP_LEVEL_USAGE).emit();
            ExitCode::FAILURE
        }
    }
}
