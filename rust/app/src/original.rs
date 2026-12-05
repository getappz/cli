use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};

const ROOT: &str = match option_env!("RUST_ANYTHING_REPO") {
    Some(root) => root,
    None => concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
};
const RUN: &[&str] = &["node", "apps/server/src/bin.ts"];
const FALLBACK_LOG: &str = "RUST_ANYTHING_FALLBACK_LOG";
const ORIGINAL_BASE: &str = "RUST_ANYTHING_ORIGINAL_BASE";
const HTTP_FRONTEND: &str = "T3CODE_RUST_HTTP_FRONTEND";
const HTTP_FRONTEND_PARENT: &str = "T3CODE_RUST_HTTP_FRONTEND_PARENT_PID";

/// Where an installed package finds `node_modules/...`: the folder its launcher resolved the
/// original from, else the nearest one above this binary while it sits inside `node_modules`.
fn installed(word: &str) -> Option<OsString> {
    if !word.starts_with("node_modules/") {
        return None;
    }
    if let Some(base) = std::env::var_os(ORIGINAL_BASE) {
        let path = Path::new(&base).join(word);
        if path.exists() {
            return Some(path.into_os_string());
        }
    }
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    if !exe.components().any(|c| c.as_os_str() == "node_modules") {
        return None;
    }
    exe.ancestors()
        .skip(1)
        .map(|dir| dir.join(word))
        .find(|path| path.exists())
        .map(PathBuf::into_os_string)
}

fn resolve(word: &str) -> OsString {
    if word.starts_with('-') {
        return word.into();
    }
    if let Some(path) = installed(word) {
        return path;
    }
    let path = Path::new(ROOT).join(word);
    let looks_like_path = word.contains('/') || word.contains('\\') || path.is_file();
    if looks_like_path && path.exists() {
        return std::path::absolute(&path).unwrap_or(path).into_os_string();
    }
    word.into()
}

fn log() -> Option<std::fs::File> {
    let path = std::env::var_os(FALLBACK_LOG)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// Tells `rust-anything app replay` this build counts its fallbacks, even when it makes none.
pub fn report_fallbacks() {
    let _ = log();
}

/// Runs the original with the same arguments, stdin and environment, and passes its output and
/// exit code through. Each call is one fallback.
pub fn run(args: &[OsString]) -> ExitCode {
    run_with(args, None)
}

/// For glue that read stdin and then declines the case: runs the original with `input` as its
/// stdin. Each call is one fallback.
#[allow(dead_code)]
pub fn run_with_stdin(args: &[OsString], input: &[u8]) -> ExitCode {
    run_with(args, Some(input))
}

fn run_with(args: &[OsString], input: Option<&[u8]>) -> ExitCode {
    if let Some(mut file) = log() {
        let line: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let _ = writeln!(file, "{}", line.join(" "));
    }
    let Some((program, rest)) = RUN.split_first() else {
        return ExitCode::from(127);
    };
    // The installed runtime sits next to the packaged backend, outside the source checkout.
    let packaged = std::env::current_exe()
        .ok()
        .filter(|exe| {
            args.first().is_some_and(|arg| arg == "serve")
                && exe.file_stem().is_some_and(|name| name == "t3-native")
        })
        .map(|exe| exe.with_file_name(format!("t3{}", std::env::consts::EXE_SUFFIX)));
    let mut command = match &packaged {
        Some(path) => Command::new(path),
        None => {
            let mut command = Command::new(resolve(program));
            command.args(rest.iter().map(|w| resolve(w)));
            command
        }
    };
    command.args(args);
    if let Ok(exe) = std::env::current_exe() {
        command.env("T3CODE_RUST_CLI", &exe);
        command.env("T3CODE_RUST_SCHEMA_WORKER", &exe);
        command.env("T3CODE_RUST_MIGRATOR", &exe);
        command.env("T3CODE_RUST_SQLITE_WORKER", &exe);
        command.env("T3CODE_RUST_PROCESS_PROXY", &exe);
        #[cfg(target_os = "linux")]
        command.env("T3CODE_RUST_CLAUDE_WATCHDOG", &exe);
        command.env("T3CODE_RUST_OWNERSHIP", &exe);
        command.env("T3CODE_RUST_V1_SNAPSHOT_CLI", exe);
    }
    if args.first().is_some_and(|arg| arg == "serve") {
        if let Ok(exe) = std::env::current_exe() {
            command.env("T3CODE_RUST_SERVE_PORT_CLI", &exe);
            command.env("T3CODE_RUST_PROVIDER_DISCOVERY_CLI", &exe);
            command.env("T3CODE_RUST_IDENTITY_CLI", exe);
        }
        let frontend = std::env::var_os(HTTP_FRONTEND).or_else(|| {
            let executable = std::env::current_exe().ok()?;
            command.env("T3CODE_RUST_HTTP_CONFIG_V2_CLI", &executable);
            Some(executable.into_os_string())
        });
        if let Some(frontend) = frontend {
            command
                .env(HTTP_FRONTEND, frontend)
                .env(HTTP_FRONTEND_PARENT, std::process::id().to_string());
        }
    }
    for (variable, relative_path) in [
        (
            "T3CODE_RUST_SESSION_AUTH",
            "rust/websocket-ticket-rs/websocket_ticket_rs.node",
        ),
        (
            "T3CODE_RUST_WEBSOCKET_TICKET",
            "rust/websocket-ticket-rs/websocket_ticket_rs.node",
        ),
        (
            "T3CODE_RUST_GIT_PATCH_PATH",
            "rust/gitpatchpath-rs/gitpatchpath_rs.node",
        ),
        (
            "T3CODE_RUST_IMAGE_DATA_URL",
            "rust/imagemime-rs/imagemime_rs.node",
        ),
        (
            "T3CODE_RUST_ASSET_BYTE_RANGE",
            "rust/asset-byte-range-rs/asset_byte_range_rs.node",
        ),
    ] {
        if packaged.is_none()
            && std::env::var_os(variable).is_none()
            && let Ok(path) = Path::new(ROOT).join(relative_path).canonicalize()
        {
            command.env(variable, path);
        }
    }
    #[cfg(windows)]
    if Path::new(program)
        .file_stem()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            ["python", "python3", "py"]
                .iter()
                .any(|candidate| name.eq_ignore_ascii_case(candidate))
        })
        && std::env::var_os("PYTHONIOENCODING").is_none()
    {
        command.env("PYTHONIOENCODING", "utf-8");
    }
    let status = match input {
        None => command.status(),
        Some(input) => command
            .stdin(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                if let Some(mut pipe) = child.stdin.take() {
                    let _ = pipe.write_all(input);
                }
                child.wait()
            }),
    };
    match status {
        Ok(status) => ExitCode::from(exit_code(status)),
        Err(e) => {
            eprintln!(
                "front door: cannot run the original `{}`: {e}",
                packaged
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| RUN.join(" "))
            );
            ExitCode::from(127)
        }
    }
}

fn exit_code(status: ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        return (code & 0xff) as u8;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return (128 + signal) as u8;
        }
    }
    1
}
