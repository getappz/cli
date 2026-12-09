use crate::policy_cli::{alive, expand, home};
use serde_json::Value;
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    time::SystemTime,
};

const AGENTS: [(&str, &str, &str, &str, &str); 3] = [
    (
        "claude",
        "claude",
        "Claude Code",
        "CLAUDE_CONFIG_DIR",
        ".claude",
    ),
    ("codex", "codex", "Codex", "CODEX_HOME", ".codex"),
    (
        "antigravity",
        "agy",
        "Antigravity",
        "GEMINI_HOME",
        ".gemini",
    ),
];
fn command_path(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .filter(|p| !p.as_os_str().is_empty())
        .find_map(|dir| {
            let path = dir.join(format!("{name}{}", env::consts::EXE_SUFFIX));
            let meta = path.metadata().ok()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 == 0 {
                    return None;
                }
            }
            if !meta.is_file() {
                return None;
            }
            std::path::absolute(path).ok()
        })
}
fn server_description(path: &Path) -> String {
    let state = fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    if let Some(s) = state
        && let (Some(pid), Some(origin)) = (
            s["pid"].as_u64().and_then(|p| u32::try_from(p).ok()),
            s["origin"].as_str(),
        )
    {
        let version = s["serverVersion"]
            .as_str()
            .map(|s| format!("version {s}"))
            .unwrap_or_else(|| "version not recorded".into());
        return if alive(pid) {
            format!("running (pid {pid}, {origin}, {version})")
        } else {
            format!(
                "not running (state file is stale: pid {pid} is dead; last origin {origin}, {version})"
            )
        };
    }
    "not running (no server-runtime.json; the server may never have started here)".into()
}
pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "triage" {
        return None;
    }
    Some(match run(&args[1..]) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    })
}
fn run(args: &[OsString]) -> Result<u8, Box<dyn std::error::Error>> {
    let mut selected = None;
    let mut model = None;
    let mut base = env::var("T3CODE_HOME").ok();
    let mut args = args.iter();
    while let Some(opt) = args.next() {
        let opt = opt.to_str().ok_or("Invalid option encoding")?;
        let (key, v) = opt
            .split_once('=')
            .map_or((opt, None), |(k, v)| (k, Some(v)));
        let v = v
            .or_else(|| args.next()?.to_str())
            .ok_or_else(|| format!("Missing value for {key}"))?;
        match key {
            "--base-dir" => base = Some(v.to_owned()),
            "--agent" if AGENTS.iter().any(|a| a.0 == v) => selected = Some(v),
            "--model" => model = Some(v),
            _ => return Err(format!("Invalid triage option {key}.").into()),
        }
    }
    let base = std::path::absolute(
        base.filter(|s| !s.trim().is_empty())
            .map(|s| expand(s.trim()))
            .unwrap_or_else(|| home().join(".appz")),
    )?;
    let state = base.join("userdata");
    let triage = state.join("triage");
    fs::create_dir_all(&triage)?;
    let (session, at) = loop {
        let at = chrono::DateTime::<chrono::Utc>::from(SystemTime::now())
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let dir = triage.join(at.replace([':', '.'], "-"));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => break (dir, at),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                std::thread::sleep(std::time::Duration::from_millis(1))
            }
            Err(e) => return Err(e.into()),
        }
    };
    let context = session.join("context.md");
    let playbook = session.join("triage-playbook.md");
    let template = include_str!("../data/triage-context.md");
    let server = server_description(&state.join("server-runtime.json"));
    let mut context_text = String::new();
    for line in template.lines() {
        if let Some((prefix, relative)) = line.split_once("{home}/") {
            context_text.push_str(&format!(
                "{prefix}{}",
                base.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
                    .display()
            ));
        } else {
            context_text.push_str(
                &line
                    .replace("{at}", &at)
                    .replace(
                        "{os}",
                        &format!("{} {}", env::consts::OS, env::consts::ARCH),
                    )
                    .replace("{version}", env!("CARGO_PKG_VERSION"))
                    .replace("{entry}", "t3 triage")
                    .replace("{server}", &server),
            );
        }
        context_text.push('\n');
    }
    fs::write(&context, context_text)?;
    fs::write(
        &playbook,
        include_str!("../data/triage-prompt.md").replace("{context}", &context.to_string_lossy()),
    )?;
    let available = AGENTS
        .iter()
        .filter_map(|a| Some((a, command_path(a.1)?)))
        .collect::<Vec<_>>();
    let files = format!(
        "The triage prompt and machine context were written to:\n  {}\n  {}",
        playbook.display(),
        context.display()
    );
    let choice = if let Some(name) = selected {
        available.iter().find(|(a, _)| a.0 == name).ok_or_else(|| {
            format!(
                "`{}` is not installed or was not found on PATH.",
                AGENTS.iter().find(|a| a.0 == name).unwrap().1
            )
        })?
    } else {
        match available.as_slice() {
            [] => {
                println!(
                    "No supported agent CLI (claude, codex, agy) was found on this machine.\n\n{files}\n\nPaste the prompt file into any coding agent to run triage by hand."
                );
                return Ok(0);
            }
            [only] => only,
            many => {
                if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                    return Err("Multiple supported agent CLIs are installed and there is no terminal to ask which to use. Re-run with --agent claude, --agent codex, or --agent antigravity.".into());
                }
                loop {
                    println!("Run triage with:");
                    for (i, (a, _)) in many.iter().enumerate() {
                        println!("  [{}] {}", i + 1, a.2)
                    }
                    print!("> ");
                    io::stdout().flush()?;
                    let mut line = String::new();
                    if io::stdin().read_line(&mut line)? == 0 {
                        println!("\nNo agent started.");
                        return Ok(0);
                    }
                    if let Some((_, chosen)) = many.iter().enumerate().find(|(i, (a, _))| {
                        line.trim() == (i + 1).to_string() || line.trim().eq_ignore_ascii_case(a.0)
                    }) {
                        break chosen;
                    }
                }
            }
        }
    };
    let (agent, exe) = choice;
    let prompt = format!(
        "Read the file \"{}\" and follow its instructions exactly: it is your Appz Studio triage playbook, and it starts with asking the user what went wrong.",
        playbook.display()
    );
    let mut cmd = Command::new(exe);
    cmd.current_dir(session);
    if let Some(model) = model {
        cmd.args(["--model", model]);
    }
    if agent.0 == "antigravity" {
        cmd.arg("--prompt-interactive");
    }
    println!("Starting {}. It will ask what went wrong.\n", agent.2);
    let code = cmd.arg(&prompt).status()?.code().unwrap_or(1);
    if code != 0 {
        let state = env::var_os(agent.3)
            .filter(|x| !x.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(agent.4));
        println!(
            "\n{} exited with code {code}.\n\n{} keeps its state in {}.\nIf that drive is out of space, free some up or set {} to a folder on another drive.\n\n{files}\n\nTo retry, start `{}` yourself with any flags it suggested, or use any coding agent, and give it this prompt:\n{prompt}",
            agent.2,
            agent.2,
            state.display(),
            agent.3,
            agent.1
        );
    }
    Ok(u8::try_from(code).unwrap_or(1))
}
