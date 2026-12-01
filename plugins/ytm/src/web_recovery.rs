use extism_pdk::{http, HttpRequest};
use serde::{Deserialize, Serialize};
use vehicoule_contract::{
    bounded_string, bounded_vec, check_len, check_limit, CandidatesInput, ContractError,
    EditionHints, TrackCandidate,
};

use super::{
    infer_regional_locale, is_video_id, map_http_status, normalize_simple, parse_duration_ms,
    truncate_utf8, MAX_QUERY_BYTES, MAX_TEXT_BYTES, SAFARI_UA,
};

const WEB_VERSION: &str = "2.20261121.01.00";
const FIELD_MASK: &str = "contents.twoColumnSearchResultsRenderer.primaryContents.sectionListRenderer.contents.itemSectionRenderer.contents.videoRenderer(videoId,title.runs.text,lengthText.simpleText)";
const MAX_WEB_BYTES: usize = 64 * 1024;
const MAX_RESULTS: usize = 20;
const MAX_SHORTLIST: usize = 3;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WebSearchRequest<'a> {
    context: WebSearchContext<'a>,
    query: &'a str,
}

#[derive(Serialize)]
struct WebSearchContext<'a> {
    client: WebClient<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WebClient<'a> {
    client_name: &'static str,
    client_version: &'static str,
    hl: &'a str,
    gl: &'a str,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct WebSearchResponse {
    contents: Option<WebContents>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct WebContents {
    two_column_search_results_renderer: Option<TwoColumnResults>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TwoColumnResults {
    primary_contents: Option<PrimaryContents>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PrimaryContents {
    section_list_renderer: Option<WebSectionList>,
}

#[derive(Deserialize, Default)]
struct WebSectionList {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 8>")]
    contents: Vec<WebSectionEntry>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct WebSectionEntry {
    item_section_renderer: Option<WebItemSection>,
}

#[derive(Deserialize, Default)]
struct WebItemSection {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 32>")]
    contents: Vec<WebShelfItem>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct WebShelfItem {
    video_renderer: Option<VideoRenderer>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct VideoRenderer {
    #[serde(default, deserialize_with = "bounded_string::<_, 16>")]
    video_id: Option<String>,
    title: Option<WebTitle>,
    length_text: Option<WebLengthText>,
}

#[derive(Deserialize, Default)]
struct WebTitle {
    #[serde(default, deserialize_with = "bounded_vec::<_, _, 17>")]
    runs: Vec<WebTextRun>,
}

#[derive(Deserialize, Default)]
struct WebTextRun {
    #[serde(default, deserialize_with = "bounded_string::<_, MAX_TEXT_BYTES>")]
    text: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct WebLengthText {
    #[serde(default, deserialize_with = "bounded_string::<_, 32>")]
    simple_text: Option<String>,
}

pub(super) fn search(input: &CandidatesInput) -> Result<Vec<TrackCandidate>, ContractError> {
    search_with(input, |url, headers, body, artist| {
        let mut request = HttpRequest::new(url).with_method("POST");
        for (k, v) in headers {
            request = request.with_header(*k, *v);
        }
        let response = http::request(&request, Some(body))
            .map_err(|_| ContractError::transient("HTTP error during web recovery search"))?;
        map_http_status(
            response.status_code(),
            response.headers(),
            "web recovery search",
        )?;
        // The headers are read in place and the body is loaded once, then borrowed by the parser.
        let response_body = response.body();
        parse_results(&response_body, input, artist)
    })
}

/// Recovery search with an injectable transport: `fetch_fn` sends the request and returns the
/// shortlisted candidates, so it reads the response where it lives instead of copying it out.
fn search_with<F>(
    input: &CandidatesInput,
    mut fetch_fn: F,
) -> Result<Vec<TrackCandidate>, ContractError>
where
    F: FnMut(&str, &[(&str, &str)], String, &str) -> Result<Vec<TrackCandidate>, ContractError>,
{
    let title = input.title.trim();
    let artist = input.artists.first().map(|s| s.trim()).unwrap_or("");
    if title.is_empty() || artist.is_empty() {
        return Err(ContractError::unsupported(
            "candidates requires non-empty title and at least one artist",
        ));
    }
    check_len("title", title, MAX_TEXT_BYTES)?;
    check_len("artist", artist, MAX_TEXT_BYTES)?;
    check_limit(input.limit)?;
    if input.duration_ms.unwrap_or(0) == 0 {
        return Ok(Vec::new());
    }
    let (hl, gl) = infer_regional_locale(input).unwrap_or(("en", "US"));
    let query = format!("{title} {artist}");
    let payload = WebSearchRequest {
        context: WebSearchContext {
            client: WebClient {
                client_name: "WEB",
                client_version: WEB_VERSION,
                hl,
                gl,
            },
        },
        query: truncate_utf8(&query, MAX_QUERY_BYTES),
    };
    let body_str = serde_json::to_string(&payload).map_err(|e| {
        ContractError::transient(format!("Failed to encode web recovery request: {e}"))
    })?;
    let headers = [
        ("Content-Type", "application/json"),
        ("Origin", "https://www.youtube.com"),
        ("X-Youtube-Client-Name", "1"),
        ("X-Youtube-Client-Version", WEB_VERSION),
        ("X-Goog-FieldMask", FIELD_MASK),
        ("User-Agent", SAFARI_UA),
    ];
    fetch_fn(
        "https://www.youtube.com/youtubei/v1/search?prettyPrint=false",
        &headers,
        body_str,
        artist,
    )
}

fn parse_results(
    body: &[u8],
    input: &CandidatesInput,
    artist: &str,
) -> Result<Vec<TrackCandidate>, ContractError> {
    if body.len() > MAX_WEB_BYTES {
        return Err(ContractError::malformed("WEB_SEARCH_TOO_LARGE"));
    }
    let doc: WebSearchResponse =
        serde_json::from_slice(body).map_err(|_| ContractError::malformed("WEB_SEARCH_DECODE"))?;
    let sections = doc
        .contents
        .and_then(|c| c.two_column_search_results_renderer)
        .and_then(|t| t.primary_contents)
        .and_then(|p| p.section_list_renderer)
        .map(|s| s.contents)
        .ok_or_else(|| ContractError::malformed("WEB_SEARCH_RESULTS_MISSING"))?;
    let title = normalize_simple(&input.title);
    let primary = normalize_simple(artist);
    if title.is_empty() || primary.is_empty() {
        return Ok(Vec::new());
    }
    let artist_then_title = format!("{primary} {title}");
    let title_then_artist = format!("{title} {primary}");
    let duration_ms = input.duration_ms.unwrap_or(0);
    let duration_budget = (duration_ms / 20).min(15_000);

    let mut matched: Vec<(String, u64)> = Vec::new();
    for raw in sections
        .into_iter()
        .filter_map(|section| section.item_section_renderer.map(|s| s.contents))
        .flatten()
        .filter_map(|item| item.video_renderer)
        .take(MAX_RESULTS)
    {
        let Some(candidate) = shortlist_row(
            raw,
            duration_ms,
            duration_budget,
            &artist_then_title,
            &title_then_artist,
        ) else {
            continue;
        };
        if matched.iter().any(|previous| previous.0 == candidate.0) {
            continue;
        }
        matched.push(candidate);
    }
    // Prefer uploads closest to the catalog duration (original speed) while keeping YouTube rank on ties.
    matched.sort_by_key(|(_, candidate_ms)| candidate_ms.abs_diff(duration_ms));
    let limit = input.limit.clamp(1, MAX_SHORTLIST);
    let out = matched
        .into_iter()
        .take(limit)
        .map(|(provider_id, candidate_ms)| TrackCandidate {
            provider_id,
            title: input.title.clone(),
            artists: vec![artist.to_owned()],
            album: None,
            duration_ms: Some(candidate_ms),
            isrc: None,
            artwork_url: None,
            edition_hints: EditionHints {
                labels: vec!["requires_audio_verification".to_owned()],
                ..EditionHints::default()
            },
        })
        .collect();
    Ok(out)
}

fn shortlist_row(
    raw: VideoRenderer,
    duration_ms: u64,
    budget: u64,
    artist_then_title: &str,
    title_then_artist: &str,
) -> Option<(String, u64)> {
    let id = raw.video_id.filter(|s| is_video_id(s))?;
    let runs = raw.title?.runs;
    if runs.is_empty() || runs.len() > 16 {
        return None;
    }
    let mut title = String::new();
    for run in &runs {
        let t = run.text.as_deref()?;
        if title.len() + t.len() > MAX_TEXT_BYTES {
            return None;
        }
        title.push_str(t);
    }
    let normalized = normalize_simple(trim_upload_decoration(&title));
    if normalized != artist_then_title && normalized != title_then_artist {
        return None;
    }
    let duration = raw
        .length_text
        .and_then(|l| l.simple_text)
        .as_deref()
        .and_then(parse_duration_ms)?;
    (duration > 0 && duration.abs_diff(duration_ms) <= budget).then_some((id, duration))
}

fn strip_one_upload_decoration(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    // A year is only upload decoration when it follows an explicit upload-format label.
    let undecorated_year = trimmed
        .rsplit_once(' ')
        .filter(|(_, year)| {
            year.len() == 4 && year.starts_with("20") && year.bytes().all(|b| b.is_ascii_digit())
        })
        .map_or(trimmed, |(prefix, _)| prefix.trim_end());
    let (start, end) = match undecorated_year.chars().last() {
        Some(')') => ('(', ')'),
        Some(']') => ('[', ']'),
        _ => return None,
    };
    let (prefix, label) = undecorated_year.trim_end_matches(end).rsplit_once(start)?;
    match normalize_simple(label).as_str() {
        "audio officiel"
        | "clip officiel"
        | "official audio"
        | "official video"
        | "official music video"
        | "official lyric video"
        | "lyric video"
        | "lyrics"
        | "paroles"
        | "clip"
        | "audio"
        | "hd"
        | "hq"
        | "4k" => Some(prefix.trim_end()),
        _ => None,
    }
}

fn trim_upload_decoration(raw: &str) -> &str {
    let mut current = raw.trim();
    for _ in 0..2 {
        match strip_one_upload_decoration(current) {
            Some(next) if next.len() < current.len() => current = next,
            _ => break,
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;
    use vehicoule_contract::ErrorCode;

    fn web_doc(items: &[(&str, &str, &str)]) -> Vec<u8> {
        let mut rendered = String::new();
        for (i, (id, title, dur)) in items.iter().enumerate() {
            if i > 0 {
                rendered.push(',');
            }
            let t = serde_json::to_string(title).unwrap();
            rendered.push_str(&format!(
                r#"{{"videoRenderer":{{"videoId":"{id}","title":{{"runs":[{{"text":{t}}}]}},"lengthText":{{"simpleText":"{dur}"}}}}}}"#
            ));
        }
        format!(
            r#"{{"contents":{{"twoColumnSearchResultsRenderer":{{"primaryContents":{{"sectionListRenderer":{{"contents":[{{"itemSectionRenderer":{{"contents":[{rendered}]}}}}]}}}}}}}}}}"#
        )
        .into_bytes()
    }

    #[test]
    fn web_recovery_requires_audio_verification_and_preserves_edition_constraints() {
        let input = CandidatesInput {
            title: "Chang".into(),
            artists: vec!["PNL".into()],
            album: None,
            duration_ms: Some(314_000),
            isrc: None,
            verification_only: true,
            limit: 3,
        };
        let doc = web_doc(&[
            ("aaaaaaa0001", "PNL - Chang (Audio Officiel) 2021", "5:24"),
            ("aaaaaaa0002", "PNL - Chang (sped up)", "5:03"),
            ("aaaaaaa0003", "PNL - Chang [Clip]", "3:00"),
            ("aaaaaaa0004", "Different artist - Chang", "5:24"),
            ("aaaaaaa0005", "Chang — PNL", "5:15"),
            ("aaaaaaa0006", "PNL - Chang (Paroles) [HQ]", "5:14"),
            ("aaaaaaa0007", "PNL - Chang (Live)", "5:14"),
            ("aaaaaaa0008", "PNL - Chang (Instrumental)", "5:14"),
        ]);
        let result = parse_results(&doc, &input, "PNL").unwrap();
        assert_eq!(
            result
                .iter()
                .map(|x| x.provider_id.as_str())
                .collect::<Vec<_>>(),
            ["aaaaaaa0006", "aaaaaaa0005", "aaaaaaa0001"]
        );
        assert!(result
            .iter()
            .all(|x| x.edition_hints.labels == ["requires_audio_verification"]));
    }

    #[test]
    fn web_recovery_ranks_original_duration_ahead_of_earlier_slowed_uploads() {
        let input = CandidatesInput {
            title: "Track".into(),
            artists: vec!["Artist".into()],
            album: None,
            duration_ms: Some(300_000),
            isrc: None,
            verification_only: true,
            limit: 2,
        };
        let doc = web_doc(&[
            ("slowed00001", "Artist - Track (Official Audio)", "5:10"),
            ("slowed00002", "Artist - Track [Audio]", "5:10"),
            ("orig0000003", "Artist - Track (Lyrics)", "5:00"),
            ("orig0000004", "Artist - Track", "5:01"),
        ]);
        let result = parse_results(&doc, &input, "Artist").unwrap();
        assert_eq!(
            result
                .iter()
                .map(|x| x.provider_id.as_str())
                .collect::<Vec<_>>(),
            ["orig0000003", "orig0000004"]
        );
    }

    #[test]
    fn web_recovery_rejects_empty_inputs_and_enforces_response_caps_and_shape() {
        let no_net =
            |_: &str, _: &[(&str, &str)], _: String, _: &str| -> Result<_, ContractError> {
                panic!("unexpected network call")
            };
        let empty_title = CandidatesInput {
            title: "  ".into(),
            artists: vec!["PNL".into()],
            album: None,
            duration_ms: Some(300_000),
            isrc: None,
            verification_only: true,
            limit: 3,
        };
        assert_eq!(
            search_with(&empty_title, no_net).unwrap_err().code,
            ErrorCode::UnsupportedFormat
        );

        let empty_artists = CandidatesInput {
            title: "Chang".into(),
            artists: vec![],
            album: None,
            duration_ms: Some(300_000),
            isrc: None,
            verification_only: true,
            limit: 3,
        };
        assert_eq!(
            search_with(&empty_artists, no_net).unwrap_err().code,
            ErrorCode::UnsupportedFormat
        );

        let bad_limit = CandidatesInput {
            title: "Chang".into(),
            artists: vec!["PNL".into()],
            album: None,
            duration_ms: Some(300_000),
            isrc: None,
            verification_only: true,
            limit: 0,
        };
        assert_eq!(
            search_with(&bad_limit, no_net).unwrap_err().code,
            ErrorCode::UnsupportedFormat
        );

        let no_duration = CandidatesInput {
            title: "Chang".into(),
            artists: vec!["PNL".into()],
            album: None,
            duration_ms: None,
            isrc: None,
            verification_only: true,
            limit: 3,
        };
        assert!(search_with(&no_duration, no_net).unwrap().is_empty());

        let too_large = vec![b' '; MAX_WEB_BYTES + 1];
        assert_eq!(
            parse_results(&too_large, &no_duration, "PNL")
                .unwrap_err()
                .provider_code
                .as_deref(),
            Some("WEB_SEARCH_TOO_LARGE")
        );
        assert_eq!(
            parse_results(b"{}", &no_duration, "PNL")
                .unwrap_err()
                .provider_code
                .as_deref(),
            Some("WEB_SEARCH_RESULTS_MISSING")
        );
        assert_eq!(
            parse_results(b"{bad", &no_duration, "PNL")
                .unwrap_err()
                .provider_code
                .as_deref(),
            Some("WEB_SEARCH_DECODE")
        );
    }
}
