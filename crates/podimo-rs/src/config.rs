//! Configuration: env + .env.

use std::env;
use std::sync::Arc;

use serde::Deserialize;

use crate::podimo::hls::StreamFormat;
use crate::util::is_plausible_authority;

pub type SharedConfig = Arc<Config>;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub hostname: String,
    pub bind_host: String,
    pub protocol: String,

    pub http_proxy: Option<String>,
    pub zenrows_api: Option<String>,
    pub scraper_api: Option<String>,

    pub cache_dir: String,
    pub block_list_file: String,

    pub debug: bool,

    pub local_credentials: bool,
    pub podimo_email: Option<String>,
    pub podimo_password: Option<String>,
    /// Region and locale that `PODIMO_EMAIL` logs in with: always for the
    /// library, and for feeds unless `?region=` / `?locale=` say otherwise.
    pub podimo_region: String,
    pub podimo_locale: String,

    pub store_tokens_on_disk: bool,
    pub token_cache_time: u64,
    pub podcast_cache_time: u64,
    pub head_cache_time: u64,
    /// TTL for the short-lived audiobook audio URL (`ShortLivedAudiobookMediaUrlQuery`).
    /// The URL is signed and expires upstream; default keeps it brief so podcatchers
    /// always see a fresh link.
    pub audiobook_audio_cache_time: u64,

    /// Enables the audiobook library (`/library/*` endpoints). Requires
    /// `LOCAL_CREDENTIALS=true` because library entries are single-user.
    pub enable_library: bool,
    /// Where downloaded audiobooks are stored when the library is enabled.
    pub library_dir: String,

    /// Enables `/checks`, which tests chosen shows against Podimo. Requires
    /// `LOCAL_CREDENTIALS=true`: a scheduled check has no request to take
    /// credentials from.
    pub enable_checks: bool,
    /// Seconds between scheduled check runs; `0` means on demand only.
    pub check_interval: u64,
    /// Where the checked shows and their last results are stored.
    pub checks_file: String,

    pub public_feeds: bool,

    /// Format the feed links HLS episodes as: `m4a` (default; Podimo's AAC
    /// repackaged, near-zero CPU) or `mp3` (re-encoded, plays everywhere).
    /// `/stream` serves both either way; this only picks the enclosure.
    pub stream_format: StreamFormat,
    /// Whether HLS enclosures point at the address the feed was requested on
    /// (default) or always at `protocol://hostname`. The latter is for
    /// reverse proxies that rewrite `Host` without `X-Forwarded-Host`.
    pub stream_links_from_request: bool,

    /// Podimo GraphQL endpoint. Overridable via `PODIMO_GRAPHQL_URL` so
    /// integration tests can point at a wiremock server. Defaults to the
    /// production URL — there is no operational reason to override in prod.
    pub graphql_url: String,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let cache_dir = std::path::PathBuf::from(env_or("CACHE_DIR", "./cache"))
            .canonicalize()
            .ok()
            .and_then(|p| p.to_str().map(String::from))
            .unwrap_or_else(|| env_or("CACHE_DIR", "./cache"));
        let config = Self {
            hostname: env_or("PODIMO_HOSTNAME", "localhost:12104"),
            bind_host: env_or("PODIMO_BIND_HOST", "127.0.0.1:12104"),
            protocol: env_or("PODIMO_PROTOCOL", "http")
                .trim()
                .to_ascii_lowercase(),

            http_proxy: env_opt("HTTP_PROXY"),
            zenrows_api: env_opt("ZENROWS_API"),
            scraper_api: env_opt("SCRAPER_API"),

            checks_file: checks_file(env_opt("CHECKS_FILE").as_deref(), &cache_dir),
            cache_dir,
            block_list_file: env_or("BLOCK_LIST_FILE", "./.block-list"),

            debug: env_bool("DEBUG", false)?,

            local_credentials: env_bool("LOCAL_CREDENTIALS", false)?,
            podimo_email: env_opt("PODIMO_EMAIL"),
            podimo_password: env_opt("PODIMO_PASSWORD"),
            podimo_region: known_region(env_or("PODIMO_REGION", "nl"))?,
            podimo_locale: known_locale(env_or("PODIMO_LOCALE", "nl-NL"))?,

            store_tokens_on_disk: env_bool("STORE_TOKENS_ON_DISK", true)?,
            token_cache_time: env_u64("TOKEN_CACHE_TIME", 3600 * 24 * 5)?,
            podcast_cache_time: env_u64("PODCAST_CACHE_TIME", 21_600)?,
            head_cache_time: env_u64("HEAD_CACHE_TIME", 7 * 60 * 60 * 24)?,
            audiobook_audio_cache_time: env_u64("AUDIOBOOK_AUDIO_CACHE_TIME", 600)?,

            enable_library: env_bool("ENABLE_LIBRARY", false)?,
            library_dir: env_or("LIBRARY_DIR", "./library"),

            enable_checks: env_bool("ENABLE_CHECKS", false)?,
            check_interval: env_u64("CHECK_INTERVAL", 3600)?,

            public_feeds: env_bool("PUBLIC_FEEDS", false)?,

            stream_format: env_stream_format()?,
            stream_links_from_request: env_bool("STREAM_LINKS_FROM_REQUEST", true)?,

            graphql_url: env_or(
                "PODIMO_GRAPHQL_URL",
                "https://graphql.pdm-gateway.com/graphql",
            ),
        };
        config.validate()?;
        Ok(config)
    }

    /// Checks that span several settings or the shape of a value. Like
    /// `STREAM_FORMAT`, a mistake stops startup instead of quietly changing
    /// behaviour.
    fn validate(&self) -> anyhow::Result<()> {
        if self.local_credentials && (self.podimo_email.is_none() || self.podimo_password.is_none())
        {
            anyhow::bail!("LOCAL_CREDENTIALS=true needs PODIMO_EMAIL and PODIMO_PASSWORD");
        }
        if self.protocol != "http" && self.protocol != "https" {
            anyhow::bail!(
                "PODIMO_PROTOCOL must be `http` or `https`, got `{}`",
                self.protocol
            );
        }
        if self.hostname.is_empty() || !is_plausible_authority(&self.hostname) {
            anyhow::bail!(
                "PODIMO_HOSTNAME must be a host name with an optional port, like `podimo.example.com` or `localhost:12104`, got `{}`",
                self.hostname
            );
        }
        // Under a minute is almost certainly a typo for minutes, and would
        // log in to Podimo more often than any podcatcher does.
        if (1..60).contains(&self.check_interval) {
            anyhow::bail!(
                "CHECK_INTERVAL must be 0 or at least 60 seconds, got `{}`",
                self.check_interval
            );
        }
        Ok(())
    }

    pub fn into_shared(self) -> SharedConfig {
        Arc::new(self)
    }

    pub fn log_startup(&self) {
        tracing::info!(
            target: "podimo",
            "podimo-rs starting up (version {}, bind: {}, protocol: {}, format: {}, library: {}, checks: {})",
            env!("CARGO_PKG_VERSION"),
            self.bind_host,
            self.protocol,
            self.stream_format.extension(),
            self.enable_library,
            self.enable_checks,
        );
        if !self.debug {
            return;
        }
        tracing::debug!(target: "podimo", "DEBUG: {}", self.debug);
        tracing::debug!(target: "podimo", "LOCAL_CREDENTIALS: {} ({:?})", self.local_credentials, self.podimo_email);
        tracing::debug!(target: "podimo", "PODIMO_REGION: {}, PODIMO_LOCALE: {}", self.podimo_region, self.podimo_locale);
        tracing::debug!(target: "podimo", "PODIMO_HOSTNAME: {}", self.hostname);
        tracing::debug!(target: "podimo", "PODIMO_BIND_HOST: {}", self.bind_host);
        tracing::debug!(target: "podimo", "PODIMO_PROTOCOL: {}", self.protocol);
        tracing::debug!(target: "podimo", "PUBLIC_FEEDS: {}", self.public_feeds);
        tracing::debug!(target: "podimo", "STREAM_FORMAT: {}", self.stream_format.extension());
        tracing::debug!(target: "podimo", "STREAM_LINKS_FROM_REQUEST: {}", self.stream_links_from_request);
        // A proxy URL can hold `user:password@`, so only say whether it's set.
        tracing::debug!(target: "podimo", "HTTP_PROXY set: {}", self.http_proxy.is_some());
        tracing::debug!(target: "podimo", "ZENROWS_API set: {}", self.zenrows_api.is_some());
        tracing::debug!(target: "podimo", "SCRAPER_API set: {}", self.scraper_api.is_some());
        tracing::debug!(target: "podimo", "CACHE_DIR: {}", self.cache_dir);
        tracing::debug!(target: "podimo", "STORE_TOKENS_ON_DISK: {}", self.store_tokens_on_disk);
        tracing::debug!(target: "podimo", "TOKEN_CACHE_TIME: {} sec", self.token_cache_time);
        tracing::debug!(target: "podimo", "PODCAST_CACHE_TIME: {} sec", self.podcast_cache_time);
        tracing::debug!(target: "podimo", "HEAD_CACHE_TIME: {} sec", self.head_cache_time);
        tracing::debug!(target: "podimo", "AUDIOBOOK_AUDIO_CACHE_TIME: {} sec", self.audiobook_audio_cache_time);
        tracing::debug!(target: "podimo", "ENABLE_LIBRARY: {}", self.enable_library);
        if self.enable_library {
            tracing::debug!(target: "podimo", "LIBRARY_DIR: {}", self.library_dir);
        }
        tracing::debug!(target: "podimo", "ENABLE_CHECKS: {}", self.enable_checks);
        if self.enable_checks {
            tracing::debug!(target: "podimo", "CHECK_INTERVAL: {} sec", self.check_interval);
            tracing::debug!(target: "podimo", "CHECKS_FILE: {}", self.checks_file);
        }
    }
}

/// `CHECKS_FILE`, or `checks.json` in the root of `cache_dir`. The cache
/// sweep only walks the per-cache subdirectories, so it never deletes it.
fn checks_file(raw: Option<&str>, cache_dir: &str) -> String {
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        Some(path) => path.to_string(),
        None => std::path::Path::new(cache_dir)
            .join("checks.json")
            .to_string_lossy()
            .into_owned(),
    }
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_opt(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.is_empty())
}

fn env_bool(key: &str, default: bool) -> anyhow::Result<bool> {
    parse_bool(key, env::var(key).ok().as_deref(), default)
}

/// `raw` as a boolean for setting `key`; `default` when unset or empty.
fn parse_bool(key: &str, raw: Option<&str>, default: bool) -> anyhow::Result<bool> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(default),
        "true" | "1" | "t" | "y" | "yes" | "on" => Ok(true),
        "false" | "0" | "f" | "n" | "no" | "off" => Ok(false),
        _ => anyhow::bail!("{key} must be true or false, got `{raw}`"),
    }
}

/// Unlike the lenient helpers above, a typo here fails startup: silently
/// falling back would hide which format the feed actually serves.
fn env_stream_format() -> anyhow::Result<StreamFormat> {
    let value = env_or("STREAM_FORMAT", "m4a");
    StreamFormat::from_extension(&value.trim().to_ascii_lowercase())
        .ok_or_else(|| anyhow::anyhow!("STREAM_FORMAT must be `mp3` or `m4a`, got `{value}`"))
}

/// `PODIMO_REGION`, which fails startup when unknown, like `STREAM_FORMAT`:
/// logging in to the wrong country would only show as missing content.
fn known_region(value: String) -> anyhow::Result<String> {
    let value = value.trim().to_string();
    if is_known_region(&value) {
        return Ok(value);
    }
    let known: Vec<&str> = REGIONS.iter().map(|(code, _)| *code).collect();
    anyhow::bail!(
        "PODIMO_REGION must be one of {}, got `{value}`",
        known.join(", ")
    )
}

/// `PODIMO_LOCALE`, checked like [`known_region`].
fn known_locale(value: String) -> anyhow::Result<String> {
    let value = value.trim().to_string();
    if is_known_locale(&value) {
        return Ok(value);
    }
    anyhow::bail!(
        "PODIMO_LOCALE must be one of {}, got `{value}`",
        LOCALES.join(", ")
    )
}

/// Longest cache time accepted: 10 years. moka panics above 1000 years, and
/// `TtlCache` doubles the value for its idle time.
const MAX_CACHE_SECONDS: u64 = 10 * 365 * 24 * 3600;

fn env_u64(key: &str, default: u64) -> anyhow::Result<u64> {
    parse_seconds(key, env::var(key).ok().as_deref(), default)
}

/// `raw` as seconds for setting `key`; `default` when unset or empty.
fn parse_seconds(key: &str, raw: Option<&str>, default: u64) -> anyhow::Result<u64> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default);
    }
    let seconds: u64 = trimmed
        .parse()
        .map_err(|_| anyhow::anyhow!("{key} must be a whole number of seconds, got `{raw}`"))?;
    if seconds > MAX_CACHE_SECONDS {
        anyhow::bail!("{key} must be at most {MAX_CACHE_SECONDS} seconds (10 years), got `{raw}`");
    }
    Ok(seconds)
}

pub const REGIONS: &[(&str, &str)] = &[
    ("nl", "Nederland"),
    ("de", "Deutschland"),
    ("dk", "Danmark"),
    ("es", "España"),
    ("latam", "America latina"),
    ("en", "International"),
    ("mx", "Mexico"),
    ("no", "Norge"),
    ("fi", "Suomi"),
    ("uk", "United Kingdom"),
];

pub const LOCALES: &[&str] = &[
    "nl-NL", "de-DE", "da-DK", "es-ES", "en-US", "es-MX", "no-NO", "fi-FI", "en-GB",
];

pub fn is_known_region(code: &str) -> bool {
    REGIONS.iter().any(|(c, _)| *c == code)
}

pub fn is_known_locale(code: &str) -> bool {
    LOCALES.contains(&code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_and_locale_must_be_known() {
        assert_eq!(known_region("de".into()).unwrap(), "de");
        assert_eq!(known_region(" uk ".into()).unwrap(), "uk");
        let err = known_region("xx".into()).unwrap_err().to_string();
        assert!(
            err.contains("PODIMO_REGION") && err.contains("`xx`"),
            "{err}"
        );

        assert_eq!(known_locale("de-DE".into()).unwrap(), "de-DE");
        let err = known_locale("de_DE".into()).unwrap_err().to_string();
        assert!(
            err.contains("PODIMO_LOCALE") && err.contains("`de_DE`"),
            "{err}"
        );
    }

    #[test]
    fn seconds_parse_strictly() {
        assert_eq!(parse_seconds("K", None, 7).unwrap(), 7);
        assert_eq!(parse_seconds("K", Some(""), 7).unwrap(), 7);
        assert_eq!(parse_seconds("K", Some(" 60 "), 7).unwrap(), 60);
        for bad in ["6h", "-1", "1.5", "99999999999"] {
            let err = parse_seconds("K", Some(bad), 7).unwrap_err().to_string();
            assert!(err.contains('K'), "{err}");
        }
    }

    #[test]
    fn bools_parse_strictly() {
        for yes in ["true", "TRUE", "1", "t", "Y", "yes", "On", " on "] {
            assert!(parse_bool("K", Some(yes), false).unwrap(), "{yes}");
        }
        for no in ["false", "False", "0", "F", "n", "NO", "off", " Off "] {
            assert!(!parse_bool("K", Some(no), true).unwrap(), "{no}");
        }
        for default in [true, false] {
            assert_eq!(parse_bool("K", None, default).unwrap(), default);
            assert_eq!(parse_bool("K", Some(""), default).unwrap(), default);
        }
        let err = parse_bool("K", Some("ture"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains('K'), "{err}");
    }

    fn valid_config() -> Config {
        Config {
            hostname: "localhost:12104".into(),
            bind_host: "127.0.0.1:12104".into(),
            protocol: "http".into(),
            http_proxy: None,
            zenrows_api: None,
            scraper_api: None,
            cache_dir: "./cache".into(),
            block_list_file: "./.block-list".into(),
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

    #[test]
    fn check_interval_zero_is_allowed() {
        let mut c = valid_config();
        c.check_interval = 0;
        assert!(c.validate().is_ok());
        c.check_interval = 60;
        assert!(c.validate().is_ok());
    }

    #[test]
    fn check_interval_below_a_minute_is_rejected() {
        for bad in [1, 30, 59] {
            let mut c = valid_config();
            c.check_interval = bad;
            let err = c.validate().unwrap_err().to_string();
            assert!(
                err.contains("CHECK_INTERVAL must be 0 or at least 60 seconds"),
                "{err}"
            );
        }
    }

    #[test]
    fn checks_file_defaults_into_cache_dir() {
        let default = checks_file(None, "/data/cache");
        assert_eq!(
            std::path::Path::new(&default),
            std::path::Path::new("/data/cache").join("checks.json")
        );
        assert_eq!(checks_file(Some("  "), "/c"), checks_file(None, "/c"));
        assert_eq!(checks_file(Some("/x/checks.json"), "/c"), "/x/checks.json");
    }

    #[test]
    fn validate_checks_credentials_protocol_and_hostname() {
        assert!(valid_config().validate().is_ok());

        let mut c = valid_config();
        c.local_credentials = true;
        assert!(c.validate().is_err());
        c.podimo_email = Some("a@b.c".into());
        assert!(c.validate().is_err());
        c.podimo_password = Some("pw".into());
        assert!(c.validate().is_ok());

        let mut c = valid_config();
        c.protocol = "ftp".into();
        assert!(c.validate().is_err());

        for bad in ["https://x", "x/", "", "a b"] {
            let mut c = valid_config();
            c.hostname = bad.into();
            let err = c.validate().unwrap_err().to_string();
            assert!(err.contains("PODIMO_HOSTNAME"), "{err}");
        }
        for good in ["localhost:12104", "[::1]:12104", "podimo.example.com"] {
            let mut c = valid_config();
            c.hostname = good.into();
            assert!(c.validate().is_ok(), "{good}");
        }
    }
}
