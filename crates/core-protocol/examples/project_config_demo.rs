use std::{env, path::Path, process::ExitCode};

use core_protocol::ProjectConfig;

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [repo] = args.as_slice() else {
        eprintln!("Usage: project_config_demo <repo-root>");
        return ExitCode::FAILURE;
    };

    match ProjectConfig::load(Path::new(repo)) {
        Ok(config) => {
            println!("{config:#?}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
