use super::*;

/// Linear as these settings see it: `good` and `other` are keys it accepts.
fn linear_api(token: &str, operation: &str, _: Value) -> Result<Value, linear::Failure> {
    assert_eq!(operation, "T3Viewer");
    if !matches!(token, "good" | "other") {
        return Err(linear::Failure {
            reason: "unauthenticated",
            detail: "Linear rejected the API key.".into(),
            retry_at: None,
        });
    }
    Ok(
        json!({"viewer":{"id":"u","displayName":"ada"},"organization":{"urlKey":"acme"},
        "teams":{"nodes":[{"id":"t","key":"ENG","name":"Engineering"}]}}),
    )
}

/// Jira as these settings see it: one project, reached with any credential that names a site.
fn jira_api(stored: &str, operation: &str) -> Result<Value, linear::Failure> {
    jira::connected(Ok(stored.to_owned()))("origin", Value::Null).map(|origin| {
        Ok(match operation {
            "origin" => origin,
            "GET /rest/api/3/myself" => json!({"accountId":"1","displayName":"Ada"}),
            _ => json!({"values":[{"key":"OPS","name":"Operations"}]}),
        })
    })
}

fn environment() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    crate::migrations::startup::standalone(&tmp.path().join("statev2.sqlite"), |_| Ok(())).unwrap();
    tmp
}

fn call(dir: &Path, tag: &str, payload: Value) -> Result<Value, Value> {
    dispatch(
        dir,
        tag,
        &payload,
        &|kind, stored, operation, variables| match kind {
            Standalone::Linear => linear_api(stored, operation, variables),
            Standalone::Jira => jira_api(stored, operation),
        },
    )
}

fn connect_with(dir: &Path, token: &str, add: bool) -> Result<Value, Value> {
    let payload = json!({"tracker":"linear","token":token,"addAccount":add});
    call(dir, "issueTrackers.connect", payload)
}

#[test]
fn a_key_is_stored_only_when_linear_accepts_it_and_once() {
    let tmp = environment();
    let dir = tmp.path();
    let refused = connect_with(dir, "bad", false).unwrap_err();
    assert_eq!(refused["reason"], "rejected");
    let listed = || call(dir, "issueTrackers.list", json!({})).unwrap();
    assert_eq!(listed()["trackers"][0]["connected"], false);

    let connected = connect_with(dir, "good", false).unwrap();
    assert_eq!(connected["account"], "ada");
    assert_eq!(connected["workspace"], "acme");
    assert_eq!(
        connected["scopes"],
        json!([{"key":"ENG","name":"Engineering"}])
    );
    assert_eq!(listed()["trackers"][0]["account"], "ada");
    assert_eq!(
        connect_with(dir, "good", true).unwrap_err()["detail"],
        "This credential is already connected as another account."
    );
}

#[test]
fn disconnecting_an_account_clears_only_its_bindings() {
    let tmp = environment();
    let dir = tmp.path();
    connect_with(dir, "good", false).unwrap();
    let added = connect_with(dir, "other", true).unwrap();
    let account = added["accountId"].as_str().unwrap();
    let bind = |project: &str, account: Option<&str>| {
        let mut binding = json!({"tracker":"linear","scope":"ENG"});
        if let Some(account) = account {
            binding["accountId"] = account.into();
        }
        let payload = json!({"projectId":project,"binding":binding});
        call(dir, "issueTrackers.bindProject", payload)
    };
    bind("first", None).unwrap();
    bind("second", Some(account)).unwrap();
    assert_eq!(
        bind("third", Some("nobody")).unwrap_err()["detail"],
        "This account is not saved on the server."
    );

    let payload = json!({"tracker":"linear","token":null,"accountId":account});
    assert_eq!(
        call(dir, "issueTrackers.connect", payload).unwrap()["connected"],
        false
    );
    let listed = call(dir, "issueTrackers.list", json!({})).unwrap();
    assert_eq!(listed["accounts"], json!([]));
    assert_eq!(listed["accountBindings"], json!({}));
    assert_eq!(listed["bindings"]["first"]["scope"], "ENG");
}

#[test]
fn saved_bindings_are_listed_and_removed_only_by_their_account() {
    let tmp = environment();
    let dir = tmp.path();
    let db = Connection::open(dir.join("statev2.sqlite")).unwrap();
    db.execute_batch(
        "INSERT INTO issue_tracker_bindings
           (project_id,tracker,account_id,scope,additional_scopes,updated_at)
         VALUES('a','linear',NULL,'ENG','[]','t'),('b','jira','2','OPS','[\"SRE\"]','t')",
    )
    .unwrap();
    let listed = || call(dir, "issueTrackers.list", json!({})).unwrap();
    assert_eq!(
        listed()["bindings"],
        json!({"a":{"tracker":"linear","scope":"ENG"}})
    );
    assert_eq!(
        listed()["accountBindings"],
        json!({"b":{"tracker":"jira","scope":"OPS","accountId":"2","additionalScopes":["SRE"]}})
    );
    let unbind = |input| call(dir, "issueTrackers.bindProject", input).unwrap();
    unbind(json!({"projectId":"b","binding":null}));
    assert_eq!(listed()["accountBindings"]["b"]["scope"], "OPS");
    unbind(json!({"projectId":"b","binding":null,"accountId":"2"}));
    unbind(json!({"projectId":"a","binding":null}));
    assert_eq!(listed()["bindings"], json!({}));
    assert_eq!(listed()["accountBindings"], json!({}));
}

#[test]
fn jira_needs_its_site_and_email_and_keeps_them_beside_the_token() {
    let tmp = environment();
    let dir = tmp.path();
    let connect = |fields: Value| {
        let payload = json!({"tracker":"jira","token":"jira-test","fields":fields});
        call(dir, "issueTrackers.connect", payload)
    };
    let missing = connect(json!({"site":"acme"})).unwrap_err();
    assert_eq!(missing["detail"], "Jira needs its account email too.");
    let fields = json!({"site":"acme","email":"ada@example.com"});
    let connected = connect(fields.clone()).unwrap();
    assert_eq!(connected["account"], "Ada");
    assert_eq!(connected["workspace"], "acme.atlassian.net");
    assert_eq!(connected["fields"], fields);
    let listed = call(dir, "issueTrackers.list", json!({})).unwrap();
    assert_eq!(listed["trackers"][1]["scopes"][0]["key"], "OPS");
    assert_eq!(listed["trackers"][1]["fields"], fields);
    assert_eq!(listed["trackers"][0]["connected"], false);
}

#[test]
fn a_tracker_without_an_adapter_is_refused() {
    let dir = Path::new("unused");
    for (tag, payload) in [
        (
            "issueTrackers.connect",
            json!({"tracker":"asana","token":"good"}),
        ),
        (
            "issueTrackers.bindProject",
            json!({"projectId":"a","binding":{"tracker":"asana","scope":"OPS"}}),
        ),
    ] {
        assert!(writes(tag));
        let refused = call(dir, tag, payload).unwrap_err();
        assert_eq!(refused["reason"], "unknown-tracker");
        assert_eq!(refused["tracker"], "asana");
    }
}
