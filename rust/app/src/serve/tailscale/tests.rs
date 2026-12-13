//! Compares the port with what the TypeScript returned, as recorded by
//! `scripts/gen_tailscale_fixtures.mjs`. Nothing here runs a command.
use super::*;
use serde_json::{Value, json};

fn fixture(name: &str) -> Value {
    static FIXTURES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    FIXTURES.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../tests/fixtures/tailscale_parity.json"
        ))
        .unwrap()
    })[name]
        .clone()
}

fn fixtures(name: &str) -> Vec<Value> {
    fixture(name).as_array().unwrap().clone()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn or_parse_error<T>(result: Result<T>, output: impl FnOnce(T) -> Value) -> Value {
    result.map_or_else(|_| json!({"error": "TailscaleStatusParseError"}), output)
}

fn route(route: &Route) -> Value {
    let mut value = json!({"servePort": route.serve_port});
    for (key, field) in [
        ("mount", &route.mount),
        ("host", &route.host),
        ("ambiguous", &route.ambiguous),
        ("owner", &route.owner),
    ] {
        if let Some(field) = field {
            value[key] = json!(field);
        }
    }
    value
}

#[test]
fn status_matches_the_original() {
    for case in fixtures("status") {
        let got = or_parse_error(parse_status(text(&case["input"])), |status| {
            json!({
                "running": status.running,
                "magicDnsName": status.magic_dns_name,
                "tailnetIpv4Addresses": status.tailnet_ipv4_addresses,
                "httpsServeEnabled": status.https_serve_enabled,
            })
        });
        assert_eq!(got, case["output"], "{}", case["input"]);
    }
}

#[test]
fn exit_node_and_ssh_prefs_match_the_original() {
    for case in fixtures("exitNode") {
        let got = or_parse_error(parse_exit_node(text(&case["input"])), |node| {
            node.map_or(
                Value::Null,
                |node| json!({"name": node.name, "online": node.online}),
            )
        });
        assert_eq!(got, case["output"], "{}", case["input"]);
    }
    for case in fixtures("sshEnabled") {
        let got = or_parse_error(parse_ssh_enabled(text(&case["input"])), Value::from);
        assert_eq!(got, case["output"], "{}", case["input"]);
    }
}

#[test]
fn addresses_and_urls_match_the_original() {
    for case in fixtures("ipv4") {
        let input = text(&case["input"]);
        assert_eq!(
            Value::from(is_tailscale_ipv4(input)),
            case["output"],
            "{input:?}"
        );
    }
    for case in fixtures("baseUrl") {
        let input = &case["input"];
        let port = input["servePort"]
            .as_u64()
            .map_or(DEFAULT_SERVE_PORT, |port| port as u16);
        assert_eq!(
            https_base_url(text(&input["magicDnsName"]), port).unwrap(),
            text(&case["output"])
        );
    }
}

#[test]
fn serve_routes_match_the_original() {
    for case in fixtures("routes") {
        let got = parse_routes_to(
            text(&case["status"]),
            text(&case["host"]),
            case["port"].as_u64().unwrap() as u16,
        )
        .map_or(Value::Null, |routes| routes.iter().map(route).collect());
        assert_eq!(
            got, case["routes"],
            "{} from {}",
            case["status"], case["host"]
        );
    }
}

#[test]
fn root_holders_match_the_original() {
    for case in fixtures("holders") {
        let port = case["servePort"].as_u64().unwrap() as u16;
        let got = parse_root_holders(text(&case["status"]), port, "127.0.0.1", 3773).map_or(
            Value::Null,
            |holders| {
                holders
                    .iter()
                    .map(|holder| match holder {
                        RootHolder::Ours => json!({"ours": true}),
                        RootHolder::Other(None) => json!({"ours": false}),
                        RootHolder::Other(Some((host, port))) => {
                            json!({"ours": false, "loopback": {"host": host, "port": port}})
                        }
                    })
                    .collect()
            },
        );
        assert_eq!(got, case["holders"], "port {port}");
    }
}

#[test]
fn off_arguments_match_the_original() {
    for case in fixtures("offArgs") {
        let input = &case["route"];
        let field = |key: &str| input[key].as_str().map(str::to_owned);
        let route = Route {
            serve_port: input["servePort"].as_u64().unwrap(),
            mount: field("mount"),
            host: None,
            ambiguous: None,
            owner: field("owner"),
        };
        assert_eq!(json!(route.off_args()), case["args"], "{input}");
    }
}

#[test]
fn pair_targets_and_refusals_match_the_original() {
    for case in fixtures("localTarget") {
        let got = match pair::local_target(&case["state"]) {
            Ok((port, host)) => json!({"localPort": port, "localHost": host}),
            Err(refusal) => json!({"error": refusal.to_string()}),
        };
        assert_eq!(got, case["target"], "{}", case["state"]);
    }
    use pair::Refusal;
    let messages = fixture("pairMessages");
    for (name, refusal) in [
        ("unavailable", Refusal::Unavailable),
        ("noMagicDns", Refusal::NoMagicDns),
        ("serveNotEnabled", Refusal::ServeNotEnabled),
        ("otherEnvironment", Refusal::OtherEnvironment(8443)),
        ("serveFailed", Refusal::ServeFailed(8443)),
        ("operatorRequired", Refusal::OperatorRequired),
        ("targetRefused", Refusal::TargetRefused("100.64.0.1".into())),
        ("portOccupied", Refusal::PortOccupied(8443)),
        (
            "notProxiable",
            Refusal::NotProxiable("https://dev.test/".into()),
        ),
    ] {
        assert_eq!(refusal.to_string(), text(&messages[name]), "{name}");
    }
    let refused = server::refuse_serve(&json!({"organization": "Acme", "limits": {"clients": []}}));
    for said in ["serveFlag", "pair"] {
        assert_eq!(refused.as_deref(), fixture("refusals")[said].as_str());
    }
    assert_eq!(server::refuse_serve(&json!({"limits": {}})), None);
}

#[test]
fn diagnostics_and_messages_match_the_original() {
    for case in fixtures("diagnostics") {
        let stderr = text(&case["stderr"]);
        assert_eq!(json!(diagnose(stderr)), case["diagnostic"], "{stderr:?}");
        let error = Error::Exit {
            command: "status",
            code: 1,
            diagnostic: diagnose(stderr),
        };
        assert_eq!(error.to_string(), text(&case["message"]));
        assert!(!format!("{error:?}").contains("tskey"));
    }
    assert_eq!(
        Error::HttpsDisabled.to_string(),
        "Tailscale Serve needs HTTPS enabled on the tailnet. Enable HTTPS certificates at https://login.tailscale.com/admin/dns."
    );
    let timeout = Error::Timeout {
        command: "serve",
        limit: std::time::Duration::from_secs(10),
    };
    assert_eq!(
        timeout.to_string(),
        "tailscale serve timed out after 10000ms."
    );
}
