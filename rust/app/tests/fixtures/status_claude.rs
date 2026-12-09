//! A fake `claude` for the provider-status parity scenario and unit test. `--version` prints the
//! text of `<this executable>.txt`'s `--version` line, or exits 1 without one. Any other start
//! reads stream-json lines: an `initialize` control request is answered from the file's
//! `initialize` line, `initialize<TAB>raw JSON response`, with `initialize<TAB>ERROR<TAB>message`
//! for an error response and `initialize<TAB>EXIT` for exiting without answering.
//! What each start saw lands in `<this executable>.version` or `.initialize`.
use std::io::{self, BufRead, Write};

fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn main() {
    let exe = std::env::current_exe().unwrap();
    let table = std::fs::read_to_string(exe.with_extension("txt")).unwrap_or_default();
    let answer = |key: &str| {
        table
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('\t'))
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = if args == ["--version"] {
        "version"
    } else {
        "initialize"
    };
    let variable = |name: &str| std::env::var(name).ok();
    let mut seen = format!(
        "args: [{}]\nentrypoint: {:?}\nconfig dir: {:?}\nprobe marker: {:?}\nclaudecode: {:?}\nmise: {:?}\nmcp: {:?}\nide: {:?} {:?}\nterminal: {:?}\ncwd: {}\n",
        args.iter()
            .map(|arg| quote(arg))
            .collect::<Vec<_>>()
            .join(","),
        variable("CLAUDE_CODE_ENTRYPOINT"),
        variable("CLAUDE_CONFIG_DIR"),
        variable("T3_TEST_CLAUDE_PROBE"),
        variable("CLAUDECODE"),
        variable("MISE_OFFLINE"),
        variable("ENABLE_CLAUDEAI_MCP_SERVERS"),
        variable("CLAUDE_CODE_AUTO_CONNECT_IDE"),
        variable("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL"),
        variable("FORCE_CODE_TERMINAL"),
        std::env::current_dir().unwrap().display(),
    );
    if mode == "version" {
        std::fs::write(exe.with_extension(mode), seen).unwrap();
        match answer("--version") {
            Some(text) => println!("{text}"),
            None => std::process::exit(1),
        }
        return;
    }
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        seen.push_str(&format!("stdin: {line}\n"));
        if !line.contains("\"initialize\"") {
            continue;
        }
        std::fs::write(exe.with_extension(mode), &seen).unwrap();
        let Some((_, rest)) = line.split_once("\"request_id\":\"") else {
            continue;
        };
        let id = rest.split('"').next().unwrap();
        let reply = match answer("initialize") {
            Some("EXIT") | None => std::process::exit(1),
            Some(error) if error.starts_with("ERROR\t") => format!(
                r#"{{"type":"control_response","response":{{"subtype":"error","request_id":"{id}","error":"{}"}}}}"#,
                &error["ERROR\t".len()..]
            ),
            Some(result) => format!(
                r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"{id}","response":{result}}}}}"#
            ),
        };
        println!("{reply}");
        io::stdout().flush().unwrap();
    }
}
