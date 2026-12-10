use std::process::ExitCode;

use eaw_agent::config::{ParseOutcome, USAGE, parse_arguments};
use eaw_agent::instance_registry::{acquire_instance_lock, register_instance, unregister_instance};
use eaw_core::constants::DISPLAY_VERSION;

fn main() -> ExitCode {
    let env_token = std::env::var("EAW_HUB_TOKEN").ok();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse_arguments(&argv, env_token) {
        Ok(ParseOutcome::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(ParseOutcome::Run(opts)) => opts,
        Err(err) => {
            eprintln!("[agent] {err}");
            return ExitCode::FAILURE;
        }
    };

    let _lock = match acquire_instance_lock(&options.state) {
        Ok(lock) => lock,
        Err(err) => {
            eprintln!("[agent] {err}");
            return ExitCode::FAILURE;
        }
    };

    let registration = match register_instance(
        &options.state,
        &options.server,
        &options.repo,
        DISPLAY_VERSION,
    ) {
        Ok(reg) => reg,
        Err(err) => {
            eprintln!("[agent] failed to register instance: {err}");
            return ExitCode::FAILURE;
        }
    };

    println!("[agent] EaW Localisation Hub {DISPLAY_VERSION} (native Rust core)");
    println!(
        "[agent] workspace: {} | repo: {}",
        options.workspace,
        options.repo.display()
    );

    unregister_instance(&registration);
    ExitCode::SUCCESS
}
