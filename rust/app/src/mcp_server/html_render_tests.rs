use super::*;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

fn principal(mode: &str) -> McpPrincipal {
    McpPrincipal {
        peer_link: false,
        schedule_write: false,
        plan_only: false,
        link_expires_at: None,
        session_id: "session".into(),
        thread_id: Some("Thread 1".into()),
        scopes: vec!["orchestration:read".into(), "orchestration:operate".into()],
        runtime_mode_ceiling: mode.into(),
    }
}

#[test]
fn refuses_viewport_heights_only_where_they_style_the_page() {
    for page in [
        "<style>main{min-height:100vh}</style>",
        "<style media=screen>main{height: calc(100dvh - 2rem)}",
        "<div style=height:.5svh></div>",
        "<style-guide style='height:100vmax'></style-guide>",
        "<script>box.innerHTML = \"<div style='height:100vh'></div>\";</script>",
        "<style>/* don't */main{height:100vh}/* it's */</style>",
        "<style>main{background:url(https://example.com/*);height:100vh}</style>",
    ] {
        assert!(viewport_height(page).is_some(), "{page}");
    }
    for page in [
        "<style>main{width:100vw}.h-100vmax{height:200px}</style>",
        "<p>Avoid 100vh here.</p><!-- <div style=\"height:100vh\"> --><script>const u = '100vh';</script>",
        "<style-guide title=\"Example style='height:100vh'\">ok</style-guide>",
        "<style>p::after{content:\"\\\"100vh\\\"\"}</style>",
    ] {
        assert_eq!(viewport_height(page), None, "{page}");
    }
}

#[test]
fn puts_the_head_in_the_document_head_and_never_in_inert_markup() {
    let page = inject_head("<!doctype html><html><head><title>t</title></head></html>");
    assert!(page.find("<head>") < page.find("<style id=\"t3-theme\">"));
    assert!(page.find("<style id=\"t3-theme\">") < page.find("<title>"));
    let page = inject_head("<template><head></head></template><p>hi</p>");
    assert!(page.starts_with("<!doctype html><head><meta charset=\"utf-8\">"));
    let page = inject_head("<head><meta charset=utf-8><meta name=viewport content=x></head>");
    assert_eq!(page.matches("charset").count(), 1);
    assert!(!page.contains("width=device-width"));
}

#[test]
fn inlines_images_and_lists_the_unreadable_ones() {
    let dir = tempfile::tempdir().unwrap();
    let shot = dir.path().join("a&b.png");
    fs::write(&shot, PNG).unwrap();
    let secret = dir.path().join("secret.png");
    fs::write(&secret, "API_KEY=abc123").unwrap();
    let (shot, secret) = (shot.to_str().unwrap(), secret.to_str().unwrap());
    let escaped = shot.replace('&', "&amp;");
    let source = format!(
        "<p>\"{shot}\"</p><img src=\"{escaped}\"><div style=\"background:url({shot})\"></div><img src=\"https://x/a.png\">"
    );
    let (html, missing) = inline_local_images(&source).unwrap();
    let uri = format!("data:image/png;base64,{}", STANDARD.encode(PNG));
    assert!(missing.is_empty());
    // Visible text keeps its path.
    assert_eq!(
        html,
        format!(
            "<p>\"{shot}\"</p><img src=\"{uri}\"><div style=\"background:url({uri})\"></div><img src=\"https://x/a.png\">"
        )
    );
    let source = format!("<img src=\"{secret}\"><img src=\"/t3-missing/x.gif\">");
    let (html, missing) = inline_local_images(&source).unwrap();
    assert_eq!(html, source);
    assert_eq!(missing, [secret, "/t3-missing/x.gif"]);
}

#[test]
fn publishes_a_page_and_reads_paths_only_for_full_access() {
    let state = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let publish = |mode: &str, args: Value| call(state.path(), &principal(mode), &args);
    let result = publish(
        "approval-required",
        json!({"html":"<p>hi</p>","title":"  Chart  ","height":9000}),
    )
    .unwrap();
    let reference = &result["htmlRender"];
    assert_eq!(reference["title"], "Chart");
    assert_eq!(reference["height"], 2000);
    let id = reference["attachmentId"].as_str().unwrap();
    assert!(id.starts_with("thread-1-") && id.ends_with("-html"), "{id}");
    let stored = fs::read_to_string(state.path().join(format!("attachments/{id}.html"))).unwrap();
    assert!(stored.contains("t3-theme") && stored.ends_with("<p>hi</p>"));

    let page = work.path().join("page.html");
    fs::write(&page, "<!doctype html><p>file</p>").unwrap();
    let by_path = |path: &Path| json!({"path":path,"title":"t","height":100});
    assert_eq!(
        publish("approval-required", by_path(&page)).unwrap_err().0,
        "capability_denied"
    );
    publish("full-access", by_path(&page)).unwrap();

    let secret = work.path().join(".env");
    fs::write(&secret, "<!doctype html>API_KEY=abc123").unwrap();
    let renamed = work.path().join("renamed.html");
    fs::write(&renamed, "API_KEY=abc123").unwrap();
    let linked = work.path().join("linked.html");
    fs::hard_link(&secret, &linked).unwrap();
    fs::create_dir_all(state.path().join("secrets")).unwrap();
    let internal = state.path().join("secrets/internal.html");
    fs::write(&internal, "<!doctype html>").unwrap();
    for refused in [&secret, &renamed, &linked, &internal] {
        let (code, message) = publish("full-access", by_path(refused)).unwrap_err();
        assert_eq!(code, "invalid_request");
        assert!(
            message.contains("is not a readable HTML document"),
            "{message}"
        );
    }

    for args in [
        json!({"title":"t","height":100}),
        json!({"html":"<p>","path":page,"title":"t","height":100}),
    ] {
        assert_eq!(
            publish("full-access", args).unwrap_err().1,
            "Pass exactly one of html or path."
        );
    }
    for args in [
        json!({"html":"<p>","height":100}),
        json!({"html":"<p>","title":"t","height":1.5}),
        json!({"html":"","title":"t","height":100}),
    ] {
        assert_eq!(
            publish("full-access", args).unwrap_err().0,
            "invalid_params"
        );
    }
}
