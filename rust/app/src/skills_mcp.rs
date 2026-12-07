use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    path::Path,
};

const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18"];
const INSTRUCTIONS: &str = "When a task could benefit from an installed Agent Skill, use t3_skill_list to search the T3 environment's skill library. Use t3_skill_load to get the matching skill's instructions, then t3_skill_read_file for any bundled reference you need.";
const LIST: &str = "t3_skill_list";
const LOAD: &str = "t3_skill_load";
const READ_FILE: &str = "t3_skill_read_file";

pub(crate) fn run(state: &Path) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut input)
            .take(MAX_REQUEST_BYTES + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.len() as u64 > MAX_REQUEST_BYTES {
            return Err(io::Error::other("MCP message is too large"));
        }
        let reply = match serde_json::from_slice(&line) {
            Ok(message) => respond(state, message),
            Err(_) => Some(rpc_error(&Value::Null, -32700, "Parse error")),
        };
        if let Some(reply) = reply {
            let bytes = serde_json::to_vec(&reply)?;
            if bytes.len() >= MAX_RESPONSE_BYTES {
                let result = tool_error("Skill response exceeds the MCP size limit.");
                writeln!(output, "{}", rpc_result(&reply["id"], result))?;
            } else {
                output.write_all(&bytes)?;
                output.write_all(b"\n")?;
            }
            output.flush()?;
        }
    }
}

fn respond(state: &Path, message: Value) -> Option<Value> {
    let id = &message["id"];
    let method = message["method"].as_str();
    if message["jsonrpc"] != "2.0"
        || method.is_none()
        || (message.get("id").is_some() && !(id.is_string() || id.is_number()))
    {
        return Some(rpc_error(&Value::Null, -32600, "Invalid Request"));
    }
    message.get("id")?;
    let params = &message["params"];
    let result = match method.unwrap() {
        "initialize" => {
            let Some(requested) = params["protocolVersion"].as_str() else {
                return Some(rpc_error(id, -32602, "Missing protocolVersion"));
            };
            let version = PROTOCOL_VERSIONS
                .iter()
                .copied()
                .find(|version| *version == requested)
                .unwrap_or(PROTOCOL_VERSIONS[0]);
            json!({
                "protocolVersion":version,
                "capabilities":{"tools":{}},
                "serverInfo":{"name":"T3 Skills","version":env!("CARGO_PKG_VERSION")},
                "instructions":INSTRUCTIONS
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools":[
            tool(LIST, "Search for relevant installed Agent Skills. Returns names and descriptions.", &["query"], &[]),
            tool(LOAD, "Load an installed Agent Skill's instructions and bundled reference paths by exact name.", &["name"], &["name"]),
            tool(READ_FILE, "Read a text reference by its path relative to the loaded Agent Skill bundle.", &["name", "path"], &["name", "path"])
        ]}),
        "tools/call" => return Some(call(state, id, params)),
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(rpc_result(id, result))
}

fn tool(name: &str, description: &str, properties: &[&str], required: &[&str]) -> Value {
    let properties = properties
        .iter()
        .map(|&key| (key.to_owned(), json!({"type":"string"})))
        .collect::<serde_json::Map<_, _>>();
    json!({
        "name":name,
        "description":description,
        "annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false},
        "inputSchema":{
            "type":"object",
            "properties":properties,
            "required":required,
            "additionalProperties":false
        }
    })
}

fn call(state: &Path, id: &Value, params: &Value) -> Value {
    let empty = serde_json::Map::new();
    let arguments = match params.get("arguments") {
        None => &empty,
        Some(value) => match value.as_object() {
            Some(arguments) => arguments,
            None => return rpc_error(id, -32602, "Tool arguments must be an object"),
        },
    };
    let get = |key| arguments.get(key).and_then(Value::as_str);
    let result = match params["name"].as_str() {
        Some(LIST) if arguments.is_empty() || (arguments.len() == 1 && get("query").is_some()) => {
            crate::skills::list(state, get("query")).map(|skills| json!({"skills":skills}))
        }
        Some(LOAD)
            if arguments.len() == 1
                && let Some(name) = get("name") =>
        {
            crate::skills::load(state, name).map(|skill| json!(skill))
        }
        Some(READ_FILE)
            if arguments.len() == 2
                && let (Some(name), Some(path)) = (get("name"), get("path")) =>
        {
            crate::skills::read_file(state, name, path).map(|text| json!({"text":text}))
        }
        Some(LIST | LOAD | READ_FILE) => return rpc_error(id, -32602, "Invalid tool arguments"),
        _ => return rpc_error(id, -32602, "Unknown skill tool"),
    };
    let result = match result {
        Ok(data) => {
            let text = data["text"]
                .as_str()
                .map_or_else(|| data.to_string(), str::to_owned);
            json!({"structuredContent":data,"content":[{"type":"text","text":text}]})
        }
        Err(message) => tool_error(&message),
    };
    rpc_result(id, result)
}

fn tool_error(message: &str) -> Value {
    json!({"isError":true,"content":[{"type":"text","text":message}]})
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
