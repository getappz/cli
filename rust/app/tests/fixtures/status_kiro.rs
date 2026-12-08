//! A fake `kiro-cli` for the Kiro provider-status parity scenario. Its answers come from
//! `<this executable>.txt`, one `key<TAB>...` line each:
//! - `--version<TAB>code<TAB>text`: what `--version` exits with and prints (no line: exit 1);
//! - `whoami<TAB>code<TAB>text`: the same for `whoami --format json`;
//! - `models<TAB>code<TAB>text`: the same for `chat --list-models --format json`;
//! - `initialize<TAB>result` and `template<TAB>result`: the ACP results of `initialize` and
//!   `_kiro/config/template` once started as `acp ...`; `EXIT` exits instead of answering.
//!
//! `\n` in a text stands for a line break. What each start saw (arguments, `MISE_OFFLINE`, the
//! working directory and every ACP line) lands in `<this executable>.<mode>`.
use std::io::{self, BufRead, Write};

fn main() {
    let exe = std::env::current_exe().unwrap();
    let table = std::fs::read_to_string(exe.with_extension("txt")).unwrap_or_default();
    let answer = |key: &str| {
        table
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('\t'))
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = match args.first().map(String::as_str) {
        Some("--version") => "version",
        Some("whoami") => "whoami",
        Some("chat") => "models",
        Some("acp") => "acp",
        _ => "other",
    };
    let mut seen = format!(
        "args: {args:?}\nmise: {:?}\ncwd: {}\n",
        std::env::var("MISE_OFFLINE").ok(),
        std::env::current_dir().unwrap().display(),
    );
    if mode != "acp" {
        std::fs::write(exe.with_extension(mode), &seen).unwrap();
        let key = if mode == "version" { "--version" } else { mode };
        let Some((code, text)) = answer(key).and_then(|line| line.split_once('\t')) else {
            std::process::exit(1);
        };
        print!("{}", text.replace("\\n", "\n"));
        io::stdout().flush().unwrap();
        std::process::exit(code.parse().unwrap());
    }
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        seen.push_str(&format!("stdin: {line}\n"));
        std::fs::write(exe.with_extension(mode), &seen).unwrap();
        let Some((_, rest)) = line.split_once("\"id\":") else {
            continue;
        };
        let id: String = rest
            .chars()
            .take_while(|c| !matches!(c, ',' | '}'))
            .collect();
        let key = if line.contains("\"method\":\"initialize\"") {
            "initialize"
        } else if line.contains("\"method\":\"_kiro/config/template\"") {
            "template"
        } else {
            println!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32601,"message":"Method not found"}}}}"#
            );
            io::stdout().flush().unwrap();
            continue;
        };
        match answer(key) {
            Some("EXIT") | None => std::process::exit(1),
            Some(result) => println!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#),
        }
        io::stdout().flush().unwrap();
    }
}
