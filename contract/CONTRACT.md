# Vehicoule Plugin Contract v1 (wire `1.1`)

This document specifies the ABI, manifest format, method payloads, error model, and catalog metadata for Vehicoule Wasm plugins.

## 1. Versioning

- The **contract version** is independent of plugin versions (`manifest.version`).
- A manifest declares `contractVersion` as the wire version it implements, `major.minor` (e.g. `"1.0"` or `"1.1"`), and `minHostVersion`.
- **One negotiation rule.** The host sends `contractVersion = "1.<min(hostMinor, pluginMinor)>"` (the plugin's minor comes from its signed catalog entry). A plugin accepts the same major and any minor up to its own, and answers with the version it was asked for. Anything else (other major, higher minor, non-canonical text such as `1.00` or `1`) gets `unsupported_format` in a `"1.0"` envelope.
- **Within a major**, newer minors only add optional fields, capabilities, or methods. Consumers ignore unknown fields; emitters send only fields defined for the negotiated minor. The JSON Schemas therefore leave objects open (signed catalog documents stay closed: see §6).
- A major change (`2.0`) may break the wire format.

## 2. Wasm ABI & Execution Model

- **Target**: `wasm32-unknown-unknown`. **No WASI.**
- **Preflight before instantiation** (host-enforced): module size cap; no start section; only function imports from `extism:host/env`, each listed in the signed entry's `requiredHostImports` and matching the host signature exactly; a `vehicoule_invoke: () -> i32` export; at most one memory (not shared, initial pages under the cap) and one `funcref` table with bounded limits; no SIMD, threads, GC, exception-handling or tail-call instructions; bounded function, instruction, local, global, data and element counts. Parsing and instantiation run on bounded workers under a deadline.
- **Single exported method**: `vehicoule_invoke` takes a UTF-8 JSON `InvokeRequest` and returns a UTF-8 JSON `InvokeResponse`.
- **Error discipline**:
  - Domain and upstream errors return Extism code `0` with `{"contractVersion":"1.0","ok":false,"error":{...}}`. Plugins never emit `plugin_failure`.
  - The host owns these outcomes and builds their envelope itself (the guest call is aborted and the instance discarded):

    | Host outcome | Envelope |
    |---|---|
    | Connectivity failure (DNS, refused, reset, TLS) | `offline` |
    | Upstream did not answer within the per-request timeout | `transient`, `providerCode: "UPSTREAM_TIMEOUT"` |
    | Host policy refused a request (allowlist, address, header, redirect, size) | `plugin_failure` / `policy_denied` |
    | Call deadline | `plugin_failure` / `timeout` |
    | Trap, kernel budget exceeded, non-zero Extism code | `plugin_failure` / `trap` |
    | Output is not a valid envelope at the negotiated version | `plugin_failure` / `malformed_output` |
    | Signature or digest failure at install | `plugin_failure` / `bad_signature` |

- **Output validation**: the host validates the envelope and the understood method fields at the negotiated version before using a result; a guest error may not carry `plugin_failure` or a `subcode`. Guest log text is never forwarded.
- **State & concurrency**: one call at a time per instance; per-call Extism buffers reset between calls; in-instance state (e.g. YTM `visitorData`) and Extism `vars` persist for the instance lifetime. Plugins must not assume state survives recreation.
- **Network**: every request goes through the host's `http_request` (HTTP/1.1, one exchange per request, no automatic follow-ups). The host checks the raw URL syntax, canonicalizes the HTTPS authority, checks the signed allowlist (exact host or `*.domain.tld`; apex excluded; no bare `*`), resolves DNS itself and dials only public addresses, re-checks every redirect hop, strips non-safe headers on cross-origin hops, refuses cross-origin 307/308 body replay, allows only a fixed request-header set (plus `x-` custom headers), and caps request/response sizes and requests per call. Only `content-type`, `content-length`, `retry-after`, `date`, `etag` and `last-modified` response headers reach the guest.
- Stream URLs returned by `resolve` are syntax-checked by the schema only; the host and player enforce the same egress policy at runtime.

## 3. Capabilities & Universes

- **Universes**: `"music"`, `"video"`, `"books"`.
- **Capabilities**:
  - `"search"` — Free-text discovery search (`method: "search"`).
  - `"candidates"` — Return candidate items matching a catalog item (`method: "candidates"`). **The host owns matching and ranking (`PLAN.md §2`)**: plugins MUST return raw candidates with stable `providerId`, metadata, and `editionHints`, and MUST NEVER silently pick a single winner when multiple plausible matches exist.
  - `"resolve-stream"` — Resolve a stable `providerId` into playable stream URLs (`method: "resolve"`).
  - `"lyrics"` — Fetch plain and/or time-synced lyrics for a track (`method: "lyrics"`).
  - `"lyrics-search"` — Search for candidate tracks matching a lyric line (`method: "lyricsSearch"`).
  - `"catalog"` *(wire `1.1`+)* — Browse structured catalog views (`methods: "catalogHome"`, `"catalogAlbum"`, `"catalogArtist"`, `"catalogPlaylist"`). All remote catalog providers plug into the app through this capability with zero provider-specific host code.

Capability names without a method are not part of v1 (they will be added with their method in a later minor).

Every plugin MUST also implement `method: "manifest"`, returning its embedded `Manifest` JSON so the host can cross-check it against the signed catalog entry.

## 4. Envelope & Shared Error Model

### Request (`invoke-request.schema.json`)

```json
{
  "contractVersion": "1.0",
  "method": "candidates",
  "params": { ... }
}
```

### Response (`invoke-response.schema.json`)

Success:
```json
{
  "contractVersion": "1.0",
  "ok": true,
  "result": { ... }
}
```

Error:
```json
{
  "contractVersion": "1.0",
  "ok": false,
  "error": {
    "code": "rate_limited",
    "message": "Upstream rate limit exceeded",
    "retryAfterMs": 30000,
    "providerCode": "HTTP_429",
    "retryable": true
  }
}
```

### Shared Error Codes (`PLAN.md §2` / `VehicouleError`)

| `error.code` | Meaning | Typical triggers |
|---|---|---|
| `no_match` | No matching item/lyrics exists | LRCLIB `404 TrackNotFound`, unknown provider ID |
| `unavailable` | Content exists or was requested but cannot be served | Geo-block, age/login gate (`LOGIN_REQUIRED`), removed/private item, `UNPLAYABLE`, no direct playable streams |
| `offline` | Network unreachable or connection refused/DNS failure | Host transport connectivity failure |
| `rate_limited` | Upstream throttled the client | HTTP `429`; `retryAfterMs` from `Retry-After` (delta-seconds, or an HTTP-date measured against the response `Date`), capped at 3 600 000 ms |
| `transient` | Temporary upstream failure or changed upstream payload | HTTP `5xx`, upstream timeout (host), malformed upstream payload (`providerCode` such as `SEARCH_MALFORMED`; never reported as an empty result) |
| `unsupported_format` | Unsupported contract version, method, input, or stream codec | Unknown `method`, major contract mismatch, HTTP `400`, missing required input |
| `plugin_failure` | Host-owned (§2) | `subcode`: `trap`, `timeout`, `bad_signature`, `policy_denied`, `malformed_output`, `internal` |

Error `message`s are fixed plugin text: upstream error text, URLs and request data are not echoed. `providerCode` carries a vetted upstream code (e.g. `TrackNotFound`, `UNPLAYABLE`).

## 5. Methods

| Method | Required capability | Input schema | Result schema |
|---|---|---|---|
| `manifest` | *(always required)* | `{}` | `manifest.schema.json` |
| `search` | `search` | `search.schema.json#/$defs/input` | `search.schema.json#/$defs/output` |
| `candidates` | `candidates` | `candidates.schema.json#/$defs/input` | `candidates.schema.json#/$defs/output` |
| `resolve` | `resolve-stream` | `resolve.schema.json#/$defs/input` | `resolve.schema.json#/$defs/output` |
| `lyrics` | `lyrics` | `lyrics.schema.json#/$defs/input` | `lyrics.schema.json#/$defs/output` |
| `lyricsSearch` | `lyrics-search` | `lyrics-search.schema.json#/$defs/input` | `lyrics-search.schema.json#/$defs/output` |
| `warmUp` | *(optional)* | `warm-up.schema.json#/$defs/input` | `warm-up.schema.json#/$defs/output` |
| `catalogHome` *(1.1+)* | `catalog` | `catalog.schema.json#/$defs/homeInput` | `catalog.schema.json#/$defs/homeOutput` |
| `catalogAlbum` *(1.1+)* | `catalog` | `catalog.schema.json#/$defs/albumInput` | `catalog.schema.json#/$defs/albumOutput` |
| `catalogArtist` *(1.1+)* | `catalog` | `catalog.schema.json#/$defs/artistInput` | `catalog.schema.json#/$defs/artistOutput` |
| `catalogPlaylist` *(1.1+)* | `catalog` | `catalog.schema.json#/$defs/playlistInput` | `catalog.schema.json#/$defs/playlistOutput` |

### Key Data Shapes

- **`candidates` input**: `{ title, artists[], album?, durationMs?, isrc?, limit?, verificationOnly? }`
  - `verificationOnly` defaults to `false`. Supporting providers can return untrusted web results when `verificationOnly: true`. Candidates marked `requires_audio_verification` require host-side audio verification before automatic playback. Their title and artist are search metadata.
- **`candidates` output**: `{ candidates: TrackCandidate[] }` where each `TrackCandidate` has:
  - `providerId` (stable provider ID, e.g. YTM `videoId`),
  - `title`, `artists[]`, `album?`, `durationMs?`, `isrc?`, `artworkUrl?`,
  - `editionHints`: `{ live?, remix?, remaster?, acoustic?, instrumental?, radioEdit?, explicit?, clean?, musicVideo?, labels? }`.
  - Official music video candidates may carry the `official_clip` label with `editionHints.musicVideo: true`. Report the actual video duration. The host may use a verified clip as a playback fallback when the recording has no match.
- **`resolve` input**: `{ providerId, preferredClient? }` (`preferredClient` is diagnostic only)
- **`resolve` output**: `{ providerId, streams: Stream[], clientUsed? }` (`clientUsed` diagnostic only) where each `Stream` has:
  - `url` (HTTPS URL), `mime` (base MIME type, e.g. `"audio/webm"`), `codec?` (e.g. `"opus"`), `bitrate?` (bps), `expiresAt?` (Unix epoch ms), `contentLength?` (bytes), `itag?` (diagnostic only), `isProgressive?`. Streams carry no request headers in v1.
- **`lyrics` input**: `{ title, artists[], album?, durationMs?, isrc? }`
- **`lyrics` output**: `{ providerId, trackName, artistName, albumName?, durationMs?, instrumental, plainLyrics?, syncedLyrics?, hasWordSync? }`
- **`lyricsSearch` input**: `{ lyricQuery, limit? }`
- **`lyricsSearch` output**: `{ query, candidates: TrackCandidate[] }`
- **`search` input**: `{ query, universe?, kind?, limit?, locale? }` (a plugin rejects a universe/kind it does not cover with `unsupported_format` before any network call)
- **`search` output**: `{ query, items: SearchItem[] }`
- **`warmUp` input**: `{}` (optional lifecycle method; plugins that do not implement it return `unsupported_format`)
- **`warmUp` output**: `{ warmed, cached }` (pre-exercises codec paths and warms instance state off the critical path)
- **`catalogHome` input** *(1.1+)*: `{ universe?, locale?, continuation? }`
- **`catalogHome` output** *(1.1+)*: `{ shelves: CatalogShelf[], continuation? }` where each `CatalogShelf` has `{ id?, title, subtitle?, items: CatalogItemRef[] }`
- **`catalogAlbum` input** *(1.1+)*: `{ providerId, locale? }`
- **`catalogAlbum` output** *(1.1+)*: `{ providerId, title, artists[], artistIds?, year?, artworkUrl?, description?, tracks: CatalogTrack[] }`
- **`catalogArtist` input** *(1.1+)*: `{ providerId, locale? }`
- **`catalogArtist` output** *(1.1+)*: `{ providerId, name, artworkUrl?, description?, topTracks: CatalogTrack[], shelves: CatalogShelf[] }`
- **`catalogPlaylist` input** *(1.1+)*: `{ providerId, locale?, continuation? }`
- **`catalogPlaylist` output** *(1.1+)*: `{ providerId, title, author?, artworkUrl?, description?, trackCount?, tracks: CatalogTrack[], continuation? }`

## 6. Signed Catalog

Schemas: `catalog-keys.schema.json` (`keys.json`, the root document) and `catalog-index.schema.json` (`index.json`). Trust model, verification rules and the canonical JSON profile are specified in `../README.md` ("Signed catalog"); the golden vectors in `../catalog/test-vectors/vectors.json` are normative.

- Signatures are Ed25519 (`verify_strict`) over `domain_prefix || canonical_json(signed)` with prefixes `"vehicoule-catalog-keys-v1\n"` and `"vehicoule-catalog-index-v1\n"`.
- `keyId` = lowercase hex of the first 8 bytes of `SHA-256(raw 32-byte public key)`. A document digest is the lowercase hex SHA-256 of its signing message.
- Each plugin entry binds `{ id, name, version, contractVersion, minHostVersion, universes, capabilities, allowlist, requiredHostImports, sha256, size, url }`; `url` is exactly `dist/<id>-<version>.wasm`.
- `version` and `minHostVersion` are strict SemVer 2.0.0 in ASCII (`major.minor.patch`, optional pre-release; `minHostVersion` carries no build metadata), and a numeric pre-release identifier must not have a leading zero (§9). The `pattern` in the schemas is only an approximation of that rule; the catalog tool is authoritative.
