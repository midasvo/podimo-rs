//! Show checks (opt-in via `ENABLE_CHECKS=true`, see `crate::checks`).
//!
//! Routes:
//!   - `GET  /checks`             — the page.
//!   - `POST /checks/add`         — add a show by URL or UUID, and check it.
//!   - `POST /checks/run`         — check every show now.
//!   - `POST /checks/<id>/run`    — check one show now.
//!   - `POST /checks/<id>/remove` — stop checking a show.
//!   - `GET  /checks.json`        — the results, 503 when a show fails.
//!
//! All routes 404 when checks are disabled, which `AppState::new` also makes
//! them without `LOCAL_CREDENTIALS=true`: a check logs in with the env
//! credentials, and the page has no auth of its own.

use axum::extract::{Form, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::{Deserialize, Serialize};

use crate::checks::{self, CheckedShow, Checks, MAX_CHECKED_SHOWS};
use crate::error::AppError;
use crate::state::AppState;
use crate::util::{parse_podimo_input, PodimoKind, PODCAST_ID_RE};

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/checks", get(render_page))
        .route("/checks.json", get(serve_json))
        .route("/checks/add", post(handle_add))
        .route("/checks/run", post(handle_run_all))
        .route("/checks/{id}/run", post(handle_run))
        .route("/checks/{id}/remove", post(handle_remove))
}

// The `Response` error goes straight back to axum, as in `library_or_404`.
#[allow(clippy::result_large_err)]
fn checks_or_404(state: &AppState) -> Result<&Checks, Response> {
    state.checks.as_ref().ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            "Checks are not enabled. Set ENABLE_CHECKS=true (requires LOCAL_CREDENTIALS=true).",
        )
            .into_response()
    })
}

#[derive(Serialize)]
struct PageCtx<'a> {
    error: &'a str,
    shows: Vec<ShowRow>,
    any_running: bool,
    schedule: String,
    max_shows: usize,
}

#[derive(Serialize)]
struct ShowRow {
    id: String,
    name: String,
    has_title: bool,
    /// `ok`, `failed`, `running` or `unknown`.
    status: &'static str,
    status_label: &'static str,
    failed_step: Option<String>,
    failed_detail: Option<String>,
    checked_ago: Option<String>,
    last_ok_ago: Option<String>,
    consecutive_failures: u32,
    steps: Vec<StepRow>,
}

#[derive(Serialize)]
struct StepRow {
    name: String,
    ok: bool,
    detail: String,
    elapsed_ms: u64,
}

impl ShowRow {
    fn new(show: CheckedShow, now: u64) -> Self {
        let (status, status_label) = match (&show.last, show.running) {
            (_, true) => ("running", "Checking…"),
            (None, false) => ("unknown", "Not checked yet"),
            (Some(last), false) if last.ok => ("ok", "OK"),
            (Some(_), false) => ("failed", "Failed"),
        };
        let failed = show
            .last
            .as_ref()
            .and_then(|last| last.steps.iter().find(|s| !s.ok));
        Self {
            name: show
                .title
                .clone()
                .unwrap_or_else(|| show.podcast_id.clone()),
            has_title: show.title.is_some(),
            status,
            status_label,
            failed_step: failed.map(|s| s.name.clone()),
            failed_detail: failed.map(|s| s.detail.clone()),
            checked_ago: show.last.as_ref().map(|last| ago(now, last.checked_at)),
            last_ok_ago: show.last_ok_at.map(|at| ago(now, at)),
            consecutive_failures: show.consecutive_failures,
            steps: show
                .last
                .map(|last| {
                    last.steps
                        .into_iter()
                        .map(|s| StepRow {
                            name: s.name,
                            ok: s.ok,
                            detail: s.detail,
                            elapsed_ms: s.elapsed_ms,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            id: show.podcast_id,
        }
    }
}

/// `4 min ago`, `2 days ago`: how long before `now` unix time `then` was.
fn ago(now: u64, then: u64) -> String {
    let secs = now.saturating_sub(then);
    let (n, unit) = match secs {
        0..60 => return "just now".to_string(),
        60..3600 => return format!("{} min ago", secs / 60),
        3600..86_400 => (secs / 3600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    if n == 1 {
        format!("1 {unit} ago")
    } else {
        format!("{n} {unit}s ago")
    }
}

/// `checked every 60 min`, or `on demand only` for `CHECK_INTERVAL=0`.
fn schedule_text(interval: u64) -> String {
    match interval {
        0 => "on demand only".to_string(),
        s if s % 60 == 0 => format!("checked every {} min", s / 60),
        s => format!("checked every {s} s"),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn render_page(State(state): State<AppState>) -> Response {
    render_with_error(&state, "").await
}

async fn render_with_error(state: &AppState, error: &str) -> Response {
    let checks = match checks_or_404(state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let now = now_secs();
    let shows: Vec<ShowRow> = checks
        .list()
        .await
        .into_iter()
        .map(|show| ShowRow::new(show, now))
        .collect();
    let ctx = PageCtx {
        error,
        any_running: shows.iter().any(|s| s.status == "running"),
        shows,
        schedule: schedule_text(state.config.check_interval),
        max_shows: MAX_CHECKED_SHOWS,
    };
    match state.templates.render("checks.html", &ctx) {
        Ok(body) => Html(body).into_response(),
        Err(err) => {
            tracing::error!(target: "podimo::checks", "template render failed: {err}");
            AppError::Internal(format!("template render: {err}")).into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct AddForm {
    podcast: String,
}

async fn handle_add(State(state): State<AppState>, Form(form): Form<AddForm>) -> Response {
    let checks = match checks_or_404(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let podcast_id = match parse_podimo_input(form.podcast.trim()) {
        Some((PodimoKind::Podcast, id)) if PODCAST_ID_RE.is_match(id) => id.to_string(),
        Some((PodimoKind::Audiobook, _)) => {
            return render_with_error(
                &state,
                "That looks like an audiobook URL. Checks only cover podcasts.",
            )
            .await;
        }
        _ => {
            return render_with_error(
                &state,
                "Couldn't find a show ID in that. Paste a bare UUID or the show's Podimo URL.",
            )
            .await;
        }
    };
    if let Err(err) = checks.add(&podcast_id).await {
        return render_with_error(&state, &err.to_string()).await;
    }
    // A show already on the list is checked again too, cooldown permitting.
    spawn_run_one(&state, podcast_id);
    Redirect::to("/checks").into_response()
}

fn spawn_run_one(state: &AppState, podcast_id: String) {
    let state = state.clone();
    tokio::spawn(async move {
        checks::run_one(&state, &podcast_id).await;
    });
}

async fn handle_run(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let checks = match checks_or_404(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !PODCAST_ID_RE.is_match(&id) {
        return AppError::BadRequest("Invalid id".into()).into_response();
    }
    if checks.get(&id).await.is_none() {
        return AppError::NotFound.into_response();
    }
    spawn_run_one(&state, id);
    Redirect::to("/checks").into_response()
}

async fn handle_run_all(State(state): State<AppState>) -> Response {
    if let Err(r) = checks_or_404(&state) {
        return r;
    }
    let task_state = state.clone();
    tokio::spawn(async move { checks::run_all(&task_state).await });
    Redirect::to("/checks").into_response()
}

async fn handle_remove(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let checks = match checks_or_404(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !PODCAST_ID_RE.is_match(&id) {
        return AppError::BadRequest("Invalid id".into()).into_response();
    }
    match checks.remove(&id).await {
        Ok(true) => Redirect::to("/checks").into_response(),
        Ok(false) => AppError::NotFound.into_response(),
        Err(err) => render_with_error(&state, &format!("Couldn't save the list: {err}")).await,
    }
}

#[derive(Serialize)]
struct JsonCtx {
    /// `ok`, `failing` or `unknown`.
    status: &'static str,
    shows: Vec<CheckedShow>,
}

/// One URL for a monitor such as Uptime Kuma: 503 while any show's last
/// check failed. `unknown` (nothing checked yet) is 200, so a fresh list
/// doesn't page anyone.
async fn serve_json(State(state): State<AppState>) -> Response {
    let checks = match checks_or_404(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let shows = checks.list().await;
    let status = if shows
        .iter()
        .any(|s| s.last.as_ref().is_some_and(|last| !last.ok))
    {
        "failing"
    } else if shows.iter().any(|s| s.last.is_some()) {
        "ok"
    } else {
        "unknown"
    };
    let code = if status == "failing" {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    match serde_json::to_string(&JsonCtx { status, shows }) {
        Ok(body) => (code, [(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(err) => AppError::Internal(format!("checks json: {err}")).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ago_reads_naturally() {
        assert_eq!(ago(100, 100), "just now");
        assert_eq!(ago(100, 200), "just now");
        assert_eq!(ago(300, 0), "5 min ago");
        assert_eq!(ago(3600, 0), "1 hour ago");
        assert_eq!(ago(3 * 86_400, 0), "3 days ago");
    }

    #[test]
    fn schedule_text_names_the_interval() {
        assert_eq!(schedule_text(0), "on demand only");
        assert_eq!(schedule_text(3600), "checked every 60 min");
        assert_eq!(schedule_text(90), "checked every 90 s");
    }
}
