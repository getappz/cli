//! `/api/links/thread/{stream,history,item}`: what an environment serves of its threads to the
//! environments linked to it, signed in with the link's own session as on `/mcp`.

use super::{Arc, Duration, Value, auth::Authority, json, shell, thread_detail};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use rusqlite::OptionalExtension;
use std::{
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
};
use tokio::{sync::broadcast::error::RecvError, time};

const STREAM: &str = "/api/links/thread/stream";
const HISTORY: &str = "/api/links/thread/history";
const ITEM: &str = "/api/links/thread/item";
/// How soon an open stream ends after its link is revoked here or the beta is turned off.
const ACCESS_RECHECK: Duration = Duration::from_secs(30);
/// Cloudflare closes idle streams after about 100 seconds.
const HEARTBEAT: Duration = Duration::from_secs(20);
const REFRESH: Duration = Duration::from_millis(500);

pub(super) fn serves(path: &str) -> bool {
    matches!(path, STREAM | HISTORY | ITEM)
}

fn refusal(status: StatusCode, error: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "error": error })),
    )
        .into_response()
}

fn with_expiry(mut response: Response, expires: Option<String>) -> Response {
    if let Some(expires) = expires.and_then(|at| HeaderValue::from_str(&at).ok()) {
        response.headers_mut().insert("t3-link-expires-at", expires);
    }
    response
}

fn bearer(request: &Request) -> Option<String> {
    let (scheme, token) = request
        .headers()
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    (scheme.eq_ignore_ascii_case("Bearer") && !token.trim().is_empty())
        .then(|| token.trim().to_owned())
}

/// Whether the thread is there to read: `Ok(false)` once it is missing or deleted.
fn exists(
    dir: &std::path::Path,
    id: &str,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let db = shell::open(dir)?;
    crate::legacy_history::ensure_transcript(dir, &db, id)?;
    Ok(db
        .query_row(
            "SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

pub(super) async fn handle(authority: Arc<Authority>, request: Request) -> Response {
    let read_failed = || refusal(StatusCode::INTERNAL_SERVER_ERROR, "thread_read_failed");
    if request.headers().contains_key(header::ORIGIN) {
        return refusal(StatusCode::FORBIDDEN, "origin_not_allowed");
    }
    let Some(token) = bearer(&request) else {
        return refusal(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let a = authority.clone();
    let t = token.clone();
    let Ok(Some(principal)) = tokio::task::spawn_blocking(move || a.link_principal(&t).ok()).await
    else {
        return refusal(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    if !principal.peer_link {
        return refusal(StatusCode::FORBIDDEN, "not_a_link_session");
    }
    if !crate::environment_cli::enabled(authority.dir()) {
        return refusal(StatusCode::FORBIDDEN, "linked_environments_off");
    }
    let query = request.uri().query().unwrap_or_default().to_owned();
    let params: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    let invalid = || refusal(StatusCode::BAD_REQUEST, "invalid_request");
    let Some(thread) = params.get("thread").filter(|id| !id.is_empty()).cloned() else {
        return invalid();
    };
    let a = authority.clone();
    let id = thread.clone();
    match tokio::task::spawn_blocking(move || exists(a.dir(), &id)).await {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => return refusal(StatusCode::NOT_FOUND, "thread_not_found"),
        _ => return read_failed(),
    }
    let expires = principal.link_expires_at;
    let path = request.uri().path();
    let body = if path == STREAM {
        let mut reader = Reader::new(authority.clone(), thread);
        let Some(first) = reader.items().await else {
            return read_failed();
        };
        return with_expiry(stream(reader, first, token), expires);
    } else if path == HISTORY {
        if params.get("cursor").is_none_or(String::is_empty) {
            return invalid();
        }
        let a = authority.clone();
        tokio::task::spawn_blocking(move || {
            thread_detail::http_snapshot(a.dir(), &thread, thread_detail::View::History, &query)
                .ok()
        })
        .await
        .ok()
        .flatten()
    } else {
        let Some(item) = params.get("item").filter(|id| !id.is_empty()).cloned() else {
            return invalid();
        };
        let a = authority.clone();
        tokio::task::spawn_blocking(move || thread_detail::turn_item(a.dir(), &thread, &item).ok())
            .await
            .ok()
            .flatten()
    };
    match body {
        Some(body) => with_expiry(
            ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response(),
            expires,
        ),
        None => read_failed(),
    }
}

/// The owner's thread subscription with a bounded snapshot: the same items, in the same order.
struct Reader {
    authority: Arc<Authority>,
    selection: thread_detail::Selection,
    feed: Option<thread_detail::Feed>,
    previous: Option<Arc<Value>>,
}

impl Reader {
    fn new(authority: Arc<Authority>, thread: String) -> Self {
        Self {
            authority,
            selection: thread_detail::Selection {
                id: thread,
                bounded: true,
                deferred: false,
            },
            feed: Some(thread_detail::Feed::default()),
            previous: None,
        }
    }

    /// What changed since the last read, or `None` once the thread cannot be read.
    async fn items(&mut self) -> Option<Vec<Value>> {
        let after = self
            .previous
            .as_ref()
            .and_then(|snapshot| snapshot["snapshotSequence"].as_u64());
        let mut feed = self.feed.take()?;
        let a = self.authority.clone();
        let selection = self.selection.clone();
        let (feed, update) = tokio::task::spawn_blocking(move || {
            let active = BTreeSet::from([selection.clone()]);
            let requested = BTreeMap::from([(0u8, (selection, after))]);
            let update = feed
                .read(a.dir(), &active, &requested)
                .ok()
                .and_then(|mut read| read.remove(&0));
            (feed, update)
        })
        .await
        .ok()?;
        self.feed = Some(feed);
        let update = update?.ok()??;
        let unchanged = self
            .previous
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, &update.snapshot));
        let mut items = update.replay.unwrap_or_default();
        if items.is_empty() && !unchanged {
            items.push(update.snapshot.as_ref().clone());
        }
        self.previous = Some(update.snapshot);
        Some(items)
    }
}

fn event(item: &Value) -> Bytes {
    Bytes::from(format!("data: {item}\n\n"))
}

/// Server-sent events with a heartbeat, never cached or buffered on the way.
fn stream(mut reader: Reader, first: Vec<Value>, token: String) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(16);
    tokio::spawn(async move {
        let mut commits = crate::provider_jobs::projection_commits();
        let mut refresh = time::interval(REFRESH);
        refresh.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut ping = time::interval_at(time::Instant::now() + HEARTBEAT, HEARTBEAT);
        let mut recheck = time::interval_at(time::Instant::now() + ACCESS_RECHECK, ACCESS_RECHECK);
        let mut items = first;
        loop {
            for item in &items {
                if tx.send(event(item)).await.is_err() {
                    return;
                }
            }
            items = loop {
                tokio::select! {
                    _ = tx.closed() => return,
                    commit = commits.recv() => match commit {
                        Ok(id) if id != reader.selection.id => continue,
                        Err(RecvError::Closed) => return,
                        _ => {}
                    },
                    _ = refresh.tick() => {}
                    _ = ping.tick() => {
                        if tx.send(Bytes::from_static(b": ping\n\n")).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    _ = recheck.tick() => {
                        let a = reader.authority.clone();
                        let t = token.clone();
                        let admitted = tokio::task::spawn_blocking(move || {
                            a.link_principal(&t).is_ok() && crate::environment_cli::enabled(a.dir())
                        })
                        .await
                        .unwrap_or(false);
                        if !admitted {
                            return;
                        }
                        continue;
                    }
                }
                // A failed read closes the response; the linking environment reports it and reconnects.
                let Some(items) = reader.items().await else {
                    return;
                };
                break items;
            };
        }
    });
    let body = futures_util::stream::unfold(rx, |mut rx| async {
        rx.recv()
            .await
            .map(|bytes| (Ok::<_, Infallible>(bytes), rx))
    });
    let mut response = Response::new(Body::from_stream(body));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    // no-transform keeps the compression middleware from buffering the stream.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use rusqlite::Connection;

    const AT: &str = "2026-12-10T00:00:00.000Z";

    fn seed(dir: &std::path::Path) {
        Connection::open(dir.join("statev2.sqlite"))
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at)
                   VALUES ('p','Project','/tmp','[]','{AT}','{AT}');
                 INSERT INTO orchestration_v2_projection_threads
                   (thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,payload_json)
                   VALUES ('t','p','Task','codex','full-access','default','{AT}','{AT}','{{\"modelSelection\":{{\"model\":\"m\"}}}}'),
                          ('gone','p','Gone','codex','full-access','default','{AT}','{AT}','{{}}');
                 UPDATE orchestration_v2_projection_threads SET deleted_at='{AT}' WHERE thread_id='gone';
                 INSERT INTO orchestration_v2_projection_turn_items
                   (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
                   VALUES ('item','t','r','n',1,'dynamic_tool','completed','{AT}','{{}}');"
            ))
            .unwrap();
    }

    async fn get(a: &Arc<Authority>, token: Option<&str>, origin: bool, uri: &str) -> Response {
        let mut request = Request::builder().uri(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if origin {
            request = request.header(header::ORIGIN, "http://example.test");
        }
        handle(a.clone(), request.body(Body::empty()).unwrap()).await
    }

    async fn json_of(response: Response) -> (StatusCode, Option<String>, Value) {
        let status = response.status();
        let expires = response
            .headers()
            .get("t3-link-expires-at")
            .map(|v| v.to_str().unwrap().to_owned());
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, expires, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn refuses_what_mcp_refuses_and_reads_what_the_owner_reads() {
        let (dir, authority, token, _) = crate::serve::auth::tests::linked();
        seed(dir.path());
        let a = Arc::new(authority);
        let error = |status: StatusCode, code: &str| (status, None, json!({"error": code}));

        let uri = "/api/links/thread/item?thread=t&item=item";
        assert_eq!(
            json_of(get(&a, Some(&token), true, uri).await).await,
            error(StatusCode::FORBIDDEN, "origin_not_allowed")
        );
        assert_eq!(
            json_of(get(&a, None, false, uri).await).await,
            error(StatusCode::UNAUTHORIZED, "unauthorized")
        );
        assert_eq!(
            json_of(get(&a, Some("nope"), false, uri).await).await,
            error(StatusCode::UNAUTHORIZED, "unauthorized")
        );
        assert_eq!(
            json_of(get(&a, Some(&token), false, "/api/links/thread/item?item=item").await).await,
            error(StatusCode::BAD_REQUEST, "invalid_request")
        );
        assert_eq!(
            json_of(
                get(
                    &a,
                    Some(&token),
                    false,
                    "/api/links/thread/item?thread=missing&item=item"
                )
                .await
            )
            .await,
            error(StatusCode::NOT_FOUND, "thread_not_found")
        );
        assert_eq!(
            json_of(
                get(
                    &a,
                    Some(&token),
                    false,
                    "/api/links/thread/item?thread=gone&item=item"
                )
                .await
            )
            .await,
            error(StatusCode::NOT_FOUND, "thread_not_found")
        );
        assert_eq!(
            json_of(get(&a, Some(&token), false, "/api/links/thread/item?thread=t").await).await,
            error(StatusCode::BAD_REQUEST, "invalid_request")
        );
        assert_eq!(
            json_of(
                get(
                    &a,
                    Some(&token),
                    false,
                    "/api/links/thread/history?thread=t"
                )
                .await
            )
            .await,
            error(StatusCode::BAD_REQUEST, "invalid_request")
        );
        assert_eq!(
            json_of(
                get(
                    &a,
                    Some(&token),
                    false,
                    "/api/links/thread/history?thread=t&cursor=junk"
                )
                .await
            )
            .await,
            error(StatusCode::INTERNAL_SERVER_ERROR, "thread_read_failed")
        );

        let (status, expires, body) = json_of(get(&a, Some(&token), false, uri).await).await;
        assert_eq!(status, StatusCode::OK);
        assert!(expires.is_some_and(|at| at.ends_with('Z')));
        assert_eq!(body["item"]["id"], "item");

        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let cursor = URL_SAFE_NO_PAD
            .encode(json!({"v":1,"seq":0,"st":"t","si":"item","p":0,"o":1}).to_string());
        let uri = format!("/api/links/thread/history?thread=t&cursor={cursor}");
        let (status, expires, _) = json_of(get(&a, Some(&token), false, &uri).await).await;
        assert_eq!(status, StatusCode::OK);
        assert!(expires.is_some());
    }

    #[tokio::test]
    async fn refuses_a_session_that_is_not_a_link_and_a_link_whose_setting_is_off() {
        let uri = "/api/links/thread/item?thread=t&item=item";
        let (dir, authority, _, _) = crate::serve::auth::tests::linked();
        let a = Arc::new(authority);
        // A browser session is a valid bearer on other routes but not a link.
        let mut conn = rusqlite::Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        let tx = conn.transaction().unwrap();
        let grant = a
            .oauth_token(&tx, "agent", "read-only", &["orchestration:read"], false)
            .unwrap();
        tx.commit().unwrap();
        let plain = grant["access_token"].as_str().unwrap();
        assert_eq!(
            json_of(get(&a, Some(plain), false, uri).await).await,
            (
                StatusCode::FORBIDDEN,
                None,
                json!({"error": "not_a_link_session"})
            )
        );

        let (dir, authority, token, _) = crate::serve::auth::tests::linked();
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"linkedEnvironmentsEnabled":false}"#,
        )
        .unwrap();
        let a = Arc::new(authority);
        assert_eq!(
            json_of(get(&a, Some(&token), false, uri).await).await,
            (
                StatusCode::FORBIDDEN,
                None,
                json!({"error": "linked_environments_off"})
            )
        );
    }

    #[tokio::test]
    async fn streams_the_threads_snapshot_first() {
        let (dir, authority, token, _) = crate::serve::auth::tests::linked();
        seed(dir.path());
        let a = Arc::new(authority);
        let response = get(&a, Some(&token), false, "/api/links/thread/stream?thread=t").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        assert!(response.headers().contains_key("t3-link-expires-at"));
        let mut chunks = response.into_body().into_data_stream();
        let first = chunks.next().await.unwrap().unwrap();
        let text = std::str::from_utf8(&first).unwrap();
        let item: Value =
            serde_json::from_str(text.strip_prefix("data: ").unwrap().trim_end()).unwrap();
        assert_eq!(item["kind"], "snapshot");
        assert_eq!(item["projection"]["thread"]["id"], "t");
    }
}
