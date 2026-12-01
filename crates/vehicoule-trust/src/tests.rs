use super::*;
use std::path::PathBuf;

fn catalog_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../catalog")
}

fn ts(s: &str) -> OffsetDateTime {
    parse_timestamp(s).unwrap()
}

/// The checked-in vectors are exactly what the generator produces, and all verdicts hold.
#[test]
fn golden_vectors_are_current_and_pass() {
    let path = catalog_dir().join("test-vectors/vectors.json");
    let committed = std::fs::read_to_string(&path).expect("catalog/test-vectors/vectors.json");
    let generated = serde_json::to_string_pretty(&vectors::generate()).unwrap() + "\n";
    assert!(committed == generated, "vectors.json is stale: run `cargo run -q -p vehicoule-catalog --features vectors -- gen-test-vectors --out catalog/test-vectors/vectors.json`");
    let n = vectors::run(&serde_json::from_str(&committed).unwrap()).unwrap();
    assert!(n >= 100, "only {n} vector checks");
}

/// The published catalog verifies from the pinned anchor, against the exact release artifacts.
#[test]
fn checked_in_catalog_verifies_with_release_artifacts() {
    let dir = catalog_dir();
    let anchor = std::fs::read(dir.join("trust-anchor.json")).unwrap();
    let state = TrustState::from_anchor(&anchor, "team").unwrap();
    let mut roots: Vec<(u64, Vec<u8>)> = std::fs::read_dir(dir.join("root"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter_map(|p| {
            let v = p
                .file_name()?
                .to_str()?
                .strip_suffix(".keys.json")?
                .parse()
                .ok()?;
            Some((v, std::fs::read(&p).ok()?))
        })
        .collect();
    roots.sort();
    roots.push((0, std::fs::read(dir.join("keys.json")).unwrap()));
    let refs: Vec<&[u8]> = roots.iter().map(|(_, b)| b.as_slice()).collect();
    let index = std::fs::read(dir.join("index.json")).unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&index).unwrap();
    // Verify at signing time + 1 s so the test does not depend on the wall clock.
    let now = ts(doc["signed"]["generatedAt"].as_str().unwrap()) + Duration::seconds(1);
    let (_, verified) = verify_catalog(&state, &refs, &index, now).unwrap();
    assert!(!verified.payload().plugins.is_empty());
    for p in &verified.payload().plugins {
        let bytes = std::fs::read(dir.join(&p.url)).unwrap();
        verified.verify_artifact(&p.id, &bytes).unwrap();
        assert!(
            !p.required_host_imports.is_empty(),
            "{} must declare its host imports",
            p.id
        );
    }
}

fn fixture() -> (TrustState, SigningKey, IndexPayload, Vec<u8>) {
    let root = SigningKey::from_bytes(&[11; 32]);
    let cat = SigningKey::from_bytes(&[12; 32]);
    let wasm = b"\0asm\x01\0\0\0plugin".to_vec();
    let rp = KeysPayload {
        doc_type: "keys".into(),
        schema_version: 1,
        repository: "repo".into(),
        version: 1,
        expires: "2031-01-01T00:00:00Z".into(),
        keys: vec![
            key_entry(&root, Role::Root, None),
            key_entry(&cat, Role::Catalog, None),
        ],
        revoked_key_ids: vec![],
    };
    let anchor = sign_document(KEYS_DOMAIN_PREFIX, &rp, &[&root]).unwrap();
    let state = TrustState::from_anchor(anchor.as_bytes(), "team").unwrap();
    let ip = IndexPayload {
        doc_type: "index".into(),
        schema_version: 1,
        repository: "repo".into(),
        channel: "team".into(),
        revision: 1,
        generated_at: "2030-01-01T00:00:00Z".into(),
        expires: "2030-01-31T00:00:00Z".into(),
        keys_version: 1,
        keys_digest: state.root_digest.clone(),
        plugins: vec![PluginEntry {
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
            url: "dist/org.example.p-1.0.0.wasm".into(),
        }],
        revoked: vec![],
    };
    (state, cat, ip, wasm)
}

#[test]
fn artifact_checks_and_install_status() {
    let (state, cat, mut ip, wasm) = fixture();
    let now = ts("2030-01-02T00:00:00Z");
    let doc = sign_document(INDEX_DOMAIN_PREFIX, &ip, &[&cat]).unwrap();
    let (next, verified) = verify_index(&state, doc.as_bytes(), now).unwrap();
    verified.verify_artifact("org.example.p", &wasm).unwrap();
    let mut flipped = wasm.clone();
    flipped[9] ^= 1;
    assert_eq!(
        verified
            .verify_artifact("org.example.p", &flipped)
            .unwrap_err()
            .code,
        code::ARTIFACT_MISMATCH
    );
    assert_eq!(
        verified
            .verify_artifact("org.example.p", &wasm[..4])
            .unwrap_err()
            .code,
        code::ARTIFACT_MISMATCH
    );
    assert_eq!(
        verified
            .verify_artifact("org.example.q", &wasm)
            .unwrap_err()
            .code,
        code::ARTIFACT_NOT_LISTED
    );
    let sha = sha256_hex(&wasm);
    assert_eq!(
        next.install_status("org.example.p", "1.0.0", &sha),
        InstallStatus::Allowed
    );
    assert_eq!(
        next.install_status("org.example.p", "0.9.0", &sha),
        InstallStatus::NotListed
    );

    // An authenticated revocation is reported even when no artifact is downloaded.
    ip.revision = 2;
    ip.revoked = vec![Revocation {
        id: "org.example.p".into(),
        versions: vec!["*".into()],
        reason: "compromised".into(),
        revoked_at: "2030-01-01T00:00:00Z".into(),
    }];
    let doc2 = sign_document(INDEX_DOMAIN_PREFIX, &ip, &[&cat]).unwrap();
    let (after, v2) = verify_index(&next, doc2.as_bytes(), now).unwrap();
    assert_eq!(
        after.install_status("org.example.p", "1.0.0", &sha),
        InstallStatus::Revoked {
            reason: "compromised".into()
        }
    );
    assert_eq!(
        v2.verify_artifact("org.example.p", &wasm).unwrap_err().code,
        code::PLUGIN_REVOKED
    );
}

#[test]
fn trust_state_round_trips_as_json() {
    let (state, ..) = fixture();
    let text = serde_json::to_string(&state).unwrap();
    assert_eq!(serde_json::from_str::<TrustState>(&text).unwrap(), state);
    assert!(serde_json::from_str::<TrustState>(&text.replacen('{', "{\"x\":1,", 1)).is_err());
}

#[test]
fn signatures_need_strict_verification_and_distinct_keys() {
    let (state, cat, ip, _) = fixture();
    let msg = signing_message(INDEX_DOMAIN_PREFIX, &ip).unwrap();
    let good = SignatureEntry {
        key_id: key_id(&cat.verifying_key()),
        alg: "ed25519".into(),
        sig: B64.encode(cat.sign(&msg).to_bytes()),
    };
    let garbage = SignatureEntry {
        sig: "AAAA".into(),
        ..good.clone()
    };
    let cats = keys_with_role(&state.root, Role::Catalog);
    // Invalid candidates are ignored, duplicates count once.
    assert_eq!(
        count_valid(&msg, &[garbage.clone(), good.clone(), good.clone()], &cats),
        1
    );
    assert_eq!(count_valid(&msg, &[garbage], &cats), 0);
}

/// Canonical bytes, digests and signatures computed by an independent implementation
/// (catalog/test-vectors/independent.mjs: Node canonicalizer + Node Ed25519).
#[test]
fn independent_oracle_matches() {
    let path = catalog_dir().join("test-vectors/independent.json");
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let b = |p: &str| {
        B64.decode(v.pointer(p).and_then(|x| x.as_str()).unwrap())
            .unwrap()
    };
    let s = |p: &str| v.pointer(p).and_then(|x| x.as_str()).unwrap().to_string();

    let state = TrustState::from_anchor(&b("/root/documentB64"), "team").unwrap();
    let root_msg = signing_message(KEYS_DOMAIN_PREFIX, &state.root).unwrap();
    assert_eq!(
        &root_msg[KEYS_DOMAIN_PREFIX.len()..],
        b("/root/canonicalB64").as_slice(),
        "root canonical bytes"
    );
    assert_eq!(state.root_digest, s("/root/digest"), "root digest");
    let root_key = SigningKey::from_bytes(&[1; 32]);
    assert_eq!(
        B64.encode(root_key.sign(&root_msg).to_bytes()),
        s("/root/sig"),
        "root signature"
    );

    let (_, verified) =
        verify_index(&state, &b("/index/documentB64"), ts("2030-01-02T00:00:00Z")).unwrap();
    let index_msg = signing_message(INDEX_DOMAIN_PREFIX, verified.payload()).unwrap();
    assert_eq!(
        &index_msg[INDEX_DOMAIN_PREFIX.len()..],
        b("/index/canonicalB64").as_slice(),
        "index canonical bytes"
    );
    assert_eq!(verified.digest(), s("/index/digest"), "index digest");
    let cat_key = SigningKey::from_bytes(&[4; 32]);
    assert_eq!(
        B64.encode(cat_key.sign(&index_msg).to_bytes()),
        s("/index/sig"),
        "index signature"
    );
}

#[test]
fn host_patterns_ids_and_versions_follow_strict_rules() {
    assert!(is_host_pattern("lrclib.net"));
    assert!(is_host_pattern("*.youtube.com"));
    assert!(!is_host_pattern("10.0.0.1"));
    assert!(!is_host_pattern("1.2"));
    assert!(!is_host_pattern("foo.0x1"));
    assert!(!is_host_pattern(&format!(
        "{}.{}.{}.{}.com",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(63)
    )));

    assert!(is_plugin_id("ab"));
    assert!(!is_plugin_id("a"));

    // One grammar for every identifier: repositories, channels and plugin ids.
    assert!(is_ident("beta"));
    assert!(is_ident("vehicoule-plugins"));
    assert!(is_ident("a_b.c-d"));
    assert!(!is_ident(""));
    assert!(!is_ident("Beta"));
    assert!(!is_ident("-beta"));
    assert!(!is_ident("beta "));
    assert!(!is_ident(&"b".repeat(65)));
    assert!(is_ident(&"b".repeat(64)));
    assert!(is_plugin_id("org.example.p") && is_ident("org.example.p"));

    assert!(is_version("1.0.0"));
    assert!(is_version("1.0.0-alpha.1+build.2"));
    assert!(!is_version("0"));
    assert!(!is_version("1+foo"));
    assert!(!is_version("01.0.0"));

    assert!(is_wire_version("1.0"));
    assert!(is_wire_version("1.12"));
    assert!(!is_wire_version("2.0"));
    assert!(!is_wire_version("1.00"));
}

/// SemVer 2.0.0 §2/§9 acceptance table: the core triple, pre-release and build identifiers, the
/// no-leading-zero rule for numeric identifiers and the catalogue's 64-byte bound. Anything a
/// conformant consumer would refuse must be refused here, before it is signed into an index.
#[test]
fn version_acceptance_matches_the_semver_spec() {
    let accepted = [
        "0.0.0",
        "1.0.0",
        "1.2.3",
        "10.20.30",
        "0.3.8",
        // Pre-release identifiers: numeric ("0"), alphanumeric ("alpha", "rc", "0A"), hyphens.
        "1.0.0-alpha",
        "1.0.0-0",
        "1.0.0-alpha.1",
        "1.0.0-0.3.7",
        "1.0.0-x.7.z.92",
        "1.0.0-x-y-z.-",
        "1.0.0-0A.is.legal",
        // Build identifiers: leading zeros are allowed there.
        "1.0.0+001",
        "1.0.0+20130313144700",
        "1.0.0-beta+exp.sha.5114f85",
        "1.0.0+21AF26D3---117B344092BD",
        "1.0.0-rc.1+build.01",
    ];
    let rejected = [
        "",
        "1",
        "1.0",
        "1.0.0.0",
        "1.0.0-",
        "1.0.0+",
        "v1.0.0",
        " 1.0.0",
        "1.0.0 ",
        "1.0.0-.",
        "1.0.0+build..1",
        "1.0.0-alpha..1",
        "1.0.0-alpha_beta",
        "1.0.0-alpha beta",
        // §9: numeric identifiers must not carry a leading zero.
        "01.0.0",
        "1.01.0",
        "1.0.01",
        "1.0.0-01",
        "1.0.0-alpha.01",
        "1.0.0-0.01",
        // Only ASCII identifiers, and `+` appears once.
        "1.0.0-α",
        "1.0.0-builδ",
        "1.0.0-rc.1+build.1+extra",
    ];
    for v in accepted {
        assert!(is_version(v), "{v:?} is valid SemVer and must be accepted");
    }
    for v in rejected {
        assert!(
            !is_version(v),
            "{v:?} is not valid SemVer and must be rejected"
        );
    }
    // The catalogue bounds a version at 64 bytes, one byte over is refused.
    assert!(is_version(&format!("1.0.0-{}", "a".repeat(58))));
    assert!(!is_version(&format!("1.0.0-{}", "a".repeat(59))));
    // Build metadata is refused where only an ordered version is meaningful (`minHostVersion`).
    assert!(is_semver("1.0.0-rc.1", false));
    assert!(!is_semver("1.0.0+build.1", false));
    assert!(!is_semver("1.0.0-01", false));
}
