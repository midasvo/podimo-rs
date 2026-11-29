//! Background download task: fetches the signed audio URL + cover image and
//! streams them to disk, updating the library entry's status as it goes.

use std::io::SeekFrom;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use once_cell::sync::Lazy;
use reqwest::header::{CONTENT_RANGE, RANGE};
use reqwest::StatusCode;
use tokio::fs;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Semaphore;

use crate::cache::Caches;
use crate::config::Config;
use crate::library::{Library, Status};
use crate::podimo::PodimoClient;

/// Throttle for in-progress `audio_downloaded_bytes` writes. We update the
/// library entry's progress at most once per interval so the UI gets fresh
/// numbers without thrashing the write lock for every chunk.
const PROGRESS_UPDATE_INTERVAL: Duration = Duration::from_millis(500);

/// Audiobooks downloading at the same time. The rest wait as `Queued`.
const MAX_CONCURRENT_DOWNLOADS: usize = 2;

static DOWNLOAD_SLOTS: Lazy<Semaphore> = Lazy::new(|| Semaphore::new(MAX_CONCURRENT_DOWNLOADS));

/// Spawned download task. Owns the work of:
///   1. Re-minting the short-lived signed audio URL (and a cover URL from meta).
///   2. Streaming the audio to `audio.mp3.partial`, resuming with a `Range`
///      request on a newly signed URL when the connection drops, then
///      atomically renaming.
///   3. Downloading the cover.
///   4. Marking the entry `Done` or `Failed`.
///
/// Errors don't propagate — they're recorded on the entry. The library is
/// already in `Queued` state when this is called; it stays there until one of
/// the `MAX_CONCURRENT_DOWNLOADS` slots is free, then we set `Downloading`.
pub async fn run(
    library: Library,
    podimo: PodimoClient,
    scraper: reqwest::Client,
    config: Arc<Config>,
    caches: Caches,
    audiobook_id: String,
    cover_url: Option<String>,
) {
    tracing::info!(target: "podimo::library", "queued download for audiobook {audiobook_id}");
    // Held until this function returns. The entry stays `Queued` meanwhile,
    // and `perform` asks for the signed audio URL only once it has a slot, so
    // the URL can't expire in the queue.
    let _slot = DOWNLOAD_SLOTS
        .acquire()
        .await
        .expect("the semaphore is never closed");
    tracing::info!(target: "podimo::library", "starting download for audiobook {audiobook_id}");
    let start = Instant::now();
    let result = perform(
        &library,
        &podimo,
        &scraper,
        &config,
        &caches,
        &audiobook_id,
        cover_url.as_deref(),
    )
    .await;

    match &result {
        Ok(size) => {
            let mb = *size as f64 / (1024.0 * 1024.0);
            tracing::info!(
                target: "podimo::library",
                "completed download for audiobook {audiobook_id} ({mb:.2} MB in {:.1?})",
                start.elapsed()
            );
        }
        Err(msg) => {
            tracing::error!(
                target: "podimo::library",
                "download failed for audiobook {audiobook_id}: {msg}"
            );
        }
    }

    let _ = library
        .update(&audiobook_id, |e| match &result {
            Ok(size) => {
                e.status = Status::Done;
                e.audio_size_bytes = Some(*size);
                e.audio_downloaded_bytes = *size;
                e.error = None;
            }
            Err(msg) => {
                e.status = Status::Failed;
                e.error = Some(msg.clone());
            }
        })
        .await;
}

async fn perform(
    library: &Library,
    podimo: &PodimoClient,
    scraper: &reqwest::Client,
    config: &Config,
    caches: &Caches,
    audiobook_id: &str,
    cover_url: Option<&str>,
) -> Result<u64, String> {
    // Flip to Downloading as soon as we start; failures after this point still
    // overwrite the status to Failed.
    if library
        .update(audiobook_id, |e| {
            e.status = Status::Downloading;
            e.error = None;
            e.audio_downloaded_bytes = 0;
        })
        .await
        .map_err(|e| format!("library update: {e}"))?
        .is_none()
    {
        return Err("entry vanished mid-download".into());
    }

    // Our own copy of the client: a new login below replaces its token, and
    // the fetches for a resumed download further down must use that one too.
    let mut podimo = podimo.clone();
    let mut result = podimo
        .get_audiobook_audio_url(scraper, config, audiobook_id, &caches.audiobook_audio)
        .await;
    if result.as_ref().is_err_and(|err| err.is_token_rejection()) {
        // The token may be a cached one upstream has revoked since: log in
        // again and retry once. An outage keeps the token.
        caches.tokens.remove(&podimo.key).await;
        match podimo.login(scraper, config).await {
            Ok(token) => {
                caches.tokens.insert(podimo.key.clone(), token).await;
                result = podimo
                    .get_audiobook_audio_url(scraper, config, audiobook_id, &caches.audiobook_audio)
                    .await;
            }
            Err(err) => {
                tracing::warn!(
                    target: "podimo::library",
                    "logging in again after a rejected token failed: {err}"
                );
            }
        }
    }
    let mut audio_url = result.map_err(|err| format!("fetch audio url: {err}"))?;

    // Cover is best-effort — a failed cover should not kill the audio download.
    if let Some(url) = cover_url {
        let cover_dest = library
            .cover_path_for(audiobook_id)
            .await
            .ok_or_else(|| "entry vanished mid-download".to_string())?;
        if let Err(err) = download_cover(scraper, url, &cover_dest).await {
            tracing::warn!(target: "podimo::library", "cover download failed for {audiobook_id}: {err}");
        }
    }

    // Bytes safely in the partial file, and attempts in a row that failed
    // since the last one that added any.
    let mut written: u64 = 0;
    let mut failures: u32 = 0;
    loop {
        match download_audio(scraper, &audio_url, library, audiobook_id, written).await {
            Ok(size) => return Ok(size),
            Err(AudioError::Fatal(source)) => return Err(format!("audio download: {source}")),
            Err(AudioError::Interrupted { written: w, source }) => {
                if w > written {
                    failures = 0;
                }
                written = w;
                failures += 1;
                if failures >= AUDIO_DOWNLOAD_ATTEMPTS {
                    return Err(format!("audio download: {source}"));
                }
                tracing::warn!(
                    target: "podimo::library",
                    "download of {audiobook_id} interrupted at {written} bytes, resuming (attempt {}/{AUDIO_DOWNLOAD_ATTEMPTS}): {source}",
                    failures + 1
                );
                tokio::time::sleep(Duration::from_secs((1u64 << failures).min(30))).await;
            }
        }
        // The old URL may have expired during a long download: get a new one.
        podimo
            .forget_audiobook_audio_url(audiobook_id, &caches.audiobook_audio)
            .await;
        audio_url = podimo
            .get_audiobook_audio_url(scraper, config, audiobook_id, &caches.audiobook_audio)
            .await
            .map_err(|err| format!("fetch audio url: {err}"))?;
    }
}

/// Attempts in a row that may fail without any new bytes before giving up.
const AUDIO_DOWNLOAD_ATTEMPTS: u32 = 5;

/// Why `download_audio` stopped.
enum AudioError {
    /// The connection failed. `written` bytes are safely in the partial file.
    Interrupted { written: u64, source: anyhow::Error },
    /// An error status or a local I/O error. Trying again won't help.
    Fatal(anyhow::Error),
}

fn fatal(err: impl Into<anyhow::Error>) -> AudioError {
    AudioError::Fatal(err.into())
}

/// Per-request override for the audio download. The shared `scraper` Client
/// has a 30 s total-request timeout (good for GraphQL + HEAD), but the same
/// limit applied to a multi-GB audio body cuts the stream off mid-flight and
/// surfaces as `error decoding response body`. Four hours is plenty for any
/// audiobook on any reasonable connection without being indefinite.
const AUDIO_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(4 * 3600);

/// Same idea but smaller — cover images are typically <500 KB, but a 30 s
/// limit shared with the rest of the client is still too tight if the CDN
/// is slow on the day. One minute is comfortably generous.
const COVER_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

async fn download_audio(
    scraper: &reqwest::Client,
    url: &str,
    library: &Library,
    audiobook_id: &str,
    resume_from: u64,
) -> Result<u64, AudioError> {
    // Take a snapshot of the entry to resolve the on-disk paths — author/title
    // are stable for an entry's lifetime, so it's fine to compute paths once.
    let entry = library
        .get(audiobook_id)
        .await
        .ok_or_else(|| fatal(anyhow::anyhow!("entry vanished mid-download")))?;
    let partial = library.audio_partial_path(&entry);
    let final_path = library.audio_path(&entry);

    // Per-request timeout overrides the client default. Without this the
    // streamed body would inherit the scraper Client's 30 s total-request
    // timeout and any audiobook over ~50 MB on a typical line would fail
    // mid-stream with `error decoding response body`.
    let mut request = scraper.get(url).timeout(AUDIO_DOWNLOAD_TIMEOUT);
    if resume_from > 0 {
        request = request.header(RANGE, format!("bytes={resume_from}-"));
    }
    let response = request
        .send()
        .await
        .map_err(|source| AudioError::Interrupted {
            written: resume_from,
            source: source.into(),
        })?
        .error_for_status()
        .map_err(fatal)?;
    let content_length = response.content_length();

    // With a 206 we carry on after the `resume_from` bytes we have; with a
    // 200 (the server ignored `Range`, or this is the first attempt) we start
    // over.
    let resuming = resume_from > 0 && response.status() == StatusCode::PARTIAL_CONTENT;
    if resume_from > 0 && !resuming && response.status() != StatusCode::OK {
        return Err(fatal(anyhow::anyhow!(
            "unexpected status {} for a range request",
            response.status()
        )));
    }
    if resuming {
        // Appending anything but the bytes right after ours would corrupt the file.
        let range = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !range.starts_with(&format!("bytes {resume_from}-")) {
            return Err(fatal(anyhow::anyhow!(
                "asked for bytes {resume_from}- but got Content-Range {range:?}"
            )));
        }
    }

    let total = if resuming {
        content_length.map(|len| resume_from + len)
    } else {
        content_length
    };
    if let Some(total) = total {
        let _ = library
            .update(audiobook_id, |e| {
                e.audio_size_bytes = Some(total);
            })
            .await;
    }

    let (mut file, mut written) = if resuming {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(&partial)
            .await
            .map_err(fatal)?;
        file.set_len(resume_from).await.map_err(fatal)?;
        file.seek(SeekFrom::End(0)).await.map_err(fatal)?;
        (file, resume_from)
    } else {
        (fs::File::create(&partial).await.map_err(fatal)?, 0)
    };
    let mut stream = response.bytes_stream();
    let mut last_progress_push = Instant::now();

    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(source) => {
                // tokio's `File` buffers writes: make sure `written` bytes
                // are really in the file before the next attempt resumes
                // from there.
                file.flush().await.map_err(fatal)?;
                return Err(AudioError::Interrupted {
                    written,
                    source: source.into(),
                });
            }
        };
        file.write_all(&chunk).await.map_err(fatal)?;
        written += chunk.len() as u64;
        if last_progress_push.elapsed() >= PROGRESS_UPDATE_INTERVAL {
            last_progress_push = Instant::now();
            let _ = library
                .update(audiobook_id, |e| {
                    e.audio_downloaded_bytes = written;
                })
                .await;
        }
    }
    file.flush().await.map_err(fatal)?;
    drop(file);

    fs::rename(&partial, &final_path).await.map_err(fatal)?;
    Ok(written)
}

async fn download_cover(
    scraper: &reqwest::Client,
    url: &str,
    dest: &std::path::Path,
) -> anyhow::Result<()> {
    let bytes = scraper
        .get(url)
        .timeout(COVER_DOWNLOAD_TIMEOUT)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).await?;
    }
    let tmp = dest.with_extension("jpg.partial");
    fs::write(&tmp, &bytes).await?;
    fs::rename(&tmp, dest).await?;
    Ok(())
}
