use extism_pdk::*;
use serde::Deserialize;
use std::collections::HashMap;
use vehicoule_contract::{
    bounded_opt_str, bounded_req_str, check_len, dispatch_minor, err_json, ok_raw_json,
    parse_retry_after_ms, respond, BoundedStr, ContractError, LyricsInput, LyricsOutput,
};

const MANIFEST_JSON: &str = include_str!("../manifest.json");
const USER_AGENT: &str = "Vehicoule-LRCLIB/0.3.0 (Vehicoule)";

/// Maximum duration delta between the requested track and the returned record (PLAN §2: ±2 s).
const MAX_DURATION_DELTA_MS: u64 = 2_000;
const MAX_DURATION_SECS: f64 = 86_400.0;
/// Bounds on request fields, response payloads, and returned text.
const MAX_FIELD_BYTES: usize = 512;
const MAX_LYRICS_BYTES: usize = 256 * 1024;
const MAX_LRCLIB_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_LRCLIB_ERROR_BYTES: usize = 4096;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibRecord {
    id: u64,
    #[serde(deserialize_with = "bounded_req_str::<_, MAX_FIELD_BYTES>")]
    track_name: BoundedStr,
    #[serde(deserialize_with = "bounded_req_str::<_, MAX_FIELD_BYTES>")]
    artist_name: BoundedStr,
    #[serde(default, deserialize_with = "bounded_opt_str::<_, MAX_FIELD_BYTES>")]
    album_name: Option<BoundedStr>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    #[serde(default)]
    has_word_sync: Option<bool>,
    #[serde(default, deserialize_with = "bounded_opt_str::<_, MAX_LYRICS_BYTES>")]
    plain_lyrics: Option<BoundedStr>,
    #[serde(default, deserialize_with = "bounded_opt_str::<_, MAX_LYRICS_BYTES>")]
    synced_lyrics: Option<BoundedStr>,
}

#[derive(Deserialize)]
struct LrclibErrorBody {
    #[serde(default)]
    name: Option<String>,
}

fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() + 16);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

fn build_get_url(
    track_name: &str,
    artist_name: &str,
    album_name: Option<&str>,
    duration_secs: Option<u64>,
) -> String {
    let mut url = format!(
        "https://lrclib.net/api/get?track_name={}&artist_name={}",
        percent_encode(track_name),
        percent_encode(artist_name)
    );
    if let Some(album) = album_name.map(str::trim).filter(|s| !s.is_empty()) {
        url.push_str("&album_name=");
        url.push_str(&percent_encode(album));
    }
    if let Some(secs) = duration_secs {
        url.push_str("&duration=");
        url.push_str(&secs.to_string());
    }
    url
}

/// LRCLIB's error `name` (e.g. `TrackNotFound`), kept only if it is a short identifier.
fn parse_error_name(body: &[u8]) -> Option<String> {
    if body.len() > MAX_LRCLIB_ERROR_BYTES {
        return None;
    }
    serde_json::from_slice::<LrclibErrorBody>(body)
        .ok()?
        .name
        .filter(|n| {
            !n.is_empty()
                && n.len() <= 64
                && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

fn map_lrclib_error(status: u16, headers: &HashMap<String, String>, body: &[u8]) -> ContractError {
    // Upstream text is not echoed (it may carry request data); only a vetted code is kept.
    let provider_code = parse_error_name(body).unwrap_or_else(|| format!("HTTP_{status}"));
    let detail = format!("LRCLIB returned HTTP {status}");
    let retry_after = parse_retry_after_ms(headers);

    match status {
        404 => ContractError::no_match(detail).with_provider_code(provider_code),
        429 => ContractError::rate_limited(detail, retry_after).with_provider_code(provider_code),
        400 => ContractError::unsupported(detail).with_provider_code(provider_code),
        401 | 403 => ContractError::unavailable(detail).with_provider_code(provider_code),
        500..=599 => ContractError::transient(detail)
            .with_retry_after_ms(retry_after)
            .with_provider_code(provider_code),
        _ => ContractError::transient(detail).with_provider_code(provider_code),
    }
}

enum FetchOutcome {
    Found(LrclibRecord),
    NotFound(ContractError),
    Err(ContractError),
}

fn decode_record(body: &[u8]) -> Result<LrclibRecord, ContractError> {
    if body.len() > MAX_LRCLIB_RESPONSE_BYTES {
        return Err(ContractError::malformed("LRCLIB_TOO_LARGE"));
    }
    serde_json::from_slice::<LrclibRecord>(body)
        .map_err(|_| ContractError::malformed("LRCLIB_DECODE"))
}

fn fetch_get(url: &str) -> FetchOutcome {
    let req = HttpRequest::new(url)
        .with_method("GET")
        .with_header("User-Agent", USER_AGENT)
        .with_header("Accept", "application/json");
    let resp = match http::request::<()>(&req, None) {
        Ok(r) => r,
        Err(_) => return FetchOutcome::Err(ContractError::transient("HTTP error calling LRCLIB")),
    };
    let status = resp.status_code();
    let body = resp.body();
    if status == 404 {
        return FetchOutcome::NotFound(map_lrclib_error(status, resp.headers(), body.as_slice()));
    }
    if !(200..300).contains(&status) {
        return FetchOutcome::Err(map_lrclib_error(status, resp.headers(), body.as_slice()));
    }
    match decode_record(body.as_slice()) {
        Ok(rec) => FetchOutcome::Found(rec),
        Err(e) => FetchOutcome::Err(e),
    }
}

/// Normalized comparison form: Unicode lowercase, whitespace collapsed. No other folding.
fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        for c in word.chars() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// Normalized artist credit split into its explicit collaboration components in a single pass.
fn credits(s: &str) -> Vec<String> {
    const WORD_SEPS: &[&str] = &[
        "&",
        "and",
        "feat.",
        "feat",
        "ft.",
        "featuring",
        "with",
        "x",
        "vs.",
    ];
    let n = normalize(s);
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let bytes = n.as_bytes();

    while i < n.len() {
        let rest = &n[i..];
        let mut matched_sep: Option<(usize, usize)> = None;
        if matches!(bytes[i], b',' | b';' | b'/') {
            matched_sep = Some((i, i + 1));
        } else {
            let leading_space = i == 0 || bytes[i - 1] == b' ';
            if leading_space {
                for sep in WORD_SEPS {
                    if rest.starts_with(sep) {
                        let after = i + sep.len();
                        if after == n.len() || bytes[after] == b' ' {
                            let consume_from = if i > 0 { i - 1 } else { i };
                            let consume_to = if after < n.len() { after + 1 } else { after };
                            matched_sep = Some((consume_from, consume_to));
                            break;
                        }
                    }
                }
            }
        }
        if let Some((seg_end, next_start)) = matched_sep {
            let part = n[start..seg_end].trim();
            if !part.is_empty() {
                out.push(part.to_string());
            }
            start = next_start;
            i = next_start;
        } else {
            let ch_len = rest.chars().next().map_or(1, char::len_utf8);
            i += ch_len;
        }
    }
    let tail = n[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

/// Oversized metadata is a decode failure, not a mismatch: the record cannot be trusted.
fn decode_field(value: BoundedStr) -> Result<String, ContractError> {
    value
        .value()
        .ok_or_else(|| ContractError::malformed("LRCLIB_DECODE"))
}

fn record_to_output(
    rec: LrclibRecord,
    title: &str,
    artist: &str,
    requested_duration_ms: Option<u64>,
) -> Result<LyricsOutput, ContractError> {
    let mismatch =
        |code: &str, msg: &str| ContractError::no_match(msg.to_string()).with_provider_code(code);

    let track_name = decode_field(rec.track_name)?;
    let artist_name = decode_field(rec.artist_name)?;
    let album_name = match rec.album_name {
        Some(BoundedStr::TooLarge) => return Err(ContractError::malformed("LRCLIB_DECODE")),
        Some(BoundedStr::Value(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        None => None,
    };

    if normalize(&track_name) != normalize(title) {
        return Err(mismatch(
            "TITLE_MISMATCH",
            "LRCLIB record title does not match the request",
        ));
    }
    // Whole credit, or one explicit collaboration component (never a word inside another name).
    let req_artist = normalize(artist);
    if normalize(&artist_name) != req_artist && !credits(&artist_name).contains(&req_artist) {
        return Err(mismatch(
            "ARTIST_MISMATCH",
            "LRCLIB record artist does not match the request",
        ));
    }

    let record_duration_ms = rec
        .duration
        .filter(|d| d.is_finite() && *d >= 0.0 && *d <= MAX_DURATION_SECS)
        .map(|d| (d * 1000.0).round() as u64);
    // With a requested duration the record must carry one within ±2 s of it. Without one
    // (explicit fallback) the match rests on title + artist and the duration is only reported.
    if let Some(req_ms) = requested_duration_ms {
        match record_duration_ms {
            None => {
                return Err(mismatch(
                    "DURATION_UNKNOWN",
                    "LRCLIB record has no usable duration",
                ))
            }
            Some(rec_ms) if req_ms.abs_diff(rec_ms) > MAX_DURATION_DELTA_MS => {
                return Err(mismatch(
                    "DURATION_MISMATCH",
                    "LRCLIB record duration is outside the ±2 s tolerance",
                ))
            }
            Some(_) => {}
        }
    }

    let extract_lyrics = |field: Option<BoundedStr>| -> Result<Option<String>, ContractError> {
        match field {
            Some(BoundedStr::TooLarge) => Err(ContractError::unavailable(
                "LRCLIB lyrics exceed the size limit",
            )
            .with_provider_code("LYRICS_TOO_LARGE")),
            Some(BoundedStr::Value(s)) => Ok((!s.trim().is_empty()).then_some(s)),
            None => Ok(None),
        }
    };
    let plain_lyrics = extract_lyrics(rec.plain_lyrics)?;
    let synced_lyrics = extract_lyrics(rec.synced_lyrics)?;
    if !rec.instrumental && plain_lyrics.is_none() && synced_lyrics.is_none() {
        return Err(mismatch(
            "EMPTY_LYRICS",
            "LRCLIB record has neither lyrics nor an instrumental marker",
        ));
    }

    Ok(LyricsOutput {
        provider_id: rec.id.to_string(),
        track_name,
        artist_name,
        album_name,
        duration_ms: record_duration_ms,
        instrumental: rec.instrumental,
        plain_lyrics,
        synced_lyrics,
        has_word_sync: rec.has_word_sync,
    })
}

fn handle_lyrics_with<F>(input: LyricsInput, mut fetch_fn: F) -> Result<LyricsOutput, ContractError>
where
    F: FnMut(&str) -> FetchOutcome,
{
    let title = input.title.trim();
    let artist = input.artists.first().map(|s| s.trim()).unwrap_or("");
    if title.is_empty() || artist.is_empty() {
        return Err(ContractError::unsupported(
            "lyrics requires non-empty title and at least one artist",
        ));
    }
    check_len("title", title, MAX_FIELD_BYTES)?;
    check_len("artist", artist, MAX_FIELD_BYTES)?;
    let album = input
        .album
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(a) = album {
        check_len("album", a, MAX_FIELD_BYTES)?;
    }

    // The query only carries a duration LRCLIB accepts (1..=3600 s); the match guard always uses
    // the requested duration when one was given, in range or not.
    let match_duration_ms = input.duration_ms;
    let duration_secs = input
        .duration_ms
        .filter(|ms| (1_000..=3_600_000).contains(ms))
        .map(|ms| (ms + 500) / 1000);

    let accept = |rec| record_to_output(rec, title, artist, match_duration_ms);
    match fetch_fn(&build_get_url(title, artist, album, duration_secs)) {
        FetchOutcome::Found(rec) => accept(rec),
        FetchOutcome::Err(e) => Err(e),
        // Album strings rarely match LRCLIB exactly: retry once without album_name,
        // keeping the duration and metadata checks.
        FetchOutcome::NotFound(_) if album.is_some() => {
            match fetch_fn(&build_get_url(title, artist, None, duration_secs)) {
                FetchOutcome::Found(rec) => accept(rec),
                FetchOutcome::NotFound(e) | FetchOutcome::Err(e) => Err(e),
            }
        }
        FetchOutcome::NotFound(e) => Err(e),
    }
}

fn invoke_bytes_with<F>(input: &[u8], fetch_fn: F) -> String
where
    F: FnMut(&str) -> FetchOutcome,
{
    dispatch_minor(input, 0, |version, method, params| match method {
        "manifest" => ok_raw_json(version, MANIFEST_JSON),
        "lyrics" => respond(version, method, params, |inp| {
            handle_lyrics_with(inp, fetch_fn)
        }),
        _ => err_json(
            version,
            ContractError::unsupported("Method is not supported by org.vehicoule.lrclib"),
        ),
    })
}

#[plugin_fn]
pub fn vehicoule_invoke(input: Vec<u8>) -> FnResult<String> {
    Ok(invoke_bytes_with(&input, fetch_get))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vehicoule_contract::ErrorCode;

    fn rec(
        title: &str,
        artist: &str,
        duration: Option<f64>,
        plain: Option<&str>,
        instrumental: bool,
    ) -> LrclibRecord {
        LrclibRecord {
            id: 1,
            track_name: BoundedStr::Value(title.into()),
            artist_name: BoundedStr::Value(artist.into()),
            album_name: None,
            duration,
            instrumental,
            has_word_sync: None,
            plain_lyrics: plain.map(|s| BoundedStr::Value(s.into())),
            synced_lyrics: None,
        }
    }

    fn code(r: Result<LyricsOutput, ContractError>) -> String {
        r.err()
            .and_then(|e| e.provider_code)
            .unwrap_or_else(|| "OK".into())
    }

    #[test]
    fn duration_tolerance_applies_to_requested_duration() {
        let ok = |d| {
            code(record_to_output(
                rec("Time", "Hans Zimmer", Some(d), Some("x"), false),
                "Time",
                "Hans Zimmer",
                Some(180_000),
            ))
        };
        assert_eq!(ok(182.0), "OK");
        assert_eq!(ok(178.0), "OK");
        assert_eq!(ok(182.5), "DURATION_MISMATCH");
        assert_eq!(
            code(record_to_output(
                rec("Time", "Hans Zimmer", None, Some("x"), false),
                "Time",
                "Hans Zimmer",
                Some(180_000)
            )),
            "DURATION_UNKNOWN"
        );
        // A requested duration outside LRCLIB's query range still guards the match.
        assert_eq!(
            code(record_to_output(
                rec("Time", "Hans Zimmer", Some(180.0), Some("x"), false),
                "Time",
                "Hans Zimmer",
                Some(4_000_000)
            )),
            "DURATION_MISMATCH"
        );
        // Explicit no-duration fallback: metadata only.
        assert_eq!(
            code(record_to_output(
                rec("Time", "Hans Zimmer", None, Some("x"), false),
                "Time",
                "Hans Zimmer",
                None
            )),
            "OK"
        );
    }

    #[test]
    fn metadata_and_content_are_checked() {
        let r = |t, a, plain, inst| {
            code(record_to_output(
                rec(t, a, Some(180.0), plain, inst),
                "Papaoutai",
                "Stromae",
                Some(180_000),
            ))
        };
        assert_eq!(r("papaoutai", "STROMAE", Some("x"), false), "OK");
        assert_eq!(r("Papaoutai", "Stromae & Friend", Some("x"), false), "OK");
        assert_eq!(
            r("Papaoutai (Live)", "Stromae", Some("x"), false),
            "TITLE_MISMATCH"
        );
        assert_eq!(
            r("Papaoutai", "StromaeX", Some("x"), false),
            "ARTIST_MISMATCH"
        );
        assert_eq!(
            r("Papaoutai", "Stromae feat. Someone", Some("x"), false),
            "OK"
        );
        assert_eq!(
            r("Papaoutai", "The Stromae Band", Some("x"), false),
            "ARTIST_MISMATCH"
        );
        assert_eq!(r("Papaoutai", "Stromae", Some("  "), false), "EMPTY_LYRICS");
        assert_eq!(r("Papaoutai", "Stromae", None, true), "OK");
    }

    #[test]
    fn normalize_and_credits_handle_all_separators_without_false_splits() {
        assert_eq!(normalize("  Papa\t Où   T'es  "), "papa où t'es");
        assert_eq!(
            credits("A, B; C/D & E and F feat. G feat H ft. I featuring J with K x L vs. M"),
            vec!["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m"]
        );
        assert_eq!(credits("feat. Guest & Main"), vec!["guest", "main"]);
        assert_eq!(credits("The Stromae Band"), vec!["the stromae band"]);
    }

    #[test]
    fn url_encoding_and_error_mapping_cover_status_codes() {
        assert_eq!(percent_encode("A & B/C~1._-"), "A+%26+B%2FC~1._-");
        assert_eq!(
            build_get_url("Time", "Hans Zimmer", Some("  Inception  "), Some(180)),
            "https://lrclib.net/api/get?track_name=Time&artist_name=Hans+Zimmer&album_name=Inception&duration=180"
        );
        assert_eq!(
            build_get_url("Time", "Hans Zimmer", Some("   "), None),
            "https://lrclib.net/api/get?track_name=Time&artist_name=Hans+Zimmer"
        );

        let mut h = HashMap::new();
        h.insert("retry-after".into(), "12".into());
        assert_eq!(
            parse_error_name(br#"{"name":"TrackNotFound"}"#).as_deref(),
            Some("TrackNotFound")
        );
        assert_eq!(parse_error_name(br#"{"name":"bad-name!"}"#), None);
        assert_eq!(
            parse_error_name(&vec![b' '; MAX_LRCLIB_ERROR_BYTES + 1]),
            None
        );

        let e404 = map_lrclib_error(404, &h, br#"{"name":"TrackNotFound"}"#);
        assert_eq!(e404.code, ErrorCode::NoMatch);
        assert_eq!(e404.provider_code.as_deref(), Some("TrackNotFound"));

        let e429 = map_lrclib_error(429, &h, b"Too Many Requests");
        assert_eq!(e429.code, ErrorCode::RateLimited);
        assert_eq!(e429.retry_after_ms, Some(12_000));
        assert_eq!(e429.provider_code.as_deref(), Some("HTTP_429"));

        assert_eq!(
            map_lrclib_error(400, &h, b"{}").code,
            ErrorCode::UnsupportedFormat
        );
        assert_eq!(
            map_lrclib_error(401, &h, b"{}").code,
            ErrorCode::Unavailable
        );
        assert_eq!(
            map_lrclib_error(403, &h, b"{}").code,
            ErrorCode::Unavailable
        );
        let e503 = map_lrclib_error(503, &h, br#"{"name":"ServerOverloaded"}"#);
        assert_eq!(e503.code, ErrorCode::Transient);
        assert_eq!(e503.retry_after_ms, Some(12_000));
        assert_eq!(e503.provider_code.as_deref(), Some("ServerOverloaded"));
    }

    #[test]
    fn size_caps_and_album_normalization_are_enforced() {
        let too_big_body = vec![b' '; MAX_LRCLIB_RESPONSE_BYTES + 1];
        assert_eq!(
            decode_record(&too_big_body)
                .err()
                .and_then(|e| e.provider_code)
                .as_deref(),
            Some("LRCLIB_TOO_LARGE")
        );

        let big_field = "x".repeat(MAX_FIELD_BYTES + 1);
        let over_track =
            format!(r#"{{"id":1,"trackName":"{big_field}","artistName":"A","plainLyrics":"hi"}}"#);
        let rec_over_track = decode_record(over_track.as_bytes()).unwrap();
        assert_eq!(
            code(record_to_output(rec_over_track, "t", "A", None)),
            "LRCLIB_DECODE"
        );

        let over_album = format!(
            r#"{{"id":1,"trackName":"Time","artistName":"Hans Zimmer","albumName":"{big_field}","plainLyrics":"hi"}}"#
        );
        let rec_over_album = decode_record(over_album.as_bytes()).unwrap();
        assert_eq!(
            code(record_to_output(
                rec_over_album,
                "Time",
                "Hans Zimmer",
                None
            )),
            "LRCLIB_DECODE"
        );

        let blank_album = br#"{"id":1,"trackName":"Time","artistName":"Hans Zimmer","albumName":"   ","plainLyrics":"hi"}"#;
        let out_blank = record_to_output(
            decode_record(blank_album).unwrap(),
            "Time",
            "Hans Zimmer",
            None,
        )
        .unwrap();
        assert_eq!(out_blank.album_name, None);

        let trimmed_album = br#"{"id":1,"trackName":"Time","artistName":"Hans Zimmer","albumName":"  Inception  ","plainLyrics":"hi"}"#;
        let out_trimmed = record_to_output(
            decode_record(trimmed_album).unwrap(),
            "Time",
            "Hans Zimmer",
            None,
        )
        .unwrap();
        assert_eq!(out_trimmed.album_name.as_deref(), Some("Inception"));

        let big_lyrics = "a".repeat(MAX_LYRICS_BYTES + 1);
        let over_lyrics = format!(
            r#"{{"id":1,"trackName":"Time","artistName":"Hans Zimmer","plainLyrics":"{big_lyrics}"}}"#
        );
        let err = record_to_output(
            decode_record(over_lyrics.as_bytes()).unwrap(),
            "Time",
            "Hans Zimmer",
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert_eq!(err.provider_code.as_deref(), Some("LYRICS_TOO_LARGE"));
    }

    #[test]
    fn invoke_dispatches_manifest_and_rejects_bad_inputs_before_networking() {
        let no_net = |_: &str| -> FetchOutcome { panic!("unexpected network call") };
        let m: serde_json::Value = serde_json::from_str(&invoke_bytes_with(
            br#"{"contractVersion":"1.0","method":"manifest","params":{}}"#,
            no_net,
        ))
        .unwrap();
        assert_eq!(m["ok"], true);
        assert_eq!(m["result"]["id"], "org.vehicoule.lrclib");

        let bad_method: serde_json::Value = serde_json::from_str(&invoke_bytes_with(
            br#"{"contractVersion":"1.0","method":"search","params":{"query":"hi"}}"#,
            no_net,
        ))
        .unwrap();
        assert_eq!(bad_method["error"]["code"], "unsupported_format");

        let empty_artist: serde_json::Value = serde_json::from_str(&invoke_bytes_with(
            br#"{"contractVersion":"1.0","method":"lyrics","params":{"title":"Time","artists":["   "]}}"#,
            no_net,
        ))
        .unwrap();
        assert_eq!(empty_artist["error"]["code"], "unsupported_format");
    }
}
