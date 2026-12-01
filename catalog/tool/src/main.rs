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
  stage        --workspace <vehicoule-plugins-dir> --out <stage-dir> [--preserve-from <catalog-dir>] [--skip-build]
  sign-index   --stage <stage-dir> --catalog-key <priv> --catalog-dir <dir> --channel <id> [--expires-days 30] [--revision <N>] [--revoke <id:ver[,ver]:reason>]

Check:
  verify       --anchor <trust-anchor.json> --catalog-dir <dir> [--channel team] [--state <state.json> [--write-state]] [--now <YYYY-MM-DDTHH:MM:SSZ>]"
    );
    #[cfg(feature = "vectors")]
    eprintln!("  gen-test-vectors --out <vectors.json>");
}

type R<T = ()> = Result<T, String>;

fn flag(args: &[String], name: &str) -> R<Option<String>> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            let val = args
                .get(i + 1)
                .ok_or_else(|| format!("missing value for {name}"))?;
            return Ok(Some(val.clone()));
        }
        i += 1;
    }
    Ok(None)
}

fn required(args: &[String], name: &str) -> R<String> {
    flag(args, name)?.ok_or_else(|| format!("missing {name}"))
}

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn flags(args: &[String], name: &str) -> R<Vec<String>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            let val = args
                .get(i + 1)
                .ok_or_else(|| format!("missing value for {name}"))?;
            out.push(val.clone());
            i += 2;
        } else {
            i += 1;
        }
    }
    Ok(out)
}

fn days(args: &[String], default: i64) -> R<i64> {
    let d = flag(args, "--expires-days")?.map_or(Ok(default), |s| {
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
            || (d.join("contract/CONTRACT.md").exists() && d.join("plugins").exists())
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
    let raw_path = Path::new(path);
    // Reject symlinks and in-repo locations before following any path indirection.
    let raw_meta = fs::symlink_metadata(raw_path).map_err(|err| format!("{path}: {err}"))?;
    if raw_meta.file_type().is_symlink() || !raw_meta.is_file() {
        return Err(format!("{path} must be a regular file, not a symlink"));
    }
    let raw_parent = raw_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let abs_parent = if raw_parent.is_absolute() {
        raw_parent.to_path_buf()
    } else {
        env::current_dir().map_err(e)?.join(raw_parent)
    };
    if is_inside_repo(&abs_parent) {
        return Err(format!(
            "refusing to load a private key from inside a repository: {}",
            abs_parent.display()
        ));
    }
    let p = raw_path
        .canonicalize()
        .map_err(|err| format!("{path}: {err}"))?;
    let parent = p.parent().ok_or("bad key path")?;
    if is_inside_repo(parent) {
        return Err(format!(
            "refusing to load a private key from inside a repository: {}",
            parent.display()
        ));
    }
    check_private_dir(parent)?;
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW);
    let file = opts.open(&p).map_err(|err| format!("{path}: {err}"))?;
    let m = file.metadata().map_err(e)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        if !m.is_file() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 {
            return Err(format!(
                "{path} must be a regular file owned by you with mode 0600"
            ));
        }
    }
    let max = 4096u64;
    if m.len() > max {
        return Err(format!("{path} exceeds {max} bytes"));
    }
    let mut buf = Vec::new();
    file.take(max + 1).read_to_end(&mut buf).map_err(e)?;
    if buf.len() as u64 > max {
        return Err(format!("{path} exceeds {max} bytes"));
    }
    let kf: KeyFile = serde_json::from_slice(&buf).map_err(|err| format!("{path}: {err}"))?;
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

/// Serializes `--state` read/verify/persist across concurrent `verify --write-state` runs using
/// OS advisory `flock` (blocking exclusive lock on Unix).
#[cfg(unix)]
struct StateLock {
    _file: fs::File,
}

#[cfg(unix)]
impl StateLock {
    fn open_lock_file(state_path: &Path) -> R<(PathBuf, fs::File)> {
        use std::os::unix::fs::OpenOptionsExt;
        let parent = state_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = state_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("bad --state path")?;
        fs::create_dir_all(parent).map_err(e)?;
        let p = parent.join(format!(".{name}.lock"));
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&p)
            .map_err(|err| format!("open {}: {err}", p.display()))?;
        if !file.metadata().map_err(e)?.is_file() {
            return Err(format!("{} is not a regular file", p.display()));
        }
        Ok((p, file))
    }

    fn acquire(state_path: &Path) -> R<Self> {
        use std::os::unix::io::AsRawFd;
        let (p, file) = Self::open_lock_file(state_path)?;
        loop {
            // SAFETY: file.as_raw_fd() is valid for the lifetime of `file`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("lock {}: {err}", p.display()));
        }
    }

    #[cfg(test)]
    fn try_acquire(state_path: &Path) -> R<Self> {
        use std::os::unix::io::AsRawFd;
        let (p, file) = Self::open_lock_file(state_path)?;
        // SAFETY: file.as_raw_fd() is valid for the lifetime of `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("{} is locked ({err})", p.display()));
        }
        Ok(Self { _file: file })
    }
}

#[cfg(not(unix))]
struct StateLock(PathBuf);

#[cfg(not(unix))]
impl StateLock {
    fn acquire(state_path: &Path) -> R<Self> {
        let parent = state_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = state_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("bad --state path")?;
        fs::create_dir_all(parent).map_err(e)?;
        let p = parent.join(format!(".{name}.lock"));
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
            .map_err(|_| format!("{} exists: another verify is updating state", p.display()))?;
        Ok(Self(p))
    }
}

#[cfg(not(unix))]
impl Drop for StateLock {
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

/// A regular file (not a symlink) or `Ok(false)` only when missing (`NotFound`).
/// Other metadata errors (e.g. `EACCES`, `ENOTDIR`, `EIO`) are propagated instead of being
/// mistaken for an absent file.
fn regular_file(path: &Path) -> R<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(true),
        Ok(_) => Err(format!("{} is not a regular file", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("{}: {err}", path.display())),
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
/// Idempotent across a crash between writing `root/<version>.keys.json` and `keys.json`:
/// an existing versioned file with identical bytes allows `keys.json` to be completed, while
/// divergent bytes are refused.
fn publish_root(catalog: &Path, version: u64, text: &str) -> R {
    let versioned = catalog.join("root").join(format!("{version}.keys.json"));
    if regular_file(&versioned)? {
        let existing = read_capped(&versioned, MAX_DOC_BYTES as u64)?;
        if existing != text.as_bytes() {
            return Err(format!(
                "{} already exists with different bytes; root versions are immutable",
                versioned.display()
            ));
        }
    } else {
        write_atomic(&versioned, text.as_bytes())?;
    }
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
    let _lock = PublishLock::acquire(&catalog)?;
    let versioned = catalog.join("root/1.keys.json");
    let text = if regular_file(&versioned)? {
        let existing = read_capped(&versioned, MAX_DOC_BYTES as u64)?;
        let existing_state = TrustState::from_anchor(&existing, "team")
            .map_err(|err| format!("{} is invalid: {err}", versioned.display()))?;
        if existing_state.root.version != 1
            || existing_state.root.repository != payload.repository
            || existing_state.root.keys != payload.keys
            || !existing_state.root.revoked_key_ids.is_empty()
        {
            return Err(format!(
                "{} already exists with different root payload; root versions are immutable",
                versioned.display()
            ));
        }
        String::from_utf8(existing).map_err(e)?
    } else {
        let text = sign_document(KEYS_DOMAIN_PREFIX, &payload, &[&root]).map_err(e)?;
        TrustState::from_anchor(text.as_bytes(), "team")
            .map_err(|err| format!("root self-check failed: {err}"))?;
        text
    };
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
    let new_root = flag(args, "--new-root-key")?
        .map(|p| load_key(&p))
        .transpose()?;
    let new_catalog = flag(args, "--new-catalog-key")?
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
    let versioned = catalog
        .join("root")
        .join(format!("{}.keys.json", next.version));
    let text = if regular_file(&versioned)? {
        // Recover from a prior crash between writing `root/<v>.keys.json` and `keys.json`
        // even when retried at a later timestamp: verify the existing transition matches the
        // requested keys/revocations before completing `keys.json`.
        let existing = read_capped(&versioned, MAX_DOC_BYTES as u64)?;
        let existing_state = cur_state
            .update_root(&existing)
            .and_then(|_| TrustState::from_anchor(&existing, &channel))
            .map_err(|err| format!("{} failed transition check: {err}", versioned.display()))?;
        if existing_state.root.version != next.version
            || existing_state.root.repository != next.repository
            || existing_state.root.keys != next.keys
            || existing_state.root.revoked_key_ids != next.revoked_key_ids
        {
            return Err(format!(
                "{} already exists with different root payload; root versions are immutable",
                versioned.display()
            ));
        }
        String::from_utf8(existing).map_err(e)?
    } else {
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
        text
    };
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

fn manifest_matches_entry(m: &PluginManifest, prev: &PluginEntry) -> bool {
    m.id == prev.id
        && m.name == prev.name
        && m.version == prev.version
        && m.contract_version == prev.contract_version
        && m.min_host_version == prev.min_host_version
        && m.universes == prev.universes
        && m.capabilities == prev.capabilities
        && m.http_allowlist == prev.allowlist
        && m.required_host_imports == prev.required_host_imports
}

fn build_and_opt_wasm(
    workspace: &Path,
    pkg: &str,
    file: &str,
    dist_dir: &Path,
    skip_build: bool,
) -> R<Vec<u8>> {
    if !skip_build {
        let ok = Command::new("cargo")
            .args([
                "build",
                "--locked",
                "--release",
                "--target",
                "wasm32-unknown-unknown",
                "-p",
                pkg,
            ])
            .current_dir(workspace)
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
    fs::create_dir_all(dist_dir).map_err(e)?;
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
    match read_capped(&tmp_opt, MAX_ARTIFACT_BYTES) {
        Ok(b) => {
            let _ = fs::remove_file(&tmp_opt);
            Ok(b)
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_opt);
            Err(err)
        }
    }
}

fn cmd_stage(args: &[String]) -> R {
    cmd_stage_with(args, build_and_opt_wasm)
}

fn cmd_stage_with<F>(args: &[String], mut build_and_opt: F) -> R
where
    F: FnMut(&Path, &str, &str, &Path, bool) -> R<Vec<u8>>,
{
    let workspace = PathBuf::from(required(args, "--workspace")?);
    let out = PathBuf::from(required(args, "--out")?);
    let skip_build = has(args, "--skip-build");
    let preserve_from = flag(args, "--preserve-from")?.map(PathBuf::from);
    let preserved_index = match &preserve_from {
        Some(dir) => {
            let index_path = dir.join("index.json");
            if !regular_file(&index_path)? {
                return Err(format!("missing {}", index_path.display()));
            }
            let keys_path = dir.join("keys.json");
            if !regular_file(&keys_path)? {
                return Err(format!("missing {}", keys_path.display()));
            }
            let index_bytes = read_capped(&index_path, MAX_DOC_BYTES as u64)?;
            let doc = parse_index_document(&index_bytes)
                .map_err(|err| format!("{}: {err}", index_path.display()))?;
            let keys_bytes = read_capped(&keys_path, MAX_DOC_BYTES as u64)?;
            let state = TrustState::from_anchor(&keys_bytes, &doc.signed.channel)
                .map_err(|err| format!("{}: {err}", keys_path.display()))?;
            let gen_time = parse_timestamp(&doc.signed.generated_at).map_err(e)?;
            let (_, verified) = verify_index(&state, &index_bytes, gen_time)
                .map_err(|err| format!("{} signature check failed: {err}", index_path.display()))?;
            Some((dir.clone(), verified.payload().clone()))
        }
        None => None,
    };

    let mut dirs: Vec<PathBuf> = fs::read_dir(workspace.join("plugins"))
        .map_err(e)?
        .filter_map(|d| d.ok().map(|d| d.path()))
        .filter(|p| p.join("manifest.json").exists() && p.join("Cargo.toml").exists())
        .collect();
    dirs.sort();
    let dist_dir = out.join("dist");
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
        let file = format!("{}-{}.wasm", m.id, m.version);
        fs::create_dir_all(&dist_dir).map_err(e)?;
        let staged = dist_dir.join(&file);

        if let Some((preserve_dir, prev_index)) = &preserved_index {
            if let Some(prev) = prev_index
                .plugins
                .iter()
                .find(|p| p.id == m.id && p.version == m.version)
            {
                if !manifest_matches_entry(&m, prev) {
                    return Err(format!(
                        "{}@{}: manifest metadata differs from preserved catalog {}; bump the plugin version",
                        m.id,
                        m.version,
                        preserve_dir.display()
                    ));
                }
                let prev_wasm = preserve_dir.join("dist").join(&file);
                if !regular_file(&prev_wasm)? {
                    return Err(format!(
                        "preserved catalog {} lists {}@{} but {} is missing",
                        preserve_dir.display(),
                        m.id,
                        m.version,
                        prev_wasm.display()
                    ));
                }
                let bytes = read_capped(&prev_wasm, MAX_ARTIFACT_BYTES)?;
                if bytes.len() as u64 != prev.size || sha256_hex(&bytes) != prev.sha256 {
                    return Err(format!(
                        "preserved artifact {} does not match {}/index.json",
                        prev_wasm.display(),
                        preserve_dir.display()
                    ));
                }
                write_atomic(&staged, &bytes)?;
                println!(
                    "  preserved {file} ({} bytes from {})",
                    bytes.len(),
                    preserve_dir.display()
                );
                plugins.push(prev.clone());
                continue;
            }
        }

        let bytes = build_and_opt(&workspace, &pkg, &file, &dist_dir, skip_build)?;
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
    let revision = match flag(args, "--revision")? {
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
    for spec in flags(args, "--revoke")? {
        let mut parts = spec.splitn(3, ':');
        let id = parts.next().unwrap_or("");
        let versions_raw = parts.next().unwrap_or("");
        let reason = parts.next().ok_or_else(|| {
            format!("bad --revoke {spec:?}: expected <id:version[,version...]:reason>")
        })?;
        if versions_raw.is_empty() || versions_raw.split(',').any(|v| v.is_empty()) {
            return Err(format!(
                "bad --revoke {spec:?}: empty version in comma-separated list"
            ));
        }
        let versions: Vec<String> = versions_raw.split(',').map(str::to_string).collect();
        revoked.push(Revocation {
            id: id.to_string(),
            versions,
            reason: reason.to_string(),
            revoked_at: format_timestamp(now),
        });
    }
    // Omit any staged entry whose (id, version) is covered by an active or newly added revocation
    // so revoking a currently staged version succeeds cleanly instead of failing self-verification.
    let mut active_plugins = Vec::with_capacity(stage.plugins.len());
    for entry in stage.plugins {
        let is_revoked = revoked.iter().any(|r| {
            r.id == entry.id && r.versions.iter().any(|v| v == "*" || v == &entry.version)
        });
        if is_revoked {
            println!(
                "  omitting revoked staged plugin {}@{}",
                entry.id, entry.version
            );
        } else {
            active_plugins.push(entry);
        }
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
        plugins: active_plugins,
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
    cmd_verify_with_hook(args, || {})
}

fn cmd_verify_with_hook<F: FnOnce()>(args: &[String], on_after_lock: F) -> R {
    let anchor = read_capped(
        Path::new(&required(args, "--anchor")?),
        MAX_DOC_BYTES as u64,
    )?;
    let catalog = PathBuf::from(required(args, "--catalog-dir")?);
    let channel = flag(args, "--channel")?.unwrap_or_else(|| "team".into());
    let now = match flag(args, "--now")? {
        Some(s) => parse_timestamp(&s).map_err(e)?,
        None => OffsetDateTime::now_utc(),
    };
    let state_path = flag(args, "--state")?.map(PathBuf::from);
    let write = has(args, "--write-state");
    // Validate `--state` is not a directory/symlink before creating a sibling lock file.
    if let Some(p) = &state_path {
        let _ = regular_file(p)?;
    }
    // Serialize concurrent `verify --state <path> --write-state` read -> verify -> persist cycles
    // so an older catalog verification cannot race and roll back revision or revocations.
    let _state_lock = if write {
        state_path.as_deref().map(StateLock::acquire).transpose()?
    } else {
        None
    };
    on_after_lock();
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

    struct RaiiTempDir(PathBuf);

    impl RaiiTempDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "vehicoule-cat-raii-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for RaiiTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn sample_plugin_entry(id: &str, version: &str, wasm: &[u8]) -> PluginEntry {
        PluginEntry {
            url: format!("dist/{id}-{version}.wasm"),
            id: id.into(),
            name: format!("Plugin {id}"),
            version: version.into(),
            contract_version: "1.0".into(),
            min_host_version: "0.1.0".into(),
            universes: vec!["music".into()],
            capabilities: vec!["lyrics".into()],
            allowlist: vec!["example.org".into()],
            required_host_imports: vec!["extism:host/env/alloc".into()],
            sha256: sha256_hex(wasm),
            size: wasm.len() as u64,
        }
    }

    #[test]
    fn publish_root_recovers_idempotently_when_versioned_file_matches() {
        let tmp = RaiiTempDir::new("publish-root-recover");
        let catalog = tmp.path().join("catalog");
        let root_doc = "{\"signed\":{\"version\":2},\"signatures\":[]}\n";
        let versioned = catalog.join("root/2.keys.json");
        // Simulate a crash after root/2.keys.json was written but before keys.json was updated.
        write_atomic(&versioned, root_doc.as_bytes()).unwrap();
        write_atomic(&catalog.join("keys.json"), b"stale-v1").unwrap();

        publish_root(&catalog, 2, root_doc).unwrap();
        assert_eq!(fs::read(&versioned).unwrap(), root_doc.as_bytes());
        assert_eq!(
            fs::read(catalog.join("keys.json")).unwrap(),
            root_doc.as_bytes()
        );
    }

    #[test]
    fn publish_root_refuses_divergent_bytes_for_existing_version() {
        let tmp = RaiiTempDir::new("publish-root-diverge");
        let catalog = tmp.path().join("catalog");
        let original = "{\"signed\":{\"version\":2,\"tag\":\"a\"},\"signatures\":[]}\n";
        let divergent = "{\"signed\":{\"version\":2,\"tag\":\"b\"},\"signatures\":[]}\n";
        write_atomic(&catalog.join("root/2.keys.json"), original.as_bytes()).unwrap();
        write_atomic(&catalog.join("keys.json"), b"original-keys").unwrap();

        let err = publish_root(&catalog, 2, divergent).unwrap_err();
        assert!(err.contains("immutable"), "unexpected error: {err}");
        assert_eq!(
            fs::read(catalog.join("root/2.keys.json")).unwrap(),
            original.as_bytes()
        );
        assert_eq!(
            fs::read(catalog.join("keys.json")).unwrap(),
            b"original-keys"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rotate_root_recovers_after_crash_between_versioned_and_keys_json() {
        let tmp = RaiiTempDir::new("rotate-crash-recover");
        let key_dir = tmp.path().join("keys");
        let catalog = tmp.path().join("catalog");
        let root_key = key_dir.join("root.key");
        let catalog_key = key_dir.join("catalog.key");
        let new_catalog_key = key_dir.join("catalog2.key");
        let root_sk = ed25519_dalek::SigningKey::from_bytes(&[21; 32]);
        let cat_sk = ed25519_dalek::SigningKey::from_bytes(&[22; 32]);
        let cat2_sk = ed25519_dalek::SigningKey::from_bytes(&[23; 32]);
        write_private_key(&root_key, &KeyFile::from_signing_key(&root_sk)).unwrap();
        write_private_key(&catalog_key, &KeyFile::from_signing_key(&cat_sk)).unwrap();
        write_private_key(&new_catalog_key, &KeyFile::from_signing_key(&cat2_sk)).unwrap();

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

        // Simulate a crash after writing root/2.keys.json (with an earlier expiry) but before
        // keys.json was updated from v1.
        let v1_bytes = fs::read(catalog.join("keys.json")).unwrap();
        let (_, cur_state) = current_root(&catalog, "team").unwrap();
        let mut v2 = cur_state.root.clone();
        v2.version = 2;
        v2.expires = format_timestamp(OffsetDateTime::now_utc() + Duration::days(300));
        for k in v2.keys.iter().filter(|k| k.role == Role::Catalog) {
            v2.revoked_key_ids.push(k.key_id.clone());
        }
        v2.keys.retain(|k| k.role != Role::Catalog);
        v2.keys
            .push(key_entry(&cat2_sk, Role::Catalog, Some("catalog-2")));
        let v2_text = sign_document(KEYS_DOMAIN_PREFIX, &v2, &[&root_sk]).unwrap();
        write_atomic(&catalog.join("root/2.keys.json"), v2_text.as_bytes()).unwrap();
        assert_eq!(fs::read(catalog.join("keys.json")).unwrap(), v1_bytes);

        // Retrying `rotate-root` with the same target keys must complete `keys.json` using the
        // existing verified `root/2.keys.json` instead of failing on timestamp drift.
        cmd_rotate_root(&strs(&[
            "--root-key",
            root_key.to_str().unwrap(),
            "--new-catalog-key",
            new_catalog_key.to_str().unwrap(),
            "--catalog-dir",
            catalog.to_str().unwrap(),
            "--channel",
            "team",
        ]))
        .unwrap();

        assert_eq!(
            fs::read(catalog.join("keys.json")).unwrap(),
            v2_text.as_bytes()
        );
        assert_eq!(
            fs::read(catalog.join("root/2.keys.json")).unwrap(),
            v2_text.as_bytes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_key_refuses_private_key_inside_repository() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = RaiiTempDir::new("load-key-repo");
        // Mark the temp directory as a git repository root.
        fs::create_dir_all(tmp.path().join(".git")).unwrap();
        let secret_dir = tmp.path().join("secrets");
        fs::create_dir_all(&secret_dir).unwrap();
        fs::set_permissions(&secret_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let sk = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let kf = KeyFile::from_signing_key(&sk);
        let key_path = secret_dir.join("root.key");
        fs::write(&key_path, serde_json::to_string_pretty(&kf).unwrap()).unwrap();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();

        let err = load_key(key_path.to_str().unwrap()).unwrap_err();
        assert!(err.contains("repository"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn verify_state_lock_prevents_concurrent_rollback() {
        let tmp = RaiiTempDir::new("verify-state-lock");
        let key_dir = tmp.path().join("keys");
        let cat_rev1 = tmp.path().join("cat-rev1");
        let cat_rev2 = tmp.path().join("cat-rev2");
        let root_key = key_dir.join("root.key");
        let catalog_key = key_dir.join("catalog.key");
        let root_sk = ed25519_dalek::SigningKey::from_bytes(&[11; 32]);
        let catalog_sk = ed25519_dalek::SigningKey::from_bytes(&[12; 32]);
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
            cat_rev1.to_str().unwrap(),
        ]))
        .unwrap();

        // Publish rev 1 in cat_rev1.
        let stage = tmp.path().join("stage");
        let wasm = b"\0asm\x01\0\0\0plugin-v1".to_vec();
        fs::create_dir_all(stage.join("dist")).unwrap();
        fs::write(stage.join("dist/org.example.p-1.0.0.wasm"), &wasm).unwrap();
        let entry = sample_plugin_entry("org.example.p", "1.0.0", &wasm);
        fs::write(
            stage.join("stage.json"),
            serde_json::to_string_pretty(&Stage {
                plugins: vec![entry],
            })
            .unwrap(),
        )
        .unwrap();
        cmd_sign_index(&strs(&[
            "--stage",
            stage.to_str().unwrap(),
            "--catalog-key",
            catalog_key.to_str().unwrap(),
            "--catalog-dir",
            cat_rev1.to_str().unwrap(),
            "--channel",
            "team",
            "--revision",
            "1",
        ]))
        .unwrap();

        // Clone cat_rev1 -> cat_rev2 and advance cat_rev2 to rev 2.
        fs::create_dir_all(cat_rev2.join("root")).unwrap();
        fs::create_dir_all(cat_rev2.join("dist")).unwrap();
        for rel in [
            "trust-anchor.json",
            "keys.json",
            "root/1.keys.json",
            "index.json",
            "dist/org.example.p-1.0.0.wasm",
        ] {
            fs::copy(cat_rev1.join(rel), cat_rev2.join(rel)).unwrap();
        }
        cmd_sign_index(&strs(&[
            "--stage",
            stage.to_str().unwrap(),
            "--catalog-key",
            catalog_key.to_str().unwrap(),
            "--catalog-dir",
            cat_rev2.to_str().unwrap(),
            "--channel",
            "team",
            "--revision",
            "2",
        ]))
        .unwrap();

        let state_path = tmp.path().join("state/trust-state.json");
        let anchor_path = cat_rev1.join("trust-anchor.json");
        let timeout = std::time::Duration::from_secs(10);

        // Run two real `cmd_verify --state ... --write-state` calls concurrently:
        // Thread 1 (rev 2) pauses right after `cmd_verify` acquires `StateLock`; the main thread
        // asserts `StateLock::try_acquire` fails (proving `cmd_verify` itself holds the flock),
        // spawns Thread 2 (stale rev 1), then releases Thread 1. Thread 2 must wait for Thread 1
        // to persist rev 2 and then reject rev 1 as a rollback without overwriting state.
        let (t1_locked_tx, t1_locked_rx) = std::sync::mpsc::channel();
        let (t1_release_tx, t1_release_rx) = std::sync::mpsc::channel();
        let (t1_done_tx, t1_done_rx) = std::sync::mpsc::channel();

        let t1_anchor = anchor_path.clone();
        let t1_cat = cat_rev2.clone();
        let t1_state = state_path.clone();
        let h1 = std::thread::spawn(move || {
            let res = cmd_verify_with_hook(
                &strs(&[
                    "--anchor",
                    t1_anchor.to_str().unwrap(),
                    "--catalog-dir",
                    t1_cat.to_str().unwrap(),
                    "--channel",
                    "team",
                    "--state",
                    t1_state.to_str().unwrap(),
                    "--write-state",
                ]),
                || {
                    t1_locked_tx.send(()).unwrap();
                    t1_release_rx.recv_timeout(timeout).unwrap();
                },
            );
            t1_done_tx.send(res).unwrap();
        });

        t1_locked_rx.recv_timeout(timeout).unwrap();
        assert!(
            StateLock::try_acquire(&state_path).is_err(),
            "cmd_verify must hold StateLock across read -> verify -> persist"
        );

        let (t2_started_tx, t2_started_rx) = std::sync::mpsc::channel();
        let (t2_done_tx, t2_done_rx) = std::sync::mpsc::channel();
        let t2_anchor = anchor_path.clone();
        let t2_cat = cat_rev1.clone();
        let t2_state = state_path.clone();
        let h2 = std::thread::spawn(move || {
            t2_started_tx.send(()).unwrap();
            let res = cmd_verify(&strs(&[
                "--anchor",
                t2_anchor.to_str().unwrap(),
                "--catalog-dir",
                t2_cat.to_str().unwrap(),
                "--channel",
                "team",
                "--state",
                t2_state.to_str().unwrap(),
                "--write-state",
            ]));
            t2_done_tx.send(res).unwrap();
        });

        t2_started_rx.recv_timeout(timeout).unwrap();
        // Release Thread 1 so it finishes verifying and persisting rev 2, then drops StateLock.
        t1_release_tx.send(()).unwrap();

        let t1_res = t1_done_rx.recv_timeout(timeout).unwrap();
        let t2_res = t2_done_rx.recv_timeout(timeout).unwrap();
        h1.join().unwrap();
        h2.join().unwrap();

        t1_res.unwrap();
        let err = t2_res.unwrap_err();
        assert!(
            err.contains("older than trusted") || err.contains("rollback"),
            "expected rollback rejection, got: {err}"
        );
        let anchor_bytes = fs::read(&anchor_path).unwrap();
        let final_state =
            TrustState::restore(&fs::read(&state_path).unwrap(), &anchor_bytes, "team").unwrap();
        assert_eq!(
            final_state.index_revision, 2,
            "persisted state must remain at revision 2"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sign_index_revoke_omits_revoked_plugin_from_active_list_and_verifies() {
        let tmp = RaiiTempDir::new("sign-revoke");
        let key_dir = tmp.path().join("keys");
        let catalog = tmp.path().join("catalog");
        let root_key = key_dir.join("root.key");
        let catalog_key = key_dir.join("catalog.key");
        let root_sk = ed25519_dalek::SigningKey::from_bytes(&[13; 32]);
        let catalog_sk = ed25519_dalek::SigningKey::from_bytes(&[14; 32]);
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

        let stage = tmp.path().join("stage");
        let wasm_a = b"\0asm\x01\0\0\0plugin-a".to_vec();
        let wasm_b = b"\0asm\x01\0\0\0plugin-b".to_vec();
        fs::create_dir_all(stage.join("dist")).unwrap();
        fs::write(stage.join("dist/org.example.a-1.0.0.wasm"), &wasm_a).unwrap();
        fs::write(stage.join("dist/org.example.b-1.0.0.wasm"), &wasm_b).unwrap();
        fs::write(
            stage.join("stage.json"),
            serde_json::to_string_pretty(&Stage {
                plugins: vec![
                    sample_plugin_entry("org.example.a", "1.0.0", &wasm_a),
                    sample_plugin_entry("org.example.b", "1.0.0", &wasm_b),
                ],
            })
            .unwrap(),
        )
        .unwrap();

        // Revision 1 publishes both plugins.
        cmd_sign_index(&strs(&[
            "--stage",
            stage.to_str().unwrap(),
            "--catalog-key",
            catalog_key.to_str().unwrap(),
            "--catalog-dir",
            catalog.to_str().unwrap(),
            "--channel",
            "team",
        ]))
        .unwrap();

        // Revision 2 revokes org.example.b@1.0.0 while stage.json still lists both plugins.
        cmd_sign_index(&strs(&[
            "--stage",
            stage.to_str().unwrap(),
            "--catalog-key",
            catalog_key.to_str().unwrap(),
            "--catalog-dir",
            catalog.to_str().unwrap(),
            "--channel",
            "team",
            "--revoke",
            "org.example.b:1.0.0:security-issue",
        ]))
        .unwrap();

        let state_path = tmp.path().join("state.json");
        cmd_verify(&strs(&[
            "--anchor",
            catalog.join("trust-anchor.json").to_str().unwrap(),
            "--catalog-dir",
            catalog.to_str().unwrap(),
            "--channel",
            "team",
            "--state",
            state_path.to_str().unwrap(),
            "--write-state",
        ]))
        .unwrap();

        let index = parse_index_document(&fs::read(catalog.join("index.json")).unwrap()).unwrap();
        assert_eq!(index.signed.revision, 2);
        assert_eq!(index.signed.plugins.len(), 1);
        assert_eq!(index.signed.plugins[0].id, "org.example.a");
        assert_eq!(index.signed.revoked.len(), 1);
        assert_eq!(index.signed.revoked[0].id, "org.example.b");
        assert_eq!(index.signed.revoked[0].versions, vec!["1.0.0"]);

        let anchor = fs::read(catalog.join("trust-anchor.json")).unwrap();
        let state = TrustState::restore(&fs::read(&state_path).unwrap(), &anchor, "team").unwrap();
        assert_eq!(
            state.install_status("org.example.b", "1.0.0", &sha256_hex(&wasm_b)),
            InstallStatus::Revoked {
                reason: "security-issue".into()
            }
        );
        assert_eq!(
            state.install_status("org.example.a", "1.0.0", &sha256_hex(&wasm_a)),
            InstallStatus::Allowed
        );

        // Wildcard revocation omits org.example.a as well.
        cmd_sign_index(&strs(&[
            "--stage",
            stage.to_str().unwrap(),
            "--catalog-key",
            catalog_key.to_str().unwrap(),
            "--catalog-dir",
            catalog.to_str().unwrap(),
            "--channel",
            "team",
            "--revoke",
            "org.example.a:*:sunset",
        ]))
        .unwrap();
        let index3 = parse_index_document(&fs::read(catalog.join("index.json")).unwrap()).unwrap();
        assert_eq!(index3.signed.revision, 3);
        assert!(index3.signed.plugins.is_empty());
        assert_eq!(index3.signed.revoked.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn stage_preserve_from_keeps_published_bytes_and_builds_bumped_versions() {
        let tmp = RaiiTempDir::new("stage-preserve-from");
        let key_dir = tmp.path().join("keys");
        let catalog = tmp.path().join("catalog");
        let root_key = key_dir.join("root.key");
        let catalog_key = key_dir.join("catalog.key");
        let root_sk = ed25519_dalek::SigningKey::from_bytes(&[15; 32]);
        let catalog_sk = ed25519_dalek::SigningKey::from_bytes(&[16; 32]);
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

        // Publish an existing catalog with org.example.keep@1.0.0 and org.example.bump@1.0.0.
        let init_stage = tmp.path().join("init-stage");
        let published_keep_wasm = b"\0asm\x01\0\0\0immutable-keep-v1".to_vec();
        let published_bump_wasm = b"\0asm\x01\0\0\0old-bump-v1".to_vec();
        fs::create_dir_all(init_stage.join("dist")).unwrap();
        fs::write(
            init_stage.join("dist/org.example.keep-1.0.0.wasm"),
            &published_keep_wasm,
        )
        .unwrap();
        fs::write(
            init_stage.join("dist/org.example.bump-1.0.0.wasm"),
            &published_bump_wasm,
        )
        .unwrap();
        fs::write(
            init_stage.join("stage.json"),
            serde_json::to_string_pretty(&Stage {
                plugins: vec![
                    sample_plugin_entry("org.example.keep", "1.0.0", &published_keep_wasm),
                    sample_plugin_entry("org.example.bump", "1.0.0", &published_bump_wasm),
                ],
            })
            .unwrap(),
        )
        .unwrap();
        cmd_sign_index(&strs(&[
            "--stage",
            init_stage.to_str().unwrap(),
            "--catalog-key",
            catalog_key.to_str().unwrap(),
            "--catalog-dir",
            catalog.to_str().unwrap(),
            "--channel",
            "team",
        ]))
        .unwrap();

        // Build a synthetic workspace: keep stays at 1.0.0, bump is bumped to 2.0.0.
        let workspace = tmp.path().join("ws");
        let write_plugin = |folder: &str, id: &str, pkg: &str, version: &str, allow: &str| {
            let pdir = workspace.join("plugins").join(folder);
            fs::create_dir_all(&pdir).unwrap();
            fs::write(
                pdir.join("Cargo.toml"),
                format!("[package]\nname = \"{pkg}\"\nversion = \"{version}\"\n"),
            )
            .unwrap();
            fs::write(
                pdir.join("manifest.json"),
                serde_json::json!({
                    "id": id,
                    "name": format!("Plugin {id}"),
                    "version": version,
                    "contractVersion": "1.0",
                    "minHostVersion": "0.1.0",
                    "universes": ["music"],
                    "capabilities": ["lyrics"],
                    "httpAllowlist": [allow],
                    "requiredHostImports": ["extism:host/env/alloc"]
                })
                .to_string(),
            )
            .unwrap();
        };
        write_plugin(
            "keep",
            "org.example.keep",
            "plugin-keep",
            "1.0.0",
            "example.org",
        );
        write_plugin(
            "bump",
            "org.example.bump",
            "plugin-bump",
            "2.0.0",
            "example.org",
        );

        let out_stage = tmp.path().join("out-stage");
        let fresh_bump_wasm = b"\0asm\x01\0\0\0fresh-bump-v2".to_vec();
        let mut built_pkgs = Vec::new();
        cmd_stage_with(
            &strs(&[
                "--workspace",
                workspace.to_str().unwrap(),
                "--out",
                out_stage.to_str().unwrap(),
                "--preserve-from",
                catalog.to_str().unwrap(),
            ]),
            |_ws, pkg, _file, _dist, _skip| {
                built_pkgs.push(pkg.to_string());
                Ok(fresh_bump_wasm.clone())
            },
        )
        .unwrap();

        assert_eq!(
            built_pkgs,
            vec!["plugin-bump"],
            "unchanged id@version must be preserved without rebuilding"
        );
        assert_eq!(
            fs::read(out_stage.join("dist/org.example.keep-1.0.0.wasm")).unwrap(),
            published_keep_wasm
        );
        assert_eq!(
            fs::read(out_stage.join("dist/org.example.bump-2.0.0.wasm")).unwrap(),
            fresh_bump_wasm
        );
        let staged: Stage =
            serde_json::from_slice(&fs::read(out_stage.join("stage.json")).unwrap()).unwrap();
        assert_eq!(staged.plugins.len(), 2);
        let kept = staged
            .plugins
            .iter()
            .find(|p| p.id == "org.example.keep")
            .unwrap();
        assert_eq!(kept.sha256, sha256_hex(&published_keep_wasm));
        let bumped = staged
            .plugins
            .iter()
            .find(|p| p.id == "org.example.bump")
            .unwrap();
        assert_eq!(bumped.version, "2.0.0");
        assert_eq!(bumped.sha256, sha256_hex(&fresh_bump_wasm));

        // Mutating manifest metadata without bumping version must be rejected.
        write_plugin(
            "keep",
            "org.example.keep",
            "plugin-keep",
            "1.0.0",
            "other.org",
        );
        let err = cmd_stage_with(
            &strs(&[
                "--workspace",
                workspace.to_str().unwrap(),
                "--out",
                out_stage.to_str().unwrap(),
                "--preserve-from",
                catalog.to_str().unwrap(),
            ]),
            |_ws, _pkg, _file, _dist, _skip| Ok(fresh_bump_wasm.clone()),
        )
        .unwrap_err();
        assert!(
            err.contains("bump the plugin version"),
            "expected version-bump error on manifest drift, got: {err}"
        );
    }
}
