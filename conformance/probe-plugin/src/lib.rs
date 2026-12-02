use extism_pdk::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[link(wasm_import_module = "extism:host/env")]
extern "C" {
    fn alloc(n: u64) -> u64;
    fn error_set(offs: u64);
    fn error_get() -> u64;
    fn get_log_level() -> i32;
    fn log_trace(offs: u64);
    fn log_debug(offs: u64);
    fn log_info(offs: u64);
    fn log_warn(offs: u64);
    fn log_error(offs: u64);
}

#[derive(Deserialize)]
struct HttpProbeInput {
    url: String,
    #[serde(default = "one")]
    count: u32,
}

fn one() -> u32 {
    1
}

#[derive(Deserialize)]
struct MemoryHogInput {
    megabytes: usize,
}

#[derive(Deserialize)]
struct VarProbeInput {
    key: String,
    value: Option<String>,
}

#[derive(Serialize)]
struct VarProbeOutput {
    prev: Option<String>,
    curr: Option<String>,
}

#[derive(Deserialize)]
struct ConfigProbeInput {
    key: String,
}

#[derive(Serialize)]
struct ConfigProbeOutput {
    value: Option<String>,
}

#[derive(Deserialize)]
struct LogProbeInput {
    message: String,
    #[serde(default = "one")]
    count: u32,
}

#[derive(Deserialize)]
struct BigOutputInput {
    bytes: usize,
}

#[derive(Deserialize)]
struct AllocHogInput {
    count: usize,
    bytes: usize,
}

/// Conformance-only probe: issues `count` HTTP GETs so the harness can assert policy and quotas.
#[plugin_fn]
pub fn probe_http(Json(input): Json<HttpProbeInput>) -> FnResult<String> {
    let mut status = 0;
    for _ in 0..input.count {
        let req = HttpRequest::new(&input.url).with_method("GET");
        status = http::request::<()>(&req, None)?.status_code();
    }
    Ok(format!("{{\"status\":{status}}}"))
}

/// Conformance-only probe: performs an HTTP GET and returns status + exposed response headers.
#[plugin_fn]
pub fn probe_http_headers(Json(input): Json<HttpProbeInput>) -> FnResult<String> {
    let req = HttpRequest::new(&input.url).with_method("GET");
    let resp = http::request::<()>(&req, None)?;
    let headers: BTreeMap<&str, &str> = resp
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    Ok(serde_json::to_string(&serde_json::json!({
        "status": resp.status_code(),
        "headers": headers,
    }))?)
}

/// Conformance-only probe: echoes its input, used to check a replacement instance works.
#[plugin_fn]
pub fn probe_echo(input: String) -> FnResult<String> {
    Ok(input)
}

/// Conformance-only probe: exercises persistent `var_get` / `var_set` (including `var_set(k, 0)` delete).
#[plugin_fn]
pub fn probe_vars(Json(input): Json<VarProbeInput>) -> FnResult<Json<VarProbeOutput>> {
    let prev: Option<String> = var::get(&input.key)?;
    match input.value {
        Some(v) => var::set(&input.key, v)?,
        None => var::remove(&input.key)?,
    }
    let curr: Option<String> = var::get(&input.key)?;
    Ok(Json(VarProbeOutput { prev, curr }))
}

/// Conformance-only probe: exercises `config_get`, `error_set`, `error_get`, and `error_set(0)`.
#[plugin_fn]
pub fn probe_config_and_error(
    Json(input): Json<ConfigProbeInput>,
) -> FnResult<Json<ConfigProbeOutput>> {
    let val = config::get(&input.key)?;
    let msg = Memory::from_bytes("probe-err")?;
    // SAFETY: `msg.offset()` is a live Extism host block allocated above; `error_set(0)` clears it.
    unsafe {
        error_set(msg.offset());
        let got = error_get();
        assert!(got != 0);
        let mem = Memory::find(got).expect("error_get block");
        assert_eq!(mem.to_vec(), b"probe-err");
        error_set(0);
        assert_eq!(error_get(), 0);
    }
    Ok(Json(ConfigProbeOutput { value: val }))
}

/// Conformance-only probe: exercises `get_log_level` and `log_{trace,debug,info,warn,error}`.
#[plugin_fn]
pub fn probe_log(Json(input): Json<LogProbeInput>) -> FnResult<String> {
    // SAFETY: `get_log_level` is a stateless Extism host import taking no pointers.
    let level = unsafe { get_log_level() };
    let mem = Memory::from_bytes(input.message.as_bytes())?;
    for i in 0..input.count {
        // SAFETY: `mem.offset()` points to a valid Extism host memory block for this call.
        unsafe {
            match i % 5 {
                0 => log_trace(mem.offset()),
                1 => log_debug(mem.offset()),
                2 => log_info(mem.offset()),
                3 => log_warn(mem.offset()),
                _ => log_error(mem.offset()),
            }
        }
    }
    Ok(format!("{{\"level\":{level}}}"))
}

/// Conformance-only probe: emits an oversized output via `output_set` to verify `maxOutputBytes`.
#[plugin_fn]
pub fn probe_big_output(Json(input): Json<BigOutputInput>) -> FnResult<Vec<u8>> {
    Ok(vec![b'a'; input.bytes])
}

/// Conformance-only probe: allocates `count` host blocks of `bytes` to verify alloc quotas.
#[plugin_fn]
pub fn probe_alloc_hog(Json(input): Json<AllocHogInput>) -> FnResult<String> {
    for _ in 0..input.count {
        // SAFETY: `alloc` is an Extism host import that enforces allocation quotas in the host.
        unsafe {
            std::hint::black_box(alloc(input.bytes as u64));
        }
    }
    Ok(format!("{{\"count\":{}}}", input.count))
}

/// Conformance-only probe: spins forever so the harness can assert fuel/deadline interruption.
#[plugin_fn]
pub fn probe_busy_loop() -> FnResult<()> {
    let mut x: u64 = 0;
    loop {
        x = x.wrapping_add(1);
        std::hint::black_box(x);
    }
}

/// Conformance-only probe: grows linear memory past the host's memory cap to assert OOM trap.
#[plugin_fn]
pub fn probe_memory_hog(Json(input): Json<MemoryHogInput>) -> FnResult<String> {
    let bytes = input.megabytes.saturating_mul(1024 * 1024);
    let mut buf = Vec::<u8>::with_capacity(bytes);
    buf.resize(bytes, 0xAA);
    std::hint::black_box(&buf);
    Ok(format!("{{\"allocated\":{}}}", buf.len()))
}
