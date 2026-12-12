use super::*;
use std::cell::RefCell;

const SITE: &str = "https://acme.atlassian.net";

/// Jira as the adapter sees it: the operations sent, and an answer for each.
fn jira<'a>(
    sent: &'a RefCell<Vec<(String, Value)>>,
    answer: impl Fn(&str, &Value) -> Result<Value, Failure> + 'a,
) -> impl Fn(&str, Value) -> Result<Value, Failure> + 'a {
    move |operation, body| {
        if operation == "origin" {
            return Ok(SITE.into());
        }
        sent.borrow_mut().push((operation.to_owned(), body.clone()));
        answer(operation, &body)
    }
}

fn found() -> Value {
    json!({"id":"1","key":"ENG-7","fields":{"summary":"Broken","status":{"name":"In Progress",
            "statusCategory":{"key":"indeterminate"}},
        "project":{"key":"ENG","projectTypeKey":"service_desk"},
        "reporter":{"accountId":"a","displayName":"Ada"},"labels":["bug"],
        "created":"2026-01-02T03:04:05.000+0100","updated":"2026-01-03T00:00:00.000+0000"},
        "transitions":[{"id":"31","name":"Resolve","to":{"name":"Done",
                "statusCategory":{"key":"done"}}},
            {"id":"41","name":"Cancel","to":{"name":"Done","statusCategory":{"key":"done"}}},
            {"id":"11","name":"Stop","to":{"name":"To Do","statusCategory":{"key":"new"}}}],
        "changelog":{"histories":[{"id":"9","created":"2026-01-03T00:00:00.000+0000",
            "items":[{"field":"labels","fromString":"old","toString":"bug"}]}]}})
}

#[test]
fn a_site_is_reached_only_over_https_and_links_name_their_project() {
    assert_eq!(site_origin("acme").as_deref(), Some(SITE));
    assert_eq!(
        site_origin(" acme.atlassian.net/jira/x ").as_deref(),
        Some(SITE)
    );
    assert_eq!(site_origin("http://acme.atlassian.net"), None);
    assert_eq!(site_origin("acme corp"), None);
    assert_eq!(
        parse_url("https://Acme.atlassian.net/browse/ENG-7?x=1"),
        Some(("acme.atlassian.net".into(), "ENG".into(), "ENG-7".into()))
    );
    assert_eq!(parse_url("https://acme.atlassian.net/browse/eng-7"), None);
    assert_eq!(parse_url("https://evil.test/browse/ENG-7"), None);
}

#[test]
fn a_detail_reads_statuses_permissions_history_and_comments() {
    let sent = RefCell::default();
    let api = jira(&sent, |operation, _| {
        Ok(match operation {
            o if o.contains("/comment?") => json!({"total":2,"comments":[{"id":"5",
                "created":"2026-01-02T03:04:05.000+0000","jsdPublic":false,
                "body":{"type":"doc","content":[{"type":"paragraph",
                    "content":[{"type":"text","text":"hi"}]}]}}]}),
            o if o.contains("mypermissions") => json!({"permissions":{
                "ADD_COMMENTS":{"havePermission":true}}}),
            o if o.contains("myself") => json!({"accountId":"a","displayName":"Ada"}),
            _ => found(),
        })
    });
    let detail = detail(&api, "eng-7").unwrap();
    assert_eq!(detail["createdAt"], "2026-01-02T02:04:05.000Z");
    assert_eq!(detail["url"], format!("{SITE}/browse/ENG-7"));
    assert_eq!(detail["commentCount"], 2);
    assert_eq!(detail["commentsCursor"], "1");
    assert_eq!(detail["commentAudiences"], true);
    assert_eq!(detail["comments"][0]["internal"], true);
    assert_eq!(detail["comments"][0]["body"], "hi");
    assert_eq!(detail["viewerPermissions"]["comment"], true);
    assert_eq!(detail["viewerPermissions"]["setState"], false);
    let states: Vec<_> = list_of(&detail["states"])
        .iter()
        .map(|state| text(&state["name"]))
        .collect();
    assert_eq!(states, ["To Do", "In Progress", "Done"]);
    let events: Vec<_> = list_of(&detail["events"])
        .iter()
        .map(|event| text(&event["kind"]))
        .collect();
    assert_eq!(events, ["labeled", "unlabeled"]);
}

#[test]
fn a_listing_retries_without_the_key_jira_refused() {
    let sent = RefCell::default();
    let api = jira(&sent, |_, body| {
        if text(&body["jql"]).contains("key =") {
            return Err(failed("no such issue"));
        }
        Ok(json!({"issues":[found()],"nextPageToken":"n"}))
    });
    let input = json!({"state":"open","involvement":"assigned","query":"#12"});
    let (issues, next) = list(&api, "eng", &input, None, 20).unwrap();
    assert_eq!(issues[0]["key"], "ENG-7");
    assert_eq!(next, "n");
    let sent = sent.borrow();
    assert_eq!(
        sent[0].1["jql"],
        "project = \"ENG\" AND statusCategory != Done AND assignee = currentUser() AND (text ~ \"#12\" OR key = \"ENG-12\") ORDER BY updated DESC"
    );
    assert_eq!(sent.len(), 2);
}

#[test]
fn writes_stay_in_the_project_and_name_an_ambiguous_move() {
    let sent = RefCell::default();
    let api = jira(&sent, |_, _| Ok(found()));
    let run = |name: &str, input: Value| run(name, "ENG", &input, &api);
    let other = run("comment", json!({"key":"OPS-1","body":"x"})).unwrap_err();
    assert_eq!(other.detail, "OPS-1 does not belong to Jira project ENG.");
    let both = run("setState", json!({"key":"ENG-7","state":"Done"})).unwrap_err();
    assert!(both.detail.contains("\"Resolve\", \"Cancel\""));
    run("setState", json!({"key":"ENG-7","state":"Cancel"})).unwrap();
    assert_eq!(
        sent.borrow().last().unwrap(),
        &(
            "POST /rest/api/3/issue/ENG%2D7/transitions".to_owned(),
            json!({"transition":{"id":"41"}})
        )
    );
    run("comment", json!({"key":"ENG-7","body":"x"})).unwrap();
    let posted = sent.borrow().last().unwrap().1.clone();
    assert_eq!(posted["properties"][0]["value"]["internal"], true);
}

#[test]
fn a_refusal_passes_jiras_words_through() {
    let body = json!({"errorMessages":[],"errors":{"summary":"Too long."}});
    assert_eq!(refusal(400, &body, None, 0).detail, "Too long.");
    let limited = refusal(429, &Value::Null, Some("2"), 1000);
    assert_eq!(
        (limited.reason, limited.retry_at),
        ("rate-limited", Some(3000))
    );
    assert_eq!(refusal(401, &body, None, 0).reason, "unauthenticated");
}
