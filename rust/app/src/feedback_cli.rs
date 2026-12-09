use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{env, ffi::OsString, fs, path::Path, process::ExitCode};

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let [command, flags @ ..] = args else {
        return None;
    };
    if command != "feedback" {
        return None;
    }
    let result = match flags.split_first() {
        Some((action, rest)) if action == "list" => list(rest),
        _ => submit(flags),
    };
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    })
}

fn submit(flags: &[OsString]) -> Result<(), String> {
    let mut base = None;
    let mut input = json!({"workaround":""});
    let mut flags = flags.iter();
    while let Some(arg) = flags.next() {
        let arg = arg.to_str().ok_or("Invalid CLI option")?;
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        if !matches!(
            key,
            "--base-dir" | "--kind" | "--subject" | "--expected" | "--actual" | "--workaround"
        ) {
            return Err(format!("Unrecognized option {key}"));
        }
        let val = inline
            .or_else(|| flags.next()?.to_str())
            .ok_or_else(|| format!("Missing value for flag {key}"))?;
        if key == "--base-dir" {
            base = Some(val)
        } else {
            input[&key[2..]] = val.into();
        }
    }
    for key in ["kind", "subject", "expected", "actual"] {
        if !input[key].is_string() {
            return Err(format!("Missing required flag --{key}"));
        }
    }
    if !matches!(
        input["kind"].as_str(),
        Some("bug" | "confusing" | "missing_capability" | "wrong_docs" | "other")
    ) {
        return Err("Invalid feedback kind.".into());
    }
    let mut client = crate::mcp_client::Client::local(base, "t3 feedback cli")?;
    let result = client.tool("t3_feedback", input).map_err(|e| {
        if e.contains("Tool 't3_feedback' not found") {
            "Agent feedback is off. Turn it on in Appz Studio under Settings > Labs, then try again."
                .into()
        } else {
            e
        }
    })?;
    println!("{result}");
    Ok(())
}

fn list(flags: &[OsString]) -> Result<(), String> {
    let mut base = None;
    let mut dev = env::var("VITE_DEV_SERVER_URL").ok();
    let mut as_json = false;
    let mut flags = flags.iter();
    while let Some(arg) = flags.next() {
        let arg = arg.to_str().ok_or("Invalid CLI option")?;
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        match key {
            "--base-dir" | "--dev-url" => {
                let v = inline
                    .or_else(|| flags.next()?.to_str())
                    .ok_or_else(|| format!("Missing value for flag {key}"))?;
                if key == "--base-dir" {
                    base = Some(v)
                } else {
                    dev = Some(v.into())
                }
            }
            "--json" => {
                as_json = match inline {
                    None | Some("true") => true,
                    Some("false") => false,
                    _ => return Err("Invalid value for flag --json".into()),
                }
            }
            _ => return Err(format!("Unrecognized option {arg}")),
        }
    }
    if let Some(url) = &dev {
        url::Url::parse(url).map_err(|e| e.to_string())?;
    }
    let base = base
        .map(str::to_owned)
        .or_else(|| env::var("T3CODE_HOME").ok())
        .filter(|s| !s.trim().is_empty());
    let development = dev.is_some() && base.is_none();
    let base = base
        .map(|s| crate::policy_cli::expand(s.trim()))
        .unwrap_or_else(|| crate::policy_cli::home().join(".appz"));
    let dir = base.join(if development { "dev" } else { "userdata" });
    let settings = fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|s| crate::theme_cli::parse_settings(&s))
        .unwrap_or(Value::Null);
    let policy = crate::policy_cli::installed_policy()?
        .map(|(_, p)| p)
        .unwrap_or(Value::Null);
    let mut mode = "off";
    for locked in [false, true] {
        for key in ["agentFeedback", "agentFeedback.mode"] {
            let rule = &policy["settings"][key];
            if (rule["locked"] == true) == locked {
                let v = &rule["value"];
                if let Some(value) = v.as_str().or_else(|| v["mode"].as_str()) {
                    mode = value
                }
            }
        }
        if !locked && let Some(s) = settings["agentFeedback"]["mode"].as_str() {
            mode = s;
        }
    }
    if !matches!(mode, "auto" | "on-request") {
        return Err(
            "Agent feedback is off. Turn it on in Appz Studio under Settings > Labs, then try again."
                .into(),
        );
    }
    let rows = reports(&dir.join("statev2.sqlite")).map_err(
        |_| "Could not read this machine's feedback reports: Could not save agent feedback.",
    )?;
    if as_json {
        println!("{}", serde_json::to_string(&rows).unwrap());
        return Ok(());
    }
    for row in rows {
        let text = |k: &str| row[k].as_str().unwrap_or("");
        let field = |k: &str| if text(k).is_empty() { "-" } else { text(k) };
        println!(
            "{}  {}  {}  {}  {}  {}",
            text("createdAt"),
            field("threadId"),
            text("kind"),
            field("subject"),
            if row["userRequested"] == true {
                "approved"
            } else {
                "unprompted"
            },
            if row["sent"] == true { "sent" } else { "local" }
        );
        println!(
            "  expected: {}\n  actual: {}",
            text("expected"),
            text("actual")
        );
        if !text("workaround").is_empty() {
            println!("  workaround: {}", text("workaround"));
        }
        let trace = &row["trace"];
        if let Some(entries) = trace["entries"].as_array() {
            let n = entries.len();
            println!(
                "  trace: outline of {} {} ({} {}), text of {}",
                trace["turns"],
                if trace["turns"] == 1 { "turn" } else { "turns" },
                n,
                if n == 1 { "entry" } else { "entries" },
                trace["textTurns"]
            );
        }
    }
    Ok(())
}

fn reports(path: &Path) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    if !db.table_exists(None, "agent_feedback")? {
        return Ok(Vec::new());
    }
    let mut query = db.prepare("SELECT id,thread_id,created_at,kind,subject,expected,actual,workaround,user_requested,trace,source,sent FROM agent_feedback ORDER BY rowid DESC LIMIT 50")?;
    let mut rows = query.query([])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let trace: Option<String> = row.get(9)?;
        let trace: Option<Value> = trace.map(|s| serde_json::from_str(&s)).transpose()?;
        if let Some(t) = &trace
            && !(t["turns"].is_i64()
                && t["textTurns"].is_i64()
                && t["truncated"].is_boolean()
                && t["entries"]
                    .as_array()
                    .is_some_and(|entries| entries.iter().all(valid_trace_entry)))
        {
            return Err("Invalid stored feedback trace".into());
        }
        result.push(json!({"id":row.get::<_,String>(0)?,"threadId":row.get::<_,Option<String>>(1)?,"createdAt":row.get::<_,String>(2)?,"kind":row.get::<_,String>(3)?,"subject":row.get::<_,String>(4)?,"expected":row.get::<_,String>(5)?,"actual":row.get::<_,String>(6)?,"workaround":row.get::<_,String>(7)?,"userRequested":row.get::<_,i64>(8)?==1,"trace":trace,"source":row.get::<_,String>(10)?,"sent":row.get::<_,i64>(11)?==1}));
    }
    Ok(result)
}

fn valid_trace_entry(v: &Value) -> bool {
    v["turn"].is_i64()
        && matches!(v["type"].as_str(), Some("user" | "assistant" | "tool"))
        && ["tool", "text"]
            .iter()
            .all(|k| v.get(*k).is_none_or(Value::is_string))
        && ["durationMs", "length"]
            .iter()
            .all(|k| v.get(*k).is_none_or(Value::is_i64))
        && v.get("outcome")
            .is_none_or(|s| matches!(s.as_str(), Some("ok" | "error" | "unfinished")))
}
