use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use time::{Duration, OffsetDateTime};
use vehicoule_trust::*;

fn usage() {
    eprintln!(
        "Usage: vehicoule-catalog <command> [options]

Keys (offline machine; private keys live outside the repository):
  keygen       --out <privkey-path>
  init-root    --root-key <priv> --catalog-key <priv> --repository <id> --catalog-dir <dir> [--expires-days 365]
  rotate-root  --root-key <current-root-priv> --catalog-dir <dir> --channel <id> [--new-root-key <priv>] [--new-catalog-key <priv>] [--expires-days 365]

Release (CI): `stage` needs no key; `sign-index` never runs cargo.
  stage        --workspace <vehicoule-plugins-dir> --out <stage-dir> [--skip-build]
  sign-index   --stage <stage-dir> --catalog-key <priv> --catalog-dir <dir> --channel <id> [--expires-days 30] [--revision <N>] [--revoke <id:ver[,ver]:reason>]

Check:
  verify       --anchor <trust-anchor.json> --catalog-dir <dir> [--channel team] [--state <state.json> [--write-state]] [--now <YYYY-MM-DDTHH:MM:SSZ>]"
    );
    #[cfg(feature = "vectors")]
    eprintln!("  gen-test-vectors --out <vectors.json>");
}

type R<T = ()> = Result<T, String>;

fn flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn required(args: &[String], name: &str) -> R<String> {
    flag(args, name).ok_or_else(|| format!("missing {name}"))
}

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn flags(args: &[String], name: &str) -> Vec<String> {
    args.windows(2)
        .filter(|w| w[0] == name)
        .map(|w| w[1].clone())
        .collect()
}

fn days(args: &[String], default: i64) -> R<i64> {
    let d = flag(args, "--expires-days").map_or(Ok(default), |s| {
        s.parse::<i64>()
            .map_err(|_| "bad --expires-days".to_string())
    })?;
    if d < 1 {
        return Err("--expires-days must be >= 1".to_string());
    }
    Ok(d)
}

fn e(err: impl std::fmt::Display) -> String {
    err.to_string()
}

/// The channel is never guessed: a catalog, an index and a root are all bound to the channel they
/// were published for, so the operator states it and it is validated before any key is read.
fn required_channel(args: &[String]) -> R<String> {
    let channel = required(args, "--channel")?;
    if !is_ident(&channel) {
        return Err(format!("bad --channel {channel:?}"));
    }
    Ok(channel)
}

// --- Private keys --------------------------------------------------------------------------

fn is_inside_repo(dir: &Path) -> bool {
    dir.ancestors().any(|d| {
        d.join(".git").exists()
            || d.join("PLAN.md").exists()
            || d.join("vehicoule-plugins").exists()
    })
}

/// Key directories must be real directories owned by the current user with mode 0700
/// (no group/other bits). Key generation and use are refused on other platforms.
#[cfg(unix)]
fn check_private_dir(dir: &Path) -> R {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if !m.is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
        return Err(format!(
            "{} must be a directory owned by you with mode 0700 (chmod 700 {0})",
            dir.display()
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_private_dir(_dir: &Path) -> R {
    Err("private key handling is only implemented on Unix".into())
}

/// Creates the key file exclusively with mode 0600 in a private (0700, owned) directory outside
/// any repository.
fn write_private_key(path: &Path, kf: &KeyFile) -> R {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(parent)
        .map_err(|err| format!("mkdir {}: {err}", parent.display()))?;
    let parent = parent.canonicalize().map_err(e)?;
    if is_inside_repo(&parent) {
        return Err(format!(
            "refusing to write a private key inside a repository: {}",
            parent.display()
        ));
    }
    check_private_dir(&parent)?;
    let target = parent.join(path.file_name().ok_or("bad --out")?);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts
        .open(&target)
        .map_err(|err| format!("create {}: {err}", target.display()))?;
    file.write_all(format!("{}\n", serde_json::to_string_pretty(kf).map_err(e)?).as_bytes())
        .map_err(e)?;
    file.sync_all().map_err(e)?;
    println!(
        "Generated Ed25519 key {} -> {} (mode 0600)",
        kf.key_id,
        target.display()
    );
    Ok(())
}

fn load_key(path: &str) -> R<ed25519_dalek::SigningKey> {
    let p = Path::new(path)
        .canonicalize()
        .map_err(|err| format!("{path}: {err}"))?;
    check_private_dir(p.parent().ok_or("bad key path")?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = fs::symlink_metadata(&p).map_err(e)?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        if !m.is_file() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 {
            return Err(format!(
                "{path} must be a regular file owned by you with mode 0600"
            ));
        }
    }
    let kf: KeyFile =
        serde_json::from_slice(&read_capped(&p, 4096)?).map_err(|err| format!("{path}: {err}"))?;
    kf.signing_key().map_err(e)
}

/// Serializes publication: one writer per catalog directory using OS advisory `flock`.
#[cfg(unix)]
struct PublishLock {
    _file: fs::File,
}

#[cfg(unix)]
impl PublishLock {
    fn acquire(catalog: &Path) -> R<Self> {
        use std::os::unix::io::AsRawFd;
        fs::create_dir_all(catalog).map_err(e)?;
        let p = catalog.join(".publish.lock");
        // The lock file is shared state: opening it must never empty it, so `truncate` is
        // explicitly disabled rather than left to the default.
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&p)
            .map_err(|err| format!("open {}: {err}", p.display()))?;
        // SAFETY: file.as_raw_fd() is valid for the lifetime of `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "{} is locked: another publication is running ({err})",
                p.display()
            ));
        }
        Ok(Self { _file: file })
    }
}

#[cfg(not(unix))]
struct PublishLock(PathBuf);

#[cfg(not(unix))]
impl PublishLock {
    fn acquire(catalog: &Path) -> R<Self> {
        fs::create_dir_all(catalog).map_err(e)?;
        let p = catalog.join(".publish.lock");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
            .map_err(|_| format!("{} exists: another publication is running", p.display()))?;
        Ok(Self(p))
    }
}

#[cfg(not(unix))]
impl Drop for PublishLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// --- Files ---------------------------------------------------------------------------------

/// Reads at most `max` bytes; larger files are rejected before buffering.
fn read_capped(path: &Path, max: u64) -> R<Vec<u8>> {
    let file = fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    if file.metadata().map_err(e)?.len() > max {
        return Err(format!("{} exceeds {max} bytes", path.display()));
    }
    let mut buf = Vec::new();
    file.take(max + 1).read_to_end(&mut buf).map_err(e)?;
    if buf.len() as u64 > max {
        return Err(format!("{} exceeds {max} bytes", path.display()));
    }
    Ok(buf)
}

/// Write to a unique exclusive sibling temp file, fsync, rename, and fsync parent dir.
fn write_atomic(path: &Path, bytes: &[u8]) -> R {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(e)?;
    if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("bad target path")?;
    let pid = std::process::id();
    let (tmp, mut f) = loop {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.tmp.{pid}.{seq}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("{}: {err}", candidate.display())),
        }
    };
    let write_res = f.write_all(bytes).and_then(|_| f.sync_all());
    drop(f);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", tmp.display()));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", path.display()));
    }
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// A regular file (not a symlink) or nothing.
fn regular_file(path: &Path) -> R<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(true),
        Ok(_) => Err(format!("{} is not a regular file", path.display())),
        Err(_) => Ok(false),
    }
}

fn root_chain_paths(catalog: &Path) -> R<Vec<(u64, PathBuf)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(catalog.join("root"))
        .map_err(|err| format!("{}/root: {err}", catalog.display()))?
    {
        let path = entry.map_err(e)?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if let Some(v) = name
            .strip_suffix(".keys.json")
            .and_then(|v| v.parse::<u64>().ok())
        {
            out.push((v, path));
        }
    }
    out.sort();
    Ok(out)
}

/// keys.json, strictly verified (self-signed by its root) and identical to root/<version>.keys.json.
/// The channel only qualifies the returned state; the keys document itself carries none.
fn current_root(catalog: &Path, channel: &str) -> R<(Vec<u8>, TrustState)> {
    let bytes = read_capped(&catalog.join("keys.json"), MAX_DOC_BYTES as u64)?;
    let state =
        TrustState::from_anchor(&bytes, channel).map_err(|err| format!("keys.json: {err}"))?;
    let versioned = read_capped(
        &catalog
            .join("root")
            .join(format!("{}.keys.json", state.root.version)),
        MAX_DOC_BYTES as u64,
    )?;
    state.update_root(&versioned).map_err(|err| {
        format!(
            "keys.json differs from root/{}.keys.json: {err}",
            state.root.version
        )
    })?;
    Ok((bytes, state))
}

/// Writes a root that was already verified (self-signed and, for v2+, as a transition).
fn publish_root(catalog: &Path, version: u64, text: &str) -> R {
    let versioned = catalog.join("root").join(format!("{version}.keys.json"));
    if fs::symlink_metadata(&versioned).is_ok() {
        return Err(format!(
            "{} already exists; root versions are immutable",
            versioned.display()
        ));
    }
    write_atomic(&versioned, text.as_bytes())?;
    write_atomic(&catalog.join("keys.json"), text.as_bytes())
}

// --- Commands ------------------------------------------------------------------------------

fn cmd_keygen(args: &[String]) -> R {
    let out = PathBuf::from(required(args, "--out")?);
    let (_sk, kf) = KeyFile::generate();
    write_private_key(&out, &kf)
}

fn cmd_init_root(args: &[String]) -> R {
    let root = load_key(&required(args, "--root-key")?)?;
    let catalog_key = load_key(&required(args, "--catalog-key")?)?;
    let catalog = PathBuf::from(required(args, "--catalog-dir")?);
    if root.verifying_key() == catalog_key.verifying_key() {
        return Err("root and catalog keys must differ".into());
    }
    let payload = KeysPayload {
        doc_type: "keys".into(),
        schema_version: 1,
        repository: required(args, "--repository")?,
        version: 1,
        expires: format_timestamp(OffsetDateTime::now_utc() + Duration::days(days(args, 365)?)),
        keys: vec![
            key_entry(&root, Role::Root, Some("root-1")),
            key_entry(&catalog_key, Role::Catalog, Some("catalog-1")),
        ],
        revoked_key_ids: vec![],
    };
    let text = sign_document(KEYS_DOMAIN_PREFIX, &payload, &[&root]).map_err(e)?;
    TrustState::from_anchor(text.as_bytes(), "team")
        .map_err(|err| format!("root self-check failed: {err}"))?;
    let _lock = PublishLock::acquire(&catalog)?;
    publish_root(&catalog, 1, &text)?;
    // The pinned trust anchor the app embeds at build time (never fetched with the catalog).
    write_atomic(&catalog.join("trust-anchor.json"), text.as_bytes())?;
    println!(
        "Wrote root v1, keys.json and trust-anchor.json in {}",
        catalog.display()
    );
    Ok(())
}

fn cmd_rotate_root(args: &[String]) -> R {
    let channel = required_channel(args)?;
    let current_root_key = load_key(&required(args, "--root-key")?)?;
    let catalog = PathBuf::from(required(args, "--catalog-dir")?);
    let new_root = flag(args, "--new-root-key")
        .map(|p| load_key(&p))
        .transpose()?;
    let new_catalog = flag(args, "--new-catalog-key")
        .map(|p| load_key(&p))
        .transpose()?;
    let _lock = PublishLock::acquire(&catalog)?;
    let (_, cur_state) = current_root(&catalog, &channel)?;
    let cur = cur_state.root.clone();
    let mut next = cur.clone();
    next.version += 1;
    next.expires = format_timestamp(OffsetDateTime::now_utc() + Duration::days(days(args, 365)?));
    // A replaced key is revoked: it can never sign again or be re-admitted.
    let mut replace = |role: Role, sk: &ed25519_dalek::SigningKey| {
        for k in next.keys.iter().filter(|k| k.role == role) {
            next.revoked_key_ids.push(k.key_id.clone());
        }
        next.keys.retain(|k| k.role != role);
        next.keys.push(key_entry(
            sk,
            role,
            Some(&format!("{role:?}-{}", next.version).to_lowercase()),
        ));
    };
    if let Some(sk) = &new_root {
        replace(Role::Root, sk);
    }
    if let Some(sk) = &new_catalog {
        replace(Role::Catalog, sk);
    }
    // Signed by the current root AND the new root (the same key when the root is unchanged).
    let signers: Vec<&ed25519_dalek::SigningKey> = [Some(&current_root_key), new_root.as_ref()]
        .into_iter()
        .flatten()
        .collect();
    let text = sign_document(KEYS_DOMAIN_PREFIX, &next, &signers).map_err(e)?;
    // Verify the transition from the current root before publishing anything.
    cur_state
        .update_root(text.as_bytes())
        .and_then(|_| TrustState::from_anchor(text.as_bytes(), &channel))
        .map_err(|err| format!("transition check failed, nothing published: {err}"))?;
    publish_root(&catalog, next.version, &text)?;
    println!("Published root v{} for channel {channel} (re-sign index.json next: it must reference the new root)", next.version);
    Ok(())
}

const STAGE_WASM_BUDGET_BYTES: u64 = 512 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PluginManifest {
    id: String,
    name: String,
    version: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    license: Option<String>,
    contract_version: String,
    min_host_version: String,
    universes: Vec<String>,
    capabilities: Vec<String>,
    http_allowlist: Vec<String>,
    required_host_imports: Vec<String>,
}

impl PluginManifest {
    /// The validated metadata, by name: the manifest and an index entry must be judged by the very
    /// same fields, and eleven positional arguments invited swapping two of them.
    fn metadata(&self) -> ManifestMetadata<'_> {
        ManifestMetadata {
            id: &self.id,
            name: &self.name,
            version: &self.version,
            description: self.description.as_deref(),
            license: self.license.as_deref(),
            contract_version: &self.contract_version,
            min_host_version: &self.min_host_version,
            universes: &self.universes,
            capabilities: &self.capabilities,
            allowlist: &self.http_allowlist,
            required_host_imports: &self.required_host_imports,
        }
    }
}

fn read_cargo_package(cargo_toml: &Path) -> R<(String, String)> {
    let raw = String::from_utf8(read_capped(cargo_toml, 64 * 1024)?).map_err(e)?;
    let package = toml_table(&raw, "[package]");
    let name = package
        .get("name")
        .filter(|v| !v.is_empty())
        .cloned()
        .ok_or_else(|| format!("{}: missing [package].name", cargo_toml.display()))?;
    // A workspace-managed crate inherits its version; it is only known from the workspace root.
    let version = if inherits_workspace_table(&package, "version") {
        let root = cargo_workspace_root(cargo_toml)?.ok_or_else(|| {
            format!(
                "{}: [package].version is inherited (version.workspace = true) but no workspace root was found above it",
                cargo_toml.display()
            )
        })?;
        let root_raw = String::from_utf8(read_capped(&root, 64 * 1024)?).map_err(e)?;
        toml_table(&root_raw, "[workspace.package]")
            .get("version")
            .filter(|v| !v.is_empty())
            .cloned()
            .ok_or_else(|| {
                format!(
                    "{}: [package].version is inherited but {} has no [workspace.package].version",
                    cargo_toml.display(),
                    root.display()
                )
            })?
    } else {
        package
            .get("version")
            .filter(|v| !v.is_empty())
            .cloned()
            .ok_or_else(|| format!("{}: missing [package].version", cargo_toml.display()))?
    };
    Ok((name, version))
}

/// The `key = value` pairs of one TOML table, line-based and comment-stripped: enough for a Cargo
/// manifest, which is all the stager reads, and never buffered beyond `read_capped`.
fn toml_table(raw: &str, table: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut inside = false;
    for line in raw.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            inside = line == table;
            continue;
        }
        if !inside {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            out.insert(
                key.trim().to_string(),
                value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string(),
            );
        }
    }
    out
}

/// True when `[package]` inherits `field` from `[workspace.package]`: `field.workspace = true` or
/// the inline table `field = { workspace = true }`.
fn inherits_workspace_table(package: &BTreeMap<String, String>, field: &str) -> bool {
    if package
        .get(&format!("{field}.workspace"))
        .is_some_and(|v| v == "true")
    {
        return true;
    }
    package.get(field).is_some_and(|v| {
        v.starts_with('{')
            && v.split(['{', '}'])
                .filter_map(|pair| pair.split_once('='))
                .any(|(k, v)| k.trim() == "workspace" && v.trim() == "true")
    })
}

/// The nearest ancestor manifest declaring `[workspace]` (Cargo's workspace-root rule), including
/// the manifest's own directory: a package can be its own single-crate workspace root.
fn cargo_workspace_root(cargo_toml: &Path) -> R<Option<PathBuf>> {
    let Some(dir) = cargo_toml.parent() else {
        return Ok(None);
    };
    for ancestor in dir.ancestors() {
        let candidate = ancestor.join("Cargo.toml");
        if !candidate.is_file() {
            continue;
        }
        let raw = String::from_utf8(read_capped(&candidate, 64 * 1024)?).map_err(e)?;
        if raw
            .lines()
            .any(|line| line.split('#').next().unwrap_or("").trim() == "[workspace]")
        {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stage {
    plugins: Vec<PluginEntry>,
}

fn cmd_stage(args: &[String]) -> R {
    let workspace = PathBuf::from(required(args, "--workspace")?);
    let out = PathBuf::from(required(args, "--out")?);
    let mut dirs: Vec<PathBuf> = fs::read_dir(workspace.join("plugins"))
        .map_err(e)?
        .filter_map(|d| d.ok().map(|d| d.path()))
        .filter(|p| p.join("manifest.json").exists() && p.join("Cargo.toml").exists())
        .collect();
    dirs.sort();
    let mut plugins = Vec::new();
    for dir in dirs {
        let m: PluginManifest =
            serde_json::from_slice(&read_capped(&dir.join("manifest.json"), 64 * 1024)?)
                .map_err(|err| format!("{}: {err}", dir.display()))?;
        let (pkg, cargo_version) = read_cargo_package(&dir.join("Cargo.toml"))?;
        if m.version != cargo_version {
            return Err(format!(
                "{}: manifest version ({}) differs from Cargo.toml version ({})",
                dir.display(),
                m.version,
                cargo_version
            ));
        }
        m.metadata()
            .validate()
            .map_err(|err| format!("{}: {err}", dir.display()))?;
        if !has(args, "--skip-build") {
            let ok = Command::new("cargo")
                .args([
                    "build",
                    "--locked",
                    "--release",
                    "--target",
                    "wasm32-unknown-unknown",
                    "-p",
                    &pkg,
                ])
                .current_dir(&workspace)
                .status()
                .map_err(e)?
                .success();
            if !ok {
                return Err(format!("cargo build failed for {pkg}"));
            }
        }
        let raw = workspace
            .join("target/wasm32-unknown-unknown/release")
            .join(format!("{}.wasm", pkg.replace('-', "_")));
        let file = format!("{}-{}.wasm", m.id, m.version);
        let dist_dir = out.join("dist");
        fs::create_dir_all(&dist_dir).map_err(e)?;
        let staged = dist_dir.join(&file);
        let tmp_opt = dist_dir.join(format!(".{file}.opt.{}.tmp", std::process::id()));
        let ok = Command::new("wasm-opt")
            .args([
                "-Oz",
                "--enable-bulk-memory",
                "--enable-nontrapping-float-to-int",
                "--enable-sign-ext",
                "--enable-mutable-globals",
            ])
            .arg(&raw)
            .arg("-o")
            .arg(&tmp_opt)
            .status()
            .map_err(e)?
            .success();
        if !ok {
            let _ = fs::remove_file(&tmp_opt);
            return Err(format!("wasm-opt failed for {}", raw.display()));
        }
        let bytes = match read_capped(&tmp_opt, MAX_ARTIFACT_BYTES) {
            Ok(b) => {
                let _ = fs::remove_file(&tmp_opt);
                b
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp_opt);
                return Err(err);
            }
        };
        if bytes.len() as u64 > STAGE_WASM_BUDGET_BYTES {
            return Err(format!(
                "{file} ({} bytes) exceeds .opt.wasm size budget of {STAGE_WASM_BUDGET_BYTES} bytes",
                bytes.len()
            ));
        }
        write_atomic(&staged, &bytes)?;
        println!("  staged {file} ({} bytes)", bytes.len());
        plugins.push(PluginEntry {
            url: format!("dist/{file}"),
            id: m.id,
            name: m.name,
            version: m.version,
            contract_version: m.contract_version,
            min_host_version: m.min_host_version,
            universes: m.universes,
            capabilities: m.capabilities,
            allowlist: m.http_allowlist,
            required_host_imports: m.required_host_imports,
            sha256: sha256_hex(&bytes),
            size: bytes.len() as u64,
        });
    }
    write_atomic(
        &out.join("stage.json"),
        serde_json::to_string_pretty(&Stage { plugins })
            .map_err(e)?
            .as_bytes(),
    )?;
    println!("Staged artifacts in {} (no key was read)", out.display());
    Ok(())
}

fn cmd_sign_index(args: &[String]) -> R {
    let channel = required_channel(args)?;
    let stage_dir = PathBuf::from(required(args, "--stage")?);
    let catalog = PathBuf::from(required(args, "--catalog-dir")?);
    let signer = load_key(&required(args, "--catalog-key")?)?;
    let _lock = PublishLock::acquire(&catalog)?;

    // 1. Validate the whole stage and the previous release state before any file effect.
    let stage: Stage = serde_json::from_slice(&read_capped(
        &stage_dir.join("stage.json"),
        MAX_DOC_BYTES as u64,
    )?)
    .map_err(|err| format!("stage.json: {err}"))?;
    let (keys_bytes, root_state) = current_root(&catalog, &channel)?;
    let index_path = catalog.join("index.json");
    let prev = if regular_file(&index_path)? {
        let doc = parse_index_document(&read_capped(&index_path, MAX_DOC_BYTES as u64)?).map_err(
            |err| format!("previous index.json is corrupt ({err}); refusing to publish over it"),
        )?;
        Some(doc.signed)
    } else {
        None
    };
    let prev_rev = prev.as_ref().map_or(0, |p| p.revision);
    let revision = match flag(args, "--revision") {
        Some(r) => r.parse::<u64>().map_err(|_| "bad --revision")?,
        None => prev_rev + 1,
    };
    if revision <= prev_rev {
        return Err(format!(
            "revision {revision} reuses or precedes published revision {prev_rev}"
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut revoked = prev.as_ref().map(|p| p.revoked.clone()).unwrap_or_default();
    for spec in flags(args, "--revoke") {
        let mut parts = spec.splitn(3, ':');
        let id = parts.next().unwrap_or("");
        let versions_raw = parts.next().unwrap_or("");
        let reason = parts.next().ok_or_else(|| {
            format!("bad --revoke {spec:?}: expected <id:version[,version...]:reason>")
        })?;
        let versions: Vec<String> = versions_raw
            .split(',')
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .collect();
        revoked.push(Revocation {
            id: id.to_string(),
            versions,
            reason: reason.to_string(),
            revoked_at: format_timestamp(now),
        });
    }
    let payload = IndexPayload {
        doc_type: "index".into(),
        schema_version: 1,
        repository: root_state.repository.clone(),
        channel: channel.clone(),
        revision,
        generated_at: format_timestamp(now),
        expires: format_timestamp(now + Duration::days(days(args, 30)?)),
        keys_version: root_state.root.version,
        keys_digest: root_state.root_digest.clone(),
        plugins: stage.plugins,
        revoked,
    };
    // Identity, exact dist/<id>-<version>.wasm paths, sizes, duplicates.
    validate_index(&payload).map_err(|err| format!("stage rejected: {err}"))?;
    if fs::symlink_metadata(catalog.join("dist")).is_ok_and(|m| !m.is_dir()) {
        return Err("catalog/dist is not a directory".into());
    }
    let mut writes = Vec::new();
    for entry in &payload.plugins {
        let file = format!("{}-{}.wasm", entry.id, entry.version);
        let staged = stage_dir.join("dist").join(&file);
        if !regular_file(&staged)? {
            return Err(format!("missing staged artifact {file}"));
        }
        // Re-hash the exact staged bytes; never trust the recorded digest alone.
        let bytes = read_capped(&staged, entry.size)?;
        if sha256_hex(&bytes) != entry.sha256 || bytes.len() as u64 != entry.size {
            return Err(format!("{file}: staged bytes differ from stage.json"));
        }
        // Published artifacts are immutable: same id+version means same bytes.
        if let Some(old) = prev.as_ref().and_then(|p| {
            p.plugins
                .iter()
                .find(|p| p.id == entry.id && p.version == entry.version)
        }) {
            if old.sha256 != entry.sha256 {
                return Err(format!(
                    "{}@{} was already published with other bytes; bump the version",
                    entry.id, entry.version
                ));
            }
        }
        let dest = catalog.join("dist").join(&file);
        if regular_file(&dest)? {
            if read_capped(&dest, MAX_ARTIFACT_BYTES)? != bytes {
                return Err(format!(
                    "dist/{file} exists with different bytes; bump the plugin version"
                ));
            }
        } else {
            writes.push((dest, bytes));
        }
    }
    let text = sign_document(INDEX_DOMAIN_PREFIX, &payload, &[&signer]).map_err(e)?;
    let state = TrustState::from_anchor(&keys_bytes, &channel).map_err(e)?;
    let (_, verified) = verify_index(&state, text.as_bytes(), now)
        .map_err(|err| format!("index self-check failed: {err}"))?;

    // 2. Effects, confined to catalog/dist/<id>-<version>.wasm, then index.json last.
    for (dest, bytes) in &writes {
        write_atomic(dest, bytes)?;
    }
    for p in &verified.payload().plugins {
        verified
            .verify_artifact(
                &p.id,
                &read_capped(
                    &catalog
                        .join("dist")
                        .join(format!("{}-{}.wasm", p.id, p.version)),
                    p.size,
                )?,
            )
            .map_err(e)?;
    }
    write_atomic(&index_path, text.as_bytes())?;
    println!(
        "Wrote {} (revision {revision}, root v{}, {} plugins)",
        index_path.display(),
        root_state.root.version,
        payload.plugins.len()
    );
    Ok(())
}

/// Persisted trust state for the reference CLI. Each step is written as soon as it is decided.
fn persist(path: Option<&PathBuf>, enabled: bool, state: &TrustState, step: &str) -> R {
    if let (Some(p), true) = (path, enabled) {
        write_atomic(
            p,
            serde_json::to_string_pretty(state).map_err(e)?.as_bytes(),
        )?;
        println!("  state saved after {step}");
    }
    Ok(())
}

fn cmd_verify(args: &[String]) -> R {
    let anchor = read_capped(
        Path::new(&required(args, "--anchor")?),
        MAX_DOC_BYTES as u64,
    )?;
    let catalog = PathBuf::from(required(args, "--catalog-dir")?);
    let channel = flag(args, "--channel").unwrap_or_else(|| "team".into());
    let now = match flag(args, "--now") {
        Some(s) => parse_timestamp(&s).map_err(e)?,
        None => OffsetDateTime::now_utc(),
    };
    let state_path = flag(args, "--state").map(PathBuf::from);
    let write = has(args, "--write-state");
    let pin = TrustState::from_anchor(&anchor, &channel).map_err(e)?;
    let state = match &state_path {
        Some(p) if regular_file(p)? => match read_capped(p, MAX_DOC_BYTES as u64)
            .map_err(|_| ())
            .and_then(|b| TrustState::restore(&b, &anchor, &channel).map_err(|_| ()))
        {
            Ok(s) => s,
            Err(()) => {
                eprintln!("WARNING: saved state is corrupt; reset to the pinned root. A fresh valid index is required, and rollback protection is limited to the index validity window until then.");
                pin.clone()
            }
        },
        _ => pin.clone(),
    };

    // Step 1: roots newer than the saved generation, sequentially (older ones are ignored).
    let mut roots = Vec::new();
    for (v, path) in root_chain_paths(&catalog)? {
        if v >= state.root.version {
            roots.push(read_capped(&path, MAX_DOC_BYTES as u64)?);
        }
    }
    roots.push(read_capped(
        &catalog.join("keys.json"),
        MAX_DOC_BYTES as u64,
    )?);
    let refs: Vec<&[u8]> = roots.iter().map(Vec::as_slice).collect();
    let state = state.advance_roots(&refs).map_err(e)?;
    persist(state_path.as_ref(), write, &state, "root advancement")?;

    // Step 2: index decision (authorizations, delistings, revocations), even if artifacts fail.
    let index = read_capped(&catalog.join("index.json"), MAX_DOC_BYTES as u64)?;
    let (state, verified) = verify_index(&state, &index, now).map_err(e)?;
    persist(state_path.as_ref(), write, &state, "index decision")?;
    for r in &verified.payload().revoked {
        println!("  REVOKED {} {:?}: {}", r.id, r.versions, r.reason);
    }

    // Step 3: artifacts, each capped by its signed size before reading. Failures never roll back.
    let mut failed = Vec::new();
    for p in &verified.payload().plugins {
        let path = catalog
            .join("dist")
            .join(format!("{}-{}.wasm", p.id, p.version));
        match read_capped(&path, p.size)
            .and_then(|b| verified.verify_artifact(&p.id, &b).map(|_| ()).map_err(e))
        {
            Ok(()) => println!(
                "  OK  {}@{} ({} bytes, sha256 {}…)",
                p.id,
                p.version,
                p.size,
                &p.sha256[..16]
            ),
            Err(err) => failed.push(format!("{}: {err}", p.id)),
        }
    }
    if !failed.is_empty() {
        return Err(format!(
            "artifact verification failed (index decisions kept): {}",
            failed.join("; ")
        ));
    }
    println!(
        "Catalog verification PASSED (repository {}, channel {}, root v{}, index revision {}, expires {}, new installs {})",
        state.repository,
        state.channel,
        state.root.version,
        state.index_revision,
        verified.payload().expires,
        if state.index_is_fresh(now).map_err(e)? { "allowed" } else { "blocked (expired)" }
    );
    Ok(())
}

#[cfg(feature = "vectors")]
fn cmd_gen_vectors(args: &[String]) -> R {
    let out = PathBuf::from(required(args, "--out")?);
    let text = serde_json::to_string_pretty(&vectors::generate()).map_err(e)? + "\n";
    let n = vectors::run(&serde_json::from_str(&text).map_err(e)?)?;
    write_atomic(&out, text.as_bytes())?;
    println!("Wrote {} ({n} checks)", out.display());
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        usage();
        return ExitCode::SUCCESS;
    };
    let rest = &args[1..];
    let res = match cmd.as_str() {
        "keygen" => cmd_keygen(rest),
        "init-root" => cmd_init_root(rest),
        "rotate-root" => cmd_rotate_root(rest),
        "stage" => cmd_stage(rest),
        "sign-index" => cmd_sign_index(rest),
        "verify" => cmd_verify(rest),
        #[cfg(feature = "vectors")]
        "gen-test-vectors" => cmd_gen_vectors(rest),
        #[cfg(not(feature = "vectors"))]
        "gen-test-vectors" => {
            Err("gen-test-vectors needs a build with the `vectors` feature".into())
        }
        "-h" | "--help" => {
            usage();
            Ok(())
        }
        other => Err(format!("unknown command: {other}")),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("ERROR: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            env::temp_dir().join(format!("vehicoule-cat-test-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn expires_days_must_be_at_least_one() {
        assert_eq!(days(&[], 30).unwrap(), 30);
        assert_eq!(days(&["--expires-days".into(), "1".into()], 30).unwrap(), 1);
        assert!(days(&["--expires-days".into(), "0".into()], 30).is_err());
        assert!(days(&["--expires-days".into(), "-5".into()], 30).is_err());
    }

    #[test]
    fn publish_lock_serializes_writers_and_releases_on_drop() {
        let dir = temp_dir("flock");
        let l1 = PublishLock::acquire(&dir).unwrap();
        assert!(PublishLock::acquire(&dir).is_err());
        drop(l1);
        let l2 = PublishLock::acquire(&dir).unwrap();
        drop(l2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_writes_without_leaving_temp_files() {
        let dir = temp_dir("atomic");
        let target = dir.join("out.json");
        write_atomic(&target, b"hello").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"hello");
        write_atomic(&target, b"world").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"world");
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["out.json"]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// A path that does not exist yet; `write_private_key` creates it with mode 0700.
    fn private_dir(label: &str) -> PathBuf {
        let dir =
            env::temp_dir().join(format!("vehicoule-cat-test-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn read_cargo_package_resolves_the_workspace_inherited_version() {
        let dir = temp_dir("cargo-workspace");
        let workspace = dir.join("vehicoule-plugins");
        let crate_dir = workspace.join("plugins/inherited");
        fs::create_dir_all(&crate_dir).unwrap();
        fs::write(
            workspace.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"plugins/inherited\"]\n\n[workspace.package]\nedition = \"2021\"\nversion = \"2.5.0\"\n",
        )
        .unwrap();
        fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"inherited-plugin\"\nversion.workspace = true\n\n[dependencies]\nname = \"ignored\"\n",
        )
        .unwrap();
        assert_eq!(
            read_cargo_package(&crate_dir.join("Cargo.toml")).unwrap(),
            ("inherited-plugin".to_string(), "2.5.0".to_string())
        );

        // The inline-table spelling of the same inheritance.
        fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"inherited-plugin\"\nversion = { workspace = true }\n",
        )
        .unwrap();
        assert_eq!(
            read_cargo_package(&crate_dir.join("Cargo.toml")).unwrap().1,
            "2.5.0"
        );

        // No workspace root above the manifest: the error says what is missing.
        let orphan = dir.join("orphan");
        fs::create_dir_all(&orphan).unwrap();
        fs::write(
            orphan.join("Cargo.toml"),
            "[package]\nname = \"orphan\"\nversion.workspace = true\n",
        )
        .unwrap();
        let err = read_cargo_package(&orphan.join("Cargo.toml")).unwrap_err();
        assert!(
            err.contains("version.workspace") && err.contains("orphan/Cargo.toml"),
            "{err}"
        );

        // A workspace root without `[workspace.package] version`: same, naming the root.
        fs::write(
            workspace.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"plugins/inherited\"]\n",
        )
        .unwrap();
        let err = read_cargo_package(&crate_dir.join("Cargo.toml")).unwrap_err();
        assert!(
            err.contains("[workspace.package].version")
                && err.contains("vehicoule-plugins/Cargo.toml"),
            "{err}"
        );

        // A single-crate workspace: the package is its own workspace root, as Cargo allows.
        let single = dir.join("single");
        fs::create_dir_all(&single).unwrap();
        fs::write(
            single.join("Cargo.toml"),
            "[package]\nname = \"single-plugin\"\nversion.workspace = true\n\n[workspace]\nmembers = [\".\"]\n\n[workspace.package]\nversion = \"0.9.1\"\n",
        )
        .unwrap();
        assert_eq!(
            read_cargo_package(&single.join("Cargo.toml")).unwrap(),
            ("single-plugin".to_string(), "0.9.1".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn root_fixture(label: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = private_dir(label);
        let catalog = dir.join("catalog");
        let root_key = dir.join("root.key");
        let catalog_key = dir.join("catalog.key");
        let root_sk = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let catalog_sk = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        write_private_key(&root_key, &KeyFile::from_signing_key(&root_sk)).unwrap();
        write_private_key(&catalog_key, &KeyFile::from_signing_key(&catalog_sk)).unwrap();
        cmd_init_root(&strs(&[
            "--root-key",
            root_key.to_str().unwrap(),
            "--catalog-key",
            catalog_key.to_str().unwrap(),
            "--repository",
            "repo",
            "--catalog-dir",
            catalog.to_str().unwrap(),
        ]))
        .unwrap();
        (dir, catalog, root_key)
    }

    /// A root rotation signs for one channel; it must be told which, never assume it.
    #[cfg(unix)]
    #[test]
    fn rotate_root_refuses_to_guess_the_channel() {
        let (dir, catalog, root_key) = root_fixture("rotate-channel");
        let rotate = |channel: Option<&str>| {
            let mut args = strs(&[
                "--root-key",
                root_key.to_str().unwrap(),
                "--catalog-dir",
                catalog.to_str().unwrap(),
            ]);
            if let Some(channel) = channel {
                args.extend(strs(&["--channel", channel]));
            }
            cmd_rotate_root(&args)
        };
        let published = || catalog.join("root/2.keys.json").exists();

        // No --channel: refused, and nothing is published.
        let err = rotate(None).unwrap_err();
        assert!(err.contains("--channel"), "unexpected error: {err}");
        assert!(!published(), "a refused rotation must write nothing");
        let keys = fs::read(catalog.join("keys.json")).unwrap();
        assert_eq!(
            TrustState::from_anchor(&keys, "team").unwrap().root.version,
            1
        );

        // A malformed channel is refused the same way, before any key is read.
        let err = rotate(Some("Team")).unwrap_err();
        assert!(err.contains("--channel"), "unexpected error: {err}");
        assert!(!published());

        // An explicit channel rotates, and the transition is verified for that channel.
        rotate(Some("beta")).unwrap();
        let rotated = fs::read(catalog.join("keys.json")).unwrap();
        assert_eq!(fs::read(catalog.join("root/2.keys.json")).unwrap(), rotated);
        let state = TrustState::from_anchor(&rotated, "beta").unwrap();
        assert_eq!(state.root.version, 2);
        // The chain keeps going from the rotated catalog.
        rotate(Some("beta")).unwrap();
        assert!(catalog.join("root/3.keys.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// An index is published bound to one channel; the signer must be told which, never assume it.
    #[cfg(unix)]
    #[test]
    fn sign_index_refuses_to_guess_the_channel() {
        let (dir, catalog, _root_key) = root_fixture("sign-channel");
        let catalog_key = dir.join("catalog.key");
        let stage = dir.join("stage");
        let wasm = b"\0asm\x01\0\0\0plugin".to_vec();
        fs::create_dir_all(stage.join("dist")).unwrap();
        fs::write(stage.join("dist/org.example.p-1.0.0.wasm"), &wasm).unwrap();
        let entry = PluginEntry {
            url: "dist/org.example.p-1.0.0.wasm".into(),
            id: "org.example.p".into(),
            name: "P".into(),
            version: "1.0.0".into(),
            contract_version: "1.0".into(),
            min_host_version: "0.1.0".into(),
            universes: vec!["music".into()],
            capabilities: vec!["lyrics".into()],
            allowlist: vec!["example.org".into()],
            required_host_imports: vec!["extism:host/env/alloc".into()],
            sha256: sha256_hex(&wasm),
            size: wasm.len() as u64,
        };
        let stage_json = serde_json::to_string_pretty(&Stage {
            plugins: vec![entry],
        })
        .unwrap();
        fs::write(stage.join("stage.json"), stage_json).unwrap();
        let sign = |channel: Option<&str>| {
            let mut args = strs(&[
                "--stage",
                stage.to_str().unwrap(),
                "--catalog-key",
                catalog_key.to_str().unwrap(),
                "--catalog-dir",
                catalog.to_str().unwrap(),
            ]);
            if let Some(channel) = channel {
                args.extend(strs(&["--channel", channel]));
            }
            cmd_sign_index(&args)
        };
        let published = || fs::read(catalog.join("index.json")).ok();

        // No --channel: refused, and no index is written (before: it was published bound to "team").
        let err = sign(None).unwrap_err();
        assert!(err.contains("--channel"), "unexpected error: {err}");
        assert!(
            published().is_none(),
            "a refused signature must write no index"
        );

        // The explicit channel is the one the index is bound to.
        sign(Some("beta")).unwrap();
        let index: serde_json::Value = serde_json::from_slice(&published().unwrap()).unwrap();
        assert_eq!(index["signed"]["channel"], "beta");
        assert_eq!(index["signed"]["repository"], "repo");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_cargo_package_parses_name_and_version_under_package_section() {
        let dir = temp_dir("cargo");
        let cargo = dir.join("Cargo.toml");
        fs::write(
            &cargo,
            "[package]\nname = \"custom-plugin-pkg\" # comment\nversion = \"1.2.3\"\n\n[dependencies]\nname = \"ignored\"\n",
        )
        .unwrap();
        assert_eq!(
            read_cargo_package(&cargo).unwrap(),
            ("custom-plugin-pkg".to_string(), "1.2.3".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
