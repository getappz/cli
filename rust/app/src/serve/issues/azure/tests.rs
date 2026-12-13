use super::*;

/// Answers each call from `answer`, given the command's words, and records the requests.
struct Fake {
    calls: Mutex<Vec<Value>>,
    answer: fn(&str) -> Value,
}

impl Fake {
    fn run(&self, name: &str, scope: &str, input: Value) -> Result<Value, Failure> {
        run(name, "dev.azure.com", scope, &input, &self.api())
    }

    fn api(&self) -> impl Fn(&str, Value) -> Result<Value, Failure> + Sync + '_ {
        |_, request| {
            let args: Vec<&str> = request["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| arg.as_str().unwrap())
                .collect();
            let joined = args.join(" ");
            self.calls.lock().unwrap().push(request.clone());
            Ok((self.answer)(&joined).to_string().into())
        }
    }

    fn calls(&self, containing: &str) -> Vec<Value> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|call| call["args"].to_string().contains(containing))
            .cloned()
            .collect()
    }
}

fn fake(answer: fn(&str) -> Value) -> Fake {
    Fake {
        calls: Mutex::default(),
        answer,
    }
}

fn row(id: u64, changed: &str) -> Value {
    json!({"id":id,"url":"https://dev.azure.com/acme/p-id/_apis/wit/workItems/1","fields":{
        "System.Title":"T","System.State":"Shipped","System.CreatedDate":"2026-01-01T00:00:00Z",
        "System.ChangedDate":changed,"System.TeamProject":"Web App",
        "System.WorkItemType":"Bug","System.Tags":"a; b; a",
        "System.AssignedTo":"Sam <sam@x>",
        "Microsoft.VSTS.TCM.ReproSteps":"steps"}})
}

fn types() -> Value {
    json!({"value":[{"name":"Bug","isDisabled":false,"states":[
        {"name":"New","category":"Proposed"},{"name":"Shipped","category":"Completed"}]}]})
}

fn answers(args: &str) -> Value {
    if args.contains("workitemtypes") {
        types()
    } else if args.contains("--resource wiql") {
        json!({"workItems":[{"id":2},{"id":1},{"id":3}]})
    } else if args.contains("workitemsbatch") {
        json!({"value":[row(1, "2026-02-01T00:00:00Z"),row(2, "2026-03-01T00:00:00Z")]})
    } else if args.contains("work-item show") || args.contains("work-item create") {
        let mut item = row(7, "2026-02-01T00:00:00Z");
        item["relations"] = json!([{"rel":"ArtifactLink",
            "url":"vstfs:///Git/PullRequestId/p%2Fr%2F12"}]);
        item
    } else if args.contains("repos pr show") {
        json!({"pullRequestId":12,"title":"Fix","status":"completed",
            "repository":{"name":"api","project":{"name":"Web App"}}})
    } else if args.contains("--resource comments ") {
        json!({"comments":[
            {"id":9,"text":"new","createdDate":"2026-02-02T00:00:00Z",
                "reactions":[{"type":"like","count":2,"isCurrentUserEngaged":true}]},
            {"id":8,"text":"old","createdDate":"2026-02-01T00:00:00Z"}],
            "continuationToken":"next"})
    } else if args.contains("--resource updates") {
        json!({"value":[{"id":2,"revisedDate":"9999-01-01T00:00:00Z","fields":{
            "System.ChangedDate":{"newValue":"2026-02-03T00:00:00Z"},
            "System.State":{"oldValue":"New","newValue":"Shipped"},
            "System.Tags":{"oldValue":"a","newValue":"b"}}}]})
    } else {
        Value::Null
    }
}

#[test]
fn reads_scopes_and_work_item_links() {
    assert_eq!(
        scope_of("acme/web%20app/_git/api").as_deref(),
        Some("acme/web app")
    );
    assert_eq!(scope_of("acme/api"), None);
    let item = Some(("dev.azure.com".to_owned(), "acme/web app".to_owned(), 7));
    assert_eq!(
        parse_url("https://dev.azure.com/Acme/Web%20App/_workitems/edit/7"),
        item
    );
    assert_eq!(
        parse_url("https://acme.visualstudio.com/DefaultCollection/Web%20App/_workitems/edit/7"),
        item
    );
    assert_eq!(
        parse_url("https://dev.azure.com/acme/p/_git/r/pullrequest/7"),
        None
    );
    assert!(parse_scope("dev.azure.com", "acme/@secrets").is_err());
}

#[test]
fn lists_a_page_in_wiql_order_with_a_cursor() {
    let fake = fake(answers);
    let input = json!({"state":"open","involvement":"assigned","query":"a'b","labels":["x"]});
    let (entries, next) = list(
        &fake.api(),
        "dev.azure.com",
        "acme/list app",
        &input,
        None,
        2,
    )
    .unwrap();
    let keys: Vec<&str> = entries.iter().filter_map(|e| e["key"].as_str()).collect();
    assert_eq!(keys, ["2", "1"]);
    assert_eq!(next, "2026-02-01T00:00:00Z|1");
    assert_eq!(entries[0]["state"]["category"], "closed");
    assert_eq!(entries[0]["assignees"][0]["login"], "Sam <sam@x>");
    assert_eq!(
        entries[0]["url"],
        "https://dev.azure.com/acme/Web%20App/_workitems/edit/2"
    );
    let wiql = &fake.calls("wiql")[0]["body"]["query"];
    assert_eq!(
        wiql,
        "SELECT [System.Id] FROM WorkItems WHERE [System.TeamProject] = 'list app' AND \
         [System.State] NOT IN ('shipped') AND [System.AssignedTo] = @Me AND [System.Title] \
         CONTAINS 'a''b' AND [System.Tags] CONTAINS 'x' ORDER BY [System.ChangedDate] DESC, \
         [System.Id] DESC"
    );
    assert_eq!(
        fake.calls("workitemsbatch")[0]["body"]["ids"],
        json!([2, 1])
    );
    assert!(
        list(
            &fake.api(),
            "dev.azure.com",
            "a/b",
            &input,
            Some(&"x".into()),
            2
        )
        .is_err()
    );
}

#[test]
fn reads_a_work_item_with_its_history_and_pull_requests() {
    let fake = fake(answers);
    let detail = fake
        .run("detail", "acme/web app", json!({"key":"7"}))
        .unwrap();
    assert_eq!(detail["body"], "steps");
    assert_eq!(detail["comments"][0]["body"], "old");
    assert_eq!(
        detail["comments"][1]["reactions"][0]["content"],
        "thumbs-up"
    );
    assert_eq!(detail["commentsCursor"], "next");
    let kinds: Vec<&str> = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert_eq!(kinds, ["closed", "unlabeled", "labeled"]);
    assert_eq!(detail["linkedPullRequests"][0]["state"], "merged");
    assert_eq!(
        detail["linkedPullRequests"][0]["url"],
        "https://dev.azure.com/acme/Web%20App/_git/api/pullrequest/12"
    );
    // A work item from another project is not this scope's.
    let other = fake.run("detail", "acme/other", json!({"key":"7"}));
    assert_eq!(other.unwrap_err().reason, "not-found");
}

#[test]
fn writes_at_values_over_stdin_and_a_bugs_text_to_repro_steps() {
    let created = fake(answers);
    let input = json!({"title":"@t","body":"@b","labels":[],"assignees":["sam@x"]});
    created.run("create", "acme/web app", input).unwrap();
    let create = &created.calls("\"create\"")[0];
    assert_eq!(create["stdin"], "@t");
    let args = create["args"].to_string();
    assert!(args.contains("--title=@-") && !args.contains("--description"));
    assert!(args.contains("System.AssignedTo=sam@x"));
    assert_eq!(created.calls("\"update\"")[0]["stdin"], "@b");

    let edited = fake(answers);
    let input = json!({"key":"7","body":"new steps","labels":["x","y"]});
    edited.run("update", "acme/web app", input).unwrap();
    let args = edited.calls("\"update\"")[0]["args"].to_string();
    assert!(
        args.contains(r#""--fields","System.Tags=x; y","Microsoft.VSTS.TCM.ReproSteps=new steps""#)
    );
    for input in [
        json!({"key":"7","assignees":["a","b"]}),
        json!({"key":"7","labels":["@x"]}),
    ] {
        assert!(edited.run("update", "acme/web app", input).is_err());
    }
}

#[test]
fn holds_state_and_reactions_to_what_azure_offers() {
    let fake = fake(answers);
    assert!(fake.run("templates", "acme/web app", json!({})).is_err());
    let gone = fake.run(
        "setState",
        "acme/web app",
        json!({"key":"7","state":"Done"}),
    );
    assert_eq!(
        gone.unwrap_err().detail,
        "This work item has no \"Done\" state."
    );
    assert!(fake.calls("\"update\"").is_empty());
    let input = json!({"key":"7","content":"heart","reacted":false,"subjectId":"9"});
    fake.run("react", "acme/web app", input).unwrap();
    let args = fake.calls("commentsReactions")[0]["args"].to_string();
    assert!(args.contains("reactionType=heart") && args.contains("DELETE"));
    let item = json!({"key":"7","content":"heart"});
    assert!(fake.run("react", "acme/web app", item).is_err());
}

#[test]
fn says_why_az_failed() {
    assert_eq!(
        classify("ERROR: Please run 'az login'").reason,
        "unauthenticated"
    );
    assert_eq!(classify("TF400733: throttled").reason, "rate-limited");
    assert_eq!(
        classify("The pull request does not exist").reason,
        "not-found"
    );
    assert_eq!(classify("boom").reason, "failed");
}
