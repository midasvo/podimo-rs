//! Show checks (`/checks`, opt-in via `ENABLE_CHECKS=true`): whether the
//! shows someone cares about still work, tested against Podimo itself.
//!
//! `/healthz` only says the process is up, and since `/feed` serves an
//! expired listing during an outage, a feed can look fine for days while
//! every refresh fails. A check therefore reads and writes none of the
//! `podcasts` and `head` caches: it logs in, fetches the newest episodes,
//! renders and parses the feed, and probes the newest episode's audio.
//!
//! The list and the last result of each show live in one JSON file
//! (`CHECKS_FILE`). Everything in a result ends up on an unauthenticated
//! page, so every `detail` goes through [`clean_detail`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::fs;
use tokio::sync::Mutex;

use crate::cache::{HeadInfo, TtlCache};
use crate::handlers::auth::local_client;
use crate::podimo::head::unknown_head_info;
use crate::podimo::hls::{self, SourceIndex};
use crate::podimo::rss::{extract_audio_url, podcasts_to_rss, StreamLinks};
use crate::state::AppState;
use crate::util::{generate_headers, random_hex_id};

pub const MAX_CHECKED_SHOWS: usize = 20;
/// A show is not checked again within this time, however often the button is pressed.
pub const CHECK_COOLDOWN: Duration = Duration::from_secs(60);
/// One whole check of one show.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(45);

/// Episodes a check fetches and renders: one GraphQL page, cut down.
const CHECK_EPISODES: usize = 5;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Between two shows of one `run_all`, so a long list doesn't hit Podimo
/// in one burst.
const PAUSE_BETWEEN_SHOWS: Duration = Duration::from_secs(2);
/// The first scheduled run waits this long, so a container that restarts
/// in a loop doesn't log in on every start.
const FIRST_RUN_DELAY: Duration = Duration::from_secs(60);
const MAX_DETAIL_CHARS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckedShow {
    pub podcast_id: String,
    /// From the last listing that worked.
    pub title: Option<String>,
    /// Unix seconds.
    pub added_at: u64,
    pub last: Option<CheckResult>,
    pub last_ok_at: Option<u64>,
    pub consecutive_failures: u32,
    #[serde(skip)]
    pub running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    /// Unix seconds, when the check started.
    pub checked_at: u64,
    pub ok: bool,
    /// In order; stops at the first failure.
    pub steps: Vec<StepResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResult {
    /// `login`, `listing`, `feed` or `audio`.
    pub name: String,
    pub ok: bool,
    /// One short line, without query strings or email addresses.
    pub detail: String,
    pub elapsed_ms: u64,
}

/// Why [`Checks::add`] refused a show.
#[derive(Debug)]
pub enum AddError {
    TooMany,
    Save(std::io::Error),
}

impl std::fmt::Display for AddError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AddError::TooMany => write!(f, "At most {MAX_CHECKED_SHOWS} shows."),
            AddError::Save(err) => write!(f, "Couldn't save the list: {err}"),
        }
    }
}

/// The checked shows, kept in memory and written to `CHECKS_FILE` whole on
/// every change.
#[derive(Clone)]
pub struct Checks {
    shows: Arc<Mutex<Vec<CheckedShow>>>,
    path: Arc<PathBuf>,
    /// Held by the one [`run_all`] that may run at a time.
    run_all: Arc<Mutex<()>>,
}

#[derive(Deserialize)]
struct StoredFile {
    #[serde(default)]
    shows: Vec<CheckedShow>,
}

#[derive(Serialize)]
struct StoredFileRef<'a> {
    shows: &'a [CheckedShow],
}

impl Checks {
    /// The list stored at `path`. A missing file is an empty list, and so is
    /// one that doesn't parse: it's overwritten on the next change.
    pub async fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let shows = match fs::read(&path).await {
            Ok(bytes) => match serde_json::from_slice::<StoredFile>(&bytes) {
                Ok(file) => file.shows,
                Err(err) => {
                    tracing::warn!(
                        target: "podimo::checks",
                        "{} is unreadable, starting with no shows: {err}",
                        path.display()
                    );
                    Vec::new()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                tracing::warn!(
                    target: "podimo::checks",
                    "reading {} failed, starting with no shows: {err}",
                    path.display()
                );
                Vec::new()
            }
        };
        Self {
            shows: Arc::new(Mutex::new(shows)),
            path: Arc::new(path),
            run_all: Arc::new(Mutex::new(())),
        }
    }

    pub async fn list(&self) -> Vec<CheckedShow> {
        self.shows.lock().await.clone()
    }

    pub async fn get(&self, podcast_id: &str) -> Option<CheckedShow> {
        let mut shows = self.shows.lock().await;
        find(&mut shows, podcast_id).cloned()
    }

    /// Adds `podcast_id`. `Ok(false)` when it's on the list already.
    pub async fn add(&self, podcast_id: &str) -> Result<bool, AddError> {
        let mut shows = self.shows.lock().await;
        if find(&mut shows, podcast_id).is_some() {
            return Ok(false);
        }
        if shows.len() >= MAX_CHECKED_SHOWS {
            return Err(AddError::TooMany);
        }
        shows.push(CheckedShow {
            podcast_id: podcast_id.to_string(),
            title: None,
            added_at: now_secs(),
            last: None,
            last_ok_at: None,
            consecutive_failures: 0,
            running: false,
        });
        if let Err(err) = save(&self.path, &shows).await {
            shows.pop();
            return Err(AddError::Save(err));
        }
        Ok(true)
    }

    /// Removes `podcast_id`. `Ok(false)` when it wasn't on the list.
    pub async fn remove(&self, podcast_id: &str) -> std::io::Result<bool> {
        let mut shows = self.shows.lock().await;
        let Some(index) = shows
            .iter()
            .position(|s| s.podcast_id.eq_ignore_ascii_case(podcast_id))
        else {
            return Ok(false);
        };
        let removed = shows.remove(index);
        if let Err(err) = save(&self.path, &shows).await {
            shows.insert(index, removed);
            return Err(err);
        }
        Ok(true)
    }

    /// Not stored: after a restart nothing is running.
    pub async fn set_running(&self, podcast_id: &str, running: bool) {
        if let Some(show) = find(&mut self.shows.lock().await, podcast_id) {
            show.running = running;
        }
    }

    /// Marks `podcast_id` as running and returns true, unless it is running
    /// already or was checked less than [`CHECK_COOLDOWN`] before `now`. One
    /// lock for both, so two clicks in a row start one check.
    async fn try_start(&self, podcast_id: &str, now: u64) -> bool {
        let mut shows = self.shows.lock().await;
        let Some(show) = find(&mut shows, podcast_id) else {
            return false;
        };
        let cooling_down = show.last.as_ref().is_some_and(|last| {
            last.checked_at <= now && now - last.checked_at < CHECK_COOLDOWN.as_secs()
        });
        if show.running || cooling_down {
            return false;
        }
        show.running = true;
        true
    }

    /// Stores `result` as the last one of `podcast_id` (and `title`, when the
    /// listing gave one), keeps count of failures in a row, and logs a
    /// failure or a recovery. Does nothing for a show removed meanwhile.
    pub async fn record(&self, podcast_id: &str, mut result: CheckResult, title: Option<String>) {
        for step in &mut result.steps {
            step.detail = clean_detail(&step.detail);
        }
        let mut shows = self.shows.lock().await;
        let Some(show) = find(&mut shows, podcast_id) else {
            return;
        };
        let was_failing = show.last.as_ref().is_some_and(|last| !last.ok);
        if let Some(title) = title {
            show.title = Some(title);
        }
        if result.ok {
            show.last_ok_at = Some(result.checked_at);
            show.consecutive_failures = 0;
            if was_failing {
                tracing::info!(target: "podimo::checks", "check recovered for {podcast_id}");
            } else {
                tracing::debug!(target: "podimo::checks", "check ok for {podcast_id}");
            }
        } else {
            show.consecutive_failures = show.consecutive_failures.saturating_add(1);
            let (step, detail) = result
                .steps
                .iter()
                .find(|s| !s.ok)
                .map_or(("?", "no step failed"), |s| {
                    (s.name.as_str(), s.detail.as_str())
                });
            tracing::warn!(
                target: "podimo::checks",
                "check failed for {podcast_id}: {step}: {detail}"
            );
        }
        show.last = Some(result);
        if let Err(err) = save(&self.path, &shows).await {
            tracing::warn!(
                target: "podimo::checks",
                "saving {} failed: {err}",
                self.path.display()
            );
        }
    }
}

fn find<'a>(shows: &'a mut [CheckedShow], podcast_id: &str) -> Option<&'a mut CheckedShow> {
    shows
        .iter_mut()
        .find(|s| s.podcast_id.eq_ignore_ascii_case(podcast_id))
}

/// Writes `shows` to a temp file next to `path`, then renames it over
/// `path`, so a crash never leaves half a list (as `cache::write_entry`).
async fn save(path: &Path, shows: &[CheckedShow]) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).await?;
    }
    let bytes = serde_json::to_vec_pretty(&StoredFileRef { shows })?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!("{file_name}.{}.tmp", random_hex_id(8)));
    let result = async {
        fs::write(&tmp, &bytes).await?;
        fs::rename(&tmp, path).await
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&tmp).await;
    }
    result
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Anything with an `@` in it: an email address, or a proxy URL with
/// `user:password@`.
static AT_TOKEN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\S*@\S*").expect("static regex"));
/// A query string: a `?` with something after it, up to a space, bracket or
/// quote. Signed URLs carry their signature there, proxy URLs their key.
static QUERY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"\?[^\s)\]}>"']+"#).expect("static regex"));

/// `detail` fit for an unauthenticated page and a file: no query strings, no
/// email addresses, one line of at most 200 characters.
pub(crate) fn clean_detail(detail: &str) -> String {
    let one_line = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let no_addresses = AT_TOKEN_RE.replace_all(&one_line, "[hidden]");
    let cleaned = QUERY_RE.replace_all(&no_addresses, "");
    if cleaned.chars().count() <= MAX_DETAIL_CHARS {
        return cleaned.into_owned();
    }
    let mut cut: String = cleaned.chars().take(MAX_DETAIL_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// The steps of one check, as they finish.
struct Run {
    steps: Vec<StepResult>,
    current: &'static str,
    started: Instant,
    title: Option<String>,
}

impl Run {
    fn start(&mut self, name: &'static str) {
        self.current = name;
        self.started = Instant::now();
    }

    fn pass(&mut self, detail: &str) {
        self.finish(true, detail);
    }

    /// Records the running step as failed; returns false for the caller to
    /// return, since a check stops at its first failure.
    fn fail(&mut self, detail: &str) -> bool {
        self.finish(false, detail);
        false
    }

    fn finish(&mut self, ok: bool, detail: &str) {
        self.steps.push(StepResult {
            name: self.current.to_string(),
            ok,
            detail: clean_detail(detail),
            elapsed_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
    }
}

/// Checks `podcast_id` against Podimo: `login`, `listing`, `feed`, `audio`,
/// stopping at the first step that fails, all within [`CHECK_TIMEOUT`].
/// Returns the result and the show's title, when the listing gave one.
pub async fn run_check(state: &AppState, podcast_id: &str) -> (CheckResult, Option<String>) {
    let checked_at = now_secs();
    let mut run = Run {
        steps: Vec::new(),
        current: "login",
        started: Instant::now(),
        title: None,
    };
    let ok = match tokio::time::timeout(CHECK_TIMEOUT, run_steps(state, podcast_id, &mut run)).await
    {
        Ok(ok) => ok,
        Err(_) => run.fail("timed out"),
    };
    let result = CheckResult {
        checked_at,
        ok,
        steps: run.steps,
    };
    (result, run.title)
}

/// True when every step passed.
async fn run_steps(state: &AppState, podcast_id: &str, run: &mut Run) -> bool {
    run.start("login");
    let mut auth = match local_client(state).await {
        Ok(auth) => {
            run.pass(if auth.token_from_cache {
                "token from cache"
            } else {
                "new login"
            });
            auth
        }
        Err(err) => return run.fail(&err),
    };

    run.start("listing");
    let fetch = |client: &crate::podimo::PodimoClient| {
        let client = client.clone();
        async move {
            client
                .fetch_podcasts(
                    &state.scraper,
                    &state.config,
                    podcast_id,
                    Some(CHECK_EPISODES),
                )
                .await
        }
    };
    let mut listing = fetch(&auth.client).await;
    if let Err(err) = &listing {
        // A cached token Podimo no longer takes: log in again, retry once,
        // as `/feed` does. That's Podimo working, not a failure.
        if auth.relogin_after(state, err).await {
            listing = fetch(&auth.client).await;
        }
    }
    let payload = match listing {
        Ok(payload) => payload,
        Err(err) => return run.fail(&err.to_string()),
    };
    let episodes: &[Value] = payload
        .get("episodes")
        .and_then(|e| e.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let episodes = &episodes[..episodes.len().min(CHECK_EPISODES)];
    let Some(newest) = episodes.first() else {
        return run.fail("no episodes");
    };
    run.title = payload
        .pointer("/podcast/title")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .map(String::from);
    run.pass(&format!(
        "{}, newest: {} ({})",
        plural(episodes.len(), "episode"),
        newest
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("untitled"),
        episode_date(newest)
    ));

    run.start("feed");
    match render_feed(state, podcast_id, &payload, episodes).await {
        Ok(items) => run.pass(&plural(items, "item")),
        Err(err) => return run.fail(&err),
    }

    run.start("audio");
    let Some(url) = extract_audio_url(newest).0 else {
        return run.fail("the newest episode has no audio URL");
    };
    match probe_audio(state, &url).await {
        Ok(detail) => run.pass(&detail),
        Err(err) => return run.fail(&err),
    }
    true
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// The publication date of `episode` as `2024-01-31`, or `no date`.
fn episode_date(episode: &Value) -> String {
    ["publishDatetime", "datetime"]
        .iter()
        .find_map(|field| episode.get(*field).and_then(|v| v.as_str()))
        .map(|raw| match chrono::DateTime::parse_from_rfc3339(raw) {
            Ok(dt) => dt.format("%Y-%m-%d").to_string(),
            Err(_) => raw.chars().take(10).collect(),
        })
        .unwrap_or_else(|| "no date".to_string())
}

/// Renders `payload` as `/feed` does and parses the result back. Returns the
/// number of items.
async fn render_feed(
    state: &AppState,
    podcast_id: &str,
    payload: &Value,
    episodes: &[Value],
) -> Result<usize, String> {
    // A cache of its own, holding an unknown size for every episode that
    // isn't HLS: rendering then sends no HEAD and leaves the shared `head`
    // cache alone. The audio step probes the newest episode itself.
    let head: TtlCache<HeadInfo> =
        TtlCache::new("checks_head", None, Duration::from_secs(60)).await;
    for episode in episodes {
        if let Some(url) = extract_audio_url(episode).0 {
            if !hls::is_hls_url(&url) {
                let id = episode.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                head.insert(id.to_string(), unknown_head_info(&url)).await;
            }
        }
    }
    // Not `state.sources` either: a check changes nothing `/stream` sees.
    let sources = SourceIndex::new();
    let config = &state.config;
    let base_url = format!("{}://{}", config.protocol, config.hostname);
    let stream_links = StreamLinks {
        base_url: &base_url,
        format: config.stream_format,
        sources: &sources,
    };
    let xml = podcasts_to_rss(
        payload,
        podcast_id,
        &config.podimo_locale,
        config.public_feeds,
        Some(CHECK_EPISODES),
        stream_links,
        &state.scraper,
        &head,
    )
    .await
    .map_err(|err| format!("rendering failed: {err}"))?;
    let channel = ::rss::Channel::read_from(xml.as_bytes())
        .map_err(|err| format!("the feed doesn't parse: {err}"))?;
    let Some(newest) = channel.items().first() else {
        return Err("the feed has no items".to_string());
    };
    if newest.enclosure().is_none() {
        return Err("the newest item has no enclosure".to_string());
    }
    Ok(channel.items().len())
}

/// Whether the audio at `url` is there: for HLS the playlists and the first
/// segment, else one HEAD request. Neither touches a cache.
async fn probe_audio(state: &AppState, url: &str) -> Result<String, String> {
    if hls::is_hls_url(url) {
        let src = hls::validate_source(url).map_err(|err| err.to_string())?;
        let (segments, _) = hls::probe(&state.scraper, &src)
            .await
            .map_err(|err| err.to_string())?;
        return Ok(format!("HLS, {}", plural(segments, "segment")));
    }
    let mut request = state.scraper.head(url).timeout(HEAD_TIMEOUT);
    for (name, value) in generate_headers(None, &state.config.podimo_locale) {
        request = request.header(name, value);
    }
    let response = request
        .send()
        .await
        // The URL is signed: leave it out.
        .map_err(|err| format!("HEAD failed: {}", err.without_url()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HEAD {status}"));
    }
    let size = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0);
    Ok(match size {
        Some(bytes) => format!(
            "HEAD {}, {:.1} MB",
            status.as_u16(),
            bytes as f64 / 1_000_000.0
        ),
        None => format!("HEAD {}, size unknown", status.as_u16()),
    })
}

/// Clears `running` when a check ends any other way than through
/// [`run_one`]'s own call, a panic in it included, so the page doesn't show
/// "Checking…" until the next restart.
struct RunningGuard {
    checks: Checks,
    podcast_id: String,
    armed: bool,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if self.armed {
            let checks = self.checks.clone();
            let podcast_id = std::mem::take(&mut self.podcast_id);
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move { checks.set_running(&podcast_id, false).await });
            }
        }
    }
}

/// Checks `podcast_id` and records the result, unless it is running already
/// or was checked less than [`CHECK_COOLDOWN`] ago. Returns whether it ran.
pub async fn run_one(state: &AppState, podcast_id: &str) -> bool {
    let Some(checks) = &state.checks else {
        return false;
    };
    if !checks.try_start(podcast_id, now_secs()).await {
        tracing::debug!(
            target: "podimo::checks",
            "not checking {podcast_id}: running or checked less than {CHECK_COOLDOWN:?} ago"
        );
        return false;
    }
    let mut guard = RunningGuard {
        checks: checks.clone(),
        podcast_id: podcast_id.to_string(),
        armed: true,
    };
    let (result, title) = run_check(state, podcast_id).await;
    checks.record(podcast_id, result, title).await;
    checks.set_running(podcast_id, false).await;
    guard.armed = false;
    true
}

/// [`run_one`] for every show, one after the other. Returns at once when
/// another `run_all` is still going.
pub async fn run_all(state: &AppState) {
    let Some(checks) = &state.checks else {
        return;
    };
    let Ok(_only_one) = Arc::clone(&checks.run_all).try_lock_owned() else {
        tracing::debug!(target: "podimo::checks", "a run of all checks is still going");
        return;
    };
    let mut ran = false;
    for show in checks.list().await {
        if ran {
            tokio::time::sleep(PAUSE_BETWEEN_SHOWS).await;
        }
        ran = run_one(state, &show.podcast_id).await;
    }
}

/// The schedule: [`run_all`] a minute after startup, then every `interval`.
pub(crate) async fn schedule(state: AppState, interval: Duration) {
    tokio::time::sleep(FIRST_RUN_DELAY).await;
    loop {
        run_all(&state).await;
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_drops_query_strings() {
        let detail = clean_detail(
            "fetch failed: https://cdn.podimo.com/ep.m3u8?Signature=secret&Expires=1 (cdn.podimo.com/seg.ts?sig=secret2) at api.scraperapi.com?api_key=KEY",
        );
        assert!(!detail.contains("secret"), "{detail}");
        assert!(!detail.contains("KEY"), "{detail}");
        assert!(
            detail.contains("https://cdn.podimo.com/ep.m3u8"),
            "{detail}"
        );
        assert!(detail.contains("(cdn.podimo.com/seg.ts)"), "{detail}");
        // A question mark that isn't a query string stays.
        assert_eq!(clean_detail("gone? yes"), "gone? yes");

        let detail =
            clean_detail("login failed for me@example.com via http://u:pw@proxy.example:8080");
        assert!(!detail.contains("me@example.com"), "{detail}");
        assert!(!detail.contains("pw"), "{detail}");
        assert!(!detail.contains('\n'));
        assert_eq!(clean_detail("two\nlines"), "two lines");
    }

    #[test]
    fn detail_is_cut_to_200_chars() {
        let long = "é".repeat(500);
        let detail = clean_detail(&long);
        assert_eq!(detail.chars().count(), 200);
        assert!(detail.ends_with('…'));
        let exact = "a".repeat(200);
        assert_eq!(clean_detail(&exact), exact);
    }

    fn result(checked_at: u64, ok: bool) -> CheckResult {
        CheckResult {
            checked_at,
            ok,
            steps: vec![StepResult {
                name: "login".into(),
                ok,
                detail: "x".into(),
                elapsed_ms: 1,
            }],
        }
    }

    #[tokio::test]
    async fn record_counts_consecutive_failures_and_resets_on_ok() {
        let dir = tempfile::tempdir().unwrap();
        let checks = Checks::load(dir.path().join("checks.json")).await;
        let id = "de9b2081-9fc5-489f-b9d3-d744ed9cab20";
        assert!(checks.add(id).await.unwrap());

        checks.record(id, result(10, false), None).await;
        checks.record(id, result(20, false), None).await;
        let show = checks.get(id).await.unwrap();
        assert_eq!(show.consecutive_failures, 2);
        assert_eq!(show.last_ok_at, None);

        checks
            .record(id, result(30, true), Some("A Show".into()))
            .await;
        let show = checks.get(id).await.unwrap();
        assert_eq!(show.consecutive_failures, 0);
        assert_eq!(show.last_ok_at, Some(30));
        assert_eq!(show.title.as_deref(), Some("A Show"));

        checks.record(id, result(40, false), None).await;
        let show = checks.get(id).await.unwrap();
        assert_eq!(show.consecutive_failures, 1);
        assert_eq!(show.last_ok_at, Some(30));
        // A failure keeps the title the last good listing gave.
        assert_eq!(show.title.as_deref(), Some("A Show"));
    }

    #[tokio::test]
    async fn cooldown_and_running_block_a_start() {
        let dir = tempfile::tempdir().unwrap();
        let checks = Checks::load(dir.path().join("checks.json")).await;
        let id = "de9b2081-9fc5-489f-b9d3-d744ed9cab20";
        checks.add(id).await.unwrap();
        assert!(checks.try_start(id, 1000).await);
        assert!(!checks.try_start(id, 1000).await, "running");
        checks.record(id, result(1000, true), None).await;
        checks.set_running(id, false).await;
        assert!(!checks.try_start(id, 1059).await, "cooling down");
        assert!(checks.try_start(id, 1060).await);
        assert!(!checks.try_start("ffff", 5000).await, "not on the list");
    }
}
