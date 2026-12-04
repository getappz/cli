use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::HeaderValue;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::serve::{Listener as _, ListenerExt};
use serde::Deserialize;

use crate::original::{self, Original};
use crate::session::AnonymousSession;
use crate::static_assets::{BuildDescription, StaticAssets};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    host: Option<IpAddr>,
    port: u16,
    backend_port: NonZeroU16,
    token: String,
    browser_origins: Vec<String>,
    #[serde(flatten)]
    dev_redirect: crate::dev_redirect::DevRedirectConfig,
    static_build: Option<BuildDescription>,
    #[serde(default)]
    private_network_only: bool,
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let config: Config = serde_json::from_str(&line)?;
    if config.token.is_empty() {
        return Err("attached HTTP requires a backend token".into());
    }
    let original = Original::attach(
        config.backend_port.get(),
        HeaderValue::from_str(&config.token)?,
    );
    let listener =
        crate::network_listener::bind(config.host, config.port, config.private_network_only)?;
    let address = listener.local_addr()?;
    let origins: Option<Arc<[String]>> =
        crate::cors::uses_browser_cors().then(|| Arc::from(config.browser_origins));
    let assets = if origins.as_deref().is_some_and(|origins| origins.is_empty())
        && let Some(build) = config.static_build
    {
        StaticAssets::from_build(original.clone(), build).await
    } else {
        None
    };

    let ready = Arc::new(AtomicBool::new(false));
    let session = Arc::new(OnceLock::new());
    let app = crate::router(
        original.clone(),
        assets,
        Some(session.clone()),
        origins.clone(),
        config.dev_redirect,
    )
    .layer(middleware::from_fn_with_state(
        (original.clone(), ready.clone()),
        wait_for_backend,
    ));
    tokio::spawn(async move {
        loop {
            if matches!(
                tokio::time::timeout(Duration::from_secs(1), original.is_ready()).await,
                Ok(true)
            ) {
                ready.store(true, Ordering::Release);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if let Some(response) = AnonymousSession::load(original, origins).await {
            let _ = session.set(response);
        }
    });
    let (supervisor_lost, supervisor) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        let _ = supervisor_lost.send(());
    });
    writeln!(
        io::stdout(),
        "{}",
        serde_json::json!({ "host": address.ip().to_string(), "port": address.port() })
    )?;
    io::stdout().flush()?;

    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        tokio::select! {
            _ = original::shutdown_signal() => {}
            _ = supervisor => {}
        }
    })
    .await?;
    Ok(())
}

async fn wait_for_backend(
    State((original, ready)): State<(Original, Arc<AtomicBool>)>,
    request: Request,
    next: Next,
) -> Response {
    if ready.load(Ordering::Acquire) {
        next.run(request).await
    } else {
        original::proxy(State(original), request).await
    }
}
