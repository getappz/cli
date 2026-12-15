#[cfg(target_os = "linux")]
mod claude_watch;
mod cli;
mod clean_cli;
mod connect_cli;
mod host_label;
mod auth_cli;
mod browser_cli;
mod codex_install;
mod desktop_app;
mod design;
mod design_cli;
mod design_import;
mod dev_install;
mod launcher_watch;
mod legacy_history;
mod doctor_cli;
mod environment_cli;
mod codex_managed;
mod environment_id;
mod forge_urls;
mod feedback_cli;
mod install_cli;
mod mcp_client;
mod mcp_server;
mod migrations;
mod auto_router;
mod model_router;
mod model_selection;
mod orchestration_replay;
mod observability;
mod ownership;
mod peer_names;
mod policy_cli;
mod preflight;
mod project_cli;
mod project_scripts;
mod project_coordination;
mod provider_run;
mod provider_jobs;
mod provider_status;
#[cfg(target_os = "linux")]
mod process_proxy;
mod serve;
mod serve_port;
mod service_cli;
mod service_state;
mod service_trial;
mod service_update;
mod service_version;
mod session_authority;
mod skills;
mod skills_cli;
mod skills_mcp;
mod sqlite_checkpoint;
mod sqlite_worker;
mod sqlite_writer;
mod ssh_port;
mod theme_cli;
mod thread_cli;
mod thread_history;
mod trace_cli;
mod triage_cli;
mod workflow_cli;
mod workflow_host;
mod workspace_lease;
mod worktree_setup;

use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().collect();
    if let [command, args @ ..] = &argv[1..]
        && command == "__managed-chatgpt-token"
    {
        return codex_managed::helper(args);
    }
    service_update::load_context();
    if let [command, args @ ..] = &argv[1..]
        && command == "__skills-mcp"
    {
        let [dir] = args else {
            return ExitCode::FAILURE;
        };
        let dir = std::path::Path::new(dir);
        if !dir.is_absolute() {
            return ExitCode::FAILURE;
        }
        return match skills_mcp::run(dir) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Skill MCP: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if let [command, dir, run] = &argv[1..]
        && command == "__deliver-files-mcp"
    {
        return match run.to_str().and_then(|run| serve::attachments::delivery::run(dir.as_ref(), run).ok()) {
            Some(()) => ExitCode::SUCCESS,
            None => ExitCode::FAILURE,
        };
    }
    if let [command, path, extension] = &argv[1..]
        && command == "__document-text"
    {
        return serve::attachments::extract_document_text(path.as_ref(), extension);
    }
    if let Some(code) = dev_install::dispatch(&argv[1..]) {
        return code;
    }
    if let Some(code) = mcp_client::dispatch(&argv[1..]) {
        return code;
    }
    #[cfg(target_os = "linux")]
    if let [command, cwd, program, args @ ..] = &argv[1..]
        && command == "__claude-watch-exec"
    {
        return claude_watch::run(cwd, program, args);
    }
    if let Some(log) = std::env::var_os("RUST_ANYTHING_FALLBACK_LOG") {
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log);
    }
    if let [command, file] = &argv[1..] {
        if command == "__hold-ownership" || command == "__probe-ownership" {
            return ownership::run(std::path::Path::new(file), command == "__probe-ownership");
        }
    }
    #[cfg(target_os = "linux")]
    if matches!(&argv[1..], [command] if command == "__process-launcher") {
        return match process_proxy::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Process launcher: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if let [command, file, role, timeout @ ..] = &argv[1..]
        && command == "__sqlite-worker"
    {
        let timeout = match timeout {
            [] => 5000,
            [value] => match value.to_str().and_then(|value| value.parse::<u32>().ok()) {
                Some(value) => value,
                None => return ExitCode::FAILURE,
            },
            _ => return ExitCode::FAILURE,
        };
        return sqlite_worker::run(std::path::Path::new(file), role, timeout);
    }
    if let [command, executable, real] = &argv[1..]
        && command == "__codex-local-install"
    {
        print!(
            "{}",
            codex_install::inspect(executable.as_ref(), real.as_ref())
        );
        return ExitCode::SUCCESS;
    }
    if let Some(code) = serve_port::dispatch(&argv[1..]) {
        return code;
    }
    if let [command, file] = &argv[1..]
        && command == "__peer-link-names"
    {
        return peer_names::print(std::path::Path::new(file));
    }
    if let Some(code) = preflight::dispatch(&argv[1..]) {
        return code;
    }
    if let [command, source, destination] = &argv[1..]
        && command == "__snapshot-v1-database"
    {
        return migrations::snapshot(
            std::path::Path::new(source),
            std::path::Path::new(destination),
        );
    }
    if let [command, file] = &argv[1..]
        && command == "__recorded-migrations"
    {
        return migrations::print(std::path::Path::new(file));
    }
    if let [command, file, id] = &argv[1..]
        && command == "__apply-schema-migration"
    {
        return migrations::apply(std::path::Path::new(file), id);
    }
    if let [command, file, through, mode] = &argv[1..]
        && command == "__migrate-database"
    {
        return migrations::startup::dispatch(std::path::Path::new(file), through, mode);
    }
    if let [command, file] = &argv[1..]
        && command == "__schema-migration-worker"
    {
        return match migrations::worker(std::path::Path::new(file)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Schema migration worker: {error}");
                ExitCode::FAILURE
            }
        };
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
    if let [command, local_url, serve_port, enabled] = &argv[1..]
        && command == "__tailscale-endpoints"
    {
        return serve::tailscale::desktop::print(local_url, serve_port, enabled);
    }
    if let Some(code) = ssh_port::dispatch(&argv[1..]) {
        return code;
    }
    if let [command, args @ ..] = &argv[1..]
        && command == "skills"
    {
        return match run_skills(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(result) = design_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = clean_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = connect_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(help) = cli::help(&argv[1..]) {
        print!("{help}");
        return ExitCode::SUCCESS;
    }
    if let Some(script) = cli::completions(&argv[1..]) {
        print!("{script}");
        return ExitCode::SUCCESS;
    }
    if let Some(code) = cli::invalid_serve_flag(&argv[1..]) {
        return code;
    }
    if is_version_request(&argv[1..]) {
        println!("t3 v{}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if let Some(result) = install_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = service_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = feedback_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = browser_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = doctor_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = environment_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = auth_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = desktop_app::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = project_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = policy_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = theme_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = thread_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = workflow_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = triage_cli::dispatch(&argv[1..]) {
        return result;
    }
    if let Some(result) = trace_cli::dispatch(&argv[1..]) {
        return result;
    }
    if argv.get(1).and_then(|a| a.to_str()) == Some("connect") {
        return cli::emit_usage_error(
            "connect",
            "T3 Connect commands are unavailable: this build is missing T3 Connect public configuration.",
        );
    }
    if let Some(result) = serve::dispatch(&argv[1..]) {
        return result;
    }
    match argv.get(1).and_then(|a| a.to_str()) {
        None => return serve::start(&[], true),
        Some("start") => return serve::start(&argv[2..], true),
        Some(word) if word.starts_with('-') && word != "--attach" => {
            return serve::start(&argv[1..], true);
        }
        Some(word) if !cli::known_command(word) => {
            if word == "."
                || word == ".."
                || word == "~"
                || word.contains(['/', '\\'])
                || std::path::Path::new(word).is_dir()
            {
                return serve::start(&argv[1..], true);
            }
            let word = serde_json::to_string(word).unwrap();
            eprintln!(
                "\nERROR\n  Unknown command {word}. Use \"t3 --help\" for commands or an explicit path such as \"t3 ./my-project\" for a new directory."
            );
            return ExitCode::FAILURE;
        }
        _ => (),
    }
    eprintln!("This invocation is not implemented in the standalone Rust t3 CLI.");
    ExitCode::FAILURE
}

fn run_skills(args: &[OsString]) -> Result<(), String> {
    let (base, args) = match args {
        [flag, dir, rest @ ..] if flag == "--base-dir" && !dir.is_empty() => {
            (Some(dir.clone()), rest)
        }
        [flag, ..] if flag == "--base-dir" => return Err("Missing value for --base-dir".into()),
        _ => (None, args),
    };
    let state = serve::skills_state_dir(base).map_err(|error| error.to_string())?;
    let args = args
        .iter()
        .map(|arg| arg.clone().into_string().map_err(|_| "Invalid skills argument"))
        .collect::<Result<Vec<_>, _>>()?;
    skills_cli::run(&state, &args)
}

fn is_version_request(args: &[OsString]) -> bool {
    let mut remaining = args.iter().peekable();
    let mut command = Vec::new();
    let mut version = false;
    while let Some(arg) = remaining.next() {
        let Some(arg) = arg.to_str() else {
            return false;
        };
        match arg {
            "--version" | "-v" | "--version=true" if !version => version = true,
            "--log-level"
                if remaining.peek().and_then(|level| level.to_str())
                    .is_some_and(|level| !level.starts_with('-')) =>
            {
                remaining.next();
            }
            option if option.starts_with("--log-level=") => (),
            option if option.starts_with('-') => return false,
            word if !version => command.push(word),
            _ => return false,
        }
    }
    version && (command.is_empty() || cli::known_command(&command.join(" ")))
}
