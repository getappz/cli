mod cli;
mod original;
mod units;

use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    original::report_fallbacks();
    let argv: Vec<OsString> = std::env::args_os().collect();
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
