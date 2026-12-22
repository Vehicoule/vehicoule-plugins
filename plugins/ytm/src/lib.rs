use extism_pdk::*;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use vehicoule_contract::{
    bounded_string, bounded_vec, check_len, check_limit, dispatch_minor, err_json, ok_raw_json,
    parse_retry_after_ms, respond, BoundedStrSeed, CandidatesInput, CandidatesOutput,
    ContractError, EditionHints, ErrorCode, LyricsSearchInput, LyricsSearchOutput, ResolveInput,
    ResolveOutput, SearchInput, SearchItem, SearchOutput, Stream, TrackCandidate,
};

mod catalog;
mod web_recovery;

const MANIFEST_JSON: &str = include_str!("../manifest.json");

const WEB_REMIX_VERSION: &str = "1.20250219.01.00";
const SAFARI_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const ANDROID_VR_UA: &str = "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
const SONG_SEARCH_PARAMS: &str = "EgWKAQIIAWoMEAMQBBAJEAoQBRAV";
const VIDEO_SEARCH_PARAMS: &str = "EgWKAQIQAWoKEAMQBBAJEAoQBRAV";

const SEARCH_FIELD_MASK: &str = "contents.tabbedSearchResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicShelfRenderer.contents.musicResponsiveListItemRenderer(flexColumns.musicResponsiveListItemFlexColumnRenderer.text.runs(text,navigationEndpoint(browseEndpoint.browseEndpointContextSupportedConfigs,watchEndpoint.watchEndpointMusicSupportedConfigs.watchEndpointMusicConfig.musicVideoType)),playlistItemData.videoId,badges.musicInlineBadgeRenderer.icon.iconType,thumbnail.musicThumbnailRenderer.thumbnail.thumbnails(url,width,height))";
const PLAYER_FIELD_MASK: &str = "playabilityStatus(status),streamingData(adaptiveFormats(itag,url,mimeType,bitrate,contentLength))";

static VISITOR_DATA: Mutex<Option<String>> = Mutex::new(None);

/// Input and decoded-field bounds.
const MAX_QUERY_BYTES: usize = 512;
const MAX_TEXT_BYTES: usize = 512;
const MAX_ARTISTS: usize = 16;
const MAX_URL_BYTES: usize = 8192;
const MAX_VISITOR_DATA_BYTES: usize = 2048;
/// Pre-parse HTTP response bounds (prevents multi-MiB allocations in linear memory).
const MAX_SW_JS_DATA_BYTES: usize = 64 * 1024;
const MAX_SEARCH_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_PLAYER_RESPONSE_BYTES: usize = 512 * 1024;
/// One primary, up to two alternate Songs queries, and one reserved Videos query.
const MAX_CANDIDATE_SEARCH_CALLS: usize = 4;
const SEARCH_SHELF_LIMIT: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchKind {
    Songs,
    Videos,
}

// --- Zero-DOM /sw.js_data visitorData extractor ([0][2][0][0][13]) ---

struct IndexExtract<T> {
    target: usize,
    value: Option<T>,
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for IndexExtract<T> {
    type Value = Option<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a JSON array with element at index {}", self.target)
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut idx = 0usize;
        while idx < self.target {
            if seq.next_element::<IgnoredAny>()?.is_none() {
                return Ok(None);
            }
            idx += 1;
        }
        self.value = seq.next_element::<T>()?;
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(self.value)
    }
}

fn deserialize_at_index<'de, D, T>(deserializer: D, target: usize) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    deserializer.deserialize_seq(IndexExtract {
        target,
        value: None,
    })
}

struct SwLvl4(Option<String>);
impl<'de> Deserialize<'de> for SwLvl4 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(deserialize_at_index::<D, String>(d, 13)?))
    }
}

struct SwLvl3(Option<SwLvl4>);
impl<'de> Deserialize<'de> for SwLvl3 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(deserialize_at_index::<D, SwLvl4>(d, 0)?))
    }
}

struct SwLvl2(Option<SwLvl3>);
impl<'de> Deserialize<'de> for SwLvl2 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(deserialize_at_index::<D, SwLvl3>(d, 0)?))
    }
}

struct SwLvl1(Option<SwLvl2>);
impl<'de> Deserialize<'de> for SwLvl1 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(deserialize_at_index::<D, SwLvl2>(d, 2)?))
    }
}

struct SwRoot(Option<SwLvl1>);
impl<'de> Deserialize<'de> for SwRoot {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(deserialize_at_index::<D, SwLvl1>(d, 0)?))
    }
}

fn extract_visitor_data(raw_body: &[u8]) -> Result<String, ContractError> {
    if raw_body.len() > MAX_SW_JS_DATA_BYTES {
        return Err(ContractError::malformed("SW_JS_DATA_TOO_LARGE"));
    }
    let body =
        std::str::from_utf8(raw_body).map_err(|_| ContractError::malformed("SW_JS_DATA_PARSE"))?;
    let cleaned = body.trim_start_matches(")]}'").trim();
    let root: SwRoot =
        serde_json::from_str(cleaned).map_err(|_| ContractError::malformed("SW_JS_DATA_PARSE"))?;
    root.0
        .and_then(|l1| l1.0)
        .and_then(|l2| l2.0)
        .and_then(|l3| l3.0)
        .and_then(|l4| l4.0)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= MAX_VISITOR_DATA_BYTES
                && s.bytes().all(|b| b.is_ascii_graphic())
        })
        .ok_or_else(|| ContractError::malformed("SW_JS_DATA_MISSING"))
}

fn map_http_status(
    status: u16,
    headers: &HashMap<String, String>,
    context: &str,
) -> Result<(), ContractError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let code_str = format!("HTTP_{status}");
    match status {
        429 => Err(ContractError::rate_limited(
            format!("{context}: rate limited (HTTP 429)"),
            parse_retry_after_ms(headers),
        )
        .with_provider_code(code_str)),
        400 => Err(
            ContractError::unsupported(format!("{context}: bad request (HTTP 400)"))
                .with_provider_code(code_str),
        ),
        401 | 403 | 404 | 410 => Err(ContractError::unavailable(format!(
            "{context}: unavailable (HTTP {status})"
        ))
        .with_provider_code(code_str)),
        500..=599 => Err(ContractError::transient(format!(
            "{context}: upstream error (HTTP {status})"
        ))
        .with_retry_after_ms(parse_retry_after_ms(headers))
        .with_provider_code(code_str)),
        _ => Err(
            ContractError::transient(format!("{context}: unexpected HTTP {status}"))
                .with_provider_code(code_str),
        ),
    }
}

pub(crate) struct HttpReply {
    pub status_code: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

#[cfg(not(test))]
pub(crate) fn send_http(
    req: &HttpRequest,
    body: Option<String>,
    context_err: &'static str,
) -> Result<HttpReply, ContractError> {
    let resp = match body {
        Some(b) => http::request::<String>(req, Some(b)),
        None => http::request::<()>(req, None),
    }
    .map_err(|_| ContractError::transient(context_err))?;
    Ok(HttpReply {
        status_code: resp.status_code(),
        headers: resp.headers().clone(),
        body: resp.body(),
    })
}

#[cfg(test)]
mod test_http {
    use super::*;
    use std::cell::RefCell;

    pub(crate) type MockHttpFn =
        Box<dyn FnMut(&HttpRequest, Option<&str>) -> Result<HttpReply, ContractError>>;

    struct MockHttpState {
        called_urls: Vec<String>,
        handler: MockHttpFn,
    }

    thread_local! {
        static MOCK_HTTP: RefCell<Option<MockHttpState>> = const { RefCell::new(None) };
    }

    static TEST_GLOBAL_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn send_http(
        req: &HttpRequest,
        body: Option<String>,
        _context_err: &'static str,
    ) -> Result<HttpReply, ContractError> {
        MOCK_HTTP.with(|cell| {
            let mut slot = cell.borrow_mut();
            let state = slot.as_mut().expect(
                "unit test attempted HTTP outside `with_mock_http`; wrap test in `with_mock_http`",
            );
            state.called_urls.push(req.url.clone());
            (state.handler)(req, body.as_deref())
        })
    }

    pub(crate) fn with_mock_http<F, R>(
        handler: impl FnMut(&HttpRequest, Option<&str>) -> Result<HttpReply, ContractError> + 'static,
        f: F,
    ) -> (R, Vec<String>)
    where
        F: FnOnce() -> R,
    {
        let _lock = TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        forget_visitor_data();

        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                forget_visitor_data();
                MOCK_HTTP.with(|cell| {
                    *cell.borrow_mut() = None;
                });
            }
        }

        MOCK_HTTP.with(|cell| {
            *cell.borrow_mut() = Some(MockHttpState {
                called_urls: Vec::new(),
                handler: Box::new(handler),
            });
        });
        let _guard = ResetGuard;
        let out = f();
        let calls = MOCK_HTTP.with(|cell| {
            cell.borrow_mut()
                .take()
                .map(|s| s.called_urls)
                .unwrap_or_default()
        });
        (out, calls)
    }

    pub(crate) fn deny_all_http<F, R>(f: F) -> (R, Vec<String>)
    where
        F: FnOnce() -> R,
    {
        with_mock_http(
            |req, _| {
                Err(ContractError::transient(format!(
                    "unexpected HTTP request in test: {}",
                    req.url
                )))
            },
            f,
        )
    }
}

#[cfg(test)]
pub(crate) use test_http::send_http;

/// Returns `(visitorData, cached)`; `cached` is false when it was fetched by this call.
fn get_visitor_data() -> Result<(String, bool), ContractError> {
    if let Ok(guard) = VISITOR_DATA.lock() {
        if let Some(ref v) = *guard {
            return Ok((v.clone(), true));
        }
    }
    let req = HttpRequest::new("https://www.youtube.com/sw.js_data")
        .with_method("GET")
        .with_header("User-Agent", SAFARI_UA);
    let resp = send_http(&req, None, "HTTP error fetching /sw.js_data")?;
    map_http_status(resp.status_code, &resp.headers, "sw.js_data")?;
    let vd = extract_visitor_data(&resp.body)?;
    if let Ok(mut guard) = VISITOR_DATA.lock() {
        *guard = Some(vd.clone());
    }
    Ok((vd, false))
}

fn forget_visitor_data() {
    if let Ok(mut guard) = VISITOR_DATA.lock() {
        *guard = None;
    }
}

// --- Typed InnerTube Search Request & Response ---

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchRequest<'a> {
    context: SearchContext<'a>,
    query: &'a str,
    params: &'a str,
}

#[derive(Serialize)]
struct SearchContext<'a> {
    client: WebRemixClient<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WebRemixClient<'a> {
    client_name: &'static str,
    client_version: &'static str,
    hl: &'a str,
    gl: &'a str,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct InnerTubeSearchResponse {
    contents: Option<SearchContents>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SearchContents {
    tabbed_search_results_renderer: Option<TabbedSearchResults>,
}

#[derive(Deserialize, Default)]
struct TabbedSearchResults {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 4>")]
    tabs: Vec<TabEntry>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TabEntry {
    tab_renderer: Option<TabRenderer>,
}

#[derive(Deserialize, Default)]
struct TabRenderer {
    content: Option<TabContent>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TabContent {
    section_list_renderer: Option<SectionList>,
}

#[derive(Deserialize, Default)]
struct SectionList {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 8>")]
    contents: Vec<SectionEntry>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SectionEntry {
    music_shelf_renderer: Option<MusicShelf>,
}

#[derive(Deserialize, Default)]
struct MusicShelf {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 50>")]
    contents: Vec<ShelfItem>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ShelfItem {
    music_responsive_list_item_renderer: Option<MusicListItem>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct MusicListItem {
    playlist_item_data: Option<PlaylistItemData>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 4>")]
    flex_columns: Vec<FlexColumn>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 4>")]
    badges: Vec<BadgeEntry>,
    thumbnail: Option<MusicThumbnail>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct MusicThumbnail {
    music_thumbnail_renderer: Option<MusicThumbnailRenderer>,
}

#[derive(Deserialize, Default)]
struct MusicThumbnailRenderer {
    thumbnail: Option<ThumbnailList>,
}

#[derive(Deserialize, Default)]
struct ThumbnailList {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 8>")]
    thumbnails: Vec<ThumbnailEntry>,
}

#[derive(Deserialize, Default)]
struct ThumbnailEntry {
    #[serde(default, deserialize_with = "bounded_string::<_, MAX_URL_BYTES>")]
    url: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PlaylistItemData {
    #[serde(default, deserialize_with = "bounded_string::<_, 16>")]
    video_id: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct FlexColumn {
    music_responsive_list_item_flex_column_renderer: Option<FlexColumnRenderer>,
}

#[derive(Deserialize, Default)]
struct FlexColumnRenderer {
    text: Option<TextRuns>,
}

#[derive(Deserialize, Default)]
struct TextRuns {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 32>")]
    runs: Vec<TextRun>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TextRun {
    #[serde(default, deserialize_with = "bounded_string::<_, MAX_TEXT_BYTES>")]
    text: Option<String>,
    navigation_endpoint: Option<NavigationEndpoint>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct NavigationEndpoint {
    browse_endpoint: Option<BrowseEndpoint>,
    watch_endpoint: Option<WatchEndpoint>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct WatchEndpoint {
    watch_endpoint_music_supported_configs: Option<WatchMusicConfigs>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct WatchMusicConfigs {
    watch_endpoint_music_config: Option<WatchMusicConfig>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct WatchMusicConfig {
    #[serde(default, deserialize_with = "bounded_string::<_, 64>")]
    music_video_type: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BrowseEndpoint {
    browse_endpoint_context_supported_configs: Option<BrowseConfigs>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BrowseConfigs {
    browse_endpoint_context_music_config: Option<BrowseMusicConfig>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BrowseMusicConfig {
    #[serde(default, deserialize_with = "bounded_string::<_, 64>")]
    page_type: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BadgeEntry {
    music_inline_badge_renderer: Option<InlineBadgeRenderer>,
}

#[derive(Deserialize, Default)]
struct InlineBadgeRenderer {
    icon: Option<BadgeIcon>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BadgeIcon {
    #[serde(default, deserialize_with = "bounded_string::<_, 64>")]
    icon_type: Option<String>,
}

fn parse_duration_ms(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    let mut parts_count = 0usize;
    let mut total: u64 = 0;
    for p in trimmed.split(':') {
        parts_count += 1;
        if parts_count > 3 {
            return None;
        }
        let n: u64 = p.parse().ok()?;
        total = total.checked_mul(60)?.checked_add(n)?;
    }
    if parts_count < 2 {
        return None;
    }
    total.checked_mul(1000)
}

fn contains_ascii_word(haystack_lower: &str, needle: &str) -> bool {
    for (idx, _) in haystack_lower.match_indices(needle) {
        let before_ok = idx == 0 || !haystack_lower.as_bytes()[idx - 1].is_ascii_alphanumeric();
        let after_idx = idx + needle.len();
        let after_ok = after_idx == haystack_lower.len()
            || !haystack_lower.as_bytes()[after_idx].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn has_live_cue(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    contains_ascii_word(&lower, "live")
        || lower.contains("en vivo")
        || lower.contains("ao vivo")
        || lower.contains("en directo")
        || lower.contains("en direct")
        || lower.contains("dal vivo")
        || contains_ascii_word(&lower, "unplugged")
}

fn extract_edition_hints(
    title: &str,
    explicit_badge: bool,
    is_video: bool,
    source_label: Option<&str>,
) -> EditionHints {
    let mut hints = EditionHints::default();
    if explicit_badge {
        hints.explicit = Some(true);
    }
    if is_video {
        hints.music_video = Some(true);
    }

    let lower = title.to_ascii_lowercase();

    if has_live_cue(title) {
        hints.live = Some(true);
    }
    if contains_ascii_word(&lower, "remix") || contains_ascii_word(&lower, "rmx") {
        hints.remix = Some(true);
    }
    if lower.contains("remaster") {
        hints.remaster = Some(true);
    }
    if contains_ascii_word(&lower, "acoustic") || contains_ascii_word(&lower, "unplugged") {
        hints.acoustic = Some(true);
    }
    if contains_ascii_word(&lower, "instrumental") || contains_ascii_word(&lower, "karaoke") {
        hints.instrumental = Some(true);
    }
    if lower.contains("radio edit") || lower.contains("single edit") {
        hints.radio_edit = Some(true);
    }
    if contains_ascii_word(&lower, "clean") || contains_ascii_word(&lower, "censored") {
        hints.clean = Some(true);
    }
    if contains_ascii_word(&lower, "explicit") {
        hints.explicit = Some(true);
    }

    if let Some(label) = source_label {
        hints.labels.push(label.to_string());
    }

    // Collect parenthetical / bracketed edition labels (e.g. "(2011 Remaster)", "[Live]")
    for (open, close) in [('(', ')'), ('[', ']')] {
        let mut rest = title;
        while let Some(start) = rest.find(open) {
            let after = &rest[start + 1..];
            if let Some(end) = after.find(close) {
                let label = after[..end].trim();
                if !label.is_empty()
                    && label.len() <= 80
                    && !hints.labels.iter().any(|l| l == label)
                {
                    hints.labels.push(label.to_string());
                }
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
    }

    hints
}

const TARGET_ARTWORK_PX: u32 = 1200;

const GOOGLE_ARTWORK_HOSTS: [&str; 3] = [
    "https://lh3.googleusercontent.com/",
    "https://yt3.googleusercontent.com/",
    "https://yt3.ggpht.com/",
];

/// Normalizes Google CDN artwork URLs (`lh3.googleusercontent.com`,
/// `yt3.googleusercontent.com`, `yt3.ggpht.com`) up to 1200x1200 while
/// preserving portrait smart-crop (`-p-`), avatar flags (`=s1200-c-k-...`),
/// and existing >= 1200px dimensions (never downscaling banners). Other valid
/// HTTPS thumbnail URLs (such as `i.ytimg.com`) are returned intact.
fn normalize_artwork_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") || trimmed.len() > MAX_URL_BYTES {
        return None;
    }
    for prefix in GOOGLE_ARTWORK_HOSTS {
        let Some(rest) = trimmed.strip_prefix(prefix) else {
            continue;
        };
        let Some((base, params)) = rest.rsplit_once('=') else {
            break;
        };
        if base.is_empty()
            || !params
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            break;
        }
        if params.starts_with('w') {
            let mut max_dim: u32 = 0;
            let mut smart_crop = false;
            for token in params.split('-') {
                if token == "p" {
                    smart_crop = true;
                } else if let Some(val) =
                    token.strip_prefix('w').or_else(|| token.strip_prefix('h'))
                {
                    if let Ok(n) = val.parse::<u32>() {
                        max_dim = max_dim.max(n);
                    }
                }
            }
            if max_dim >= TARGET_ARTWORK_PX {
                return Some(trimmed.to_string());
            }
            let normalized = if smart_crop {
                format!("{prefix}{base}=w{TARGET_ARTWORK_PX}-h{TARGET_ARTWORK_PX}-p-l90-rj")
            } else {
                format!("{prefix}{base}=w{TARGET_ARTWORK_PX}-h{TARGET_ARTWORK_PX}-l90-rj")
            };
            return Some(normalized);
        }
        if let Some(after_s) = params.strip_prefix('s') {
            let digits_end = after_s.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits_end > 0 {
                if let Ok(n) = after_s[..digits_end].parse::<u32>() {
                    if n >= TARGET_ARTWORK_PX {
                        return Some(trimmed.to_string());
                    }
                    let tail = &after_s[digits_end..];
                    return Some(format!("{prefix}{base}=s{TARGET_ARTWORK_PX}{tail}"));
                }
            }
        }
        break;
    }
    Some(trimmed.to_string())
}

fn extract_artwork_url(thumb: Option<&MusicThumbnail>) -> Option<String> {
    let thumbs = thumb?
        .music_thumbnail_renderer
        .as_ref()?
        .thumbnail
        .as_ref()?
        .thumbnails
        .as_slice();
    let best = thumbs
        .iter()
        .filter(|t| {
            t.url
                .as_deref()
                .is_some_and(|u| u.trim().starts_with("https://"))
        })
        .max_by_key(|t| {
            let w = t.width.unwrap_or(0);
            let h = t.height.unwrap_or(0);
            let is_square = u8::from(w > 0 && w == h);
            (is_square, u64::from(w).saturating_mul(u64::from(h)))
        })?;
    normalize_artwork_url(best.url.as_deref()?)
}

fn parse_music_item(item: MusicListItem, kind: SearchKind) -> Option<TrackCandidate> {
    let artwork_url = extract_artwork_url(item.thumbnail.as_ref());
    let provider_id = item
        .playlist_item_data?
        .video_id
        .filter(|s| is_video_id(s))?;
    let mut cols = item.flex_columns.into_iter();
    let title_run = cols
        .next()
        .and_then(|c| c.music_responsive_list_item_flex_column_renderer)
        .and_then(|r| r.text)
        .and_then(|t| t.runs.into_iter().next())?;
    let title = title_run
        .text
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.len() <= MAX_TEXT_BYTES)?;
    let music_video_type = title_run
        .navigation_endpoint
        .and_then(|n| n.watch_endpoint)
        .and_then(|w| w.watch_endpoint_music_supported_configs)
        .and_then(|c| c.watch_endpoint_music_config)
        .and_then(|m| m.music_video_type);

    // Videos also lists user uploads, even when their titles claim to be official.
    if kind == SearchKind::Videos
        && !matches!(
            music_video_type.as_deref(),
            Some(
                "MUSIC_VIDEO_TYPE_OMV"
                    | "MUSIC_VIDEO_TYPE_ATV"
                    | "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC"
            )
        )
    {
        return None;
    }

    let mut artists = Vec::new();
    let mut album: Option<String> = None;
    let mut duration_ms: Option<u64> = None;
    let mut is_video = matches!(music_video_type.as_deref(), Some("MUSIC_VIDEO_TYPE_OMV"));

    if let Some(runs) = cols
        .next()
        .and_then(|c| c.music_responsive_list_item_flex_column_renderer)
        .and_then(|r| r.text)
        .map(|t| t.runs)
    {
        for run in runs {
            let text = match run.text.as_deref() {
                Some(t) => t.trim(),
                None => continue,
            };
            if text.is_empty()
                || text.len() > MAX_TEXT_BYTES
                || matches!(text, "•" | "&" | "," | "Song")
            {
                continue;
            }
            if text == "Video" {
                is_video = true;
                continue;
            }
            if let Some(ms) = parse_duration_ms(text) {
                duration_ms = Some(ms);
                continue;
            }
            let page_type = run
                .navigation_endpoint
                .as_ref()
                .and_then(|n| n.browse_endpoint.as_ref())
                .and_then(|b| b.browse_endpoint_context_supported_configs.as_ref())
                .and_then(|c| c.browse_endpoint_context_music_config.as_ref())
                .and_then(|m| m.page_type.as_deref());

            match page_type {
                Some("MUSIC_PAGE_TYPE_ARTIST") if artists.len() < MAX_ARTISTS => {
                    artists.push(text.to_string());
                }
                Some("MUSIC_PAGE_TYPE_ALBUM") => {
                    if album.is_none() {
                        album = Some(text.to_string());
                    }
                }
                None if kind == SearchKind::Songs
                    && artists.is_empty()
                    && !text.contains("plays")
                    && !text.contains("views") =>
                {
                    artists.push(text.to_string());
                }
                _ => {}
            }
        }
    }

    let explicit_badge = item.badges.iter().any(|b| {
        b.music_inline_badge_renderer
            .as_ref()
            .and_then(|r| r.icon.as_ref())
            .and_then(|i| i.icon_type.as_deref())
            == Some("MUSIC_EXPLICIT_BADGE")
    });

    let source_label = if is_video {
        None
    } else {
        match music_video_type.as_deref() {
            Some("MUSIC_VIDEO_TYPE_ATV") => Some("art_track"),
            Some("MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC") => Some("official_audio"),
            Some("MUSIC_VIDEO_TYPE_UGC") | Some("MUSIC_VIDEO_TYPE_OMV") => None,
            // When InnerTube omits watchEndpoint (e.g. minimal/legacy fixtures), a song-shelf item
            // backed by a MUSIC_PAGE_TYPE_ALBUM link is an Art Track.
            None if album.is_some() => Some("art_track"),
            _ => None,
        }
    };

    let mut edition_hints = extract_edition_hints(&title, explicit_badge, is_video, source_label);
    if kind == SearchKind::Videos && music_video_type.as_deref() == Some("MUSIC_VIDEO_TYPE_OMV") {
        edition_hints.labels.push("official_clip".to_string());
    }

    Some(TrackCandidate {
        provider_id,
        title,
        artists,
        album,
        duration_ms,
        isrc: None,
        artwork_url,
        edition_hints,
    })
}

/// YouTube video IDs: 11 chars of the URL-safe base64 alphabet.
fn is_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn innertube_search(
    query: &str,
    limit: usize,
    locale: Option<&str>,
    gl: &str,
    kind: SearchKind,
) -> Result<Vec<TrackCandidate>, ContractError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(ContractError::unsupported("Search query must not be empty"));
    }
    check_len("query", trimmed, MAX_QUERY_BYTES)?;
    let limit = limit.clamp(1, 50);
    let hl = locale
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 16
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .unwrap_or("en");
    let gl = if gl.len() == 2 && gl.bytes().all(|b| b.is_ascii_uppercase()) {
        gl
    } else {
        "US"
    };

    let payload = SearchRequest {
        context: SearchContext {
            client: WebRemixClient {
                client_name: "WEB_REMIX",
                client_version: WEB_REMIX_VERSION,
                hl,
                gl,
            },
        },
        query: trimmed,
        params: match kind {
            SearchKind::Songs => SONG_SEARCH_PARAMS,
            SearchKind::Videos => VIDEO_SEARCH_PARAMS,
        },
    };
    let body_str = serde_json::to_string(&payload)
        .map_err(|e| ContractError::transient(format!("Failed to encode search request: {e}")))?;

    let req = HttpRequest::new("https://music.youtube.com/youtubei/v1/search?prettyPrint=false")
        .with_method("POST")
        .with_header("Content-Type", "application/json")
        .with_header("Origin", "https://music.youtube.com")
        .with_header("X-Youtube-Client-Name", "67")
        .with_header("X-Youtube-Client-Version", WEB_REMIX_VERSION)
        .with_header("X-Goog-FieldMask", SEARCH_FIELD_MASK)
        .with_header("User-Agent", SAFARI_UA);

    let resp = send_http(&req, Some(body_str), "HTTP error during search")?;
    map_http_status(resp.status_code, &resp.headers, "search")?;

    parse_search_response(&resp.body, limit, kind)
}

fn parse_search_response(
    body: &[u8],
    limit: usize,
    kind: SearchKind,
) -> Result<Vec<TrackCandidate>, ContractError> {
    if body.len() > MAX_SEARCH_RESPONSE_BYTES {
        return Err(ContractError::malformed("SEARCH_TOO_LARGE"));
    }
    let parsed: InnerTubeSearchResponse =
        serde_json::from_slice(body).map_err(|_| ContractError::malformed("SEARCH_DECODE"))?;

    // A missing results container is a changed/malformed response, not an empty search.
    let tabs = parsed
        .contents
        .and_then(|c| c.tabbed_search_results_renderer)
        .map(|t| t.tabs)
        .ok_or_else(|| ContractError::malformed("SEARCH_MALFORMED"))?;

    // Explicit empty shape: a tab whose sectionListRenderer has no contents (or no music shelf).
    // Missing tab/content/sectionListRenderer levels are a changed response, not "no results".
    if tabs.is_empty() {
        return Err(ContractError::malformed("SEARCH_MALFORMED"));
    }
    let mut out = Vec::new();

    'outer: for tab in tabs {
        let sections = tab
            .tab_renderer
            .and_then(|r| r.content)
            .and_then(|c| c.section_list_renderer)
            .map(|s| s.contents)
            .ok_or_else(|| ContractError::malformed("SEARCH_MALFORMED"))?;
        for section in sections {
            let items = section
                .music_shelf_renderer
                .map(|s| s.contents)
                .unwrap_or_default();
            for item in items {
                if let Some(renderer) = item.music_responsive_list_item_renderer {
                    if let Some(cand) = parse_music_item(renderer, kind) {
                        out.push(cand);
                        if out.len() >= limit {
                            break 'outer;
                        }
                    }
                }
            }
        }
    }

    Ok(out)
}

// --- Typed InnerTube Player Request & Response ---

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlayerRequest<'a> {
    video_id: &'a str,
    racy_check_ok: bool,
    content_check_ok: bool,
    context: PlayerContext<'a>,
}

#[derive(Serialize)]
struct PlayerContext<'a> {
    client: PlayerClient<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlayerClient<'a> {
    client_name: &'static str,
    client_version: &'static str,
    device_make: &'static str,
    device_model: &'static str,
    os_name: &'static str,
    os_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    android_sdk_version: Option<u32>,
    hl: &'static str,
    gl: &'static str,
    visitor_data: &'a str,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct InnerTubePlayerResponse {
    playability_status: Option<PlayabilityStatus>,
    streaming_data: Option<StreamingData>,
}

#[derive(Deserialize, Default)]
struct PlayabilityStatus {
    #[serde(default, deserialize_with = "bounded_string::<_, 32>")]
    status: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct StreamingData {
    #[serde(default, deserialize_with = "deserialize_audio_formats")]
    adaptive_formats: Vec<AdaptiveFormat>,
}

struct AdaptiveFormat {
    itag: Option<u64>,
    url: String,
    mime_type: String,
    bitrate: Option<u64>,
    content_length: Option<u64>,
}

struct FormatScratch {
    itag: Option<u64>,
    url: String,
    has_url: bool,
    url_over_cap: bool,
    mime_type: String,
    has_mime: bool,
    mime_over_cap: bool,
    bitrate: Option<u64>,
    content_length: Option<u64>,
}

impl FormatScratch {
    fn new() -> Self {
        Self {
            itag: None,
            url: String::new(),
            has_url: false,
            url_over_cap: false,
            mime_type: String::new(),
            has_mime: false,
            mime_over_cap: false,
            bitrate: None,
            content_length: None,
        }
    }

    fn reset(&mut self) {
        self.itag = None;
        self.url.clear();
        self.has_url = false;
        self.url_over_cap = false;
        self.mime_type.clear();
        self.has_mime = false;
        self.mime_over_cap = false;
        self.bitrate = None;
        self.content_length = None;
    }
}

struct OptU64Str(Option<u64>);
impl<'de> Deserialize<'de> for OptU64Str {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptU64Str;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an optional numeric string")
            }
            fn visit_str<E>(self, s: &str) -> Result<OptU64Str, E> {
                Ok(OptU64Str(
                    (s.len() <= 20).then(|| s.parse::<u64>().ok()).flatten(),
                ))
            }
            fn visit_none<E>(self) -> Result<OptU64Str, E> {
                Ok(OptU64Str(None))
            }
            fn visit_unit<E>(self) -> Result<OptU64Str, E> {
                Ok(OptU64Str(None))
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<OptU64Str, D2::Error> {
                d.deserialize_str(self)
            }
        }
        d.deserialize_option(V)
    }
}

struct FormatEntrySeed<'a>(&'a mut FormatScratch);
impl<'de> DeserializeSeed<'de> for FormatEntrySeed<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut FormatScratch);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an adaptiveFormat object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while let Some(key) = map.next_key::<&str>()? {
                    match key {
                        "itag" => self.0.itag = map.next_value()?,
                        "bitrate" => self.0.bitrate = map.next_value()?,
                        "url" => map.next_value_seed(BoundedStrSeed::<MAX_URL_BYTES> {
                            buf: &mut self.0.url,
                            present: &mut self.0.has_url,
                            over_cap: &mut self.0.url_over_cap,
                        })?,
                        "mimeType" => map.next_value_seed(BoundedStrSeed::<128> {
                            buf: &mut self.0.mime_type,
                            present: &mut self.0.has_mime,
                            over_cap: &mut self.0.mime_over_cap,
                        })?,
                        "contentLength" => self.0.content_length = map.next_value::<OptU64Str>()?.0,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(())
            }
        }
        d.deserialize_map(V(self.0))
    }
}

fn deserialize_audio_formats<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Vec<AdaptiveFormat>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Vec<AdaptiveFormat>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an adaptiveFormats array")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<AdaptiveFormat>, A::Error> {
            let mut out = Vec::new();
            let mut scratch = FormatScratch::new();
            let mut seen = 0usize;
            while seen < 64 {
                scratch.reset();
                match seq.next_element_seed(FormatEntrySeed(&mut scratch))? {
                    Some(()) => {
                        seen += 1;
                        if !scratch.mime_over_cap
                            && scratch.has_mime
                            && scratch.mime_type.starts_with("audio/")
                            && !scratch.url_over_cap
                            && scratch.has_url
                            && scratch.url.starts_with("https://")
                        {
                            out.push(AdaptiveFormat {
                                itag: scratch.itag,
                                url: scratch.url.clone(),
                                mime_type: scratch.mime_type.clone(),
                                bitrate: scratch.bitrate,
                                content_length: scratch.content_length,
                            });
                        }
                    }
                    None => return Ok(out),
                }
            }
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(out)
        }
    }
    d.deserialize_seq(V)
}

fn parse_expiry_ms(url: &str) -> Option<u64> {
    for part in url.split(['?', '&']) {
        if let Some(val) = part.strip_prefix("expire=") {
            if let Ok(secs) = val.parse::<u64>() {
                return secs.checked_mul(1000);
            }
        }
    }
    None
}

fn split_mime_and_codec(raw: &str) -> (String, Option<String>) {
    let mut parts = raw.split(';');
    let mime = parts.next().unwrap_or(raw).trim().to_string();
    let mut codec = None;
    for part in parts {
        let p = part.trim();
        if let Some(val) = p.strip_prefix("codecs=") {
            let cleaned = val.trim().trim_matches('"').trim();
            if !cleaned.is_empty() {
                codec = Some(cleaned.to_string());
            }
        }
    }
    (mime, codec)
}

#[derive(Clone, Copy, PartialEq)]
enum Client {
    VisionOs,
    AndroidVr,
}

impl Client {
    fn parse(name: &str) -> Result<Self, ContractError> {
        match name.to_ascii_uppercase().as_str() {
            "VISIONOS" => Ok(Self::VisionOs),
            "ANDROID_VR" => Ok(Self::AndroidVr),
            _ => Err(ContractError::unsupported(
                "Unsupported preferredClient; expected VISIONOS or ANDROID_VR",
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::VisionOs => "VISIONOS",
            Self::AndroidVr => "ANDROID_VR",
        }
    }
}

/// One /player attempt. If a cached visitorData is rejected with LOGIN_REQUIRED or HTTP 400/403
/// it is refreshed once and the request retried.
fn should_refresh_visitor_data(err: &ContractError, cached: bool) -> bool {
    cached
        && matches!(
            err.provider_code.as_deref(),
            Some("LOGIN_REQUIRED" | "HTTP_400" | "HTTP_403")
        )
}

fn resolve_with_ops<G, F, P>(
    video_id: &str,
    client: Client,
    mut get_vd: G,
    mut forget_vd: F,
    mut player_fn: P,
) -> Result<ResolveOutput, ContractError>
where
    G: FnMut() -> Result<(String, bool), ContractError>,
    F: FnMut(),
    P: FnMut(&str, Client, &str) -> Result<ResolveOutput, ContractError>,
{
    let (vd, cached) = get_vd()?;
    match player_fn(video_id, client, &vd) {
        Err(ref e) if should_refresh_visitor_data(e, cached) => {
            forget_vd();
            let (fresh, _) = get_vd()?;
            player_fn(video_id, client, &fresh)
        }
        other => other,
    }
}

fn resolve_with_client(video_id: &str, client: Client) -> Result<ResolveOutput, ContractError> {
    resolve_with_ops(
        video_id,
        client,
        get_visitor_data,
        forget_visitor_data,
        player_request,
    )
}

fn player_request(
    video_id: &str,
    client: Client,
    vd: &str,
) -> Result<ResolveOutput, ContractError> {
    let client_name = client.name();
    let (client, client_id, client_ver, ua) = match client {
        Client::AndroidVr => (
            PlayerClient {
                client_name: "ANDROID_VR",
                client_version: "1.65.10",
                device_make: "Oculus",
                device_model: "Quest 3",
                os_name: "Android",
                os_version: "12L",
                android_sdk_version: Some(32),
                hl: "en",
                gl: "US",
                visitor_data: vd,
            },
            "28",
            "1.65.10",
            ANDROID_VR_UA,
        ),
        Client::VisionOs => (
            PlayerClient {
                client_name: "VISIONOS",
                client_version: "1.02",
                device_make: "Apple",
                device_model: "RealityDevice17,1",
                os_name: "visionOS",
                os_version: "26.5.23O471",
                android_sdk_version: None,
                hl: "en",
                gl: "US",
                visitor_data: vd,
            },
            "101",
            "1.02",
            SAFARI_UA,
        ),
    };

    let payload = PlayerRequest {
        video_id,
        racy_check_ok: true,
        content_check_ok: true,
        context: PlayerContext { client },
    };
    let body_str = serde_json::to_string(&payload)
        .map_err(|e| ContractError::transient(format!("Failed to encode player request: {e}")))?;

    let req = HttpRequest::new("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
        .with_method("POST")
        .with_header("Content-Type", "application/json")
        .with_header("X-Youtube-Client-Name", client_id)
        .with_header("X-Youtube-Client-Version", client_ver)
        .with_header("X-Goog-Visitor-Id", vd)
        .with_header("X-Goog-FieldMask", PLAYER_FIELD_MASK)
        .with_header("User-Agent", ua);

    let resp = send_http(&req, Some(body_str), "HTTP error during resolve")?;
    map_http_status(resp.status_code, &resp.headers, "player")?;

    parse_player_response(&resp.body, client_name, video_id)
}

fn parse_player_response(
    body: &[u8],
    client_name: &str,
    video_id: &str,
) -> Result<ResolveOutput, ContractError> {
    if body.len() > MAX_PLAYER_RESPONSE_BYTES {
        return Err(ContractError::malformed("PLAYER_TOO_LARGE"));
    }
    let parsed: InnerTubePlayerResponse =
        serde_json::from_slice(body).map_err(|_| ContractError::malformed("PLAYER_DECODE"))?;

    // Streams are used only under an explicit OK status; anything else is mapped by status.
    let status = parsed
        .playability_status
        .and_then(|p| p.status)
        .ok_or_else(|| ContractError::malformed("PLAYER_MALFORMED"))?;
    if status != "OK" {
        // Upstream reason text is not echoed; the status is kept as the provider code.
        let code =
            if status.len() <= 32 && status.bytes().all(|b| b.is_ascii_uppercase() || b == b'_') {
                status.as_str()
            } else {
                "UNKNOWN_STATUS"
            };
        let msg = format!("Track not playable via {client_name}");
        return Err(match code {
            "ERROR" => ContractError::no_match(msg),
            _ => ContractError::unavailable(msg),
        }
        .with_provider_code(code));
    }

    let mut streams: Vec<Stream> = Vec::new();
    if let Some(sd) = parsed.streaming_data {
        for f in sd.adaptive_formats {
            let (mime, codec) = split_mime_and_codec(&f.mime_type);
            let expires_at = parse_expiry_ms(&f.url);
            streams.push(Stream {
                url: f.url,
                mime,
                codec,
                bitrate: f.bitrate,
                expires_at,
                content_length: f.content_length,
                itag: f.itag,
                is_progressive: Some(true),
            });
        }
    }

    if streams.is_empty() {
        return Err(ContractError::unavailable(format!(
            "No direct audio streams via {client_name}"
        ))
        .with_provider_code("NO_DIRECT_STREAMS"));
    }

    // Sort highest bitrate first; prefer webm/opus on equal bitrate.
    streams.sort_by(|a, b| {
        b.bitrate
            .unwrap_or(0)
            .cmp(&a.bitrate.unwrap_or(0))
            .then_with(|| {
                let a_opus = a.mime == "audio/webm";
                let b_opus = b.mime == "audio/webm";
                b_opus.cmp(&a_opus)
            })
    });

    Ok(ResolveOutput {
        provider_id: video_id.to_string(),
        streams,
        client_used: Some(client_name.to_string()),
    })
}

// --- Candidate Search Plausibility & Bounded Fallbacks ---

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchSpec {
    query: String,
    hl: &'static str,
    gl: &'static str,
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].trim_end()
}

fn fold_char(c: char) -> Option<char> {
    // Strip Arabic diacritics (harakat) and tatweel.
    if matches!(c, '\u{0640}' | '\u{064B}'..='\u{065F}' | '\u{0670}') {
        return None;
    }
    let mapped = match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'a',
        'ç' | 'Ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'Ê' | 'Ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'Ì' | 'Í' | 'Î' | 'Ï' => 'i',
        'ñ' | 'Ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => 'o',
        'ù' | 'ú' | 'û' | 'ü' | 'Ù' | 'Ú' | 'Û' | 'Ü' => 'u',
        'ý' | 'ÿ' | 'Ý' => 'y',
        'أ' | 'إ' | 'آ' | 'ٱ' => 'ا',
        'ة' => 'ه',
        'ى' => 'ي',
        _ => return Some(c),
    };
    Some(mapped)
}

fn normalize_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        let Some(fc) = fold_char(ch) else {
            continue;
        };
        for lc in fc.to_lowercase() {
            if lc.is_alphanumeric() {
                out.push(lc);
                prev_space = false;
            } else if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        }
    }
    out.trim_end().to_string()
}

fn strip_parentheticals(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    for ch in s.chars() {
        match ch {
            '(' | '（' => depth_paren += 1,
            ')' | '）' => depth_paren = depth_paren.saturating_sub(1),
            '[' | '【' => depth_bracket += 1,
            ']' | '】' => depth_bracket = depth_bracket.saturating_sub(1),
            _ if depth_paren == 0 && depth_bracket == 0 => out.push(ch),
            _ => {}
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        s.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_cjk_or_kana(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}'
    )
}

fn is_hangul(c: char) -> bool {
    matches!(
        c,
        '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' | '\u{AC00}'..='\u{D7AF}'
    )
}

fn is_arabic(c: char) -> bool {
    matches!(c, '\u{0600}'..='\u{06FF}')
}

fn is_cyrillic(c: char) -> bool {
    matches!(c, '\u{0400}'..='\u{04FF}')
}

fn has_non_latin_script(s: &str) -> bool {
    s.chars().any(|c| {
        is_cjk_or_kana(c)
            || is_hangul(c)
            || is_arabic(c)
            || is_cyrillic(c)
            || matches!(
                c,
                '\u{0370}'..='\u{03FF}' | '\u{0900}'..='\u{097F}' | '\u{0E00}'..='\u{0E7F}'
            )
    })
}

fn normalize_isrc(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.len() != 12 {
        return None;
    }
    let upper = s.to_ascii_uppercase();
    let b = upper.as_bytes();
    if b[0..2].iter().all(|c| c.is_ascii_uppercase())
        && b[2..5].iter().all(|c| c.is_ascii_alphanumeric())
        && b[5..12].iter().all(|c| c.is_ascii_digit())
    {
        Some(upper)
    } else {
        None
    }
}

fn infer_regional_locale(input: &CandidatesInput) -> Option<(&'static str, &'static str)> {
    let isrc = normalize_isrc(input.isrc.as_deref());
    let isrc_cc = isrc.as_deref().map(|s| &s[0..2]);

    // 1. Non-Latin script detection on title, artists, and album.
    let mut has_kana = false;
    let mut has_han = false;
    let mut has_hangul_ch = false;
    let mut has_arabic_ch = false;
    let mut has_cyrillic_ch = false;
    let mut has_greek = false;
    let mut has_thai = false;
    let mut has_devanagari = false;

    let mut scan = |s: &str| {
        for c in s.chars() {
            match c {
                '\u{3040}'..='\u{30FF}' => has_kana = true,
                '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' => has_han = true,
                '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' | '\u{AC00}'..='\u{D7AF}' => {
                    has_hangul_ch = true
                }
                '\u{0600}'..='\u{06FF}' => has_arabic_ch = true,
                '\u{0400}'..='\u{04FF}' => has_cyrillic_ch = true,
                '\u{0370}'..='\u{03FF}' => has_greek = true,
                '\u{0E00}'..='\u{0E7F}' => has_thai = true,
                '\u{0900}'..='\u{097F}' => has_devanagari = true,
                _ => {}
            }
        }
    };
    scan(&input.title);
    for a in &input.artists {
        scan(a);
    }
    if let Some(alb) = input.album.as_deref() {
        scan(alb);
    }

    if has_kana {
        return Some(("ja", "JP"));
    }
    if has_hangul_ch {
        return Some(("ko", "KR"));
    }
    if has_han {
        return match isrc_cc {
            Some("TW") => Some(("zh-TW", "TW")),
            Some("HK") => Some(("zh-HK", "HK")),
            Some("CN") => Some(("zh-CN", "HK")),
            _ => Some(("ja", "JP")),
        };
    }
    if has_arabic_ch {
        return Some(("ar", "EG"));
    }
    if has_cyrillic_ch {
        return if isrc_cc == Some("UA") {
            Some(("uk", "UA"))
        } else {
            Some(("ru", "RU"))
        };
    }
    if has_greek {
        return Some(("el", "GR"));
    }
    if has_thai {
        return Some(("th", "TH"));
    }
    if has_devanagari {
        return Some(("hi", "IN"));
    }

    // 2. ISRC country prefix (ISO 3166-1 alpha-2, skipping US since primary already uses US).
    match isrc_cc? {
        "JP" => Some(("ja", "JP")),
        "KR" => Some(("ko", "KR")),
        "FR" => Some(("fr", "FR")),
        "DE" => Some(("de", "DE")),
        "BR" => Some(("pt", "BR")),
        "ES" => Some(("es", "ES")),
        "MX" => Some(("es", "MX")),
        "AR" => Some(("es", "AR")),
        "CO" => Some(("es", "CO")),
        "IT" => Some(("it", "IT")),
        "EG" => Some(("ar", "EG")),
        "TR" => Some(("tr", "TR")),
        "PL" => Some(("pl", "PL")),
        "NL" => Some(("nl", "NL")),
        "SE" => Some(("sv", "SE")),
        "IN" => Some(("hi", "IN")),
        "TW" => Some(("zh-TW", "TW")),
        "HK" => Some(("zh-HK", "HK")),
        "NG" => Some(("en", "NG")),
        "ZA" => Some(("en", "ZA")),
        "GB" | "UK" => Some(("en", "GB")),
        _ => None,
    }
}

fn is_karaoke_or_cover_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("karaoke")
        || text.contains("カラオケ")
        || lower.contains("originally performed by")
        || lower.contains("in the style of")
        || lower.contains("tribute to")
}

fn tokens_of(norm: &str) -> Vec<&str> {
    let long: Vec<&str> = norm
        .split_whitespace()
        .filter(|t| t.chars().count() >= 2)
        .collect();
    if long.is_empty() {
        norm.split_whitespace().collect()
    } else {
        long
    }
}

fn distinctive_album_tokens(album: &str, title: &str) -> Vec<String> {
    const GENERIC: &[&str] = &[
        "live",
        "en",
        "vivo",
        "ao",
        "directo",
        "direct",
        "dal",
        "at",
        "from",
        "in",
        "on",
        "of",
        "the",
        "and",
        "de",
        "la",
        "el",
        "del",
        "vol",
        "volume",
        "remaster",
        "remastered",
        "deluxe",
        "edition",
        "album",
        "version",
        "single",
        "ep",
        "tour",
        "concert",
        "unplugged",
        "greatest",
        "hits",
        "best",
        "collection",
        "anthology",
        "essential",
    ];
    let title_norm = normalize_simple(&strip_parentheticals(title));
    let title_tokens: Vec<&str> = title_norm.split_whitespace().collect();
    let alb_norm = normalize_simple(&strip_parentheticals(album));
    alb_norm
        .split_whitespace()
        .filter(|t| {
            t.chars().count() >= 3
                && !GENERIC.contains(t)
                && !title_tokens.contains(t)
                && !t.chars().all(|c| c.is_ascii_digit())
        })
        .map(str::to_string)
        .collect()
}

struct NormalizedTarget {
    title_norm: String,
    title_base_norm: String,
    title_base_cjk: Vec<char>,
    title_base_tokens: Vec<String>,
    karaoke_or_cover: bool,
    duration_ms: Option<u64>,
    primary_artist_norm: String,
    primary_artist_tokens: Vec<String>,
    secondary_artists: Vec<(String, Vec<String>)>,
    target_is_live: bool,
    distinct_album_tokens: Vec<String>,
}

impl NormalizedTarget {
    fn new(input: &CandidatesInput) -> Self {
        let title_norm = normalize_simple(&input.title);
        let title_base_norm = normalize_simple(&strip_parentheticals(&input.title));
        let title_base_cjk = title_base_norm
            .chars()
            .filter(|&c| is_cjk_or_kana(c))
            .collect();
        let title_base_tokens = tokens_of(&title_base_norm)
            .into_iter()
            .map(str::to_string)
            .collect();
        let primary_artist_norm = input
            .artists
            .first()
            .map(|s| normalize_simple(s))
            .unwrap_or_default();
        let primary_artist_tokens = tokens_of(&primary_artist_norm)
            .into_iter()
            .map(str::to_string)
            .collect();
        let secondary_artists = input
            .artists
            .iter()
            .skip(1)
            .map(|a| {
                let norm = normalize_simple(a);
                let toks = tokens_of(&norm).into_iter().map(str::to_string).collect();
                (norm, toks)
            })
            .collect();
        let target_is_live =
            has_live_cue(&input.title) || input.album.as_deref().is_some_and(has_live_cue);
        let distinct_album_tokens = if target_is_live {
            input
                .album
                .as_deref()
                .map(|alb| distinctive_album_tokens(alb, &input.title))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Self {
            title_norm,
            title_base_norm,
            title_base_cjk,
            title_base_tokens,
            karaoke_or_cover: is_karaoke_or_cover_text(&input.title),
            duration_ms: input.duration_ms.filter(|&d| d > 0),
            primary_artist_norm,
            primary_artist_tokens,
            secondary_artists,
            target_is_live,
            distinct_album_tokens,
        }
    }
}

fn title_plausible_target(target: &NormalizedTarget, cand_title: &str) -> bool {
    let t_norm = &target.title_base_norm;
    let c_norm = normalize_simple(cand_title);
    if t_norm.is_empty() || c_norm.is_empty() {
        return false;
    }
    if t_norm == &c_norm {
        return true;
    }
    if t_norm.chars().count() >= 3 && c_norm.contains(t_norm.as_str()) {
        return true;
    }
    if c_norm.chars().count() >= 4 && t_norm.contains(&c_norm) {
        return true;
    }

    // CJK/Kana scripts have no word spaces; check non-ASCII character overlap.
    if !target.title_base_cjk.is_empty() {
        let matched = target
            .title_base_cjk
            .iter()
            .filter(|&&c| c_norm.contains(c))
            .count();
        return matched * 2 >= target.title_base_cjk.len();
    }

    if target.title_base_tokens.is_empty() {
        return false;
    }
    let c_tokens = tokens_of(&c_norm);
    let hits = target
        .title_base_tokens
        .iter()
        .filter(|tt| {
            c_tokens
                .iter()
                .any(|&ct| ct == tt.as_str() || (tt.len() >= 4 && ct.contains(tt.as_str())))
        })
        .count();
    hits * 2 >= target.title_base_tokens.len()
}

fn artist_norm_matches_haystack(
    a_norm: &str,
    a_tokens: &[String],
    haystack_norm: &str,
    h_tokens: &[&str],
) -> bool {
    if a_norm.is_empty() {
        return false;
    }
    if haystack_norm.contains(a_norm) {
        return true;
    }
    if a_tokens.is_empty() {
        return false;
    }
    let hits = a_tokens
        .iter()
        .filter(|at| {
            h_tokens
                .iter()
                .any(|&ht| ht == at.as_str() || (at.len() >= 4 && ht.contains(at.as_str())))
        })
        .count();
    hits * 2 >= a_tokens.len()
}

fn is_candidate_plausible_target(target: &NormalizedTarget, cand: &TrackCandidate) -> bool {
    // 1. Duration guard (mirrors host matcher's 15s reject ceiling).
    let duration_diff_ms = match (target.duration_ms, cand.duration_ms.filter(|&d| d > 0)) {
        (Some(t), Some(c)) => {
            let diff = t.abs_diff(c);
            if diff > 15_000 {
                return false;
            }
            Some(diff)
        }
        _ => None,
    };

    // 2. Reject obvious karaoke / tribute candidates unless requested.
    if !target.karaoke_or_cover && is_karaoke_or_cover_text(&cand.title) {
        return false;
    }

    // 3. Title overlap.
    if !title_plausible_target(target, &cand.title) {
        return false;
    }

    // 4. Artist overlap against candidate artists + title (for "feat. X").
    let mut artist_haystack = String::new();
    for a in &cand.artists {
        artist_haystack.push_str(a);
        artist_haystack.push(' ');
    }
    artist_haystack.push_str(&cand.title);
    let haystack_norm = normalize_simple(&artist_haystack);
    let h_tokens: Vec<&str> = haystack_norm.split_whitespace().collect();

    if !artist_norm_matches_haystack(
        &target.primary_artist_norm,
        &target.primary_artist_tokens,
        &haystack_norm,
        &h_tokens,
    ) {
        return false;
    }

    // For multi-artist targets (e.g. composer + performer or duets), if no secondary artist matches
    // and duration is noticeably off (> 4s), keep searching for the exact collaboration/performer.
    if !target.secondary_artists.is_empty() && duration_diff_ms.is_some_and(|d| d > 4_000) {
        let secondary_hit = target.secondary_artists.iter().any(|(norm, toks)| {
            artist_norm_matches_haystack(norm, toks, &haystack_norm, &h_tokens)
        });
        if !secondary_hit {
            return false;
        }
    }

    // 5. Live-concert album plausibility: if the target specifies a live concert album with
    // distinctive venue/concert tokens, require a live candidate sharing at least one of them.
    if target.target_is_live {
        let cand_is_live = cand.edition_hints.live == Some(true)
            || cand.album.as_deref().is_some_and(has_live_cue);
        if !cand_is_live {
            return false;
        }
        if !target.distinct_album_tokens.is_empty() {
            let cand_meta = format!("{} {}", cand.album.as_deref().unwrap_or(""), cand.title);
            let cand_meta_norm = normalize_simple(&cand_meta);
            if !target
                .distinct_album_tokens
                .iter()
                .any(|tok| cand_meta_norm.contains(tok.as_str()))
            {
                return false;
            }
        }
    }

    true
}

#[cfg(test)]
fn is_candidate_plausible(input: &CandidatesInput, cand: &TrackCandidate) -> bool {
    is_candidate_plausible_target(&NormalizedTarget::new(input), cand)
}

fn has_plausible_candidate(target: &NormalizedTarget, candidates: &[TrackCandidate]) -> bool {
    candidates
        .iter()
        .any(|c| is_candidate_plausible_target(target, c))
}

fn is_official_video_match_target(target: &NormalizedTarget, cand: &TrackCandidate) -> bool {
    matches!((target.duration_ms, cand.duration_ms), (Some(a), Some(b)) if a > 0 && b > 0 && a.abs_diff(b) <= 15_000)
        && matches_video_identity_target(target, cand)
        && is_candidate_plausible_target(target, cand)
}

#[cfg(test)]
fn is_official_video_match(input: &CandidatesInput, cand: &TrackCandidate) -> bool {
    is_official_video_match_target(&NormalizedTarget::new(input), cand)
}

fn is_official_clip(target: &NormalizedTarget, cand: &TrackCandidate) -> bool {
    cand.duration_ms.is_some_and(|ms| ms > 0)
        && cand
            .edition_hints
            .labels
            .iter()
            .any(|label| label == "official_clip")
        && matches_video_identity_target(target, cand)
}

fn matches_video_identity_target(target: &NormalizedTarget, cand: &TrackCandidate) -> bool {
    let artist = target.primary_artist_norm.as_str();
    if artist.is_empty() || !cand.artists.iter().any(|a| normalize_simple(a) == artist) {
        return false;
    }

    // Remove only upload decoration. Edition qualifiers (live, remix, etc.) and
    // sequel numbers must still agree with the catalog title.
    let undecorated = cand
        .title
        .split_once(" - ")
        .filter(|(prefix, _)| normalize_simple(prefix) == artist)
        .map_or(cand.title.as_str(), |(_, title)| title);
    let title = normalize_simple(undecorated);
    let matches_title = title == target.title_norm
        || [
            " official video",
            " official music video",
            " official audio",
            " clip officiel",
            " audio officiel",
        ]
        .iter()
        .any(|suffix| title.strip_suffix(suffix) == Some(target.title_norm.as_str()));
    !target.title_norm.is_empty() && matches_title
}

#[cfg(test)]
fn matches_video_identity(input: &CandidatesInput, cand: &TrackCandidate) -> bool {
    let Some(_) = input.artists.first() else {
        return false;
    };
    matches_video_identity_target(&NormalizedTarget::new(input), cand)
}

fn plan_fallback_searches(input: &CandidatesInput, primary: &SearchSpec) -> Vec<SearchSpec> {
    let title = input.title.trim();
    let primary_artist = input.artists.first().map(|a| a.trim()).unwrap_or("");
    let primary_norm = normalize_simple(primary_artist);

    let mut plan: Vec<SearchSpec> = Vec::new();
    let mut push_unique = |spec: SearchSpec| {
        if spec.query.is_empty() || spec == *primary || plan.contains(&spec) {
            return;
        }
        plan.push(spec);
    };

    // 1. ISRC exact-phrase query (highest precision when indexed by YTM).
    if let Some(isrc) = normalize_isrc(input.isrc.as_deref()) {
        push_unique(SearchSpec {
            query: format!("\"{isrc}\""),
            hl: "en",
            gl: "US",
        });
    }

    // Build the remaining candidate fallback specs.
    let secondary_artists: Vec<&str> = input
        .artists
        .iter()
        .skip(1)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && normalize_simple(s) != primary_norm)
        .collect();

    let secondary_spec = if !secondary_artists.is_empty() {
        let q = if secondary_artists.len() == 1 {
            format!("{primary_artist} {} {title}", secondary_artists[0])
        } else {
            let second = secondary_artists[0];
            let last = *secondary_artists.last().unwrap_or(&second);
            if normalize_simple(second) == normalize_simple(last) {
                format!("{second} {title}")
            } else {
                format!("{title} {second} {last}")
            }
        };
        Some(SearchSpec {
            query: truncate_utf8(&q, MAX_QUERY_BYTES).to_string(),
            hl: "en",
            gl: "US",
        })
    } else {
        None
    };

    let album_spec = input
        .album
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty() && normalize_simple(a) != normalize_simple(title))
        .map(|album| {
            let base = strip_parentheticals(title);
            let q = format!("{primary_artist} {base} {album}");
            SearchSpec {
                query: truncate_utf8(&q, MAX_QUERY_BYTES).to_string(),
                hl: "en",
                gl: "US",
            }
        });

    let locale_spec = infer_regional_locale(input).map(|(hl, gl)| SearchSpec {
        query: primary.query.clone(),
        hl,
        gl,
    });

    let target_is_live = has_live_cue(title) || input.album.as_deref().is_some_and(has_live_cue);

    // Order the non-ISRC fallbacks by the strongest signal on the target.
    let ordered: [Option<SearchSpec>; 3] = if target_is_live {
        [album_spec, secondary_spec, locale_spec]
    } else if has_non_latin_script(title) {
        [locale_spec, secondary_spec, album_spec]
    } else {
        [secondary_spec, locale_spec, album_spec]
    };

    for spec in ordered.into_iter().flatten() {
        push_unique(spec);
    }

    plan
}

fn merge_candidates(
    target: &NormalizedTarget,
    primary: Vec<TrackCandidate>,
    fallback_batches: Vec<Vec<TrackCandidate>>,
    limit: usize,
) -> Vec<TrackCandidate> {
    let limit = limit.clamp(1, 50);
    let mut out = Vec::with_capacity(limit);
    let mut seen: Vec<String> = Vec::with_capacity(limit);

    // Separate fallback hits (plausible or official clip) from remaining fallback candidates, then
    // round-robin interleave `[fallback_hits, primary, fallback_rest...]` so the plugin never
    // performs host-level matching eviction that crowds out primary or fallback candidates before
    // `limit` (CONTRACT.md §3).
    let mut fallback_hits = Vec::new();
    let mut fallback_rest_batches = Vec::with_capacity(fallback_batches.len());
    for batch in fallback_batches {
        let mut rest = Vec::new();
        for cand in batch {
            if is_candidate_plausible_target(target, &cand) || is_official_clip(target, &cand) {
                fallback_hits.push(cand);
            } else {
                rest.push(cand);
            }
        }
        if !rest.is_empty() {
            fallback_rest_batches.push(rest);
        }
    }

    let mut streams: Vec<std::vec::IntoIter<TrackCandidate>> = Vec::new();
    if !fallback_hits.is_empty() {
        streams.push(fallback_hits.into_iter());
    }
    if !primary.is_empty() {
        streams.push(primary.into_iter());
    }
    for rest in fallback_rest_batches {
        streams.push(rest.into_iter());
    }

    while out.len() < limit && !streams.is_empty() {
        let mut active = Vec::with_capacity(streams.len());
        for mut iter in streams {
            if out.len() >= limit {
                break;
            }
            let mut pushed = false;
            for cand in iter.by_ref() {
                if seen.iter().any(|id| id == &cand.provider_id) {
                    continue;
                }
                seen.push(cand.provider_id.clone());
                out.push(cand);
                pushed = true;
                break;
            }
            if pushed {
                active.push(iter);
            }
        }
        streams = active;
    }

    out
}

fn validate_candidates_input(
    input: &CandidatesInput,
) -> Result<(&str, &str, usize), ContractError> {
    let title = input.title.trim();
    let primary_artist = input.artists.first().map(|a| a.trim()).unwrap_or("");
    if title.is_empty() || primary_artist.is_empty() {
        return Err(ContractError::unsupported(
            "candidates requires non-empty title and at least one artist",
        ));
    }
    check_len("title", title, MAX_TEXT_BYTES)?;
    check_len("artist", primary_artist, MAX_TEXT_BYTES)?;
    let limit = check_limit(input.limit)?;
    Ok((title, primary_artist, limit))
}

fn run_candidates_with<F>(
    input: CandidatesInput,
    mut search_fn: F,
) -> Result<CandidatesOutput, ContractError>
where
    F: FnMut(
        &str,
        usize,
        Option<&str>,
        &str,
        SearchKind,
    ) -> Result<Vec<TrackCandidate>, ContractError>,
{
    let (title, primary_artist, limit) = validate_candidates_input(&input)?;
    let target = NormalizedTarget::new(&input);
    let primary_query =
        truncate_utf8(&format!("{primary_artist} {title}"), MAX_QUERY_BYTES).to_string();
    let primary_spec = SearchSpec {
        query: primary_query,
        hl: "en",
        gl: "US",
    };

    let (hl, gl) = infer_regional_locale(&input).unwrap_or((primary_spec.hl, primary_spec.gl));
    // Call #1: primary search.
    let primary_cands = search_fn(
        &primary_spec.query,
        limit,
        Some(primary_spec.hl),
        primary_spec.gl,
        SearchKind::Songs,
    )?;
    if has_plausible_candidate(&target, &primary_cands) {
        return Ok(CandidatesOutput {
            candidates: primary_cands,
        });
    }

    let video_spec = SearchSpec {
        query: primary_spec.query.clone(),
        hl,
        gl,
    };
    let fallbacks = plan_fallback_searches(&input, &primary_spec)
        .into_iter()
        .take(MAX_CANDIDATE_SEARCH_CALLS - 2)
        .map(|spec| (spec, SearchKind::Songs, limit))
        .chain(
            input
                .duration_ms
                .filter(|&ms| ms > 0)
                .map(|_| (video_spec, SearchKind::Videos, SEARCH_SHELF_LIMIT)),
        );
    let mut fallback_batches: Vec<Vec<TrackCandidate>> = Vec::new();
    let mut fallback_error: Option<ContractError> = None;
    for (spec, kind, search_limit) in fallbacks {
        match search_fn(&spec.query, search_limit, Some(spec.hl), spec.gl, kind) {
            Ok(mut batch) => {
                if kind == SearchKind::Videos {
                    batch.retain(|cand| {
                        is_official_video_match_target(&target, cand)
                            || is_official_clip(&target, cand)
                    });
                }
                let found = has_plausible_candidate(&target, &batch);
                fallback_batches.push(batch);
                if found {
                    break;
                }
            }
            Err(e) if e.code == ErrorCode::RateLimited => {
                // Never amplify rate-limit pressure; return existing candidates if any.
                if primary_cands.is_empty() && fallback_batches.iter().all(|b| b.is_empty()) {
                    return Err(e);
                }
                break;
            }
            Err(e) => {
                // Keep any already-fetched candidates, but never mask a malformed/transient
                // fallback failure as an empty success (CONTRACT.md §4).
                if fallback_error.is_none() {
                    fallback_error = Some(e);
                }
                continue;
            }
        }
    }

    let merged = merge_candidates(&target, primary_cands, fallback_batches, limit);
    if merged.is_empty() {
        if let Some(err) = fallback_error {
            return Err(err);
        }
    }
    Ok(CandidatesOutput { candidates: merged })
}

// --- Method Handlers ---

fn handle_candidates(input: CandidatesInput) -> Result<CandidatesOutput, ContractError> {
    validate_candidates_input(&input)?;
    if input.verification_only {
        return web_recovery::search(&input).map(|candidates| CandidatesOutput { candidates });
    }
    run_candidates_with(input, innertube_search)
}

fn handle_resolve(input: ResolveInput) -> Result<ResolveOutput, ContractError> {
    let vid = input.provider_id.trim();
    if !is_video_id(vid) {
        return Err(ContractError::unsupported(
            "providerId is not a YouTube video ID",
        ));
    }
    // Validate the diagnostic override before any network call.
    if let Some(preferred) = input.preferred_client.as_deref() {
        return resolve_with_client(vid, Client::parse(preferred)?);
    }
    // Primary: VISIONOS; fallback: ANDROID_VR (PLAN.md §3).
    match resolve_with_client(vid, Client::VisionOs) {
        Err(e) if e.code != ErrorCode::RateLimited => resolve_with_client(vid, Client::AndroidVr),
        other => other,
    }
}

fn validate_lyrics_search_input(input: &LyricsSearchInput) -> Result<(&str, usize), ContractError> {
    let query = input.lyric_query.trim();
    if query.is_empty() {
        return Err(ContractError::unsupported("lyricQuery must not be empty"));
    }
    check_len("lyricQuery", query, MAX_QUERY_BYTES)?;
    let limit = check_limit(input.limit)?;
    Ok((query, limit))
}

fn handle_lyrics_search(input: LyricsSearchInput) -> Result<LyricsSearchOutput, ContractError> {
    let (query, limit) = validate_lyrics_search_input(&input)?;
    let query = query.to_string();
    let candidates = innertube_search(&query, limit, None, "US", SearchKind::Songs)?;
    Ok(LyricsSearchOutput { query, candidates })
}

fn validate_search_input(input: &SearchInput) -> Result<(&str, usize), ContractError> {
    // Only music tracks are searchable; reject other scopes before any network call.
    if input.universe.as_deref().is_some_and(|u| u != "music")
        || input.kind.as_deref().is_some_and(|k| k != "track")
    {
        return Err(ContractError::unsupported(
            "org.vehicoule.ytm searches universe 'music', kind 'track' only",
        ));
    }
    let query = input.query.trim();
    if query.is_empty() {
        return Err(ContractError::unsupported("Search query must not be empty"));
    }
    check_len("query", query, MAX_QUERY_BYTES)?;
    let limit = check_limit(input.limit)?;
    Ok((query, limit))
}

fn handle_search(input: SearchInput) -> Result<SearchOutput, ContractError> {
    let (query, limit) = validate_search_input(&input)?;
    let query = query.to_string();
    let candidates = innertube_search(
        &query,
        limit,
        input.locale.as_deref(),
        "US",
        SearchKind::Songs,
    )?;
    let items = candidates
        .into_iter()
        .map(|c| SearchItem {
            provider_id: c.provider_id,
            kind: "track".to_string(),
            title: c.title,
            artists: c.artists,
            album: c.album,
            duration_ms: c.duration_ms,
            isrc: c.isrc,
            artwork_url: c.artwork_url,
            edition_hints: Some(c.edition_hints),
        })
        .collect();
    Ok(SearchOutput { query, items })
}

#[derive(Deserialize, Default)]
struct WarmUpInput {}

#[derive(Serialize)]
struct WarmUpOutput {
    warmed: bool,
    cached: bool,
}

fn handle_warm_up(_input: WarmUpInput) -> Result<WarmUpOutput, ContractError> {
    // Exercise serde_json decode/encode paths used by resolve() and candidates() off the tap critical path.
    let _ = serde_json::from_str::<InnerTubePlayerResponse>(
        r#"{"playabilityStatus":{"status":"OK"},"streamingData":{"adaptiveFormats":[{"itag":251,"url":"https://example.com","mimeType":"audio/webm; codecs=\"opus\"","bitrate":128000,"contentLength":"1"}]}}"#,
    );
    let _ = serde_json::from_str::<InnerTubeSearchResponse>(
        r#"{"contents":{"tabbedSearchResultsRenderer":{"tabs":[{"tabRenderer":{"content":{"sectionListRenderer":{"contents":[{"musicShelfRenderer":{"contents":[]}}]}}}}]}}}"#,
    );
    let _ = serde_json::to_string(&ResolveOutput {
        provider_id: String::new(),
        streams: Vec::new(),
        client_used: Some(String::new()),
    });
    let (_, cached) = get_visitor_data()?;
    Ok(WarmUpOutput {
        warmed: true,
        cached,
    })
}

fn supports_catalog(version: &str) -> bool {
    version
        .split_once('.')
        .and_then(|(maj, min)| Some((maj.parse::<u32>().ok()?, min.parse::<u32>().ok()?)))
        .is_some_and(|(maj, min)| maj == 1 && min >= 1)
}

/// Single production dispatch and wire-version gate used by `vehicoule_invoke` and unit tests.
fn invoke_dispatch(input: &[u8]) -> String {
    dispatch_minor(input, 1, |version, method, params| match method {
        "manifest" => ok_raw_json(version, MANIFEST_JSON),
        "candidates" => respond(version, method, params, handle_candidates),
        "resolve" => respond(version, method, params, handle_resolve),
        "lyricsSearch" => respond(version, method, params, handle_lyrics_search),
        "search" => respond(version, method, params, handle_search),
        "warmUp" => respond(version, method, params, handle_warm_up),
        "catalogHome" | "catalogAlbum" | "catalogArtist" | "catalogPlaylist"
            if !supports_catalog(version) =>
        {
            err_json(
                version,
                ContractError::unsupported("Catalog methods require contractVersion 1.1 or newer"),
            )
        }
        "catalogHome" => respond(version, method, params, catalog::handle_catalog_home),
        "catalogAlbum" => respond(version, method, params, catalog::handle_catalog_album),
        "catalogArtist" => respond(version, method, params, catalog::handle_catalog_artist),
        "catalogPlaylist" => respond(version, method, params, catalog::handle_catalog_playlist),
        _ => err_json(
            version,
            ContractError::unsupported("Method is not supported by org.vehicoule.ytm"),
        ),
    })
}

#[plugin_fn]
pub fn vehicoule_invoke(input: Vec<u8>) -> FnResult<String> {
    Ok(invoke_dispatch(&input))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sw_js_data_with_token(token: &str) -> Vec<u8> {
        format!(
            ")]}}'\n\n[[\"yt.sw.adr\",null,[[[\"en\",\"US\",null,\"0.0.0.0\",null,null,null,null,null,null,null,\"Apple\",\"\",\"{token}\"]]]]]"
        )
        .into_bytes()
    }

    fn make_cand(
        id: &str,
        title: &str,
        artists: &[&str],
        album: Option<&str>,
        duration_ms: Option<u64>,
        live: bool,
    ) -> TrackCandidate {
        let mut hints = EditionHints::default();
        if live {
            hints.live = Some(true);
        }
        TrackCandidate {
            provider_id: id.to_string(),
            title: title.to_string(),
            artists: artists.iter().map(|s| s.to_string()).collect(),
            album: album.map(str::to_string),
            duration_ms,
            isrc: None,
            artwork_url: None,
            edition_hints: hints,
        }
    }

    fn make_input(
        title: &str,
        artists: &[&str],
        album: Option<&str>,
        duration_ms: Option<u64>,
        isrc: Option<&str>,
    ) -> CandidatesInput {
        CandidatesInput {
            title: title.to_string(),
            artists: artists.iter().map(|s| s.to_string()).collect(),
            album: album.map(str::to_string),
            duration_ms,
            isrc: isrc.map(str::to_string),
            verification_only: false,
            limit: 10,
        }
    }

    #[test]
    fn visitor_data_accepts_realistic_long_token_and_enforces_bound() {
        let token_560 = "Cgt".to_string() + &"A".repeat(557);
        assert_eq!(token_560.len(), 560);
        assert_eq!(
            extract_visitor_data(&sw_js_data_with_token(&token_560)).unwrap(),
            token_560
        );

        let token_at_cap = "B".repeat(MAX_VISITOR_DATA_BYTES);
        assert_eq!(
            extract_visitor_data(&sw_js_data_with_token(&token_at_cap)).unwrap(),
            token_at_cap
        );

        let token_over_cap = "C".repeat(MAX_VISITOR_DATA_BYTES + 1);
        let err = extract_visitor_data(&sw_js_data_with_token(&token_over_cap)).unwrap_err();
        assert_eq!(err.provider_code.as_deref(), Some("SW_JS_DATA_MISSING"));

        let err_empty = extract_visitor_data(&sw_js_data_with_token("")).unwrap_err();
        assert_eq!(
            err_empty.provider_code.as_deref(),
            Some("SW_JS_DATA_MISSING")
        );

        let err_space = extract_visitor_data(&sw_js_data_with_token("bad token")).unwrap_err();
        assert_eq!(
            err_space.provider_code.as_deref(),
            Some("SW_JS_DATA_MISSING")
        );
    }

    #[test]
    fn parse_music_item_emits_source_type_labels_from_music_video_type() {
        let make_json = |mvt: Option<&str>, has_album: bool| -> MusicListItem {
            let nav = match mvt {
                Some(t) => format!(
                    r#"{{"watchEndpoint":{{"watchEndpointMusicSupportedConfigs":{{"watchEndpointMusicConfig":{{"musicVideoType":"{t}"}}}}}}}}"#
                ),
                None => "{}".to_string(),
            };
            let album_run = if has_album {
                r#",{"text":" • "},{"text":"A Night At The Opera","navigationEndpoint":{"browseEndpoint":{"browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_ALBUM"}}}}}"#
            } else {
                r#",{"text":" • "},{"text":"10M views"}"#
            };
            let raw = format!(
                r#"{{
                    "playlistItemData": {{"videoId": "BSTsnWoslP4"}},
                    "flexColumns": [
                        {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"Bohemian Rhapsody","navigationEndpoint":{nav}}}]}}}}}},
                        {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"Queen","navigationEndpoint":{{"browseEndpoint":{{"browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_ARTIST"}}}}}}}}}}{album_run},{{"text":" • "}},{{"text":"5:55"}}]}}}}}}
                    ]
                }}"#
            );
            serde_json::from_str(&raw).unwrap()
        };

        let atv = parse_music_item(
            make_json(Some("MUSIC_VIDEO_TYPE_ATV"), true),
            SearchKind::Songs,
        )
        .unwrap();
        assert!(atv.edition_hints.labels.contains(&"art_track".to_string()));
        assert_eq!(atv.edition_hints.music_video, None);

        let official_audio = parse_music_item(
            make_json(Some("MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC"), true),
            SearchKind::Songs,
        )
        .unwrap();
        assert!(official_audio
            .edition_hints
            .labels
            .contains(&"official_audio".to_string()));
        assert_eq!(official_audio.edition_hints.music_video, None);

        let omv = parse_music_item(
            make_json(Some("MUSIC_VIDEO_TYPE_OMV"), false),
            SearchKind::Songs,
        )
        .unwrap();
        assert_eq!(omv.edition_hints.music_video, Some(true));
        assert!(!omv.edition_hints.labels.contains(&"art_track".to_string()));

        let ugc = parse_music_item(
            make_json(Some("MUSIC_VIDEO_TYPE_UGC"), false),
            SearchKind::Songs,
        )
        .unwrap();
        assert_eq!(ugc.edition_hints.music_video, None);
        assert!(!ugc.edition_hints.labels.contains(&"art_track".to_string()));

        // Legacy/fixture response omitting watchEndpoint still emits art_track for album-backed songs.
        let legacy_song = parse_music_item(make_json(None, true), SearchKind::Songs).unwrap();
        assert!(legacy_song
            .edition_hints
            .labels
            .contains(&"art_track".to_string()));

        let legacy_no_album = parse_music_item(make_json(None, false), SearchKind::Songs).unwrap();
        assert!(!legacy_no_album
            .edition_hints
            .labels
            .contains(&"art_track".to_string()));
    }

    #[test]
    fn extract_edition_hints_recognizes_localized_live_cues() {
        for title in [
            "Ilusão De Ótica (Ao Vivo)",
            "De Música Ligera (En Vivo)",
            "Concierto (En Directo)",
            "Chanson (En Direct)",
            "Canzone (Dal Vivo)",
        ] {
            let hints = extract_edition_hints(title, false, false, Some("art_track"));
            assert_eq!(hints.live, Some(true), "expected live=true for {title}");
            assert!(hints.labels.contains(&"art_track".to_string()));
        }
    }

    #[test]
    fn plausibility_checks_duration_karaoke_live_album_and_secondary_artists() {
        // Exact match is plausible.
        let queen_in = make_input(
            "Bohemian Rhapsody",
            &["Queen"],
            Some("A Night At The Opera"),
            Some(354_000),
            None,
        );
        let queen_cand = make_cand(
            "BSTsnWoslP4",
            "Bohemian Rhapsody",
            &["Queen"],
            Some("A Night At The Opera"),
            Some(355_000),
            false,
        );
        assert!(is_candidate_plausible(&queen_in, &queen_cand));

        // Duration mismatch > 15s is implausible.
        let soda_in = make_input(
            "De Música Ligera",
            &["Soda Stereo"],
            Some("En Vivo-Grandes Temas"),
            Some(242_000),
            Some("ARFSB0600305"),
        );
        let soda_studio = make_cand(
            "sWft4cMiwXQ",
            "De Música Ligera (Remasterizado 2007)",
            &["Soda Stereo"],
            Some("Canción Animal"),
            Some(213_000),
            false,
        );
        assert!(!is_candidate_plausible(&soda_in, &soda_studio));

        // Karaoke cover for non-karaoke target is implausible.
        let yoasobi_in = make_input(
            "怪物",
            &["YOASOBI"],
            Some("怪物"),
            Some(206_000),
            Some("JPP302000760"),
        );
        let yoasobi_kar = make_cand(
            "Q6GIVoUQGlo",
            "怪物 -5KEY（カラオケ）[Originally Performed By YOASOBI]",
            &["YOASOBI"],
            None,
            Some(210_000),
            false,
        );
        assert!(!is_candidate_plausible(&yoasobi_in, &yoasobi_kar));
        let yoasobi_real = make_cand(
            "k0g04t7ZeSw",
            "怪物",
            &["YOASOBI"],
            Some("THE BOOK 2"),
            Some(206_000),
            false,
        );
        assert!(is_candidate_plausible(&yoasobi_in, &yoasobi_real));

        // Wrong live concert album is implausible.
        let cash_in = make_input(
            "Folsom Prison Blues (Live)",
            &["Johnny Cash"],
            Some("Live From Austin, TX"),
            Some(165_000),
            Some("US27Q0560852"),
        );
        let cash_1968 = make_cand(
            "aaaaaaaaaaa",
            "Folsom Prison Blues (Live at Folsom State Prison)",
            &["Johnny Cash"],
            Some("At Folsom Prison"),
            Some(163_000),
            true,
        );
        let cash_austin = make_cand(
            "UtxYx09itOc",
            "Folsom Prison Blues (Live)",
            &["Johnny Cash"],
            Some("Live From Austin, TX"),
            Some(166_000),
            true,
        );
        assert!(!is_candidate_plausible(&cash_in, &cash_1968));
        assert!(is_candidate_plausible(&cash_in, &cash_austin));

        // Multi-artist target missing secondary performer with 10s delta is implausible; tight match is plausible.
        let hisaishi_in = make_input(
            "One Summer's Day (Spirited Away)",
            &["Joe Hisaishi", "Nicolas Horvath"],
            Some("Studio Ghibli Wayô Piano Collection"),
            Some(280_000),
            Some("GBLFP2329373"),
        );
        let hisaishi_solo_10s = make_cand(
            "bbbbbbbbbbb",
            "One Summer's Day",
            &["Joe Hisaishi"],
            Some("ENCORE"),
            Some(270_000),
            false,
        );
        let hisaishi_duo = make_cand(
            "KnHU6uypz_g",
            "One Summer's Day (Spirited Away)",
            &["Joe Hisaishi", "Nicolas Horvath"],
            Some("Studio Ghibli Wayô Piano Collection"),
            Some(281_000),
            false,
        );
        assert!(!is_candidate_plausible(&hisaishi_in, &hisaishi_solo_10s));
        assert!(is_candidate_plausible(&hisaishi_in, &hisaishi_duo));
    }

    #[test]
    fn fallback_planner_covers_isrc_secondary_album_and_locale() {
        let primary = SearchSpec {
            query: "YOASOBI 怪物".to_string(),
            hl: "en",
            gl: "US",
        };
        let jp_in = make_input(
            "怪物",
            &["YOASOBI"],
            Some("THE BOOK 2"),
            Some(206_000),
            Some("JPP302000760"),
        );
        let plan = plan_fallback_searches(&jp_in, &primary);
        assert_eq!(
            plan[0],
            SearchSpec {
                query: "\"JPP302000760\"".to_string(),
                hl: "en",
                gl: "US"
            }
        );
        assert_eq!(
            plan[1],
            SearchSpec {
                query: "YOASOBI 怪物".to_string(),
                hl: "ja",
                gl: "JP"
            }
        );

        // Live target without ISRC prioritizes album/live query first.
        let cash_in = make_input(
            "Folsom Prison Blues (Live)",
            &["Johnny Cash"],
            Some("Live From Austin, TX"),
            Some(165_000),
            None,
        );
        let cash_primary = SearchSpec {
            query: "Johnny Cash Folsom Prison Blues (Live)".to_string(),
            hl: "en",
            gl: "US",
        };
        let cash_plan = plan_fallback_searches(&cash_in, &cash_primary);
        assert_eq!(
            cash_plan[0].query,
            "Johnny Cash Folsom Prison Blues Live From Austin, TX"
        );

        // Multi-artist collective drops failed primary artist in secondary query.
        let posse_in = make_input(
            "Bande organisée",
            &["Kofs", "Soso Maness", "Jul", "13 Organisé"],
            Some("Bande organisée"),
            Some(356_000),
            Some("FRX282066018"),
        );
        let posse_primary = SearchSpec {
            query: "Kofs Bande organisée".to_string(),
            hl: "en",
            gl: "US",
        };
        let posse_plan = plan_fallback_searches(&posse_in, &posse_primary);
        assert_eq!(posse_plan[0].query, "\"FRX282066018\"");
        assert_eq!(
            posse_plan[1].query,
            "Bande organisée Soso Maness 13 Organisé"
        );
        assert!(posse_plan.iter().any(|s| s.hl == "fr" && s.gl == "FR"));
    }

    #[test]
    fn run_candidates_bounds_calls_stops_early_and_merges_fallbacks_first() {
        // 1. Plausible primary -> exactly 1 call.
        let queen_in = make_input(
            "Bohemian Rhapsody",
            &["Queen"],
            Some("A Night At The Opera"),
            Some(354_000),
            Some("GBUM71029604"),
        );
        let mut calls = 0usize;
        let out = run_candidates_with(queen_in, |_q, _lim, _hl, _gl, _kind| {
            calls += 1;
            Ok(vec![make_cand(
                "BSTsnWoslP4",
                "Bohemian Rhapsody",
                &["Queen"],
                Some("A Night At The Opera"),
                Some(355_000),
                false,
            )])
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(out.candidates.len(), 1);

        // 2. Implausible primary -> ISRC fallback succeeds -> stops at 2 calls, plausible candidate first, deduped.
        let cash_in = make_input(
            "Folsom Prison Blues (Live)",
            &["Johnny Cash"],
            Some("Live From Austin, TX"),
            Some(165_000),
            Some("US27Q0560852"),
        );
        let mut seen_queries = Vec::new();
        let out = run_candidates_with(cash_in, |q, _lim, hl, gl, _kind| {
            seen_queries.push((q.to_string(), hl.unwrap_or("").to_string(), gl.to_string()));
            if seen_queries.len() == 1 {
                Ok(vec![make_cand(
                    "old19680001",
                    "Folsom Prison Blues (Live at Folsom Prison)",
                    &["Johnny Cash"],
                    Some("At Folsom Prison"),
                    Some(163_000),
                    true,
                )])
            } else {
                Ok(vec![
                    make_cand(
                        "UtxYx09itOc",
                        "Folsom Prison Blues (Live)",
                        &["Johnny Cash"],
                        Some("Live From Austin, TX"),
                        Some(166_000),
                        true,
                    ),
                    make_cand(
                        "old19680001",
                        "Folsom Prison Blues (Live at Folsom Prison)",
                        &["Johnny Cash"],
                        Some("At Folsom Prison"),
                        Some(163_000),
                        true,
                    ),
                ])
            }
        })
        .unwrap();
        assert_eq!(seen_queries.len(), 2);
        assert_eq!(seen_queries[1].0, "\"US27Q0560852\"");
        assert_eq!(out.candidates.len(), 2);
        assert_eq!(out.candidates[0].provider_id, "UtxYx09itOc");

        // 3. Never exceeds MAX_CANDIDATE_SEARCH_CALLS even when every call returns implausible results.
        let hard_in = make_input(
            "怪物",
            &["YOASOBI", "Guest"],
            Some("THE BOOK 2"),
            Some(206_000),
            Some("JPP302000760"),
        );
        let mut total_calls = 0usize;
        let _ = run_candidates_with(hard_in, |_q, _lim, _hl, _gl, _kind| {
            total_calls += 1;
            Ok(vec![make_cand(
                &format!("wrong00000{total_calls}"),
                "Unrelated",
                &["Other"],
                None,
                Some(100_000),
                false,
            )])
        })
        .unwrap();
        assert_eq!(total_calls, MAX_CANDIDATE_SEARCH_CALLS);

        // 4. Rate limit on fallback stops immediately and degrades gracefully to primary candidates.
        let rl_in = make_input(
            "怪物",
            &["YOASOBI", "Guest"],
            Some("THE BOOK 2"),
            Some(206_000),
            Some("JPP302000760"),
        );
        let mut rl_calls = 0usize;
        let rl_out = run_candidates_with(rl_in, |_q, _lim, _hl, _gl, _kind| {
            rl_calls += 1;
            if rl_calls == 1 {
                Ok(vec![make_cand(
                    "primary0001",
                    "Unrelated",
                    &["YOASOBI"],
                    None,
                    Some(100_000),
                    false,
                )])
            } else {
                Err(ContractError::rate_limited("HTTP 429", Some(30_000)))
            }
        })
        .unwrap();
        assert_eq!(rl_calls, 2);
        assert_eq!(rl_out.candidates[0].provider_id, "primary0001");
    }

    #[test]
    fn videos_fixtures_keep_real_durations_and_exclude_user_uploads() {
        let au_dd = include_bytes!("../../../conformance/fixtures/ytm/videos-au-dd.json");
        let candidates =
            parse_search_response(au_dd, SEARCH_SHELF_LIMIT, SearchKind::Videos).unwrap();
        let official = &candidates[0];
        assert_eq!(official.provider_id, "BtyHYIpykN0");
        assert_eq!(official.duration_ms, Some(291_000));
        assert_eq!(official.edition_hints.music_video, Some(true));
        assert!(candidates.iter().all(|c| c.provider_id != "-Li4-B5K4og"));
        let target = make_input("Au DD", &["PNL"], Some("Deux frères"), Some(247_000), None);
        assert!(candidates
            .iter()
            .all(|c| !is_official_video_match(&target, c)));
    }

    #[test]
    fn candidates_reserves_a_localized_video_query_and_accepts_the_matching_edition() {
        let target = make_input(
            "Tahia",
            &["PNL"],
            Some("Tahia"),
            Some(186_000),
            Some("FRABC1900001"),
        );
        let fixture = include_bytes!("../../../conformance/fixtures/ytm/videos-tahia.json");
        let mut calls = Vec::new();
        let result = run_candidates_with(target, |query, limit, locale, region, kind| {
            calls.push((
                query.to_string(),
                locale.unwrap_or("").to_string(),
                region.to_string(),
                kind,
            ));
            if kind == SearchKind::Videos {
                parse_search_response(fixture, limit, kind)
            } else {
                Ok(Vec::new())
            }
        })
        .unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|spec| (spec.2.as_str(), spec.3))
                .collect::<Vec<_>>(),
            [
                ("US", SearchKind::Songs),
                ("US", SearchKind::Songs),
                ("FR", SearchKind::Songs),
                ("FR", SearchKind::Videos),
            ]
        );
        assert_eq!(calls.last().unwrap().0, "PNL Tahia");
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.candidates[0].provider_id, "CpXPUMEhDNU");
        assert_eq!(result.candidates[0].duration_ms, Some(187_000));
    }

    #[test]
    fn official_clip_with_a_different_duration_survives_the_candidate_limit() {
        let input = make_input(
            "Au DD",
            &["PNL"],
            Some("Deux frères"),
            Some(247_000),
            Some("FRABC1900001"),
        );
        let fixture = include_bytes!("../../../conformance/fixtures/ytm/videos-au-dd.json");
        let mut calls = 0;
        let result = run_candidates_with(input, |query, limit, locale, region, kind| {
            calls += 1;
            if kind == SearchKind::Videos {
                assert_eq!((query, locale, region), ("PNL Au DD", Some("fr"), "FR"));
                parse_search_response(fixture, limit, kind)
            } else {
                Ok((0..10)
                    .map(|i| {
                        make_cand(
                            &format!("unrelated{i:02}"),
                            "Unrelated",
                            &["PNL"],
                            None,
                            Some(101_000),
                            false,
                        )
                    })
                    .collect())
            }
        })
        .unwrap();
        assert_eq!(calls, MAX_CANDIDATE_SEARCH_CALLS);
        assert_eq!(result.candidates.len(), 10);
        assert_eq!(result.candidates[0].provider_id, "BtyHYIpykN0");
        assert_eq!(result.candidates[0].duration_ms, Some(291_000));
    }

    #[test]
    fn video_fallback_distinguishes_editions_and_requires_typed_artist_and_duration() {
        let target = make_input("MOWGLI II", &["PNL"], None, Some(225_000), None);
        let mut candidate = make_cand(
            "01234567890",
            "PNL - Mowgli II [Clip officiel]",
            &["PNL"],
            None,
            Some(225_000),
            true,
        );
        assert!(is_official_video_match(&target, &candidate));
        candidate.title = "MOWGLI".to_string();
        assert!(!is_official_video_match(&target, &candidate));
        candidate.title = "MOWGLI II (remix)".to_string();
        assert!(!is_official_video_match(&target, &candidate));
        candidate.title = "MOWGLI II".to_string();
        candidate.artists = vec!["Other artist".to_string()];
        assert!(!is_official_video_match(&target, &candidate));
        candidate.artists = vec!["PNL".to_string()];
        candidate.duration_ms = None;
        assert!(!is_official_video_match(&target, &candidate));
    }

    #[test]
    fn matches_video_identity_handles_empty_artists_safely() {
        let empty = make_input("Track", &[], None, Some(180_000), None);
        let cand = make_cand(
            "01234567890",
            "Track",
            &["Artist"],
            None,
            Some(180_000),
            true,
        );
        assert!(!matches_video_identity(&empty, &cand));
    }

    #[test]
    fn player_response_parsing_sorting_errors_and_size_caps() {
        let ok_body = br#"{
            "playabilityStatus": {"status": "OK"},
            "streamingData": {
                "adaptiveFormats": [
                    {"itag": 137, "url": "https://video.googlevideo.com/v?expire=1700000000", "mimeType": "video/mp4; codecs=\"avc1\"", "bitrate": 2000000, "contentLength": "999999"},
                    {"itag": 140, "url": "https://audio.googlevideo.com/a1?expire=1700000001", "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "bitrate": 128000, "contentLength": "12345"},
                    {"itag": 251, "url": "https://audio.googlevideo.com/a2?expire=1700000002", "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": 128000, "contentLength": "23456"},
                    {"itag": 250, "url": "https://audio.googlevideo.com/a3?expire=1700000003", "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": 70000}
                ]
            }
        }"#;
        let out = parse_player_response(ok_body, "VISIONOS", "BSTsnWoslP4").unwrap();
        assert_eq!(out.streams.len(), 3);
        // Bitrate 128000 webm/opus beats 128000 audio/mp4, both beat 70000.
        assert_eq!(out.streams[0].itag, Some(251));
        assert_eq!(out.streams[0].mime, "audio/webm");
        assert_eq!(out.streams[0].codec.as_deref(), Some("opus"));
        assert_eq!(out.streams[0].expires_at, Some(1_700_000_002_000));
        assert_eq!(out.streams[0].content_length, Some(23_456));
        assert_eq!(out.streams[1].itag, Some(140));
        assert_eq!(out.streams[2].itag, Some(250));

        assert_eq!(
            parse_expiry_ms("https://x.googlevideo.com/p?a=1&expire=1700000000&b=2"),
            Some(1_700_000_000_000)
        );
        assert_eq!(parse_expiry_ms("https://x.googlevideo.com/p?a=1"), None);
        assert_eq!(
            split_mime_and_codec("audio/webm; codecs=\"opus\""),
            ("audio/webm".to_string(), Some("opus".to_string()))
        );

        let no_audio = br#"{"playabilityStatus":{"status":"OK"},"streamingData":{"adaptiveFormats":[{"itag":137,"url":"https://v.googlevideo.com/v","mimeType":"video/mp4"}]}}"#;
        let err_nd = parse_player_response(no_audio, "VISIONOS", "BSTsnWoslP4").unwrap_err();
        assert_eq!(err_nd.code, ErrorCode::Unavailable);
        assert_eq!(err_nd.provider_code.as_deref(), Some("NO_DIRECT_STREAMS"));

        let err_status = parse_player_response(
            br#"{"playabilityStatus":{"status":"ERROR"}}"#,
            "VISIONOS",
            "BSTsnWoslP4",
        )
        .unwrap_err();
        assert_eq!(err_status.code, ErrorCode::NoMatch);
        assert_eq!(err_status.provider_code.as_deref(), Some("ERROR"));

        let unplayable = parse_player_response(
            br#"{"playabilityStatus":{"status":"UNPLAYABLE"}}"#,
            "VISIONOS",
            "BSTsnWoslP4",
        )
        .unwrap_err();
        assert_eq!(unplayable.code, ErrorCode::Unavailable);
        assert_eq!(unplayable.provider_code.as_deref(), Some("UNPLAYABLE"));

        let missing_status = parse_player_response(
            br#"{"streamingData":{"adaptiveFormats":[]}}"#,
            "VISIONOS",
            "BSTsnWoslP4",
        )
        .unwrap_err();
        assert_eq!(
            missing_status.provider_code.as_deref(),
            Some("PLAYER_MALFORMED")
        );

        assert_eq!(
            parse_player_response(
                &vec![b' '; MAX_PLAYER_RESPONSE_BYTES + 1],
                "VISIONOS",
                "BSTsnWoslP4"
            )
            .unwrap_err()
            .provider_code
            .as_deref(),
            Some("PLAYER_TOO_LARGE")
        );
        assert_eq!(
            extract_visitor_data(&vec![b' '; MAX_SW_JS_DATA_BYTES + 1])
                .unwrap_err()
                .provider_code
                .as_deref(),
            Some("SW_JS_DATA_TOO_LARGE")
        );
        assert_eq!(
            parse_search_response(
                &vec![b' '; MAX_SEARCH_RESPONSE_BYTES + 1],
                10,
                SearchKind::Songs
            )
            .unwrap_err()
            .provider_code
            .as_deref(),
            Some("SEARCH_TOO_LARGE")
        );
    }

    #[test]
    fn visitor_data_refreshes_once_on_login_required_http_400_and_403() {
        for provider_code in ["LOGIN_REQUIRED", "HTTP_400", "HTTP_403"] {
            let mut get_calls = 0usize;
            let mut forget_calls = 0usize;
            let mut tokens_seen = Vec::new();
            let out = resolve_with_ops(
                "BSTsnWoslP4",
                Client::VisionOs,
                || {
                    get_calls += 1;
                    if get_calls == 1 {
                        Ok(("OLD_VD".to_string(), true))
                    } else {
                        Ok(("NEW_VD".to_string(), false))
                    }
                },
                || forget_calls += 1,
                |vid, _, vd| {
                    tokens_seen.push(vd.to_string());
                    if vd == "OLD_VD" {
                        Err(ContractError::unavailable("rejected")
                            .with_provider_code(provider_code))
                    } else {
                        Ok(ResolveOutput {
                            provider_id: vid.to_string(),
                            streams: vec![],
                            client_used: Some("VISIONOS".into()),
                        })
                    }
                },
            )
            .unwrap();
            assert_eq!(out.provider_id, "BSTsnWoslP4");
            assert_eq!(forget_calls, 1, "expected forget on {provider_code}");
            assert_eq!(tokens_seen, ["OLD_VD", "NEW_VD"]);
        }

        // Uncached failure or HTTP_404 does not refresh/retry.
        let mut forget_calls = 0usize;
        let err = resolve_with_ops(
            "BSTsnWoslP4",
            Client::VisionOs,
            || Ok(("FRESH_VD".to_string(), false)),
            || forget_calls += 1,
            |_, _, _| Err(ContractError::unavailable("bad").with_provider_code("HTTP_403")),
        )
        .unwrap_err();
        assert_eq!(err.provider_code.as_deref(), Some("HTTP_403"));
        assert_eq!(forget_calls, 0);

        let err404 = resolve_with_ops(
            "BSTsnWoslP4",
            Client::VisionOs,
            || Ok(("OLD_VD".to_string(), true)),
            || forget_calls += 1,
            |_, _, _| Err(ContractError::unavailable("gone").with_provider_code("HTTP_404")),
        )
        .unwrap_err();
        assert_eq!(err404.provider_code.as_deref(), Some("HTTP_404"));
        assert_eq!(forget_calls, 0);
    }

    #[test]
    fn http_status_isrc_locale_and_input_validation_work() {
        let mut h = HashMap::new();
        h.insert("retry-after".into(), "7".into());
        assert_eq!(
            map_http_status(429, &h, "s").unwrap_err().retry_after_ms,
            Some(7_000)
        );
        assert_eq!(
            map_http_status(400, &h, "s").unwrap_err().code,
            ErrorCode::UnsupportedFormat
        );
        assert_eq!(
            map_http_status(403, &h, "s").unwrap_err().code,
            ErrorCode::Unavailable
        );
        assert_eq!(
            map_http_status(503, &h, "s").unwrap_err().code,
            ErrorCode::Transient
        );

        assert_eq!(
            normalize_isrc(Some(" frabc1900001 ")).as_deref(),
            Some("FRABC1900001")
        );
        assert_eq!(normalize_isrc(Some("bad")), None);

        assert_eq!(
            infer_regional_locale(&make_input("アイドル", &["YOASOBI"], None, None, None)),
            Some(("ja", "JP"))
        );
        assert_eq!(
            infer_regional_locale(&make_input(
                "Track",
                &["Artist"],
                None,
                None,
                Some("FRABC1900001")
            )),
            Some(("fr", "FR"))
        );

        // Pre-network validation via real production dispatch + handlers (must issue zero HTTP requests).
        for req in [
            r#"{"contractVersion":"1.0","method":"candidates","params":{"title":"","artists":["PNL"],"verificationOnly":true}}"#,
            r#"{"contractVersion":"1.0","method":"candidates","params":{"title":"Chang","artists":[],"verificationOnly":true}}"#,
            r#"{"contractVersion":"1.0","method":"candidates","params":{"title":"Chang","artists":["PNL"],"limit":0}}"#,
            r#"{"contractVersion":"1.0","method":"candidates","params":{"title":"Chang","artists":["PNL"],"limit":51}}"#,
            r#"{"contractVersion":"1.0","method":"resolve","params":{"providerId":"not_a_vid"}}"#,
            r#"{"contractVersion":"1.0","method":"resolve","params":{"providerId":"dQw4w9WgXcQ","preferredClient":"BOGUS"}}"#,
            r#"{"contractVersion":"1.0","method":"search","params":{"query":"q","universe":null}}"#,
            r#"{"contractVersion":"1.0","method":"search","params":{"query":"q","kind":null}}"#,
            r#"{"contractVersion":"1.0","method":"search","params":{"query":"q","limit":51}}"#,
            r#"{"contractVersion":"1.0","method":"lyricsSearch","params":{"lyricQuery":"   ","limit":5}}"#,
            r#"{"contractVersion":"1.0","method":"lyricsSearch","params":{"lyricQuery":"x","limit":0}}"#,
            r#"{"contractVersion":"1.0","method":"manifest","params":null}"#,
        ] {
            let (raw, calls) = test_http::deny_all_http(|| invoke_dispatch(req.as_bytes()));
            let env: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(env["ok"], false, "expected error for {req}");
            assert_eq!(env["error"]["code"], "unsupported_format", "req={req}");
            assert!(
                calls.is_empty(),
                "invalid input must issue zero HTTP requests for {req}, got {}",
                calls.len()
            );
        }
        let (raw_m, calls_m) = test_http::deny_all_http(|| {
            invoke_dispatch(br#"{"contractVersion":"1.0","method":"manifest","params":{}}"#)
        });
        let m: serde_json::Value = serde_json::from_str(&raw_m).unwrap();
        assert_eq!(m["ok"], true);
        assert_eq!(m["result"]["id"], "org.vehicoule.ytm");
        assert!(calls_m.is_empty());
    }

    #[test]
    fn parse_music_item_extracts_and_normalizes_square_artwork() {
        let raw = r#"{
            "playlistItemData": { "videoId": "BSTsnWoslP4" },
            "flexColumns": [
                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [ { "text": "Bohemian Rhapsody" } ] } } },
                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [ { "text": "Queen" }, { "text": "5:55" } ] } } }
            ],
            "thumbnail": {
                "musicThumbnailRenderer": {
                    "thumbnail": {
                        "thumbnails": [
                            { "url": "https://lh3.googleusercontent.com/abc123=w60-h60-l90-rj", "width": 60, "height": 60 },
                            { "url": "https://lh3.googleusercontent.com/abc123=w226-h226-l90-rj", "width": 226, "height": 226 },
                            { "url": "https://i.ytimg.com/vi/BSTsnWoslP4/hqdefault.jpg", "width": 480, "height": 360 }
                        ]
                    }
                }
            }
        }"#;
        let item: MusicListItem = serde_json::from_str(raw).unwrap();
        let cand = parse_music_item(item, SearchKind::Songs).unwrap();
        assert_eq!(
            cand.artwork_url.as_deref(),
            Some("https://lh3.googleusercontent.com/abc123=w1200-h1200-l90-rj")
        );
        assert_eq!(
            normalize_artwork_url("https://yt3.googleusercontent.com/xyz789=w120-h120-l90-rj")
                .as_deref(),
            Some("https://yt3.googleusercontent.com/xyz789=w1200-h1200-l90-rj")
        );
        assert_eq!(
            normalize_artwork_url("https://lh3.googleusercontent.com/port=w120-h120-p-l90-rj")
                .as_deref(),
            Some("https://lh3.googleusercontent.com/port=w1200-h1200-p-l90-rj")
        );
        assert_eq!(
            normalize_artwork_url(
                "https://yt3.ggpht.com/ytc/AIdro_k123=s176-c-k-c0x00ffffff-no-rj"
            )
            .as_deref(),
            Some("https://yt3.ggpht.com/ytc/AIdro_k123=s1200-c-k-c0x00ffffff-no-rj")
        );
        // Never downscale banners already >= 1200px on either axis.
        assert_eq!(
            normalize_artwork_url("https://lh3.googleusercontent.com/banner=w1500-h844-l90-rj")
                .as_deref(),
            Some("https://lh3.googleusercontent.com/banner=w1500-h844-l90-rj")
        );
        assert_eq!(
            normalize_artwork_url("https://i.ytimg.com/vi/BSTsnWoslP4/hqdefault.jpg").as_deref(),
            Some("https://i.ytimg.com/vi/BSTsnWoslP4/hqdefault.jpg")
        );
        assert_eq!(normalize_artwork_url("http://insecure.example/a.jpg"), None);
    }

    #[test]
    fn dispatch_negotiates_1_0_and_1_1_rejects_1_2_and_validates_catalog_inputs() {
        for ver in ["1.0", "1.1"] {
            let req = format!(r#"{{"contractVersion":"{ver}","method":"manifest","params":{{}}}}"#);
            let (raw, calls) = test_http::deny_all_http(|| invoke_dispatch(req.as_bytes()));
            let env: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(env["ok"], true, "ver={ver}");
            assert_eq!(env["contractVersion"], ver);
            assert_eq!(env["result"]["contractVersion"], "1.1");
            assert!(calls.is_empty());
        }

        let (raw_rej, calls_rej) = test_http::deny_all_http(|| {
            invoke_dispatch(br#"{"contractVersion":"1.2","method":"manifest","params":{}}"#)
        });
        let rej: serde_json::Value = serde_json::from_str(&raw_rej).unwrap();
        assert_eq!(rej["ok"], false);
        assert_eq!(rej["contractVersion"], "1.0");
        assert_eq!(rej["error"]["code"], "unsupported_format");
        assert!(calls_rej.is_empty());

        for req in [
            r#"{"contractVersion":"1.1","method":"catalogHome","params":{"universe":"books"}}"#,
            r#"{"contractVersion":"1.1","method":"catalogHome","params":{"universe":null}}"#,
            r#"{"contractVersion":"1.1","method":"catalogHome","params":{"continuation":"   "}}"#,
            r#"{"contractVersion":"1.1","method":"catalogHome","params":{"continuation":"bad token"}}"#,
            r#"{"contractVersion":"1.1","method":"catalogAlbum","params":{"providerId":""}}"#,
            r#"{"contractVersion":"1.1","method":"catalogAlbum","params":{"providerId":"UC_not_album"}}"#,
            r#"{"contractVersion":"1.1","method":"catalogArtist","params":{"providerId":""}}"#,
            r#"{"contractVersion":"1.1","method":"catalogArtist","params":{"providerId":"MPREb_not_artist"}}"#,
            r#"{"contractVersion":"1.1","method":"catalogPlaylist","params":{"providerId":""}}"#,
            r#"{"contractVersion":"1.1","method":"catalogPlaylist","params":{"providerId":"not_a_playlist"}}"#,
            r#"{"contractVersion":"1.1","method":"catalogPlaylist","params":{"providerId":"PL1234","continuation":"bad\ntok"}}"#,
        ] {
            let (raw, calls) = test_http::deny_all_http(|| invoke_dispatch(req.as_bytes()));
            let env: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(env["ok"], false, "expected error for {req}");
            assert_eq!(env["contractVersion"], "1.1", "req={req}");
            assert_eq!(env["error"]["code"], "unsupported_format", "req={req}");
            assert!(
                calls.is_empty(),
                "invalid catalog input must issue zero HTTP requests for {req}, got {}",
                calls.len()
            );
        }
    }

    #[test]
    fn manifest_http_allowlist_covers_ytm_api_stream_and_artwork_hosts() {
        fn https_url_matches_allowlist(url: &str, allowlist: &[String]) -> bool {
            let Some(rest) = url.strip_prefix("https://") else {
                return false;
            };
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            if authority.is_empty()
                || authority.contains('@')
                || authority.contains(':')
                || authority.contains('\\')
                || authority
                    .bytes()
                    .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
            {
                return false;
            }
            let host = authority
                .strip_suffix('.')
                .unwrap_or(authority)
                .to_ascii_lowercase();
            if host.is_empty() || host.len() > 253 {
                return false;
            }
            let labels: Vec<&str> = host.split('.').collect();
            if labels.len() < 2
                || !labels.iter().all(|l| {
                    !l.is_empty()
                        && l.len() <= 63
                        && l.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                        && !l.starts_with('-')
                        && !l.ends_with('-')
                })
                || labels.last().is_none_or(|tld| {
                    tld.bytes().all(|b| b.is_ascii_digit()) || tld.starts_with("0x")
                })
            {
                return false;
            }
            allowlist.iter().any(|pattern| {
                let p = pattern.to_ascii_lowercase();
                if let Some(base) = p.strip_prefix("*.") {
                    let suffix = format!(".{base}");
                    host.len() > suffix.len() && host.ends_with(&suffix)
                } else {
                    host == p
                }
            })
        }

        let manifest_val: serde_json::Value = serde_json::from_str(MANIFEST_JSON).unwrap();
        let allowlist: Vec<String> = manifest_val["httpAllowlist"]
            .as_array()
            .expect("manifest httpAllowlist array")
            .iter()
            .map(|v| v.as_str().expect("host pattern string").to_string())
            .collect();
        // Keep the allowlist least-privilege: never allow all of googleusercontent.com.
        assert!(
            !allowlist
                .iter()
                .any(|p| p == "*.googleusercontent.com" || p == "*"),
            "manifest allowlist must remain least-privilege: {allowlist:?}"
        );

        let normalized_lh3 =
            normalize_artwork_url("https://lh3.googleusercontent.com/abc123=w226-h226-l90-rj")
                .unwrap();
        let normalized_ytimg =
            normalize_artwork_url("https://i.ytimg.com/vi/BSTsnWoslP4/hqdefault.jpg").unwrap();

        for allowed_url in [
            "https://music.youtube.com/youtubei/v1/browse?prettyPrint=false",
            "https://www.youtube.com/sw.js_data",
            "https://rr1---sn-4g5e6nsz.googlevideo.com/videoplayback",
            normalized_lh3.as_str(),
            normalized_ytimg.as_str(),
            "https://i9.ytimg.com/s_p/PL1234/mqdefault.jpg",
            "https://yt3.googleusercontent.com/ytc/AIdro_k123=s544-c-k-c0x00ffffff-no-rj",
            "https://yt3.ggpht.com/ytc/AIdro_k123=s544-c-k-c0x00ffffff-no-rj",
        ] {
            assert!(
                https_url_matches_allowlist(allowed_url, &allowlist),
                "expected manifest httpAllowlist {allowlist:?} to cover {allowed_url}"
            );
        }

        for denied_url in [
            "https://youtube.com/watch?v=BSTsnWoslP4",
            "https://ytimg.com/vi/BSTsnWoslP4/hqdefault.jpg",
            "https://evil.googleusercontent.com/payload.jpg",
            "https://example.com/art.jpg",
            "http://lh3.googleusercontent.com/abc123=w544-h544-l90-rj",
        ] {
            assert!(
                !https_url_matches_allowlist(denied_url, &allowlist),
                "expected manifest httpAllowlist {allowlist:?} to reject {denied_url}"
            );
        }
    }

    #[test]
    fn dispatch_rejects_catalog_methods_on_contract_1_0() {
        for req in [
            r#"{"contractVersion":"1.0","method":"catalogHome","params":{}}"#,
            r#"{"contractVersion":"1.0","method":"catalogAlbum","params":{"providerId":"MPREb_ram123456"}}"#,
            r#"{"contractVersion":"1.0","method":"catalogArtist","params":{"providerId":"UC_kRDKYrUlrbtrSiyu5Tflg"}}"#,
            r#"{"contractVersion":"1.0","method":"catalogPlaylist","params":{"providerId":"PL1234567890"}}"#,
        ] {
            let (raw, calls) = test_http::deny_all_http(|| invoke_dispatch(req.as_bytes()));
            let env: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(env["ok"], false, "req={req}");
            assert_eq!(env["contractVersion"], "1.0", "req={req}");
            assert_eq!(env["error"]["code"], "unsupported_format", "req={req}");
            assert!(
                calls.is_empty(),
                "1.0 version gate must reject before any HTTP request for {req}"
            );
        }
    }

    #[test]
    fn dispatch_handles_warm_up_on_1_0_and_1_1() {
        let ((env_10, env_11), calls) = test_http::with_mock_http(
            |req, body| {
                assert_eq!(req.url, "https://www.youtube.com/sw.js_data");
                assert_eq!(req.method.as_deref(), Some("GET"));
                assert!(body.is_none());
                Ok(HttpReply {
                    status_code: 200,
                    headers: HashMap::new(),
                    body: sw_js_data_with_token("CgtWarmUpToken1234567890"),
                })
            },
            || {
                let first: serde_json::Value = serde_json::from_str(&invoke_dispatch(
                    br#"{"contractVersion":"1.0","method":"warmUp","params":{}}"#,
                ))
                .unwrap();
                let second: serde_json::Value = serde_json::from_str(&invoke_dispatch(
                    br#"{"contractVersion":"1.1","method":"warmUp","params":{}}"#,
                ))
                .unwrap();
                (first, second)
            },
        );
        assert_eq!(env_10["ok"], true);
        assert_eq!(env_10["contractVersion"], "1.0");
        assert_eq!(env_10["result"]["warmed"], true);
        assert_eq!(env_10["result"]["cached"], false);
        assert_eq!(env_11["ok"], true);
        assert_eq!(env_11["contractVersion"], "1.1");
        assert_eq!(env_11["result"]["warmed"], true);
        assert_eq!(env_11["result"]["cached"], true);
        assert_eq!(
            calls.len(),
            1,
            "visitor data should be fetched once and cached"
        );
    }

    #[test]
    fn dispatch_exercises_real_catalog_handlers_with_recorded_fixtures() {
        let fixtures_raw = include_str!("../../../conformance/fixtures/ytm/recorded.json");
        let fixtures: serde_json::Value = serde_json::from_str(fixtures_raw).unwrap();
        let exchanges = fixtures["exchanges"].as_array().unwrap().clone();

        let (results, calls) = test_http::with_mock_http(
            move |req, body| {
                let body_str = body.unwrap_or("");
                let matched = exchanges.iter().find(|ex| {
                    let url_ok = ex["url"].as_str() == Some(req.url.as_str());
                    let method_ok = ex["method"].as_str() == req.method.as_deref();
                    let body_contains_ok = ex["bodyContains"]
                        .as_array()
                        .map(|needles| {
                            needles
                                .iter()
                                .all(|n| n.as_str().is_some_and(|s| body_str.contains(s)))
                        })
                        .unwrap_or(true);
                    url_ok && method_ok && body_contains_ok
                });
                let ex = matched.unwrap_or_else(|| {
                    panic!(
                        "no recorded fixture matched {} {} body={body_str}",
                        req.method.as_deref().unwrap_or(""),
                        req.url
                    )
                });
                Ok(HttpReply {
                    status_code: ex["statusCode"].as_u64().unwrap_or(200) as u16,
                    headers: HashMap::new(),
                    body: ex["body"].as_str().unwrap_or("").as_bytes().to_vec(),
                })
            },
            || {
                let reqs = [
                    r#"{"contractVersion":"1.1","method":"catalogHome","params":{"universe":"music"}}"#,
                    r#"{"contractVersion":"1.1","method":"catalogAlbum","params":{"providerId":"MPREb_ram123456"}}"#,
                    r#"{"contractVersion":"1.1","method":"catalogArtist","params":{"providerId":"UC_kRDKYrUlrbtrSiyu5Tflg"}}"#,
                    r#"{"contractVersion":"1.1","method":"catalogPlaylist","params":{"providerId":"PL1234567890"}}"#,
                ];
                reqs.into_iter()
                    .map(|r| {
                        serde_json::from_str::<serde_json::Value>(&invoke_dispatch(r.as_bytes()))
                            .unwrap()
                    })
                    .collect::<Vec<_>>()
            },
        );

        assert_eq!(calls.len(), 4);
        for (i, env) in results.iter().enumerate() {
            assert_eq!(env["ok"], true, "catalog call #{i} failed: {env}");
            assert_eq!(env["contractVersion"], "1.1");
        }
        assert!(!results[0]["result"]["shelves"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(!results[1]["result"]["tracks"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(!results[2]["result"]["topTracks"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(!results[3]["result"]["tracks"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn candidates_merge_preserves_primary_without_host_style_eviction() {
        let mut input = make_input(
            "Bohemian Rhapsody",
            &["Queen"],
            Some("A Night At The Opera"),
            Some(354_000),
            Some("GBUM71029604"),
        );
        input.limit = 4;

        let mut call = 0usize;
        let out = run_candidates_with(input, |_q, _lim, _hl, _gl, _kind| {
            call += 1;
            if call == 1 {
                // Primary results that YTM's heuristic does not recognize (e.g. localized alias),
                // which must still survive to the host matcher instead of being evicted by fallbacks.
                Ok(vec![
                    make_cand(
                        "primary0001",
                        "Rhapsodie Bohemienne",
                        &["Queen"],
                        None,
                        Some(354_000),
                        false,
                    ),
                    make_cand(
                        "primary0002",
                        "Rhapsodie Bohemienne Alt",
                        &["Queen"],
                        None,
                        Some(354_000),
                        false,
                    ),
                    make_cand(
                        "primary0003",
                        "Rhapsodie Bohemienne 3",
                        &["Queen"],
                        None,
                        Some(354_000),
                        false,
                    ),
                    make_cand(
                        "primary0004",
                        "Rhapsodie Bohemienne 4",
                        &["Queen"],
                        None,
                        Some(354_000),
                        false,
                    ),
                ])
            } else if call == 2 {
                Ok(vec![
                    make_cand(
                        "fallback001",
                        "Unrelated Fallback 1",
                        &["Other"],
                        None,
                        Some(100_000),
                        false,
                    ),
                    make_cand(
                        "fallback002",
                        "Unrelated Fallback 2",
                        &["Other"],
                        None,
                        Some(100_000),
                        false,
                    ),
                    make_cand(
                        "fallback003",
                        "Unrelated Fallback 3",
                        &["Other"],
                        None,
                        Some(100_000),
                        false,
                    ),
                    make_cand(
                        "fallback004",
                        "Unrelated Fallback 4",
                        &["Other"],
                        None,
                        Some(100_000),
                        false,
                    ),
                ])
            } else {
                Ok(Vec::new())
            }
        })
        .unwrap();

        let ids: Vec<&str> = out
            .candidates
            .iter()
            .map(|c| c.provider_id.as_str())
            .collect();
        assert_eq!(ids.len(), 4);
        assert!(
            ids.contains(&"primary0001") && ids.contains(&"primary0002"),
            "primary candidates must not be evicted before limit: {ids:?}"
        );
        assert!(
            ids.contains(&"fallback001"),
            "fallback candidates must also be preserved: {ids:?}"
        );
    }

    #[test]
    fn candidates_malformed_fallback_returns_transient_instead_of_empty_ok() {
        let input = make_input(
            "怪物",
            &["YOASOBI"],
            Some("THE BOOK 2"),
            Some(206_000),
            Some("JPP302000760"),
        );
        let mut call = 0usize;
        let err = run_candidates_with(input, |_q, _lim, _hl, _gl, _kind| {
            call += 1;
            if call == 1 {
                Ok(Vec::new())
            } else {
                Err(ContractError::malformed("SEARCH_MALFORMED"))
            }
        })
        .unwrap_err();

        assert_eq!(err.code, ErrorCode::Transient);
        assert_eq!(err.provider_code.as_deref(), Some("SEARCH_MALFORMED"));
    }
}
