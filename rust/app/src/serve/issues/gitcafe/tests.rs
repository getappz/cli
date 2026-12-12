use super::*;
use std::sync::{Arc, Mutex};

type Sent = Arc<Mutex<Vec<String>>>;

/// A GitCafe that answers by path, keeping what it was asked.
fn fake(
    answer: impl Fn(&str) -> Result<Value, Failure> + Sync,
) -> (impl Fn(&str, Value) -> Result<Value, Failure> + Sync, Sent) {
    let sent = Sent::default();
    let log = sent.clone();
    let api = move |path: &str, _: Value| {
        log.lock().unwrap().push(path.to_owned());
        Ok(answer(path)?.to_string().into())
    };
    (api, sent)
}

fn issue(number: u64) -> Value {
    json!({"number":number,"title":"Broken","description":"Steps","stateType":"canceled",
        "author":{"kind":"local","actorId":"1","handle":"ann","displayName":"Ann",
            "avatarUrl":"/a.png","bot":true},
        "createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-02T00:00:00.000Z",
        "closedAt":"2026-01-02T00:00:00.000Z","labels":[{"name":"Bug","color":null}],
        "assignees":[{"actor":{"kind":"unavailable"}}]})
}

#[test]
fn a_listing_narrows_by_one_label_id_and_matches_the_rest_on_rows() {
    let (api, sent) = fake(|path| {
        Ok(match path {
            "/auth/principal" => json!({"actorId":"a1","handle":"me"}),
            path if path.contains("/labels") => {
                json!({"items":[{"id":"l1","name":"bug"}],"next":null})
            }
            _ => json!({"items":[issue(1)],"next":"n2"}),
        })
    });
    let input = json!({"state":"closed","involvement":"authored","labels":["bug"],
        "sort":"created"});
    let (entries, next) = list(&api, "git.cafe", "a/b", &input, None, 500).unwrap();
    assert_eq!(next, "n2");
    assert_eq!(
        entries[0]["state"],
        json!({"category":"closed","name":"Canceled","closeReason":"canceled"})
    );
    assert_eq!(entries[0]["author"]["avatarUrl"], "https://git.cafe/a.png");
    assert_eq!(entries[0]["author"]["isBot"], true);
    assert_eq!(entries[0]["assignees"], json!([]));
    assert_eq!(
        sent.lock().unwrap().last().unwrap(),
        "/repos/a/b/issues/?limit=100&sort=created&direction=desc&statuses=closed&author=a1&labels=l1"
    );
    // A label the repository lacks means no rows, and a repeated cursor ends the listing.
    let none = list(&api, "git.cafe", "a/b", &json!({"labels":["ui"]}), None, 5).unwrap();
    assert!(none.0.is_empty());
    let after = json!("n2");
    let (_, next) = list(&api, "git.cafe", "a/b", &json!({}), Some(&after), 5).unwrap();
    assert_eq!(next, Value::Null);
    assert!(list(&api, "git.cafe", "a/..", &json!({}), None, 5).is_err());
}

#[test]
fn a_detail_stands_without_comments_and_nothing_is_written() {
    let (api, sent) = fake(|path| {
        if path.contains("/comments/") {
            return Err(failure("failed", "no"));
        }
        Ok(issue(1))
    });
    let found = detail(&api, "git.cafe", "a/b", "1").unwrap();
    assert_eq!(found["commentsUnavailable"], true);
    assert_eq!(found["comments"], json!([]));
    assert_eq!(found["body"], "Steps");
    assert_eq!(
        detail(&api, "git.cafe", "a/b", "01").unwrap_err().reason,
        "not-found"
    );
    let before = sent.lock().unwrap().len();
    for name in [
        "create",
        "comment",
        "update",
        "setState",
        "react",
        "templates",
    ] {
        assert!(run(name, "git.cafe", "a/b", &json!({"key":"1"}), &api).is_err());
    }
    assert_eq!(sent.lock().unwrap().len(), before);
}

#[test]
fn a_token_stays_with_its_host() {
    assert_eq!(
        environment_token("git.cafe", None, Some(" t ")),
        Some("t".into())
    );
    assert_eq!(environment_token("staging.git.cafe", None, Some("t")), None);
    assert_eq!(
        environment_token(
            "staging.git.cafe",
            Some("https://staging.git.cafe/api"),
            Some("t")
        ),
        Some("t".into())
    );
    assert_eq!(password("username=x\npassword=abc\n"), Some("abc".into()));
    let refused = api(Path::new("."), "evil.test")("/auth/principal", json!({}));
    assert_eq!(refused.unwrap_err().reason, "failed");
}
