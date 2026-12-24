use std::net::SocketAddr;

#[tokio::main]
async fn main() {
    // Loaded first, because it may set RUST_LOG; reported once logging works.
    let dotenv = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(true)
        .with_current_span(false)
        .init();

    if let Err(e) = dotenv {
        tracing::warn!(error = %e, "failed to load .env file — continuing with existing environment");
    }

    let prometheus_handle = api::metrics::init_metrics_recorder();
    let (app, state) = api::router(prometheus_handle).await.unwrap_or_else(|e| {
        tracing::error!(error = %e, "failed to initialize application");
        std::process::exit(1);
    });

    let addr: SocketAddr = "0.0.0.0:8001".parse().unwrap_or_else(|e| {
        tracing::error!(error = %e, "invalid listen address");
        std::process::exit(1);
    });
    tracing::info!(%addr, "listening");

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "failed to bind listen address");
            std::process::exit(1);
        });

    // Graceful shutdown on SIGTERM (Docker standard) + SIGINT (Ctrl-C)
    let graceful_state = state.clone();
    let shutdown = async move {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "failed to install SIGTERM handler");
                std::process::exit(1);
            });
        tokio::select! {
            _ = sigterm.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
        tracing::info!("received shutdown signal, draining connections");
        graceful_state.ws.shutdown.notify_waiters();
    };

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .unwrap_or_else(|e| {
        tracing::error!(error = %e, "server error");
        std::process::exit(1);
    });

    if let Some(handle) = &state.health.gauge_task {
        handle.abort();
    }
}
