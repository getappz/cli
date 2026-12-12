use super::*;
use std::sync::Mutex;

type Sent = Vec<(String, Value)>;

/// A GitLab that answers by path, keeping what it was asked.
fn fake(
    answer: impl Fn(&str, &Value) -> Value + Sync,
) -> (
    impl Fn(&str, Value) -> Result<Value, Failure> + Sync,
    std::sync::Arc<Mutex<Sent>>,
) {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    let api = move |path: &str, options: Value| {
        log.lock().unwrap().push((path.to_owned(), options.clone()));
        let found = answer(path, &options);
        Ok(match found {
            Value::String(text) => text.into(),
            other => other.to_string().into(),
        })
    };
    (api, sent)
}

fn issue(number: u64) -> Value {
    json!({"iid":number,"title":"Broken","web_url":format!("https://gitlab.example/g/sub/app/-/issues/{number}"),
        "description":"Steps","state":"opened","created_at":"2026-01-01T00:00:00.000Z",
        "updated_at":"2026-01-02T00:00:00.000Z","author":{"username":"ann","name":"Ann"},
        "assignees":[{"id":3,"username":"me"}],"labels":[{"name":"bug","color":"#f00"}],
        "user_notes_count":1})
}

#[test]
fn a_listing_is_searched_by_page_and_keeps_the_viewer_beside_a_named_assignee() {
    let (api, sent) = fake(|_, _| json!([issue(1), {"iid":2}]));
    let input = json!({"state":"open","involvement":"assigned","assignee":"bo",
        "query":"a&state=all","labels":["bug","ui"],"sort":"created"});
    let (entries, next) = list(&api, "g/sub/app", &input, Some("Me"), None, 2).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["displayKey"], "#1");
    assert_eq!(entries[0]["state"]["name"], "Open");
    // The unreadable row still counts towards a full page.
    assert_eq!(next, "2");
    assert_eq!(
        sent.lock().unwrap()[0].0,
        "projects/g%2Fsub%2Fapp/issues?state=opened&search=a%26state%3Dall&labels=bug%2Cui\
         &assignee_username=bo&order_by=created_at&sort=desc&with_labels_details=true\
         &per_page=2&page=1"
    );
    assert!(list(&api, "g/app", &input, None, Some(&json!("x")), 2).is_err());
    assert!(list(&api, "..", &input, None, None, 2).is_err());
}

#[test]
fn a_detail_joins_notes_events_merge_requests_and_reactions() {
    let note = |id: u64, system: bool, body: &str| {
        json!({"id":id,"system":system,"body":body,"created_at":format!("2026-01-0{id}T00:00:00Z"),
            "author":{"username":"ann"}})
    };
    let request = |number: u64| {
        json!({"iid":number,"title":"Fix","state":"merged",
            "web_url":format!("https://gitlab.example/g/sub/app/-/merge_requests/{number}"),
            "references":{"full":format!("g/sub/app!{number}")}})
    };
    let (api, _) = fake(move |path, options| {
        if path == "user" {
            json!({"username":"me"})
        } else if path == "graphql" {
            assert_eq!(options["body"]["variables"]["fullPath"], "g/sub/app");
            json!({"data":{"currentUser":{"username":"me"},"project":{"mergeRequest":{"notes":{
                "pageInfo":{"hasNextPage":true,"endCursor":"abc"},
                "nodes":[{"id":"gid://gitlab/Note/1","awardEmoji":{"nodes":[
                    {"name":"thumbsup","user":{"username":"me"}},
                    {"name":"thumbsup","user":{"username":"bo"}}]}}]}}}}})
        } else if path.contains("activity_filter") {
            json!([note(3, true, "mentioned in merge request !9")])
        } else if path.contains("/notes?") {
            Value::String(format!(
                "HTTP/2.0 200 OK\r\nX-Next-Page: 2\r\n\r\n{}",
                json!([note(1, false, "Me too"), note(2, true, "closed")])
            ))
        } else if path.contains("resource_label_events") {
            json!([{"id":4,"action":"add","created_at":"2026-01-02T00:00:00Z",
                "label":{"name":"bug"}}])
        } else if path.contains("closed_by") {
            json!([request(5)])
        } else if path.contains("related_merge_requests") {
            json!([request(5), request(6)])
        } else if path.contains("award_emoji") {
            json!([{"id":1,"name":"rocket","user":{"username":"bo"}}])
        } else {
            json!([issue(7)])
        }
    });
    let found = run("detail", "g/sub/app", &json!({"key":"7"}), &api).unwrap();
    assert_eq!(found["body"], "Steps");
    assert_eq!(found["viewer"], "me");
    assert_eq!(found["commentsCursor"], "2:abc");
    assert_eq!(found["comments"][0]["id"], "1");
    assert_eq!(
        found["comments"][0]["reactions"],
        json!([{"content":"thumbs-up","count":2,"actors":["bo"],"viewerHasReacted":true}])
    );
    assert_eq!(found["reactions"][0]["content"], "rocket");
    let events = found["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["kind"], "labeled");
    assert_eq!(
        events[1]["reference"]["url"],
        "https://gitlab.example/g/sub/app/-/merge_requests/9"
    );
    let links = found["linkedPullRequests"].as_array().unwrap();
    assert_eq!(links.len(), 2);
    assert_eq!(links[0]["closesIssue"], true);
    assert_eq!(links[1]["number"], 6);
}

#[test]
fn writes_send_gitlabs_bodies() {
    let (api, sent) = fake(|path, options| {
        if path.starts_with("users?") {
            json!([{"id":9,"username":"bo"}])
        } else if options["method"] == "POST" && path.ends_with("/issues") {
            json!({"iid":8,"web_url":"https://gitlab.example/g/app/-/issues/8",
                "title":"t","created_at":"c","updated_at":"u"})
        } else {
            json!({})
        }
    });
    let create = json!({"title":" t ","body":"b","labels":["x","y"],"assignees":["bo","3"]});
    let created = run("create", "g/app", &create, &api).unwrap();
    assert_eq!(created["displayKey"], "#8");
    run("comment", "g/app", &json!({"key":"8","body":"hi"}), &api).unwrap();
    run(
        "update",
        "g/app",
        &json!({"key":"8","body":"new","labels":[]}),
        &api,
    )
    .unwrap();
    run(
        "setState",
        "g/app",
        &json!({"key":"8","state":"Closed"}),
        &api,
    )
    .unwrap();
    assert!(
        run(
            "setState",
            "g/app",
            &json!({"key":"8","state":"Done"}),
            &api
        )
        .is_err()
    );
    assert!(run("comment", "g/app", &json!({"key":"08","body":"hi"}), &api).is_err());
    let sent = sent.lock().unwrap();
    assert_eq!(
        sent[1].1["body"],
        json!({"title":"t","description":"b","labels":"x,y","assignee_ids":[9,3]})
    );
    assert_eq!(sent[2].0, "projects/g%2Fapp/issues/8/notes");
    assert_eq!(
        sent[3].1,
        json!({"method":"PUT","body":{"description":"new","labels":""}})
    );
    assert_eq!(sent[4].1["body"], json!({"state_event":"close"}));
    assert_eq!(sent.len(), 5);
}

#[test]
fn a_reaction_is_removed_by_the_readers_own_award_id() {
    let (api, sent) = fake(|path, _| {
        if path == "user" {
            json!({"username":"me"})
        } else if path.ends_with("page=1") {
            json!([{"id":4,"name":"heart","user":{"username":"bo"}}])
        } else {
            json!([{"id":5,"name":"heart","user":{"username":"me"}}])
        }
    });
    let input = json!({"key":"8","content":"heart","reacted":false,"subjectId":"2"});
    run("react", "g/app", &input, &api).unwrap();
    let sent = sent.lock().unwrap();
    let last = sent.last().unwrap();
    assert_eq!(last.0, "projects/g%2Fapp/issues/8/notes/2/award_emoji/5");
    assert_eq!(last.1["method"], "DELETE");
}

#[test]
fn templates_and_candidates_are_read_from_the_project() {
    let (api, _) = fake(|path, _| {
        if path.ends_with("templates/issues") {
            json!([{"key":"Bug report","name":null}])
        } else if path.ends_with("Bug%20report") {
            json!({"content":"## Steps"})
        } else if path.contains("/labels?") {
            json!([{"name":"bug","color":"#f00","description":null}])
        } else {
            json!([{"id":9,"username":"bo"},{"username":"ghost"}])
        }
    });
    let templates = run("templates", "g/app", &json!({}), &api).unwrap();
    assert_eq!(templates["templates"][0]["name"], "Bug report");
    assert_eq!(templates["templates"][0]["body"], "## Steps");
    let candidates = run("candidates", "g/app", &json!({}), &api).unwrap();
    assert_eq!(candidates["assignees"].as_array().unwrap().len(), 1);
    assert_eq!(candidates["assignees"][0]["id"], "9");
    assert_eq!(candidates["truncated"], false);
}

#[test]
fn a_title_change_is_read_from_both_of_gitlabs_notes() {
    let detail = |body: &str| system_event(body).and_then(|(_, detail)| detail);
    assert_eq!(
        detail(
            r#"<p>changed title from <code class="idiff">a</code> to <code class="idiff">b <span>&lt;c&gt;</span></code></p>"#
        ),
        Some("b <c>".into())
    );
    assert_eq!(
        detail("changed title from **a{-** to **-}** to **b{+ c+}**"),
        Some("b c".into())
    );
}

#[test]
fn glab_runs_for_the_named_host_without_another_hosts_token() {
    let options = json!({"method":"PUT","body":{"title":"t"}});
    let built = |host: &str| {
        command(
            host,
            Path::new("."),
            "user",
            &options,
            "https://gitlab.com/",
        )
    };
    let own = built("gitlab.example");
    let args: Vec<_> = own.get_args().collect();
    assert_eq!(
        args,
        [
            "api",
            "user",
            "--method",
            "PUT",
            "--input",
            "-",
            "--header",
            "Content-Type: application/json"
        ]
    );
    let env: std::collections::HashMap<_, _> = own.get_envs().collect();
    assert_eq!(
        env[std::ffi::OsStr::new("GITLAB_HOST")],
        Some("gitlab.example".as_ref())
    );
    assert_eq!(env[std::ffi::OsStr::new("GITLAB_TOKEN")], Some("".as_ref()));
    assert!(
        !built("gitlab.com")
            .get_envs()
            .any(|(name, _)| name == "GITLAB_TOKEN")
    );
    assert_eq!(classify("401 Unauthorized").reason, "unauthenticated");
    assert_eq!(classify("404 Not Found").reason, "failed");
}
