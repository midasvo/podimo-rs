//! Structural snapshot tests for `podimo::rss::podcasts_to_rss`.
//!
//! Assertions are substring-based so they don't couple to attribute ordering,
//! whitespace, or generator metadata. The HEAD probe is pre-empted by
//! pre-populating the head cache, so the test stays offline.

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use podimo_rs::cache::{HeadInfo, TtlCache};
use podimo_rs::podimo::hls::{SourceIndex, StreamFormat};
use podimo_rs::podimo::rss::{
    audiobook_to_rss, podcasts_to_rss, podcasts_to_rss_with_budget, StreamLinks,
};
use reqwest::Client;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixed_payload() -> serde_json::Value {
    json!({
        "podcast": {
            "title": "Test Show",
            "description": "A deterministic test show",
            "webAddress": serde_json::Value::Null,
            "authorName": "Author",
            "language": "nl",
            "images": { "coverImageUrl": "https://example.com/cover.jpg" }
        },
        "episodes": [
            {
                "id": "ep1",
                "title": "Episode 1",
                "description": "First episode body",
                "publishDatetime": "2024-01-01T12:00:00Z",
                "datetime": "2024-01-01T12:00:00Z",
                "imageUrl": "https://example.com/ep1.jpg",
                "audio": { "url": "https://example.com/ep1.mp3", "duration": 1234 },
                "streamMedia": serde_json::Value::Null,
                "artist": "Author",
                "podcastName": "Test Show"
            },
            {
                "id": "ep2",
                "title": "Episode 2",
                "description": "Second episode body",
                "publishDatetime": "2024-01-02T12:00:00Z",
                "datetime": "2024-01-02T12:00:00Z",
                "imageUrl": "https://example.com/ep2.jpg",
                "audio": { "url": "https://example.com/ep2.mp3", "duration": 5678 },
                "streamMedia": serde_json::Value::Null,
                "artist": "Author",
                "podcastName": "Test Show"
            }
        ]
    })
}

async fn stub_head_cache_for(
    episode_ids: &[&str],
    length: &str,
    ctype: &str,
) -> TtlCache<HeadInfo> {
    let cache: TtlCache<HeadInfo> = TtlCache::new("head_test", None, Duration::from_secs(60)).await;
    for id in episode_ids {
        cache
            .insert(
                (*id).to_string(),
                HeadInfo {
                    content_length: length.into(),
                    content_type: ctype.into(),
                },
            )
            .await;
    }
    cache
}

#[tokio::test]
async fn podcasts_to_rss_renders_expected_structure() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "12345", "audio/mpeg").await;
    let scraper = Client::new();

    let rss = podcasts_to_rss(
        &fixed_payload(),
        "podcast-uuid",
        "nl-NL",
        false,
        None,
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    // Top-level RSS skeleton.
    assert!(rss.contains("<rss"));
    assert!(rss.contains("<channel>"));
    assert!(rss.contains("</channel>"));
    assert!(rss.contains("</rss>"));

    // Channel metadata.
    assert!(rss.contains("<title>Test Show</title>"));
    assert!(rss.contains("<description>A deterministic test show</description>"));
    assert!(rss.contains("<language>nl</language>"));
    assert!(rss.contains("<itunes:author>Author</itunes:author>"));
    assert!(rss.contains("https://podimo.com/shows/podcast-uuid"));

    // Two items.
    assert_eq!(rss.matches("<item>").count(), 2, "want 2 <item>: {rss}");
    assert_eq!(rss.matches("</item>").count(), 2);
    assert!(rss.contains("<title>Episode 1</title>"));
    assert!(rss.contains("<title>Episode 2</title>"));

    // GUIDs come through unchanged.
    assert!(rss.contains("<guid"));
    assert!(rss.contains("ep1"));
    assert!(rss.contains("ep2"));

    // itunes:duration carried through for each episode.
    assert!(rss.contains("<itunes:duration>1234</itunes:duration>"));
    assert!(rss.contains("<itunes:duration>5678</itunes:duration>"));

    // Enclosures rendered for both episodes with the head-info metadata.
    assert!(rss.contains("https://example.com/ep1.mp3"));
    assert!(rss.contains("https://example.com/ep2.mp3"));
    assert!(rss.contains("audio/mpeg"));
    assert!(rss.contains("12345"));
}

#[tokio::test]
async fn a_decimal_duration_still_gets_an_itunes_duration() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let mut payload = fixed_payload();
    payload["episodes"][0]["audio"]["duration"] = json!(1234.5);

    let rss = podcasts_to_rss(
        &payload,
        "podcast-uuid",
        "nl-NL",
        false,
        None,
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert!(
        rss.contains("<itunes:duration>1235</itunes:duration>"),
        "{rss}"
    );
}

#[tokio::test]
async fn podcasts_to_rss_appends_jpg_fragment_to_extensionless_image_urls() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let mut payload = fixed_payload();
    payload["podcast"]["images"]["coverImageUrl"] =
        json!("https://images.podimo.com/cover?sig=abcdef");
    payload["episodes"][0]["imageUrl"] = json!("https://images.podimo.com/ep1?sig=xyz");
    payload["episodes"][1]["imageUrl"] = json!("https://images.podimo.com/ep2?sig=qrs");

    let rss = podcasts_to_rss(
        &payload,
        "podcast-uuid",
        "nl-NL",
        false,
        None,
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert!(
        rss.contains("https://images.podimo.com/cover?sig=abcdef#.jpg"),
        "channel cover should have #.jpg appended: {rss}"
    );
    assert!(
        rss.contains("https://images.podimo.com/ep1?sig=xyz#.jpg"),
        "ep1 image should have #.jpg appended: {rss}"
    );
    assert!(
        rss.contains("https://images.podimo.com/ep2?sig=qrs#.jpg"),
        "ep2 image should have #.jpg appended: {rss}"
    );
    // Sanity: never append a second fragment to an already-extensioned URL.
    assert!(!rss.contains("ep1.jpg#.jpg"));
}

#[tokio::test]
async fn podcasts_to_rss_preserves_existing_jpg_extension() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let rss = podcasts_to_rss(
        &fixed_payload(),
        "podcast-uuid",
        "nl-NL",
        false,
        None,
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert!(rss.contains("https://example.com/cover.jpg"));
    assert!(!rss.contains("https://example.com/cover.jpg#.jpg"));
    assert!(rss.contains("https://example.com/ep1.jpg"));
    assert!(!rss.contains("https://example.com/ep1.jpg#.jpg"));
}

#[tokio::test]
async fn podcasts_to_rss_limits_to_n_newest_episodes() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let rss = podcasts_to_rss(
        &fixed_payload(),
        "podcast-uuid",
        "nl-NL",
        false,
        Some(1),
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    // Episodes arrive PUBLISHED_DESCENDING; limit=1 keeps the head of the slice.
    assert_eq!(rss.matches("<item>").count(), 1, "want 1 <item>: {rss}");
    assert!(rss.contains("<title>Episode 1</title>"));
    assert!(!rss.contains("<title>Episode 2</title>"));
}

#[tokio::test]
async fn podcasts_to_rss_limit_larger_than_episode_count_is_noop() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let rss = podcasts_to_rss(
        &fixed_payload(),
        "podcast-uuid",
        "nl-NL",
        false,
        Some(999),
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert_eq!(rss.matches("<item>").count(), 2);
}

#[tokio::test]
async fn podcasts_to_rss_sets_itunes_block_when_public_feeds_disabled() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let rss_blocked = podcasts_to_rss(
        &fixed_payload(),
        "podcast-uuid",
        "nl-NL",
        /*public_feeds=*/ false,
        None,
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");
    assert!(
        rss_blocked.contains("itunes:block"),
        "PUBLIC_FEEDS=false must emit itunes:block: {rss_blocked}"
    );

    let rss_public = podcasts_to_rss(
        &fixed_payload(),
        "podcast-uuid",
        "nl-NL",
        /*public_feeds=*/ true,
        None,
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");
    assert!(
        !rss_public.contains("itunes:block"),
        "PUBLIC_FEEDS=true must NOT emit itunes:block: {rss_public}"
    );
}

fn fixed_audiobook_payload() -> serde_json::Value {
    json!({
        "audiobookById": {
            "id": "abuid",
            "title": "The Test Book",
            "authorNames": "Auteur A",
            "description": "Lorem ipsum.",
            "duration": 7200,
            "publisherName": "Testers Publishing",
            "yearOfBookPublication": 2024,
            "authors": [{"name": "Auteur A"}],
            "narrators": [{"name": "Verteller B"}, {"name": "Verteller C"}],
            "coverImage": {"url": "https://example.com/cover.jpg"},
            "language": {"isoLanguage": "nl"}
        }
    })
}

#[tokio::test]
async fn audiobook_to_rss_renders_single_item_with_metadata() {
    let head_cache = stub_head_cache_for(&["audiobook__abuid"], "99999", "audio/mpeg").await;
    let scraper = Client::new();

    let rss = audiobook_to_rss(
        &fixed_audiobook_payload(),
        "https://example.com/audiobook.mp3",
        "abuid",
        "nl-NL",
        false,
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert!(rss.contains("<rss"));
    assert_eq!(rss.matches("<item>").count(), 1, "audiobook = single item");
    assert!(rss.contains("<title>The Test Book</title>"));
    assert!(rss.contains("<itunes:author>Auteur A</itunes:author>"));
    assert!(rss.contains("<itunes:duration>7200</itunes:duration>"));
    assert!(rss.contains("https://example.com/audiobook.mp3"));
    assert!(rss.contains("99999"));
    assert!(rss.contains("audio/mpeg"));
    // Narrators + publisher merged into the item description.
    assert!(rss.contains("Verteller B, Verteller C"));
    assert!(rss.contains("Testers Publishing"));
    // GUID is the audiobook id, not the (rotating) audio URL.
    assert!(rss.contains("abuid"));
    // pubDate derived from yearOfBookPublication.
    assert!(rss.contains("2024"));
    // Link points at the Podimo share page.
    assert!(rss.contains("https://open.podimo.com/audiobook/abuid"));
}

#[tokio::test]
async fn audiobook_to_rss_uses_authors_array_when_author_names_absent() {
    let head_cache = stub_head_cache_for(&["audiobook__abuid"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let mut payload = fixed_audiobook_payload();
    payload["audiobookById"]["authorNames"] = serde_json::Value::Null;

    let rss = audiobook_to_rss(
        &payload,
        "https://example.com/audiobook.mp3",
        "abuid",
        "nl-NL",
        false,
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert!(rss.contains("<itunes:author>Auteur A</itunes:author>"));
}

#[tokio::test]
async fn audiobook_to_rss_sets_itunes_block_when_public_feeds_disabled() {
    let head_cache = stub_head_cache_for(&["audiobook__abuid"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let rss_blocked = audiobook_to_rss(
        &fixed_audiobook_payload(),
        "https://example.com/audiobook.mp3",
        "abuid",
        "nl-NL",
        /*public_feeds=*/ false,
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");
    assert!(rss_blocked.contains("itunes:block"));

    let rss_public = audiobook_to_rss(
        &fixed_audiobook_payload(),
        "https://example.com/audiobook.mp3",
        "abuid",
        "nl-NL",
        /*public_feeds=*/ true,
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");
    assert!(!rss_public.contains("itunes:block"));
}

#[tokio::test]
async fn podcasts_to_rss_routes_hls_episodes_through_stream_proxy() {
    // Empty head cache: an HLS episode must not trigger a HEAD probe, so this
    // stays offline even though nothing is stubbed.
    let head_cache: TtlCache<HeadInfo> =
        TtlCache::new("head_hls_test", None, Duration::from_secs(60)).await;
    let scraper = Client::new();
    let sources = SourceIndex::new();

    let mut payload = fixed_payload();
    let episodes = payload["episodes"].as_array_mut().unwrap();
    episodes.truncate(1);
    episodes[0]["audio"] = serde_json::Value::Null;
    episodes[0]["streamMedia"] = json!({
        "url": "https://media-cdn-episodes.podimo.com/ep1/ep1.m3u8?u=x&KeyName=k&Signature=s",
        "duration": 1234
    });

    let rss = podcasts_to_rss(
        &payload,
        "podcast-uuid",
        "nl-NL",
        false,
        None,
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &sources,
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    // The playlist URL is remembered, so an older signature of it can be
    // served through this one.
    let older =
        reqwest::Url::parse("https://media-cdn-episodes.podimo.com/ep1/ep1.m3u8?old=1").unwrap();
    assert_eq!(
        sources.newest(&older).unwrap().as_str(),
        "https://media-cdn-episodes.podimo.com/ep1/ep1.m3u8?u=x&KeyName=k&Signature=s"
    );

    let token = URL_SAFE_NO_PAD
        .encode("https://media-cdn-episodes.podimo.com/ep1/ep1.m3u8?u=x&KeyName=k&Signature=s");
    assert!(
        rss.contains(&format!("url=\"http://proxy.test/stream/{token}/ep1.mp3\"")),
        "enclosure should point at the MP3 stream proxy: {rss}"
    );
    assert!(rss.contains("type=\"audio/mpeg\""), "{rss}");
    assert!(
        !rss.contains(".m3u8"),
        "no playlist URL may leak into the feed: {rss}"
    );
    assert!(!rss.contains("audio/x-mpegurl"), "{rss}");
    assert!(rss.contains("<itunes:duration>1234</itunes:duration>"));

    // STREAM_FORMAT=m4a: same route, M4A file and type.
    let rss = podcasts_to_rss(
        &payload,
        "podcast-uuid",
        "nl-NL",
        false,
        None,
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::M4a,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");
    assert!(
        rss.contains(&format!("url=\"http://proxy.test/stream/{token}/ep1.m4a\"")),
        "enclosure should point at the M4A stream: {rss}"
    );
    assert!(rss.contains("type=\"audio/x-m4a\""), "{rss}");
}

#[tokio::test]
async fn podcasts_to_rss_renders_rfc822_pub_date_from_publish_datetime() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let mut payload = fixed_payload();
    payload["episodes"][0]["publishDatetime"] = json!("2024-01-01T12:00:00.000Z");

    let rss = podcasts_to_rss(
        &payload,
        "podcast-uuid",
        "nl-NL",
        false,
        Some(1),
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert!(
        rss.contains("<pubDate>Mon, 01 Jan 2024 12:00:00 +0000</pubDate>"),
        "want RFC 822 pubDate converted from publishDatetime: {rss}"
    );
}

#[tokio::test]
async fn podcasts_to_rss_falls_back_to_datetime_when_publish_datetime_unparseable() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let mut payload = fixed_payload();
    payload["episodes"][0]["publishDatetime"] = json!("not-a-date");
    payload["episodes"][0]["datetime"] = json!("2024-01-02T08:30:00Z");

    let rss = podcasts_to_rss(
        &payload,
        "podcast-uuid",
        "nl-NL",
        false,
        Some(1),
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert!(
        rss.contains("<pubDate>Tue, 02 Jan 2024 08:30:00 +0000</pubDate>"),
        "want the valid datetime, converted to RFC 822, used as a fallback: {rss}"
    );
}

#[tokio::test]
async fn podcasts_to_rss_omits_pub_date_when_both_timestamps_unparseable() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let mut payload = fixed_payload();
    payload["episodes"][0]["publishDatetime"] = json!("not-a-date");
    payload["episodes"][0]["datetime"] = json!("also-not-a-date");

    let rss = podcasts_to_rss(
        &payload,
        "podcast-uuid",
        "nl-NL",
        false,
        Some(1),
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert!(
        !rss.contains("<pubDate>"),
        "no pubDate should be emitted when neither timestamp parses: {rss}"
    );
}

#[tokio::test]
async fn podcasts_to_rss_strips_xml_forbidden_control_characters() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let mut payload = fixed_payload();
    payload["episodes"][0]["title"] = json!("a\u{8}b");
    payload["episodes"][0]["description"] = json!("Deel 1\u{b}Deel 2");

    let rss = podcasts_to_rss(
        &payload,
        "podcast-uuid",
        "nl-NL",
        false,
        Some(1),
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert!(!rss.contains('\u{8}'), "backspace must be stripped: {rss}");
    assert!(
        !rss.contains('\u{b}'),
        "vertical tab must be stripped: {rss}"
    );
    assert!(rss.contains("Deel 1"), "text around it must survive: {rss}");
    assert!(rss.contains("Deel 2"), "text around it must survive: {rss}");
}

#[tokio::test]
async fn podcasts_to_rss_keeps_tab_and_newline_in_description() {
    let head_cache = stub_head_cache_for(&["ep1", "ep2"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let mut payload = fixed_payload();
    payload["episodes"][0]["description"] = json!("Line1\tLine2\nLine3");

    let rss = podcasts_to_rss(
        &payload,
        "podcast-uuid",
        "nl-NL",
        false,
        Some(1),
        StreamLinks {
            base_url: "http://proxy.test",
            format: StreamFormat::Mp3,
            sources: &SourceIndex::new(),
        },
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    assert!(
        rss.contains("Line1\tLine2\nLine3"),
        "tab and newline are legal XML and must survive: {rss}"
    );
}

#[tokio::test]
async fn audiobook_to_rss_renders_rfc822_pub_date_with_correct_weekday() {
    let head_cache = stub_head_cache_for(&["audiobook__abuid"], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let rss = audiobook_to_rss(
        &fixed_audiobook_payload(),
        "https://example.com/audiobook.mp3",
        "abuid",
        "nl-NL",
        false,
        &scraper,
        &head_cache,
    )
    .await
    .expect("render");

    // 1 January 2024 was a Monday, not the hard-coded Thursday.
    assert!(
        rss.contains("<pubDate>Mon, 01 Jan 2024 00:00:00 +0000</pubDate>"),
        "want a real RFC 822 date built from the year: {rss}"
    );
}

/// A media host that never answers a HEAD in time.
async fn stalled_media_host() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/stalled.mp3"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    server
}

fn payload_with_three_episodes_on(server: &MockServer) -> serde_json::Value {
    let mut payload = fixed_payload();
    let episodes = payload["episodes"].as_array_mut().unwrap();
    let mut third = episodes[1].clone();
    third["id"] = json!("ep3");
    third["title"] = json!("Episode 3");
    episodes.push(third);
    for (i, ep) in episodes.iter_mut().enumerate() {
        ep["audio"]["url"] = json!(format!("{}/stalled.mp3?n={i}", server.uri()));
    }
    payload
}

async fn render_with_budget(
    payload: &serde_json::Value,
    head_cache: &TtlCache<HeadInfo>,
) -> String {
    let scraper = Client::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        podcasts_to_rss_with_budget(
            payload,
            "podcast-uuid",
            "nl-NL",
            false,
            None,
            StreamLinks {
                base_url: "http://proxy.test",
                format: StreamFormat::Mp3,
                sources: &SourceIndex::new(),
            },
            &scraper,
            head_cache,
            Duration::from_millis(300),
        ),
    )
    .await
    .expect("the feed must not wait for stalled HEAD probes")
    .expect("render")
}

#[tokio::test]
async fn a_stalled_media_host_does_not_stall_the_feed() {
    let server = stalled_media_host().await;
    let head_cache = stub_head_cache_for(&[], "0", "audio/mpeg").await;

    let rss = render_with_budget(&payload_with_three_episodes_on(&server), &head_cache).await;

    assert_eq!(rss.matches("<item>").count(), 3, "all items kept: {rss}");
    assert_eq!(rss.matches("length=\"0\"").count(), 3, "{rss}");
}

#[tokio::test]
async fn an_expired_size_is_used_when_the_budget_runs_out() {
    let server = stalled_media_host().await;
    let head_cache = stub_head_cache_for(&[], "0", "audio/mpeg").await;
    head_cache
        .insert_with_ttl(
            "ep2".to_string(),
            HeadInfo {
                content_length: "4242".into(),
                content_type: "audio/mpeg".into(),
            },
            Duration::ZERO,
        )
        .await;

    let rss = render_with_budget(&payload_with_three_episodes_on(&server), &head_cache).await;

    assert_eq!(rss.matches("<item>").count(), 3, "{rss}");
    assert_eq!(rss.matches("length=\"4242\"").count(), 1, "{rss}");
    assert_eq!(rss.matches("length=\"0\"").count(), 2, "{rss}");
}

#[tokio::test]
async fn an_audiobook_feed_survives_a_failed_probe() {
    let head_cache = stub_head_cache_for(&[], "0", "audio/mpeg").await;
    let scraper = Client::new();

    let rss = audiobook_to_rss(
        &fixed_audiobook_payload(),
        "http://127.0.0.1:1/book.mp3",
        "abuid",
        "nl-NL",
        false,
        &scraper,
        &head_cache,
    )
    .await
    .expect("a failed probe must not fail the feed");

    assert!(rss.contains("length=\"0\""), "{rss}");
    assert!(rss.contains("type=\"audio/mpeg\""), "{rss}");
}
