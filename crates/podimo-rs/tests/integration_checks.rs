//! HTTP-level tests for `/checks`. Checks are single-user, so the tests boot
//! with `LOCAL_CREDENTIALS=true` + `ENABLE_CHECKS=true` and a wiremock
//! stand-in for Podimo. `/stream` only takes https sources on Podimo's own
//! hosts, so the episodes here have a plain media URL on the mock server;
//! the HLS branch of the audio step has unit tests in `podimo::hls`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use podimo_rs::checks::{CheckResult, StepResult, MAX_CHECKED_SHOWS};
use podimo_rs::{app, config::Config, AppState};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PODCAST_ID: &str = "de9b2081-9fc5-489f-b9d3-d744ed9cab20";
const OTHER_ID: &str = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";

fn make_config(graphql_url: String) -> Config {
    let cache_dir = tempfile::tempdir().expect("tempdir");
    let path = cache_dir.path().to_string_lossy().to_string();
    std::mem::forget(cache_dir);
    Config {
        hostname: "localhost:12104".into(),
        bind_host: "127.0.0.1:12104".into(),
        protocol: "http".into(),
        http_proxy: None,
        zenrows_api: None,
        scraper_api: None,
        checks_file: format!("{path}/checks.json"),
        cache_dir: path,
        block_list_file: "/dev/null".into(),
        debug: false,
        local_credentials: true,
        podimo_email: Some("a@b.com".into()),
        podimo_password: Some("pw".into()),
        podimo_region: "nl".into(),
        podimo_locale: "nl-NL".into(),
        store_tokens_on_disk: false,
        token_cache_time: 60,
        podcast_cache_time: 60,
        head_cache_time: 60,
        audiobook_audio_cache_time: 60,
        enable_library: false,
        library_dir: "./library".into(),
        enable_checks: true,
        check_interval: 0,
        public_feeds: false,
        graphql_url,
        stream_format: podimo_rs::podimo::hls::StreamFormat::M4a,
        stream_links_from_request: true,
    }
}

async fn boot_with_config(config: Config) -> (SocketAddr, tokio::task::JoinHandle<()>, AppState) {
    let state = AppState::new(config).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app(state.clone()).await.unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (addr, handle, state)
}

/// Doesn't follow redirects, so a successful POST shows as its 303.
fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

#[derive(Clone, Default)]
struct Counters {
    logins: Arc<AtomicUsize>,
    listings: Arc<AtomicUsize>,
}

/// One mock for `POST /graphql`, dispatching on the operation name. Logins
/// succeed; the `n`th listing call (from 0) gets `listing(n)`.
async fn install_graphql_mock<F>(server: &MockServer, listing: F) -> Counters
where
    F: Fn(usize) -> ResponseTemplate + Send + Sync + 'static,
{
    let counters = Counters::default();
    let c = counters.clone();
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let query = body.get("query").and_then(|q| q.as_str()).unwrap_or("");
            if query.contains("ChannelEpisodesQuery") {
                return listing(c.listings.fetch_add(1, Ordering::SeqCst));
            }
            if query.contains("AuthorizationAuthorize") {
                c.logins.fetch_add(1, Ordering::SeqCst);
            }
            login_response(query)
        })
        .mount(server)
        .await;
    counters
}

fn login_response(query: &str) -> ResponseTemplate {
    if query.contains("AuthorizationPreregisterUser") {
        ResponseTemplate::new(200).set_body_json(json!({
            "data": { "tokenWithPreregisterUser": { "token": "preauth-token" } }
        }))
    } else if query.contains("OnboardingQuery") {
        ResponseTemplate::new(200).set_body_json(json!({
            "data": { "userOnboardingFlow": { "id": "onboarding-id" } }
        }))
    } else if query.contains("AuthorizationAuthorize") {
        ResponseTemplate::new(200).set_body_json(json!({
            "data": { "tokenWithCredentials": { "token": "user-token" } }
        }))
    } else {
        ResponseTemplate::new(500).set_body_string("unexpected graphql query")
    }
}

fn listing_payload(media_url: &str) -> Value {
    json!({
        "data": {
            "podcast": {
                "title": "Test Show",
                "description": "Hello world",
                "webAddress": null,
                "authorName": "Author",
                "language": "nl",
                "images": { "coverImageUrl": "https://example.com/cover.jpg" }
            },
            "episodes": [
                {
                    "id": "ep1",
                    "title": "Episode 1",
                    "description": "First episode",
                    "publishDatetime": "2024-01-01T12:00:00Z",
                    "datetime": "2024-01-01T12:00:00Z",
                    "imageUrl": "https://example.com/ep1.jpg",
                    "audio": { "url": media_url, "duration": 1234 },
                    "streamMedia": null,
                    "artist": "Author",
                    "podcastName": "Test Show"
                }
            ]
        }
    })
}

async fn mount_head(server: &MockServer, status: u16) {
    Mock::given(method("HEAD"))
        .and(path("/ep1.mp3"))
        .respond_with(ResponseTemplate::new(status).insert_header("content-type", "audio/mpeg"))
        .mount(server)
        .await;
}

/// A mock Podimo where everything works, and the app booted against it.
async fn boot_healthy() -> (
    MockServer,
    Counters,
    SocketAddr,
    tokio::task::JoinHandle<()>,
    AppState,
) {
    let server = MockServer::start().await;
    let payload = listing_payload(&format!("{}/ep1.mp3", server.uri()));
    let counters = install_graphql_mock(&server, move |_| {
        ResponseTemplate::new(200).set_body_json(payload.clone())
    })
    .await;
    mount_head(&server, 200).await;
    let (addr, handle, state) =
        boot_with_config(make_config(format!("{}/graphql", server.uri()))).await;
    (server, counters, addr, handle, state)
}

async fn post(addr: SocketAddr, route: &str, form: &[(&str, &str)]) -> reqwest::Response {
    http_client()
        .post(format!("http://{addr}{route}"))
        .form(form)
        .send()
        .await
        .unwrap()
}

async fn get(addr: SocketAddr, route: &str) -> reqwest::Response {
    http_client()
        .get(format!("http://{addr}{route}"))
        .send()
        .await
        .unwrap()
}

fn assert_redirects_to_checks(resp: &reqwest::Response) {
    assert_eq!(resp.status(), 303);
    assert_eq!(resp.headers().get("location").unwrap(), "/checks");
}

async fn listed_ids(state: &AppState) -> Vec<String> {
    state
        .checks
        .as_ref()
        .unwrap()
        .list()
        .await
        .into_iter()
        .map(|s| s.podcast_id)
        .collect()
}

/// Polls `GET /checks.json` every 50 ms, for 10 s at most, until the show
/// has a result and is no longer running; returns that show.
async fn wait_for_result(addr: SocketAddr, state: &AppState, id: &str) -> Value {
    let checks = state.checks.as_ref().unwrap();
    for _ in 0..200 {
        let running = checks.get(id).await.is_some_and(|s| s.running);
        let body: Value = get(addr, "/checks.json").await.json().await.unwrap();
        let show = body["shows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["podcast_id"] == id)
            .cloned();
        if let Some(show) = show {
            if !show["last"].is_null() && !running {
                return show;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no check result for {id} within 10 s");
}

fn step_names(show: &Value) -> Vec<String> {
    show["last"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect()
}

fn step_ok(show: &Value) -> Vec<bool> {
    show["last"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["ok"].as_bool().unwrap())
        .collect()
}

fn token_key(email: &str, password: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(email.as_bytes());
    hasher.update(b"~");
    hasher.update(password.as_bytes());
    hex::encode(hasher.finalize())
}

fn seeded_result(ok: bool) -> CheckResult {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    CheckResult {
        checked_at: now,
        ok,
        steps: vec![StepResult {
            name: "login".into(),
            ok,
            detail: if ok { "new login" } else { "Login failed" }.into(),
            elapsed_ms: 12,
        }],
    }
}

#[tokio::test]
async fn checks_disabled_returns_404() {
    let mut config = make_config("https://example.invalid/graphql".into());
    config.enable_checks = false;
    let (addr, handle, state) = boot_with_config(config).await;
    assert!(state.checks.is_none());
    assert_eq!(get(addr, "/checks").await.status(), 404);
    assert_eq!(get(addr, "/checks.json").await.status(), 404);
    assert_eq!(
        post(addr, "/checks/add", &[("podcast", PODCAST_ID)])
            .await
            .status(),
        404
    );
    assert_eq!(post(addr, "/checks/run", &[]).await.status(), 404);
    handle.abort();
}

#[tokio::test]
async fn checks_need_local_credentials() {
    let mut config = make_config("https://example.invalid/graphql".into());
    config.local_credentials = false;
    config.podimo_email = None;
    config.podimo_password = None;
    let (addr, handle, state) = boot_with_config(config).await;
    assert!(state.checks.is_none());
    assert_eq!(get(addr, "/checks").await.status(), 404);
    assert_eq!(get(addr, "/checks.json").await.status(), 404);
    handle.abort();
}

#[tokio::test]
async fn add_accepts_uuid_and_show_url() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    let resp = post(addr, "/checks/add", &[("podcast", PODCAST_ID)]).await;
    assert_redirects_to_checks(&resp);
    let url = format!("https://open.podimo.com/podcast/{OTHER_ID}");
    let resp = post(addr, "/checks/add", &[("podcast", &url)]).await;
    assert_redirects_to_checks(&resp);
    assert_eq!(listed_ids(&state).await, [PODCAST_ID, OTHER_ID]);

    let body = get(addr, "/checks").await.text().await.unwrap();
    assert!(body.contains(&format!("/checks/{OTHER_ID}/run")), "{body}");
    handle.abort();
}

#[tokio::test]
async fn add_rejects_garbage() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    for garbage in ["not a show", "", "https://open.podimo.com/podcast/"] {
        let resp = post(addr, "/checks/add", &[("podcast", garbage)]).await;
        assert_eq!(resp.status(), 200, "{garbage}");
        let body = resp.text().await.unwrap();
        assert!(body.contains("find a show ID in that"), "{garbage}: {body}");
    }
    assert!(listed_ids(&state).await.is_empty());
    handle.abort();
}

#[tokio::test]
async fn add_rejects_audiobook_url() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    let url = format!("https://open.podimo.com/audiobook/{PODCAST_ID}");
    let resp = post(addr, "/checks/add", &[("podcast", &url)]).await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("audiobook URL"), "{body}");
    assert!(listed_ids(&state).await.is_empty());
    handle.abort();
}

#[tokio::test]
async fn add_same_show_twice_keeps_one() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    let url = format!("https://open.podimo.com/podcast/{PODCAST_ID}");
    for input in [PODCAST_ID, url.as_str(), &PODCAST_ID.to_uppercase()] {
        let resp = post(addr, "/checks/add", &[("podcast", input)]).await;
        assert_redirects_to_checks(&resp);
    }
    assert_eq!(listed_ids(&state).await, [PODCAST_ID]);
    handle.abort();
}

#[tokio::test]
async fn add_refuses_a_21st_show() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    let checks = state.checks.as_ref().unwrap();
    for n in 0..MAX_CHECKED_SHOWS {
        let id = format!("00000000-0000-4000-8000-{n:012}");
        assert!(checks.add(&id).await.unwrap());
    }
    let resp = post(addr, "/checks/add", &[("podcast", PODCAST_ID)]).await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("At most 20 shows"), "{body}");
    let ids = listed_ids(&state).await;
    assert_eq!(ids.len(), 20);
    assert!(!ids.iter().any(|id| id == PODCAST_ID));
    handle.abort();
}

#[tokio::test]
async fn run_marks_show_ok() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    state
        .checks
        .as_ref()
        .unwrap()
        .add(PODCAST_ID)
        .await
        .unwrap();

    let resp = post(addr, &format!("/checks/{PODCAST_ID}/run"), &[]).await;
    assert_redirects_to_checks(&resp);
    let show = wait_for_result(addr, &state, PODCAST_ID).await;

    assert_eq!(show["last"]["ok"], true, "{show}");
    assert_eq!(step_names(&show), ["login", "listing", "feed", "audio"]);
    assert_eq!(step_ok(&show), [true, true, true, true]);
    assert_eq!(show["title"], "Test Show");
    assert_eq!(show["consecutive_failures"], 0);
    assert!(show["last_ok_at"].is_u64());
    let details: Vec<&str> = show["last"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["detail"].as_str().unwrap())
        .collect();
    assert_eq!(details[0], "new login");
    assert_eq!(details[1], "1 episode, newest: Episode 1 (2024-01-01)");
    assert_eq!(details[2], "1 item");
    assert!(details[3].starts_with("HEAD 200"), "{}", details[3]);

    let resp = get(addr, "/checks.json").await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ok");

    let page = get(addr, "/checks").await.text().await.unwrap();
    assert!(page.contains("Test Show"), "{page}");
    assert!(page.contains(">OK<"), "{page}");
    assert!(!page.contains("http-equiv=\"refresh\""), "{page}");
    handle.abort();
}

#[tokio::test]
async fn run_bypasses_the_podcast_cache() {
    let (server, _counters, addr, handle, state) = boot_healthy().await;
    // Cache the listing (and the token) through the feed.
    let resp = get(addr, &format!("/feed/{PODCAST_ID}.xml")).await;
    assert_eq!(resp.status(), 200);

    // From now on Podimo fails every listing: a GraphQL call is tried 3
    // times. The login answers are kept in case the token isn't reused.
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("ChannelEpisodesQuery"))
        .respond_with(ResponseTemplate::new(500))
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            login_response(body.get("query").and_then(|q| q.as_str()).unwrap_or(""))
        })
        .mount(&server)
        .await;

    state
        .checks
        .as_ref()
        .unwrap()
        .add(PODCAST_ID)
        .await
        .unwrap();
    post(addr, &format!("/checks/{PODCAST_ID}/run"), &[]).await;
    let show = wait_for_result(addr, &state, PODCAST_ID).await;
    assert_eq!(show["last"]["ok"], false, "{show}");
    assert_eq!(step_names(&show), ["login", "listing"]);
    assert_eq!(step_ok(&show), [true, false]);

    // The feed still answers from the cache the check didn't touch.
    let resp = get(addr, &format!("/feed/{PODCAST_ID}.xml")).await;
    assert_eq!(resp.status(), 200);
    assert!(resp.text().await.unwrap().contains("Episode 1"));
    server.verify().await;
    handle.abort();
}

#[tokio::test]
async fn run_fails_at_listing_on_empty_episode_list() {
    let server = MockServer::start().await;
    let mut payload = listing_payload("https://example.invalid/ep1.mp3");
    payload["data"]["episodes"] = json!([]);
    install_graphql_mock(&server, move |_| {
        ResponseTemplate::new(200).set_body_json(payload.clone())
    })
    .await;
    let (addr, handle, state) =
        boot_with_config(make_config(format!("{}/graphql", server.uri()))).await;
    state
        .checks
        .as_ref()
        .unwrap()
        .add(PODCAST_ID)
        .await
        .unwrap();

    post(addr, &format!("/checks/{PODCAST_ID}/run"), &[]).await;
    let show = wait_for_result(addr, &state, PODCAST_ID).await;
    assert_eq!(show["last"]["ok"], false);
    assert_eq!(step_names(&show), ["login", "listing"]);
    assert_eq!(step_ok(&show), [true, false]);
    assert_eq!(show["last"]["steps"][1]["detail"], "no episodes");
    assert_eq!(show["consecutive_failures"], 1);
    handle.abort();
}

#[tokio::test]
async fn run_fails_at_audio_when_enclosure_is_404() {
    let server = MockServer::start().await;
    let payload = listing_payload(&format!("{}/ep1.mp3", server.uri()));
    install_graphql_mock(&server, move |_| {
        ResponseTemplate::new(200).set_body_json(payload.clone())
    })
    .await;
    mount_head(&server, 404).await;
    let (addr, handle, state) =
        boot_with_config(make_config(format!("{}/graphql", server.uri()))).await;
    state
        .checks
        .as_ref()
        .unwrap()
        .add(PODCAST_ID)
        .await
        .unwrap();

    post(addr, &format!("/checks/{PODCAST_ID}/run"), &[]).await;
    let show = wait_for_result(addr, &state, PODCAST_ID).await;
    assert_eq!(show["last"]["ok"], false);
    assert_eq!(step_names(&show), ["login", "listing", "feed", "audio"]);
    assert_eq!(step_ok(&show), [true, true, true, false]);
    assert_eq!(show["last"]["steps"][3]["detail"], "HEAD 404 Not Found");

    let resp = get(addr, "/checks").await;
    let page = resp.text().await.unwrap();
    assert!(page.contains("audio: HEAD 404 Not Found"), "{page}");
    // The feed step rendered without probing: only the audio step sent a HEAD.
    let heads = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "HEAD")
        .count();
    assert_eq!(heads, 1);
    assert!(state.caches.head.get("ep1").await.is_none());
    handle.abort();
}

#[tokio::test]
async fn run_logs_in_again_when_the_token_is_rejected() {
    let server = MockServer::start().await;
    let payload = listing_payload(&format!("{}/ep1.mp3", server.uri()));
    let counters = install_graphql_mock(&server, move |n| {
        if n == 0 {
            ResponseTemplate::new(401)
        } else {
            ResponseTemplate::new(200).set_body_json(payload.clone())
        }
    })
    .await;
    mount_head(&server, 200).await;
    let (addr, handle, state) =
        boot_with_config(make_config(format!("{}/graphql", server.uri()))).await;
    state
        .caches
        .tokens
        .insert(token_key("a@b.com", "pw"), "revoked-token".into())
        .await;
    state
        .checks
        .as_ref()
        .unwrap()
        .add(PODCAST_ID)
        .await
        .unwrap();

    post(addr, &format!("/checks/{PODCAST_ID}/run"), &[]).await;
    let show = wait_for_result(addr, &state, PODCAST_ID).await;
    assert_eq!(show["last"]["ok"], true, "{show}");
    assert_eq!(show["last"]["steps"][0]["detail"], "token from cache");
    assert_eq!(counters.logins.load(Ordering::SeqCst), 1);
    assert_eq!(counters.listings.load(Ordering::SeqCst), 2);
    assert_eq!(
        state
            .caches
            .tokens
            .get(&token_key("a@b.com", "pw"))
            .await
            .as_deref(),
        Some("user-token")
    );
    handle.abort();
}

#[tokio::test]
async fn second_run_within_cooldown_is_skipped() {
    let (_server, counters, addr, handle, state) = boot_healthy().await;
    state
        .checks
        .as_ref()
        .unwrap()
        .add(PODCAST_ID)
        .await
        .unwrap();

    let route = format!("/checks/{PODCAST_ID}/run");
    assert_redirects_to_checks(&post(addr, &route, &[]).await);
    assert_redirects_to_checks(&post(addr, &route, &[]).await);
    wait_for_result(addr, &state, PODCAST_ID).await;
    // And once more after the first one finished.
    assert_redirects_to_checks(&post(addr, &route, &[]).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(counters.listings.load(Ordering::SeqCst), 1);
    handle.abort();
}

#[tokio::test]
async fn failure_detail_has_no_query_string() {
    let server = MockServer::start().await;
    let payload = listing_payload(&format!(
        "{}/ep1.mp3?Signature=secret&Expires=1",
        server.uri()
    ));
    install_graphql_mock(&server, move |_| {
        ResponseTemplate::new(200).set_body_json(payload.clone())
    })
    .await;
    mount_head(&server, 403).await;
    let config = make_config(format!("{}/graphql", server.uri()));
    let checks_file = config.checks_file.clone();
    let (addr, handle, state) = boot_with_config(config).await;
    state
        .checks
        .as_ref()
        .unwrap()
        .add(PODCAST_ID)
        .await
        .unwrap();

    post(addr, &format!("/checks/{PODCAST_ID}/run"), &[]).await;
    let show = wait_for_result(addr, &state, PODCAST_ID).await;
    assert_eq!(show["last"]["ok"], false);
    assert_eq!(step_names(&show).last().unwrap(), "audio");

    let page = get(addr, "/checks").await.text().await.unwrap();
    let json = get(addr, "/checks.json").await.text().await.unwrap();
    let file = std::fs::read_to_string(&checks_file).unwrap();
    for (what, text) in [("page", &page), ("json", &json), ("file", &file)] {
        assert!(!text.contains("secret"), "{what}: {text}");
        assert!(!text.contains("a@b.com"), "{what}: {text}");
    }
    handle.abort();
}

#[tokio::test]
async fn checks_json_is_503_when_a_show_fails() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    let checks = state.checks.as_ref().unwrap();
    checks.add(PODCAST_ID).await.unwrap();
    checks.add(OTHER_ID).await.unwrap();
    checks.record(PODCAST_ID, seeded_result(true), None).await;
    checks.record(OTHER_ID, seeded_result(false), None).await;

    let resp = get(addr, "/checks.json").await;
    assert_eq!(resp.status(), 503);
    assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "failing");
    assert_eq!(body["shows"].as_array().unwrap().len(), 2);

    let page = get(addr, "/checks").await.text().await.unwrap();
    assert!(page.contains("login: Login failed"), "{page}");
    handle.abort();
}

#[tokio::test]
async fn checks_json_is_200_when_all_ok() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    let checks = state.checks.as_ref().unwrap();

    // Nothing on the list, then nothing checked yet: unknown, still 200.
    let resp = get(addr, "/checks.json").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.json::<Value>().await.unwrap()["status"], "unknown");
    checks.add(PODCAST_ID).await.unwrap();
    let resp = get(addr, "/checks.json").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.json::<Value>().await.unwrap()["status"], "unknown");

    checks.record(PODCAST_ID, seeded_result(true), None).await;
    let resp = get(addr, "/checks.json").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.json::<Value>().await.unwrap()["status"], "ok");
    handle.abort();
}

#[tokio::test]
async fn results_survive_a_restart() {
    let config = make_config("https://example.invalid/graphql".into());
    let first = AppState::new(config.clone()).await.unwrap();
    let checks = first.checks.as_ref().unwrap();
    checks.add(PODCAST_ID).await.unwrap();
    checks
        .record(PODCAST_ID, seeded_result(true), Some("Test Show".into()))
        .await;
    checks.set_running(PODCAST_ID, true).await;

    let second = AppState::new(config).await.unwrap();
    let show = second
        .checks
        .as_ref()
        .unwrap()
        .get(PODCAST_ID)
        .await
        .unwrap();
    assert!(show.last.as_ref().unwrap().ok);
    assert_eq!(show.last.unwrap().steps.len(), 1);
    assert_eq!(show.title.as_deref(), Some("Test Show"));
    assert!(show.last_ok_at.is_some());
    assert!(!show.running);
}

#[tokio::test]
async fn unreadable_checks_file_is_an_empty_list() {
    let config = make_config("https://example.invalid/graphql".into());
    std::fs::write(&config.checks_file, b"{ not json").unwrap();
    let state = AppState::new(config.clone()).await.unwrap();
    let checks = state.checks.as_ref().unwrap();
    assert!(checks.list().await.is_empty());

    // The next change overwrites it.
    checks.add(PODCAST_ID).await.unwrap();
    let file: Value =
        serde_json::from_str(&std::fs::read_to_string(&config.checks_file).unwrap()).unwrap();
    assert_eq!(file["shows"][0]["podcast_id"], PODCAST_ID);
}

#[tokio::test]
async fn remove_drops_the_show() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    state
        .checks
        .as_ref()
        .unwrap()
        .add(PODCAST_ID)
        .await
        .unwrap();
    let resp = post(addr, &format!("/checks/{PODCAST_ID}/remove"), &[]).await;
    assert_redirects_to_checks(&resp);
    assert!(listed_ids(&state).await.is_empty());
    let resp = post(addr, &format!("/checks/{PODCAST_ID}/remove"), &[]).await;
    assert_eq!(resp.status(), 404);
    let resp = post(addr, &format!("/checks/{PODCAST_ID}/run"), &[]).await;
    assert_eq!(resp.status(), 404);
    handle.abort();
}

#[tokio::test]
async fn healthz_stays_200_when_a_check_fails() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    let checks = state.checks.as_ref().unwrap();
    checks.add(PODCAST_ID).await.unwrap();
    checks.record(PODCAST_ID, seeded_result(false), None).await;
    assert_eq!(get(addr, "/checks.json").await.status(), 503);
    assert_eq!(get(addr, "/healthz").await.status(), 200);
    handle.abort();
}

#[tokio::test]
async fn index_links_to_checks_when_enabled() {
    let (_server, _counters, addr, handle, _state) = boot_healthy().await;
    let body = get(addr, "/").await.text().await.unwrap();
    assert!(body.contains("href=\"/checks\""), "{body}");
    let body = get(addr, "/setup").await.text().await.unwrap();
    assert!(body.contains("href=\"/checks\""), "{body}");
    handle.abort();

    let mut config = make_config("https://example.invalid/graphql".into());
    config.enable_checks = false;
    let (addr, handle, _state) = boot_with_config(config).await;
    let body = get(addr, "/").await.text().await.unwrap();
    assert!(!body.contains("href=\"/checks\""), "{body}");
    handle.abort();
}

#[tokio::test]
async fn page_refreshes_while_a_check_runs() {
    let (_server, _counters, addr, handle, state) = boot_healthy().await;
    let checks = state.checks.as_ref().unwrap();
    checks.add(PODCAST_ID).await.unwrap();
    let page = get(addr, "/checks").await.text().await.unwrap();
    assert!(page.contains("Not checked yet"), "{page}");
    assert!(page.contains("on demand only"), "{page}");
    assert!(page.contains("href=\"/checks.json\""), "{page}");

    checks.set_running(PODCAST_ID, true).await;
    let page = get(addr, "/checks").await.text().await.unwrap();
    assert!(
        page.contains("<meta http-equiv=\"refresh\" content=\"3\""),
        "{page}"
    );
    assert!(page.contains("Checking…"), "{page}");
    handle.abort();
}
