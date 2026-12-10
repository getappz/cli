//! A fake `codex` for the provider-status parity scenario and unit test. It answers each
//! app-server method from `<this executable>.txt`, one `method<TAB>raw JSON result` per line, or
//! `method<TAB>ERROR<TAB>message` for a JSON-RPC error. Methods the file omits answer an empty list.
//! `--version` prints the `--version` line's text, or exits 1 without one.
use std::io::{self, BufRead, Write};

fn main() {
    let table = std::env::current_exe()
        .and_then(|exe| std::fs::read_to_string(exe.with_extension("txt")))
        .unwrap_or_default();
    let answer = |method: &str| {
        table
            .lines()
            .find_map(|line| line.strip_prefix(method)?.strip_prefix('\t'))
    };
    let version = std::env::args().any(|arg| arg == "--version");
    let mode = if version { "version" } else { "app-server" };
    let home = std::env::var("CODEX_HOME").unwrap_or_default();
    let marker = std::env::var("T3_TEST_CODEX_PROBE").unwrap_or_default();
    std::fs::write(
        std::env::current_exe().unwrap().with_extension(mode),
        format!(
            "{home}
{marker}"
        ),
    )
    .unwrap();
    if version {
        match answer("--version") {
            Some(text) => println!("{text}"),
            None => std::process::exit(1),
        }
        return;
    }
    std::fs::write(
        std::env::current_exe().unwrap().with_extension("arguments"),
        std::env::args().skip(1).collect::<Vec<_>>().join("\n"),
    ).unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let Some((_, rest)) = line.split_once("\"id\"") else {
            continue;
        };
        let Some((_, rest)) = rest.split_once(':') else {
            continue;
        };
        let id = rest.trim_start().split([',', '}']).next().unwrap().trim();
        let method = [
            "initialize",
            "account/read",
            "config/read",
            "account/rateLimits/read",
            "model/list",
            "skills/list",
        ]
        .into_iter()
        .find(|method| line.contains(&format!("\"{method}\"")));
        let reply = match method.and_then(answer) {
            Some(error) if error.starts_with("ERROR\t") => format!(
                r#"{{"id":{id},"error":{{"code":-32000,"message":"{}"}}}}"#,
                &error["ERROR\t".len()..]
            ),
            Some(result) => format!(r#"{{"id":{id},"result":{result}}}"#),
            None => format!(r#"{{"id":{id},"result":{{"data":[],"nextCursor":null}}}}"#),
        };
        println!("{reply}");
        io::stdout().flush().unwrap();
    }
}
