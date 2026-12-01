//! Vehicoule signed plugin catalog: strict canonical JSON profile v1, a two-role trust model
//! (offline root key signs `keys.json`, catalog key signs `index.json`) and a stateful verifier
//! that takes and returns the host's persisted [`TrustState`]. See README.md "Signed catalog".

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::de::{DeserializeOwned, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

#[cfg(any(test, feature = "vectors"))]
pub mod vectors;

pub const KEYS_DOMAIN_PREFIX: &[u8] = b"vehicoule-catalog-keys-v1\n";
pub const INDEX_DOMAIN_PREFIX: &[u8] = b"vehicoule-catalog-index-v1\n";

/// Largest integer allowed anywhere in a signed document (exact in IEEE-754 doubles).
pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
/// Largest accepted signed document.
pub const MAX_DOC_BYTES: usize = 1024 * 1024;
/// Largest accepted plugin artifact.
pub const MAX_ARTIFACT_BYTES: u64 = 8 * 1024 * 1024;
/// Cap on `index.expires - index.generatedAt`: a captured index cannot be replayed (frozen) longer.
pub const MAX_INDEX_VALIDITY_DAYS: i64 = 35;
const MAX_KEYS: usize = 16;
const MAX_PLUGINS: usize = 64;

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

/// Verification failure. `code` is stable and shared with the golden vectors and the Kotlin port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyError {
    pub code: &'static str,
    pub detail: String,
}

impl VerifyError {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

macro_rules! codes {
    ($($name:ident = $code:literal),* $(,)?) => {
        /// Stable error codes.
        pub mod code { $(pub const $name: &str = $code;)* }
        $(#[allow(non_snake_case)] fn $name(detail: impl Into<String>) -> VerifyError {
            VerifyError::new($code, detail)
        })*
    };
}

codes! {
    MALFORMED = "malformed",
    WEAK_KEY = "weak_key",
    THRESHOLD = "threshold",
    ROLLBACK = "rollback",
    VERSION_GAP = "version_gap",
    DIGEST_MISMATCH = "digest_mismatch",
    REVOKED_KEY = "revoked_key",
    EXPIRED = "expired",
    VALIDITY_TOO_LONG = "validity_too_long",
    WRONG_REPOSITORY = "wrong_repository",
    WRONG_CHANNEL = "wrong_channel",
    KEYS_BINDING = "keys_binding",
    ARTIFACT_NOT_LISTED = "artifact_not_listed",
    ARTIFACT_MISMATCH = "artifact_mismatch",
    PLUGIN_REVOKED = "plugin_revoked",
    FUTURE_DATED = "future_dated",
    CORRUPT_STATE = "corrupt_state",
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for VerifyError {}

// ---------------------------------------------------------------------------------------------
// Signed documents (profile v1: unknown fields and explicit nulls are rejected)
// ---------------------------------------------------------------------------------------------

/// Optional fields may be omitted but never `null`.
fn non_null<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SignatureEntry {
    pub key_id: String,
    pub alg: String,
    pub sig: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Root,
    Catalog,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeyEntry {
    pub key_id: String,
    pub alg: String,
    pub public_key: String,
    pub role: Role,
    #[serde(
        default,
        deserialize_with = "non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
}

/// Payload of `keys.json`, the root document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeysPayload {
    #[serde(rename = "type")]
    pub doc_type: String,
    pub schema_version: u64,
    pub repository: String,
    pub version: u64,
    pub expires: String,
    pub keys: Vec<KeyEntry>,
    pub revoked_key_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub contract_version: String,
    pub min_host_version: String,
    pub universes: Vec<String>,
    pub capabilities: Vec<String>,
    pub allowlist: Vec<String>,
    pub required_host_imports: Vec<String>,
    pub sha256: String,
    pub size: u64,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Revocation {
    pub id: String,
    pub versions: Vec<String>,
    pub reason: String,
    pub revoked_at: String,
}

/// Payload of `index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IndexPayload {
    #[serde(rename = "type")]
    pub doc_type: String,
    pub schema_version: u64,
    pub repository: String,
    pub channel: String,
    pub revision: u64,
    pub generated_at: String,
    pub expires: String,
    /// Root generation this index was signed under (version + digest of `keys.json`).
    pub keys_version: u64,
    pub keys_digest: String,
    pub plugins: Vec<PluginEntry>,
    pub revoked: Vec<Revocation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedDocument<T> {
    pub signed: T,
    pub signatures: Vec<SignatureEntry>,
}

// ---------------------------------------------------------------------------------------------
// Canonical JSON profile v1
// ---------------------------------------------------------------------------------------------

/// Canonical form: UTF-8, no whitespace, object members sorted by UTF-8 bytes of the key,
/// arrays in order, integers in shortest decimal within ±(2^53−1), no floats, no nulls.
/// Strings escape only `"` `\\` and U+0000–U+001F (`\b \f \n \r \t`, else `\u00xx` lowercase);
/// everything else (incl. `/`, U+007F, U+2028, non-ASCII) is emitted raw. No Unicode normalization.
pub fn canonical_json(value: &Value) -> Result<String, VerifyError> {
    let mut out = String::new();
    write_canonical(value, &mut out)?;
    Ok(out)
}

fn write_canonical(value: &Value, out: &mut String) -> Result<(), VerifyError> {
    match value {
        Value::Null => return Err(MALFORMED("null is not allowed in signed documents")),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let ok = match (n.as_u64(), n.as_i64()) {
                (Some(u), _) => u <= MAX_SAFE_INTEGER,
                (None, Some(i)) => i >= -(MAX_SAFE_INTEGER as i64),
                _ => false,
            };
            if !ok {
                return Err(MALFORMED("number outside the integer profile"));
            }
            out.push_str(&n.to_string());
        }
        Value::String(s) => write_canonical_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            out.push('{');
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_string(k, out);
                out.push(':');
                write_canonical(v, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_canonical_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Maximum nesting depth accepted by [`parse_strict_value`].
pub const MAX_DEPTH: usize = 32;

/// Strict JSON decoder for the profile: rejects duplicate object members, floats (any number
/// with a fraction or exponent), nesting deeper than [`MAX_DEPTH`], invalid UTF-8, lone
/// surrogates, raw control characters in strings and trailing data.
pub fn parse_strict_value(bytes: &[u8]) -> Result<Value, VerifyError> {
    struct Seed(usize);
    impl<'de> DeserializeSeed<'de> for Seed {
        type Value = Value;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> Visitor<'de> for Seed {
        type Value = Value;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a profile-v1 JSON value")
        }
        fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
            Ok(Value::Bool(v))
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Value, E> {
            if v < -(MAX_SAFE_INTEGER as i64) || v > MAX_SAFE_INTEGER as i64 {
                return Err(E::custom("number outside the integer profile"));
            }
            Ok(Value::from(v))
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Value, E> {
            if v > MAX_SAFE_INTEGER {
                return Err(E::custom("number outside the integer profile"));
            }
            Ok(Value::from(v))
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Value, E> {
            Err(E::custom("floats are not allowed"))
        }
        fn visit_str<E>(self, v: &str) -> Result<Value, E> {
            Ok(Value::String(v.to_string()))
        }
        fn visit_unit<E>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
            if self.0 >= MAX_DEPTH {
                return Err(serde::de::Error::custom("nesting too deep"));
            }
            let mut out = Vec::new();
            while let Some(v) = seq.next_element_seed(Seed(self.0 + 1))? {
                out.push(v);
            }
            Ok(Value::Array(out))
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
            if self.0 >= MAX_DEPTH {
                return Err(serde::de::Error::custom("nesting too deep"));
            }
            let mut out = serde_json::Map::new();
            while let Some(k) = map.next_key::<String>()? {
                let v = map.next_value_seed(Seed(self.0 + 1))?;
                if out.insert(k, v).is_some() {
                    return Err(serde::de::Error::custom("duplicate object member"));
                }
            }
            Ok(Value::Object(out))
        }
    }
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let v = Seed(0)
        .deserialize(&mut de)
        .map_err(|e| MALFORMED(format!("profile violation: {e}")))?;
    de.end().map_err(|_| MALFORMED("trailing data"))?;
    Ok(v)
}

/// Bytes covered by a signature: `domain_prefix || canonical_json(payload)`.
pub fn signing_message<T: Serialize>(prefix: &[u8], payload: &T) -> Result<Vec<u8>, VerifyError> {
    let value = serde_json::to_value(payload).map_err(|e| MALFORMED(e.to_string()))?;
    let mut msg = prefix.to_vec();
    msg.extend_from_slice(canonical_json(&value)?.as_bytes());
    Ok(msg)
}

/// Document digest: lowercase hex SHA-256 of the signing message.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Parses a signed document under the strict profile. Returns it with its signing message.
/// The strict decoder rejects duplicates, floats, bad Unicode and trailing data; typing then
/// rejects unknown fields and nulls; the canonical form is computed from the typed value, so
/// what is verified is exactly what is consumed.
fn parse_signed<T: DeserializeOwned + Serialize>(
    bytes: &[u8],
    prefix: &[u8],
) -> Result<(SignedDocument<T>, Vec<u8>), VerifyError> {
    if bytes.len() > MAX_DOC_BYTES {
        return Err(MALFORMED("document too large"));
    }
    let value = parse_strict_value(bytes)?;
    let doc: SignedDocument<T> =
        serde_json::from_value(value).map_err(|e| MALFORMED(format!("profile violation: {e}")))?;
    let msg = signing_message(prefix, &doc.signed)?;
    if doc.signatures.len() > MAX_KEYS {
        return Err(MALFORMED("too many signatures"));
    }
    Ok((doc, msg))
}

// ---------------------------------------------------------------------------------------------
// Field validation
// ---------------------------------------------------------------------------------------------

fn matches(s: &str, max: usize, ok: impl Fn(u8) -> bool) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(ok)
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The one grammar for every identifier the catalog carries: repositories, channels and plugin ids
/// (`^[a-z0-9][a-z0-9._-]{0,63}$`). One predicate, so a channel cannot be accepted by the signer
/// and refused by the verifier; the CLI uses it to refuse a bad flag before reading any key.
pub fn is_ident(s: &str) -> bool {
    matches(s, 64, |b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)
    }) && s.as_bytes()[0].is_ascii_alphanumeric()
}

pub fn is_plugin_id(s: &str) -> bool {
    is_ident(s) && s.len() >= 2
}

/// Longest accepted version string (a catalogue bound, not a SemVer one).
const MAX_VERSION_LEN: usize = 64;

/// One dot-separated pre-release or build identifier: `[0-9A-Za-z-]+` (SemVer 2.0.0 §9).
fn is_semver_identifier(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A numeric identifier without a leading zero: `0` or `[1-9][0-9]*` (§2, §9).
fn is_semver_number(n: &str) -> bool {
    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && (n == "0" || !n.starts_with('0'))
}

/// SemVer 2.0.0 `major.minor.patch[-prerelease][+build]`, ASCII only and bounded. Numeric
/// pre-release identifiers must not carry a leading zero (§9); build identifiers may. Build
/// metadata is refused when `allow_build` is false (`minHostVersion` is not an ordering hint).
fn is_semver(s: &str, allow_build: bool) -> bool {
    if s.is_empty() || s.len() > MAX_VERSION_LEN || !s.is_ascii() {
        return false;
    }
    let (version, build) = match s.split_once('+') {
        Some((rest, build)) if allow_build => (rest, Some(build)),
        Some(_) => return false,
        None => (s, None),
    };
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let mut numbers = core.split('.');
    let (Some(major), Some(minor), Some(patch), None) = (
        numbers.next(),
        numbers.next(),
        numbers.next(),
        numbers.next(),
    ) else {
        return false;
    };
    if !is_semver_number(major) || !is_semver_number(minor) || !is_semver_number(patch) {
        return false;
    }
    let pre_ok = pre.is_none_or(|pre| {
        pre.split('.').all(|id| {
            is_semver_identifier(id)
                && (!id.bytes().all(|b| b.is_ascii_digit()) || is_semver_number(id))
        })
    });
    let build_ok = build.is_none_or(|build| build.split('.').all(is_semver_identifier));
    pre_ok && build_ok
}

pub fn is_version(s: &str) -> bool {
    is_semver(s, true)
}

fn is_text(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}

pub fn is_host_pattern(s: &str) -> bool {
    let host = s.strip_prefix("*.").unwrap_or(s);
    let labels: Vec<&str> = host.split('.').collect();
    host.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|l| {
            matches(l, 63, |b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'
            }) && !l.starts_with('-')
                && !l.ends_with('-')
        })
        && labels
            .last()
            .is_some_and(|tld| !tld.bytes().all(|b| b.is_ascii_digit()) && !tld.starts_with("0x"))
}

const UNIVERSES: &[&str] = &["music", "video", "books"];
const CAPABILITIES: &[&str] = &[
    "search",
    "candidates",
    "resolve-stream",
    "lyrics",
    "lyrics-search",
    "catalog",
];

/// Strict UTC timestamp `YYYY-MM-DDTHH:MM:SSZ`.
pub fn parse_timestamp(s: &str) -> Result<OffsetDateTime, VerifyError> {
    let dt = OffsetDateTime::parse(s, &Rfc3339)
        .map_err(|_| MALFORMED(format!("bad timestamp {s:?}")))?;
    if s.len() != 20 || format_timestamp(dt) != s {
        return Err(MALFORMED(format!(
            "timestamp not in canonical UTC form: {s:?}"
        )));
    }
    Ok(dt)
}

pub fn format_timestamp(dt: OffsetDateTime) -> String {
    let dt = dt
        .to_offset(time::UtcOffset::UTC)
        .replace_nanosecond(0)
        .unwrap_or(dt);
    dt.format(&Rfc3339).unwrap_or_default()
}

fn decode_b64<const N: usize>(s: &str, what: &str) -> Result<[u8; N], VerifyError> {
    let raw = B64
        .decode(s)
        .map_err(|_| MALFORMED(format!("{what}: bad base64")))?;
    if B64.encode(&raw) != s {
        return Err(MALFORMED(format!("{what}: non-canonical base64")));
    }
    raw.try_into()
        .map_err(|_| MALFORMED(format!("{what}: must be {N} bytes")))
}

/// Key ID = lowercase hex of the first 8 bytes of SHA-256(raw 32-byte public key).
pub fn key_id(vk: &VerifyingKey) -> String {
    sha256_hex(vk.as_bytes())[..16].to_string()
}

/// Admission check for a public key: canonical encoding, valid point, not small-order.
pub fn admit_public_key(b64: &str) -> Result<VerifyingKey, VerifyError> {
    let raw: [u8; 32] = decode_b64(b64, "publicKey")?;
    let vk =
        VerifyingKey::from_bytes(&raw).map_err(|_| WEAK_KEY("public key is not a curve point"))?;
    if vk.is_weak() {
        return Err(WEAK_KEY("public key has small order"));
    }
    if vk.to_edwards().compress().to_bytes() != raw {
        return Err(WEAK_KEY("public key encoding is not canonical"));
    }
    Ok(vk)
}

fn validate_keys(p: &KeysPayload) -> Result<(), VerifyError> {
    if p.doc_type != "keys" || p.schema_version != 1 {
        return Err(MALFORMED("not a v1 keys document"));
    }
    if !is_ident(&p.repository) {
        return Err(MALFORMED("bad repository"));
    }
    if p.version == 0 {
        return Err(MALFORMED("version must be >= 1"));
    }
    parse_timestamp(&p.expires)?;
    if p.keys.is_empty() || p.keys.len() > MAX_KEYS || p.revoked_key_ids.len() > 256 {
        return Err(MALFORMED("bad key list size"));
    }
    let mut ids = BTreeSet::new();
    for k in &p.keys {
        if k.alg != "ed25519" {
            return Err(MALFORMED("unsupported alg"));
        }
        if k.label.as_deref().is_some_and(|l| !is_text(l, 64)) {
            return Err(MALFORMED("bad label"));
        }
        let vk = admit_public_key(&k.public_key)?;
        if key_id(&vk) != k.key_id {
            return Err(MALFORMED("keyId does not match publicKey"));
        }
        // One role per key: the same key cannot appear twice (e.g. as root and catalog).
        if !ids.insert(k.key_id.as_str()) {
            return Err(MALFORMED("duplicate key"));
        }
    }
    for role in [Role::Root, Role::Catalog] {
        if !p.keys.iter().any(|k| k.role == role) {
            return Err(MALFORMED("keys document needs a root and a catalog key"));
        }
    }
    let mut revoked = BTreeSet::new();
    for id in &p.revoked_key_ids {
        if !is_hex(id, 16) || !revoked.insert(id) {
            return Err(MALFORMED("bad revokedKeyIds"));
        }
        if ids.contains(id.as_str()) {
            return Err(REVOKED_KEY("a revoked key is listed as active"));
        }
    }
    Ok(())
}

/// Strictly parses and validates an index document without verifying signatures (release
/// tooling: the previous release state must be well formed).
pub fn parse_index_document(bytes: &[u8]) -> Result<SignedDocument<IndexPayload>, VerifyError> {
    let (doc, _) = parse_signed::<IndexPayload>(bytes, INDEX_DOMAIN_PREFIX)?;
    validate_index(&doc.signed)?;
    Ok(doc)
}

/// Manifest metadata validated against the Contract v1 manifest/index rules before a plugin is
/// staged or an entry is signed. Named fields: the positional form this replaced had eleven
/// same-typed string arguments, and the stager and the verifier passed them in call order.
pub struct ManifestMetadata<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub version: &'a str,
    pub description: Option<&'a str>,
    pub license: Option<&'a str>,
    pub contract_version: &'a str,
    pub min_host_version: &'a str,
    pub universes: &'a [String],
    pub capabilities: &'a [String],
    pub allowlist: &'a [String],
    pub required_host_imports: &'a [String],
}

impl ManifestMetadata<'_> {
    /// Rejects any metadata the signed index would be refused for.
    pub fn validate(&self) -> Result<(), VerifyError> {
        let list_ok = |v: &[String], allowed: &[&str]| {
            !v.is_empty()
                && v.iter().all(|x| allowed.contains(&x.as_str()))
                && v.iter().collect::<BTreeSet<_>>().len() == v.len()
        };
        let imports = self.required_host_imports;
        let imports_ok = imports.len() <= 64
            && imports.iter().all(|i| {
                i.strip_prefix("extism:host/env/").is_some_and(|n| {
                    matches(n, 64, |b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'
                    })
                })
            })
            && imports.iter().collect::<BTreeSet<_>>().len() == imports.len();
        let desc_ok = self
            .description
            .is_none_or(|d| d.len() <= 500 && !d.chars().any(char::is_control));
        let license_ok = self.license.is_none_or(|l| is_text(l, 64));
        let allowlist = self.allowlist;
        let allowlist_ok = allowlist.len() <= 32
            && allowlist.iter().all(|h| is_host_pattern(h))
            && allowlist.iter().collect::<BTreeSet<_>>().len() == allowlist.len();
        let ok = is_plugin_id(self.id)
            && is_text(self.name, 100)
            && is_version(self.version)
            && is_semver(self.min_host_version, false)
            && is_wire_version(self.contract_version)
            && desc_ok
            && license_ok
            && list_ok(self.universes, UNIVERSES)
            && list_ok(self.capabilities, CAPABILITIES)
            && allowlist_ok
            && imports_ok;
        if !ok {
            return Err(MALFORMED(format!("bad plugin metadata {:?}", self.id)));
        }
        Ok(())
    }
}

/// Validates an index payload before signing (identity, exact artifact paths, sizes, duplicates).
pub fn validate_index(p: &IndexPayload) -> Result<(), VerifyError> {
    if p.doc_type != "index" || p.schema_version != 1 {
        return Err(MALFORMED("not a v1 index document"));
    }
    if !is_ident(&p.repository) || !is_ident(&p.channel) {
        return Err(MALFORMED("bad repository or channel"));
    }
    if p.revision == 0 || p.keys_version == 0 || !is_hex(&p.keys_digest, 64) {
        return Err(MALFORMED("bad revision or keys binding"));
    }
    let generated = parse_timestamp(&p.generated_at)?;
    let expires = parse_timestamp(&p.expires)?;
    if expires <= generated {
        return Err(MALFORMED("expires must be after generatedAt"));
    }
    if expires - generated > Duration::days(MAX_INDEX_VALIDITY_DAYS) {
        return Err(VALIDITY_TOO_LONG(format!(
            "index validity exceeds {MAX_INDEX_VALIDITY_DAYS} days"
        )));
    }
    if p.plugins.len() > MAX_PLUGINS || p.revoked.len() > 1024 {
        return Err(MALFORMED("too many entries"));
    }
    let mut ids = BTreeSet::new();
    for e in &p.plugins {
        ManifestMetadata {
            id: &e.id,
            name: &e.name,
            version: &e.version,
            description: None,
            license: None,
            contract_version: &e.contract_version,
            min_host_version: &e.min_host_version,
            universes: &e.universes,
            capabilities: &e.capabilities,
            allowlist: &e.allowlist,
            required_host_imports: &e.required_host_imports,
        }
        .validate()?;
        let ok = is_hex(&e.sha256, 64)
            && (1..=MAX_ARTIFACT_BYTES).contains(&e.size)
            // The artifact path is bound to the identity: no traversal, no other origin.
            && e.url == format!("dist/{}-{}.wasm", e.id, e.version);
        if !ok {
            return Err(MALFORMED(format!("bad plugin entry {:?}", e.id)));
        }
        if !ids.insert(e.id.as_str()) {
            return Err(MALFORMED(format!("duplicate plugin id {:?}", e.id)));
        }
    }
    for r in &p.revoked {
        let ok = is_plugin_id(&r.id)
            && !r.versions.is_empty()
            && r.versions.len() <= 64
            && r.versions.iter().all(|v| v == "*" || is_version(v))
            && is_text(&r.reason, 200);
        if !ok {
            return Err(MALFORMED("bad revocation entry"));
        }
        parse_timestamp(&r.revoked_at)?;
    }
    Ok(())
}

/// Contract wire version `1.<minor>` (CONTRACT.md §1).
fn is_wire_version(s: &str) -> bool {
    let canonical =
        |p: &str| matches(p, 9, |b| b.is_ascii_digit()) && (p == "0" || !p.starts_with('0'));
    s.split_once('.')
        .is_some_and(|(a, b)| a == "1" && canonical(b))
}

// ---------------------------------------------------------------------------------------------
// Signatures
// ---------------------------------------------------------------------------------------------

fn keys_with_role(p: &KeysPayload, role: Role) -> BTreeMap<String, VerifyingKey> {
    p.keys
        .iter()
        .filter(|k| k.role == role)
        .filter_map(|k| Some((k.key_id.clone(), admit_public_key(&k.public_key).ok()?)))
        .collect()
}

/// Number of distinct `candidates` keys with a valid strict signature over `msg`.
/// Malformed or invalid signature entries are ignored, never fatal.
fn count_valid(
    msg: &[u8],
    sigs: &[SignatureEntry],
    candidates: &BTreeMap<String, VerifyingKey>,
) -> usize {
    let mut valid = BTreeSet::new();
    for s in sigs {
        let Some(vk) = candidates.get(&s.key_id) else {
            continue;
        };
        if s.alg != "ed25519" {
            continue;
        }
        let Ok(raw) = decode_b64::<64>(&s.sig, "sig") else {
            continue;
        };
        if vk.verify_strict(msg, &Signature::from_bytes(&raw)).is_ok() {
            valid.insert(s.key_id.as_str());
        }
    }
    valid.len()
}

// ---------------------------------------------------------------------------------------------
// Trust state and verification
// ---------------------------------------------------------------------------------------------

/// How far in the future an index `generatedAt` may be relative to the device clock.
pub const MAX_FUTURE_SKEW_HOURS: i64 = 24;

/// One plugin authorized by the last verified index (enough to keep installs decided offline).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Authorized {
    pub id: String,
    pub version: String,
    pub sha256: String,
}

/// Persisted per trusted repository/channel by the host (app-private storage). It carries the
/// root checkpoint (step 1), the last index decision (step 2: revision, digest, expiry,
/// authorized plugins and revocations) and the clock floor. Artifact installs (step 3) are the
/// host's own records and never roll this state back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustState {
    pub repository: String,
    pub channel: String,
    /// Accepted root payload; its version and keys drive the next transition.
    pub root: KeysPayload,
    pub root_digest: String,
    /// Highest accepted index revision (0 = none yet).
    pub index_revision: u64,
    #[serde(
        default,
        deserialize_with = "non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub index_digest: Option<String>,
    /// Highest `generatedAt` accepted.
    #[serde(
        default,
        deserialize_with = "non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_generated_at: Option<String>,
    #[serde(
        default,
        deserialize_with = "non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub index_expires: Option<String>,
    /// Highest time observed, capped at `index_expires`: once an index is seen expired it stays
    /// expired, whatever the device clock later says. A newer valid index lifts it.
    #[serde(
        default,
        deserialize_with = "non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub clock_floor: Option<String>,
    #[serde(default)]
    pub authorized: Vec<Authorized>,
    #[serde(default)]
    pub revoked: Vec<Revocation>,
}

fn parse_root(bytes: &[u8]) -> Result<(SignedDocument<KeysPayload>, String), VerifyError> {
    let (doc, msg) = parse_signed::<KeysPayload>(bytes, KEYS_DOMAIN_PREFIX)?;
    validate_keys(&doc.signed)?;
    Ok((doc, sha256_hex(&msg)))
}

fn max_time(times: &[Option<&str>]) -> Result<Option<OffsetDateTime>, VerifyError> {
    let mut out: Option<OffsetDateTime> = None;
    for t in times.iter().flatten() {
        let t = parse_timestamp(t)?;
        out = Some(out.map_or(t, |o| o.max(t)));
    }
    Ok(out)
}

/// What the host must do with an installed plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallStatus {
    Allowed,
    /// Authenticated revocation: stop instances and remove, even if no download succeeds.
    Revoked {
        reason: String,
    },
    /// Not listed with this exact version and digest: disable.
    NotListed,
}

impl TrustState {
    /// Initial state from the out-of-band pinned root (compiled into the app). The anchor
    /// must be self-signed by one of its root keys.
    pub fn from_anchor(anchor: &[u8], channel: &str) -> Result<Self, VerifyError> {
        let (doc, digest) = parse_root(anchor)?;
        let msg = signing_message(KEYS_DOMAIN_PREFIX, &doc.signed)?;
        if count_valid(
            &msg,
            &doc.signatures,
            &keys_with_role(&doc.signed, Role::Root),
        ) < 1
        {
            return Err(THRESHOLD("anchor is not signed by its root key"));
        }
        if !is_ident(channel) {
            return Err(MALFORMED("bad channel"));
        }
        Ok(Self {
            repository: doc.signed.repository.clone(),
            channel: channel.to_string(),
            root: doc.signed,
            root_digest: digest,
            index_revision: 0,
            index_digest: None,
            last_generated_at: None,
            index_expires: None,
            clock_floor: None,
            authorized: vec![],
            revoked: vec![],
        })
    }

    /// Restores persisted state, checked against the compiled-in pin, repository and channel
    /// and its own invariants. Any failure is `corrupt_state`: the caller resets to
    /// [`TrustState::from_anchor`] and needs a fresh valid index (rollback protection then
    /// only holds within the 35-day index validity window).
    pub fn restore(saved: &[u8], anchor: &[u8], channel: &str) -> Result<Self, VerifyError> {
        let pin = Self::from_anchor(anchor, channel)?;
        let corrupt = |why: &str| CORRUPT_STATE(why.to_string());
        let s: TrustState = parse_strict_value(saved)
            .and_then(|v| serde_json::from_value(v).map_err(|e| MALFORMED(e.to_string())))
            .map_err(|_| corrupt("unreadable state"))?;
        if s.repository != pin.repository || s.channel != pin.channel {
            return Err(corrupt("state belongs to another repository or channel"));
        }
        validate_keys(&s.root).map_err(|_| corrupt("invalid root"))?;
        if payload_digest(KEYS_DOMAIN_PREFIX, &s.root)? != s.root_digest {
            return Err(corrupt("root digest does not match the root"));
        }
        if s.root.repository != pin.repository
            || s.root.version < pin.root.version
            || (s.root.version == pin.root.version && s.root_digest != pin.root_digest)
        {
            return Err(corrupt("root is not a descendant of the pin"));
        }
        let index_fields = [
            s.index_digest.is_some(),
            s.last_generated_at.is_some(),
            s.index_expires.is_some(),
        ];
        let consistent = if s.index_revision == 0 {
            index_fields.iter().all(|f| !f)
                && s.authorized.is_empty()
                && s.revoked.is_empty()
                && s.clock_floor.is_none()
        } else {
            index_fields.iter().all(|f| *f)
                && s.index_digest.as_deref().is_some_and(|d| is_hex(d, 64))
        };
        if !consistent {
            return Err(corrupt("inconsistent index checkpoint"));
        }
        max_time(&[
            s.last_generated_at.as_deref(),
            s.index_expires.as_deref(),
            s.clock_floor.as_deref(),
        ])
        .map_err(|_| corrupt("bad timestamp"))?;
        if s.clock_floor.as_deref() > s.index_expires.as_deref() && s.clock_floor.is_some() {
            return Err(corrupt("clock floor beyond index expiry"));
        }
        Ok(s)
    }

    /// Applies one root document: the current version again (identical digest only) or
    /// exactly the next one, signed by a current root key AND a root key of the new document.
    pub fn update_root(&self, bytes: &[u8]) -> Result<Self, VerifyError> {
        let (doc, digest) = parse_root(bytes)?;
        let new = &doc.signed;
        if new.repository != self.repository {
            return Err(WRONG_REPOSITORY("root document is for another repository"));
        }
        let current = self.root.version;
        if new.version < current {
            return Err(ROLLBACK(format!(
                "root v{} is older than trusted v{current}",
                new.version
            )));
        }
        if new.version == current {
            return if digest == self.root_digest {
                Ok(self.clone())
            } else {
                Err(DIGEST_MISMATCH(format!(
                    "different root content for v{current}"
                )))
            };
        }
        if new.version != current + 1 {
            return Err(VERSION_GAP(format!(
                "root v{} does not follow v{current}",
                new.version
            )));
        }
        // Revocation is permanent: a revoked key never comes back.
        for id in &self.root.revoked_key_ids {
            if !new.revoked_key_ids.contains(id) {
                return Err(REVOKED_KEY(format!("revocation of {id} was dropped")));
            }
        }
        let msg = signing_message(KEYS_DOMAIN_PREFIX, new)?;
        // Keys revoked by the current root are not listed in it, so they cannot sign.
        if count_valid(
            &msg,
            &doc.signatures,
            &keys_with_role(&self.root, Role::Root),
        ) < 1
        {
            return Err(THRESHOLD(
                "root transition lacks a signature from the current root",
            ));
        }
        if count_valid(&msg, &doc.signatures, &keys_with_role(new, Role::Root)) < 1 {
            return Err(THRESHOLD(
                "root transition lacks a signature from the new root",
            ));
        }
        Ok(Self {
            root: doc.signed,
            root_digest: digest,
            ..self.clone()
        })
    }

    /// Applies the published root documents in any order: versions older than the saved one
    /// are ignored, the saved version must have the saved digest, newer ones are applied
    /// sequentially (gaps fail). Persist the result as soon as it returns (step 1).
    pub fn advance_roots(&self, roots: &[&[u8]]) -> Result<Self, VerifyError> {
        let mut docs = Vec::new();
        for r in roots {
            let (doc, _) = parse_root(r)?;
            if doc.signed.version >= self.root.version {
                docs.push((doc.signed.version, *r));
            }
        }
        docs.sort_by_key(|(v, _)| *v);
        let mut s = self.clone();
        for (_, r) in docs {
            s = s.update_root(r)?;
        }
        Ok(s)
    }

    /// Records the device time (capped at the index expiry) so an observed expiry survives a
    /// clock rollback. Persist the result.
    pub fn observe(&self, now: OffsetDateTime) -> Result<Self, VerifyError> {
        let Some(expires) = self
            .index_expires
            .as_deref()
            .map(parse_timestamp)
            .transpose()?
        else {
            return Ok(self.clone());
        };
        let floor = max_time(&[self.clock_floor.as_deref()])?
            .map_or(now, |f| f.max(now))
            .min(expires);
        Ok(Self {
            clock_floor: Some(format_timestamp(floor)),
            ..self.clone()
        })
    }

    /// Whether the last verified index may still authorize new installs. An expired index never
    /// does; already-installed plugins keep following [`TrustState::install_status`].
    pub fn index_is_fresh(&self, now: OffsetDateTime) -> Result<bool, VerifyError> {
        let Some(expires) = self
            .index_expires
            .as_deref()
            .map(parse_timestamp)
            .transpose()?
        else {
            return Ok(false);
        };
        let effective = max_time(&[
            self.clock_floor.as_deref(),
            self.last_generated_at.as_deref(),
        ])?
        .map_or(now, |t| t.max(now));
        Ok(effective < expires && effective < parse_timestamp(&self.root.expires)?)
    }

    /// Decision for an installed plugin from the last verified index. Works offline and after a
    /// restart: an install stays enabled while it is listed with the same id, version and digest
    /// and no revocation matches. Removal from the index disables it.
    pub fn install_status(&self, id: &str, version: &str, sha256: &str) -> InstallStatus {
        if let Some(r) = self
            .revoked
            .iter()
            .find(|r| r.id == id && r.versions.iter().any(|v| v == "*" || v == version))
        {
            return InstallStatus::Revoked {
                reason: r.reason.clone(),
            };
        }
        if self
            .authorized
            .iter()
            .any(|a| a.id == id && a.version == version && a.sha256 == sha256)
        {
            InstallStatus::Allowed
        } else {
            InstallStatus::NotListed
        }
    }
}

/// An index that passed [`verify_index`]. Only the verifier can construct one, so artifact
/// checks cannot run against unverified metadata.
#[derive(Debug, Clone)]
pub struct VerifiedIndex {
    payload: IndexPayload,
    digest: String,
}

impl VerifiedIndex {
    pub fn payload(&self) -> &IndexPayload {
        &self.payload
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn plugin(&self, id: &str) -> Option<&PluginEntry> {
        self.payload.plugins.iter().find(|p| p.id == id)
    }

    /// Checks artifact bytes against the signed entry (revocation, exact size, SHA-256).
    pub fn verify_artifact(&self, id: &str, bytes: &[u8]) -> Result<&PluginEntry, VerifyError> {
        let entry = self
            .plugin(id)
            .ok_or_else(|| ARTIFACT_NOT_LISTED(format!("{id} is not in the index")))?;
        let revoked = self
            .payload
            .revoked
            .iter()
            .any(|r| r.id == id && r.versions.iter().any(|v| v == "*" || *v == entry.version));
        if revoked {
            return Err(PLUGIN_REVOKED(format!("{id}@{} is revoked", entry.version)));
        }
        if bytes.len() as u64 != entry.size || sha256_hex(bytes) != entry.sha256 {
            return Err(ARTIFACT_MISMATCH(format!(
                "{id}: size or sha256 differs from the index"
            )));
        }
        Ok(entry)
    }
}

/// Verifies `index.json` against the trusted root and freshness state. Returns the new state,
/// to persist immediately (step 2: it carries authorizations, delistings and revocations even
/// if every artifact download later fails), and the verified index.
pub fn verify_index(
    state: &TrustState,
    bytes: &[u8],
    now: OffsetDateTime,
) -> Result<(TrustState, VerifiedIndex), VerifyError> {
    let (doc, msg) = parse_signed::<IndexPayload>(bytes, INDEX_DOMAIN_PREFIX)?;
    validate_index(&doc.signed)?;
    let digest = sha256_hex(&msg);
    if count_valid(
        &msg,
        &doc.signatures,
        &keys_with_role(&state.root, Role::Catalog),
    ) < 1
    {
        return Err(THRESHOLD("index lacks a valid catalog-key signature"));
    }
    let p = &doc.signed;
    if p.repository != state.repository {
        return Err(WRONG_REPOSITORY("index is for another repository"));
    }
    if p.channel != state.channel {
        return Err(WRONG_CHANNEL("index is for another channel"));
    }
    if p.keys_version != state.root.version || p.keys_digest != state.root_digest {
        return Err(KEYS_BINDING("index is not bound to the current root"));
    }

    let generated = parse_timestamp(&p.generated_at)?;
    if generated > now + Duration::hours(MAX_FUTURE_SKEW_HOURS) {
        return Err(FUTURE_DATED(format!(
            "generatedAt is more than {MAX_FUTURE_SKEW_HOURS} h ahead of the device clock"
        )));
    }
    // Real time is at least the newest trusted time seen (including this index's generatedAt
    // and the clock floor), whatever the device clock says.
    let last_seen = max_time(&[state.last_generated_at.as_deref()])?;
    let effective_now = max_time(&[
        state.clock_floor.as_deref(),
        state.last_generated_at.as_deref(),
    ])?
    .map_or(now, |t| t.max(now))
    .max(generated);
    if effective_now >= parse_timestamp(&state.root.expires)? {
        return Err(EXPIRED("root document expired"));
    }
    if effective_now >= parse_timestamp(&p.expires)? {
        return Err(EXPIRED("index expired"));
    }
    if p.revision < state.index_revision || last_seen.is_some_and(|t| generated < t) {
        return Err(ROLLBACK(format!(
            "index revision {} is older than trusted {}",
            p.revision, state.index_revision
        )));
    }
    if p.revision == state.index_revision && state.index_digest.as_deref() != Some(digest.as_str())
    {
        return Err(DIGEST_MISMATCH(format!(
            "different index content for revision {}",
            p.revision
        )));
    }

    let new_state = TrustState {
        index_revision: p.revision,
        index_digest: Some(digest.clone()),
        last_generated_at: Some(p.generated_at.clone()),
        index_expires: Some(p.expires.clone()),
        clock_floor: state
            .clock_floor
            .clone()
            .filter(|f| f.as_str() <= p.expires.as_str()),
        authorized: p
            .plugins
            .iter()
            .map(|e| Authorized {
                id: e.id.clone(),
                version: e.version.clone(),
                sha256: e.sha256.clone(),
            })
            .collect(),
        revoked: p.revoked.clone(),
        ..state.clone()
    };
    Ok((
        new_state,
        VerifiedIndex {
            payload: doc.signed,
            digest,
        },
    ))
}

/// Convenience for a refresh: advance roots, then verify the index. Callers that persist in
/// steps (recommended) call [`TrustState::advance_roots`] and [`verify_index`] separately.
pub fn verify_catalog(
    state: &TrustState,
    roots: &[&[u8]],
    index: &[u8],
    now: OffsetDateTime,
) -> Result<(TrustState, VerifiedIndex), VerifyError> {
    verify_index(&state.advance_roots(roots)?, index, now)
}

// ---------------------------------------------------------------------------------------------
// Signing (release tooling)
// ---------------------------------------------------------------------------------------------

/// Serializes `payload` signed by every key in `signers` (pretty JSON, trailing newline).
pub fn sign_document<T: Serialize>(
    prefix: &[u8],
    payload: &T,
    signers: &[&SigningKey],
) -> Result<String, VerifyError> {
    let msg = signing_message(prefix, payload)?;
    let mut seen = BTreeSet::new();
    let signatures: Vec<SignatureEntry> = signers
        .iter()
        .filter(|sk| seen.insert(sk.verifying_key().to_bytes()))
        .map(|sk| SignatureEntry {
            key_id: key_id(&sk.verifying_key()),
            alg: "ed25519".into(),
            sig: B64.encode(sk.sign(&msg).to_bytes()),
        })
        .collect();
    let doc = SignedDocument {
        signed: payload,
        signatures,
    };
    serde_json::to_string_pretty(&doc)
        .map(|s| s + "\n")
        .map_err(|e| MALFORMED(e.to_string()))
}

/// Digest of a payload as referenced by `index.keysDigest`.
pub fn payload_digest<T: Serialize>(prefix: &[u8], payload: &T) -> Result<String, VerifyError> {
    Ok(sha256_hex(&signing_message(prefix, payload)?))
}

pub fn key_entry(sk: &SigningKey, role: Role, label: Option<&str>) -> KeyEntry {
    let vk = sk.verifying_key();
    KeyEntry {
        key_id: key_id(&vk),
        alg: "ed25519".into(),
        public_key: B64.encode(vk.to_bytes()),
        role,
        label: label.map(str::to_string),
    }
}

/// Private key file (stored outside the repository, mode 0600).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeyFile {
    pub key_id: String,
    pub alg: String,
    pub private_key: String,
    pub public_key: String,
}

impl KeyFile {
    #[cfg(any(test, feature = "signing"))]
    pub fn generate() -> (SigningKey, Self) {
        let sk = SigningKey::generate(&mut rand::rngs::OsRng);
        let kf = Self::from_signing_key(&sk);
        (sk, kf)
    }

    pub fn from_signing_key(sk: &SigningKey) -> Self {
        let vk = sk.verifying_key();
        Self {
            key_id: key_id(&vk),
            alg: "ed25519".into(),
            private_key: B64.encode(sk.to_bytes()),
            public_key: B64.encode(vk.to_bytes()),
        }
    }

    pub fn signing_key(&self) -> Result<SigningKey, VerifyError> {
        let sk = SigningKey::from_bytes(&decode_b64::<32>(&self.private_key, "privateKey")?);
        if key_id(&sk.verifying_key()) != self.key_id {
            return Err(MALFORMED("key file keyId does not match its private key"));
        }
        Ok(sk)
    }
}

#[cfg(test)]
mod tests;
