use std::io::{self, BufRead};

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--version"] {
        println!("muse 1.4.6");
        return;
    }
    if args
        != [
            "serve",
            "--disable-shell",
            "--disable-write",
            "--no-session-log",
        ]
    {
        return;
    }
    assert_eq!(std::env::var("MUSE_NO_AUTO_UPDATE").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MISE_OFFLINE").as_deref(), Ok("1"));
    assert!(std::env::var_os("META_API_KEY").is_none());
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        if !line.contains("\"initialize\"") {
            continue;
        }
        let (_, rest) = line.split_once("\"id\"").unwrap();
        let (_, rest) = rest.split_once(':').unwrap();
        let id = rest.trim_start().split([',', '}']).next().unwrap().trim();
        let home = std::env::var("MUSE_USAGE_FIXTURE_HOME").unwrap();
        // Debug formatting quotes the fixture's ordinary filesystem path for JSON.
        println!(
            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"schema":{{"version":1,"fingerprint":"fixture"}},"grantedCapabilities":[],"museHome":{home:?}}}}}"#
        );
    }
}
