use crate::mcp_client::Client;
use serde_json::{Value, json};
use std::{collections::BTreeMap, ffi::OsString, process::ExitCode};

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "workflow" {
        return None;
    }
    Some(match run(&args[1..]) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    })
}
fn run(args: &[OsString]) -> Result<(), String> {
    let args: Vec<_> = args
        .iter()
        .map(|s| s.to_str().ok_or("Invalid command encoding"))
        .collect::<Result<_, _>>()?;
    let mut args = args.into_iter();
    let mut action = args.next().ok_or("Expected workflow command")?;
    let store = action == "store";
    if store {
        action = args.next().ok_or("Expected workflow store command")?
    }
    let allowed = match (store, action) {
        (true, "list" | "set" | "delete") | (false, "show" | "resume" | "hooks") => &[][..],
        (false, "start") => &["input", "key"],
        (false, "list") => &["status", "tag", "subject"],
        (false, "questions") => &["kind"],
        (false, "cancel") => &["reason"],
        (false, "signal") => &["run", "wait", "workflow", "channel", "id"],
        (false, "withdraw") => &["run", "wait", "reason"],
        _ => return Err(format!("Unknown workflow command {action}")),
    };
    let mut flags = BTreeMap::new();
    let mut positional = vec![];
    let mut as_json = false;
    while let Some(arg) = args.next() {
        if arg == "--" {
            positional.extend(args);
            break;
        }
        let Some(opt) = arg.strip_prefix("--") else {
            positional.push(arg);
            continue;
        };
        let (flag, value) = opt
            .split_once('=')
            .map_or((opt, None), |(k, v)| (k, Some(v)));
        if flag == "json" && !(store && action != "list" || action == "signal") {
            as_json = match value {
                None | Some("true") => true,
                Some("false") => false,
                _ => return Err("Expected boolean for --json".into()),
            };
            continue;
        }
        if flag != "base-dir" && !allowed.contains(&flag) {
            return Err(format!("Unrecognized option --{flag}"));
        }
        flags.insert(
            flag,
            value
                .or_else(|| args.next())
                .ok_or_else(|| format!("Missing value for --{flag}"))?,
        );
    }
    let mut input = json!({"action":action});
    let parse = |s: &str, what: &str| {
        serde_json::from_str::<Value>(s).map_err(|_| format!("{what} is not valid JSON."))
    };
    let required = |k: &str| {
        flags
            .get(k)
            .copied()
            .ok_or_else(|| format!("Missing required flag --{k}"))
    };
    match (store, action, positional.as_slice()) {
        (true, "list", []) => input["action"] = "store".into(),
        (true, "list", [prefix]) => {
            input["action"] = "store".into();
            if !prefix.is_empty() {
                input["key"] = (*prefix).into()
            }
        }
        (true, "set", [key, value]) => {
            input = json!({"action":"store_set","key":key,"value":parse(value,"The value")?})
        }
        (true, "delete", [key]) => input = json!({"action":"store_delete","key":key}),
        (false, "start", [name]) => {
            let key = required("key")?;
            if key.trim().is_empty() {
                return Err("--key cannot be blank.".into());
            }
            input = json!({"action":"start","workflow":name,"idempotencyKey":key,"input":parse(flags.get("input").copied().unwrap_or("{}"),"--input")?})
        }
        (false, "list" | "questions" | "hooks", []) => {}
        (false, "resume" | "cancel" | "show", [run]) => {
            input["runId"] = (*run).into();
            if action == "show" {
                input["action"] = "read".into()
            }
        }
        (false, "withdraw", []) => {
            required("run")?;
            required("wait")?;
        }
        (false, "signal", [raw]) => {
            input["value"] = parse(raw, "The value")?;
            let by_run = flags.contains_key("run") || flags.contains_key("wait");
            let by_channel = flags.contains_key("channel") || flags.contains_key("workflow");
            if by_run && by_channel {
                return Err("Address a signal with --run and --wait, or with --workflow and --channel, not both.".into());
            }
            if !(flags.contains_key("run") && flags.contains_key("wait")
                || flags.contains_key("workflow") && flags.contains_key("channel"))
            {
                return Err(
                    "Address a signal with --run and --wait, or with --workflow and --channel."
                        .into(),
                );
            }
        }
        _ => return Err(format!("Invalid arguments for workflow {action}")),
    }
    for (&key, &v) in &flags {
        let field = match key {
            "input" | "key" | "base-dir" => continue,
            "run" => "runId",
            "id" => "signalId",
            s => s,
        };
        input[field] = v.into();
    }
    let mut client = Client::local(
        flags.get("base-dir").copied(),
        if action == "signal" {
            "t3 workflow signal"
        } else {
            "t3 thread cli"
        },
    )?;
    if !store && matches!(action, "cancel" | "resume") {
        let before = client.tool(
            "t3_workflow",
            json!({"action":"read","runId":input["runId"]}),
        )?;
        let r = &before["run"];
        let stopped = if action == "cancel" {
            !r["endedAt"].is_null()
        } else {
            r["status"] != "paused"
        };
        if stopped {
            eprintln!(
                "Run {} is {}; nothing to {action}.",
                s(r, "runId"),
                s(r, "status")
            );
            return print_run(&before, as_json);
        }
    }
    let result = client.tool("t3_workflow", input)?;
    if store && action != "list" {
        println!(
            "{} {}.",
            if action == "set" { "Set" } else { "Deleted" },
            positional[0]
        );
        return Ok(());
    }
    if action == "signal" {
        println!(
            "{}",
            if result["alreadyDelivered"] == true {
                "Already delivered."
            } else if result["delivery"] == "delivered" {
                "Delivered."
            } else {
                "Kept until a run waits for it."
            }
        );
        return Ok(());
    }
    let list = match (store, action) {
        (true, "list") => "entries",
        (_, "list") => "runs",
        (_, "questions") => "questions",
        (_, "hooks") => "hooks",
        _ => {
            if result["withdrawal"] == "not_open" {
                eprintln!(
                    "Run {} has no open question \"{}\"; nothing to withdraw.",
                    required("run")?,
                    required("wait")?
                )
            }
            return print_run(&result, as_json);
        }
    };
    let items = result[list]
        .as_array()
        .ok_or("Unexpected workflow result")?
        .iter()
        .filter(|v| {
            list != "runs"
                || flags.contains_key("status")
                || v["status"] != "skipped"
                || !v["parentRunId"].is_null()
        })
        .collect::<Vec<_>>();
    if as_json {
        println!("{}", json!(items));
        return Ok(());
    }
    for item in items {
        match list {
            "entries" => println!("{}\n{}", s(item, "key"), item["value"]),
            "runs" => println!("{}", run_line(item)),
            "hooks" => println!(
                "{}  {}  {}",
                s(item, "workflow"),
                s(item, "name"),
                s(item, "path")
            ),
            _ => println!(
                "{}\n{}",
                format!(
                    "{}  {}  {}",
                    s(item, "runId"),
                    s(item, "name"),
                    s(item, "kind")
                )
                .trim_end(),
                item["request"]
            ),
        }
    }
    Ok(())
}
fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn run_line(v: &Value) -> String {
    format!(
        "{}  {:9}  {}  {}  {}",
        s(v, "runId"),
        s(v, "status"),
        s(v, "workflow"),
        s(v, "title"),
        s(v, "detail")
    )
    .trim_end()
    .into()
}
fn print_run(data: &Value, as_json: bool) -> Result<(), String> {
    let run = data
        .get("run")
        .filter(|v| v.is_object())
        .ok_or("Unexpected workflow run")?;
    let steps = data["steps"]
        .as_array()
        .ok_or("Unexpected workflow steps")?;
    if as_json {
        println!("{}", json!({"run":run,"steps":steps}));
        return Ok(());
    }
    println!("{}", run_line(run));
    for step in steps {
        let mut line = format!(
            "  {:9}  {:5}  {}",
            s(step, "status"),
            s(step, "kind"),
            s(step, "name")
        );
        if let Some(n) = step["attempts"].as_u64().filter(|n| *n > 1) {
            line.push_str(&format!("  ({n} tries)"))
        }
        if let Some(id) = step["environmentId"].as_str() {
            line.push_str(&format!("  in {id}"))
        }
        if let Some(detail) = step["detail"].as_str() {
            line.push_str(&format!("  {detail}"))
        }
        println!("{line}");
    }
    if !run["result"].is_null() {
        println!("{}", run["result"])
    }
    Ok(())
}
