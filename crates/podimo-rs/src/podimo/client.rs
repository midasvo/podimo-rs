//! GraphQL client for Podimo.

use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use thiserror::Error;

use crate::cache::{Hit, TtlCache};
use crate::config::Config;
use crate::util::{generate_headers, is_correct_email, token_key};

/// Episodes per `podcastEpisodes` page.
const PAGE_MAX: usize = 100;

/// Pages fetched for one listing at most: 20,000 episodes. Far more than
/// any real show; a guard against an upstream that never returns a short page.
pub const MAX_EPISODE_PAGES: usize = 200;

/// Attempts per GraphQL call, the first one included.
const GRAPHQL_ATTEMPTS: u32 = 3;
/// Wait before the second attempt; doubled before the third.
const GRAPHQL_RETRY_DELAY: Duration = Duration::from_millis(500);

#[derive(Debug, Error)]
pub enum ClientError {
    /// Bad credentials. Maps to 401.
    #[error("invalid credentials: {0}")]
    InvalidCredentials(String),

    /// Network / upstream failure. Maps to 503.
    #[error("upstream unavailable: {0}")]
    Upstream(String),

    /// GraphQL returned errors. Inspect the message for "not found" routing.
    #[error("graphql error: {0}")]
    GraphQl(String),

    /// Podimo answered HTTP 401: the token is not accepted.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
}

impl ClientError {
    pub fn is_not_found(&self) -> bool {
        matches!(self, ClientError::GraphQl(msg) if msg.to_lowercase().contains("not found"))
    }

    /// True when the error can mean "this login token is no longer valid":
    /// HTTP 401, or a GraphQL error other than not-found. Network errors,
    /// timeouts and 5xx say nothing about the token.
    pub fn is_token_rejection(&self) -> bool {
        match self {
            ClientError::Unauthorized(_) => true,
            ClientError::GraphQl(_) => !self.is_not_found(),
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PodimoClient {
    pub username: String,
    pub password: String,
    pub region: String,
    pub locale: String,
    pub key: String,
    pub token: Option<String>,
}

impl PodimoClient {
    pub fn new(
        username: &str,
        password: &str,
        region: &str,
        locale: &str,
    ) -> Result<Self, ClientError> {
        if username.is_empty() || password.is_empty() {
            return Err(ClientError::InvalidCredentials(
                "empty username or password".into(),
            ));
        }
        if username.len() > 256 || password.len() > 256 {
            return Err(ClientError::InvalidCredentials(
                "username or password are too long".into(),
            ));
        }
        if !is_correct_email(username) {
            return Err(ClientError::InvalidCredentials(
                "email is not in the correct format".into(),
            ));
        }

        Ok(Self {
            username: username.to_string(),
            password: password.to_string(),
            region: region.to_string(),
            locale: locale.to_string(),
            key: token_key(username, password),
            token: None,
        })
    }

    /// Sign in directly: Podimo no longer permits guest pre-registration.
    /// Returns the bearer token to use on subsequent requests.
    pub async fn login(
        &mut self,
        scraper: &Client,
        config: &Config,
    ) -> Result<String, ClientError> {
        let headers = generate_headers(None, &self.locale);
        let query = r#"
            query AuthorizationAuthorize($email: String!, $password: String!, $locale: String) {
                tokenWithCredentials(
                    email: $email
                    password: $password
                    locale: $locale
                ) {
                    token
                }
            }
        "#;
        let variables = json!({
            "email": self.username,
            "password": self.password,
            "locale": self.locale,
        });
        let result = post_graphql(scraper, config, &headers, query, &variables)
            .await
            .map_err(|err| match err {
                // Podimo answers a wrong email or password with a GraphQL error here.
                ClientError::GraphQl(msg) | ClientError::Unauthorized(msg) => {
                    ClientError::InvalidCredentials(msg)
                }
                other => other,
            })?;
        let token = get_str(&result, &["tokenWithCredentials", "token"])
            .ok_or_else(|| ClientError::InvalidCredentials("no token in response".into()))?
            .to_string();
        self.token = Some(token.clone());
        Ok(token)
    }

    /// Page through `podcastEpisodes`, newest first, and return the payload.
    /// Always fetches whole pages of 100. With `limit` (the feed's `?limit=`)
    /// paging stops once there are enough episodes: for a 500-episode show,
    /// `limit=Some(20)` is one GraphQL call instead of six. Without one, it
    /// pages until the show runs out. The caller trims to `limit`.
    ///
    /// Cached per account, since the payload holds signed media URLs issued
    /// to this login. Limits in the same hundred share an entry (`p1` for
    /// 1..=100, `p2` for 101..=200, …), and a listing that reached the end of
    /// the show is stored as `all` and serves any limit. So an account has at
    /// most one entry per page of a show, whatever limits are requested.
    pub async fn get_podcasts(
        &self,
        scraper: &Client,
        config: &Config,
        podcast_id: &str,
        limit: Option<usize>,
        podcast_cache: &TtlCache<Arc<Value>>,
    ) -> Result<Arc<Value>, ClientError> {
        let all_key = self.all_key(podcast_id);
        if let Some(cached) = podcast_cache.get(&all_key).await {
            return Ok(cached);
        }
        let pages_wanted = limit.map(|n| n.div_ceil(PAGE_MAX));
        let pages_key = pages_wanted.map(|p| self.pages_key(podcast_id, p));
        if let Some(key) = &pages_key {
            if let Some(cached) = podcast_cache.get(key).await {
                return Ok(cached);
            }
        }

        let (result, exhausted) = self
            .fetch_pages(scraper, config, podcast_id, pages_wanted)
            .await?;
        let arc = Arc::new(result);
        let cache_key = match pages_key {
            Some(key) if !exhausted => key,
            _ => all_key,
        };
        podcast_cache.insert(cache_key, Arc::clone(&arc)).await;
        Ok(arc)
    }

    /// The listing straight from Podimo, paged like [`Self::get_podcasts`]
    /// but without reading or writing any cache. For `/checks`, which must
    /// find out whether Podimo still answers, not whether we remember it.
    pub async fn fetch_podcasts(
        &self,
        scraper: &Client,
        config: &Config,
        podcast_id: &str,
        limit: Option<usize>,
    ) -> Result<Value, ClientError> {
        let pages_wanted = limit.map(|n| n.div_ceil(PAGE_MAX));
        self.fetch_pages(scraper, config, podcast_id, pages_wanted)
            .await
            .map(|(result, _)| result)
    }

    /// The paging loop behind both: the payload, and true when the show ran
    /// out (false when `pages_wanted` stopped it).
    async fn fetch_pages(
        &self,
        scraper: &Client,
        config: &Config,
        podcast_id: &str,
        pages_wanted: Option<usize>,
    ) -> Result<(Value, bool), ClientError> {
        let token = self
            .token
            .as_deref()
            .ok_or_else(|| ClientError::InvalidCredentials("login not yet completed".into()))?;
        let headers = generate_headers(Some(token), &self.locale);

        let query = r#"
            query ChannelEpisodesQuery($podcastId: String!, $limit: Int!, $offset: Int!, $sorting: PodcastEpisodeSorting) {
                episodes: podcastEpisodes(
                    podcastId: $podcastId
                    converted: true
                    published: true
                    limit: $limit
                    offset: $offset
                    sorting: $sorting
                ) {
                    ...EpisodeBase
                }
                podcast: podcastById(podcastId: $podcastId) {
                    title
                    description
                    webAddress
                    authorName
                    language
                    images {
                        coverImageUrl
                    }
                }
            }

            fragment EpisodeBase on PodcastEpisode {
                id
                artist
                podcastName
                imageUrl
                description
                datetime
                publishDatetime
                title
                audio {
                    url
                    duration
                }
                streamMedia {
                    duration
                    url
                }
            }
        "#;

        let mut offset = 0;
        let mut pages = 0;
        let mut full: Option<Value> = None;
        // `id` of the previous page's first episode, to notice an upstream
        // that ignores `offset` and serves the same page again.
        let mut previous_first_id: Option<String> = None;

        // True when the show ran out, false when `pages_wanted` stopped it.
        let exhausted = loop {
            let variables = json!({
                "podcastId": podcast_id,
                "limit": PAGE_MAX,
                "offset": offset,
                "sorting": "PUBLISHED_DESCENDING",
            });
            let result = post_graphql(scraper, config, &headers, query, &variables).await?;
            let page_episodes_len = result
                .get("episodes")
                .and_then(|e| e.as_array())
                .map_or(0, Vec::len);
            let first_id = result
                .pointer("/episodes/0/id")
                .and_then(|id| id.as_str())
                .map(str::to_owned);
            if first_id.is_some() && first_id == previous_first_id {
                // Treated as complete, so it's cached under `all` and the
                // next request doesn't repeat this.
                tracing::warn!(
                    target: "podimo",
                    "podcast {podcast_id}: page at offset {offset} repeats the previous one; stopping"
                );
                break true;
            }
            previous_first_id = first_id;

            match full.as_mut() {
                None => {
                    full = Some(result);
                }
                Some(existing) => {
                    if let (Some(existing_eps), Some(new_eps)) = (
                        existing.get_mut("episodes").and_then(|e| e.as_array_mut()),
                        result.get("episodes").and_then(|e| e.as_array()),
                    ) {
                        existing_eps.extend_from_slice(new_eps);
                    }
                }
            }

            pages += 1;
            if page_episodes_len < PAGE_MAX {
                break true;
            }
            if pages_wanted.is_some_and(|wanted| pages >= wanted) {
                break false;
            }
            if pages == MAX_EPISODE_PAGES {
                // Treated as complete too, for the same reason.
                tracing::warn!(
                    target: "podimo",
                    "podcast {podcast_id}: stopped after {MAX_EPISODE_PAGES} pages"
                );
                break true;
            }
            offset += page_episodes_len;
        };

        let result = full.ok_or_else(|| ClientError::Upstream("no episodes returned".into()))?;
        Ok((result, exhausted))
    }

    /// The cached listing for `podcast_id`, even when it has expired. For when
    /// fetching a new one failed.
    pub async fn get_podcasts_stale(
        &self,
        podcast_id: &str,
        limit: Option<usize>,
        podcast_cache: &TtlCache<Arc<Value>>,
    ) -> Option<Arc<Value>> {
        let mut hit = podcast_cache.get_stale(&self.all_key(podcast_id)).await;
        if let (None, Some(n)) = (&hit, limit) {
            let key = self.pages_key(podcast_id, n.div_ceil(PAGE_MAX));
            hit = podcast_cache.get_stale(&key).await;
        }
        hit.map(|hit| match hit {
            Hit::Fresh(v) | Hit::Expired(v) => v,
        })
    }

    /// Cache key of a listing that reached the end of the show.
    fn all_key(&self, podcast_id: &str) -> String {
        format!("{}__{podcast_id}__all", self.key)
    }

    /// Cache key of a listing of the first `pages` pages.
    fn pages_key(&self, podcast_id: &str, pages: usize) -> String {
        format!("{}__{podcast_id}__p{pages}", self.key)
    }

    /// Fetch the metadata for a single audiobook via `audiobookById`. Cached as
    /// `Arc<Value>` per account and `audiobook_id`. The schema mirrors what
    /// `audiobook-dl` uses, including `authors`, `narrators`, and
    /// `coverImage.url`.
    pub async fn get_audiobook(
        &self,
        scraper: &Client,
        config: &Config,
        audiobook_id: &str,
        meta_cache: &TtlCache<Arc<Value>>,
    ) -> Result<Arc<Value>, ClientError> {
        let cache_key = format!("{}__{audiobook_id}", self.key);
        if let Some(cached) = meta_cache.get(&cache_key).await {
            return Ok(cached);
        }

        let token = self
            .token
            .as_deref()
            .ok_or_else(|| ClientError::InvalidCredentials("login not yet completed".into()))?;
        let headers = generate_headers(Some(token), &self.locale);

        // The full upstream query has many fragments + a side-channel
        // `audiobookExternalPurchaseLink`. We only need the fields used in RSS
        // rendering, so the query below is a trimmed-down equivalent.
        let query = r#"
            query AudiobookResultsQuery($id: String!) {
                audiobookById(id: $id) {
                    id
                    title
                    authorNames
                    description
                    duration
                    publisherName
                    yearOfBookPublication
                    authors { name }
                    narrators { name }
                    coverImage { url }
                    language { isoLanguage }
                }
            }
        "#;
        let variables = json!({ "id": audiobook_id });
        let data = post_graphql(scraper, config, &headers, query, &variables).await?;
        // GraphQL can return `data.audiobookById: null` for a non-existent id
        // without surfacing it as an `errors[]` block. Treat that as not-found.
        if data
            .get("audiobookById")
            .map(|v| v.is_null())
            .unwrap_or(true)
        {
            return Err(ClientError::GraphQl("audiobook not found".into()));
        }

        let arc = Arc::new(data);
        meta_cache.insert(cache_key, Arc::clone(&arc)).await;
        Ok(arc)
    }

    /// Fetch the short-lived signed audio URL for an audiobook. Cached per
    /// account, since the URL is issued to this login, and with a short TTL
    /// since the URL itself expires.
    pub async fn get_audiobook_audio_url(
        &self,
        scraper: &Client,
        config: &Config,
        audiobook_id: &str,
        audio_cache: &TtlCache<String>,
    ) -> Result<String, ClientError> {
        let cache_key = format!("{}__{audiobook_id}", self.key);
        if let Some(cached) = audio_cache.get(&cache_key).await {
            return Ok(cached);
        }

        let token = self
            .token
            .as_deref()
            .ok_or_else(|| ClientError::InvalidCredentials("login not yet completed".into()))?;
        let headers = generate_headers(Some(token), &self.locale);

        let query = r#"
            query ShortLivedAudiobookMediaUrlQuery($id: String!) {
                audiobookAudioById(audiobookId: $id) {
                    url
                }
            }
        "#;
        let variables = json!({ "id": audiobook_id });
        let data = post_graphql(scraper, config, &headers, query, &variables).await?;

        let url = get_str(&data, &["audiobookAudioById", "url"])
            .ok_or_else(|| ClientError::GraphQl("no audiobook audio url in response".into()))?
            .to_string();
        audio_cache.insert(cache_key, url.clone()).await;
        Ok(url)
    }

    /// Forget the cached audio URL, so the next `get_audiobook_audio_url` asks Podimo for a new one.
    pub async fn forget_audiobook_audio_url(
        &self,
        audiobook_id: &str,
        audio_cache: &TtlCache<String>,
    ) {
        audio_cache
            .remove(&format!("{}__{audiobook_id}", self.key))
            .await;
    }
}

fn get_str<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for &k in path {
        cur = cur.get(k)?;
    }
    cur.as_str()
}

/// Decides which URL/client to use for the Cloudflare bypass and posts a
/// GraphQL query. Mirrors `PodimoClient.post` in Python.
async fn post_graphql(
    scraper: &Client,
    config: &Config,
    headers: &std::collections::HashMap<String, String>,
    query: &str,
    variables: &Value,
) -> Result<Value, ClientError> {
    #[derive(Serialize)]
    struct Body<'a> {
        query: &'a str,
        variables: &'a Value,
    }

    let body = Body { query, variables };

    let url = graphql_request_url(config);
    // Timeouts, connection errors, 5xx and 429 are retried; any other answer
    // won't change on a second try, and a wrong password must stay one login.
    let mut attempt = 1;
    let response = loop {
        // Don't leak proxy API keys in the URL — errors and logs name the
        // configured destination host, never the formatted SCRAPER_API /
        // ZENROWS_API URL that includes the key.
        let reason = match build_request(scraper, &url, headers, &body).await {
            Ok(response) => {
                let status = response.status();
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    return Err(ClientError::Unauthorized(format!(
                        "Podimo returned status 401 (target host: {})",
                        host_only(&url),
                    )));
                }
                if status.is_success() {
                    break response;
                }
                let reason = format!(
                    "Podimo returned status {status} (target host: {})",
                    host_only(&url),
                );
                if !(status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS) {
                    return Err(ClientError::Upstream(reason));
                }
                reason
            }
            // From `describe_reqwest_error`: no URL in it.
            Err(ClientError::Upstream(reason)) => reason,
            Err(err) => return Err(err),
        };
        if attempt >= GRAPHQL_ATTEMPTS {
            return Err(ClientError::Upstream(reason));
        }
        tracing::warn!(
            target: "podimo",
            "GraphQL call failed (attempt {attempt}/{GRAPHQL_ATTEMPTS}), retrying: {reason}"
        );
        tokio::time::sleep(GRAPHQL_RETRY_DELAY * 2u32.pow(attempt - 1)).await;
        attempt += 1;
    };

    let body: Value = response.json().await.map_err(|e| {
        ClientError::Upstream(format!("invalid JSON: {}", describe_reqwest_error(e)))
    })?;

    if let Some(errors) = body.get("errors").and_then(|e| e.as_array()) {
        let msg = errors
            .iter()
            .filter_map(|e| e.get("message").and_then(|m| m.as_str()))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(ClientError::GraphQl(msg));
    }

    body.get("data")
        .cloned()
        .ok_or_else(|| ClientError::GraphQl("no data field in response".into()))
}

/// Where GraphQL requests go: through ScraperAPI or ZenRows when one is
/// configured (in that order), else straight to `graphql_url`. Both proxies
/// only pass our headers on (the auth tokens among them) when asked to.
/// The proxy URLs carry the API key, so they must never end up in errors.
fn graphql_request_url(config: &Config) -> String {
    let target = urlencoding::encode(&config.graphql_url);
    if let Some(api_key) = &config.scraper_api {
        format!(
            "https://api.scraperapi.com?api_key={}&url={target}&keep_headers=true",
            urlencoding::encode(api_key),
        )
    } else if let Some(api_key) = &config.zenrows_api {
        format!(
            "https://api.zenrows.com/v1/?apikey={}&url={target}&custom_headers=true",
            urlencoding::encode(api_key),
        )
    } else {
        config.graphql_url.clone()
    }
}

fn host_only(url: &str) -> String {
    let after_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    after_scheme
        .split(['/', '?'])
        .next()
        .unwrap_or("")
        .to_string()
}

/// `reqwest::Error` text without the request URL, which carries the
/// SCRAPER_API / ZENROWS_API key. Names the host instead.
fn describe_reqwest_error(err: reqwest::Error) -> String {
    let host = err.url().and_then(|u| u.host_str()).map(str::to_owned);
    let msg = err.without_url().to_string();
    match host {
        Some(host) => format!("{msg} (target host: {host})"),
        None => msg,
    }
}

async fn build_request<B: Serialize>(
    scraper: &Client,
    url: &str,
    headers: &std::collections::HashMap<String, String>,
    body: &B,
) -> Result<reqwest::Response, ClientError> {
    let mut req = scraper
        .post(url)
        .timeout(Duration::from_secs(30))
        .json(body);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    req.send()
        .await
        .map_err(|e| ClientError::Upstream(describe_reqwest_error(e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::podimo::hls::StreamFormat;

    fn config(scraper_api: Option<&str>, zenrows_api: Option<&str>) -> Config {
        Config {
            hostname: "localhost:12104".into(),
            bind_host: "127.0.0.1:12104".into(),
            protocol: "http".into(),
            http_proxy: None,
            zenrows_api: zenrows_api.map(String::from),
            scraper_api: scraper_api.map(String::from),
            cache_dir: "./cache".into(),
            block_list_file: "/dev/null".into(),
            debug: false,
            local_credentials: false,
            podimo_email: None,
            podimo_password: None,
            podimo_region: "nl".into(),
            podimo_locale: "nl-NL".into(),
            store_tokens_on_disk: false,
            token_cache_time: 60,
            podcast_cache_time: 60,
            head_cache_time: 60,
            audiobook_audio_cache_time: 60,
            enable_library: false,
            library_dir: "./library".into(),
            enable_checks: false,
            check_interval: 3600,
            checks_file: "./cache/checks.json".into(),
            public_feeds: false,
            stream_format: StreamFormat::M4a,
            stream_links_from_request: true,
            graphql_url: "https://graphql.pdm-gateway.com/graphql".into(),
        }
    }

    #[tokio::test]
    async fn login_uses_credentials_without_guest_registration() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "tokenWithCredentials": { "token": "user-token" } }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = config(None, None);
        cfg.graphql_url = format!("{}/graphql", server.uri());
        let mut client = PodimoClient::new("a@b.c", "pw", "nl", "nl-NL").unwrap();
        let token = client.login(&Client::new(), &cfg).await.unwrap();
        assert_eq!(token, "user-token");
        assert_eq!(client.token.as_deref(), Some("user-token"));

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert!(!request.headers.contains_key("authorization"));
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let query = body["query"].as_str().unwrap();
        assert!(query.contains("tokenWithCredentials"));
        assert!(!query.contains("preregister"));
        assert!(!query.contains("Onboarding"));
        assert_eq!(
            body["variables"],
            json!({
                "email": "a@b.c", "password": "pw", "locale": "nl-NL"
            })
        );
    }

    #[tokio::test]
    async fn direct_login_preserves_error_classification() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for (status, body, invalid_credentials) in [
            (
                200,
                json!({"errors": [{"message": "Invalid credentials"}]}),
                true,
            ),
            (401, json!({}), true),
            (403, json!({}), false),
            (200, json!({"data": {"tokenWithCredentials": null}}), true),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/graphql"))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            let mut cfg = config(None, None);
            cfg.graphql_url = format!("{}/graphql", server.uri());
            let mut client = PodimoClient::new("a@b.c", "pw", "nl", "nl-NL").unwrap();
            let err = client.login(&Client::new(), &cfg).await.unwrap_err();
            if invalid_credentials {
                assert!(matches!(err, ClientError::InvalidCredentials(_)));
            } else {
                assert!(matches!(err, ClientError::Upstream(_)));
            }
            assert!(client.token.is_none());
        }
    }

    const ENCODED_GRAPHQL_URL: &str = "url=https%3A%2F%2Fgraphql.pdm-gateway.com%2Fgraphql";

    #[test]
    fn zenrows_is_asked_to_pass_our_headers_on() {
        let url = graphql_request_url(&config(None, Some("ZR KEY")));
        assert!(url.starts_with("https://api.zenrows.com/v1/?"), "{url}");
        assert!(url.contains("apikey=ZR%20KEY"), "{url}");
        assert!(url.contains(ENCODED_GRAPHQL_URL), "{url}");
        assert!(url.contains("&custom_headers=true"), "{url}");
    }

    #[test]
    fn scraperapi_comes_first_and_keeps_our_headers() {
        let url = graphql_request_url(&config(Some("SA"), Some("ZR")));
        assert!(
            url.starts_with("https://api.scraperapi.com?api_key=SA&"),
            "{url}"
        );
        assert!(url.contains(ENCODED_GRAPHQL_URL), "{url}");
        assert!(url.contains("&keep_headers=true"), "{url}");
    }

    #[test]
    fn without_a_proxy_key_requests_go_straight_to_podimo() {
        assert_eq!(
            graphql_request_url(&config(None, None)),
            "https://graphql.pdm-gateway.com/graphql"
        );
    }

    #[tokio::test]
    async fn reqwest_errors_do_not_leak_the_url() {
        // Port 1 on localhost refuses the connection.
        let err = reqwest::Client::new()
            .post("http://127.0.0.1:1/?api_key=SECRET")
            .send()
            .await
            .unwrap_err();
        let msg = describe_reqwest_error(err);
        assert!(!msg.contains("SECRET"), "{msg}");
        assert!(msg.contains("127.0.0.1"), "{msg}");
    }
}
