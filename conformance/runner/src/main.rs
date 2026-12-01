//! Pure-Rust offline conformance runner for Vehicoule Wasm plugins (replaces the v1 Java harness).
//!
//! Usage:
//!   cargo run -p vehicoule-conformance
//!   cargo run -p vehicoule-conformance -- --stage target/catalog-stage

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use vehicoule_contract::{
    CandidatesInput, CandidatesOutput, ErrorCode, InvokeResponse, LyricsInput, LyricsOutput,
    Manifest, ResolveInput, ResolveOutput, SearchInput, SearchOutput, default_limit,
};
use vehicoule_trust::{PluginEntry, TrustState, verify_catalog};
use wasmi::{Caller, Config, Engine, Linker, Module, Store};
use wasmparser::{ExternalKind, Parser, Payload, TypeRef, ValType, Validator, WasmFeatures};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StageManifest {
    plugins: Vec<PluginEntry>,
}

struct RecordedExchange {
    method: String,
    url: String,
    needles: Vec<String>,
    status: i32,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

struct RunnerState {
    input: Vec<u8>,
    output_offset: u64,
    output_len: u64,
    next_offset: u64,
    blocks: Vec<(u64, Vec<u8>)>,
    last_idx: usize,
    last_http_status: i32,
    last_http_headers: Vec<u8>,
    allow_network: bool,
    exchanges: Vec<RecordedExchange>,
}

impl RunnerState {
    fn new(exchanges: Vec<RecordedExchange>) -> Self {
        Self {
            input: Vec::new(),
            output_offset: 0,
            output_len: 0,
            next_offset: 1,
            blocks: Vec::with_capacity(32),
            last_idx: 0,
            last_http_status: 0,
            last_http_headers: b"{}".to_vec(),
            allow_network: false,
            exchanges,
        }
    }

    fn reset(&mut self, input: Vec<u8>, allow_network: bool) {
        self.input = input;
        self.output_offset = 0;
        self.output_len = 0;
        self.next_offset = 1;
        self.blocks.clear();
        self.last_idx = 0;
        self.last_http_status = 0;
        self.last_http_headers = b"{}".to_vec();
        self.allow_network = allow_network;
    }

    fn alloc(&mut self, len: usize) -> u64 {
        let base = self.next_offset;
        self.next_offset = base + (len as u64).max(1);
        self.last_idx = self.blocks.len();
        self.blocks.push((base, vec![0u8; len]));
        base
    }

    fn alloc_bytes(&mut self, bytes: Vec<u8>) -> u64 {
        let base = self.next_offset;
        self.next_offset = base + (bytes.len() as u64).max(1);
        self.last_idx = self.blocks.len();
        self.blocks.push((base, bytes));
        base
    }

    fn find_block(&mut self, addr: u64) -> Option<usize> {
        if let Some((base, buf)) = self.blocks.get(self.last_idx) {
            if addr >= *base && addr < *base + buf.len() as u64 {
                return Some(self.last_idx);
            }
        }
        let pos = self.blocks.partition_point(|(b, _)| *b <= addr);
        if pos == 0 {
            return None;
        }
        let idx = pos - 1;
        let (base, buf) = &self.blocks[idx];
        if addr >= *base && addr < *base + buf.len() as u64 {
            self.last_idx = idx;
            Some(idx)
        } else {
            None
        }
    }

    fn get_block(&mut self, off: u64) -> Option<&[u8]> {
        let idx = self.find_block(off)?;
        let (base, buf) = &self.blocks[idx];
        (*base == off).then_some(buf.as_slice())
    }

    fn free(&mut self, off: u64) {
        if let Ok(idx) = self.blocks.binary_search_by_key(&off, |(b, _)| *b) {
            self.blocks.remove(idx);
            self.last_idx = 0;
        }
    }

    fn handle_http(&mut self, req_off: u64, body_off: u64) -> Result<u64, wasmi::Error> {
        if !self.allow_network {
            return Err(wasmi::Error::new("network denied during conformance check"));
        }
        let req_bytes = self.get_block(req_off).unwrap_or(&[]).to_vec();
        let req_body = if body_off == 0 {
            String::new()
        } else {
            String::from_utf8_lossy(self.get_block(body_off).unwrap_or(&[])).into_owned()
        };
        let req: Value = serde_json::from_slice(&req_bytes).unwrap_or(Value::Null);
        let url = req["url"].as_str().unwrap_or("");
        let method = req["method"].as_str().unwrap_or("GET").to_ascii_uppercase();
        if let Some(ex) = self.exchanges.iter().find(|ex| {
            ex.method == method
                && ex.url == url
                && ex.needles.iter().all(|n| req_body.contains(n.as_str()))
        }) {
            self.last_http_status = ex.status;
            self.last_http_headers =
                serde_json::to_vec(&ex.headers).unwrap_or_else(|_| b"{}".to_vec());
            let body = ex.body.clone();
            Ok(self.alloc_bytes(body))
        } else {
            self.last_http_status = 404;
            self.last_http_headers = b"{}".to_vec();
            Ok(self.alloc_bytes(Vec::new()))
        }
    }
}

fn build_linker(engine: &Engine) -> Linker<RunnerState> {
    let mut linker = Linker::new(engine);
    let m = "extism:host/env";
    linker.func_wrap(m, "alloc", |mut c: Caller<'_, RunnerState>, len: u64| c.data_mut().alloc(len as usize)).unwrap();
    linker.func_wrap(m, "free", |mut c: Caller<'_, RunnerState>, off: u64| c.data_mut().free(off)).unwrap();
    linker.func_wrap(m, "length", |mut c: Caller<'_, RunnerState>, off: u64| c.data_mut().get_block(off).map(|b| b.len() as u64).unwrap_or(0)).unwrap();
    linker.func_wrap(m, "length_unsafe", |mut c: Caller<'_, RunnerState>, off: u64| c.data_mut().get_block(off).map(|b| b.len() as u64).unwrap_or(0)).unwrap();
    linker.func_wrap(m, "load_u8", |mut c: Caller<'_, RunnerState>, off: u64| -> u32 {
        let st = c.data_mut();
        st.find_block(off).map(|i| st.blocks[i].1[(off - st.blocks[i].0) as usize] as u32).unwrap_or(0)
    }).unwrap();
    linker.func_wrap(m, "load_u64", |mut c: Caller<'_, RunnerState>, off: u64| -> u64 {
        let st = c.data_mut();
        st.find_block(off).and_then(|i| {
            let rel = (off - st.blocks[i].0) as usize;
            st.blocks[i].1.get(rel..rel + 8).and_then(|s| s.try_into().ok()).map(u64::from_le_bytes)
        }).unwrap_or(0)
    }).unwrap();
    linker.func_wrap(m, "store_u8", |mut c: Caller<'_, RunnerState>, off: u64, val: u32| {
        let st = c.data_mut();
        if let Some(i) = st.find_block(off) {
            let base = st.blocks[i].0;
            st.blocks[i].1[(off - base) as usize] = val as u8;
        }
    }).unwrap();
    linker.func_wrap(m, "store_u64", |mut c: Caller<'_, RunnerState>, off: u64, val: u64| {
        let st = c.data_mut();
        if let Some(i) = st.find_block(off) {
            let rel = (off - st.blocks[i].0) as usize;
            if let Some(sl) = st.blocks[i].1.get_mut(rel..rel + 8) {
                sl.copy_from_slice(&val.to_le_bytes());
            }
        }
    }).unwrap();
    linker.func_wrap(m, "input_length", |c: Caller<'_, RunnerState>| c.data().input.len() as u64).unwrap();
    linker.func_wrap(m, "input_load_u8", |c: Caller<'_, RunnerState>, off: u64| c.data().input.get(off as usize).copied().unwrap_or(0) as u32).unwrap();
    linker.func_wrap(m, "input_load_u64", |c: Caller<'_, RunnerState>, off: u64| {
        let i = off as usize;
        c.data().input.get(i..i + 8).and_then(|s| s.try_into().ok()).map(u64::from_le_bytes).unwrap_or(0)
    }).unwrap();
    linker.func_wrap(m, "output_set", |mut c: Caller<'_, RunnerState>, off: u64, len: u64| {
        c.data_mut().output_offset = off;
        c.data_mut().output_len = len;
    }).unwrap();
    linker.func_wrap(m, "error_set", |_: Caller<'_, RunnerState>, _off: u64| {}).unwrap();
    linker.func_wrap(m, "http_request", |mut c: Caller<'_, RunnerState>, r: u64, b: u64| c.data_mut().handle_http(r, b)).unwrap();
    linker.func_wrap(m, "http_status_code", |c: Caller<'_, RunnerState>| c.data().last_http_status).unwrap();
    linker.func_wrap(m, "http_headers", |mut c: Caller<'_, RunnerState>| {
        let h = c.data().last_http_headers.clone();
        c.data_mut().alloc_bytes(h)
    }).unwrap();
    for log_fn in ["log_warn", "log_info", "log_debug", "log_error", "log_trace"] {
        linker.func_wrap(m, log_fn, |_: Caller<'_, RunnerState>, _: u64| {}).unwrap();
    }
    linker
}

fn preflight_wasm(bytes: &[u8], required_imports: &[String]) -> Result<(), String> {
    let features = WasmFeatures::FLOATS
        | WasmFeatures::MUTABLE_GLOBAL
        | WasmFeatures::SATURATING_FLOAT_TO_INT
        | WasmFeatures::SIGN_EXTENSION
        | WasmFeatures::MULTI_VALUE
        | WasmFeatures::BULK_MEMORY
        | WasmFeatures::REFERENCE_TYPES;
    let mut validator = Validator::new_with_features(features);
    let allowed: BTreeSet<&str> = required_imports.iter().map(String::as_str).collect();
    let mut types = Vec::new();
    let mut imp_funcs = Vec::new();
    let mut def_funcs = Vec::new();
    let mut has_invoke = false;

    for payload in Parser::new(0).parse_all(bytes) {
        let payload = payload.map_err(|e| format!("wasm parse: {e}"))?;
        validator.payload(&payload).map_err(|e| format!("wasm validate: {e}"))?;
        match payload {
            Payload::StartSection { .. } => return Err("start section forbidden".into()),
            Payload::TypeSection(r) => {
                for g in r {
                    for st in g.map_err(|e| e.to_string())?.into_types() {
                        if let wasmparser::CompositeInnerType::Func(f) = st.composite_type.inner {
                            types.push((f.params().to_vec(), f.results().to_vec()));
                        }
                    }
                }
            }
            Payload::ImportSection(r) => {
                for imp in r {
                    let imp = imp.map_err(|e| e.to_string())?;
                    let full = format!("{}/{}", imp.module, imp.name);
                    if imp.module != "extism:host/env" || !allowed.contains(full.as_str()) {
                        return Err(format!("disallowed import: {full}"));
                    }
                    match imp.ty {
                        TypeRef::Func(idx) => imp_funcs.push(idx),
                        _ => return Err(format!("non-function import: {full}")),
                    }
                }
            }
            Payload::FunctionSection(r) => {
                for idx in r {
                    def_funcs.push(idx.map_err(|e| e.to_string())?);
                }
            }
            Payload::ExportSection(r) => {
                for ex in r {
                    let ex = ex.map_err(|e| e.to_string())?;
                    if ex.name == "vehicoule_invoke" && ex.kind == ExternalKind::Func {
                        let i = ex.index as usize;
                        let ty_idx = if i < imp_funcs.len() {
                            imp_funcs[i]
                        } else {
                            def_funcs[i - imp_funcs.len()]
                        };
                        let (p, res) = &types[ty_idx as usize];
                        if p.is_empty() && res.as_slice() == [ValType::I32] {
                            has_invoke = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if !has_invoke {
        return Err("missing vehicoule_invoke: () -> i32".into());
    }
    Ok(())
}

fn load_fixtures(path: &Path) -> Vec<RecordedExchange> {
    let raw = std::fs::read_to_string(path).expect("read fixture");
    let v: Value = serde_json::from_str(&raw).expect("parse fixture");
    v["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ex| RecordedExchange {
            method: ex["method"].as_str().unwrap_or("GET").to_ascii_uppercase(),
            url: ex["url"].as_str().unwrap_or("").to_string(),
            needles: ex["bodyContains"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            status: ex["statusCode"].as_i64().unwrap_or(200) as i32,
            headers: ex["headers"]
                .as_object()
                .map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            body: ex["body"].as_str().unwrap_or("").as_bytes().to_vec(),
        })
        .collect()
}

fn https_url_matches_allowlist(url: &str, allowlist: &[String]) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return false;
    }
    let host = authority.trim_end_matches('.').to_ascii_lowercase();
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

fn invoke_json(
    store: &mut Store<RunnerState>,
    func: &wasmi::TypedFunc<(), i32>,
    req: &Value,
    allow_network: bool,
) -> InvokeResponse<Value> {
    store.set_fuel(250_000_000).unwrap();
    store
        .data_mut()
        .reset(serde_json::to_vec(req).unwrap(), allow_network);
    let rc = func.call(&mut *store, ()).expect("plugin trapped");
    assert_eq!(rc, 0, "plugin returned non-zero Extism code {rc}");
    let st = store.data_mut();
    let off = st.output_offset;
    let len = st.output_len as usize;
    let bytes = st.get_block(off).expect("missing output block");
    let env: InvokeResponse<Value> = serde_json::from_slice(&bytes[..len]).expect("invalid JSON envelope");
    if let Some(ref e) = env.error {
        assert_ne!(e.code, ErrorCode::PluginFailure, "guest emitted plugin_failure");
        assert!(e.subcode.is_none(), "guest emitted subcode");
    }
    env
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut stage_dir: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--stage" {
            stage_dir = args.next().map(PathBuf::from);
        }
    }

    let (entries, artifact_root): (Vec<PluginEntry>, PathBuf) = if let Some(dir) = stage_dir {
        let raw = std::fs::read_to_string(dir.join("stage.json"))?;
        let stage: StageManifest = serde_json::from_str(&raw)?;
        (stage.plugins, dir)
    } else {
        let cat = repo_root.join("catalog");
        let anchor = std::fs::read(cat.join("trust-anchor.json"))?;
        let keys = std::fs::read(cat.join("keys.json"))?;
        let index = std::fs::read(cat.join("index.json"))?;
        let state = TrustState::from_anchor(&anchor, "team")?;
        let now = time::macros::datetime!(2026-12-01 12:00:00 UTC);
        let (_, verified) = verify_catalog(&state, &[keys.as_slice()], &index, now)?;
        (verified.payload().plugins.clone(), cat)
    };

    let mut cfg = Config::default();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg);
    let linker = build_linker(&engine);
    let mut passed = 0usize;

    for entry in &entries {
        let wasm_path = artifact_root.join(&entry.url);
        let bytes = std::fs::read(&wasm_path)?;
        assert_eq!(bytes.len() as u64, entry.size, "{}: size mismatch", entry.id);
        assert_eq!(
            vehicoule_trust::sha256_hex(&bytes),
            entry.sha256,
            "{}: sha256 mismatch",
            entry.id
        );
        preflight_wasm(&bytes, &entry.required_host_imports)
            .map_err(|e| format!("{}: preflight failed: {e}", entry.id))?;
        passed += 1;

        let fixtures = match entry.id.as_str() {
            "org.vehicoule.lrclib" => load_fixtures(&repo_root.join("conformance/fixtures/lrclib/recorded.json")),
            "org.vehicoule.ytm" => load_fixtures(&repo_root.join("conformance/fixtures/ytm/recorded.json")),
            _ => Vec::new(),
        };

        let module = Module::new(&engine, &bytes)?;
        let mut store = Store::new(&engine, RunnerState::new(fixtures));
        store.set_fuel(250_000_000)?;
        let inst = linker.instantiate_and_start(&mut store, &module)?;
        let invoke = inst.get_typed_func::<(), i32>(&store, "vehicoule_invoke")?;

        // 1. Network-denied manifest bootstrap
        let m_env = invoke_json(
            &mut store,
            &invoke,
            &json!({"contractVersion": entry.contract_version, "method": "manifest", "params": {}}),
            false,
        );
        assert!(m_env.ok, "{}: manifest failed", entry.id);
        let m_result = m_env.result.unwrap();
        let manifest_allowlist: Vec<String> = m_result["httpAllowlist"]
            .as_array()
            .expect("manifest httpAllowlist array")
            .iter()
            .map(|v| v.as_str().expect("allowlist string").to_string())
            .collect();
        let manifest: Manifest = serde_json::from_value(m_result)?;
        assert_eq!(manifest.id, entry.id);
        assert_eq!(manifest.version, entry.version);
        assert_eq!(manifest.contract_version, entry.contract_version);
        assert_eq!(manifest_allowlist, entry.allowlist);
        passed += 1;

        // 2. Wire-version negotiation & unknown method
        for bad_ver in ["2.0", "1.00", "1"] {
            let env = invoke_json(
                &mut store,
                &invoke,
                &json!({"contractVersion": bad_ver, "method": "manifest", "params": {}}),
                false,
            );
            assert!(!env.ok && env.error.as_ref().unwrap().code == ErrorCode::UnsupportedFormat);
            assert_eq!(env.contract_version, "1.0");
            passed += 1;
        }
        let unk = invoke_json(
            &mut store,
            &invoke,
            &json!({"contractVersion": "1.0", "method": "noSuchMethod", "params": {}}),
            false,
        );
        assert!(!unk.ok && unk.error.as_ref().unwrap().code == ErrorCode::UnsupportedFormat);
        passed += 1;

        // 3. Plugin-specific recorded fixture checks
        if entry.id == "org.vehicoule.lrclib" {
            let env = invoke_json(
                &mut store,
                &invoke,
                &json!({
                    "contractVersion": "1.0",
                    "method": "lyrics",
                    "params": LyricsInput {
                        title: "Bohemian Rhapsody".into(),
                        artists: vec!["Queen".into()],
                        album: Some("A Night At The Opera".into()),
                        duration_ms: Some(354_000),
                        isrc: None,
                    }
                }),
                true,
            );
            assert!(env.ok, "lrclib bohemian rhapsody failed: {:?}", env.error);
            let out: LyricsOutput = serde_json::from_value(env.result.unwrap())?;
            assert!(out.synced_lyrics.is_some());
            passed += 1;

            let miss = invoke_json(
                &mut store,
                &invoke,
                &json!({
                    "contractVersion": "1.0",
                    "method": "lyrics",
                    "params": LyricsInput {
                        title: "Nonexistent Track 99999".into(),
                        artists: vec!["Nobody".into()],
                        album: None,
                        duration_ms: Some(120_000),
                        isrc: None,
                    }
                }),
                true,
            );
            assert!(!miss.ok && miss.error.as_ref().unwrap().code == ErrorCode::NoMatch);
            passed += 1;
        }

        if entry.id == "org.vehicoule.ytm" {
            let env = invoke_json(
                &mut store,
                &invoke,
                &json!({
                    "contractVersion": "1.0",
                    "method": "candidates",
                    "params": CandidatesInput {
                        title: "Bohemian Rhapsody".into(),
                        artists: vec!["Queen".into()],
                        album: None,
                        duration_ms: Some(355_000),
                        isrc: None,
                        verification_only: false,
                        limit: default_limit(),
                    }
                }),
                true,
            );
            assert!(env.ok, "ytm candidates failed: {:?}", env.error);
            let cands: CandidatesOutput = serde_json::from_value(env.result.unwrap())?;
            assert_eq!(cands.candidates[0].provider_id, "BSTsnWoslP4");
            for c in &cands.candidates {
                if let Some(ref art) = c.artwork_url {
                    assert!(
                        https_url_matches_allowlist(art, &entry.allowlist),
                        "{}: candidate artwork_url {art} not in allowlist {:?}",
                        entry.id,
                        entry.allowlist
                    );
                }
            }
            passed += 1;

            let res_env = invoke_json(
                &mut store,
                &invoke,
                &json!({
                    "contractVersion": "1.0",
                    "method": "resolve",
                    "params": ResolveInput {
                        provider_id: "BSTsnWoslP4".into(),
                        preferred_client: None,
                    }
                }),
                true,
            );
            assert!(res_env.ok, "ytm resolve failed: {:?}", res_env.error);
            let resolved: ResolveOutput = serde_json::from_value(res_env.result.unwrap())?;
            assert!(!resolved.streams.is_empty());
            for s in &resolved.streams {
                assert!(
                    https_url_matches_allowlist(&s.url, &entry.allowlist),
                    "{}: stream url {} not in allowlist {:?}",
                    entry.id,
                    s.url,
                    entry.allowlist
                );
            }
            passed += 1;

            let srch_env = invoke_json(
                &mut store,
                &invoke,
                &json!({
                    "contractVersion": "1.0",
                    "method": "search",
                    "params": SearchInput {
                        query: "Queen Bohemian Rhapsody".into(),
                        universe: Some("music".into()),
                        kind: Some("track".into()),
                        limit: 5,
                        locale: None,
                    }
                }),
                true,
            );
            assert!(srch_env.ok, "ytm search failed: {:?}", srch_env.error);
            let srch: SearchOutput = serde_json::from_value(srch_env.result.unwrap())?;
            assert!(!srch.items.is_empty());
            for item in &srch.items {
                if let Some(ref art) = item.artwork_url {
                    assert!(
                        https_url_matches_allowlist(art, &entry.allowlist),
                        "{}: search artwork_url {art} not in allowlist {:?}",
                        entry.id,
                        entry.allowlist
                    );
                }
            }
            passed += 1;
        }

        // 4. Contract 1.1 catalog pre-network validation & negotiation checks
        if entry.capabilities.iter().any(|c| c == "catalog") {
            let v10_env = invoke_json(
                &mut store,
                &invoke,
                &json!({"contractVersion": "1.0", "method": "manifest", "params": {}}),
                false,
            );
            assert!(v10_env.ok && v10_env.contract_version == "1.0");
            passed += 1;

            let v12_env = invoke_json(
                &mut store,
                &invoke,
                &json!({"contractVersion": "1.2", "method": "manifest", "params": {}}),
                false,
            );
            assert!(
                !v12_env.ok
                    && v12_env.error.as_ref().unwrap().code == ErrorCode::UnsupportedFormat
                    && v12_env.contract_version == "1.0"
            );
            passed += 1;

            let bad_catalog_requests = [
                json!({"contractVersion": entry.contract_version, "method": "catalogHome", "params": {"universe": "books"}}),
                json!({"contractVersion": entry.contract_version, "method": "catalogHome", "params": {"continuation": "bad token"}}),
                json!({"contractVersion": entry.contract_version, "method": "catalogAlbum", "params": {"providerId": ""}}),
                json!({"contractVersion": entry.contract_version, "method": "catalogArtist", "params": {"providerId": ""}}),
                json!({"contractVersion": entry.contract_version, "method": "catalogPlaylist", "params": {"providerId": ""}}),
            ];
            for req in bad_catalog_requests {
                let env = invoke_json(&mut store, &invoke, &req, false);
                assert!(
                    !env.ok && env.error.as_ref().unwrap().code == ErrorCode::UnsupportedFormat,
                    "{}: expected unsupported_format for {req}",
                    entry.id
                );
                assert_eq!(env.contract_version, entry.contract_version);
                passed += 1;
            }
        }
    }

    println!("vehicoule-conformance: {passed} checks passed across {} plugins", entries.len());
    Ok(())
}
