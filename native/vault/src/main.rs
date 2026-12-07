use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    match std::env::args_os().nth(1) {
        Some(path) => t3_vault::run(Path::new(&path)),
        None => ExitCode::FAILURE,
    }
}
