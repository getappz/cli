use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    path::Path,
};

#[path = "delivery_store.rs"]
mod store;
#[cfg(test)]
pub(super) use store::deliver;
use store::index;
pub(in crate::serve) use store::opened_path;

pub(in crate::serve) fn list(
    authority: &crate::serve::auth::Authority,
    session: &str,
    thread: &str,
) -> rusqlite::Result<Value> {
    let db = index(authority.dir())?;
    let mut query = db.prepare("SELECT id, run_id, run_ordinal, name, size_bytes FROM delivered_files WHERE thread_id=?1 ORDER BY run_ordinal DESC, rowid DESC LIMIT 200")?;
    let rows = query.query_map([thread], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut files = Vec::new();
    for row in rows {
        let (id, run, ordinal, name, size) = row?;
        let signed = super::issue_view(
            authority,
            session,
            &json!({"attachmentId":id,"fileName":name}),
        );
        files.push(json!({"id":id,"runId":run,"runOrdinal":ordinal,"name":name,"sizeBytes":size,"downloadUrl":signed.and_then(|url| url.get("relativeUrl").cloned())}));
    }
    Ok(json!({"files":files}))
}

pub(crate) fn run(dir: &Path, run: &str) -> io::Result<()> {
    use std::io::BufRead;
    let mut output = io::stdout().lock();
    let mut input = io::stdin().lock();
    loop {
        let mut line = String::new();
        if (&mut input).take(65537).read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line.len() > 65536 {
            return Err(io::Error::other("MCP message is too large"));
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = message.get("id") else {
            continue;
        };
        let result = match message["method"].as_str() {
            Some("initialize") => {
                json!({"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"T3 Delivered Files","version":env!("CARGO_PKG_VERSION")}}})
            }
            Some("ping") => json!({"result":{}}),
            Some("tools/list") => {
                json!({"result":{"tools":[{"name":"present_files","description":"Deliver a finished file from the current workspace to the user as a downloadable result.","inputSchema":{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative path to the finished file"}},"required":["path"]}}]}})
            }
            Some("tools/call") if message["params"]["name"] == "present_files" => {
                match store::present(dir, run, None, &message["params"]["arguments"]) {
                    Ok(file) => {
                        json!({"result":{"structuredContent":file,"content":[{"type":"text","text":"File delivered."}]}})
                    }
                    Err(error) => {
                        json!({"result":{"isError":true,"content":[{"type":"text","text":error}]}})
                    }
                }
            }
            _ => json!({"error":{"code":-32601,"message":"Method not found"}}),
        };
        let mut reply = json!({"jsonrpc":"2.0","id":id});
        reply
            .as_object_mut()
            .unwrap()
            .extend(result.as_object().unwrap().clone());
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
}
