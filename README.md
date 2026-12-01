# `vehicoule-plugins`

Official Wasm plugin repository, **Contract v1.1** specification & JSON Schemas, shared Rust crates (`vehicoule-contract`, `vehicoule-trust`), pure-Rust offline conformance runner, and Ed25519 signed-catalog tooling for [Vehicoule](https://github.com/Vehicoule/vehicoule-app).

## Repository Layout

| Path | Role |
|---|---|
| `contract/CONTRACT.md` | Contract v1 (`1.0` / `1.1`) ABI, wire-version negotiation, methods, errors, and host outcomes |
| `contract/schemas/` | JSON Schema 2020-12 definitions (open method payloads within major `1`; closed catalog documents) |
| `crates/vehicoule-contract/` | Shared Rust wire types, envelope helpers, version negotiation, `Retry-After`, bounded decoders |
| `crates/vehicoule-trust/` | TUF-lite Ed25519 (`verify_strict`) catalog verifier, canonical JSON profile v1, `TrustState` |
| `plugins/ytm/` | YouTube Music plugin (`org.vehicoule.ytm`, Contract `1.1`: catalog, search, candidates, resolve, lyricsSearch) |
| `plugins/lrclib/` | LRCLIB lyrics plugin (`org.vehicoule.lrclib`, Contract `1.0`: lyrics) |
| `conformance/runner/` | Pure-Rust offline conformance runner (`wasmi 2.0` + `wasmparser` + scrubbed recorded fixtures) |
| `conformance/probe-plugin/` | Test-only Wasm probe for kernel/budget checks (never published) |
| `catalog/` | Pinned trust anchor, root rotation chain (`root/`), signed `index.json`, immutable `dist/*.wasm`, golden vectors, and `vehicoule-catalog` CLI (`catalog/tool/`) |

## Quickstart

All commands run inside the Nix devShell from the sibling `vehicoule-app` checkout (or any Rust + `wasm32-unknown-unknown` + `binaryen` toolchain):

```bash
# Clippy + all workspace unit tests (contract, trust golden vectors, plugins, catalog CLI)
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Offline conformance against the checked-in signed catalog
cargo run -p vehicoule-conformance

# Stage fresh Wasm builds (wasm-opt -Oz) and run conformance on the staged bytes
cargo run -p vehicoule-catalog -- stage --workspace . --out target/catalog-stage --preserve-from catalog
cargo run -p vehicoule-conformance -- --stage target/catalog-stage
```

## Plugin Contract (`v1.1`)

See [`contract/CONTRACT.md`](contract/CONTRACT.md) for the full specification.

- **Single Wasm export**: `vehicoule_invoke: () -> i32` exchanging UTF-8 JSON envelopes (`InvokeRequest` / `InvokeResponse`), targeting `wasm32-unknown-unknown` with **no WASI**.
- **Version negotiation**: the host sends `contractVersion = "1.<min(hostMinor, pluginMinor)>"`; plugins accept any minor up to their own and echo the negotiated version.
- **Capabilities**:
  - `1.0`: `search`, `candidates`, `resolve-stream`, `lyrics`, `lyrics-search` (+ optional `warmUp`).
  - `1.1`: `catalog` (`catalogHome`, `catalogAlbum`, `catalogArtist`, `catalogPlaylist`).
- **Host-owned security & outcomes**: plugins never emit `plugin_failure` or `subcode`. Preflight (`wasmparser`), fuel/deadline enforcement (`wasmi`), network-denied `manifest` bootstrap, and HTTP/1.1 DNS-pinned egress are enforced exclusively by the host (`vehicoule-plugins-host` + `vehicoule-egress`).

## Signed Catalog & Trust Model

The catalog uses a two-role **TUF-lite** model implemented in `crates/vehicoule-trust`:

| Role | Signs | Key Location |
|---|---|---|
| **Root** | `keys.json` (active keys + permanent revocations) | Offline machine only |
| **Catalog** | `index.json` (authorized plugins, SHA-256, sizes, revocations) | Signing environment only (never the build host) |

Key guarantees:
- **Pinned root**: `catalog/trust-anchor.json` (root v1) is embedded in the app at build time; rotations (`root/<N>.keys.json`) are sequential and dual-signed by `vN` and `vN+1`.
- **Strict verification**: Ed25519 `verify_strict` over `domain_prefix || canonical_json(signed)` (profile v1: no duplicates, no `null`, safe integers only, UTF-8 key order). Validated by golden vectors (`catalog/test-vectors/vectors.json`) and an independent Node oracle (`independent.mjs`).
- **Crash-safe refresh**: persisted in 3 atomic steps — (1) advance roots, (2) verify & commit index/revocations (max 35-day validity, monotonic revision, rollback/future-date rejection), (3) verify & install artifacts against `VerifiedIndex`.

## Release Flow

Private keys live strictly outside any repository (`0700` dir, `0600` file, Unix only).

```bash
# 1. Offline (one-time): generate keys and initialize root v1 + trust anchor
cargo run -p vehicoule-catalog -- keygen --out "$HOME/.config/vehicoule/root-key"
cargo run -p vehicoule-catalog -- keygen --out "$HOME/.config/vehicoule/catalog-key"
cargo run -p vehicoule-catalog -- init-root \
  --root-key "$HOME/.config/vehicoule/root-key" \
  --catalog-key "$HOME/.config/vehicoule/catalog-key" \
  --repository vehicoule-plugins --catalog-dir catalog

# 2. Build (no secrets): preserve already-published immutable artifacts, compile bumped versions, and test exact staged bytes
cargo test --workspace
cargo run -p vehicoule-catalog -- stage --workspace . --out target/catalog-stage --preserve-from catalog
cargo run -p vehicoule-conformance -- --stage target/catalog-stage

# 3. Sign (catalog key only, no cargo build): sign index and publish dist/
cargo run -p vehicoule-catalog -- sign-index \
  --stage target/catalog-stage \
  --catalog-key "$HOME/.config/vehicoule/catalog-key" \
  --catalog-dir catalog --channel team --expires-days 30

# 4. Verify the published catalog from the pinned trust anchor
cargo run -p vehicoule-catalog -- verify \
  --anchor catalog/trust-anchor.json --catalog-dir catalog --channel team
```

To rotate root or catalog keys offline:

```bash
cargo run -p vehicoule-catalog -- rotate-root \
  --root-key <current-root> --catalog-dir catalog --channel team \
  [--new-root-key <new-root>] [--new-catalog-key <new-catalog>]
```

To regenerate golden vectors after an intentional schema/verifier change:

```bash
cargo run -q -p vehicoule-catalog --features vectors -- gen-test-vectors --out catalog/test-vectors/vectors.json
node catalog/test-vectors/independent.mjs
```
