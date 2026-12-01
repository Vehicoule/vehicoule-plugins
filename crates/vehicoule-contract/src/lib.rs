use serde::de::{DeserializeOwned, DeserializeSeed, Deserializer, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::fmt;
use std::marker::PhantomData;

/// Wire major implemented by this crate.
pub const CONTRACT_MAJOR: u32 = 1;
/// Highest wire minor this crate understands (`1.1` adds the `catalog` capability/methods).
pub const CONTRACT_MINOR: u32 = 1;
/// Envelope version used when the request's own version could not be read.
pub const FALLBACK_WIRE_VERSION: &str = "1.0";

/// Upper bound applied to any upstream Retry-After value (1 hour).
pub const MAX_RETRY_AFTER_MS: u64 = 3_600_000;
/// Maximum `limit` accepted by search/candidates/lyricsSearch methods.
pub const MAX_LIMIT: usize = 50;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvokeRequest<'a> {
    pub contract_version: &'a str,
    pub method: &'a str,
    #[serde(borrow)]
    pub params: &'a RawValue,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OkResponse<'a, T: Serialize> {
    contract_version: &'a str,
    ok: bool,
    result: T,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrResponse<'a> {
    contract_version: &'a str,
    ok: bool,
    error: ContractError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NoMatch,
    Unavailable,
    Offline,
    RateLimited,
    Transient,
    UnsupportedFormat,
    PluginFailure,
}

/// Host-owned failure subcodes. Plugins never emit `plugin_failure`; the host synthesizes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginFailureSubcode {
    Trap,
    Timeout,
    BadSignature,
    PolicyDenied,
    MalformedOutput,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContractError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subcode: Option<PluginFailureSubcode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

impl ContractError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        let retryable = matches!(
            code,
            ErrorCode::RateLimited | ErrorCode::Transient | ErrorCode::Offline
        );
        Self {
            code,
            message: message.into(),
            retry_after_ms: None,
            subcode: None,
            provider_code: None,
            retryable: Some(retryable),
        }
    }

    pub fn with_provider_code(mut self, code: impl Into<String>) -> Self {
        self.provider_code = Some(code.into());
        self
    }

    pub fn with_retry_after_ms(mut self, ms: Option<u64>) -> Self {
        self.retry_after_ms = ms;
        self
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::UnsupportedFormat, message)
    }

    pub fn no_match(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NoMatch, message)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unavailable, message)
    }

    pub fn transient(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Transient, message)
    }

    /// Upstream payload did not have the expected shape. Distinct from an empty result.
    pub fn malformed(provider_code: &str) -> Self {
        Self::transient("Unexpected upstream response shape").with_provider_code(provider_code)
    }

    pub fn rate_limited(message: impl Into<String>, retry_after_ms: Option<u64>) -> Self {
        Self::new(ErrorCode::RateLimited, message).with_retry_after_ms(retry_after_ms)
    }
}

/// A plugin accepts the same major and any minor up to its own (CONTRACT.md §1). The supported
/// minor is an input, not the constant, so the inclusive window is testable at a minor where
/// `<=` and `==` differ (`CONTRACT_MINOR` is 0 today, where they agree).
fn minor_is_supported(requested: u32, supported: u32) -> bool {
    requested <= supported
}

/// Wire-version negotiation (CONTRACT.md §1) against an explicit plugin minor ceiling.
pub fn negotiate_contract_version_for(
    version: &str,
    max_minor: u32,
) -> Result<&str, ContractError> {
    let parsed = version.split_once('.').and_then(|(major, minor)| {
        let canonical = |s: &str| {
            !s.is_empty()
                && s.len() <= 9
                && s.bytes().all(|b| b.is_ascii_digit())
                && (s == "0" || !s.starts_with('0'))
        };
        if canonical(major) && canonical(minor) {
            Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
        } else {
            None
        }
    });
    match parsed {
        Some((CONTRACT_MAJOR, minor)) if minor_is_supported(minor, max_minor) => Ok(version),
        _ => Err(ContractError::unsupported(format!(
            "Unsupported contractVersion; plugin supports {CONTRACT_MAJOR}.0 to {CONTRACT_MAJOR}.{max_minor}"
        ))),
    }
}

/// Wire-version negotiation (CONTRACT.md §1): the host sends `"1.<minor>"` with
/// `minor = min(hostMinor, pluginMinor)`; a plugin accepts the same major and any minor
/// up to its own, and answers with the version it was asked for.
pub fn negotiate_contract_version(version: &str) -> Result<&str, ContractError> {
    negotiate_contract_version_for(version, CONTRACT_MINOR)
}

/// Parses `Retry-After` (delta-seconds or IMF-fixdate) into milliseconds, capped at
/// [`MAX_RETRY_AFTER_MS`]. An HTTP-date is measured against the response `Date` header
/// (plugins have no clock); without one it yields `None`.
pub fn parse_retry_after_ms<'a, I>(headers: I) -> Option<u64>
where
    I: IntoIterator<Item = (&'a String, &'a String)>,
{
    let mut retry_after = None;
    let mut date = None;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("retry-after") {
            retry_after = Some(v.trim());
        } else if k.eq_ignore_ascii_case("date") {
            date = Some(v.trim());
        }
    }
    let value = retry_after?;
    let ms = if !value.is_empty() && value.len() <= 10 && value.bytes().all(|b| b.is_ascii_digit())
    {
        value.parse::<u64>().ok()?.saturating_mul(1000)
    } else {
        let target = parse_imf_fixdate(value)?;
        let now = parse_imf_fixdate(date?)?;
        (target.saturating_sub(now).max(0) as u64).saturating_mul(1000)
    };
    Some(ms.min(MAX_RETRY_AFTER_MS))
}

/// Parses RFC 9110 IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) into Unix seconds.
pub fn parse_imf_fixdate(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 29 || &b[3..5] != b", " || &b[25..] != b" GMT" {
        return None;
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = s.get(r)?;
        if part.bytes().all(|c| c.is_ascii_digit()) {
            part.parse().ok()
        } else {
            None
        }
    };
    let day = num(5..7)?;
    let month = MONTHS.iter().position(|m| s.get(8..11) == Some(*m))? as i64 + 1;
    let year = num(12..16)?;
    if b[7] != b' ' || b[11] != b' ' || b[16] != b' ' || b[19] != b':' || b[22] != b':' {
        return None;
    }
    let (hh, mm, ss) = (num(17..19)?, num(20..22)?, num(23..25)?);
    if !(1..=31).contains(&day) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// Rejects oversized input fields before any work or networking.
pub fn check_len(field: &str, value: &str, max_bytes: usize) -> Result<(), ContractError> {
    if value.len() > max_bytes {
        return Err(ContractError::unsupported(format!(
            "{field} exceeds {max_bytes} bytes"
        )));
    }
    Ok(())
}

/// Validates a list `limit` against the contract v1 range (`1..=50`).
pub fn check_limit(limit: usize) -> Result<usize, ContractError> {
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ContractError::unsupported(format!(
            "limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    Ok(limit)
}

/// `deserialize_with` helper: optional fields may be omitted, but explicit `null` is rejected.
pub fn non_null<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// `deserialize_with` helper: keeps at most `N` elements and skips the rest without
/// allocating them, so a large upstream array cannot exhaust guest memory.
pub fn bounded_vec<'de, D, T, const N: usize>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct V<T, const N: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for V<T, N> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an array")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut out = Vec::new();
            while out.len() < N {
                match seq.next_element::<T>()? {
                    Some(v) => out.push(v),
                    None => return Ok(out),
                }
            }
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(out)
        }
    }
    d.deserialize_seq(V::<T, N>(PhantomData))
}

/// Outcome of decoding a length-capped upstream string: the text is kept only when it fits, and the
/// oversized case is reported on its own so a caller can label it instead of reading a
/// present-but-dropped field as a missing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundedStr {
    Value(String),
    TooLarge,
}

impl BoundedStr {
    /// The text when it fit the cap, `None` when it was present but dropped as oversized.
    pub fn value(self) -> Option<String> {
        match self {
            Self::Value(s) => Some(s),
            Self::TooLarge => None,
        }
    }
}

/// `DeserializeSeed` decoding one optional string of at most `N` bytes into `buf`, reusing its
/// allocation. `present` and `over_cap` record whether the field was there and whether it was
/// dropped for exceeding the cap, so an oversized value is never copied out of the parser. This is
/// the only bounded-string visitor; the `deserialize_with` helpers below adapt it.
pub struct BoundedStrSeed<'a, const N: usize> {
    pub buf: &'a mut String,
    pub present: &'a mut bool,
    pub over_cap: &'a mut bool,
}

impl<'de, const N: usize> DeserializeSeed<'de> for BoundedStrSeed<'_, N> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        struct V<'a, const N: usize>(&'a mut String, &'a mut bool, &'a mut bool);
        impl<'de, const N: usize> Visitor<'de> for V<'_, N> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an optional string")
            }
            fn visit_str<E>(self, s: &str) -> Result<(), E> {
                if s.len() <= N {
                    self.0.clear();
                    self.0.push_str(s);
                    *self.1 = true;
                } else {
                    // Sticky by design: a hand-written map visitor that does not reject duplicate
                    // members cannot shrink an oversized field back under the cap, so an untrusted
                    // body fails closed instead of last-wins.
                    *self.2 = true;
                }
                Ok(())
            }
            fn visit_none<E>(self) -> Result<(), E> {
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<(), E> {
                Ok(())
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<(), D2::Error> {
                d.deserialize_str(self)
            }
        }
        d.deserialize_option(V::<N>(self.buf, self.present, self.over_cap))
    }
}

/// `deserialize_with` helper for optional upstream strings that keeps the oversized case distinct:
/// `None` when the field is absent or null, `Some(BoundedStr::TooLarge)` when it exceeded `N` bytes.
pub fn bounded_opt_str<'de, D, const N: usize>(d: D) -> Result<Option<BoundedStr>, D::Error>
where
    D: Deserializer<'de>,
{
    let mut buf = String::new();
    let mut present = false;
    let mut over_cap = false;
    let seed = BoundedStrSeed::<N> {
        buf: &mut buf,
        present: &mut present,
        over_cap: &mut over_cap,
    };
    seed.deserialize(d)?;
    Ok(match (present, over_cap) {
        (_, true) => Some(BoundedStr::TooLarge),
        (true, false) => Some(BoundedStr::Value(buf)),
        (false, false) => None,
    })
}

/// `deserialize_with` helper for required upstream strings: a value above `N` bytes decodes as
/// [`BoundedStr::TooLarge`], while a missing or null value is a decode error.
pub fn bounded_req_str<'de, D, const N: usize>(d: D) -> Result<BoundedStr, D::Error>
where
    D: Deserializer<'de>,
{
    bounded_opt_str::<D, N>(d)?
        .ok_or_else(|| <D::Error as serde::de::Error>::custom("missing required string"))
}

/// `deserialize_with` helper for optional upstream strings: the length is checked on the borrowed
/// text before any allocation; longer values (and null) decode as `None`. Use [`bounded_opt_str`]
/// when a caller must tell an oversized value from a missing one.
pub fn bounded_string<'de, D, const N: usize>(d: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(bounded_opt_str::<D, N>(d)?.and_then(BoundedStr::value))
}

// --- Shared Domain Models ---

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditionHints {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remix: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaster: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acoustic: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrumental: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radio_edit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clean: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_video: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackCandidate {
    pub provider_id: String,
    pub title: String,
    pub artists: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    pub edition_hints: EditionHints,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stream {
    pub url: String,
    pub mime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_length: Option<u64>,
    /// Diagnostic only; hosts must not branch on it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub itag: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_progressive: Option<bool>,
}

// --- Method Payloads ---

pub fn default_limit() -> usize {
    10
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "host", derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct SearchInput {
    pub query: String,
    #[serde(default, deserialize_with = "non_null")]
    pub universe: Option<String>,
    #[serde(default, deserialize_with = "non_null")]
    pub kind: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub locale: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "host", derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct SearchItem {
    pub provider_id: String,
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edition_hints: Option<EditionHints>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "host", derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct SearchOutput {
    pub query: String,
    pub items: Vec<SearchItem>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "host", derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct CandidatesInput {
    pub title: String,
    pub artists: Vec<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub verification_only: bool,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "host", derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct CandidatesOutput {
    pub candidates: Vec<TrackCandidate>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "host", derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct ResolveInput {
    pub provider_id: String,
    /// Diagnostic only: forces one provider client for testing.
    #[serde(default)]
    pub preferred_client: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "host", derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct ResolveOutput {
    pub provider_id: String,
    pub streams: Vec<Stream>,
    /// Diagnostic only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_used: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "host", derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct LyricsInput {
    pub title: String,
    pub artists: Vec<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub isrc: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "host", derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct LyricsOutput {
    pub provider_id: String,
    pub track_name: String,
    pub artist_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub instrumental: bool,
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_word_sync: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "host", derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct LyricsSearchInput {
    pub lyric_query: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "host", derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct LyricsSearchOutput {
    pub query: String,
    pub candidates: Vec<TrackCandidate>,
}

// --- Contract 1.1: Universal Catalog Capability (`catalog`) ---

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogItemRef {
    pub provider_id: String,
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogTrack {
    pub provider_id: String,
    pub title: String,
    pub artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition_hints: Option<EditionHints>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogShelf {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    pub items: Vec<CatalogItemRef>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[cfg_attr(feature = "host", derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct CatalogHomeInput {
    #[serde(default, deserialize_with = "non_null")]
    pub universe: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub continuation: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "host", derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct CatalogHomeOutput {
    pub shelves: Vec<CatalogShelf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "host", derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct CatalogAlbumInput {
    pub provider_id: String,
    #[serde(default)]
    pub locale: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "host", derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct CatalogAlbumOutput {
    pub provider_id: String,
    pub title: String,
    pub artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artist_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub tracks: Vec<CatalogTrack>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "host", derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct CatalogArtistInput {
    pub provider_id: String,
    #[serde(default)]
    pub locale: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "host", derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct CatalogArtistOutput {
    pub provider_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub top_tracks: Vec<CatalogTrack>,
    pub shelves: Vec<CatalogShelf>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "host", derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct CatalogPlaylistInput {
    pub provider_id: String,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub continuation: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "host", derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct CatalogPlaylistOutput {
    pub provider_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
    pub tracks: Vec<CatalogTrack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<String>,
}

#[cfg(feature = "host")]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub contract_version: String,
    pub min_host_version: String,
    #[serde(default)]
    pub universes: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[cfg(feature = "host")]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvokeResponse<T> {
    pub contract_version: String,
    pub ok: bool,
    pub result: Option<T>,
    pub error: Option<ContractError>,
}

/// Serializes a successful envelope at the negotiated wire version.
pub fn ok_json<T: Serialize>(version: &str, result: T) -> String {
    serde_json::to_string(&OkResponse {
        contract_version: version,
        ok: true,
        result,
    })
    .unwrap_or_else(|_| err_json(version, ContractError::transient("Failed to encode result")))
}

/// Serializes an error envelope at the negotiated wire version.
pub fn err_json(version: &str, error: ContractError) -> String {
    serde_json::to_string(&ErrResponse {
        contract_version: version,
        ok: false,
        error,
    })
    .unwrap_or_default()
}

/// Wraps a pre-encoded JSON object (e.g. the embedded manifest.json) in an ok envelope.
pub fn ok_raw_json(version: &str, raw_object: &str) -> String {
    format!(
        "{{\"contractVersion\":\"{}\",\"ok\":true,\"result\":{}}}",
        version,
        raw_object.trim()
    )
}

/// Decodes `params` for one method and runs its handler, producing the full envelope.
pub fn respond<I, O>(
    version: &str,
    method: &str,
    params: &RawValue,
    handler: impl FnOnce(I) -> Result<O, ContractError>,
) -> String
where
    I: DeserializeOwned,
    O: Serialize,
{
    match serde_json::from_str::<I>(params.get()) {
        Ok(input) => match handler(input) {
            Ok(out) => ok_json(version, out),
            Err(e) => err_json(version, e),
        },
        Err(_) => err_json(
            version,
            ContractError::unsupported(format!("Invalid {method} params")),
        ),
    }
}

/// Parses the envelope, negotiates the version up to `max_minor` and hands `(version, method, params)` to `route`.
pub fn dispatch_minor(
    raw_input: &[u8],
    max_minor: u32,
    route: impl FnOnce(&str, &str, &RawValue) -> String,
) -> String {
    let req: InvokeRequest<'_> = match serde_json::from_slice(raw_input) {
        Ok(r) => r,
        Err(_) => {
            return err_json(
                FALLBACK_WIRE_VERSION,
                ContractError::unsupported("Invalid invoke request JSON"),
            )
        }
    };
    match negotiate_contract_version_for(req.contract_version, max_minor) {
        Ok(version) => {
            if !req.params.get().trim_start().starts_with('{') {
                return err_json(
                    version,
                    ContractError::unsupported("Invoke params must be a JSON object"),
                );
            }
            route(version, req.method, req.params)
        }
        Err(e) => err_json(FALLBACK_WIRE_VERSION, e),
    }
}

/// Parses the envelope, negotiates the version up to [`CONTRACT_MINOR`] and hands `(version, method, params)` to `route`.
pub fn dispatch(raw_input: &[u8], route: impl FnOnce(&str, &str, &RawValue) -> String) -> String {
    dispatch_minor(raw_input, CONTRACT_MINOR, route)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn retry(pairs: &[(&str, &str)]) -> Option<u64> {
        let h = headers(pairs);
        parse_retry_after_ms(h.iter().map(|(k, v)| (k, v)))
    }

    #[test]
    fn negotiation_accepts_same_major_lower_or_equal_minor() {
        assert!(negotiate_contract_version("1.0").is_ok());
        assert!(negotiate_contract_version("1.1").is_ok());
        assert!(negotiate_contract_version_for("1.0", 0).is_ok());
        assert!(negotiate_contract_version_for("1.1", 0).is_err());
        for bad in [
            "1.2", "2.0", "0.9", "1", "1.", ".0", "01.0", "1.00", "1.0.0", "1.x", "", "1.-0",
        ] {
            assert!(negotiate_contract_version(bad).is_err(), "{bad}");
        }
    }

    /// The window is "any minor up to ours" (CONTRACT.md §1), not "exactly ours". Exercised at a
    /// supported minor of 1, where the two readings differ: `==` refuses 0 and `<=` accepts it.
    #[test]
    fn negotiation_window_is_inclusive_of_the_supported_minor() {
        assert!(minor_is_supported(0, 1));
        assert!(minor_is_supported(1, 1));
        assert!(!minor_is_supported(2, 1));
        assert!(!minor_is_supported(u32::MAX, 0));
        assert!(minor_is_supported(0, 0));
        assert!(minor_is_supported(CONTRACT_MINOR, CONTRACT_MINOR));
    }

    #[test]
    fn retry_after_seconds_date_and_cap() {
        assert_eq!(retry(&[("Retry-After", "30")]), Some(30_000));
        assert_eq!(
            retry(&[("retry-after", "999999")]),
            Some(MAX_RETRY_AFTER_MS)
        );
        assert_eq!(
            retry(&[
                ("retry-after", "Wed, 21 Oct 2015 07:28:30 GMT"),
                ("date", "Wed, 21 Oct 2015 07:28:00 GMT")
            ]),
            Some(30_000)
        );
        // Date in the past -> zero; no Date header -> unknown; garbage -> unknown.
        assert_eq!(
            retry(&[
                ("retry-after", "Wed, 21 Oct 2015 07:27:00 GMT"),
                ("date", "Wed, 21 Oct 2015 07:28:00 GMT")
            ]),
            Some(0)
        );
        assert_eq!(
            retry(&[("retry-after", "Wed, 21 Oct 2015 07:28:30 GMT")]),
            None
        );
        assert_eq!(retry(&[("retry-after", "-5")]), None);
        assert_eq!(retry(&[]), None);
        assert_eq!(parse_imf_fixdate("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_imf_fixdate("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
    }

    #[test]
    fn bounded_string_drops_oversized_values() {
        #[derive(Deserialize)]
        struct W {
            #[serde(default, deserialize_with = "bounded_string::<_, 3>")]
            a: Option<String>,
            #[serde(default, deserialize_with = "bounded_string::<_, 3>")]
            b: Option<String>,
            #[serde(default, deserialize_with = "bounded_string::<_, 3>")]
            c: Option<String>,
        }
        let w: W = serde_json::from_str(r#"{"a":"abc","b":"abcd","c":null}"#).unwrap();
        assert_eq!((w.a.as_deref(), w.b, w.c), (Some("abc"), None, None));
    }

    #[test]
    fn bounded_str_helpers_keep_oversized_apart_from_missing() {
        #[derive(Deserialize)]
        struct W {
            #[serde(default, deserialize_with = "bounded_opt_str::<_, 3>")]
            a: Option<BoundedStr>,
            #[serde(default, deserialize_with = "bounded_opt_str::<_, 3>")]
            b: Option<BoundedStr>,
            #[serde(default, deserialize_with = "bounded_opt_str::<_, 3>")]
            c: Option<BoundedStr>,
            #[serde(deserialize_with = "bounded_req_str::<_, 3>")]
            d: BoundedStr,
        }
        let w: W = serde_json::from_str(r#"{"a":"abc","b":"abcd","c":null,"d":"abc"}"#).unwrap();
        assert_eq!(w.a.and_then(BoundedStr::value).as_deref(), Some("abc"));
        assert_eq!(w.b, Some(BoundedStr::TooLarge));
        assert_eq!(w.c, None);
        assert_eq!(w.d.value().as_deref(), Some("abc"));
        // A required field is neither nullable nor optional.
        assert!(serde_json::from_str::<W>(r#"{"b":"abc","d":null}"#).is_err());
        assert!(serde_json::from_str::<W>(r#"{"b":"abc"}"#).is_err());
    }

    #[test]
    fn bounded_str_seed_keeps_oversized_sticky_across_duplicate_members() {
        use serde::de::MapAccess;

        struct W(String, bool, bool);
        // A hand-written map visitor, like the one YTM uses for an adaptiveFormat, sees both
        // members of a repeated key; a derived struct rejects the object before this point.
        impl<'de> Deserialize<'de> for W {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> Visitor<'de> for V {
                    type Value = W;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("an object")
                    }
                    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<W, A::Error> {
                        let mut buf = String::new();
                        let mut present = false;
                        let mut over_cap = false;
                        while map.next_key::<IgnoredAny>()?.is_some() {
                            map.next_value_seed(BoundedStrSeed::<3> {
                                buf: &mut buf,
                                present: &mut present,
                                over_cap: &mut over_cap,
                            })?;
                        }
                        Ok(W(buf, present, over_cap))
                    }
                }
                d.deserialize_map(V)
            }
        }

        // An oversized first occurrence stays oversized when a duplicate member fits: the cap
        // cannot be undone by a later member of an untrusted body.
        let w: W = serde_json::from_str(r#"{"a":"abcd","a":"abc"}"#).unwrap();
        assert_eq!((w.0.as_str(), w.1, w.2), ("abc", true, true));
    }

    #[test]
    fn bounded_vec_keeps_prefix_and_skips_rest() {
        #[derive(Deserialize)]
        struct W {
            #[serde(deserialize_with = "bounded_vec::<_, u8, 2>")]
            v: Vec<u8>,
        }
        let w: W = serde_json::from_str(r#"{"v":[1,2,3,{"x":[4]}]}"#).unwrap();
        assert_eq!(w.v, vec![1, 2]);
    }

    #[test]
    fn dispatch_and_respond_validate_envelope_params_and_versions() {
        let bad_json = dispatch(b"{not json", |_, _, _| unreachable!());
        let v: serde_json::Value = serde_json::from_str(&bad_json).unwrap();
        assert_eq!(v["contractVersion"], FALLBACK_WIRE_VERSION);
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"]["code"], "unsupported_format");

        let bad_ver = dispatch(
            br#"{"contractVersion":"2.0","method":"manifest","params":{}}"#,
            |_, _, _| unreachable!(),
        );
        let v: serde_json::Value = serde_json::from_str(&bad_ver).unwrap();
        assert_eq!(v["contractVersion"], FALLBACK_WIRE_VERSION);
        assert_eq!(v["error"]["code"], "unsupported_format");

        for bad_params in ["null", "123", "[]", "\"abc\""] {
            let req =
                format!(r#"{{"contractVersion":"1.0","method":"manifest","params":{bad_params}}}"#);
            let res = dispatch(req.as_bytes(), |_, _, _| unreachable!());
            let v: serde_json::Value = serde_json::from_str(&res).unwrap();
            assert_eq!(
                v["error"]["code"], "unsupported_format",
                "params={bad_params}"
            );
        }

        let manifest_res = dispatch(
            br#"{"contractVersion":"1.0","method":"manifest","params":{}}"#,
            |ver, method, _| {
                assert_eq!(method, "manifest");
                ok_raw_json(ver, " {\"id\":\"x\"} ")
            },
        );
        let v: serde_json::Value = serde_json::from_str(&manifest_res).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["result"]["id"], "x");

        let bad_search = dispatch(
            br#"{"contractVersion":"1.0","method":"search","params":{"query":"hi","universe":null}}"#,
            |ver, method, params| respond(ver, method, params, |_: SearchInput| Ok(serde_json::json!({}))),
        );
        let v: serde_json::Value = serde_json::from_str(&bad_search).unwrap();
        assert_eq!(v["error"]["code"], "unsupported_format");

        let bad_kind = dispatch(
            br#"{"contractVersion":"1.0","method":"search","params":{"query":"hi","kind":null}}"#,
            |ver, method, params| {
                respond(ver, method, params, |_: SearchInput| {
                    Ok(serde_json::json!({}))
                })
            },
        );
        let v: serde_json::Value = serde_json::from_str(&bad_kind).unwrap();
        assert_eq!(v["error"]["code"], "unsupported_format");
    }

    #[test]
    fn check_len_check_limit_and_imf_fixdate_boundaries() {
        assert!(check_len("title", "abc", 3).is_ok());
        assert_eq!(
            check_len("title", "abcd", 3).unwrap_err().code,
            ErrorCode::UnsupportedFormat
        );
        assert_eq!(check_limit(1).unwrap(), 1);
        assert_eq!(check_limit(50).unwrap(), 50);
        assert_eq!(
            check_limit(0).unwrap_err().code,
            ErrorCode::UnsupportedFormat
        );
        assert_eq!(
            check_limit(51).unwrap_err().code,
            ErrorCode::UnsupportedFormat
        );

        // Leap year 2024-02-29 vs non-leap 2100-02-28 -> 2100-03-01, plus leap second 23:59:60.
        let feb29 = parse_imf_fixdate("Thu, 29 Feb 2024 00:00:00 GMT").unwrap();
        let mar01 = parse_imf_fixdate("Fri, 01 Mar 2024 00:00:00 GMT").unwrap();
        assert_eq!(mar01 - feb29, 86_400);
        let leap_sec = parse_imf_fixdate("Tue, 31 Dec 2024 23:59:60 GMT").unwrap();
        assert!(leap_sec > mar01);
        assert_eq!(parse_imf_fixdate("Thu, 00 Jan 2024 00:00:00 GMT"), None);
        assert_eq!(parse_imf_fixdate("Thu, 32 Jan 2024 00:00:00 GMT"), None);
        assert_eq!(parse_imf_fixdate("Thu, 01 Jan 2024 24:00:00 GMT"), None);
        assert_eq!(parse_imf_fixdate("Thu, 01 Jan 2024 00:60:00 GMT"), None);
        assert_eq!(parse_imf_fixdate("Thu, 01 Jan 2024 00:00:61 GMT"), None);
        assert_eq!(parse_imf_fixdate("Thu, 01 Foo 2024 00:00:00 GMT"), None);
        assert_eq!(parse_imf_fixdate("Thu, 01 Jan 2024 00:00:00 UTC"), None);
    }
}
