use super::*;

#[tokio::test]
async fn draft_urls_deliver_ranges_and_enforce_scope_identity_and_preview_boundaries() {
    let state = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    crate::serve::bootstrap(state.path()).unwrap();
    let a = Arc::new(
        auth::Authority::new(state.path(), "c".into(), "http://localhost".into()).unwrap(),
    );
    let scopes = [FILE_SCOPE.to_owned()];
    let (code, _) =
        auth::issue_code(state.path(), &scopes, "one-time-token", None, 60_000).unwrap();
    let (_, token) = a.redeem(&code, None, None).unwrap();
    let session = a.session(&token).unwrap();
    let sid = session["sessionId"].as_str().unwrap();
    let resource =
        |path: &str| json!({"_tag":"draft-workspace-file","cwd":workspace.path(),"path":path});
    let get = |url: String, headers| serve(a.clone(), url, Method::GET, headers);
    let url = |r: &Value| {
        create_url(&a, sid, r).unwrap()["relativeUrl"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let file = workspace.path().join("my page.html");
    fs::write(&file, b"<p>Hello</p>").unwrap();
    fs::write(workspace.path().join("style.css"), b"p{color:red}").unwrap();
    fs::write(workspace.path().join(".hidden.css"), b"private").unwrap();
    let first = create_url(&a, sid, &resource("my page.html")).unwrap();
    let signed = first["relativeUrl"].as_str().unwrap().to_owned();
    assert!(signed.ends_with("my%20page.html"));
    let mut range = HeaderMap::new();
    range.insert(header::RANGE, "bytes=3-7".parse().unwrap());
    let response = get(signed.clone(), range).await.unwrap();
    assert_eq!(response.status(), 206);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 3-7/12");
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 5).await.unwrap(),
        "Hello"
    );
    let base = signed.rsplit_once('/').unwrap().0;
    let css = get(format!("{base}/style.css"), HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(css.headers()[header::CONTENT_TYPE], "text/css");
    let revision =
        || create_url(&a, sid, &resource("my page.html")).unwrap()["fileRevision"].clone();
    assert_eq!(revision(), first["fileRevision"]);
    fs::write(workspace.path().join("other.css"), "irrelevant").unwrap();
    assert_eq!(revision(), first["fileRevision"]);
    fs::write(workspace.path().join("style.css"), "p { color: blue; }").unwrap();
    assert_ne!(revision(), first["fileRevision"]);
    fs::write(workspace.path().join("size.gif"), b"GIF89a\x40\x00\x80\x00").unwrap();
    let image = create_url(&a, sid, &resource("size.gif")).unwrap();
    assert_eq!(image["imageDimensions"], json!({"width":64,"height":128}));
    for path in [
        ".hidden.css",
        "../style.css",
        "%2e%2e/style.css",
        "/style.css",
        "bad.unknown",
    ] {
        assert_eq!(
            get(format!("{base}/{path}"), HeaderMap::new())
                .await
                .unwrap()
                .status(),
            404
        );
    }
    assert_eq!(
        create_url(&a, sid, &resource("../other.html")).unwrap_err()["_tag"],
        "AssetWorkspacePathValidationError"
    );
    let exact = url(&json!({"_tag":"media-file","threadId":"t","path":file}));
    fs::rename(&file, workspace.path().join("old.html")).unwrap();
    fs::write(file, b"replacement").unwrap();
    assert_eq!(get(exact, HeaderMap::new()).await.unwrap().status(), 404);
    assert_eq!(get(signed, HeaderMap::new()).await.unwrap().status(), 200);
    let unscoped = create_url(&a, "unknown-session", &resource("my page.html")).unwrap();
    assert_eq!(
        get(
            unscoped["relativeUrl"].as_str().unwrap().to_owned(),
            HeaderMap::new()
        )
        .await
        .unwrap()
        .status(),
        404
    );
    let secret = state.path().join("secrets/key.pdf");
    fs::write(&secret, b"private").unwrap();
    assert_eq!(
        create_url(&a, sid, &resource(secret.to_str().unwrap())).unwrap_err()["_tag"],
        MISSING
    );
}

#[test]
fn checks_the_resource_scope_and_preview_whitelist() {
    assert_eq!(
        asset_scope(&json!({"_tag":"native-app-icon","app":{"_tag":"app-path"}})),
        FILE_SCOPE
    );
    assert_eq!(
        asset_scope(&json!({"_tag":"native-app-icon","app":{"_tag":"app-id"}})),
        READ_SCOPE
    );
    assert!(mime(Path::new("report.docx")).is_some());
    assert!(mime(Path::new("notes.txt")).is_none());
    assert!(!local_path(r"\\server\share\photo.png"));
}

#[test]
fn project_favicons_use_projection_and_tool_images_follow_the_stored_block_order() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let a = auth::Authority::new(dir.path(), String::new(), String::new()).unwrap();
    let db = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE projection_projects(workspace_root, favicon_path, archived_at, deleted_at);
        CREATE TABLE orchestration_v2_projection_threads(thread_id, deleted_at);
        CREATE TABLE orchestration_v2_projection_turn_items(thread_id, turn_item_id, payload_json);
        INSERT INTO orchestration_v2_projection_threads VALUES ('t',NULL)",
    )
    .unwrap();
    db.execute(
        "INSERT INTO projection_projects VALUES (?1,NULL,NULL,NULL)",
        [project.path().to_str().unwrap()],
    )
    .unwrap();
    fs::write(project.path().join("favicon.svg"), b"<svg/>").unwrap();
    let favicon = json!({"_tag":"project-favicon","cwd":project.path(),"path":"ignored.png"});
    let issued = create_url(&a, "s", &favicon).unwrap();
    assert_eq!(issued["sourcePath"], "favicon.svg");
    let item = json!({"type":"dynamic_tool","output":{"content":[{"type":"text","text":"note"},
        {"type":"image","mimeType":"image/png"}, {"type":"image","source":{"type":"base64","media_type":"image/gif","data":"R0lG"}}]}});
    db.execute(
        "INSERT INTO orchestration_v2_projection_turn_items VALUES ('t','i',?1)",
        [item.to_string()],
    )
    .unwrap();
    let mut resource = json!({"_tag":"tool-output-image","threadId":"t","itemId":"i","index":0});
    assert_eq!(create_url(&a, "s", &resource).unwrap_err()["_tag"], MISSING);
    resource["index"] = 1.into();
    assert!(
        create_url(&a, "s", &resource).unwrap()["relativeUrl"]
            .as_str()
            .unwrap()
            .ends_with("/image-2.gif")
    );
    let Some((Source::Bytes(bytes), "image/gif", None)) = resources::resolve(dir.path(), &resource)
    else {
        panic!("Missing tool image")
    };
    assert_eq!(bytes, b"GIF");
}

#[tokio::test]
async fn inline_html_attachments_run_only_in_a_sandbox() {
    let state = tempfile::tempdir().unwrap();
    crate::serve::bootstrap(state.path()).unwrap();
    let a = Arc::new(
        auth::Authority::new(state.path(), "c".into(), "http://localhost".into()).unwrap(),
    );
    let scopes = [FILE_SCOPE.to_owned(), READ_SCOPE.to_owned()];
    let (code, _) =
        auth::issue_code(state.path(), &scopes, "one-time-token", None, 60_000).unwrap();
    let (_, token) = a.redeem(&code, None, None).unwrap();
    let session = a.session(&token).unwrap();
    let sid = session["sessionId"].as_str().unwrap();
    fs::create_dir_all(state.path().join("attachments")).unwrap();

    for (ext, disposition, kind, policy) in [
        (
            "html",
            "inline",
            "text/html; charset=utf-8",
            "sandbox allow-scripts allow-forms allow-popups allow-downloads",
        ),
        ("html", "attachment", "application/octet-stream", "sandbox"),
        (
            "svg",
            "inline",
            "image/svg+xml",
            "default-src 'none'; style-src 'unsafe-inline'; sandbox",
        ),
        ("svg", "attachment", "application/octet-stream", "sandbox"),
    ] {
        let id = format!("thread-00000000-0000-4000-8000-000000000000-{ext}");
        fs::write(
            state.path().join(format!("attachments/{id}.{ext}")),
            "<p>hi</p>",
        )
        .unwrap();
        let resource = json!({"attachmentId":id,"disposition":disposition});
        let issued = crate::serve::attachments::issue_view(&a, sid, &resource).unwrap();
        let request = Request::builder()
            .uri(issued["relativeUrl"].as_str().unwrap())
            .body(Body::empty())
            .unwrap();
        let response = crate::serve::attachments::view(a.clone(), request).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], kind);
        assert_eq!(response.headers()["content-security-policy"], policy);
    }
}
