use std::io::{self, BufRead, Write};

fn main() {
    if std::env::args().any(|arg| arg == "--version") {
        println!("2.1.339 (Claude Code)");
        return;
    }
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let Some((_, rest)) = line.split_once("\"request_id\":\"") else {
            continue;
        };
        let id = rest.split('"').next().unwrap();
        let response = if line.contains("\"initialize\"") {
            r#"{"commands":[],"agents":[],"models":[],"output_style":"default","available_output_styles":["default"],"account":{"email":"claude@example.test","apiProvider":"firstParty","subscriptionType":"pro","tokenSource":"oauth"}}"#
        } else if line.contains("\"get_usage\"") {
            assert!(line.contains("\"skip_behaviors\":true"));
            r#"{"session":{},"subscription_type":"pro","rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":12.5,"resets_at":"2033-05-18T03:33:20Z"},"seven_day":{"utilization":45,"resets_at":null}}}"#
        } else {
            "{}"
        };
        println!(r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"{id}","response":{response}}}}}"#);
        io::stdout().flush().unwrap();
    }
}
