use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use podimo_rs::{app, config::Config, telemetry, AppState};
use tokio::net::TcpListener;
use tokio::signal;

/// How long open connections get after the shutdown signal. Below Docker's
/// default 10 s stop timeout, so the process exits by itself and its
/// destructors run instead of being SIGKILLed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(8);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let config = Config::from_env().context("loading configuration")?;

    telemetry::init(config.debug);
    config.log_startup();
    podimo_rs::podimo::hls::log_ffmpeg_status().await;

    let addr: SocketAddr = config
        .bind_host
        .parse()
        .with_context(|| format!("parsing PODIMO_BIND_HOST={}", config.bind_host))?;

    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    tracing::info!(target: "podimo", "listening on {}", listener.local_addr()?);

    let state = AppState::new(config).await?;
    podimo_rs::spawn_checks(&state);
    let app = app(state).await?;

    // Returning from `main` drops the tokio runtime, which cancels the
    // remaining connection tasks. That drops the last `AppState` clones, and
    // with them the episode `TempDir` (deleted) and the `kill_on_drop` ffmpeg
    // children. Don't call `std::process::exit` here: it skips destructors.
    podimo_rs::serve(listener, app, shutdown_signal(), SHUTDOWN_GRACE)
        .await
        .context("server crashed")?;

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c().await.expect("install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!(target: "podimo", "shutting down");
}
