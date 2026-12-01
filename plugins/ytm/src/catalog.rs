use extism_pdk::{http, HttpRequest};
use serde::{Deserialize, Serialize};
use vehicoule_contract::{
    bounded_string, bounded_vec, check_len, CatalogAlbumInput, CatalogAlbumOutput,
    CatalogArtistInput, CatalogArtistOutput, CatalogHomeInput, CatalogHomeOutput, CatalogItemRef,
    CatalogPlaylistInput, CatalogPlaylistOutput, CatalogShelf, CatalogTrack, ContractError,
    EditionHints,
};

use super::{
    extract_edition_hints, is_video_id, map_http_status, normalize_artwork_url, parse_duration_ms,
    truncate_utf8, BadgeEntry, BrowseConfigs, MusicThumbnailRenderer, PlaylistItemData,
    SearchContext, ThumbnailEntry, WatchMusicConfigs, WebRemixClient, MAX_ARTISTS, MAX_TEXT_BYTES,
    SAFARI_UA, WEB_REMIX_VERSION,
};

const BROWSE_URL: &str = "https://music.youtube.com/youtubei/v1/browse?prettyPrint=false";
const HOME_BROWSE_ID: &str = "FEmusic_home";

/// Pre-parse response size cap for browse responses (1 MiB).
const MAX_BROWSE_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_ID_BYTES: usize = 128;
const MAX_LOCALE_BYTES: usize = 32;
const MAX_CONTINUATION_BYTES: usize = 2048;
const MAX_DESC_BYTES: usize = 4096;

// --- Input Validation ---

fn is_id_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn is_safe_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'=' | b'%' | b'.' | b'+' | b'/' | b'~')
}

fn validate_optional_locale(locale: Option<&str>) -> Result<(), ContractError> {
    if let Some(loc) = locale {
        check_len("locale", loc, MAX_LOCALE_BYTES)?;
    }
    Ok(())
}

fn validate_continuation(continuation: Option<&str>) -> Result<Option<&str>, ContractError> {
    let Some(raw) = continuation else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ContractError::unsupported(
            "continuation token must not be empty",
        ));
    }
    check_len("continuation", trimmed, MAX_CONTINUATION_BYTES)?;
    if !trimmed.bytes().all(is_safe_token_char) {
        return Err(ContractError::unsupported(
            "continuation token contains invalid characters",
        ));
    }
    Ok(Some(trimmed))
}

pub(crate) fn validate_catalog_home_input(
    input: &CatalogHomeInput,
) -> Result<Option<&str>, ContractError> {
    if input.universe.as_deref().is_some_and(|u| u != "music") {
        return Err(ContractError::unsupported(
            "org.vehicoule.ytm catalog supports universe 'music' only",
        ));
    }
    validate_optional_locale(input.locale.as_deref())?;
    validate_continuation(input.continuation.as_deref())
}

pub(crate) fn validate_catalog_album_input(
    input: &CatalogAlbumInput,
) -> Result<(&str, String), ContractError> {
    validate_optional_locale(input.locale.as_deref())?;
    let id = input.provider_id.trim();
    if id.is_empty() {
        return Err(ContractError::unsupported(
            "catalogAlbum providerId must not be empty",
        ));
    }
    check_len("providerId", id, MAX_ID_BYTES)?;
    if id.len() < 6
        || !id.bytes().all(is_id_char)
        || !(id.starts_with("MPRE") || id.starts_with("OLAK5uy_"))
    {
        return Err(ContractError::unsupported(
            "providerId is not a YouTube Music album browse ID",
        ));
    }
    let browse_id = if id.starts_with("OLAK5uy_") {
        format!("VL{id}")
    } else {
        id.to_string()
    };
    Ok((id, browse_id))
}

pub(crate) fn validate_catalog_artist_input(
    input: &CatalogArtistInput,
) -> Result<&str, ContractError> {
    validate_optional_locale(input.locale.as_deref())?;
    let id = input.provider_id.trim();
    if id.is_empty() {
        return Err(ContractError::unsupported(
            "catalogArtist providerId must not be empty",
        ));
    }
    check_len("providerId", id, MAX_ID_BYTES)?;
    if id.len() < 4 || !id.starts_with("UC") || !id.bytes().all(is_id_char) {
        return Err(ContractError::unsupported(
            "providerId is not a YouTube Music artist channel ID",
        ));
    }
    Ok(id)
}

pub(crate) fn validate_catalog_playlist_input(
    input: &CatalogPlaylistInput,
) -> Result<(&str, String, Option<&str>), ContractError> {
    validate_optional_locale(input.locale.as_deref())?;
    let id = input.provider_id.trim();
    if id.is_empty() {
        return Err(ContractError::unsupported(
            "catalogPlaylist providerId must not be empty",
        ));
    }
    check_len("providerId", id, MAX_ID_BYTES)?;
    if !id.bytes().all(is_id_char) {
        return Err(ContractError::unsupported(
            "providerId is not a YouTube Music playlist ID",
        ));
    }
    let browse_id = if id.starts_with("VL") && id.len() >= 3 {
        id.to_string()
    } else if id.len() >= 4
        && (id.starts_with("PL")
            || id.starts_with("RDCLAK")
            || id.starts_with("RDAMPL")
            || id.starts_with("RDAMVM")
            || id.starts_with("OLAK5uy_")
            || id.starts_with("UU")
            || id.starts_with("LL")
            || id.starts_with("FL"))
    {
        let prefixed = format!("VL{id}");
        check_len("providerId", &prefixed, MAX_ID_BYTES)?;
        prefixed
    } else {
        return Err(ContractError::unsupported(
            "providerId is not a YouTube Music playlist ID",
        ));
    };
    let continuation = validate_continuation(input.continuation.as_deref())?;
    Ok((id, browse_id, continuation))
}

fn resolve_hl_gl(locale: Option<&str>) -> (&str, &str) {
    let Some(raw) = locale
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 16)
    else {
        return ("en", "US");
    };
    if let Some((lang, region)) = raw.split_once('-').or_else(|| raw.split_once('_')) {
        let hl =
            if !lang.is_empty() && lang.len() <= 8 && lang.bytes().all(|b| b.is_ascii_alphabetic())
            {
                lang
            } else {
                "en"
            };
        let gl = if region.len() == 2 && region.bytes().all(|b| b.is_ascii_uppercase()) {
            region
        } else {
            "US"
        };
        return (hl, gl);
    }
    if raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        (raw, "US")
    } else {
        ("en", "US")
    }
}

// --- InnerTube Browse Request ---

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BrowseRequest<'a> {
    context: SearchContext<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    browse_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    continuation: Option<&'a str>,
}

fn innertube_browse(
    browse_id: Option<&str>,
    continuation: Option<&str>,
    locale: Option<&str>,
) -> Result<Vec<u8>, ContractError> {
    let (hl, gl) = resolve_hl_gl(locale);
    let payload = BrowseRequest {
        context: SearchContext {
            client: WebRemixClient {
                client_name: "WEB_REMIX",
                client_version: WEB_REMIX_VERSION,
                hl,
                gl,
            },
        },
        browse_id,
        continuation,
    };
    let body_str = serde_json::to_string(&payload)
        .map_err(|_| ContractError::transient("Failed to encode catalog browse request"))?;

    let req = HttpRequest::new(BROWSE_URL)
        .with_method("POST")
        .with_header("Content-Type", "application/json")
        .with_header("Origin", "https://music.youtube.com")
        .with_header("X-Youtube-Client-Name", "67")
        .with_header("X-Youtube-Client-Version", WEB_REMIX_VERSION)
        .with_header("User-Agent", SAFARI_UA);

    let resp = http::request::<String>(&req, Some(body_str))
        .map_err(|_| ContractError::transient("HTTP error during catalog browse"))?;
    map_http_status(resp.status_code(), resp.headers(), "catalog")?;
    Ok(resp.body())
}

// --- Bounded InnerTube Browse Response Models ---

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BrowseResponse {
    error: Option<BrowseError>,
    header: Option<BrowseHeader>,
    contents: Option<BrowseContents>,
    continuation_contents: Option<ContinuationContents>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 4>")]
    on_response_received_actions: Vec<ResponseAction>,
}

#[derive(Deserialize, Default)]
struct BrowseError {
    code: Option<u16>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BrowseHeader {
    music_responsive_header_renderer: Option<ResponsiveHeader>,
    music_detail_header_renderer: Option<DetailHeader>,
    music_immersive_header_renderer: Option<ImmersiveHeader>,
    music_visual_header_renderer: Option<VisualHeader>,
    music_editable_playlist_detail_header_renderer: Option<EditablePlaylistHeader>,
}

#[derive(Deserialize, Default)]
struct EditablePlaylistHeader {
    header: Option<Box<BrowseHeader>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ResponsiveHeader {
    thumbnail: Option<CatalogThumbnail>,
    title: Option<CatalogTextRuns>,
    subtitle: Option<CatalogTextRuns>,
    second_subtitle: Option<CatalogTextRuns>,
    strapline_text_one: Option<CatalogTextRuns>,
    facepile: Option<Facepile>,
    description: Option<DescriptionField>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Facepile {
    avatar_stack_view_model: Option<AvatarStackViewModel>,
}

#[derive(Deserialize, Default)]
struct AvatarStackViewModel {
    text: Option<SimpleContentText>,
}

#[derive(Deserialize, Default)]
struct SimpleContentText {
    #[serde(default, deserialize_with = "bounded_string::<_, MAX_TEXT_BYTES>")]
    content: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct DetailHeader {
    thumbnail: Option<CatalogThumbnail>,
    title: Option<CatalogTextRuns>,
    subtitle: Option<CatalogTextRuns>,
    second_subtitle: Option<CatalogTextRuns>,
    description: Option<DescriptionField>,
}

#[derive(Deserialize, Default)]
struct ImmersiveHeader {
    title: Option<CatalogTextRuns>,
    description: Option<DescriptionField>,
    thumbnail: Option<CatalogThumbnail>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct VisualHeader {
    title: Option<CatalogTextRuns>,
    thumbnail: Option<CatalogThumbnail>,
    foreground_thumbnail: Option<CatalogThumbnail>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct DescriptionField {
    music_description_shelf_renderer: Option<DescriptionShelf>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 64>")]
    runs: Vec<DescriptionRun>,
}

#[derive(Deserialize, Default)]
struct DescriptionShelf {
    description: Option<DescriptionRuns>,
}

#[derive(Deserialize, Default)]
struct DescriptionRuns {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 64>")]
    runs: Vec<DescriptionRun>,
}

#[derive(Deserialize, Default)]
struct DescriptionRun {
    #[serde(default, deserialize_with = "bounded_string::<_, MAX_DESC_BYTES>")]
    text: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BrowseContents {
    single_column_browse_results_renderer: Option<BrowseTabs>,
    two_column_browse_results_renderer: Option<TwoColumnBrowseResults>,
}

#[derive(Deserialize, Default)]
struct BrowseTabs {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 4>")]
    tabs: Vec<BrowseTabEntry>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TwoColumnBrowseResults {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 4>")]
    tabs: Vec<BrowseTabEntry>,
    secondary_contents: Option<BrowseTabContent>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BrowseTabEntry {
    tab_renderer: Option<BrowseTabRenderer>,
}

#[derive(Deserialize, Default)]
struct BrowseTabRenderer {
    content: Option<BrowseTabContent>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BrowseTabContent {
    section_list_renderer: Option<BrowseSectionList>,
}

#[derive(Deserialize, Default)]
struct BrowseSectionList {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 32>")]
    contents: Vec<BrowseSection>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 4>")]
    continuations: Vec<ContinuationEntry>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ContinuationContents {
    section_list_continuation: Option<BrowseSectionList>,
    music_playlist_shelf_continuation: Option<CatalogMusicShelf>,
    music_shelf_continuation: Option<CatalogMusicShelf>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ResponseAction {
    append_continuation_items_action: Option<AppendContinuationItems>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct AppendContinuationItems {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 100>")]
    continuation_items: Vec<ShelfItemEntry>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ContinuationEntry {
    next_continuation_data: Option<NextContinuationData>,
}

#[derive(Deserialize, Default)]
struct NextContinuationData {
    #[serde(
        default,
        deserialize_with = "bounded_string::<_, MAX_CONTINUATION_BYTES>"
    )]
    continuation: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BrowseSection {
    music_carousel_shelf_renderer: Option<MusicCarouselShelf>,
    music_shelf_renderer: Option<CatalogMusicShelf>,
    music_playlist_shelf_renderer: Option<CatalogMusicShelf>,
    music_description_shelf_renderer: Option<DescriptionShelf>,
    music_responsive_header_renderer: Option<ResponsiveHeader>,
    music_detail_header_renderer: Option<DetailHeader>,
    music_editable_playlist_detail_header_renderer: Option<EditablePlaylistHeader>,
    continuation_item_renderer: Option<ContinuationItem>,
}

#[derive(Deserialize, Default)]
struct MusicCarouselShelf {
    header: Option<CarouselHeader>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 50>")]
    contents: Vec<ShelfItemEntry>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CarouselHeader {
    music_carousel_shelf_basic_header_renderer: Option<CarouselBasicHeader>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CarouselBasicHeader {
    title: Option<CatalogTextRuns>,
    strapline: Option<CatalogTextRuns>,
    more_content_button: Option<MoreContentButton>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct MoreContentButton {
    button_renderer: Option<ButtonRenderer>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ButtonRenderer {
    navigation_endpoint: Option<CatalogNavEndpoint>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogMusicShelf {
    title: Option<CatalogTextRuns>,
    strapline: Option<CatalogTextRuns>,
    bottom_endpoint: Option<CatalogNavEndpoint>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 100>")]
    contents: Vec<ShelfItemEntry>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 4>")]
    continuations: Vec<ContinuationEntry>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ShelfItemEntry {
    music_two_row_item_renderer: Option<MusicTwoRowItem>,
    music_responsive_list_item_renderer: Option<CatalogListItem>,
    continuation_item_renderer: Option<ContinuationItem>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ContinuationItem {
    continuation_endpoint: Option<ContinuationEndpoint>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ContinuationEndpoint {
    continuation_command: Option<ContinuationCommand>,
}

#[derive(Deserialize, Default)]
struct ContinuationCommand {
    #[serde(
        default,
        deserialize_with = "bounded_string::<_, MAX_CONTINUATION_BYTES>"
    )]
    token: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct MusicTwoRowItem {
    thumbnail_renderer: Option<CatalogThumbnail>,
    title: Option<CatalogTextRuns>,
    subtitle: Option<CatalogTextRuns>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 6>")]
    subtitle_badges: Vec<BadgeEntry>,
    navigation_endpoint: Option<CatalogNavEndpoint>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogListItem {
    playlist_item_data: Option<PlaylistItemData>,
    index: Option<CatalogTextRuns>,
    thumbnail: Option<CatalogThumbnail>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 6>")]
    flex_columns: Vec<CatalogFlexColumn>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 4>")]
    fixed_columns: Vec<CatalogFixedColumn>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 6>")]
    badges: Vec<BadgeEntry>,
    navigation_endpoint: Option<CatalogNavEndpoint>,
    overlay: Option<ItemOverlay>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogFlexColumn {
    music_responsive_list_item_flex_column_renderer: Option<CatalogColumnRenderer>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogFixedColumn {
    music_responsive_list_item_fixed_column_renderer: Option<CatalogColumnRenderer>,
}

#[derive(Deserialize, Default)]
struct CatalogColumnRenderer {
    text: Option<CatalogTextRuns>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ItemOverlay {
    music_item_thumbnail_overlay_renderer: Option<ThumbnailOverlayRenderer>,
}

#[derive(Deserialize, Default)]
struct ThumbnailOverlayRenderer {
    content: Option<OverlayContent>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct OverlayContent {
    music_play_button_renderer: Option<PlayButtonRenderer>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PlayButtonRenderer {
    play_navigation_endpoint: Option<CatalogNavEndpoint>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogThumbnail {
    music_thumbnail_renderer: Option<MusicThumbnailRenderer>,
    cropped_square_thumbnail_renderer: Option<MusicThumbnailRenderer>,
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 8>")]
    thumbnails: Vec<ThumbnailEntry>,
}

#[derive(Deserialize, Default)]
struct CatalogTextRuns {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 32>")]
    runs: Vec<CatalogTextRun>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogTextRun {
    #[serde(default, deserialize_with = "bounded_string::<_, MAX_TEXT_BYTES>")]
    text: Option<String>,
    navigation_endpoint: Option<CatalogNavEndpoint>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogNavEndpoint {
    browse_endpoint: Option<CatalogBrowseEndpoint>,
    watch_endpoint: Option<CatalogWatchEndpoint>,
    watch_playlist_endpoint: Option<CatalogWatchPlaylistEndpoint>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogBrowseEndpoint {
    #[serde(default, deserialize_with = "bounded_string::<_, MAX_ID_BYTES>")]
    browse_id: Option<String>,
    browse_endpoint_context_supported_configs: Option<BrowseConfigs>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogWatchEndpoint {
    #[serde(default, deserialize_with = "bounded_string::<_, 16>")]
    video_id: Option<String>,
    #[serde(default, deserialize_with = "bounded_string::<_, MAX_ID_BYTES>")]
    playlist_id: Option<String>,
    watch_endpoint_music_supported_configs: Option<WatchMusicConfigs>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogWatchPlaylistEndpoint {
    #[serde(default, deserialize_with = "bounded_string::<_, MAX_ID_BYTES>")]
    playlist_id: Option<String>,
}

// --- Shared Extraction Helpers ---

fn decode_browse_response(body: &[u8]) -> Result<BrowseResponse, ContractError> {
    if body.len() > MAX_BROWSE_RESPONSE_BYTES {
        return Err(ContractError::malformed("CATALOG_TOO_LARGE"));
    }
    let parsed: BrowseResponse =
        serde_json::from_slice(body).map_err(|_| ContractError::malformed("CATALOG_DECODE"))?;
    if let Some(err) = &parsed.error {
        return match err.code {
            Some(404) => {
                Err(ContractError::no_match("Catalog item not found")
                    .with_provider_code("HTTP_404"))
            }
            Some(c @ (401 | 403)) => Err(ContractError::unavailable("Catalog item unavailable")
                .with_provider_code(format!("HTTP_{c}"))),
            Some(429) => Err(ContractError::rate_limited("Catalog rate limited", None)
                .with_provider_code("HTTP_429")),
            Some(c) => Err(ContractError::transient("Upstream catalog error")
                .with_provider_code(format!("HTTP_{c}"))),
            None => Err(ContractError::transient("Upstream catalog error")),
        };
    }
    Ok(parsed)
}

fn join_runs(runs: Option<&CatalogTextRuns>, max_bytes: usize) -> Option<String> {
    let runs = runs?;
    let mut out = String::new();
    for run in &runs.runs {
        if let Some(t) = run.text.as_deref() {
            if out.len() + t.len() <= max_bytes {
                out.push_str(t);
            } else {
                let rem = max_bytes.saturating_sub(out.len());
                if rem > 0 {
                    out.push_str(truncate_utf8(t, rem));
                }
                break;
            }
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn join_description_runs(runs: &[DescriptionRun]) -> Option<String> {
    let mut out = String::new();
    for run in runs {
        if let Some(t) = run.text.as_deref() {
            if out.len() + t.len() <= MAX_DESC_BYTES {
                out.push_str(t);
            } else {
                let rem = MAX_DESC_BYTES.saturating_sub(out.len());
                if rem > 0 {
                    out.push_str(truncate_utf8(t, rem));
                }
                break;
            }
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn extract_description(field: Option<&DescriptionField>) -> Option<String> {
    let field = field?;
    if let Some(shelf) = &field.music_description_shelf_renderer {
        if let Some(runs) = &shelf.description {
            if let Some(text) = join_description_runs(&runs.runs) {
                return Some(text);
            }
        }
    }
    join_description_runs(&field.runs)
}

fn extract_catalog_artwork(thumb: Option<&CatalogThumbnail>) -> Option<String> {
    let thumb = thumb?;
    let list: &[ThumbnailEntry] = thumb
        .music_thumbnail_renderer
        .as_ref()
        .or(thumb.cropped_square_thumbnail_renderer.as_ref())
        .and_then(|r| r.thumbnail.as_ref())
        .map(|l| l.thumbnails.as_slice())
        .filter(|s| !s.is_empty())
        .unwrap_or(thumb.thumbnails.as_slice());

    let best = list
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

fn has_explicit_badge(badges: &[BadgeEntry]) -> bool {
    badges.iter().any(|b| {
        b.music_inline_badge_renderer
            .as_ref()
            .and_then(|r| r.icon.as_ref())
            .and_then(|i| i.icon_type.as_deref())
            == Some("MUSIC_EXPLICIT_BADGE")
    })
}

fn extract_continuation_token(entries: &[ContinuationEntry]) -> Option<String> {
    entries.iter().find_map(|c| {
        c.next_continuation_data
            .as_ref()
            .and_then(|d| d.continuation.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= MAX_CONTINUATION_BYTES)
            .map(String::from)
    })
}

fn extract_continuation_item_token(item: Option<&ContinuationItem>) -> Option<String> {
    item?
        .continuation_endpoint
        .as_ref()?
        .continuation_command
        .as_ref()?
        .token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_CONTINUATION_BYTES)
        .map(String::from)
}

fn browse_page_type(browse: &CatalogBrowseEndpoint) -> Option<&str> {
    browse
        .browse_endpoint_context_supported_configs
        .as_ref()?
        .browse_endpoint_context_music_config
        .as_ref()?
        .page_type
        .as_deref()
}

fn classify_browse_endpoint(browse: &CatalogBrowseEndpoint) -> Option<(String, &'static str)> {
    let id = browse.browse_id.as_deref()?.trim();
    if id.is_empty() || id.len() > MAX_ID_BYTES || !id.bytes().all(is_id_char) {
        return None;
    }
    let kind = match browse_page_type(browse) {
        Some("MUSIC_PAGE_TYPE_ALBUM") => "album",
        Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL") => "artist",
        Some("MUSIC_PAGE_TYPE_PLAYLIST") => "playlist",
        Some(_) => return None,
        None => {
            if id.starts_with("MPRE") {
                "album"
            } else if id.starts_with("UC") {
                "artist"
            } else if id.starts_with("VL")
                || id.starts_with("PL")
                || id.starts_with("RDCLAK")
                || id.starts_with("OLAK5uy_")
            {
                "playlist"
            } else {
                return None;
            }
        }
    };
    Some((id.to_string(), kind))
}

fn classify_nav_endpoint(nav: &CatalogNavEndpoint) -> Option<(String, &'static str)> {
    if let Some(watch) = &nav.watch_endpoint {
        if let Some(vid) = watch.video_id.as_deref().map(str::trim) {
            if is_video_id(vid) {
                return Some((vid.to_string(), "track"));
            }
        }
        if let Some(pid) = watch.playlist_id.as_deref().map(str::trim) {
            if !pid.is_empty() && pid.len() <= MAX_ID_BYTES && pid.bytes().all(is_id_char) {
                return Some((pid.to_string(), "playlist"));
            }
        }
    }
    if let Some(browse) = &nav.browse_endpoint {
        if let Some(classified) = classify_browse_endpoint(browse) {
            return Some(classified);
        }
    }
    if let Some(wp) = &nav.watch_playlist_endpoint {
        if let Some(pid) = wp.playlist_id.as_deref().map(str::trim) {
            if !pid.is_empty() && pid.len() <= MAX_ID_BYTES && pid.bytes().all(is_id_char) {
                return Some((pid.to_string(), "playlist"));
            }
        }
    }
    None
}

fn parse_two_row_item(item: MusicTwoRowItem) -> Option<CatalogItemRef> {
    let title_nav = item
        .title
        .as_ref()
        .and_then(|t| t.runs.first())
        .and_then(|r| r.navigation_endpoint.as_ref());
    let (provider_id, kind) = item
        .navigation_endpoint
        .as_ref()
        .and_then(classify_nav_endpoint)
        .or_else(|| title_nav.and_then(classify_nav_endpoint))?;

    let title = join_runs(item.title.as_ref(), MAX_TEXT_BYTES)?;
    let subtitle = join_runs(item.subtitle.as_ref(), MAX_TEXT_BYTES);
    let artwork_url = extract_catalog_artwork(item.thumbnail_renderer.as_ref());
    let explicit = has_explicit_badge(&item.subtitle_badges).then_some(true);

    Some(CatalogItemRef {
        provider_id,
        kind: kind.to_string(),
        title,
        subtitle,
        artwork_url,
        explicit,
    })
}

fn extract_list_item_video_id_and_type(item: &CatalogListItem) -> (Option<String>, Option<String>) {
    let first_watch = item
        .flex_columns
        .first()
        .and_then(|c| c.music_responsive_list_item_flex_column_renderer.as_ref())
        .and_then(|r| r.text.as_ref())
        .and_then(|t| t.runs.first())
        .and_then(|r| r.navigation_endpoint.as_ref())
        .and_then(|n| n.watch_endpoint.as_ref());

    let overlay_watch = item
        .overlay
        .as_ref()
        .and_then(|o| o.music_item_thumbnail_overlay_renderer.as_ref())
        .and_then(|r| r.content.as_ref())
        .and_then(|c| c.music_play_button_renderer.as_ref())
        .and_then(|b| b.play_navigation_endpoint.as_ref())
        .and_then(|n| n.watch_endpoint.as_ref());

    let video_id = item
        .playlist_item_data
        .as_ref()
        .and_then(|d| d.video_id.as_deref())
        .or_else(|| first_watch.and_then(|w| w.video_id.as_deref()))
        .or_else(|| overlay_watch.and_then(|w| w.video_id.as_deref()))
        .map(str::trim)
        .filter(|s| is_video_id(s))
        .map(String::from);

    let music_video_type = first_watch
        .or(overlay_watch)
        .and_then(|w| w.watch_endpoint_music_supported_configs.as_ref())
        .and_then(|c| c.watch_endpoint_music_config.as_ref())
        .and_then(|m| m.music_video_type.clone());

    (video_id, music_video_type)
}

fn parse_list_item_ref(item: CatalogListItem) -> Option<CatalogItemRef> {
    let (video_id, _) = extract_list_item_video_id_and_type(&item);
    let title_nav = item
        .flex_columns
        .first()
        .and_then(|c| c.music_responsive_list_item_flex_column_renderer.as_ref())
        .and_then(|r| r.text.as_ref())
        .and_then(|t| t.runs.first())
        .and_then(|r| r.navigation_endpoint.as_ref());

    let (provider_id, kind) = if let Some(vid) = video_id {
        (vid, "track")
    } else {
        item.navigation_endpoint
            .as_ref()
            .and_then(classify_nav_endpoint)
            .or_else(|| title_nav.and_then(classify_nav_endpoint))?
    };

    let title = item
        .flex_columns
        .first()
        .and_then(|c| c.music_responsive_list_item_flex_column_renderer.as_ref())
        .and_then(|r| join_runs(r.text.as_ref(), MAX_TEXT_BYTES))?;

    let subtitle = item
        .flex_columns
        .get(1)
        .and_then(|c| c.music_responsive_list_item_flex_column_renderer.as_ref())
        .and_then(|r| join_runs(r.text.as_ref(), MAX_TEXT_BYTES));

    let artwork_url = extract_catalog_artwork(item.thumbnail.as_ref());
    let explicit = has_explicit_badge(&item.badges).then_some(true);

    Some(CatalogItemRef {
        provider_id,
        kind: kind.to_string(),
        title,
        subtitle,
        artwork_url,
        explicit,
    })
}

fn is_separator_or_label(text: &str) -> bool {
    matches!(
        text,
        "•" | "&" | "," | "and" | "Song" | "Video" | "Album" | "Single" | "EP" | "Playlist"
    )
}

fn looks_like_stats(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("plays")
        || lower.contains("views")
        || lower.contains("monthly")
        || lower.contains("listeners")
        || lower.contains("subscribers")
}

fn parse_year(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    if trimmed.len() == 4 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let y: u32 = trimmed.parse().ok()?;
        if (1900..=2100).contains(&y) {
            return Some(y);
        }
    }
    None
}

fn parse_track_count(runs: Option<&CatalogTextRuns>) -> Option<u32> {
    let runs = runs?;
    for run in &runs.runs {
        let text = match run.text.as_deref().map(str::trim) {
            Some(t) if !t.is_empty() => t,
            _ => continue,
        };
        let Some((first, rest)) = text.split_once(char::is_whitespace) else {
            continue;
        };
        let rest_lower = rest.trim().to_ascii_lowercase();
        if rest_lower.is_empty()
            || rest_lower.contains("view")
            || rest_lower.contains("play")
            || rest_lower.contains("hour")
            || rest_lower.contains("min")
            || rest_lower.contains("sec")
            || rest_lower.contains("hr")
            || rest_lower.contains("subscriber")
            || rest_lower.contains("listener")
            || rest_lower.contains("vue")
            || rest_lower.contains("heure")
        {
            continue;
        }
        let cleaned: String = first
            .chars()
            .filter(|c| !matches!(c, ',' | '\u{00a0}' | '\u{202f}'))
            .collect();
        if !cleaned.is_empty() && cleaned.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(count) = cleaned.parse::<u32>() {
                return Some(count);
            }
        }
    }
    None
}

struct TrackDefaults<'a> {
    artists: &'a [String],
    album: Option<&'a str>,
    album_id: Option<&'a str>,
    artwork_url: Option<&'a str>,
    fallback_track_number: Option<u32>,
}

fn parse_catalog_track(
    item: CatalogListItem,
    defaults: &TrackDefaults<'_>,
) -> Option<CatalogTrack> {
    let (video_id, music_video_type) = extract_list_item_video_id_and_type(&item);
    let provider_id = video_id?;

    let title = item
        .flex_columns
        .first()
        .and_then(|c| c.music_responsive_list_item_flex_column_renderer.as_ref())
        .and_then(|r| join_runs(r.text.as_ref(), MAX_TEXT_BYTES))?;

    let explicit_badge = has_explicit_badge(&item.badges);

    let track_number = item
        .index
        .as_ref()
        .and_then(|idx| join_runs(Some(idx), 16))
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&n| n >= 1)
        .or(defaults.fallback_track_number);

    let mut duration_ms: Option<u64> = None;
    for col in &item.fixed_columns {
        if let Some(runs) = col
            .music_responsive_list_item_fixed_column_renderer
            .as_ref()
            .and_then(|r| r.text.as_ref())
        {
            for run in &runs.runs {
                if let Some(ms) = run.text.as_deref().and_then(parse_duration_ms) {
                    duration_ms = Some(ms);
                    break;
                }
            }
        }
        if duration_ms.is_some() {
            break;
        }
    }

    let mut artists: Vec<String> = Vec::new();
    let mut fallback_artists: Vec<String> = Vec::new();
    let mut album: Option<String> = None;
    let mut album_id: Option<String> = None;
    let mut is_video = matches!(music_video_type.as_deref(), Some("MUSIC_VIDEO_TYPE_OMV"));

    for (col_idx, col) in item.flex_columns.iter().enumerate().skip(1) {
        let Some(runs) = col
            .music_responsive_list_item_flex_column_renderer
            .as_ref()
            .and_then(|r| r.text.as_ref())
        else {
            continue;
        };
        for run in &runs.runs {
            let Some(text) = run.text.as_deref().map(str::trim) else {
                continue;
            };
            if text.is_empty() || text.len() > MAX_TEXT_BYTES || is_separator_or_label(text) {
                if text == "Video" {
                    is_video = true;
                }
                continue;
            }
            if let Some(ms) = parse_duration_ms(text) {
                if duration_ms.is_none() {
                    duration_ms = Some(ms);
                }
                continue;
            }
            let browse = run
                .navigation_endpoint
                .as_ref()
                .and_then(|n| n.browse_endpoint.as_ref());
            let page_type = browse.and_then(browse_page_type);
            match page_type {
                Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL") => {
                    if artists.len() < MAX_ARTISTS && !artists.iter().any(|a| a == text) {
                        artists.push(text.to_string());
                    }
                }
                Some("MUSIC_PAGE_TYPE_ALBUM") => {
                    if album.is_none() {
                        album = Some(text.to_string());
                        album_id = browse
                            .and_then(|b| b.browse_id.as_deref())
                            .map(str::trim)
                            .filter(|s| {
                                !s.is_empty()
                                    && s.len() <= MAX_ID_BYTES
                                    && s.bytes().all(is_id_char)
                            })
                            .map(String::from);
                    }
                }
                None if col_idx == 1
                    && !looks_like_stats(text)
                    && parse_year(text).is_none()
                    && fallback_artists.len() < MAX_ARTISTS
                    && !fallback_artists.iter().any(|a| a == text) =>
                {
                    fallback_artists.push(text.to_string());
                }
                _ => {}
            }
        }
    }

    if artists.is_empty() {
        artists = fallback_artists;
    }
    if artists.is_empty() {
        artists = defaults.artists.to_vec();
    }
    if album.is_none() {
        album = defaults.album.map(String::from);
    }
    if album_id.is_none() {
        album_id = defaults.album_id.map(String::from);
    }

    let artwork_url = extract_catalog_artwork(item.thumbnail.as_ref())
        .or_else(|| defaults.artwork_url.map(String::from));

    let source_label = if is_video {
        None
    } else {
        match music_video_type.as_deref() {
            Some("MUSIC_VIDEO_TYPE_ATV") => Some("art_track"),
            Some("MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC") => Some("official_audio"),
            _ => None,
        }
    };
    let hints = extract_edition_hints(&title, explicit_badge, is_video, source_label);
    let edition_hints = has_edition_hints(&hints).then_some(hints);

    Some(CatalogTrack {
        provider_id,
        title,
        artists,
        album,
        album_id,
        track_number,
        disc_number: None,
        duration_ms,
        isrc: None,
        artwork_url,
        edition_hints,
    })
}

fn has_edition_hints(hints: &EditionHints) -> bool {
    hints.live.is_some()
        || hints.remix.is_some()
        || hints.remaster.is_some()
        || hints.acoustic.is_some()
        || hints.instrumental.is_some()
        || hints.radio_edit.is_some()
        || hints.explicit.is_some()
        || hints.clean.is_some()
        || hints.music_video.is_some()
        || !hints.labels.is_empty()
}

fn parse_carousel_shelf(shelf: MusicCarouselShelf) -> Option<CatalogShelf> {
    let basic = shelf
        .header
        .and_then(|h| h.music_carousel_shelf_basic_header_renderer)?;
    let title = join_runs(basic.title.as_ref(), MAX_TEXT_BYTES)?;
    let subtitle = join_runs(basic.strapline.as_ref(), MAX_TEXT_BYTES);
    let id = basic
        .title
        .as_ref()
        .and_then(|t| t.runs.first())
        .and_then(|r| r.navigation_endpoint.as_ref())
        .and_then(|n| n.browse_endpoint.as_ref())
        .and_then(|b| b.browse_id.as_deref())
        .or_else(|| {
            basic
                .more_content_button
                .as_ref()
                .and_then(|b| b.button_renderer.as_ref())
                .and_then(|r| r.navigation_endpoint.as_ref())
                .and_then(|n| n.browse_endpoint.as_ref())
                .and_then(|b| b.browse_id.as_deref())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_ID_BYTES && s.bytes().all(is_id_char))
        .map(String::from);

    let items: Vec<CatalogItemRef> = shelf
        .contents
        .into_iter()
        .filter_map(|entry| {
            if let Some(two_row) = entry.music_two_row_item_renderer {
                parse_two_row_item(two_row)
            } else if let Some(list) = entry.music_responsive_list_item_renderer {
                parse_list_item_ref(list)
            } else {
                None
            }
        })
        .collect();

    if items.is_empty() {
        return None;
    }

    Some(CatalogShelf {
        id,
        title,
        subtitle,
        items,
    })
}

fn parse_music_shelf_as_catalog_shelf(shelf: CatalogMusicShelf) -> Option<CatalogShelf> {
    let title = join_runs(shelf.title.as_ref(), MAX_TEXT_BYTES)?;
    let subtitle = join_runs(shelf.strapline.as_ref(), MAX_TEXT_BYTES);
    let id = shelf
        .bottom_endpoint
        .as_ref()
        .and_then(|n| n.browse_endpoint.as_ref())
        .and_then(|b| b.browse_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_ID_BYTES && s.bytes().all(is_id_char))
        .map(String::from);

    let items: Vec<CatalogItemRef> = shelf
        .contents
        .into_iter()
        .filter_map(|entry| {
            if let Some(list) = entry.music_responsive_list_item_renderer {
                parse_list_item_ref(list)
            } else if let Some(two_row) = entry.music_two_row_item_renderer {
                parse_two_row_item(two_row)
            } else {
                None
            }
        })
        .collect();

    if items.is_empty() {
        return None;
    }

    Some(CatalogShelf {
        id,
        title,
        subtitle,
        items,
    })
}

fn extract_section_list_from_tabs(tabs: Vec<BrowseTabEntry>) -> Option<BrowseSectionList> {
    tabs.into_iter().find_map(|t| {
        t.tab_renderer
            .and_then(|r| r.content)
            .and_then(|c| c.section_list_renderer)
    })
}

fn unwrap_editable_header(mut header: BrowseHeader) -> BrowseHeader {
    if let Some(editable) = header.music_editable_playlist_detail_header_renderer.take() {
        if let Some(inner) = editable.header {
            return *inner;
        }
    }
    header
}

fn extract_header_from_sections(sections: &mut Vec<BrowseSection>) -> Option<BrowseHeader> {
    let mut found = None;
    sections.retain_mut(|sec| {
        if found.is_some() {
            return true;
        }
        if let Some(h) = sec.music_responsive_header_renderer.take() {
            found = Some(BrowseHeader {
                music_responsive_header_renderer: Some(h),
                ..Default::default()
            });
            return false;
        }
        if let Some(h) = sec.music_detail_header_renderer.take() {
            found = Some(BrowseHeader {
                music_detail_header_renderer: Some(h),
                ..Default::default()
            });
            return false;
        }
        if let Some(h) = sec.music_editable_playlist_detail_header_renderer.take() {
            found = Some(unwrap_editable_header(BrowseHeader {
                music_editable_playlist_detail_header_renderer: Some(h),
                ..Default::default()
            }));
            return false;
        }
        true
    });
    found
}

fn extract_artists_and_ids_from_runs(
    runs: Option<&CatalogTextRuns>,
    allow_untyped: bool,
) -> (Vec<String>, Vec<String>) {
    let mut artists = Vec::new();
    let mut artist_ids = Vec::new();
    let mut untyped = Vec::new();
    let Some(runs) = runs else {
        return (artists, artist_ids);
    };
    for run in &runs.runs {
        let Some(text) = run.text.as_deref().map(str::trim) else {
            continue;
        };
        if text.is_empty()
            || text.len() > MAX_TEXT_BYTES
            || is_separator_or_label(text)
            || parse_year(text).is_some()
            || looks_like_stats(text)
        {
            continue;
        }
        let browse = run
            .navigation_endpoint
            .as_ref()
            .and_then(|n| n.browse_endpoint.as_ref());
        let page_type = browse.and_then(browse_page_type);
        if matches!(
            page_type,
            Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL")
        ) {
            if artists.len() < MAX_ARTISTS && !artists.iter().any(|a| a == text) {
                artists.push(text.to_string());
                if let Some(bid) = browse
                    .and_then(|b| b.browse_id.as_deref())
                    .map(str::trim)
                    .filter(|s| {
                        !s.is_empty() && s.len() <= MAX_ID_BYTES && s.bytes().all(is_id_char)
                    })
                {
                    if !artist_ids.iter().any(|id| id == bid) {
                        artist_ids.push(bid.to_string());
                    }
                }
            }
        } else if allow_untyped
            && page_type.is_none()
            && untyped.len() < MAX_ARTISTS
            && !untyped.iter().any(|a| a == text)
        {
            untyped.push(text.to_string());
        }
    }
    if artists.is_empty() && allow_untyped {
        artists = untyped;
    }
    (artists, artist_ids)
}

fn extract_year_from_runs(runs: Option<&CatalogTextRuns>) -> Option<u32> {
    runs?
        .runs
        .iter()
        .filter_map(|r| r.text.as_deref())
        .find_map(parse_year)
}

// --- Method Parsers ---

fn parse_catalog_home_response(
    body: &[u8],
    is_continuation: bool,
) -> Result<CatalogHomeOutput, ContractError> {
    let parsed = decode_browse_response(body)?;

    let section_list = if is_continuation {
        parsed
            .continuation_contents
            .and_then(|c| c.section_list_continuation)
            .or_else(|| {
                parsed.contents.and_then(|c| {
                    c.single_column_browse_results_renderer
                        .and_then(|t| extract_section_list_from_tabs(t.tabs))
                })
            })
    } else {
        parsed
            .contents
            .and_then(|c| {
                c.single_column_browse_results_renderer
                    .and_then(|t| extract_section_list_from_tabs(t.tabs))
                    .or_else(|| {
                        c.two_column_browse_results_renderer.and_then(|tc| {
                            tc.secondary_contents
                                .and_then(|s| s.section_list_renderer)
                                .or_else(|| extract_section_list_from_tabs(tc.tabs))
                        })
                    })
            })
            .or_else(|| {
                parsed
                    .continuation_contents
                    .and_then(|c| c.section_list_continuation)
            })
    }
    .ok_or_else(|| ContractError::malformed("CATALOG_HOME_MALFORMED"))?;

    let mut continuation = extract_continuation_token(&section_list.continuations);
    let mut shelves = Vec::new();

    for section in section_list.contents {
        if let Some(carousel) = section.music_carousel_shelf_renderer {
            if let Some(shelf) = parse_carousel_shelf(carousel) {
                shelves.push(shelf);
            }
        } else if let Some(music_shelf) = section.music_shelf_renderer {
            if continuation.is_none() {
                continuation = extract_continuation_token(&music_shelf.continuations);
            }
            if let Some(shelf) = parse_music_shelf_as_catalog_shelf(music_shelf) {
                shelves.push(shelf);
            }
        } else if let Some(cont_item) = section.continuation_item_renderer {
            if continuation.is_none() {
                continuation = extract_continuation_item_token(Some(&cont_item));
            }
        }
    }

    Ok(CatalogHomeOutput {
        shelves,
        continuation,
    })
}

fn parse_catalog_album_response(
    body: &[u8],
    provider_id: &str,
) -> Result<CatalogAlbumOutput, ContractError> {
    let parsed = decode_browse_response(body)?;
    let mut top_header = parsed.header.map(unwrap_editable_header);
    let mut sections = Vec::new();

    if let Some(contents) = parsed.contents {
        if let Some(two_col) = contents.two_column_browse_results_renderer {
            if let Some(mut left) = extract_section_list_from_tabs(two_col.tabs) {
                if top_header.is_none() {
                    top_header = extract_header_from_sections(&mut left.contents);
                }
                sections.extend(left.contents);
            }
            if let Some(right) = two_col
                .secondary_contents
                .and_then(|s| s.section_list_renderer)
            {
                sections.extend(right.contents);
            }
        } else if let Some(single) = contents.single_column_browse_results_renderer {
            if let Some(mut sl) = extract_section_list_from_tabs(single.tabs) {
                if top_header.is_none() {
                    top_header = extract_header_from_sections(&mut sl.contents);
                }
                sections.extend(sl.contents);
            }
        }
    }

    let header = top_header.ok_or_else(|| ContractError::malformed("CATALOG_ALBUM_MALFORMED"))?;

    let (title, artists, artist_ids, year, artwork_url, mut description) = if let Some(h) =
        header.music_responsive_header_renderer
    {
        let title = join_runs(h.title.as_ref(), MAX_TEXT_BYTES)
            .ok_or_else(|| ContractError::malformed("CATALOG_ALBUM_MALFORMED"))?;
        let (mut artists, mut artist_ids) =
            extract_artists_and_ids_from_runs(h.strapline_text_one.as_ref(), true);
        if artists.is_empty() {
            let (sub_artists, sub_ids) =
                extract_artists_and_ids_from_runs(h.subtitle.as_ref(), false);
            artists = sub_artists;
            artist_ids = sub_ids;
        }
        let year = extract_year_from_runs(h.subtitle.as_ref())
            .or_else(|| extract_year_from_runs(h.second_subtitle.as_ref()));
        let artwork_url = extract_catalog_artwork(h.thumbnail.as_ref());
        let description = extract_description(h.description.as_ref());
        (title, artists, artist_ids, year, artwork_url, description)
    } else if let Some(h) = header.music_detail_header_renderer {
        let title = join_runs(h.title.as_ref(), MAX_TEXT_BYTES)
            .ok_or_else(|| ContractError::malformed("CATALOG_ALBUM_MALFORMED"))?;
        let (artists, artist_ids) = extract_artists_and_ids_from_runs(h.subtitle.as_ref(), true);
        let year = extract_year_from_runs(h.subtitle.as_ref())
            .or_else(|| extract_year_from_runs(h.second_subtitle.as_ref()));
        let artwork_url = extract_catalog_artwork(h.thumbnail.as_ref());
        let description = extract_description(h.description.as_ref());
        (title, artists, artist_ids, year, artwork_url, description)
    } else {
        return Err(ContractError::malformed("CATALOG_ALBUM_MALFORMED"));
    };

    let mut tracks = Vec::new();
    for section in sections {
        if description.is_none() {
            if let Some(desc_shelf) = section.music_description_shelf_renderer {
                description = desc_shelf
                    .description
                    .as_ref()
                    .and_then(|r| join_description_runs(&r.runs));
            }
        }
        let shelf = section
            .music_shelf_renderer
            .or(section.music_playlist_shelf_renderer);
        if let Some(shelf) = shelf {
            if tracks.is_empty() {
                for (idx, entry) in shelf.contents.into_iter().enumerate() {
                    let Some(list_item) = entry.music_responsive_list_item_renderer else {
                        continue;
                    };
                    let defaults = TrackDefaults {
                        artists: &artists,
                        album: Some(&title),
                        album_id: Some(provider_id),
                        artwork_url: artwork_url.as_deref(),
                        fallback_track_number: Some((idx + 1) as u32),
                    };
                    if let Some(track) = parse_catalog_track(list_item, &defaults) {
                        tracks.push(track);
                    }
                }
            }
        }
    }

    Ok(CatalogAlbumOutput {
        provider_id: provider_id.to_string(),
        title,
        artists,
        artist_ids,
        year,
        artwork_url,
        description,
        tracks,
    })
}

fn parse_catalog_artist_response(
    body: &[u8],
    provider_id: &str,
) -> Result<CatalogArtistOutput, ContractError> {
    let parsed = decode_browse_response(body)?;
    let header = parsed
        .header
        .ok_or_else(|| ContractError::malformed("CATALOG_ARTIST_MALFORMED"))?;

    let (name, artwork_url, mut description) =
        if let Some(h) = header.music_immersive_header_renderer {
            let name = join_runs(h.title.as_ref(), MAX_TEXT_BYTES)
                .ok_or_else(|| ContractError::malformed("CATALOG_ARTIST_MALFORMED"))?;
            let artwork_url = extract_catalog_artwork(h.thumbnail.as_ref());
            let description = extract_description(h.description.as_ref());
            (name, artwork_url, description)
        } else if let Some(h) = header.music_visual_header_renderer {
            let name = join_runs(h.title.as_ref(), MAX_TEXT_BYTES)
                .ok_or_else(|| ContractError::malformed("CATALOG_ARTIST_MALFORMED"))?;
            let artwork_url = extract_catalog_artwork(h.foreground_thumbnail.as_ref())
                .or_else(|| extract_catalog_artwork(h.thumbnail.as_ref()));
            (name, artwork_url, None)
        } else {
            return Err(ContractError::malformed("CATALOG_ARTIST_MALFORMED"));
        };

    let section_list = parsed
        .contents
        .and_then(|c| {
            c.single_column_browse_results_renderer
                .and_then(|t| extract_section_list_from_tabs(t.tabs))
                .or_else(|| {
                    c.two_column_browse_results_renderer.and_then(|tc| {
                        tc.secondary_contents
                            .and_then(|s| s.section_list_renderer)
                            .or_else(|| extract_section_list_from_tabs(tc.tabs))
                    })
                })
        })
        .ok_or_else(|| ContractError::malformed("CATALOG_ARTIST_MALFORMED"))?;

    let default_artists = vec![name.clone()];
    let mut top_tracks = Vec::new();
    let mut shelves = Vec::new();

    for section in section_list.contents {
        if let Some(desc_shelf) = section.music_description_shelf_renderer {
            if description.is_none() {
                description = desc_shelf
                    .description
                    .as_ref()
                    .and_then(|r| join_description_runs(&r.runs));
            }
        } else if let Some(music_shelf) = section.music_shelf_renderer {
            if top_tracks.is_empty() {
                for entry in music_shelf.contents {
                    let Some(list_item) = entry.music_responsive_list_item_renderer else {
                        continue;
                    };
                    let defaults = TrackDefaults {
                        artists: &default_artists,
                        album: None,
                        album_id: None,
                        artwork_url: None,
                        fallback_track_number: None,
                    };
                    if let Some(track) = parse_catalog_track(list_item, &defaults) {
                        top_tracks.push(track);
                    }
                }
            } else if let Some(shelf) = parse_music_shelf_as_catalog_shelf(music_shelf) {
                shelves.push(shelf);
            }
        } else if let Some(carousel) = section.music_carousel_shelf_renderer {
            if let Some(shelf) = parse_carousel_shelf(carousel) {
                shelves.push(shelf);
            }
        }
    }

    Ok(CatalogArtistOutput {
        provider_id: provider_id.to_string(),
        name,
        artwork_url,
        description,
        top_tracks,
        shelves,
    })
}

fn extract_playlist_author(
    strapline: Option<&CatalogTextRuns>,
    facepile: Option<&Facepile>,
    subtitle: Option<&CatalogTextRuns>,
) -> Option<String> {
    if let Some(text) = join_runs(strapline, MAX_TEXT_BYTES) {
        return Some(text);
    }
    if let Some(text) = facepile
        .and_then(|f| f.avatar_stack_view_model.as_ref())
        .and_then(|a| a.text.as_ref())
        .and_then(|t| t.content.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_TEXT_BYTES)
    {
        return Some(text.to_string());
    }
    let runs = subtitle?;
    let mut parts = Vec::new();
    for run in &runs.runs {
        let Some(text) = run.text.as_deref().map(str::trim) else {
            continue;
        };
        if text.is_empty()
            || text.len() > MAX_TEXT_BYTES
            || is_separator_or_label(text)
            || parse_year(text).is_some()
            || looks_like_stats(text)
        {
            continue;
        }
        parts.push(text);
    }
    if parts.is_empty() {
        None
    } else {
        let joined = parts.join(", ");
        Some(truncate_utf8(&joined, MAX_TEXT_BYTES).to_string())
    }
}

fn parse_playlist_track_entries(
    entries: Vec<ShelfItemEntry>,
    tracks: &mut Vec<CatalogTrack>,
    continuation: &mut Option<String>,
) {
    let empty_artists: &[String] = &[];
    let defaults = TrackDefaults {
        artists: empty_artists,
        album: None,
        album_id: None,
        artwork_url: None,
        fallback_track_number: None,
    };
    for entry in entries {
        if let Some(list_item) = entry.music_responsive_list_item_renderer {
            if let Some(track) = parse_catalog_track(list_item, &defaults) {
                tracks.push(track);
            }
        } else if let Some(cont_item) = entry.continuation_item_renderer {
            if continuation.is_none() {
                *continuation = extract_continuation_item_token(Some(&cont_item));
            }
        }
    }
}

fn parse_catalog_playlist_response(
    body: &[u8],
    provider_id: &str,
    is_continuation: bool,
) -> Result<CatalogPlaylistOutput, ContractError> {
    let parsed = decode_browse_response(body)?;
    let mut top_header = parsed.header.map(unwrap_editable_header);
    let mut tracks = Vec::new();
    let mut continuation: Option<String> = None;
    let mut found_continuation_container = false;

    if let Some(cont) = parsed.continuation_contents {
        if let Some(shelf) = cont
            .music_playlist_shelf_continuation
            .or(cont.music_shelf_continuation)
        {
            found_continuation_container = true;
            continuation = extract_continuation_token(&shelf.continuations);
            parse_playlist_track_entries(shelf.contents, &mut tracks, &mut continuation);
        } else if let Some(sl) = cont.section_list_continuation {
            found_continuation_container = true;
            continuation = extract_continuation_token(&sl.continuations);
            for sec in sl.contents {
                if let Some(shelf) = sec
                    .music_playlist_shelf_renderer
                    .or(sec.music_shelf_renderer)
                {
                    if continuation.is_none() {
                        continuation = extract_continuation_token(&shelf.continuations);
                    }
                    parse_playlist_track_entries(shelf.contents, &mut tracks, &mut continuation);
                } else if let Some(cont_item) = sec.continuation_item_renderer {
                    if continuation.is_none() {
                        continuation = extract_continuation_item_token(Some(&cont_item));
                    }
                }
            }
        }
    }

    for action in parsed.on_response_received_actions {
        if let Some(append) = action.append_continuation_items_action {
            found_continuation_container = true;
            parse_playlist_track_entries(append.continuation_items, &mut tracks, &mut continuation);
        }
    }

    let mut sections = Vec::new();
    if let Some(contents) = parsed.contents {
        if let Some(two_col) = contents.two_column_browse_results_renderer {
            if let Some(mut left) = extract_section_list_from_tabs(two_col.tabs) {
                if top_header.is_none() {
                    top_header = extract_header_from_sections(&mut left.contents);
                }
                sections.extend(left.contents);
            }
            if let Some(right) = two_col
                .secondary_contents
                .and_then(|s| s.section_list_renderer)
            {
                if continuation.is_none() {
                    continuation = extract_continuation_token(&right.continuations);
                }
                sections.extend(right.contents);
            }
        } else if let Some(single) = contents.single_column_browse_results_renderer {
            if let Some(mut sl) = extract_section_list_from_tabs(single.tabs) {
                if top_header.is_none() {
                    top_header = extract_header_from_sections(&mut sl.contents);
                }
                if continuation.is_none() {
                    continuation = extract_continuation_token(&sl.continuations);
                }
                sections.extend(sl.contents);
            }
        }
    }

    let (title, author, artwork_url, mut description, track_count) =
        if let Some(header) = top_header {
            if let Some(h) = header.music_responsive_header_renderer {
                let title = join_runs(h.title.as_ref(), MAX_TEXT_BYTES)
                    .ok_or_else(|| ContractError::malformed("CATALOG_PLAYLIST_MALFORMED"))?;
                let author = extract_playlist_author(
                    h.strapline_text_one.as_ref(),
                    h.facepile.as_ref(),
                    h.subtitle.as_ref(),
                );
                let artwork_url = extract_catalog_artwork(h.thumbnail.as_ref());
                let description = extract_description(h.description.as_ref());
                let track_count = parse_track_count(h.second_subtitle.as_ref());
                (title, author, artwork_url, description, track_count)
            } else if let Some(h) = header.music_detail_header_renderer {
                let title = join_runs(h.title.as_ref(), MAX_TEXT_BYTES)
                    .ok_or_else(|| ContractError::malformed("CATALOG_PLAYLIST_MALFORMED"))?;
                let author = extract_playlist_author(None, None, h.subtitle.as_ref());
                let artwork_url = extract_catalog_artwork(h.thumbnail.as_ref());
                let description = extract_description(h.description.as_ref());
                let track_count = parse_track_count(h.second_subtitle.as_ref());
                (title, author, artwork_url, description, track_count)
            } else {
                return Err(ContractError::malformed("CATALOG_PLAYLIST_MALFORMED"));
            }
        } else if is_continuation && found_continuation_container {
            (provider_id.to_string(), None, None, None, None)
        } else {
            return Err(ContractError::malformed("CATALOG_PLAYLIST_MALFORMED"));
        };

    for section in sections {
        if description.is_none() {
            if let Some(desc_shelf) = section.music_description_shelf_renderer {
                description = desc_shelf
                    .description
                    .as_ref()
                    .and_then(|r| join_description_runs(&r.runs));
            }
        }
        if let Some(shelf) = section
            .music_playlist_shelf_renderer
            .or(section.music_shelf_renderer)
        {
            if continuation.is_none() {
                continuation = extract_continuation_token(&shelf.continuations);
            }
            parse_playlist_track_entries(shelf.contents, &mut tracks, &mut continuation);
        } else if let Some(cont_item) = section.continuation_item_renderer {
            if continuation.is_none() {
                continuation = extract_continuation_item_token(Some(&cont_item));
            }
        }
    }

    Ok(CatalogPlaylistOutput {
        provider_id: provider_id.to_string(),
        title,
        author,
        artwork_url,
        description,
        track_count,
        tracks,
        continuation,
    })
}

// --- Public Handlers ---

pub(crate) fn handle_catalog_home(
    input: CatalogHomeInput,
) -> Result<CatalogHomeOutput, ContractError> {
    let continuation = validate_catalog_home_input(&input)?;
    let body = if let Some(token) = continuation {
        innertube_browse(None, Some(token), input.locale.as_deref())?
    } else {
        innertube_browse(Some(HOME_BROWSE_ID), None, input.locale.as_deref())?
    };
    parse_catalog_home_response(&body, continuation.is_some())
}

pub(crate) fn handle_catalog_album(
    input: CatalogAlbumInput,
) -> Result<CatalogAlbumOutput, ContractError> {
    let (provider_id, browse_id) = validate_catalog_album_input(&input)?;
    let body = innertube_browse(Some(&browse_id), None, input.locale.as_deref())?;
    parse_catalog_album_response(&body, provider_id)
}

pub(crate) fn handle_catalog_artist(
    input: CatalogArtistInput,
) -> Result<CatalogArtistOutput, ContractError> {
    let provider_id = validate_catalog_artist_input(&input)?;
    let body = innertube_browse(Some(provider_id), None, input.locale.as_deref())?;
    parse_catalog_artist_response(&body, provider_id)
}

pub(crate) fn handle_catalog_playlist(
    input: CatalogPlaylistInput,
) -> Result<CatalogPlaylistOutput, ContractError> {
    let (provider_id, browse_id, continuation) = validate_catalog_playlist_input(&input)?;
    let body = if let Some(token) = continuation {
        innertube_browse(None, Some(token), input.locale.as_deref())?
    } else {
        innertube_browse(Some(&browse_id), None, input.locale.as_deref())?
    };
    parse_catalog_playlist_response(&body, provider_id, continuation.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vehicoule_contract::ErrorCode;

    #[test]
    fn catalog_home_parses_carousels_responsive_shelves_and_continuation() {
        let body = r#"{
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": {
                                                            "runs": [{
                                                                "text": "Featured picks",
                                                                "navigationEndpoint": {
                                                                    "browseEndpoint": { "browseId": "FEmusic_explore" }
                                                                }
                                                            }]
                                                        },
                                                        "strapline": { "runs": [{ "text": "FOR YOU" }] }
                                                    }
                                                },
                                                "contents": [
                                                    {
                                                        "musicTwoRowItemRenderer": {
                                                            "title": { "runs": [{ "text": "Random Access Memories" }] },
                                                            "subtitle": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "Daft Punk" }] },
                                                            "subtitleBadges": [{ "musicInlineBadgeRenderer": { "icon": { "iconType": "MUSIC_EXPLICIT_BADGE" } } }],
                                                            "thumbnailRenderer": {
                                                                "musicThumbnailRenderer": {
                                                                    "thumbnail": {
                                                                        "thumbnails": [
                                                                            { "url": "https://lh3.googleusercontent.com/ram=w226-h226-l90-rj", "width": 226, "height": 226 }
                                                                        ]
                                                                    }
                                                                }
                                                            },
                                                            "navigationEndpoint": {
                                                                "browseEndpoint": {
                                                                    "browseId": "MPREb_ram123456",
                                                                    "browseEndpointContextSupportedConfigs": {
                                                                        "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    },
                                                    {
                                                        "musicTwoRowItemRenderer": {
                                                            "title": { "runs": [{ "text": "Daft Punk" }] },
                                                            "subtitle": { "runs": [{ "text": "Artist" }] },
                                                            "navigationEndpoint": {
                                                                "browseEndpoint": {
                                                                    "browseId": "UC_kRDKYrUlrbtrSiyu5Tflg",
                                                                    "browseEndpointContextSupportedConfigs": {
                                                                        "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ARTIST" }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    },
                                                    {
                                                        "musicTwoRowItemRenderer": {
                                                            "title": { "runs": [{ "text": "French Touch Essentials" }] },
                                                            "subtitle": { "runs": [{ "text": "YouTube Music" }] },
                                                            "navigationEndpoint": {
                                                                "browseEndpoint": {
                                                                    "browseId": "VLRDCLAK5uy_abc123",
                                                                    "browseEndpointContextSupportedConfigs": {
                                                                        "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_PLAYLIST" }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    },
                                                    {
                                                        "musicTwoRowItemRenderer": {
                                                            "title": { "runs": [{ "text": "Get Lucky" }] },
                                                            "subtitle": { "runs": [{ "text": "Daft Punk" }] },
                                                            "navigationEndpoint": {
                                                                "watchEndpoint": { "videoId": "5NV6Rdv1a3I" }
                                                            }
                                                        }
                                                    }
                                                ]
                                            }
                                        },
                                        {
                                            "musicShelfRenderer": {
                                                "title": { "runs": [{ "text": "Quick picks" }] },
                                                "contents": [{
                                                    "musicResponsiveListItemRenderer": {
                                                        "playlistItemData": { "videoId": "BSTsnWoslP4" },
                                                        "flexColumns": [
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Bohemian Rhapsody" }] } } },
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Queen" }, { "text": " • " }, { "text": "A Night at the Opera" }] } } }
                                                        ],
                                                        "thumbnail": {
                                                            "musicThumbnailRenderer": {
                                                                "thumbnail": {
                                                                    "thumbnails": [
                                                                        { "url": "https://lh3.googleusercontent.com/queen=w120-h120-l90-rj", "width": 120, "height": 120 }
                                                                    ]
                                                                }
                                                            }
                                                        }
                                                    }
                                                }]
                                            }
                                        }
                                    ],
                                    "continuations": [{
                                        "nextContinuationData": { "continuation": "4qmFsgJSEgtGRW11c2ljX2hvbWU%3D" }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        }"#;

        let out = parse_catalog_home_response(body.as_bytes(), false).unwrap();
        assert_eq!(out.shelves.len(), 2);
        assert_eq!(
            out.continuation.as_deref(),
            Some("4qmFsgJSEgtGRW11c2ljX2hvbWU%3D")
        );

        let s0 = &out.shelves[0];
        assert_eq!(s0.id.as_deref(), Some("FEmusic_explore"));
        assert_eq!(s0.title, "Featured picks");
        assert_eq!(s0.subtitle.as_deref(), Some("FOR YOU"));
        assert_eq!(s0.items.len(), 4);

        assert_eq!(s0.items[0].provider_id, "MPREb_ram123456");
        assert_eq!(s0.items[0].kind, "album");
        assert_eq!(s0.items[0].explicit, Some(true));
        assert_eq!(
            s0.items[0].artwork_url.as_deref(),
            Some("https://lh3.googleusercontent.com/ram=w544-h544-l90-rj")
        );

        assert_eq!(s0.items[1].provider_id, "UC_kRDKYrUlrbtrSiyu5Tflg");
        assert_eq!(s0.items[1].kind, "artist");
        assert_eq!(s0.items[2].provider_id, "VLRDCLAK5uy_abc123");
        assert_eq!(s0.items[2].kind, "playlist");
        assert_eq!(s0.items[3].provider_id, "5NV6Rdv1a3I");
        assert_eq!(s0.items[3].kind, "track");

        let s1 = &out.shelves[1];
        assert_eq!(s1.title, "Quick picks");
        assert_eq!(s1.items.len(), 1);
        assert_eq!(s1.items[0].provider_id, "BSTsnWoslP4");
        assert_eq!(s1.items[0].kind, "track");
        assert_eq!(
            s1.items[0].subtitle.as_deref(),
            Some("Queen • A Night at the Opera")
        );
        assert_eq!(
            s1.items[0].artwork_url.as_deref(),
            Some("https://lh3.googleusercontent.com/queen=w544-h544-l90-rj")
        );
    }

    #[test]
    fn catalog_home_parses_continuation_and_rejects_unsupported_universe() {
        let err = validate_catalog_home_input(&CatalogHomeInput {
            universe: Some("books".into()),
            locale: None,
            continuation: None,
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::UnsupportedFormat);

        let err_bad_tok = validate_catalog_home_input(&CatalogHomeInput {
            universe: Some("music".into()),
            locale: None,
            continuation: Some("bad token with spaces".into()),
        })
        .unwrap_err();
        assert_eq!(err_bad_tok.code, ErrorCode::UnsupportedFormat);

        let cont_body = br#"{
            "continuationContents": {
                "sectionListContinuation": {
                    "contents": [{
                        "musicCarouselShelfRenderer": {
                            "header": {
                                "musicCarouselShelfBasicHeaderRenderer": {
                                    "title": { "runs": [{ "text": "More albums" }] }
                                }
                            },
                            "contents": [{
                                "musicTwoRowItemRenderer": {
                                    "title": { "runs": [{ "text": "Discovery" }] },
                                    "navigationEndpoint": {
                                        "browseEndpoint": { "browseId": "MPREb_discovery1" }
                                    }
                                }
                            }]
                        }
                    }]
                }
            }
        }"#;
        let out = parse_catalog_home_response(cont_body, true).unwrap();
        assert_eq!(out.shelves.len(), 1);
        assert_eq!(out.shelves[0].items[0].kind, "album");
        assert_eq!(out.continuation, None);
    }

    #[test]
    fn catalog_album_parses_responsive_and_detail_headers_with_artist_inheritance() {
        let responsive_body = r#"{
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicResponsiveHeaderRenderer": {
                                            "title": { "runs": [{ "text": "Random Access Memories" }] },
                                            "subtitle": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "2013" }] },
                                            "straplineTextOne": {
                                                "runs": [{
                                                    "text": "Daft Punk",
                                                    "navigationEndpoint": {
                                                        "browseEndpoint": {
                                                            "browseId": "UC_kRDKYrUlrbtrSiyu5Tflg",
                                                            "browseEndpointContextSupportedConfigs": {
                                                                "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ARTIST" }
                                                            }
                                                        }
                                                    }
                                                }]
                                            },
                                            "thumbnail": {
                                                "musicThumbnailRenderer": {
                                                    "thumbnail": {
                                                        "thumbnails": [
                                                            { "url": "https://lh3.googleusercontent.com/cover=w226-h226-l90-rj", "width": 226, "height": 226 }
                                                        ]
                                                    }
                                                }
                                            },
                                            "description": {
                                                "musicDescriptionShelfRenderer": {
                                                    "description": { "runs": [{ "text": "Fourth studio album by Daft Punk." }] }
                                                }
                                            }
                                        }
                                    }]
                                }
                            }
                        }
                    }],
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "musicShelfRenderer": {
                                    "contents": [
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "playlistItemData": { "videoId": "IluRBvnYMoY" },
                                                "index": { "runs": [{ "text": "1" }] },
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Give Life Back to Music" }] } } }
                                                ],
                                                "fixedColumns": [
                                                    { "musicResponsiveListItemFixedColumnRenderer": { "text": { "runs": [{ "text": "4:35" }] } } }
                                                ]
                                            }
                                        },
                                        {
                                            "musicResponsiveListItemRenderer": {
                                                "playlistItemData": { "videoId": "5NV6Rdv1a3I" },
                                                "flexColumns": [
                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Get Lucky (Radio Edit)" }] } } },
                                                    {
                                                        "musicResponsiveListItemFlexColumnRenderer": {
                                                            "text": {
                                                                "runs": [
                                                                    {
                                                                        "text": "Daft Punk",
                                                                        "navigationEndpoint": {
                                                                            "browseEndpoint": {
                                                                                "browseId": "UC_kRDKYrUlrbtrSiyu5Tflg",
                                                                                "browseEndpointContextSupportedConfigs": {
                                                                                    "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ARTIST" }
                                                                                }
                                                                            }
                                                                        }
                                                                    },
                                                                    { "text": " & " },
                                                                    {
                                                                        "text": "Pharrell Williams",
                                                                        "navigationEndpoint": {
                                                                            "browseEndpoint": {
                                                                                "browseId": "UCPharrell123",
                                                                                "browseEndpointContextSupportedConfigs": {
                                                                                    "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ARTIST" }
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                ]
                                                            }
                                                        }
                                                    }
                                                ],
                                                "fixedColumns": [
                                                    { "musicResponsiveListItemFixedColumnRenderer": { "text": { "runs": [{ "text": "4:08" }] } } }
                                                ],
                                                "badges": [{ "musicInlineBadgeRenderer": { "icon": { "iconType": "MUSIC_EXPLICIT_BADGE" } } }]
                                            }
                                        }
                                    ]
                                }
                            }]
                        }
                    }
                }
            }
        }"#;

        let out =
            parse_catalog_album_response(responsive_body.as_bytes(), "MPREb_ram123456").unwrap();
        assert_eq!(out.provider_id, "MPREb_ram123456");
        assert_eq!(out.title, "Random Access Memories");
        assert_eq!(out.artists, vec!["Daft Punk"]);
        assert_eq!(out.artist_ids, vec!["UC_kRDKYrUlrbtrSiyu5Tflg"]);
        assert_eq!(out.year, Some(2013));
        assert_eq!(
            out.artwork_url.as_deref(),
            Some("https://lh3.googleusercontent.com/cover=w544-h544-l90-rj")
        );
        assert_eq!(
            out.description.as_deref(),
            Some("Fourth studio album by Daft Punk.")
        );
        assert_eq!(out.tracks.len(), 2);
        // Track 1 inherits album artists, album name, albumId, artworkUrl.
        assert_eq!(out.tracks[0].provider_id, "IluRBvnYMoY");
        assert_eq!(out.tracks[0].track_number, Some(1));
        assert_eq!(out.tracks[0].artists, vec!["Daft Punk"]);
        assert_eq!(
            out.tracks[0].album.as_deref(),
            Some("Random Access Memories")
        );
        assert_eq!(out.tracks[0].album_id.as_deref(), Some("MPREb_ram123456"));
        assert_eq!(out.tracks[0].duration_ms, Some(275_000));
        assert_eq!(out.tracks[0].artwork_url, out.artwork_url);
        // Track 2 uses explicit row artists, fallback 1-based track number, and edition hints.
        assert_eq!(out.tracks[1].track_number, Some(2));
        assert_eq!(
            out.tracks[1].artists,
            vec!["Daft Punk", "Pharrell Williams"]
        );
        let hints = out.tracks[1].edition_hints.as_ref().unwrap();
        assert_eq!(hints.radio_edit, Some(true));
        assert_eq!(hints.explicit, Some(true));

        // Legacy detail header fallback.
        let detail_body = r#"{
            "header": {
                "musicDetailHeaderRenderer": {
                    "title": { "runs": [{ "text": "Discovery" }] },
                    "subtitle": {
                        "runs": [
                            { "text": "Album" },
                            { "text": " • " },
                            {
                                "text": "Daft Punk",
                                "navigationEndpoint": {
                                    "browseEndpoint": {
                                        "browseId": "UC_kRDKYrUlrbtrSiyu5Tflg",
                                        "browseEndpointContextSupportedConfigs": {
                                            "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ARTIST" }
                                        }
                                    }
                                }
                            },
                            { "text": " • " },
                            { "text": "2001" }
                        ]
                    },
                    "thumbnail": {
                        "croppedSquareThumbnailRenderer": {
                            "thumbnail": {
                                "thumbnails": [{ "url": "https://lh3.googleusercontent.com/disc=w120-h120", "width": 120, "height": 120 }]
                            }
                        }
                    }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicShelfRenderer": {
                                            "contents": [{
                                                "musicResponsiveListItemRenderer": {
                                                    "playlistItemData": { "videoId": "FGBhQbmPwH8" },
                                                    "flexColumns": [
                                                        { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "One More Time" }] } } }
                                                    ],
                                                    "fixedColumns": [
                                                        { "musicResponsiveListItemFixedColumnRenderer": { "text": { "runs": [{ "text": "5:20" }] } } }
                                                    ]
                                                }
                                            }]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        }"#;

        let out2 =
            parse_catalog_album_response(detail_body.as_bytes(), "MPREb_discovery1").unwrap();
        assert_eq!(out2.title, "Discovery");
        assert_eq!(out2.year, Some(2001));
        assert_eq!(out2.artists, vec!["Daft Punk"]);
        assert_eq!(
            out2.artwork_url.as_deref(),
            Some("https://lh3.googleusercontent.com/disc=w544-h544-l90-rj")
        );
        assert_eq!(out2.tracks.len(), 1);
        assert_eq!(out2.tracks[0].duration_ms, Some(320_000));

        // Invalid album IDs rejected before networking.
        for bad in ["", "   ", "UC123456", "MPREb bad", "invalid"] {
            let err = validate_catalog_album_input(&CatalogAlbumInput {
                provider_id: bad.into(),
                locale: None,
            })
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::UnsupportedFormat, "id={bad}");
        }
        assert_eq!(
            validate_catalog_album_input(&CatalogAlbumInput {
                provider_id: "OLAK5uy_abc12345".into(),
                locale: None,
            })
            .unwrap()
            .1,
            "VLOLAK5uy_abc12345"
        );
    }

    #[test]
    fn catalog_artist_parses_header_top_tracks_and_shelves() {
        let body = br#"{
            "header": {
                "musicImmersiveHeaderRenderer": {
                    "title": { "runs": [{ "text": "Daft Punk" }] },
                    "description": { "runs": [{ "text": "French electronic music duo." }] },
                    "thumbnail": {
                        "musicThumbnailRenderer": {
                            "thumbnail": {
                                "thumbnails": [{ "url": "https://lh3.googleusercontent.com/dp=w544-h544-l90-rj", "width": 544, "height": 544 }]
                            }
                        }
                    }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        {
                                            "musicShelfRenderer": {
                                                "title": { "runs": [{ "text": "Songs" }] },
                                                "contents": [{
                                                    "musicResponsiveListItemRenderer": {
                                                        "playlistItemData": { "videoId": "FGBhQbmPwH8" },
                                                        "flexColumns": [
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "One More Time" }] } } },
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Daft Punk" }] } } },
                                                            {
                                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                                    "text": {
                                                                        "runs": [{
                                                                            "text": "Discovery",
                                                                            "navigationEndpoint": {
                                                                                "browseEndpoint": {
                                                                                    "browseId": "MPREb_discovery1",
                                                                                    "browseEndpointContextSupportedConfigs": {
                                                                                        "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" }
                                                                                    }
                                                                                }
                                                                            }
                                                                        }]
                                                                    }
                                                                }
                                                            }
                                                        ],
                                                        "fixedColumns": [
                                                            { "musicResponsiveListItemFixedColumnRenderer": { "text": { "runs": [{ "text": "5:20" }] } } }
                                                        ]
                                                    }
                                                }]
                                            }
                                        },
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": { "runs": [{ "text": "Albums" }] }
                                                    }
                                                },
                                                "contents": [{
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "Discovery" }] },
                                                        "subtitle": { "runs": [{ "text": "2001" }] },
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "MPREb_discovery1",
                                                                "browseEndpointContextSupportedConfigs": {
                                                                    "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }]
                                            }
                                        },
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": { "runs": [{ "text": "Fans might also like" }] }
                                                    }
                                                },
                                                "contents": [{
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "Justice" }] },
                                                        "subtitle": { "runs": [{ "text": "Artist" }] },
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "UCJusticeChannel1",
                                                                "browseEndpointContextSupportedConfigs": {
                                                                    "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ARTIST" }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        }"#;

        let out = parse_catalog_artist_response(body, "UC_kRDKYrUlrbtrSiyu5Tflg").unwrap();
        assert_eq!(out.provider_id, "UC_kRDKYrUlrbtrSiyu5Tflg");
        assert_eq!(out.name, "Daft Punk");
        assert_eq!(
            out.description.as_deref(),
            Some("French electronic music duo.")
        );
        assert_eq!(out.top_tracks.len(), 1);
        assert_eq!(out.top_tracks[0].provider_id, "FGBhQbmPwH8");
        assert_eq!(out.top_tracks[0].album.as_deref(), Some("Discovery"));
        assert_eq!(
            out.top_tracks[0].album_id.as_deref(),
            Some("MPREb_discovery1")
        );
        assert_eq!(out.shelves.len(), 2);
        assert_eq!(out.shelves[0].title, "Albums");
        assert_eq!(out.shelves[0].items[0].kind, "album");
        assert_eq!(out.shelves[1].title, "Fans might also like");
        assert_eq!(out.shelves[1].items[0].kind, "artist");

        for bad in ["", "MPREb_1234", "UC", "UC bad id"] {
            let err = validate_catalog_artist_input(&CatalogArtistInput {
                provider_id: bad.into(),
                locale: None,
            })
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::UnsupportedFormat, "id={bad}");
        }
    }

    #[test]
    fn catalog_playlist_normalizes_vl_parses_tracks_continuation_and_caps() {
        let pl_inp1 = CatalogPlaylistInput {
            provider_id: "PL1234567890".into(),
            locale: None,
            continuation: None,
        };
        let (pid, browse_id, cont) = validate_catalog_playlist_input(&pl_inp1).unwrap();
        assert_eq!(pid, "PL1234567890");
        assert_eq!(browse_id, "VLPL1234567890");
        assert_eq!(cont, None);

        let pl_inp2 = CatalogPlaylistInput {
            provider_id: "VLRDCLAK5uy_xyz".into(),
            locale: None,
            continuation: Some("next_token_1".into()),
        };
        let (_, browse_id2, _) = validate_catalog_playlist_input(&pl_inp2).unwrap();
        assert_eq!(browse_id2, "VLRDCLAK5uy_xyz");

        let body = r#"{
            "header": {
                "musicEditablePlaylistDetailHeaderRenderer": {
                    "header": {
                        "musicResponsiveHeaderRenderer": {
                            "title": { "runs": [{ "text": "Late Night Synth" }] },
                            "straplineTextOne": { "runs": [{ "text": "YouTube Music" }] },
                            "secondSubtitle": { "runs": [{ "text": "1,234 views" }, { "text": " • " }, { "text": "42 songs" }, { "text": " • " }, { "text": "2 hours, 15 minutes" }] },
                            "description": { "runs": [{ "text": "Curated synthwave & French touch." }] },
                            "thumbnail": {
                                "musicThumbnailRenderer": {
                                    "thumbnail": {
                                        "thumbnails": [{ "url": "https://lh3.googleusercontent.com/pl=w226-h226-l90-rj", "width": 226, "height": 226 }]
                                    }
                                }
                            }
                        }
                    }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicPlaylistShelfRenderer": {
                                            "contents": [
                                                {
                                                    "musicResponsiveListItemRenderer": {
                                                        "playlistItemData": { "videoId": "5NV6Rdv1a3I" },
                                                        "flexColumns": [
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Get Lucky" }] } } },
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Daft Punk" }] } } }
                                                        ],
                                                        "fixedColumns": [
                                                            { "musicResponsiveListItemFixedColumnRenderer": { "text": { "runs": [{ "text": "4:08" }] } } }
                                                        ]
                                                    }
                                                },
                                                {
                                                    "continuationItemRenderer": {
                                                        "continuationEndpoint": {
                                                            "continuationCommand": { "token": "next_page_tok_2" }
                                                        }
                                                    }
                                                }
                                            ]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        }"#;

        let out = parse_catalog_playlist_response(body.as_bytes(), "PL1234567890", false).unwrap();
        assert_eq!(out.provider_id, "PL1234567890");
        assert_eq!(out.title, "Late Night Synth");
        assert_eq!(out.author.as_deref(), Some("YouTube Music"));
        assert_eq!(out.track_count, Some(42));
        assert_eq!(
            out.description.as_deref(),
            Some("Curated synthwave & French touch.")
        );
        assert_eq!(out.tracks.len(), 1);
        assert_eq!(out.tracks[0].provider_id, "5NV6Rdv1a3I");
        assert_eq!(out.continuation.as_deref(), Some("next_page_tok_2"));

        // Continuation response without header still succeeds and returns tracks.
        let cont_body = br#"{
            "continuationContents": {
                "musicPlaylistShelfContinuation": {
                    "contents": [{
                        "musicResponsiveListItemRenderer": {
                            "playlistItemData": { "videoId": "FGBhQbmPwH8" },
                            "flexColumns": [
                                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "One More Time" }] } } },
                                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Daft Punk" }] } } }
                            ]
                        }
                    }],
                    "continuations": [{
                        "nextContinuationData": { "continuation": "next_page_tok_3" }
                    }]
                }
            }
        }"#;
        let out_cont = parse_catalog_playlist_response(cont_body, "PL1234567890", true).unwrap();
        assert_eq!(out_cont.title, "PL1234567890");
        assert_eq!(out_cont.tracks.len(), 1);
        assert_eq!(out_cont.tracks[0].provider_id, "FGBhQbmPwH8");
        assert_eq!(out_cont.continuation.as_deref(), Some("next_page_tok_3"));

        // Oversized response cap and malformed payload handling.
        let oversized = vec![b' '; MAX_BROWSE_RESPONSE_BYTES + 1];
        assert_eq!(
            parse_catalog_playlist_response(&oversized, "PL1234567890", false)
                .unwrap_err()
                .provider_code
                .as_deref(),
            Some("CATALOG_TOO_LARGE")
        );
        assert_eq!(
            parse_catalog_playlist_response(b"{}", "PL1234567890", false)
                .unwrap_err()
                .provider_code
                .as_deref(),
            Some("CATALOG_PLAYLIST_MALFORMED")
        );
        assert_eq!(
            parse_catalog_home_response(b"{}", false)
                .unwrap_err()
                .provider_code
                .as_deref(),
            Some("CATALOG_HOME_MALFORMED")
        );
        assert_eq!(
            parse_catalog_album_response(b"{}", "MPREb_123456")
                .unwrap_err()
                .provider_code
                .as_deref(),
            Some("CATALOG_ALBUM_MALFORMED")
        );
        assert_eq!(
            parse_catalog_artist_response(b"{}", "UC123456")
                .unwrap_err()
                .provider_code
                .as_deref(),
            Some("CATALOG_ARTIST_MALFORMED")
        );
        assert_eq!(
            parse_catalog_album_response(br#"{"error":{"code":404}}"#, "MPREb_123456")
                .unwrap_err()
                .code,
            ErrorCode::NoMatch
        );

        for bad in ["", "VL", "bad_id", "UC123456", "PL bad"] {
            let err = validate_catalog_playlist_input(&CatalogPlaylistInput {
                provider_id: bad.into(),
                locale: None,
                continuation: None,
            })
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::UnsupportedFormat, "id={bad}");
        }
    }
}
