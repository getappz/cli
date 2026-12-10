use serde_json::{Value, json};
use std::io::{BufRead, Write};

fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--version") {
        println!("codex-cli 0.157.0");
        return;
    }
    if args.get(1).map(String::as_str) != Some("app-server") {
        return;
    }
    let thread = "12345678-1234-4abc-8123-123456789abc";
    let turn = "12345678-1234-4abc-8123-123456789ab0";
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let id = &request["id"];
        if id.is_null() {
            continue;
        }
        let result = match request["method"].as_str().unwrap() {
            "initialize" => {
                json!({"userAgent":"fixture/0.157.0","codexHome":".","platformFamily":"unix","platformOs":"linux"})
            }
            "config/read" => json!({"config":{},"origins":{}}),
            "thread/start" | "thread/resume" | "thread/read" => {
                let cwd = std::env::current_dir().unwrap();
                json!({
                    "thread": {"id":thread,"sessionId":thread,"projectId":null,
                        "createdAt":1791001627,"updatedAt":1791001627,
                        "turns":[],"cwd":cwd,"cliVersion":"0.157.0","ephemeral":false,
                        "preview":"","modelProvider":"fixture","source":"vscode","status":{"type":"idle"}},
                    "model":"gpt-5.4","modelProvider":"fixture","cwd":cwd,
                    "approvalPolicy":"never","approvalsReviewer":"user",
                    "sandbox":{"type":"readOnly","networkAccess":false}
                })
            }
            "account/read" => {
                json!({"account":{"type":"chatgpt","email":"fixture@example.invalid","planType":"plus"},"requiresOpenaiAuth":true})
            }
            "model/list" | "skills/list" | "app/list" | "mcpServerStatus/list" => {
                json!({"data":[],"nextCursor":null})
            }
            "turn/start" => {
                let params = &request["params"];
                let cwd = params["cwd"].as_str().unwrap();
                let mut journal = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(std::path::Path::new(cwd).join("provider-turns.jsonl"))
                    .unwrap();
                writeln!(journal, "{}", params).unwrap();
                json!({"turn":{"id":turn,"items":[],"status":"inProgress","error":null}})
            }
            _ => json!({}),
        };
        println!("{}", json!({"id":id,"result":result}));
        if request["method"] == "turn/start" {
            let item = json!({"type":"agentMessage","id":"answer","text":"Fixture plan complete."});
            println!(
                "{}",
                json!({"method":"item/completed","params":{"threadId":thread,"turnId":turn,"item":item}})
            );
            println!(
                "{}",
                json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"items":[],"status":"completed","error":null}}})
            );
        }
    }
}
