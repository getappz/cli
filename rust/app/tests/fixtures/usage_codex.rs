use std::io::{self, BufRead, Write};

fn main() {
    let exhausted = std::env::current_exe()
        .ok()
        .and_then(|path| path.file_stem().map(|name| name == "codex-exhausted"))
        .unwrap_or(false);
    if std::env::args().any(|arg| arg == "--version") {
        println!("codex-cli 0.150.0");
        return;
    }
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let Some((_, rest)) = line.split_once("\"id\"") else {
            continue;
        };
        let Some((_, rest)) = rest.split_once(':') else {
            continue;
        };
        let id = rest.trim_start().split([',', '}']).next().unwrap().trim();
        let result = if line.contains("\"initialize\"") {
            r#"{"codexHome":"/fixture","platformFamily":"unix","platformOs":"linux","userAgent":"codex-cli/0.150.0"}"#
        } else if line.contains("\"account/read\"") {
            r#"{"requiresOpenaiAuth":true,"account":{"type":"chatgpt","planType":"plus","email":"fixture@example.test"}}"#
        } else if line.contains("\"config/read\"") {
            r#"{"config":{},"origins":{}}"#
        } else if line.contains("\"account/rateLimits/read\"") {
            if exhausted {
                std::thread::sleep(std::time::Duration::from_millis(250));
                r#"{"accountId":"fixture-account","rateLimits":{"limitId":"codex","primary":{"usedPercent":100,"resetsAt":4070908800},"secondary":{"usedPercent":100,"resetsAt":4102444800}}}"#
            } else {
                r#"{"accountId":"fixture-account","rateLimits":{"limitId":"codex","planType":"plus","primary":{"usedPercent":25,"resetsAt":2000000000},"secondary":{"usedPercent":50,"windowDurationMins":10080}}}"#
            }
        } else {
            r#"{"data":[],"nextCursor":null}"#
        };
        println!(r#"{{"id":{id},"result":{result}}}"#);
        io::stdout().flush().unwrap();
    }
}
