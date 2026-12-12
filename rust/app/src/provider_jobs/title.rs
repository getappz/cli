pub(super) mod regeneration;

use super::*;
use crate::provider_run::title_launch as launch;
use std::{
    io::Read,
    process::{Command, Stdio},
    time::Instant,
};

pub(super) fn begin(tx: &Transaction, tid: &str, rid: &str, at: &str) -> Result<()> {
    let raw: String = tx.query_row(
        "UPDATE orchestration_v2_projection_threads
         SET payload_json=json_set(payload_json,'$.titleRegeneration',json_object('requestId',?2,'startedAt',?3))
         WHERE thread_id=?1 RETURNING payload_json",
        params![tid, rid, at], |row| row.get(0),
    )?;
    projection::event(
        tx,
        tid,
        None,
        "thread.metadata-updated",
        &serde_json::from_str(&raw)?,
        at,
    )
}

pub(super) fn run(dir: &Path, tid: &str, rid: &str, stop: &AtomicBool) -> Result<()> {
    let db = open(dir)?;
    let row: Option<(String, String, String, String, String)> = db.query_row(
        "SELECT t.title,p.project_id,p.title,coalesce(json_extract(t.payload_json,'$.worktreePath'),p.workspace_root),
                m.payload_json
         FROM orchestration_v2_projection_threads t
         JOIN projection_projects p ON p.project_id=t.project_id
         JOIN orchestration_v2_projection_runs r ON r.thread_id=t.thread_id
         JOIN orchestration_v2_projection_messages m ON m.message_id=(
             SELECT message_id FROM orchestration_v2_projection_messages
             WHERE run_id=r.run_id AND role='user' ORDER BY created_at,rowid LIMIT 1
         )
         WHERE t.thread_id=?1 AND r.run_id=?2
           AND json_extract(t.payload_json,'$.titleRegeneration.requestId')=?2
           AND t.archived_at IS NULL AND t.deleted_at IS NULL AND p.archived_at IS NULL AND p.deleted_at IS NULL",
        params![tid, rid], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
    ).optional()?;
    let Some((seed, project, project_title, cwd, raw)) = row else {
        return Ok(());
    };
    let message: Value = serde_json::from_str(&raw)?;
    let generated = generate(
        dir,
        &project,
        Path::new(&cwd),
        &|instructions| initial_prompt(dir, tid, &project_title, instructions, &message),
        stop,
    );
    let generated = generated.map_err(|error| error.to_string());
    let (tid_owned, rid_owned) = (tid.to_owned(), rid.to_owned());
    let writer = SqliteWriter::for_dir(dir)?;
    let changed = retry_busy(stop, || {
        let (tid, rid, seed, generated) = (tid_owned.clone(), rid_owned.clone(), seed.clone(), generated.clone());
        writer.write(move |tx| finish(tx, &tid, &rid, &seed, generated))
    })?;
    if changed {
        publish_projection(tid);
    }
    Ok(())
}

/// Records the outcome unless the thread was renamed or regenerated in the meantime.
fn finish(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    seed: &str,
    generated: std::result::Result<String, String>,
) -> Result<bool> {
    let at = now();
    let (new_title, outcome) = match generated {
        Ok(title) if title != "New thread" && title != seed => (
            title,
            json!({"requestId":rid,"status":"renamed","completedAt":at}),
        ),
        Ok(_) => (
            seed.to_owned(),
            json!({"requestId":rid,"status":"unchanged","completedAt":at}),
        ),
        Err(message) => (
            seed.to_owned(),
            json!({"requestId":rid,"status":"failed","completedAt":at,"message":message}),
        ),
    };
    let raw: Option<String> = tx.query_row(
        "UPDATE orchestration_v2_projection_threads SET title=?3,updated_at=?4,
           payload_json=json_set(payload_json,'$.title',?3,'$.updatedAt',?4,'$.titleRegeneration',NULL,'$.lastTitleRegeneration',json(?5))
         WHERE thread_id=?1 AND json_extract(payload_json,'$.titleRegeneration.requestId')=?2 AND title=?6
           AND archived_at IS NULL AND deleted_at IS NULL RETURNING payload_json",
        params![tid, rid, new_title, at, outcome.to_string(), seed], |row| row.get(0),
    ).optional()?;
    let Some(raw) = raw else {
        return Ok(false);
    };
    projection::event(
        tx,
        tid,
        None,
        "thread.metadata-updated",
        &serde_json::from_str(&raw)?,
        &at,
    )?;
    Ok(true)
}

/// The first title's prompt and images, from the message that started the thread.
fn initial_prompt(
    dir: &Path,
    tid: &str,
    project_title: &str,
    instructions: &str,
    message: &Value,
) -> Result<(String, Vec<PathBuf>)> {
    let attachments = message["attachments"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let text = message["text"].as_str().unwrap_or("").to_owned();
    let (text, images) = provider_inputs(dir, tid, text, attachments, None)?;
    let text = &text[..text.floor_char_boundary(text.len().min(32 * 1024))];
    let prompt = format!(
        "Generate a short thread title describing the subject and outcome of the request. Return a compact phrase. Avoid repeating the project name, claiming completion, or copying the opening sentence.

Project: {project_title}
Title instructions: {instructions}

User request:
{text}"
    );
    Ok((prompt, images))
}

/// Builds the prompt and its images from the title instructions.
type Prompt<'a> = &'a dyn Fn(&str) -> Result<(String, Vec<PathBuf>)>;

fn generate(
    dir: &Path,
    project: &str,
    cwd: &Path,
    request: Prompt,
    stop: &AtomicBool,
) -> Result<String> {
    parse_title(&generate_json(
        dir, project, cwd, request, SCHEMA, false, stop,
    )?)
}

/// Asks the source control writer for a JSON object matching `schema`.
pub(crate) fn write_source_control_text(
    dir: &Path,
    project: &str,
    cwd: &Path,
    prompt: &str,
    schema: &str,
) -> Result<Value> {
    let request = |_: &str| Ok((prompt.to_owned(), Vec::new()));
    let stop = AtomicBool::new(false);
    generate_json(dir, project, cwd, &request, schema, true, &stop)
}

/// Asks the text generation model for a JSON object matching `schema`. `writer` prefers the
/// source control writer's model, and takes only the CLIs that enforce a schema.
fn generate_json(
    dir: &Path,
    project: &str,
    cwd: &Path,
    request: Prompt,
    schema: &str,
    writer: bool,
    stop: &AtomicBool,
) -> Result<Value> {
    if crate::policy_cli::installed_policy()?.is_some() {
        return Err("Managed title generation is unavailable".into());
    }
    let config = settings(dir)?;
    let overrides = &config["projectSettingsOverrides"][project];
    let defaults: Value = serde_json::from_str(include_str!("../policy/defaults.json"))?;
    let chosen = writer
        .then(|| {
            Some(&overrides["sourceControlWriterModelSelection"])
                .filter(|selection| !selection.is_null())
                .unwrap_or(&config["sourceControlWriterModelSelection"])
        })
        .filter(|selection| !selection.is_null());
    // An unusable writer leaves the text generation model in charge.
    let written = chosen.and_then(|chosen| {
        let mut config = config.clone();
        config["textGenerationModelSelection"] = chosen.clone();
        let mut overrides = overrides.clone();
        if overrides.is_object() {
            overrides["textGenerationModelSelection"] = chosen.clone();
        }
        select_provider(dir, &config, &overrides, &defaults)
            .ok()
            .filter(|(selection, ..)| selection == chosen)
    });
    let (selection, driver, launch) = match written {
        Some(written) => written,
        None => select_provider(dir, &config, overrides, &defaults)?,
    };
    if writer && !matches!(driver, "codex" | "claudeAgent") {
        return Err("This server writes commit messages with Codex or Claude only".into());
    }
    let limit = Duration::from_secs(if writer { 180 } else { 60 });
    let selection = &selection;
    let instance = selection["instanceId"]
        .as_str()
        .ok_or("Missing title provider")?;
    // Text generation waits for an update of the instance's installation, as in Node.
    let _running = crate::provider_status::update::enter(instance);
    let model = selection["model"].as_str().ok_or("Missing title model")?;
    let effort = model_option(selection, "reasoningEffort").unwrap_or("low");
    let instructions = overrides["threadTitleInstructions"]
        .as_str()
        .or_else(|| config["threadTitleInstructions"].as_str())
        .unwrap_or("");
    let (prompt, images) = request(instructions)?;
    let command = || launch.command();
    if driver == "opencode" {
        return Ok(provider_run::opencode_title::generate(
            command(),
            cwd,
            &launch.config,
            selection,
            &structured_prompt(&prompt),
            &images,
            stop,
        )?);
    }
    if driver == "muse" {
        return Ok(provider_run::muse_title::generate(
            command(),
            model,
            effort,
            &structured_prompt(&prompt),
            stop,
        )?);
    }
    if driver == "pi" {
        let json = provider_run::pi_title::generate(
            command(),
            &launch.args,
            cwd,
            model,
            model_option(selection, "thinking"),
            &prompt,
            stop,
        )?;
        return Ok(json);
    }
    if driver == "antigravity" {
        let json = provider_run::antigravity::generate_title(
            dir, instance, &launch, selection, model, &prompt, stop,
        )?;
        return Ok(json);
    }
    let temp = tempfile::tempdir()?;
    let schema_file = temp.path().join("schema.json");
    let input = temp.path().join("prompt");
    let output = temp.path().join("title.json");
    let listed = temp.path().join("mcp.json");
    fs::write(&schema_file, schema)?;
    if driver == "claudeAgent" && !images.is_empty() {
        fs::write(
            &input,
            provider_run::claude_input::encode(&prompt, &images)?,
        )?;
    } else {
        fs::write(&input, &prompt)?;
    }
    let cli_command = || {
        let mut command = command();
        command
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    };
    if driver == "claudeAgent" {
        let mut exec = cli_command();
        exec.args([
            "--print",
            "--json-schema",
            schema,
            "--tools",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-session-persistence",
            "--permission-mode",
            "dontAsk",
            "--settings",
            r#"{"disableAllHooks":true}"#,
        ]);
        if model != "default" {
            exec.args(["--model", model]);
        }
        if let Some(effort) = model_option(selection, "effort") {
            exec.args(["--effort", effort]);
        }
        if images.is_empty() {
            exec.args(["--output-format", "json"]);
        } else {
            exec.args([
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
            ]);
        }
        wait(
            exec.stdin(fs::File::open(input)?)
                .stdout(fs::File::create(&output)?),
            stop,
            limit,
        )?;
        let stdout = read(&output)?;
        let envelope: Value = serde_json::from_str(
            stdout
                .trim()
                .lines()
                .last()
                .ok_or("Claude returned no text")?,
        )?;
        if envelope["is_error"] == true {
            return Err("Claude text generation failed".into());
        }
        return Ok(envelope["structured_output"].clone());
    }
    const DISABLE_EXTENSIONS: &[&str] = &[
        "-c",
        "features.plugins=false",
        "-c",
        "features.apps=false",
        "-c",
        "features.connectors=false",
        "-c",
        "features.hooks=false",
        "-c",
        "features.codex_hooks=false",
    ];
    // Fail closed when installed MCP servers cannot be enumerated.
    wait(
        cli_command()
            .args(DISABLE_EXTENSIONS)
            .args(&launch.args)
            .args(["mcp", "list", "--json"])
            .stdout(fs::File::create(&listed)?),
        stop,
        Duration::from_secs(10),
    )?;
    let names: Vec<Value> = serde_json::from_str(&read(&listed)?)?;
    let overrides: Vec<_> = names
        .iter()
        .map(|server| {
            let name = server["name"]
                .as_str()
                .ok_or("Invalid Codex MCP server name")?;
            Ok(format!(
                "{}={{enabled=false}}",
                serde_json::to_string(name)?
            ))
        })
        .collect::<Result<_>>()?;
    let mut exec = cli_command();
    exec.arg("exec")
        .args(DISABLE_EXTENSIONS)
        .args(&launch.args)
        .args(["-c", &format!("mcp_servers={{{}}}", overrides.join(","))])
        .args([
            "-c",
            r#"approval_policy="never""#,
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--model",
            model,
            "-c",
            &format!(r#"model_reasoning_effort="{effort}""#),
        ])
        .arg("--output-schema")
        .arg(schema_file)
        .arg("--output-last-message")
        .arg(&output);
    for image in images {
        exec.arg("--image").arg(image);
    }
    wait(
        exec.arg("-").stdin(fs::File::open(input)?),
        stop,
        limit,
    )?;
    Ok(serde_json::from_str(&read(&output)?)?)
}

fn select_provider(
    dir: &Path,
    config: &Value,
    project: &Value,
    defaults: &Value,
) -> Result<(Value, &'static str, launch::Launch)> {
    const DRIVERS: &[(&str, &str)] = &[
        ("codex", "gpt-6-luna"),
        ("claudeAgent", "claude-haiku-5-5"),
        ("pi", "default"),
        ("antigravity", "antigravity-default"),
        ("muse", "default"),
    ];
    let instances = &config["providerInstances"];
    let resolve = |selection: &Value| -> Result<(&'static str, launch::Launch)> {
        let instance = selection["instanceId"]
            .as_str()
            .ok_or("Missing title provider")?;
        selection["model"]
            .as_str()
            .filter(|model| provider_run::valid_model(model))
            .ok_or("Invalid title model")?;
        if project["providerInstances"][instance]["enabled"] == false {
            return Err("Title provider is disabled for this project".into());
        }
        let item = &instances[instance];
        let kind = item["driver"].as_str().unwrap_or(instance);
        let cfg = &item["config"];
        // Check this first: preparing a launch can unlock a vault.
        let enabled = item["enabled"]
            .as_bool()
            .or_else(|| cfg["enabled"].as_bool());
        match kind {
            "opencode" if enabled != Some(true) => {
                return Err("OpenCode title provider is disabled".into());
            }
            "muse" if enabled != Some(true) => {
                return Err("Muse title provider is disabled".into());
            }
            "pi" if item["enabled"] == false || cfg["enabled"] == false => {
                return Err("Pi title provider is disabled".into());
            }
            _ => {}
        }
        if kind == "opencode" {
            let mut launch = launch::Launch::new(dir, instance, kind, item)?;
            provider_run::opencode_title::model(&selection["model"])?;
            let (endpoint, _) = provider_run::opencode_title::connection_settings(&launch.config)?;
            if endpoint.is_none() {
                launch.executable =
                    launch.binary(Provider::OpenCode, configured_executable(cfg, "opencode"))?;
            }
            return Ok(("opencode", launch));
        }
        if kind == "muse" {
            let mut launch = launch::Launch::new(dir, instance, kind, item)?;
            launch.executable =
                launch.binary(Provider::Muse, configured_executable(cfg, "muse"))?;
            return Ok(("muse", launch));
        }
        if kind == "pi" {
            let mut launch = launch::Launch::new(dir, instance, kind, item)?;
            launch.configure_pi(configured_executable(cfg, "pi"))?;
            launch.args = provider_run::pi_title::launch_args(&cfg["launchArgs"])?;
            return Ok(("pi", launch));
        }
        let (provider, executable) = super::driver(config, instance)?;
        if !matches!(
            provider,
            Provider::Codex | Provider::Claude | Provider::Antigravity
        ) {
            return Err("The configured provider has no dedicated title adapter".into());
        }
        let mut launch = launch::Launch::new(dir, instance, kind, item)?;
        if provider == Provider::Codex && crate::codex_managed::managed(item) {
            launch.managed_codex(dir, instance, item)?;
        } else if provider == Provider::Antigravity {
            launch.executable = cfg["binaryPath"].as_str().unwrap_or("").into();
            crate::provider_status::antigravity_executable(
                dir.parent().unwrap_or(dir),
                &launch.executable.to_string_lossy(),
                &launch.environment,
            )?;
        } else {
            launch.executable = launch.binary(provider, &executable)?;
        }
        Ok((provider.driver(), launch))
    };
    let project_selection = &project["textGenerationModelSelection"];
    let environment = config
        .get("textGenerationModelSelection")
        .filter(|v| !v.is_null())
        .unwrap_or(&defaults["textGenerationModelSelection"]);
    // An explicit managed selection must never use another provider's credentials.
    let managed = |selection: &Value| {
        let id = selection["instanceId"].as_str().unwrap_or_default();
        let item = &instances[id];
        item["driver"].as_str().unwrap_or(id) == "codex" && crate::codex_managed::managed(item)
    };
    if !project_selection.is_null() {
        match resolve(project_selection) {
            Ok((driver, path)) => return Ok((project_selection.clone(), driver, path)),
            Err(error) if managed(project_selection) => return Err(error),
            Err(_) => {}
        }
    }
    let rejection = match resolve(environment) {
        Ok((driver, path)) => return Ok((environment.clone(), driver, path)),
        Err(error) if managed(environment) => return Err(error),
        Err(error) => error,
    };
    let rejected = if project_selection.is_null() {
        environment
    } else {
        project_selection
    };
    let configured = instances
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(instance, item)| {
            let kind = item["driver"].as_str()?;
            let (_, model) = DRIVERS.iter().find(|(driver, _)| *driver == kind)?;
            Some((instance.as_str(), *model))
        });
    let candidates = DRIVERS.iter().copied().chain(configured);
    for same_instance in [false, true] {
        for (instance, model) in candidates.clone() {
            if (rejected["instanceId"] == instance) != same_instance {
                continue;
            }
            let selection = json!({"instanceId": instance, "model": model});
            if let Ok((driver, path)) = resolve(&selection) {
                return Ok((selection, driver, path));
            }
        }
    }
    Err(rejection)
}

fn configured_executable<'a>(config: &'a Value, default: &'a str) -> &'a Path {
    Path::new(
        config["binaryPath"]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(default),
    )
}

const SCHEMA: &str = r#"{"type":"object","properties":{"title":{"type":"string"}},"required":["title"],"additionalProperties":false}"#;

fn structured_prompt(prompt: &str) -> String {
    format!(
        "{prompt}\n\nReturn only a JSON object matching this schema, with no markdown fences. Do not use tools or ask questions.\n{SCHEMA}"
    )
}

/// Node's `sanitizeThreadTitle`.
fn parse_title(payload: &Value) -> Result<String> {
    let raw = payload["title"]
        .as_str()
        .ok_or("The provider returned an invalid thread title")?;
    // Unwrap a JSON-formatted title before truncation can cut off the closing brace.
    let decoded: Option<Value> = serde_json::from_str(raw.trim()).ok();
    let raw = decoded
        .as_ref()
        .and_then(|value| value["title"].as_str())
        .unwrap_or(raw);
    let mut line = raw.trim().split('\n').next().unwrap_or("").trim();
    for quote in ['\'', '"', '`'] {
        if let Some(inner) = line
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
            .filter(|inner| !inner.contains(quote))
        {
            line = inner;
            break;
        }
    }
    let title = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        return Ok("New thread".into());
    }
    if title.to_lowercase() == "title" {
        return Err("The model returned the placeholder title \"title\".".into());
    }
    if title.encode_utf16().count() <= 120 {
        return Ok(title);
    }
    let mut used = 0;
    let head: String = title
        .chars()
        .take_while(|character| {
            used += character.len_utf16();
            used <= 117
        })
        .collect();
    Ok(format!("{}...", head.trim_end()))
}

fn read(path: &Path) -> Result<String> {
    let mut text = String::new();
    fs::File::open(path)?
        .take(64 * 1024)
        .read_to_string(&mut text)?;
    Ok(text)
}

fn wait(command: &mut Command, stop: &AtomicBool, timeout: Duration) -> Result<()> {
    let mut process = provider_run::Tree::new(command)?;
    let deadline = Instant::now() + timeout;
    while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
        if let Some(status) = process.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err("Title generation command failed".into())
            };
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err("Title generation was stopped or timed out".into())
}
