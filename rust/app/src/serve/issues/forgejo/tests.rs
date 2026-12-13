use super::*;
use std::sync::{Arc, Mutex};

type Sent = Arc<Mutex<Vec<(String, Value)>>>;

/// A Forgejo that answers by path, keeping what it was asked.
fn fake(
    answer: impl Fn(&str) -> Result<(Value, Option<u64>), Failure> + Sync,
) -> (impl Fn(&str, Value) -> Result<Value, Failure> + Sync, Sent) {
    let sent = Sent::default();
    let log = sent.clone();
    let api = move |path: &str, options: Value| {
        log.lock().unwrap().push((path.to_owned(), options));
        let (body, total) = answer(path)?;
        Ok(json!({"body":body.to_string(),"link":null,"total":total}))
    };
    (api, sent)
}

fn issue(number: u64) -> Value {
    json!({"number":number,"title":"Broken","html_url":format!("https://codeberg.org/a/b/issues/{number}"),
        "body":"Steps","state":"open","created_at":"2026-01-01T02:00:00+02:00",
        "updated_at":"2026-01-02T00:00:00Z","user":{"login":"me"},
        "labels":[{"id":1,"name":"bug","color":"f00"}],"comments":2,"pull_request":null})
}

#[test]
fn a_listing_counts_rows_in_its_cursor_and_keeps_every_asked_label() {
    let (api, sent) = fake(|_| Ok((json!([issue(1), issue(2)]), Some(9))));
    let input = json!({"state":"open","involvement":"assigned","assignee":"bo",
        "query":"a&b","labels":["bug"],"sort":"created"});
    let cursor = json!("2:4");
    let (entries, next) = list(&api, "a/b", &input, Some("me"), Some(&cursor)).unwrap();
    // Neither row is assigned to the viewer, though both still count towards the next page.
    assert!(entries.is_empty());
    assert_eq!(next, "3:6");
    assert_eq!(
        sent.lock().unwrap()[0].0,
        "repos/a/b/issues?type=issues&state=open&sort=latest&labels=bug&q=a%26b\
         &assigned_by=bo&limit=50&page=2"
    );
    let (entries, _) = list(&api, "a/b", &json!({"labels":["ui"]}), None, None).unwrap();
    assert!(entries.is_empty());
    assert!(list(&api, "a/b", &input, None, Some(&json!("0"))).is_err());
}

#[test]
fn a_detail_reads_comments_events_permissions_and_cited_pull_requests() {
    let (api, _) =
        fake(|path| {
            let entry = |id: u64, kind: &str| {
                json!({"id":id,"type":kind,"body":"1","created_at":"2026-01-01T00:00:00Z",
                "label":{"name":"bug"},"ref_issue":{"number":9,"pull_request":{"merged":true},
                "repository":{"full_name":"c/d"}}})
            };
            Ok((
                match path {
                    "user" => json!({"login":"me"}),
                    "repos/a/b" => json!({"archived":false,"permissions":{"push":false}}),
                    "repos/a/b/issues/1" => issue(1),
                    "repos/a/b/issues/1/timeline?limit=50&page=1" => {
                        json!([entry(1, "label"), entry(2, "pull_ref"), entry(3, "comment")])
                    }
                    "repos/c/d/pulls/9" => {
                        json!({"title":"Fix","html_url":"u","state":"closed","merged":true})
                    }
                    "repos/a/b/issues/1/comments" => json!((1..=51)
                    .map(|id| json!({"id":id,"body":"hi","created_at":"2026-01-01T00:00:00Z"}))
                    .collect::<Vec<_>>()),
                    path if path.ends_with("/reactions") => {
                        json!([{"content":"+1","user":{"login":"me"}}])
                    }
                    _ => json!(null),
                },
                None,
            ))
        });
    let found = detail(&api, "a/b", "1").unwrap();
    assert_eq!(found["createdAt"], "2026-01-01T00:00:00.000Z");
    assert_eq!(
        found["viewerPermissions"],
        json!({"setState":true,"comment":true,"edit":true,"labels":false,"assignees":false})
    );
    assert_eq!(found["comments"].as_array().unwrap().len(), 50);
    assert_eq!(found["comments"][0]["id"], "2");
    assert_eq!(found["commentsCursor"], "1767225600000.2");
    assert_eq!(found["events"][0]["kind"], "labeled");
    assert_eq!(found["events"].as_array().unwrap().len(), 2);
    assert_eq!(found["linkedPullRequests"][0]["state"], "merged");
    assert_eq!(found["reactions"][0]["viewerHasReacted"], true);

    let older = run(
        "comments",
        "a/b",
        &json!({"key":"1","cursor":"1767225600000.2"}),
        &api,
    );
    assert_eq!(older.unwrap()["nextCursor"], Value::Null);
}

#[test]
fn an_unknown_label_writes_nothing_and_a_missing_org_is_no_labels() {
    let (api, sent) = fake(|path| {
        if path.starts_with("orgs/") {
            return Err(failure("not-found", "no org"));
        }
        Ok((json!([{"id":7,"name":"bug"}]), None))
    });
    let input = json!({"key":"1","title":"New","labels":["nope"]});
    assert!(run("update", "a/b", &input, &api).is_err());
    assert!(
        sent.lock()
            .unwrap()
            .iter()
            .all(|(_, o)| o["method"].is_null())
    );
    let input = json!({"key":"1","title":"New","labels":["bug"]});
    run("update", "a/b", &input, &api).unwrap();
    let writes: Vec<Value> = sent
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, o)| !o["method"].is_null())
        .map(|(path, o)| json!([path, o["method"], o["body"]]))
        .collect();
    assert_eq!(
        writes,
        [
            json!(["repos/a/b/issues/1", "PATCH", {"title":"New"}]),
            json!(["repos/a/b/issues/1/labels", "PUT", {"labels":[7]}]),
        ]
    );
}

#[test]
fn an_issue_url_is_claimed_by_name_or_by_a_project_on_the_host() {
    let bound = vec![(
        "p".to_owned(),
        vec![Binding {
            tracker: TRACKER,
            host: "git.test:3000".into(),
            scope: "a/b".into(),
            account: None,
        }],
    )];
    let url = "http://git.test:3000/A/B/issues/4";
    assert_eq!(
        claim(url, &bound),
        Some(("git.test:3000".into(), "a/b".into(), 4))
    );
    assert_eq!(claim(url, &[]), None);
    assert_eq!(
        claim("https://codeberg.org/a/b/issues/4", &[]),
        Some(("codeberg.org".into(), "a/b".into(), 4))
    );
    assert_eq!(claim("https://codeberg.org/a/issues/4", &[]), None);
}
