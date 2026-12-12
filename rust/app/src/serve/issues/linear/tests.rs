use super::*;
use crate::serve::issues::standalone::Standalone;
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read, Write};

/// A local Linear that answers one request, and hands back what it was sent.
fn fake(
    status: &str,
    headers: &str,
    body: &str,
) -> (String, std::thread::JoinHandle<(String, Value)>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/graphql", listener.local_addr().unwrap());
    let answer = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let served = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let (mut authorization, mut length) = (String::new(), 0);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let Some((name, value)) = line.trim().split_once(':') else {
                if line.trim().is_empty() {
                    break;
                }
                continue;
            };
            match name.to_ascii_lowercase().as_str() {
                "authorization" => authorization = value.trim().to_owned(),
                "content-length" => length = value.trim().parse().unwrap(),
                _ => {}
            }
        }
        let mut sent = vec![0; length];
        reader.read_exact(&mut sent).unwrap();
        reader.get_mut().write_all(answer.as_bytes()).unwrap();
        (authorization, serde_json::from_slice(&sent).unwrap())
    });
    (url, served)
}

#[test]
fn a_request_carries_the_key_and_only_the_fragments_it_uses() {
    let (url, served) = fake("200 OK", "", r#"{"data":{"viewer":{"id":"u"}}}"#);
    let data = request(&url, "lin_key", "T3Viewer", json!({})).unwrap();
    assert_eq!(data["viewer"]["id"], "u");
    let (authorization, sent) = served.join().unwrap();
    assert_eq!(authorization, "lin_key");
    let query = sent["query"].as_str().unwrap();
    assert!(query.contains("query T3Viewer") && query.contains("fragment LinearUser on User"));
    assert!(!query.contains("fragment LinearIssue ") && !query.contains("mutation"));
    let detail = document("T3Issue");
    assert!(detail.contains("fragment LinearComment ") && detail.contains("fragment LinearBot "));
}

#[test]
fn refusals_are_told_apart() {
    let ask = |status: &str, headers: &str, body: &str| {
        let (url, served) = fake(status, headers, body);
        let failure = request(&url, "k", "T3Viewer", json!({})).unwrap_err();
        served.join().unwrap();
        failure
    };
    let limited = ask(
        "400 Bad Request",
        "x-ratelimit-requests-reset: 99999999999999\r\n",
        r#"{"errors":[{"message":"slow","extensions":{"code":"RATELIMITED"}}]}"#,
    );
    assert_eq!(limited.reason, "rate-limited");
    assert_eq!(limited.retry_at, Some(99_999_999_999_999));
    assert_eq!(ask("401 Unauthorized", "", "{}").reason, "unauthenticated");
    assert_eq!(
        ask(
            "200 OK",
            "",
            r#"{"errors":[{"message":"Entity not found"}]}"#
        )
        .detail,
        "Entity not found"
    );
    assert_eq!(
        ask("502 Bad Gateway", "", "<html>").detail,
        "Linear returned HTTP 502 with an unexpected body."
    );
}

fn state(id: &str, kind: &str, position: u64) -> Value {
    json!({"id":id,"name":id,"type":kind,"position":position})
}

fn found_issue() -> Value {
    let ada = json!({"id":"u1","displayName":"ada"});
    json!({"id":"uuid","identifier":"ENG-7","title":"T","description":"d",
        "url":"https://linear.app/acme/issue/ENG-7/t","createdAt":"c","updatedAt":"u",
        "completedAt":"done","canceledAt":null,"state":state("Done","completed",0),
        "team":{"key":"ENG","states":{"nodes":[state("Done","completed",0),
            state("Todo","unstarted",0)]}},
        "creator":null,"botActor":{"name":"GitHub"},"assignee":ada,
        "labels":{"nodes":[{"name":"bug","color":"#f00"}]},
        "reactions":[{"id":"r1","emoji":"+1","user":ada},
            {"id":"r2","emoji":"👍","user":{"id":"u2","displayName":"bo"}}],
        "comments":{"nodes":[],"pageInfo":{"hasNextPage":false}},
        "history":{"nodes":[{"id":"h","createdAt":"c","actor":ada,
            "fromState":state("Todo","unstarted",0),"toState":state("Done","completed",0)}]},
        "attachments":{"nodes":[{"url":"https://github.com/o/r/pull/3","title":"Fix",
            "metadata":{"status":"merged"}}]}})
}

fn team_data() -> Value {
    json!({"teams":{"nodes":[{"id":"team","key":"ENG",
            "states":{"nodes":[state("s-todo","unstarted",0),state("s-done","completed",0)]},
            "labels":{"nodes":[{"id":"l1","name":"Bug"}]},
            "members":{"nodes":[{"id":"u1","displayName":"ada","email":"a@x.test"}]},
            "templates":{"nodes":[
                {"id":"a","name":"Md","type":"issue","content":null,
                    "templateData":"{\"title\":\"T\",\"description\":\"B\",\"labelIds\":[\"l2\"]}"},
                {"id":"b","name":"Form","type":"issue","hasFormFields":true,"templateData":{}},
                {"id":"c","name":"Doc","type":"document","templateData":{}}]}}]},
        "issueLabels":{"nodes":[{"id":"l2","name":"Global"}]}})
}

/// Runs one operation against a Linear holding one issue, and hands back what it was asked.
fn ran(name: &str, input: Value) -> (Result<Value, Failure>, Vec<(String, Value)>) {
    let sent = RefCell::new(Vec::new());
    let result = run(name, "eng", &input, &|operation, variables| {
        sent.borrow_mut()
            .push((operation.to_owned(), variables.clone()));
        Ok(match operation {
            "T3Issue" => json!({"issue":found_issue()}),
            "T3Viewer" => json!({"viewer":{"id":"u1","displayName":"ada"}}),
            "T3Team" => team_data(),
            "T3IssueCreate" => json!({"issueCreate":{"success":true,
                "issue":{"identifier":"ENG-8","url":"url"}}}),
            "T3IssueUpdate" => json!({"issueUpdate":{"success":true}}),
            "T3CommentReactions" => json!({"comment":{"issue":{"id":"elsewhere"},
                "reactions":[]}}),
            "T3IssueReactions" => json!({"issue":{"reactions":found_issue()["reactions"]}}),
            "T3ReactionDelete" => json!({"reactionDelete":{"success":true}}),
            other => panic!("unexpected {other}"),
        })
    });
    (result, sent.into_inner())
}

#[test]
fn detail_maps_states_reactions_events_and_links() {
    let detail = ran("detail", json!({"key":"eng-7"})).0.unwrap();
    assert_eq!(detail["viewer"], "ada");
    assert_eq!(detail["author"]["isBot"], true);
    assert_eq!(detail["closedAt"], "done");
    assert_eq!(detail["states"][0]["name"], "Todo");
    assert_eq!(detail["states"][1]["closeReason"], "completed");
    assert_eq!(
        detail["reactions"],
        json!([{"content":"thumbs-up","count":2,"actors":["bo"],"viewerHasReacted":true}])
    );
    assert_eq!(detail["events"][0]["kind"], "closed");
    assert_eq!(detail["linkedPullRequests"][0]["state"], "merged");
    assert_eq!(detail["linkedPullRequests"][0]["repository"], "o/r");
}

#[test]
fn writes_name_ids_from_the_bound_team_only() {
    let (created, sent) = ran(
        "create",
        json!({"title":" T ","body":"b","labels":["bug","global"],"assignees":["A@x.test"]}),
    );
    assert_eq!(created.unwrap()["displayKey"], "ENG-8");
    assert_eq!(
        sent.last().unwrap().1,
        json!({"input":{"teamId":"team","title":"T","description":"b",
            "labelIds":["l1","l2"],"assigneeId":"u1"}})
    );
    let (_, sent) = ran("setState", json!({"key":"ENG-7","state":"s-done"}));
    assert_eq!(
        sent.last().unwrap().1,
        json!({"id":"ENG-7","input":{"stateId":"s-done"}})
    );
    let (_, sent) = ran(
        "react",
        json!({"key":"ENG-7","content":"thumbs-up","reacted":false}),
    );
    assert_eq!(
        sent.last().unwrap(),
        &("T3ReactionDelete".into(), json!({"id":"r1"}))
    );
    let (elsewhere, _) = ran(
        "react",
        json!({"key":"ENG-7","content":"heart","subjectId":"C","reacted":true}),
    );
    assert!(elsewhere.is_err());
    let refused = team_issue(&|_, _| Ok(json!({"issue":found_issue()})), "OPS", "ENG-7");
    assert_eq!(
        refused.unwrap_err().detail,
        "ENG-7 belongs to Linear team ENG, not OPS."
    );
}

#[test]
fn a_template_with_form_fields_is_a_link_into_linear() {
    let templates = ran("templates", json!({})).0.unwrap();
    assert_eq!(
        templates["templates"],
        json!([{"key":"a","name":"Md","about":"","title":"T","body":"B",
            "labels":["Global"],"assignees":[]}])
    );
    assert_eq!(
        templates["externalTemplates"][0]["url"],
        "https://linear.app/team/ENG/new?template=b"
    );
}

#[test]
fn a_listing_filters_by_team_and_takes_a_number_only_for_that_team() {
    let input = json!({"state":"open","involvement":"assigned","assignee":"bo","query":"ENG-7"});
    let found = filter(&input, "ENG", Some("ada"));
    assert_eq!(found["assignee"]["displayName"]["eq"], "ada");
    assert_eq!(found["and"][0]["assignee"]["displayName"]["eq"], "bo");
    assert_eq!(found["state"]["type"]["nin"], json!(CLOSED));
    assert_eq!(found["or"][2]["number"]["eq"], 7);
    let other = filter(&json!({"query":"OPS-7"}), "ENG", None);
    assert_eq!(other["or"].as_array().unwrap().len(), 2);
}

#[test]
fn a_url_is_read_with_the_account_whose_workspace_it_names() {
    let lender = |project: &str, account: Option<&str>| Lender {
        project_id: project.into(),
        scope: "ENG".into(),
        account: account.map(str::to_owned),
    };
    let lenders = [lender("a", None), lender("b", Some("2"))];
    let url = "https://linear.app/acme/issue/ENG-7/slug";
    let read = |account: Option<&str>, key: &str| {
        let workspace = if account.is_some() { "acme" } else { "other" };
        Ok(json!({"url":format!("https://linear.app/{workspace}/issue/{key}")}))
    };
    let target = resolve_url(Standalone::Linear, url, &lenders, "", &read).unwrap();
    assert_eq!(
        (target.project_id.as_str(), target.account.as_deref()),
        ("b", Some("2"))
    );
    assert!(resolve_url(Standalone::Linear, url, &lenders[..1], "", &read).is_err());
    assert!(resolve_url(Standalone::Linear, url, &[], "", &read).is_err());
}
