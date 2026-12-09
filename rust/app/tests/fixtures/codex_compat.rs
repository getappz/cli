// Exercise the original fixture assertions through both Codex transports.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

const SESSION: &str = "12345678-1234-4abc-8123-123456789abc";
const TURN: &str = "12345678-1234-4abc-8123-123456789ab0";

pub fn run(args: &[String]) {
    let mut session = SESSION.to_owned();
    let mut resumed = false;
    let mut config = Value::Null;
    let mut missing_completion = false;
    let mut snapshot_reads = 0;
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let params = &request["params"];
        let id = &request["id"];
        match request["method"].as_str() {
            Some("initialize") => println!("{}", json!({"id":id,"result":{}})),
            Some("thread/start" | "thread/resume") => {
                resumed = request["method"] == "thread/resume";
                session = params["threadId"].as_str().unwrap_or(SESSION).into();
                config = params["config"].clone();
                println!("{}", json!({"id":id,"result":{"thread":{"id":session}}}));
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

fn notification(method: &str, thread_id: &str, mut params: Value) {
    params["threadId"] = json!(thread_id);
    params["turnId"] = json!(TURN);
    println!("{}", json!({"method":method,"params":params}));
}
