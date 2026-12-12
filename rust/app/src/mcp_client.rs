use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    io::{self, BufRead, BufReader, Read, Write},
    process::ExitCode,
};

/// For a command with no upper bound on its run time, such as `--wait`.
pub const LONG_LEASE: i64 = 30 * 86_400_000;
/// For everything else: a killed command cannot revoke its session.
pub const SHORT_LEASE: i64 = 10 * 60_000;

pub struct Client {
    agent: ureq::Agent,
    endpoint: String,
    authorization: String,
    session: Option<String>,
    protocol: Option<String>,
    next_id: u64,
    lease: Option<crate::serve::auth::CliSession>,
}

impl Client {
    pub fn local(base: Option<&str>, label: &str) -> Result<Self, String> {
        Self::local_as(base, label, "full-access", LONG_LEASE)
    }

    pub fn local_as(
        base: Option<&str>,
        label: &str,
        access: &str,
        ttl: i64,
    ) -> Result<Self, String> {
        let dir = crate::policy_cli::state_directory(base);
        if !dir.join("server-runtime.json").is_file() {
            return Err(format!(
                "No running Appz Studio server uses {}. Start Appz Studio, then retry.",
                dir.parent().unwrap_or(&dir).display()
            ));
        }
        let lease =
            crate::serve::auth::mcp_session(&dir, label, access, ttl).map_err(|e| e.to_string())?;
        let mut client = Self::connect(
            format!("{}/mcp", lease.origin),
            format!("Bearer {}", lease.token),
            "t3-thread-cli",
        )?;
        client.lease = Some(lease);
        Ok(client)
    }
    pub fn tool(&mut self, tool: &str, args: Value) -> Result<Value, String> {
        let result = self.call(tool, args)?;
        if result["isError"] == true {
            let text = result["content"]
                .as_array()
                .and_then(|a| a.iter().find_map(|p| p["text"].as_str()))
                .unwrap_or("The tool call failed.");
            let decoded: Value = serde_json::from_str(text).unwrap_or_default();
            return Err(decoded["message"].as_str().unwrap_or(text).into());
        }
        result.get("structuredContent").filter(|v|v.is_object()).cloned().ok_or_else(||format!("The server sent an unexpected {tool} result. Update the t3 CLI to match the server."))
    }

    pub fn connect(endpoint: String, authorization: String, name: &str) -> Result<Self, String> {
        let mut client = Self {
            agent: ureq::AgentBuilder::new().redirects(0).build(),
            endpoint,
            authorization,
            session: None,
            protocol: None,
            next_id: 0,
            lease: None,
        };
        let hello=client.request("initialize",json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":name,"version":"0.0.0"}}))?;
        client.protocol = hello["protocolVersion"].as_str().map(str::to_owned);
        client.send(
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            None,
            0,
        )?;
        Ok(client)
    }
    fn http(&self, method: &str) -> ureq::Request {
        let mut req = self
            .agent
            .request(method, &self.endpoint)
            .set("accept", "application/json, text/event-stream")
            .set("authorization", &self.authorization);
        if let Some(id) = &self.session {
            req = req.set("mcp-session-id", id);
        }
        if let Some(version) = &self.protocol {
            req = req.set("mcp-protocol-version", version);
        }
        req
    }
    pub fn call(&mut self, tool: &str, args: Value) -> Result<Value, String> {
        self.request("tools/call", json!({"name":tool,"arguments":args}))
    }
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = format!("t3-cli-{}", self.next_id);
        self.next_id += 1;
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let reply = self
            .send(message, Some(&id), 0)?
            .ok_or_else(|| format!("Appz Studio MCP {method} failed."))?;
        if let Some(error) = reply.get("error") {
            return Err(format!("Appz Studio MCP {method} failed: {error}"));
        }
        reply
            .get("result")
            .cloned()
            .ok_or_else(|| format!("Appz Studio MCP {method} failed."))
    }
    fn send(
        &mut self,
        message: Value,
        id: Option<&str>,
        depth: usize,
    ) -> Result<Option<Value>, String> {
        if depth > 16 {
            return Err("Too many nested MCP requests.".into());
        }
        let response = self
            .http("POST")
            .set("content-type", "application/json")
            .send_string(&message.to_string())
            .map_err(|e| match e {
                ureq::Error::Status(code, _) => {
                    format!("Appz Studio MCP endpoint responded with HTTP {code}.")
                }
                ureq::Error::Transport(t) => t.kind().to_string(),
            })?;
        if !(200..300).contains(&response.status()) {
            return Err(format!(
                "Appz Studio MCP endpoint responded with HTTP {}.",
                response.status()
            ));
        }
        if let Some(session) = response.header("mcp-session-id") {
            self.session = Some(session.to_owned());
        }
        let sse = response
            .header("content-type")
            .unwrap_or("")
            .starts_with("text/event-stream");
        let mut reader = BufReader::new(response.into_reader());
        let mut matched = None;
        let mut consume = |v: Value| -> Result<(), String> {
            for entry in v
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(std::slice::from_ref(&v))
            {
                if let (Some(request), Some(method)) = (entry.get("id"), entry["method"].as_str()) {
                    let reply = if method == "ping" {
                        json!({"jsonrpc":"2.0","id":request,"result":{}})
                    } else {
                        json!({"jsonrpc":"2.0","id":request,"error":{"code":-32601,"message":"Method not found"}})
                    };
                    self.send(reply, None, depth + 1)?;
                } else if id.is_some() && entry["id"].as_str() == id {
                    matched = Some(entry.clone());
                }
            }
            Ok(())
        };
        if sse {
            let mut data = String::new();
            loop {
                let mut line = String::new();
                let bytes = reader
                    .by_ref()
                    .take(16 * 1024 * 1024 + 1)
                    .read_line(&mut line)
                    .map_err(|e| e.to_string())?;
                if data.len() + line.len() > 16 * 1024 * 1024 {
                    return Err("MCP event is too large.".into());
                }
                let line = line.trim_end_matches(['\r', '\n']);
                if line.is_empty() && !data.is_empty() {
                    consume(serde_json::from_str(&data).map_err(|e| e.to_string())?)?;
                    data.clear();
                } else if let Some(field) = line.strip_prefix("data:") {
                    data.push_str(field.strip_prefix(' ').unwrap_or(field));
                    data.push('\n');
                }
                if bytes == 0 {
                    break;
                }
            }
        } else {
            let mut bytes = Vec::new();
            reader
                .take(16 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() > 16 * 1024 * 1024 {
                return Err("MCP response is too large.".into());
            }
            if !bytes.iter().all(u8::is_ascii_whitespace) {
                consume(serde_json::from_slice(&bytes).map_err(|e| e.to_string())?)?;
            }
        }
        Ok(matched)
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        if self.session.is_some() {
            let _ = self.http("DELETE").call();
        }
    }
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? == "__agent-mcp" {
        return Some(match agent_stdio(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Agent MCP: {error}");
                ExitCode::FAILURE
            }
        });
    }
    if args.first()? != "acp-mcp-call" {
        return None;
    }
    Some(match acp_call(&args[1..]) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, s)) => {
            eprintln!("{s}");
            ExitCode::from(code)
        }
    })
}
fn agent_stdio(args: &[OsString]) -> Result<(), String> {
    let [directory, run] = args else {
        return Err("Expected state directory and run id".into());
    };
    let directory = std::path::Path::new(directory);
    if !directory.is_absolute() {
        return Err("Expected absolute state directory".into());
    }
    let lease = crate::serve::auth::agent_mcp_session(directory, &run.to_string_lossy())
        .map_err(|error| error.to_string())?;
    let mut client = Client::connect(
        format!("{}/mcp", lease.origin),
        format!("Bearer {}", lease.token),
        "t3-agent",
    )?;
    client.lease = Some(lease);
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    loop {
        let mut bytes = Vec::new();
        if (&mut input)
            .take(4 * 1024 * 1024 + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(|error| error.to_string())?
            == 0
        {
            return Ok(());
        }
        if bytes.len() > 4 * 1024 * 1024 {
            return Err("MCP request is too large".into());
        }
        let reply = match serde_json::from_slice::<Value>(&bytes) {
            Ok(message)
                if message["jsonrpc"] != "2.0"
                    || !message["method"].is_string()
                    || message
                        .get("id")
                        .is_some_and(|id| !id.is_string() && !id.is_number()) =>
            {
                Some(json!({"jsonrpc":"2.0","id":null,
                    "error":{"code":-32600,"message":"Invalid Request"}}))
            }
            Ok(message) => {
                let id = message.get("id").and_then(Value::as_str).map(str::to_owned);
                // Providers also use numeric ids; send matches string ids internally.
                let original_id = message.get("id").cloned();
                let mut message = message;
                let forwarded_id = original_id
                    .as_ref()
                    .map(|_| id.unwrap_or_else(|| "agent-request".into()));
                if let Some(id) = &forwarded_id {
                    message["id"] = id.clone().into();
                }
                let mut reply = client.send(message, forwarded_id.as_deref(), 0)?;
                if let (Some(reply), Some(id)) = (&mut reply, original_id) {
                    reply["id"] = id;
                }
                reply
            }
            Err(_) => Some(json!({"jsonrpc":"2.0","id":null,
                "error":{"code":-32700,"message":"Parse error"}})),
        };
        if let Some(reply) = reply {
            writeln!(output, "{reply}").map_err(|error| error.to_string())?;
            output.flush().map_err(|error| error.to_string())?;
        }
    }
}
fn acp_call(args: &[OsString]) -> Result<(), (u8, String)> {
    let (Ok(endpoint), Ok(authorization)) = (
        env::var("T3_ACP_MCP_ENDPOINT"),
        env::var("T3_ACP_MCP_AUTHORIZATION"),
    ) else {
        return Err((
            2,
            "acp-mcp-call requires T3_ACP_MCP_ENDPOINT and T3_ACP_MCP_AUTHORIZATION.".into(),
        ));
    };
    let [tool, argument, ..] = args else {
        return Err((
            2,
            "acp-mcp-call requires <tool> and <arguments-json>, or - to read it from stdin.".into(),
        ));
    };
    let raw = if argument == "-" {
        io::read_to_string(io::stdin()).map_err(|e| (1, e.to_string()))?
    } else {
        argument.to_string_lossy().into_owned()
    };
    let args: Value = serde_json::from_str(&raw)
        .map_err(|_| (2, "acp-mcp-call arguments must be valid JSON.".into()))?;
    if !args.is_object() {
        return Err((2, "acp-mcp-call arguments must be a JSON object.".into()));
    }
    let mut client =
        Client::connect(endpoint, authorization, "t3-code-acp-cli").map_err(|e| (1, e))?;
    let mut result = client
        .call(&tool.to_string_lossy(), args)
        .map_err(|e| (1, e))?;
    if let Some(encoded) = result.get("structuredContent").map(Value::to_string)
        && let Some(content) = result.get_mut("content").and_then(Value::as_array_mut)
    {
        content.retain(|part| !(part["type"] == "text" && part["text"].as_str() == Some(&encoded)));
    }
    println!("{result}");
    Ok(())
}
