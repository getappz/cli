//! Stands in for the `tailscale` command. It never reaches a real tailnet: all it reads and writes
//! are files beside itself. `status.json`, `prefs.json` and `serve.json` are what it reports,
//! `fail-<command>` makes a command print that file to stderr and fail, `off-ignored` keeps routes,
//! and every command run is appended to `calls.log`.
use serde_json::{Value, json};
use std::{fs, io::Write, process::exit};

fn main() {
    let dir = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let args: Vec<String> = std::env::args().skip(1).collect();
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("calls.log"))
            .unwrap(),
        "{}",
        args.join(" ")
    )
    .unwrap();
    let command = match args.first().map(String::as_str) {
        Some("serve") if args.iter().any(|arg| arg == "status") => "serve-status",
        Some(command) => command,
        None => exit(2),
    };
    if let Ok(error) = fs::read_to_string(dir.join(format!("fail-{command}"))) {
        eprint!("{error}");
        exit(1);
    }
    let read = |file: &str| fs::read_to_string(dir.join(file));
    match command {
        "status" => match read("status.json") {
            Ok(status) => print!("{status}"),
            Err(_) => {
                eprint!("tailscale is stopped");
                exit(1);
            }
        },
        "debug" => print!("{}", read("prefs.json").unwrap_or_else(|_| "{}".into())),
        "serve-status" => print!("{}", read("serve.json").unwrap_or_else(|_| "{}".into())),
        "serve" => {
            let mut config: Value = read("serve.json")
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_else(|| json!({}));
            let flag = |name: &str| {
                args.iter()
                    .find_map(|arg| arg.strip_prefix(name))
                    .map(str::to_owned)
            };
            if args.last().is_some_and(|arg| arg == "off") {
                if dir.join("off-ignored").exists() {
                    return;
                }
                if let Some(port) = flag("--tcp=") {
                    config["TCP"].as_object_mut().map(|tcp| tcp.remove(&port));
                } else if let (Some(port), Some(mount)) = (flag("--https="), flag("--set-path="))
                    && let Some(web) = config["Web"].as_object_mut()
                {
                    for (host, site) in web.iter_mut() {
                        if host.ends_with(&format!(":{port}")) {
                            site["Handlers"]
                                .as_object_mut()
                                .map(|handlers| handlers.remove(&mount));
                        }
                    }
                    web.retain(|_, site| {
                        site["Handlers"].as_object().is_some_and(|h| !h.is_empty())
                    });
                }
            } else {
                let port = flag("--https=").unwrap();
                let name = read("status.json")
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .and_then(|status| status["Self"]["DNSName"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                let host = format!("{}:{port}", name.trim_end_matches('.'));
                config["Web"][host]["Handlers"]["/"]["Proxy"] = args.last().unwrap().clone().into();
            }
            fs::write(dir.join("serve.json"), config.to_string()).unwrap();
        }
        _ => exit(2),
    }
}
