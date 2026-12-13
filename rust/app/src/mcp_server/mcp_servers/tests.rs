use super::*;

fn ok() -> Result<(), Failure> {
    Ok(())
}

fn settings(dir: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(dir.join("settings.json")).unwrap()).unwrap()
}

#[test]
fn secret_names_match_node() {
    assert_eq!(
        secret_name(None, "gh", "env", "TOKEN"),
        "mcp-env-Z2g-env-VE9LRU4"
    );
    assert_eq!(
        secret_name(Some("p1"), "gh", "oauth", "clientSecret"),
        "mcp-project-cDE-Z2g-oauth-Y2xpZW50U2VjcmV0"
    );
}

#[test]
fn reads_and_updates_environment_servers_keeping_stored_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert_eq!(read(dir, &json!({})).unwrap(), json!({"servers":{}}));

    // As Node saves a sensitive variable: redacted in the file, its value in the store.
    let secret = dir
        .join("secrets")
        .join(format!("{}.bin", secret_name(None, "gh", "env", "TOKEN")));
    fs::create_dir_all(secret.parent().unwrap()).unwrap();
    fs::write(&secret, "s3cret").unwrap();
    fs::write(
        dir.join("settings.json"),
        json!({"mcpServers":{"gh":{"enabled":true,"transport":{"type":"stdio","command":"gh-mcp",
            "args":["serve"],"env":[{"name":"TOKEN","value":"","sensitive":true,"valueRedacted":true},
            {"name":"MODE","value":"ro","sensitive":false}]}}}})
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        read(dir, &json!({})).unwrap(),
        json!({"servers":{"gh":{"enabled":true,"command":"gh-mcp","args":["serve"],
            "env":{"TOKEN":{"stored":true},"MODE":"ro"}}}})
    );

    // `{ stored: true }` keeps it; the secret never reaches settings.json.
    let out = update(
        dir,
        &json!({"name":" gh ","server":{"command":" gh-mcp2 ","env":{" TOKEN ":{"stored":true},"MODE":"rw"}}}), None,
        ok,
    )
    .unwrap();
    assert_eq!(
        out,
        json!({"servers":{"gh":{"enabled":true,"command":"gh-mcp2","args":[],
            "env":{"TOKEN":{"stored":true},"MODE":"rw"}}}})
    );
    assert_eq!(fs::read_to_string(&secret).unwrap(), "s3cret");
    assert_eq!(
        settings(dir)["mcpServers"]["gh"]["transport"]["env"][0],
        json!({"name":"TOKEN","value":"","sensitive":true,"valueRedacted":true})
    );

    // A replacement on the other transport cannot keep an env secret.
    assert_eq!(
        update(
            dir,
            &json!({"name":"gh","server":{"url":"https://x","headers":{"TOKEN":{"stored":true}}}}), None,
            ok
        )
        .unwrap_err(),
        invalid("No secret is stored for TOKEN.")
    );
    // Dropping the variable removes its secret; so does removing the server.
    update(
        dir,
        &json!({"name":"gh","server":{"url":"https://x","headers":{"A":"b"},
        "oauth":{"clientId":"c","clientSecret":"plain"}}}), None,
        ok,
    )
    .unwrap();
    assert!(!secret.exists());
    assert_eq!(
        read(dir, &json!({})).unwrap(),
        json!({"servers":{"gh":{"enabled":true,"url":"https://x","headers":{"A":"b"},
            "oauth":{"clientId":"c","clientSecret":"plain"}}}})
    );
    update(dir, &json!({"name":"gh","server":null}), None, ok).unwrap();
    assert_eq!(read(dir, &json!({})).unwrap(), json!({"servers":{}}));
}

#[test]
fn a_kept_value_typed_into_the_file_moves_to_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(
        dir.join("settings.json"),
        json!({"mcpServers":{"api":{"transport":{"type":"http","url":"https://x",
            "headers":[{"name":"Authorization","value":"Bearer t","sensitive":true}]}}}})
        .to_string(),
    )
    .unwrap();
    update(dir, &json!({"name":"api","server":{"url":"https://y","headers":{"Authorization":{"stored":true}}}}), None, ok)
        .unwrap();
    let secret = dir.join("secrets").join(format!(
        "{}.bin",
        secret_name(None, "api", "header", "Authorization")
    ));
    assert_eq!(fs::read_to_string(secret).unwrap(), "Bearer t");
    assert_eq!(
        settings(dir)["mcpServers"]["api"]["transport"]["headers"][0]["value"],
        ""
    );
}

#[test]
fn refuses_as_node_does() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let refused = |args: Value| update(dir, &args, None, ok).unwrap_err();
    assert_eq!(
        refused(json!({"name":"t3-code","server":null})).0,
        "invalid_params"
    );
    assert_eq!(
        refused(json!({"name":"Bad","server":null})).0,
        "invalid_params"
    );
    assert_eq!(
        refused(json!({"name":"a","server":{"command":"  "}})).0,
        "invalid_params"
    );
    assert_eq!(
        refused(json!({"name":"a","server":{"command":"x","url":"y"}})),
        invalid("Give either `command` or `url`.")
    );
    assert_eq!(
        refused(json!({"name":"a","server":{"command":"x","headers":{}}})),
        invalid("`headers` go with `url`.")
    );
    assert_eq!(
        refused(json!({"name":"a","server":{"url":"x","args":[]}})),
        invalid("`args` and `env` go with `command`.")
    );
    assert_eq!(
        refused(json!({"name":"a","server":{"command":"x","oauth":{"clientId":"c"}}})),
        invalid("`oauth` goes with `url`.")
    );
    assert_eq!(
        refused(
            json!({"name":"a","server":{"url":"x","oauth":{"clientId":"c","clientSecret":{"stored":true}}}})
        ),
        invalid("No OAuth client secret is stored for this server.")
    );
    assert_eq!(
        refused(json!({"name":"a","server":{"command":"x","env":{"K":{"secretRef":"r"}}}})),
        no_thread()
    );
    // The caller check runs after the arguments decode.
    assert_eq!(
        update(dir, &json!({"name":"a","server":null}), None, || Err((
            "capability_denied",
            "no".into()
        )))
        .unwrap_err()
        .0,
        "capability_denied"
    );
    assert!(!dir.join("settings.json").exists());
}

#[test]
fn project_entries_switch_or_replace_the_environment_s() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
    Connection::open(dir.join("statev2.sqlite"))
        .unwrap()
        .execute(
            "INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('p1','p1','/w','[]','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
    assert_eq!(
        read(dir, &json!({"projectId":"nope"})).unwrap_err(),
        invalid("The project was not found.")
    );
    assert_eq!(
        update(
            dir,
            &json!({"projectId":"p1","name":"gh","server":{"enabled":false}}), None,
            ok
        )
        .unwrap_err(),
        invalid("The environment has no server by that name to switch.")
    );
    update(dir, &json!({"name":"gh","server":{"command":"gh-mcp"}}), None, ok).unwrap();
    assert_eq!(
        update(
            dir,
            &json!({"projectId":"p1","name":"gh","server":{"enabled":false}}), None,
            ok
        )
        .unwrap(),
        json!({"servers":{"gh":{"enabled":false}}})
    );
    assert_eq!(
        update(
            dir,
            &json!({"projectId":"p1","name":"gh","server":{"env":{}}}), None,
            ok
        )
        .unwrap_err(),
        invalid("Give `command` or `url`, or only `enabled` to switch the environment's.")
    );
    update(
        dir,
        &json!({"projectId":"p1","name":"own","server":{"url":"https://p"}}), None,
        ok,
    )
    .unwrap();
    assert_eq!(
        read(dir, &json!({"projectId":"p1"})).unwrap(),
        json!({"servers":{"gh":{"enabled":false},"own":{"enabled":true,"url":"https://p","headers":{}}}})
    );
    assert_eq!(
        read(dir, &json!({})).unwrap()["servers"]["gh"]["enabled"],
        true
    );
}
