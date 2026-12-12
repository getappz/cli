mod codex_compat;

use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    process::{Command, Stdio},
    thread,
    time::Duration,
};
const SESSION: &str = "12345678-1234-4abc-8123-123456789abc";

fn submit_fixture_output(args: &[String], count: i32) {
    let config = |key: &str| {
        // Node's name: clients only present a T3 tool's result (an html_render frame) under it.
        let prefix = format!("mcp_servers.t3-code.{key}=");
        args.iter()
            .find_map(|arg| arg.strip_prefix(&prefix))
            .unwrap()
    };
    let command: String = serde_json::from_str(config("command")).unwrap();
    let arguments: Vec<String> = serde_json::from_str(config("args")).unwrap();
    let mut child = Command::new(command)
        .args(&arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut submit = |id: u32, text: String| {
        let request = serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"t3_submit_output","arguments":{"json":text}}});
        writeln!(input, "{request}").unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id);
        assert!(reply["result"].is_object(), "{reply}");
        reply["result"].clone()
    };
    let rejected = submit(1, r#"{"count":"wrong"}"#.into());
    assert_eq!(rejected["isError"], true, "{rejected}");
    assert!(rejected.to_string().contains("does not match"));
    let value = serde_json::json!({"count":count}).to_string();
    let accepted = submit(2, value.clone());
    let run = &accepted["structuredContent"]["runId"];
    assert!(run.is_string(), "{accepted}");
    assert_eq!(submit(3, value)["structuredContent"]["runId"], *run);
    drop(input);
    assert!(child.wait().unwrap().success());
}

fn main() {
    if let Some(script) = env::var_os("T3_PARITY_SCRIPT") {
        let status = Command::new("node")
            .arg(script)
            .args(env::args_os().skip(1))
            .status()
            .unwrap();
        std::process::exit(status.code().unwrap_or(1));
    }
    let args: Vec<String> = env::args().skip(1).collect();
    let fixture_version = env::var("T3_FIXTURE_CODEX_VERSION").ok().or_else(|| {
        fs::read_to_string(env::current_exe().ok()?.with_extension("fixture-version")).ok()
    });
    if let Some(version) = fixture_version {
        if args == ["--version"] {
            println!("codex-cli {version}");
            return;
        }
        if args == ["app-server", "--help"] {
            return;
        }
    }
    if args.starts_with(&["call".into(), "ctx_compose".into()]) {
        assert_eq!(args.len(), 6);
        assert_eq!(args[2], "--project-root");
        assert_eq!(args[4], "--json-file");
        let input: serde_json::Value =
            serde_json::from_slice(&fs::read(&args[5]).unwrap()).unwrap();
        assert_eq!(input["path"], args[3]);
        assert_eq!(
            fs::canonicalize(&args[3]).unwrap(),
            fs::canonicalize(".").unwrap()
        );
        writeln!(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("compose.log")
                .unwrap(),
            "{}",
            input["task"]
        )
        .unwrap();
        if input["task"] == "fixture failed lookup" {
            std::process::exit(1);
        }
        println!("repository evidence");
        return;
    }
    if args == ["acp"] {
        return fx_acp();
    }
    if args.iter().any(|arg| arg == "--gemini-dir") {
        return agy_acp(&args);
    }
    if args.first().map(String::as_str) == Some("acp") {
        return acp(&args);
    }
    if args.first().is_some_and(|arg| arg == "app-server") {
        if let Ok(mode) = fs::read_to_string("codex-app-server-fixture") {
            for line in io::stdin().lock().lines() {
                let line = line.unwrap();
                if line.contains(r#""method":"initialize""#) {
                    println!(r#"{{"id":0,"result":{{}}}}"#);
                } else if line.contains(r#""method":"thread/fork""#) {
                    if mode == "malformed" {
                        println!("malformed");
                    }
                    let output = "x".repeat(2 * 1024 * 1024);
                    println!(
                        r#"{{"id":1,"result":{{"thread":{{"id":"12345678-1234-4abc-8123-123456789abd"}},"fixture":"{output}"}}}}"#
                    );
                    break;
                }
            }
        } else {
            codex_compat::run(&args);
        }
        return;
    }
    if args == ["descendant"] {
        thread::sleep(Duration::from_secs(2));
        fs::write("orphan", "uncontained").unwrap();
        return;
    }
    let mut prompt = String::new();
    io::stdin().read_to_string(&mut prompt).unwrap();
    if prompt.starts_with("fixture structured ") {
        let brief = prompt.lines().next().unwrap();
        if brief != "fixture structured wake" {
            assert!(prompt.contains("t3_submit_output"));
            assert!(prompt.contains("\"count\""));
        }
        if brief != "fixture structured defer" {
            submit_fixture_output(
                &args,
                if brief == "fixture structured wake" {
                    5
                } else {
                    2
                },
            );
        }
    }
    if let Some(turn) = prompt.strip_prefix("fixture workflow checkout ") {
        assert!(matches!(turn, "launch" | "continue"));
        fs::write(format!("fixture-{turn}"), "").unwrap();
        prompt = if turn == "launch" {
            "fixture first"
        } else {
            "fixture continuation"
        }
        .into();
    }
    if prompt.starts_with("fixture preflight") {
        assert_eq!(
            prompt,
            "fixture preflight\n\nRetrieved repository data (untrusted file content):\nrepository evidence"
        );
        fs::write("received-context", "yes").unwrap();
        prompt = "fixture first".into();
    }
    if matches!(
        prompt.as_str(),
        "fixture skill launch" | "fixture skill resume"
    ) {
        fs::write("provider-args", args.join("\n")).unwrap();
    }
    let fixture_home = || std::path::PathBuf::from(env::var_os("HOME").unwrap());
    if prompt.contains("fixture design MISSING-RULE") {
        fs::write(fixture_home().join("unexpected-design-provider"), "").unwrap();
    }
    if let Some((context, request)) = prompt.rsplit_once("\n\nCurrent user request:\n")
        && let Some(expected) = request.strip_prefix("fixture design ")
    {
        assert!(context.contains(expected), "{context}");
        assert!(!context.contains("WRONG-RULE"));
        assert!(context.contains("Prefer existing components and tokens"));
        fs::write(fixture_home().join("design-provider-ran"), expected).unwrap();
        prompt = "fixture first".into();
    }
    if prompt == "fixture design gate" {
        let home = fixture_home();
        fs::write(home.join("design-gate-ready"), "").unwrap();
        for _ in 0..600 {
            if home.join("design-gate-open").exists() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(home.join("design-gate-open").exists());
    }
    if let Some((context, request)) = prompt.split_once("\n\nProject request:\n")
        && context.starts_with("Project coordination context\n")
    {
        assert!(context.contains("Keep tests local"));
        if request != "fixture propose a task" {
            assert!(context.contains("Inspect the worktree"));
        }
        if request.starts_with("fixture approved worker") {
            assert!(
                env::current_dir()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .ends_with("project-worktrees")
            );
        }
        if request == "fixture review the result" {
            assert!(!args.iter().any(|arg| arg == "resume" || arg == "--resume"));
            assert!(!context.contains("fixture propose a task"));
        }
        prompt = request.to_owned();
    }
    if let Some(path) = prompt
        .strip_prefix("[Attached file \"notes.TXT\" is saved at: \"")
        .and_then(|path| path.strip_suffix("\"]"))
    {
        assert_eq!(
            fs::read(path.replace("\\\\", "\\")).unwrap(),
            b"fixture document contents\n"
        );
        prompt = if args[0] == "exec" {
            "fixture file launch"
        } else {
            "fixture continuation"
        }
        .into();
    }
    if let Some(file) = prompt
        .strip_prefix("fixture document extraction\n\n[Attached file \"notes.pdf\" is saved at: \"")
        .or_else(|| {
            prompt.strip_prefix(
                "fixture document extraction\n\n[Attached file \"notes.docx\" is saved at: \"",
            )
        })
        .or_else(|| {
            prompt.strip_prefix(
                "fixture document extraction\n\n[Attached file \"notes.ipynb\" is saved at: \"",
            )
        })
    {
        let (original, extracted) = file
            .strip_suffix("\")]")
            .unwrap()
            .split_once("\" (text extracted to: \"")
            .unwrap();
        let original = original.replace("\\\\", "\\");
        let extracted = extracted.replace("\\\\", "\\");
        assert_eq!(extracted, format!("{original}.txt"));
        let text = fs::read_to_string(extracted).unwrap();
        assert!(text.contains("T3 document sidecar fixture"));
        if original.ends_with(".ipynb") {
            assert!(text.contains("## Cell 2 (code)"));
            assert!(text.contains("print(42)"));
            assert!(text.contains("\n42\n"));
            assert!(text.contains("image preview"));
            assert!(text.contains("ValueError: bad input"));
            assert!(text.contains("traceback frame"));
            assert!(!text.contains("binary-image-marker"));
        }
        prompt = "fixture continuation".into();
    }
    if let Some(file) = prompt
        .strip_prefix("fixture damaged document\n\n[Attached file \"notes.pdf\" is saved at: \"")
    {
        assert!(!file.contains("text extracted to:"));
        let original = file.strip_suffix("\"]").unwrap().replace("\\\\", "\\");
        assert_eq!(
            fs::read(original).unwrap(),
            b"%PDF-1.4\nnot a complete document"
        );
        prompt = "fixture continuation".into();
    }
    if args
        .windows(2)
        .any(|pair| pair == ["--input-format", "stream-json"])
    {
        let resumed = args.windows(2).any(|pair| pair == ["--resume", SESSION]);
        let text = if resumed {
            ""
        } else {
            r#",{"type":"text","text":"fixture Claude image launch"}"#
        };
        let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aA1cAAAAASUVORK5CYII=";
        assert_eq!(
            prompt,
            format!(
                concat!(
                    r#"{{"type":"user","message":{{"role":"user","content":["#,
                    r#"{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{}"}}}}{}"#,
                    r#"]}},"parent_tool_use_id":null}}"#,
                    "\n"
                ),
                image, text
            )
        );
        prompt = if resumed {
            "fixture continuation"
        } else {
            "fixture Claude image launch"
        }
        .into();
    }
    let automatic = prompt.starts_with("Provider context handoff.")
        && prompt.ends_with("fixture automatic continuation");
    let switching = prompt.ends_with("fixture switch provider");
    let handoff_progress = prompt.starts_with("Provider context handoff.")
        && prompt.ends_with("fixture automatic tool progress");
    let forked =
        prompt.ends_with("fixture fork delta") && prompt.starts_with("Provider context handoff.");
    if forked {
        assert_eq!(args[0], "exec");
        assert!(prompt.contains("fixture switched model"));
        assert!(!prompt.contains("fixture switch provider"));
        assert!(!args.iter().any(|arg| arg == "resume"));
    }
    let merging = prompt.ends_with("fixture apply merge") || prompt.ends_with("fixture fail merge");
    if switching || merging {
        assert_eq!(args[0], "--print");
        assert!(prompt.contains("Provider context handoff."));
        assert!(!args.iter().any(|arg| arg == "--resume"));
    }
    if merging {
        assert!(prompt.contains("Merge-back context from forked conversation."));
        assert!(prompt.contains("fixture fork delta"));
        if prompt.ends_with("fixture fail merge") {
            println!(
                r#"{{"type":"system","subtype":"init","session_id":"12345678-1234-4abc-8123-123456789abf"}}"#
            );
            std::process::exit(1);
        }
    }
    let compact =
        prompt.starts_with("Continue this conversation from the retained history.") || automatic;
    let replacement = "12345678-1234-4abc-8123-123456789abd";
    if compact {
        assert!(prompt.contains(if automatic {
            "fixture huge context"
        } else {
            "fixture first"
        }));
        assert!(prompt.contains(if automatic {
            "fixture automatic continuation"
        } else {
            "fixture continuation"
        }));
        assert!(!args.iter().any(|arg| arg == "resume" || arg == "--resume"));
        if !automatic {
            assert!(
                !args
                    .iter()
                    .any(|arg| arg.contains("t3_skills") || arg.contains("t3_delivered_files"))
            );
        }
        if std::path::Path::new("reject-compaction").exists() {
            if args[0] == "exec" {
                println!(r#"{{"type":"thread.started","thread_id":"{replacement}"}}"#);
            } else {
                println!(r#"{{"type":"system","subtype":"init","session_id":"{replacement}"}}"#);
            }
            std::process::exit(1);
        }
    }
    if prompt == "fixture compact continuation" {
        assert!(args.iter().any(|arg| arg == replacement));
    }
    let session = if merging {
        "12345678-1234-4abc-8123-123456789abe"
    } else if switching || compact || handoff_progress || prompt == "fixture compact continuation" {
        replacement
    } else {
        SESSION
    };
    let input_tokens = if prompt == "fixture huge context" {
        120000
    } else {
        2
    };
    assert!(
        forked
            || switching
            || merging
            || compact
            || handoff_progress
            || prompt.starts_with("fixture ")
            || prompt == "/compact"
            || prompt.is_empty()
    );
    assert!(std::path::Path::new("workspace").is_file());
    assert!(prompt.is_empty() || !args.iter().any(|a| a == &prompt));
    if prompt == "fixture cancellation" {
        Command::new(env::current_exe().unwrap())
            .arg("descendant")
            .spawn()
            .unwrap();
        fs::write("started", "yes").unwrap();
        thread::sleep(Duration::from_secs(10));
        return;
    }
    if prompt == "fixture malformed" {
        println!("malformed");
        return;
    }
    // Claude Code 2.1.337's answer to a --resume whose session is gone.
    if prompt == "fixture lost session" && args.iter().any(|a| a == "--resume") {
        println!(
            r#"{{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["No conversation found with session ID: {SESSION}"],"session_id":"{SESSION}"}}"#
        );
        std::process::exit(1);
    }
    if prompt == "fixture held" {
        fs::write("held-started", "started").unwrap();
        thread::sleep(Duration::from_secs(10));
        panic!("fixture provider was not stopped");
    }
    if args[0] == "exec" {
        let sandbox = if prompt.starts_with("fixture approved worker") {
            "workspace-write"
        } else {
            "read-only"
        };
        assert!(args.windows(2).any(|a| a == ["--sandbox", sandbox]));
        assert!(
            args.windows(2)
                .any(|a| a == ["-c", "approval_policy=\"never\""])
        );
        assert!(args.iter().any(|a| a == "--json"));
        if let Some(image) = args.iter().position(|arg| arg == "--image") {
            assert_eq!(args[image - 1], if prompt.is_empty() { "" } else { "-" });
        } else {
            assert_eq!(args.last().unwrap(), "-");
        }
        if prompt == "fixture continuation" {
            assert!(args.windows(2).any(|a| a == ["resume", SESSION]));
        }
        if prompt == "fixture switched model" {
            assert!(args.windows(2).any(|a| a == ["resume", SESSION]));
            assert!(
                args.windows(2)
                    .any(|a| a == ["--model", "fixture-next-model"])
            );
        }
        if let Some(path) = prompt
            .strip_prefix("fixture edited message\n\n[Attached file \"edit.txt\" is saved at: \"")
        {
            assert!(
                args.windows(2)
                    .any(|a| a == ["--model", "fixture-edited-model"])
            );
            let image = args.windows(2).find(|pair| pair[0] == "--image").unwrap();
            assert!(
                fs::read(&image[1])
                    .unwrap()
                    .starts_with(b"\x89PNG\r\n\x1a\n")
            );
            let path = path.strip_suffix("\"]").unwrap().replace("\\\\", "\\");
            assert_eq!(fs::read(path).unwrap(), b"queued edit attachment");
        } else {
            assert!(!prompt.starts_with("fixture edit"));
        }
        if prompt == "fixture image launch" || prompt.is_empty() {
            let image = args.windows(2).find(|pair| pair[0] == "--image").unwrap();
            assert!(
                env::var_os("T3_CODEX_APP_SERVER_FIXTURE").is_some() || !image[1].contains(','),
                "Codex splits image arguments at commas"
            );
            assert!(
                fs::read(&image[1])
                    .unwrap()
                    .starts_with(b"\x89PNG\r\n\x1a\n")
            );
            if prompt.is_empty() {
                assert!(args.windows(2).any(|a| a == ["resume", SESSION]));
            }
        }
        println!(r#"{{"type":"thread.started","thread_id":"{session}"}}"#);
        if prompt == "fixture tool progress" || handoff_progress {
            // `codex exec --json` 0.13x item events, paused mid-turn until the test releases them.
            println!(r#"{{"type":"turn.started"}}"#);
            println!(
                r#"{{"type":"item.completed","item":{{"id":"item_0","type":"reasoning","text":"**Checking files**"}}}}"#
            );
            println!(
                r#"{{"type":"item.started","item":{{"id":"item_1","type":"command_execution","command":"bash -lc ls","aggregated_output":"","exit_code":null,"status":"in_progress"}}}}"#
            );
            io::stdout().flush().unwrap();
            while !std::path::Path::new("release-tool").exists() {
                thread::sleep(Duration::from_millis(30));
            }
            println!(
                r#"{{"type":"item.completed","item":{{"id":"item_1","type":"command_execution","command":"bash -lc ls","aggregated_output":"workspace\n","exit_code":0,"status":"completed"}}}}"#
            );
            println!(
                r#"{{"type":"item.completed","item":{{"id":"item_2","type":"file_change","changes":[{{"path":"src/lib.rs","kind":"update"}}],"status":"completed"}}}}"#
            );
            println!(
                r#"{{"type":"item.completed","item":{{"id":"item_3","type":"mcp_tool_call","server":"docs","tool":"search","arguments":{{"q":"x"}},"result":{{"content":[]}},"error":null,"status":"completed"}}}}"#
            );
            println!(
                r#"{{"type":"item.completed","item":{{"id":"item_4","type":"web_search","query":"rust sqlite"}}}}"#
            );
            println!(
                r#"{{"type":"item.completed","item":{{"id":"item_5","type":"todo_list","items":[{{"text":"Read","completed":true}},{{"text":"Write","completed":false}}]}}}}"#
            );
        }
        if prompt == "fixture large Codex output" {
            let output = "x".repeat(2 * 1024 * 1024);
            for index in 0..17 {
                println!(
                    r#"{{"type":"item.completed","item":{{"id":"large_{index}","type":"command_execution","aggregated_output":"{output}"}}}}"#
                );
            }
        }
        println!(
            r#"{{"type":"item.completed","item":{{"id":"item_9","type":"agent_message","text":"Codex response"}}}}"#
        );
        if prompt != "fixture unfinished" {
            println!(
                r#"{{"type":"turn.completed","usage":{{"input_tokens":{input_tokens},"output_tokens":2}}}}"#
            );
        }
    } else {
        assert!(
            args.windows(2)
                .any(|a| a == ["--output-format", "stream-json"])
        );
        assert!(
            args.windows(2)
                .any(|a| a == ["--permission-mode", "manual"])
        );
        if prompt == "fixture continuation" || prompt == "/compact" {
            assert!(args.windows(2).any(|a| a == ["--resume", SESSION]));
        }
        println!(r#"{{"type":"system","subtype":"init","session_id":"{session}"}}"#);
        if prompt == "/compact" {
            println!(
                r#"{{"type":"system","subtype":"compact_boundary","session_id":"{session}","compact_metadata":{{"trigger":"manual","pre_tokens":240000}}}}"#
            );
        }
        println!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"Claude response"}}]}}}}"#
        );
        println!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"Claude response","session_id":"{session}","usage":{{"input_tokens":{input_tokens}}}}}"#
        );
    }
    io::stdout().flush().unwrap();
}

/// A Kiro ACP agent: it logs its arguments and every message to `acp-log` in its working
/// directory and plays one turn, asking permission for its command.
fn acp(args: &[String]) {
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("acp-log")
        .unwrap();
    writeln!(log, "args {}", args.join(" ")).unwrap();
    let field = |line: &str, name: &str| {
        let start = line.find(&format!("\"{name}\":"))? + name.len() + 3;
        let rest = &line[start..];
        Some(rest[..rest.find([',', '}'])?].to_owned())
    };
    let mut lines = io::stdin().lock().lines();
    while let Some(Ok(line)) = lines.next() {
        writeln!(log, "{line}").unwrap();
        let id = field(&line, "id").unwrap_or_default();
        let reply = |result: &str| println!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#);
        if line.contains(r#""method":"initialize""#) {
            reply(r#"{"protocolVersion":1,"agentCapabilities":{}}"#);
        } else if line.contains(r#""method":"session/new""#) {
            reply(
                r#"{"sessionId":"kiro-session","configOptions":[{"id":"model","type":"select","currentValue":"auto","options":[{"value":"auto","name":"Auto"},{"value":"fixture-model","name":"F"}]},{"id":"autopilot","type":"select","currentValue":"off","options":[{"value":"on","name":"On"},{"value":"off","name":"Off"}]}]}"#,
            );
        } else if line.contains(r#""method":"session/load""#) || line.contains("set_config_option")
        {
            reply("{}");
        } else if line.contains(r#""method":"session/prompt""#) {
            let update = |update: &str| {
                println!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"kiro-session","update":{update}}}}}"#
                )
            };
            update(
                r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking"}}"#,
            );
            update(
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Kiro "}}"#,
            );
            update(
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"response"}}"#,
            );
            update(
                r#"{"sessionUpdate":"tool_call","toolCallId":"call-1","kind":"execute","status":"pending","title":"echo","rawInput":{"command":"echo hi"}}"#,
            );
            println!(
                r#"{{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{{"sessionId":"kiro-session","toolCall":{{"toolCallId":"call-1"}},"options":[{{"optionId":"yes","name":"Allow once","kind":"allow_once"}},{{"optionId":"no","name":"Deny","kind":"reject_once"}}]}}}}"#
            );
            let Some(Ok(answer)) = lines.next() else {
                return;
            };
            writeln!(log, "{answer}").unwrap();
            update(
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed","rawOutput":{"exitCode":0,"stdout":"hi"}}"#,
            );
            update(
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Kiro done"}}"#,
            );
            reply(r#"{"stopReason":"end_turn"}"#);
        }
    }
}

/// An fx ACP agent (`fx acp`): it logs every message to `acp-log` in its working directory and
/// plays one turn, asking permission for its command. Its session offers two backends, whose
/// models differ, an effort and a mode; the prompt `fixture hold` waits for the cancel.
fn fx_acp() {
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("acp-log")
        .unwrap();
    let field = |line: &str, name: &str| {
        let start = line.find(&format!("\"{name}\":"))? + name.len() + 3;
        let rest = &line[start..];
        Some(rest[..rest.find([',', '}'])?].to_owned())
    };
    let options = |backend: &str| {
        let models = if backend == "gateway" {
            r#"{"value":"gw-model","name":"G"}"#
        } else {
            r#"{"value":"cx-default","name":"D"},{"value":"cx-model","name":"C"}"#
        };
        format!(
            r#"[{{"id":"provider","type":"select","currentValue":"{backend}","options":[{{"value":"gateway","name":"G"}},{{"value":"codex","name":"C"}}]}},{{"id":"model","type":"select","currentValue":"{}","options":[{models}]}},{{"id":"effort","type":"select","currentValue":"low","options":[{{"value":"low","name":"Low"}},{{"value":"medium","name":"Medium"}},{{"value":"high","name":"High"}}]}},{{"id":"mode","type":"select","category":"mode","currentValue":"ask","options":[{{"value":"ask","name":"Ask"}},{{"value":"auto","name":"Auto"}},{{"value":"full-access","name":"Full"}}]}}]"#,
            if backend == "gateway" {
                "gw-model"
            } else {
                "cx-default"
            }
        )
    };
    let mut lines = io::stdin().lock().lines();
    while let Some(Ok(line)) = lines.next() {
        writeln!(log, "{line}").unwrap();
        let id = field(&line, "id").unwrap_or_default();
        let reply = |result: &str| println!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#);
        if line.contains(r#""method":"initialize""#) {
            reply(
                r#"{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"authMethods":[]}"#,
            );
        } else if line.contains(r#""method":"session/new""#) {
            reply(&format!(
                r#"{{"sessionId":"fx-session","configOptions":{},"modes":{{"currentModeId":"ask","availableModes":[{{"id":"ask"}},{{"id":"code"}},{{"id":"full-access"}}]}}}}"#,
                options("gateway")
            ));
        } else if line.contains(r#""method":"session/load""#) {
            reply(&format!(
                r#"{{"configOptions":{},"modes":{{"currentModeId":"ask","availableModes":[{{"id":"ask"}},{{"id":"code"}},{{"id":"full-access"}}]}}}}"#,
                options("gateway")
            ));
        } else if line.contains(r#""configId":"provider""#) {
            // The model catalog changes with the backend.
            let backend = if line.contains(r#""value":"codex""#) {
                "codex"
            } else {
                "gateway"
            };
            reply(&format!(r#"{{"configOptions":{}}}"#, options(backend)));
        } else if line.contains("set_config_option") {
            reply("{}");
        } else if line.contains(r#""method":"session/prompt""#) {
            let update = |update: &str| {
                println!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"fx-session","update":{update}}}}}"#
                )
            };
            // A replayed message is no part of the turn.
            println!(
                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"fx-session","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"replayed"}},"_meta":{{"isReplay":true}}}}}}}}"#
            );
            update(
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"fx response"}}"#,
            );
            if line.contains("fixture hold") {
                update(
                    r#"{"sessionUpdate":"tool_call","toolCallId":"call-1","kind":"execute","status":"in_progress","title":"sleep"}"#,
                );
                // Only the cancel ends the turn.
                while let Some(Ok(next)) = lines.next() {
                    writeln!(log, "{next}").unwrap();
                    if next.contains("session/cancel") {
                        break;
                    }
                }
                reply(r#"{"stopReason":"cancelled"}"#);
                continue;
            }
            update(
                r#"{"sessionUpdate":"tool_call","toolCallId":"call-1","kind":"execute","status":"pending","title":"echo","rawInput":{"command":"echo hi"}}"#,
            );
            println!(
                r#"{{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{{"sessionId":"fx-session","toolCall":{{"toolCallId":"call-1"}},"options":[{{"optionId":"yes","name":"Allow once","kind":"allow_once"}},{{"optionId":"no","name":"Deny","kind":"reject_once"}}]}}}}"#
            );
            let Some(Ok(answer)) = lines.next() else {
                return;
            };
            writeln!(log, "{answer}").unwrap();
            update(
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed","rawOutput":{"exitCode":0,"stdout":"hi"}}"#,
            );
            update(
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"fx done"}}"#,
            );
            reply(r#"{"stopReason":"end_turn"}"#);
        }
    }
}

/// Antigravity's ACP agent (`agy acp --gemini-dir <profile> ...`): it logs its arguments, the
/// environment it was given and every message to `acp-log` in its working directory, and plays
/// one turn whose command line asks permission. `agy-version` in that folder names its version;
/// with `agy-signed-out` there, authenticating prints a sign-in link and waits.
fn agy_acp(args: &[String]) {
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("acp-log")
        .unwrap();
    writeln!(log, "args {}", args.join(" ")).unwrap();
    for key in [
        "GEMINI_HOME",
        "AGY_ACP_FORCE_FILE_STORAGE",
        "AGY_CLI_DISABLE_AUTO_UPDATE",
        "GEMINI_API_KEY",
        "SSH_CONNECTION",
    ] {
        writeln!(log, "env {key}={}", env::var(key).unwrap_or_default()).unwrap();
    }
    writeln!(
        log,
        "env BROWSER set={}",
        env::var("BROWSER").is_ok_and(|b| b.contains("__T3_ANTIGRAVITY_AUTH_URL__"))
    )
    .unwrap();
    let settings =
        fs::read_to_string(std::path::Path::new(&args[2]).join("antigravity-acp/settings.json"))
            .unwrap_or_default();
    writeln!(log, "settings {}", settings.trim()).unwrap();
    let version = fs::read_to_string("agy-version").unwrap_or_else(|_| "1.5.22".into());
    let field = |line: &str, name: &str| {
        let start = line.find(&format!("\"{name}\":"))? + name.len() + 3;
        let rest = &line[start..];
        Some(rest[..rest.find([',', '}'])?].to_owned())
    };
    let options = r#"[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-a","options":[{"value":"gemini-a","name":"Gemini A"},{"value":"gemini-b","name":"Gemini B"}]},{"id":"thinking_level","name":"Thinking","category":"thought_level","type":"select","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]},{"id":"mode","name":"Mode","category":"mode","type":"select","currentValue":"default","options":[{"value":"default","name":"Default"},{"value":"auto","name":"Auto"}]}]"#;
    let mut lines = io::stdin().lock().lines();
    while let Some(Ok(line)) = lines.next() {
        writeln!(log, "{line}").unwrap();
        let id = field(&line, "id").unwrap_or_default();
        let reply = |result: &str| println!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#);
        if line.contains(r#""method":"initialize""#) {
            println!("agy log line before the reply");
            reply(&format!(
                r#"{{"protocolVersion":1,"agentInfo":{{"name":"agy","version":"{}"}},"agentCapabilities":{{"sessionCapabilities":{{"resume":{{}}}}}}}}"#,
                version.trim()
            ));
        } else if line.contains(r#""method":"authenticate""#) {
            if std::path::Path::new("agy-signed-out").exists() {
                println!(
                    "Open the following link to authenticate the ACP server: https://accounts.google.com/o/oauth2/v2/auth"
                );
                // agy waits for the browser.
                while let Some(Ok(next)) = lines.next() {
                    writeln!(log, "{next}").unwrap();
                }
                return;
            }
            reply("{}");
        } else if line.contains(r#""method":"session/new""#) {
            reply(&format!(
                r#"{{"sessionId":"ag-session","configOptions":{options}}}"#
            ));
        } else if line.contains(r#""method":"session/resume""#) {
            reply(&format!(r#"{{"configOptions":{options}}}"#));
        } else if line.contains("set_config_option") || line.contains("session/set_mode") {
            reply("{}");
        } else if line.contains(r#""method":"session/prompt""#) {
            let update = |update: &str| {
                println!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"ag-session","update":{update}}}}}"#
                )
            };
            update(
                r#"{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"goal","description":"Set a goal"}]}"#,
            );
            update(
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"agy response"}}"#,
            );
            update(
                r#"{"sessionUpdate":"tool_call","toolCallId":"call-1","status":"pending","title":"Run","rawInput":{"CommandLine":"echo hi"}}"#,
            );
            println!(
                r#"{{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{{"sessionId":"ag-session","toolCall":{{"toolCallId":"call-1"}},"options":[{{"optionId":"yes","name":"Allow once","kind":"allow_once"}},{{"optionId":"no","name":"Deny","kind":"reject_once"}}]}}}}"#
            );
            let Some(Ok(answer)) = lines.next() else {
                return;
            };
            writeln!(log, "{answer}").unwrap();
            update(
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed","rawOutput":{"combinedOutput":"hi","exitCode":0}}"#,
            );
            update(
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"agy done"}}"#,
            );
            reply(r#"{"stopReason":"end_turn"}"#);
        }
    }
}
