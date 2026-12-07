use std::io::{self, BufRead, Read, Write};
use std::net::SocketAddr;
use std::num::NonZeroU16;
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
use crate::startup::{self, State as Startup};
use crate::static_assets::{BuildDescription, StaticAssets};
use tokio::sync::watch;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    #[serde(default)]
    trace_pipe: bool,
    host: Option<String>,
    port: u16,
    backend_port: NonZeroU16,
    token: String,
    browser_origins: Vec<String>,
    dev_server: Option<crate::cors::DevServer>,
    session_config: Option<crate::session::SessionConfig>,
    #[serde(flatten)]
    dev_redirect: crate::dev_redirect::DevRedirectConfig,
    static_build: Option<BuildDescription>,
    static_dir: Option<std::path::PathBuf>,
    #[serde(default)]
    private_network_only: bool,
    #[serde(default)]
    ready_signal: bool,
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
    let listener = crate::network_listener::bind(
        config.host.as_deref(),
        config.port,
        config.private_network_only,
    )
    .await?;
    let address = listener.local_addr()?;
    let browser = match config.dev_server {
        Some(server) => server.browser_config()?,
        None => crate::cors::BrowserConfig {
            origins: config.browser_origins,
            dev_redirect: config.dev_redirect,
        },
    };
    let origins: Option<Arc<[String]>> =
        crate::cors::uses_browser_cors().then(|| Arc::from(browser.origins));
    let assets = if origins.as_deref().is_some_and(|origins| origins.is_empty()) {
        match (config.static_dir, config.static_build) {
            (Some(root), _) => StaticAssets::from_directory(original.clone(), root).await,
            (_, Some(build)) => StaticAssets::from_build(original.clone(), build).await,
            _ => None,
        }
    } else {
        None
    };

    let signal_expected = config.ready_signal;
    let (updates, status) = watch::channel(if signal_expected {
        Startup::Starting(None)
    } else {
        Startup::Legacy
    });
    let session = Arc::new(OnceLock::new());
    let trace = config
        .trace_pipe
        .then(crate::trace_pipe::TracePipe::open)
        .and_then(Result::ok);
    let trace_sender = trace.as_ref().map(|trace| trace.sender.clone());
    let app = crate::router(
        original.clone(),
        assets,
        Some(session.clone()),
        origins.clone(),
        browser.dev_redirect,
    );
    #[cfg(feature = "native-preview")]
    let app =
        if let Some(native) = crate::native_preview::NativePreview::configured(original.clone()) {
            app.layer(middleware::from_fn_with_state(
                native,
                crate::native_preview::route,
            ))
        } else {
            app
        };
    let app = match std::env::var_os("T3CODE_TAURI_DELIVERIES").map(std::path::PathBuf::from).filter(|path| path.is_absolute()) {
        Some(dir) => app.layer(middleware::from_fn_with_state((original.clone(), dir), crate::delivery::handle)),
        None => app,
    };
    let app = app.layer(middleware::from_fn_with_state(
        (original.clone(), status),
        wait_for_backend,
    ));
    let (serving, routes_installed) = tokio::sync::oneshot::channel();
    let ready = updates.clone();
    let initialize = tokio::spawn(async move {
        if signal_expected {
            if routes_installed.await.is_err() {
                return;
            }
        } else {
            while !matches!(
                tokio::time::timeout(Duration::from_secs(1), original.is_ready()).await,
                Ok(true)
            ) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        ready.send_replace(Startup::Ready);
        if let Some(response) =
            AnonymousSession::load(original, origins, config.session_config, trace_sender).await
        {
            let _ = session.set(response);
        }
    });
    let (supervisor_lost, supervisor) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        if signal_expected {
            let mut line = String::new();
            loop {
                line.clear();
                if input.by_ref().take(128).read_line(&mut line).is_err() || !line.ends_with('\n') {
                    return;
                }
                if line == "ready\n" {
                    break;
                }
                let Ok(progress) = serde_json::from_str(&line) else {
                    return;
                };
                updates.send_replace(Startup::Starting(progress));
            }
            let _ = serving.send(());
        }
        let _ = io::copy(&mut input, &mut io::sink());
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
    let result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        tokio::select! {
            _ = original::shutdown_signal() => {}
            _ = supervisor => {}
        }
    })
    .await;
    initialize.abort();
    let _ = initialize.await;
    if let Some(trace) = trace {
        trace.finish();
    }
    result?;
    Ok(())
}

async fn wait_for_backend(
    State((original, status)): State<(Original, watch::Receiver<Startup>)>,
    request: Request,
    next: Next,
) -> Response {
    let current = *status.borrow();
    match current {
        Startup::Ready => next.run(request).await,
        Startup::Starting(progress) => startup::response(&request, progress),
        Startup::Legacy => original::proxy(State(original), request).await,
    }
}
