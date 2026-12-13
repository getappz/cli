use super::*;
use std::sync::{Arc, Mutex};

type Sent = Arc<Mutex<Vec<(String, Value)>>>;

/// A Source that answers by path, keeping what it was asked.
fn fake(
    answer: impl Fn(&str) -> Value + Sync,
) -> (impl Fn(&str, Value) -> Result<Value, Failure> + Sync, Sent) {
    let sent = Sent::default();
    let log = sent.clone();
    let api = move |path: &str, options: Value| {
        log.lock().unwrap().push((path.to_owned(), options));
        Ok(answer(path).to_string().into())
    };
    (api, sent)
}

fn issue(number: u64, state: &str) -> Value {
    json!({"number":number,"title":"Broken","state":state,"author":"ann",
        "createdAt":number * 1000,"labels":["bug"],"assignees":[{"username":"me"}]})
}

#[test]
fn open_and_closed_merge_newest_first_across_pages_without_loss() {
    let (api, _) = fake(|path| {
        let second = path.contains("cursor=p2");
        match (path.contains("state=open"), second) {
            (true, false) => json!({"items":[issue(9,"open"),issue(7,"open")],"next":"p2"}),
            (true, true) => json!({"items":[issue(3,"open")],"next":null}),
            _ => json!({"items":[issue(8,"closed"),issue(2,"closed")],"next":null}),
        }
    });
    let mut cursor = Value::Null;
    let mut seen = Vec::new();
    for _ in 0..5 {
        let (entries, next) = list(&api, "a/b", &json!({}), None, Some(&cursor), 2).unwrap();
        seen.extend(
            entries
                .iter()
                .map(|e| e["key"].as_str().unwrap().to_owned()),
        );
        cursor = next;
        if cursor.is_null() {
            break;
        }
    }
    assert_eq!(seen, ["9", "8", "7", "3", "2"]);
    assert_eq!(cursor, Value::Null);
}

#[test]
fn a_detail_keeps_visible_entries_and_writes_go_to_their_own_routes() {
    let (api, sent) = fake(|path| match path {
        "/user" => json!({"username":"me"}),
        "/repos/a/b/issues" => json!({"number":4}),
        _ => {
            let mut found = issue(4, "open");
            found["timeline"] = json!([
                {"id":1,"comment":"hi","author":"ann","at":5000},
                {"id":2,"comment":"spam","at":6000,"moderation":"hidden"},
                {"event":"linked_from","actor":"bo","at":7000},
                {"event":"pinned","at":8000}]);
            found["next"] = json!("more");
            found["fixedBy"] = json!([{"number":5,"title":" ","state":"merged"}]);
            found
        }
    });
    let found = detail(&api, "a/b", "4").unwrap();
    assert_eq!(found["updatedAt"], "1970-01-01T00:00:08.000Z");
    assert_eq!(found["comments"].as_array().unwrap().len(), 1);
    assert_eq!(found["events"][0]["kind"], "referenced");
    assert_eq!(found["commentsCursor"], "more");
    assert_eq!(found["linkedPullRequests"][0]["title"], "#5");

    sent.lock().unwrap().clear();
    let input = json!({"title":"T","body":" ","labels":["bug"],"assignees":[]});
    run("create", "a/b", &input, &api).unwrap();
    let writes: Vec<Value> = sent
        .lock()
        .unwrap()
        .iter()
        .map(|(path, o)| json!([path, o["method"], o["body"]]))
        .collect();
    assert_eq!(
        writes,
        [
            json!(["/repos/a/b/issues", "POST", {"title":"T"}]),
            json!(["/repos/a/b/issues/4/labels", "PUT", {"labels":["bug"]}]),
        ]
    );
    assert!(run("comment", "a/b", &json!({"key":"../x","body":"b"}), &api).is_err());
}

#[test]
fn an_issue_url_is_sources_own_and_the_token_stays_there() {
    assert_eq!(
        parse_url("https://source.tanstack.com/@TanStack/router/issues/3"),
        Some((HOST.into(), "tanstack/router".into(), 3))
    );
    assert_eq!(parse_url("https://evil.test/@a/b/issues/3"), None);
    let refused = api(Path::new("."), "evil.test")("/user", json!({}));
    assert_eq!(refused.unwrap_err().reason, "failed");
}
