use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Client {
    fn start(state: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .arg("__skills-mcp")
            .arg(state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
        }
    }

    fn receive(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(
            self.output.read_line(&mut line).unwrap(),
            0,
            "expected MCP reply"
        );
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("invalid MCP reply: {line}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","id":"request-1","method":method,"params":params})
        )
        .unwrap();
        let reply = self.receive();
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], "request-1");
        reply
    }

    fn initialize(&mut self) -> Value {
        let reply = self.request(
            "initialize",
            json!({
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"skill-mcp-test","version":"1"}
            }),
        );
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        reply
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn handshake_advertises_only_skill_read_tools() {
    let state = tempfile::Builder::new()
        .prefix("t3 state ")
        .tempdir()
        .unwrap();
    let mut client = Client::start(state.path());
    let hello = client.initialize();
    assert_eq!(hello["result"]["protocolVersion"], "2025-11-25");
    let instructions = hello["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("t3_skill_list"));
    assert!(instructions.contains("t3_skill_load"));
    let reply = client.request("tools/list", json!({}));
    let tools = reply["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["t3_skill_list", "t3_skill_load", "t3_skill_read_file"]
    );
    for tool in tools {
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["annotations"]["destructiveHint"], false);
        assert_eq!(tool["annotations"]["openWorldHint"], false);
    }
    assert_eq!(tools[2]["inputSchema"]["required"], json!(["name", "path"]));
    assert_eq!(client.request("ping", json!({}))["result"], json!({}));
    assert_eq!(
        client.call("t3_skill_remove", json!({"name":"test"}))["error"]["code"],
        -32602
    );
}

#[test]
fn skill_tools_read_metadata_instructions_and_references_within_the_library() {
    let state = tempfile::tempdir().unwrap();
    let bundle = state.path().join("skills").join("fixture-skill");
    fs::create_dir_all(bundle.join("references")).unwrap();
    fs::write(
        bundle.join("SKILL.md"),
        "---\nname: fixture-skill\ndescription: Explains fixture workflows\n---\n\nRead the reference for the token.\n",
    )
    .unwrap();
    fs::write(
        bundle.join("references/workflow token.txt"),
        "fixture token\n",
    )
    .unwrap();
    fs::write(bundle.join("references/large.txt"), "x".repeat(128 * 1024)).unwrap();
    let outside = state.path().join("outside.txt");
    fs::write(&outside, "outside token").unwrap();
    let orphan = state.path().join("skills").join("orphan");
    fs::create_dir(&orphan).unwrap();
    fs::write(orphan.join("private.txt"), "orphan token").unwrap();
    let mut client = Client::start(state.path());
    client.initialize();

    let listed = client.call("t3_skill_list", json!({"query":"WORKFLOWS"}));
    assert_eq!(
        listed["result"]["structuredContent"]["skills"],
        json!([{"name":"fixture-skill","description":"Explains fixture workflows"}]),
    );
    let omitted = client.request("tools/call", json!({"name":"t3_skill_list"}));
    assert_eq!(
        omitted["result"]["structuredContent"],
        listed["result"]["structuredContent"]
    );
    let loaded = client.call("t3_skill_load", json!({"name":"fixture-skill"}));
    let skill = &loaded["result"]["structuredContent"];
    assert!(
        skill["instructions"]
            .as_str()
            .unwrap()
            .contains("Read the reference")
    );
    assert!(
        skill["files"]
            .as_array()
            .unwrap()
            .contains(&json!("references/workflow token.txt"))
    );
    let reference = client.call(
        "t3_skill_read_file",
        json!({"name":"fixture-skill","path":"references/workflow token.txt"}),
    );
    assert_eq!(
        reference["result"]["structuredContent"]["text"],
        "fixture token\n"
    );
    for malformed in [
        json!([]),
        json!({"query":1}),
        json!({"environmentId":"elsewhere"}),
    ] {
        assert_eq!(
            client.call("t3_skill_list", malformed)["error"]["code"],
            -32602
        );
    }
    assert_eq!(
        client.call("t3_skill_load", json!({}))["error"]["code"],
        -32602
    );
    assert_eq!(
        client.call("t3_skill_load", json!({"name":"missing"}))["result"]["isError"],
        true
    );
    let orphan_read = client.call(
        "t3_skill_read_file",
        json!({"name":"orphan","path":"private.txt"}),
    );
    assert_eq!(orphan_read["result"]["isError"], true);
    assert!(!orphan_read.to_string().contains("orphan token"));
    for path in ["../../outside.txt", "references/large.txt"] {
        let error = client.call(
            "t3_skill_read_file",
            json!({"name":"fixture-skill","path":path}),
        );
        assert_eq!(error["result"]["isError"], true);
        assert!(!error.to_string().contains("outside token"));
    }
    let link = bundle.join("references/escape.txt");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    #[cfg(windows)]
    match std::os::windows::fs::symlink_file(&outside, &link) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(1314) => return,
        Err(error) => panic!("failed to create the test symlink: {error}"),
    }
    let response = client.call(
        "t3_skill_read_file",
        json!({"name":"fixture-skill","path":"references/escape.txt"}),
    );
    assert_eq!(response["result"]["isError"], true);
    assert!(!response.to_string().contains("outside token"));
}

#[test]
fn framing_bounds_lines_and_recovers_from_malformed_json() {
    let state = tempfile::tempdir().unwrap();
    let mut client = Client::start(state.path());
    client.initialize();
    writeln!(client.input.as_mut().unwrap(), "{{").unwrap();
    let error = client.receive();
    assert_eq!(error["id"], Value::Null);
    assert_eq!(error["error"]["code"], -32700);
    assert_eq!(client.request("ping", json!({}))["result"], json!({}));
    let mut input = client.input.take().unwrap();
    input.write_all(&vec![b' '; 65_537]).unwrap();
    drop(input);
    assert!(!client.child.wait().unwrap().success());
}
