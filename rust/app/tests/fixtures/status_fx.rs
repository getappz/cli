//! A fake `fx` for the fx provider-status parity scenario. Its answers come from
//! `<this executable>.txt`, one `key<TAB>...` line each:
//! - `--version<TAB>code<TAB>text`: what `--version` exits with and prints (no line: exit 1);
//! - `status<TAB>backend<TAB>code<TAB>text`: the same for `status --json`, where `backend` is
//!   what `FX_PROVIDER` names, or `-` when the variable is not set;
//! - `models<TAB>backend<TAB>code<TAB>text`: the same for `models --json`.
//!
//! `\n` in a text stands for a line break. What each start saw (arguments, `MISE_OFFLINE`,
//! `FX_PROVIDER`, `FX_MODEL`) lands in `<this executable>.<mode>`, where the mode is `version`,
//! `status-<backend>` or `models-<backend>`.
use std::io::Write;

fn main() {
    let exe = std::env::current_exe().unwrap();
    let table = std::fs::read_to_string(exe.with_extension("txt")).unwrap_or_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let backend = std::env::var("FX_PROVIDER").unwrap_or_else(|_| "-".into());
    let (mode, key) = match args.first().map(String::as_str) {
        Some("--version") => ("version".to_owned(), "--version".to_owned()),
        Some(command @ ("status" | "models")) => (
            format!("{command}-{backend}"),
            format!("{command}\t{backend}"),
        ),
        _ => ("other".to_owned(), String::new()),
    };
    let seen = format!(
        "args: {args:?}\nmise: {:?}\nprovider: {:?}\nmodel: {:?}\n",
        std::env::var("MISE_OFFLINE").ok(),
        std::env::var("FX_PROVIDER").ok(),
        std::env::var("FX_MODEL").ok(),
    );
    std::fs::write(exe.with_extension(&mode), seen).unwrap();
    let answer = table
        .lines()
        .find_map(|line| line.strip_prefix(&key)?.strip_prefix('\t'))
        .and_then(|rest| rest.split_once('\t'));
    let Some((code, text)) = answer else {
        std::process::exit(1);
    };
    print!("{}", text.replace("\\n", "\n"));
    std::io::stdout().flush().unwrap();
    std::process::exit(code.parse().unwrap());
}
