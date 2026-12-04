mod cli;
mod environment_id;
mod migrations;
mod original;
mod preflight;
mod ssh_port;
mod units;

use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    original::report_fallbacks();
    let argv: Vec<OsString> = std::env::args_os().collect();
    if let Some(code) = preflight::dispatch(&argv[1..]) {
        return code;
    }
    if let [command, file] = &argv[1..]
        && command == "__recorded-migrations"
    {
        return migrations::print(std::path::Path::new(file));
    }
    if let [command, file] = &argv[1..]
        && command == "__environment-id"
    {
        return match environment_id::load(std::path::Path::new(file)) {
            Ok(id) => {
                println!("{id}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("Could not initialize the T3 environment ID: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if matches!(&argv[1..], [mode] if mode == "--attach") {
        return match t3_http::run_attached() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("t3 HTTP frontend: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(code) = ssh_port::dispatch(&argv[1..]) {
        return code;
    }
    if is_version_request(&argv[1..]) {
        println!("t3 v{}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if let Ok(matches) = cli::command().try_get_matches_from(&argv) {
        let (command, sub) = matches.subcommand().unwrap_or((cli::ROOT, &matches));
        if let Some(code) = units::dispatch(command, sub) {
            return code;
        }
    }
    original::run(&argv[1..])
}

fn is_version_request(args: &[OsString]) -> bool {
    let flag = match args {
        [flag] => flag,
        [command, flag] if command == "serve" => flag,
        _ => return false,
    };
    matches!(flag.to_str(), Some("--version" | "-v" | "--version=true"))
}
