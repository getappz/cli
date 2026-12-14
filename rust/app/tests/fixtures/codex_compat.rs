// Exercise the original fixture assertions through both Codex transports.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

const SESSION: &str = "12345678-1234-4abc-8123-123456789abc";
const TURN: &str = "12345678-1234-4abc-8123-123456789ab0";

pub fn run(args: &[String]) {
    if std::env::var_os("T3_FIXTURE_MANAGED_CODEX").is_some() {
        managed_token(args);
    }
    let mut session = SESSION.to_owned();
    let mut resumed = false;
    let mut config = Value::Null;
    let mut missing_completion = false;
    let mut snapshot_reads = 0;
    let mut subagent_recovery = false;
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let params = &request["params"];
        let id = &request["id"];
        match request["method"].as_str() {
            Some("initialize") => println!("{}", json!({"id":id,"result":{}})),
            // The second child of "fixture subagents" names its model only on the resume retry.
            Some("thread/read") if params["threadId"] == "child-two" => {
                println!("{}", json!({"id":id,"result":{"thread":{"id":"child-two"}}}));
            }
            Some("thread/resume") if params["threadId"] == "child-two" => {
                notification("item/completed", "child-two",
                    json!({"turnId":"two","item":{"id":"reply","type":"agentMessage","text":"Hello."}}));
                if !subagent_recovery {
                    notification("item/completed", &session, json!({"turnId":TURN,"item":{
                        "id":"wait","type":"collabAgentToolCall","tool":"wait",
                        "agentsStates":{"child-two":{"status":"completed","message":"Hello."}}}}));
                }
                println!("{}", json!({"id":id,"result":{"thread":{"id":"child-two"},"model":"gpt-6","reasoningEffort":"low"}}));
            }
            Some("thread/start" | "thread/resume") => {
                resumed = request["method"] == "thread/resume";
                session = params["threadId"].as_str().unwrap_or(SESSION).into();
                config = params["config"].clone();
                println!("{}", json!({"id":id,"result":{"thread":{"id":session}}}));
            }
            Some("thread/read") if subagent_recovery => {
                snapshot_reads += 1;
                let items = if snapshot_reads == 1 { json!([]) } else { json!([
                    {"id":"wait","type":"collabAgentToolCall","tool":"wait",
                     "agentsStates":{"child-one":{"status":"completed","message":"It is private."}}},
                    {"id":"done","type":"subAgentActivity","kind":"completed","agentThreadId":"child-two"}
                ]) };
                println!("{}", json!({"id":id,"result":{"thread":{"id":session,"turns":[
                    {"id":TURN,"status":"completed","items":items}]}}}));
            }
            Some("thread/read") if missing_completion => {
                assert_eq!(params["threadId"], session);
                assert_eq!(params["includeTurns"], true);
                snapshot_reads += 1;
                let mut turn = json!({"id":TURN,"status":"inProgress","items":[]});
                if snapshot_reads > 1 {
                    let seconds = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 15;
                    turn = json!({"id":TURN,"status":"completed","completedAt":seconds,
                        "items":[{"type":"agentMessage","id":"answer","text":"Recovered answer"}]});
                    std::fs::write(std::path::Path::new(&std::env::var_os("T3CODE_HOME").unwrap())
                        .join("fixture-completed-at"), seconds.to_string()).unwrap();
                }
                println!("{}", json!({"id":id,"result":{"thread":{"id":session,"turns":[
                    {"id":"older","status":"completed","items":[]},turn]}}}));
            }
            Some("turn/start") => {
                if params["input"][0]["text"] == "fixture rerouted" {
                    println!("{}", json!({"id":id,"result":{"turn":{"id":TURN}}}));
                    notification("turn/started", &session, json!({"turn":{"id":TURN}}));
                    notification("model/rerouted", &session,
                        json!({"turnId":TURN,"fromModel":"gpt-5","toModel":"gpt-5.4-mini","reason":"highRiskCyberActivity"}));
                    notification("turn/completed", &session, json!({"turn":{"id":TURN,"status":"completed"}}));
                    continue;
                }
                if matches!(params["input"][0]["text"].as_str(), Some("fixture subagents" | "fixture recovered subagents")) {
                    subagent_recovery = params["input"][0]["text"] == "fixture recovered subagents";
                    println!("{}", json!({"id":id,"result":{"turn":{"id":TURN}}}));
                    notification("item/completed", &session, json!({"turnId":TURN,"item":{
                        "id":"spawn","type":"collabAgentToolCall","tool":"spawnAgent","status":"completed",
                        "receiverThreadIds":["child-one"],"prompt":"Read package.json","model":"gpt-5.4-mini",
                        "reasoningEffort":"medium","agentsStates":{"child-one":{"status":"running","message":null}}}}));
                    notification("item/started", &session, json!({"turnId":TURN,"item":{
                        "id":"activity","type":"subAgentActivity","kind":"started",
                        "agentThreadId":"child-two","agentPath":"/root/say_hello"}}));
                    notification("turn/started", "child-two", json!({"turn":{"id":"two"}}));
                    // The parent ends first; both children report afterwards.
                    notification("item/completed", &session,
                        json!({"turnId":TURN,"item":{"id":"answer","type":"agentMessage","text":"Delegated"}}));
                    if !subagent_recovery {
                        notification("turn/completed", &session, json!({"turn":{"id":TURN,"status":"completed"}}));
                    }
                    notification("turn/started", "child-one", json!({"turn":{"id":"one"}}));
                    notification("item/started", "child-one", json!({"turnId":"one","item":{
                        "id":"cmd","type":"commandExecution","command":"pwd","status":"inProgress"}}));
                    notification("item/commandExecution/outputDelta", "child-one", json!({"turnId":"one","itemId":"cmd","delta":"workspace\n"}));
                    notification("item/completed", "child-one", json!({"turnId":"one","item":{
                        "id":"cmd","type":"commandExecution","command":"pwd","status":"completed","exitCode":0}}));
                    notification("item/completed", "child-one", json!({"turnId":"one","item":{
                        "id":"tool","type":"mcpToolCall","server":"docs","tool":"search","arguments":{"q":"x"},"result":{"content":[]}}}));
                    notification("item/completed", "child-one", json!({"turnId":"one","item":{
                        "id":"thought","type":"reasoning","summary":["Checking.",""],"content":["Detailed reasoning."]}}));
                    notification("item/completed", "child-one",
                        json!({"turnId":"one","item":{"id":"reply","type":"agentMessage","text":"It is private.","phase":"final_answer"}}));
                    notification("item/completed", "child-one",
                        json!({"turnId":"one","item":{"id":"comment","type":"agentMessage","text":"Finishing up.","phase":"commentary"}}));
                    if subagent_recovery { continue; }
                    notification("turn/completed", "child-one", json!({"turn":{"id":"one","status":"completed"}}));
                    continue;
                }
                if params["input"][0]["text"] == "fixture missing completion" {
                    missing_completion = true;
                    println!("{}", json!({"id":id,"result":{"turn":{"id":TURN}}}));
                    notification("item/agentMessage/delta", &session,
                        json!({"itemId":"answer","delta":"Recovered"}));
                    continue;
                }
                let (sandbox, approval_policy) = match params["sandboxPolicy"]["type"].as_str() {
                    Some("readOnly") => ("read-only", "untrusted"),
                    Some("workspaceWrite") => ("workspace-write", "on-request"),
                    Some("dangerFullAccess") => ("danger-full-access", "never"),
                    _ => panic!("missing sandbox"),
                };
                assert_eq!(params["approvalPolicy"], approval_policy);
                let mut child = Command::new(std::env::current_exe().unwrap());
                // The legacy exec fixture still expects non-interactive execution.
                child.args([
                    "exec",
                    "--sandbox",
                    sandbox,
                    "-c",
                    "approval_policy=\"never\"",
                    "--json",
                ]);
                if resumed {
                    child.args(["resume", &session]);
                }
                child.args(&args[1..]);
                if let Some(config) = config.as_object() {
                    for (server, settings) in config {
                        for field in ["command", "args"] {
                            if let Some(value) = settings.get(field) {
                                child.arg("-c").arg(format!("{server}.{field}={value}"));
                            }
                        }
                    }
                }
                if let Some(model) = params["model"].as_str() {
                    child.args(["--model", model]);
                }
                let input = params["input"].as_array().unwrap();
                let prompt = input
                    .iter()
                    .find(|item| item["type"] == "text")
                    .and_then(|item| item["text"].as_str())
                    .unwrap_or("");
                child.arg(if prompt.is_empty() { "" } else { "-" });
                for image in input.iter().filter(|item| item["type"] == "localImage") {
                    child.args(["--image", image["path"].as_str().unwrap()]);
                }
                child.env("T3_CODEX_APP_SERVER_FIXTURE", "1");
                let mut child = child
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(prompt.as_bytes())
                    .unwrap();
                println!("{}", json!({"id":id,"result":{"turn":{"id":TURN}}}));
                let thread_id = session.clone();
                std::thread::spawn(move || {
                    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
                        let line = line.unwrap();
                        let Ok(row) = serde_json::from_str::<Value>(&line) else {
                            println!("{line}");
                            break;
                        };
                        let (method, fields) = match row["type"].as_str() {
                            Some("item.started" | "item.updated" | "item.completed") => {
                                let mut item = row["item"].clone();
                                let kind = match item["type"].as_str().unwrap() {
                                    "agent_message" => "agentMessage",
                                    "command_execution" => "commandExecution",
                                    "mcp_tool_call" => "mcpToolCall",
                                    "file_change" => "fileChange",
                                    "web_search" => "webSearch",
                                    "todo_list" => {
                                        let plan: Vec<_> = item["items"].as_array().unwrap().iter()
                                            .map(|step| json!({"step":step["text"],"status":
                                                if step["completed"] == true { "completed" } else { "pending" }}))
                                            .collect();
                                        notification("turn/plan/updated", &thread_id, json!({"plan":plan}));
                                        continue;
                                    }
                                    other => other,
                                }.to_owned();
                                item["type"] = kind.into();
                                if item["type"] == "reasoning" {
                                    item["summary"] = json!([item["text"]]);
                                }
                                if item["type"] == "fileChange" {
                                    for change in item["changes"].as_array_mut().unwrap() {
                                        change["kind"] = json!({"type":change["kind"]});
                                    }
                                }
                                item["aggregatedOutput"] = item["aggregated_output"].clone();
                                item["exitCode"] = item["exit_code"].clone();
                                let method = if row["type"] == "item.started" {
                                    "item/started"
                                } else {
                                    "item/completed"
                                };
                                (method, json!({"item":item}))
                            }
                            Some("turn.completed") => {
                                let tokens = row["usage"]["input_tokens"].as_u64().unwrap()
                                    + row["usage"]["output_tokens"].as_u64().unwrap();
                                notification(
                                    "thread/tokenUsage/updated",
                                    &thread_id,
                                    json!({"tokenUsage":{"last":{"totalTokens":tokens}}}),
                                );
                                notification(
                                    "turn/completed",
                                    &thread_id,
                                    json!({"turn":{"id":TURN,"status":"completed"}}),
                                );
                                break;
                            }
                            _ => continue,
                        };
                        notification(method, &thread_id, fields);
                    }
                    if !child.wait().unwrap().success() {
                        notification(
                            "turn/completed",
                            &thread_id,
                            json!({"turn":{"id":TURN,"status":"failed"}}),
                        );
                    }
                });
            }
            Some("thread/compact/start") => {
                assert_eq!(params["threadId"], session);
                if std::path::Path::new("reject-compaction").exists() {
                    println!("{}", json!({"id":id,"error":{"code":-32603,"message":"fixture rejected compaction"}}));
                    continue;
                }
                println!("{}", json!({"id":id,"result":{}}));
                notification("turn/started", &session, json!({"turn":{"id":TURN}}));
                notification("turn/completed", &session, json!({"turn":{"id":TURN,"status":"completed"}}));
            }
            Some("thread/unsubscribe") => {
                println!("{}", json!({"id":id,"result":{"status":"unsubscribed"}}));
                notification("thread/closed", &session, json!({}));
            }
            Some("turn/interrupt") => {
                println!("{}", json!({"id":id,"result":{}}));
                notification(
                    "turn/completed",
                    &session,
                    json!({"turn":{"id":TURN,"status":"interrupted"}}),
                );
            }
            _ if !id.is_null() => println!(
                "{}",
                json!({"id":id,"error":{"code":-32601,"message":"Unsupported fixture request"}})
            ),
            _ => {}
        }
    }
}

fn managed_token(args: &[String]) {
    for key in ["ACCESS_TOKEN", "OPENAI_API_KEY", "OPENAI_BASE_URL", "T3CODE_CODEX_LAUNCH_ARGS"] {
        assert!(std::env::var_os(key).is_none(), "managed override leaked: {key}");
    }
    assert!(args.iter().any(|arg| arg == "model_provider=\"openai_token_sharing\""));
    assert!(!args.iter().any(|arg| arg == "--oss" || arg.contains("fixture-access")));
    let home = std::path::PathBuf::from(std::env::var_os("CODEX_HOME").unwrap());
    assert!(home.ends_with("providers/codex/codex-managed/shadow"));
    assert!(!home.join("auth.json").exists());
    let config = args.iter().find(|arg| arg.starts_with("model_providers.openai_token_sharing=")).unwrap();
    let auth = config.split_once("auth={command=").unwrap().1;
    let (command, auth) = auth.split_once(",args=").unwrap();
    let (args, _) = auth.split_once(",timeout_ms=").unwrap();
    let command: String = serde_json::from_str(command).unwrap();
    let args: Vec<String> = serde_json::from_str(args).unwrap();
    assert_eq!(args[0], "__managed-chatgpt-token");
    assert_eq!(args[2], "codex-managed");
    let token = Command::new(&command).args(&args).output().unwrap();
    assert!(token.status.success(), "{}", String::from_utf8_lossy(&token.stderr));
    assert!(token.stdout == b"fixture-access");
    let mut wrong_profile = args;
    wrong_profile[4] = "0".repeat(64);
    let rejected = Command::new(command).args(wrong_profile).output().unwrap();
    assert!(!rejected.status.success() && rejected.stdout.is_empty());
}

fn notification(method: &str, thread_id: &str, mut params: Value) {
    params["threadId"] = json!(thread_id);
    params["turnId"] = json!(TURN);
    println!("{}", json!({"method":method,"params":params}));
}
