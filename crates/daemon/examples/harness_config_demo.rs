use std::{env, path::Path, process::ExitCode};

use daemon::load_harnesses;

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [home, repo] = args.as_slice() else {
        eprintln!("Usage: harness_config_demo <home-dir> <repo-root>");
        return ExitCode::FAILURE;
    };

    match load_harnesses(Path::new(home), Path::new(repo)) {
        Ok(profiles) => {
            for (id, profile) in profiles {
                println!("{id}: {profile:?}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
