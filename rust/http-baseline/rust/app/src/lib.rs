mod attached;
mod cors;
mod dev_redirect;
mod delivery;
mod network_listener;
#[cfg(feature = "native-preview")]
mod native_preview;
mod original;
mod session;
mod startup;
mod static_assets;
mod trace_pipe;
mod units;
mod websocket;

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::serve::ListenerExt;
use original::{Original, shutdown_signal};

#[tokio::main]
pub async fn run_attached() -> Result<(), Box<dyn std::error::Error>> {
    original::report_fallbacks();
    attached::run().await
}

#[tokio::main]
pub async fn run_baseline() -> Result<(), Box<dyn std::error::Error>> {
    original::report_fallbacks();
    let (original, session_config) = Original::start().await;
    let (browser_origins, dev_redirect) = match cors::browser_config() {
        Some(config) => (
            Some(Arc::<[String]>::from(config.origins)),
            config.dev_redirect,
        ),
        None => (None, dev_redirect::DevRedirectConfig::default()),
    };
    let assets = if browser_origins
        .as_deref()
        .is_some_and(|origins| origins.is_empty())
    {
        static_assets::StaticAssets::load(original.clone()).await
    } else {
        None
    };
    let anonymous_session = session::AnonymousSession::load(
        original.clone(),
        browser_origins.clone(),
        session_config,
        None,
    )
    .await
    .map(|session| Arc::new(OnceLock::from(session)));
    let app = router(
        original.clone(),
        assets,
        anonymous_session,
        browser_origins,
        dev_redirect,
    );
    let port = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);
    let listener =
        match tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await {
            Ok(listener) => listener,
            Err(error) => {
                original.stop();
                return Err(error.into());
            }
        };
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    original.stop();
    Ok(result?)
}

fn router(
    original: Original,
    assets: Option<Arc<static_assets::StaticAssets>>,
    anonymous_session: Option<Arc<OnceLock<session::AnonymousSession>>>,
    browser_origins: Option<Arc<[String]>>,
    dev_redirect: dev_redirect::DevRedirectConfig,
) -> Router {
    let mut app = units::router().with_state(original.clone());
    if let Some(assets) = assets {
        app = app.layer(axum::middleware::from_fn_with_state(
            assets,
            static_assets::handle_static_asset,
        ));
    }
    if let Some(anonymous_session) = anonymous_session {
        app = app.layer(axum::middleware::from_fn_with_state(
            anonymous_session,
            session::handle_anonymous_session,
        ));
    }
    if let Some(origins) = browser_origins {
        if let Some(origin) = dev_redirect.dev_redirect_origin {
            app = app.layer(axum::middleware::from_fn_with_state(
                Arc::new(dev_redirect::DevRedirect {
                    original,
                    origin,
                    browser_origins: origins.clone(),
                    proxied_path_prefixes: dev_redirect.dev_proxied_path_prefixes,
                }),
                dev_redirect::handle_dev_redirect,
            ));
        }
        app = app.layer(axum::middleware::from_fn_with_state(
            origins,
            cors::handle_preflight,
        ));
    }
    if cors::uses_mcp_origin_policy() {
        app = app.layer(axum::middleware::from_fn(cors::reject_mcp_origin));
    }
    app
}
