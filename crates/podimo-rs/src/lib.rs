//! Podimo-to-RSS proxy library: [`app`] builds the Axum router, [`AppState`]
//! is the shared state, and the `cache`/`checks`/`config`/`podimo`/`telemetry` modules
//! are exposed for the binary and integration tests.

pub(crate) mod blocklist;
pub mod cache;
pub mod checks;
pub mod config;
pub(crate) mod episode_files;
pub(crate) mod error;
pub(crate) mod handlers;
pub(crate) mod keyed_locks;
pub mod library;
pub(crate) mod middleware;
pub mod podimo;
pub(crate) mod state;
pub mod telemetry;
pub(crate) mod templates;
pub(crate) mod util;

use axum::Router;

pub use state::AppState;

/// Build the Axum app wired with shared state and middleware.
pub async fn app(state: AppState) -> anyhow::Result<Router> {
    let router = Router::new()
        .merge(handlers::healthz::router())
        .merge(handlers::index::router())
        .merge(handlers::feed::router())
        .merge(handlers::audiobook::router())
        .merge(handlers::library::router())
        .merge(handlers::setup::router())
        .merge(handlers::checks::router())
        .merge(handlers::stream::router())
        .fallback(handlers::not_found::fallback)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::after_request,
        ))
        .with_state(state);

    Ok(router)
}

/// Start the scheduled show checks (see `checks`): every `CHECK_INTERVAL`
/// seconds, the first a minute after startup. Does nothing when checks are
/// off or `CHECK_INTERVAL=0`.
pub fn spawn_checks(state: &AppState) {
    if state.checks.is_none() || state.config.check_interval == 0 {
        return;
    }
    let interval = std::time::Duration::from_secs(state.config.check_interval);
    tokio::spawn(checks::schedule(state.clone(), interval));
}

/// Serve `app` on `listener` until `shutdown` resolves, then give open
/// connections `grace` to finish before returning anyway.
pub async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    grace: std::time::Duration,
) -> std::io::Result<()> {
    let (signalled_tx, mut signalled_rx) = tokio::sync::watch::channel(false);
    let signal = async move {
        shutdown.await;
        let _ = signalled_tx.send(true);
    };
    let server = async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(signal)
            .await
    };
    let grace_over = async move {
        // Resolves `grace` after the shutdown signal; never without one.
        if signalled_rx.wait_for(|signalled| *signalled).await.is_err() {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(grace).await;
    };
    tokio::select! {
        result = server => result,
        () = grace_over => {
            tracing::warn!(
                target: "podimo",
                "connections still open {grace:?} after the shutdown signal; closing them"
            );
            Ok(())
        }
    }
}
