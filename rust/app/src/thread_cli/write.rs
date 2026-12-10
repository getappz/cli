use super::*;
use std::{collections::HashMap, fs, io};
use unicode_segmentation::UnicodeSegmentation;

pub(super) fn dispatch(action: &str, args: &[OsString]) -> ExitCode {
    match run(action, args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
fn run(action: &str, args: &[OsString]) -> Result<u8, String> {
    let args: Vec<_> = args
        .iter()
        .map(|v| v.to_str().ok_or("Invalid command encoding"))
        .collect::<Result<_, _>>()?;
    let mut args = args.into_iter();
    let mut positionals = vec![];
    let mut flags = HashMap::new();
    let mut options = vec![];
    let mut as_json = false;
    let mut wait = false;
    let mut generate = false;
    let mut design = false;
    let mut auto = false;
    let mut jev = false;
    while let Some(arg) = args.next() {
        if arg == "--" {
            positionals.extend(args);
            break;
        }
        let Some(option) = arg.strip_prefix("--") else {
            positionals.push(arg);
            continue;
        };
        let (k, v) = option
            .split_once('=')
            .map_or((option, None), |(k, v)| (k, Some(v)));
        if matches!(k, "wait" | "json" | "design")
            || action == "start" && matches!(k, "auto" | "jev" | "generate-title")
        {
            let yes = match v {
                None | Some("true") => true,
                Some("false") => false,
                _ => return Err(format!("Invalid boolean for --{k}")),
            };
            match k {
                "wait" => wait = yes,
                "design" => design = yes,
                "json" => as_json = yes,
                "auto" => auto = yes,
                "jev" => jev = yes,
                _ => generate = yes,
            }
            continue;
        }
        if !matches!(k, "base-dir" | "output-schema")
            && !(action == "send" && k == "mode")
            && !(action == "start"
                && matches!(
                    k,
                    "title" | "model" | "provider" | "worktree" | "branch" | "option"
                ))
        {
            return Err(format!("Unrecognized option --{k}"));
        }
        let value = v
            .or_else(|| args.next())
            .ok_or_else(|| format!("Missing value for flag --{k}"))?;
        if k == "option" {
            options.push(value)
        } else {
            flags.insert(k, value);
        }
    }
    let [target, raw] = positionals.as_slice() else {
        return Err(format!("Invalid arguments for thread {action}"));
    };
    if action == "start" && target.trim().is_empty() {
        return Err(BLANK_PROJECT.into());
    }
    let message = if *raw == "-" {
        io::read_to_string(io::stdin()).map_err(|e| e.to_string())?
    } else {
        (*raw).to_string()
    };
    if message.trim().is_empty() {
        return Err("The message is empty.".into());
    }
    let mut input = json!({"message":message});
    if design {
        input["design"] = true.into();
    }
    if let Some(&file) = flags.get("output-schema") {
        let schema: Value = fs::read(crate::policy_cli::expand(file))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .filter(Value::is_object)
            .ok_or_else(|| format!("{file} does not hold a JSON Schema object."))?;
        input["outputSchema"] = schema;
    }
    if action == "start" {
        if jev && !auto {
            return Err("--jev needs --auto.".into());
        }
        if flags.contains_key("branch") && !flags.contains_key("worktree") {
            return Err("--branch needs --worktree <base-ref>.".into());
        }
        if let Some(base) = flags.get("worktree") {
            input["workspaceStrategy"] = json!({"type":"worktree","baseRef":base});
            if let Some(branch) = flags.get("branch") {
                input["workspaceStrategy"]["branch"] = json!(branch)
            }
        }
        if flags.contains_key("model") != flags.contains_key("provider") {
            return Err("--provider and --model go together.".into());
        }
        if !options.is_empty() && !flags.contains_key("model") {
            return Err("--option needs --provider and --model.".into());
        }
        if let (Some(provider), Some(model)) = (flags.get("provider"), flags.get("model")) {
            let mut selection = json!({"instanceId":provider,"model":model});
            let mut pairs = vec![];
            let mut seen = HashSet::new();
            for opt in options {
                let Some((key, val)) = opt
                    .split_once('=')
                    .map(|(k, v)| (k.trim(), v.trim()))
                    .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                else {
                    return Err(format!("--option '{opt}' is not id=value."));
                };
                if !seen.insert(key) {
                    return Err(format!("--option {key} is given more than once."));
                }
                pairs.push(json!({"id":key,"value":match val{"true"=>true.into(),"false"=>false.into(),v=>Value::from(v)}}));
            }
            if !pairs.is_empty() {
                selection["options"] = json!(pairs)
            }
            input["modelSelection"] = selection;
        }
        let title = flags
            .get("title")
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|| title_from_message(&message));
        if title.is_empty() {
            return Err("The title is empty.".into());
        }
        input["title"] = title.into();
        if generate {
            input["generateTitle"] = true.into()
        }
    } else {
        if target.trim().is_empty() {
            return Err(format!("'{target}' is not a thread id."));
        }
        input["threadId"] = target.trim().into();
        let mode = flags.get("mode").copied().unwrap_or("queue");
        if !matches!(mode, "auto" | "queue" | "steer" | "restart") {
            return Err("Send mode must be auto, queue, steer, or restart".into());
        }
        input["mode"] = mode.into();
    }
    let lease = if wait {
        crate::mcp_client::LONG_LEASE
    } else {
        crate::mcp_client::SHORT_LEASE
    };
    let mut client = Client::local_as(
        flags.get("base-dir").copied(),
        "t3 thread cli",
        "full-access",
        lease,
    )?;
    let mut follow = action == "start";
    if action == "start" {
        input["projectId"] = project_id(&mut client, target)?.into();
        if auto && input.get("modelSelection").is_none() {
            input["routingTier"] = json!(crate::model_router::route(&message, design, jev));
        }
    } else if wait {
        follow = client.tool(
            "t3_thread_wait",
            json!({"threadId":target.trim(),"timeoutMs":1,"untilDelegatedWorkSettled":true}),
        )?["timedOut"]
            == false
    }
    let sent = client.tool(
        if action == "start" {
            "t3_thread_launch"
        } else {
            "t3_thread_send"
        },
        input,
    )?;
    let id = if action == "start" {
        sent["threadId"]
            .as_str()
            .ok_or("Unexpected thread launch result")?
    } else {
        target.trim()
    };
    if wait && let Some(run) = sent["runId"].as_str() {
        if action == "start" && !as_json {
            eprintln!("Thread {id}")
        }
        return finish(&mut client, id, run, as_json, follow);
    }
    if as_json {
        println!("{sent}")
    } else if action == "start" {
        println!("{id}")
    } else {
        println!(
            "{}",
            if sent["delivery"] == "queued" {
                "Queued."
            } else {
                "Sent."
            }
        )
    }
    Ok(0)
}
fn title_from_message(message: &str) -> String {
    let first = message
        .trim()
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .next()
        .unwrap_or("")
        .trim();
    if first.encode_utf16().count() <= 80 {
        return first.into();
    }
    let mut length = 0;
    let mut kept = Vec::new();
    let mark = regex::Regex::new(r"^\p{M}").unwrap();
    for g in first.graphemes(true) {
        length += g.encode_utf16().count();
        if length > 79 {
            let mut next = g;
            while mark.is_match(next) {
                let Some(last) = kept.pop() else { break };
                next = last
            }
            break;
        }
        kept.push(g);
    }
    format!("{}…", kept.concat().trim_end())
}
fn ended(s: &str) -> bool {
    matches!(
        s,
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    )
}
fn after(client: &mut Client, id: &str, run: &str) -> Result<(Vec<Value>, bool), String> {
    let page = client.tool(
        "t3_thread_read",
        json!({"threadId":id,"limit":1,"runLimit":50}),
    )?;
    let all = page["recentRuns"]
        .as_array()
        .ok_or("Invalid thread read result.")?;
    let Some(ordinal) = all
        .iter()
        .find(|r| r["runId"] == run)
        .and_then(|r| r["ordinal"].as_i64())
    else {
        return Ok((vec![], true));
    };
    let later: Vec<_> = all
        .iter()
        .filter(|r| r["ordinal"].as_i64().is_some_and(|n| n > ordinal))
        .cloned()
        .collect();
    if later.is_empty() {
        return Ok((later, false));
    }
    let sent =
        |v: &Value| v["type"] == "user_message" && later.iter().any(|r| r["runId"] == v["runId"]);
    // Runs take sent messages in order, so a later run's message comes after any
    // message this run or an earlier one took.
    let taken = |v: &Value| {
        v["type"] == "user_message"
            && all.iter().any(|r| {
                r["runId"] == v["runId"] && r["ordinal"].as_i64().is_some_and(|n| n <= ordinal)
            })
    };
    let (_, items) = newest(client, id, "messages", 1, 100, |page| {
        (!page.iter().any(|v| sent(v) || taken(v))).then_some(100)
    })?;
    let found = items.iter().any(sent);
    Ok((later, found))
}
fn finish(
    client: &mut Client,
    id: &str,
    run: &str,
    as_json: bool,
    follow: bool,
) -> Result<u8, String> {
    let slice = |client: &mut Client, ms: i64, delegate: bool| {
        let mut args = json!({"threadId":id,"runId":run,"timeoutMs":ms});
        if delegate {
            args["untilDelegatedWorkSettled"] = true.into()
        }
        client.tool("t3_thread_wait", args)
    };
    let pending = |client: &mut Client| -> Result<bool, String> {
        Ok(client.tool(
            "t3_thread_read",
            json!({"threadId":id,"limit":1,"runLimit":1}),
        )?["thread"]["pendingRequestCount"]
            .as_u64()
            .unwrap_or(0)
            > 0)
    };
    let waiting = || json!({"runId":run,"status":"waiting"});
    let mut outcome = loop {
        let v = slice(client, 15_000, false)?;
        if v["timedOut"] != true {
            break v;
        }
        if pending(client)? {
            let v = slice(client, 1, false)?;
            break if v["timedOut"] == true { waiting() } else { v };
        }
    };
    if follow && outcome["status"] == "completed" {
        let final_id = outcome["runId"].as_str().unwrap_or(run).to_owned();
        let mut outlived = false;
        loop {
            let v = slice(client, 15000, true)?;
            if let Some(o) = v.get("output") {
                outcome["output"] = o.clone()
            }
            let (later, sent) = after(client, id, &final_id)?;
            if sent {
                break;
            }
            if v["timedOut"] != true {
                let result = &v["resultRun"];
                if later.iter().any(|r| r["runId"] == result["runId"]) {
                    outcome["runId"] = result["runId"].clone();
                    outcome["status"] = result["status"].clone();
                    break;
                }
                if !outlived {
                    break;
                }
                if later.iter().any(|r| !ended(text(r, "status"))) {
                    continue;
                }
                if later.is_empty() {
                    let mut wake = false;
                    for _ in 0..20 {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                        let (later, sent) = after(client, id, &final_id)?;
                        if sent {
                            break;
                        }
                        if !later.is_empty() {
                            wake = true;
                            break;
                        }
                    }
                    if wake {
                        continue;
                    }
                }
                break;
            }
            outlived = true;
            if pending(client)? {
                outcome = waiting();
                break;
            }
        }
    }
    let status = text(&outcome, "status");
    let final_run = outcome["runId"].as_str().unwrap_or(run);
    let mut reply = Value::Null;
    let mut error = Value::Null;
    if status != "waiting" {
        let completed = status == "completed";
        let kind = if completed {
            "assistant_message"
        } else {
            "error"
        };
        if let Some(item) = run_item(client, id, &final_run.into(), kind)? {
            let value = full_text(client, id, &item)?.into();
            if completed {
                reply = value
            } else {
                error = value
            }
        }
    }
    if as_json {
        let mut result =
            json!({"threadId":id,"runId":final_run,"status":status,"reply":reply,"error":error});
        if let Some(o) = outcome.get("output") {
            result["output"] = o.clone()
        }
        println!("{result}")
    } else if let Some(text) = reply.as_str() {
        println!("{text}")
    }
    if status == "waiting" {
        eprintln!("Thread {id} is waiting for an answer. Open it in Appz Studio to respond.");
        return Ok(2);
    }
    if status != "completed" {
        return Err(format!(
            "Thread {id} stopped with status {status}{}",
            error
                .as_str()
                .map(|s| format!(": {s}"))
                .unwrap_or_else(|| ".".into())
        ));
    }
    Ok(0)
}
