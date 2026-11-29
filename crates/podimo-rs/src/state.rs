//! App-wide shared state. Wraps the config, caches, blocklist, HTTP scraper
//! client, and templates so handlers can take a single `State<AppState>`.

use std::sync::Arc;

use reqwest::Client;

use crate::blocklist::BlockList;
use crate::cache::Caches;
use crate::checks::Checks;
use crate::config::Config;
use crate::episode_files::EpisodeFiles;
use crate::keyed_locks::KeyedLocks;
use crate::library::Library;
use crate::podimo::hls::SourceIndex;
use crate::templates::Templates;

#[derive(Clone)]
pub struct AppState {
    pub(crate) config: Arc<Config>,
    /// Public to let integration tests seed caches (e.g. pre-populate the
    /// HEAD cache so tests stay offline).
    pub caches: Caches,
    pub(crate) blocklist: Arc<BlockList>,
    pub(crate) scraper: Client,
    pub(crate) templates: Templates,
    /// Finished M4A episodes, served from disk (see `episode_files`).
    pub(crate) episode_files: EpisodeFiles,
    /// `Some` when `ENABLE_LIBRARY=true`; handlers under `/library/*` reject
    /// requests with 404 when this is `None`. Public so integration tests can
    /// seed entries directly without driving the HTTP `/library/add` flow.
    pub library: Option<Library>,
    /// `Some` when `ENABLE_CHECKS=true` and `LOCAL_CREDENTIALS=true`; the
    /// `/checks` routes answer 404 otherwise. Public so integration tests
    /// can seed shows and results.
    pub checks: Option<Checks>,
    /// Newest signed playlist URL per episode source (see `hls::SourceIndex`).
    pub(crate) sources: SourceIndex,
    /// Lets one request at a time log in to an account or fetch a listing,
    /// while the others wait for its cached result.
    pub(crate) locks: KeyedLocks,
}

impl AppState {
    pub async fn new(config: Config) -> anyhow::Result<Self> {
        let caches = Caches::init(
            &config.cache_dir,
            config.store_tokens_on_disk,
            config.token_cache_time,
            config.podcast_cache_time,
            config.audiobook_audio_cache_time,
            config.head_cache_time,
        )
        .await;

        let blocklist = Arc::new(BlockList::load(&config.block_list_file));

        let mut builder = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .cookie_store(true)
            .user_agent("Podimo/2.45.1 build 566/Android 33");

        if let Some(proxy) = &config.http_proxy {
            // Don't print the value: a proxy URL can contain a password. The
            // error may carry the URL too, hence `without_url`.
            match reqwest::Proxy::https(proxy) {
                Ok(p) => builder = builder.proxy(p),
                Err(err) => {
                    anyhow::bail!("HTTP_PROXY is not a valid proxy URL: {}", err.without_url())
                }
            }
        }
        let scraper = builder.build()?;

        let library = if config.enable_library {
            if !config.local_credentials {
                tracing::warn!(
                    target: "podimo::library",
                    "ENABLE_LIBRARY=true requires LOCAL_CREDENTIALS=true — disabling library."
                );
                None
            } else {
                Some(Library::new(&config.library_dir).await?)
            }
        } else {
            None
        };

        let checks = if config.enable_checks {
            if !config.local_credentials {
                tracing::warn!(
                    target: "podimo::checks",
                    "ENABLE_CHECKS=true requires LOCAL_CREDENTIALS=true — disabling checks."
                );
                None
            } else {
                Some(Checks::load(&config.checks_file).await)
            }
        } else {
            None
        };

        let episode_files = EpisodeFiles::new()?;
        tracing::debug!(
            target: "podimo",
            "episode files in {}",
            episode_files.dir().display()
        );

        Ok(Self {
            config: Arc::new(config),
            caches,
            blocklist,
            scraper,
            templates: Templates::new(),
            episode_files,
            library,
            checks,
            sources: SourceIndex::new(),
            locks: KeyedLocks::default(),
        })
    }
}
