//! Golden test vectors (`catalog/test-vectors/vectors.json`) shared with the Kotlin verifier.
//!
//! [`generate`] is deterministic (fixed test seeds and timestamps; Ed25519 signatures are
//! deterministic), and [`run`] is the reference executor. The seeds are public test keys.

use super::*;
use serde_json::{json, Map};

const REPO: &str = "vehicoule-test";
const CHANNEL: &str = "team";
const T0: &str = "2030-01-01T00:00:00Z";
const ROOT_EXPIRES: &str = "2031-01-01T00:00:00Z";

fn ts(days: i64, secs: i64) -> String {
    format_timestamp(parse_timestamp(T0).unwrap() + Duration::days(days) + Duration::seconds(secs))
}

fn sk(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn b64(bytes: impl AsRef<[u8]>) -> String {
    B64.encode(bytes)
}

struct Keys {
    root1: SigningKey,
    root2: SigningKey,
    root3: SigningKey,
    cat1: SigningKey,
    cat2: SigningKey,
    rogue: SigningKey,
}

fn keys() -> Keys {
    Keys {
        root1: sk(1),
        root2: sk(2),
        root3: sk(3),
        cat1: sk(4),
        cat2: sk(5),
        rogue: sk(6),
    }
}

fn root_payload(version: u64, keys: Vec<KeyEntry>, revoked: Vec<&SigningKey>) -> KeysPayload {
    KeysPayload {
        doc_type: "keys".into(),
        schema_version: 1,
        repository: REPO.into(),
        version,
        expires: ROOT_EXPIRES.into(),
        keys,
        revoked_key_ids: revoked.iter().map(|k| key_id(&k.verifying_key())).collect(),
    }
}

fn root_v1(k: &Keys) -> KeysPayload {
    root_payload(
        1,
        vec![
            key_entry(&k.root1, Role::Root, Some("root-1")),
            key_entry(&k.cat1, Role::Catalog, None),
        ],
        vec![],
    )
}

/// v2 rotates both roles: root1 -> root2, cat1 -> cat2, and revokes the old keys.
fn root_v2(k: &Keys) -> KeysPayload {
    root_payload(
        2,
        vec![
            key_entry(&k.root2, Role::Root, Some("root-2")),
            key_entry(&k.cat2, Role::Catalog, None),
        ],
        vec![&k.root1, &k.cat1],
    )
}

fn plugin(id: &str) -> PluginEntry {
    PluginEntry {
        id: id.into(),
        name: "Test Plugin".into(),
        version: "1.0.0".into(),
        contract_version: "1.0".into(),
        min_host_version: "0.1.0".into(),
        universes: vec!["music".into()],
        capabilities: vec!["lyrics".into()],
        allowlist: vec!["example.org".into(), "*.example.net".into()],
        required_host_imports: vec!["extism:host/env/alloc".into()],
        sha256: sha256_hex(id.as_bytes()),
        size: 1234,
        url: format!("dist/{id}-1.0.0.wasm"),
    }
}

fn index_payload(
    root: &KeysPayload,
    revision: u64,
    generated: &str,
    expires: &str,
) -> IndexPayload {
    IndexPayload {
        doc_type: "index".into(),
        schema_version: 1,
        repository: REPO.into(),
        channel: CHANNEL.into(),
        revision,
        generated_at: generated.into(),
        expires: expires.into(),
        keys_version: root.version,
        keys_digest: payload_digest(KEYS_DOMAIN_PREFIX, root).unwrap(),
        plugins: vec![plugin("org.example.a")],
        revoked: vec![],
    }
}

fn sign<T: Serialize>(prefix: &[u8], p: &T, signers: &[&SigningKey]) -> String {
    sign_document(prefix, p, signers).unwrap()
}

/// Signature produced over a payload with an arbitrary prefix (for domain-swap vectors).
fn sign_with_prefix<T: Serialize>(sig_prefix: &[u8], p: &T, signer: &SigningKey) -> String {
    let msg = signing_message(sig_prefix, p).unwrap();
    let doc = SignedDocument {
        signed: p,
        signatures: vec![SignatureEntry {
            key_id: key_id(&signer.verifying_key()),
            alg: "ed25519".into(),
            sig: b64(signer.sign(&msg).to_bytes()),
        }],
    };
    serde_json::to_string(&doc).unwrap()
}

fn sigs_json<T: Serialize>(prefix: &[u8], p: &T, signers: &[&SigningKey]) -> String {
    let v: Value = serde_json::from_str(&sign(prefix, p, signers)).unwrap();
    v["signatures"].to_string()
}

fn doc_case(name: &str, bytes: impl AsRef<[u8]>, expect: &str) -> Value {
    json!({ "name": name, "documentB64": b64(bytes), "expect": expect })
}

fn step_root(name: &str, bytes: impl AsRef<[u8]>, expect: &str) -> Value {
    json!({ "name": name, "op": "root", "documentB64": b64(bytes), "expect": expect })
}

fn step_index(name: &str, bytes: impl AsRef<[u8]>, now: &str, expect: &str) -> Value {
    json!({ "name": name, "op": "index", "documentB64": b64(bytes), "now": now, "expect": expect })
}

fn scenario(name: &str, anchor: &str, steps: Vec<Value>) -> Value {
    json!({ "name": name, "anchorB64": b64(anchor), "channel": CHANNEL, "steps": steps })
}

/// A non-canonical encoding of a valid, non-weak point (y >= p), if one exists among small offsets.
fn noncanonical_public_key() -> Option<[u8; 32]> {
    // p = 2^255 - 19, little-endian.
    let mut p = [0xffu8; 32];
    p[0] = 0xed;
    p[31] = 0x7f;
    (0u8..19).find_map(|k| {
        let mut raw = p;
        raw[0] = raw[0].wrapping_add(k);
        let vk = VerifyingKey::from_bytes(&raw).ok()?;
        (!vk.is_weak() && vk.to_edwards().compress().to_bytes() != raw).then_some(raw)
    })
}

fn canonical_cases() -> Vec<Value> {
    let case = |name: &str, input: &[u8], expect: &str| json!({ "name": name, "inputB64": b64(input), "expect": expect });
    vec![
        case(
            "keys sorted by UTF-8 bytes, not UTF-16 units",
            "{\"\u{1F3B5}\":1,\"\u{FF5A}\":2,\"\u{e9}\":3,\"a\":4,\"B\":5}".as_bytes(),
            "{\"B\":5,\"a\":4,\"\u{e9}\":3,\"\u{FF5A}\":2,\"\u{1F3B5}\":1}",
        ),
        case(
            "escapes: only quote, backslash and C0 controls are escaped",
            br#"["\u001f\u0000\u007f\u2028\/\"\\\b\f\n\r\t\u00e9\ud83c\udfb5"]"#,
            "[\"\\u001f\\u0000\u{7f}\u{2028}/\\\"\\\\\\b\\f\\n\\r\\t\u{e9}\u{1F3B5}\"]",
        ),
        case(
            "arrays keep order, whitespace dropped",
            b" { \"b\" : [ 3 , 1 , 2 ] , \"a\" : true } ",
            "{\"a\":true,\"b\":[3,1,2]}",
        ),
        case(
            "integer bounds: +/-(2^53-1) accepted",
            b"[9007199254740991,-9007199254740991,0]",
            "[9007199254740991,-9007199254740991,0]",
        ),
        case("integer 2^53 rejected", b"[9007199254740992]", "malformed"),
        case(
            "integer -2^53 rejected",
            b"[-9007199254740992]",
            "malformed",
        ),
        case("float rejected", b"[1.0]", "malformed"),
        case("exponent rejected", b"[1e0]", "malformed"),
        case("null rejected", b"{\"a\":null}", "malformed"),
        case(
            "duplicate member rejected",
            b"{\"a\":1,\"a\":1}",
            "malformed",
        ),
        case("lone surrogate rejected", br#"["\ud800"]"#, "malformed"),
        case("invalid UTF-8 rejected", b"[\"\xff\"]", "malformed"),
        case("raw control character rejected", b"[\"\x01\"]", "malformed"),
        case("trailing data rejected", b"{} {}", "malformed"),
        case(
            "depth over 32 rejected",
            format!("{}{}", "[".repeat(33), "]".repeat(33)).as_bytes(),
            "malformed",
        ),
        case(
            "depth 32 accepted",
            format!("{}{}", "[".repeat(32), "]".repeat(32)).as_bytes(),
            &format!("{}{}", "[".repeat(32), "]".repeat(32)),
        ),
        case(
            "no Unicode normalization (NFD kept)",
            "[\"e\u{301}\"]".as_bytes(),
            "[\"e\u{301}\"]",
        ),
        case("-0 rejected", b"[-0]", "malformed"),
        case("leading plus rejected", b"[+1]", "malformed"),
        case("leading zero rejected", b"[01]", "malformed"),
        case(
            "uppercase hex escape accepted, emitted raw",
            br#"["\u00E9"]"#,
            "[\"\u{e9}\"]",
        ),
        case(
            "non-ASCII hex digit in \\u escape rejected",
            "[\"\\u00e\u{FF19}\"]".as_bytes(),
            "malformed",
        ),
        case(
            "paired surrogate escape decodes to one scalar",
            br#"["\ud83c\udfb5"]"#,
            "[\"\u{1F3B5}\"]",
        ),
        case("lone low surrogate rejected", br#"["\udc00"]"#, "malformed"),
        case(
            "reversed surrogate pair rejected",
            br#"["\udc00\ud800"]"#,
            "malformed",
        ),
        case(
            "high surrogate before a non-surrogate escape rejected",
            br#"["\ud800\u0041"]"#,
            "malformed",
        ),
    ]
}

fn document_cases(k: &Keys) -> Vec<Value> {
    let v1 = root_v1(k);
    let good = sign(KEYS_DOMAIN_PREFIX, &v1, &[&k.root1]);
    let mut out = Vec::new();
    let accepted = |name: &str, text: &str, payload: &KeysPayload| {
        let msg = signing_message(KEYS_DOMAIN_PREFIX, payload).unwrap();
        let mut c = doc_case(name, text, "accept");
        c["canonicalB64"] = json!(b64(&msg[KEYS_DOMAIN_PREFIX.len()..]));
        c["digest"] = json!(sha256_hex(&msg));
        c
    };
    out.push(accepted("valid root document", &good, &v1));

    // Same payload, members reordered and re-spaced: same canonical bytes, same signature.
    let sigs = sigs_json(KEYS_DOMAIN_PREFIX, &v1, &[&k.root1]);
    let k1 = &v1.keys[0];
    let c1 = &v1.keys[1];
    let reordered = format!(
        "{{ \"signatures\" : {sigs} ,\n \"signed\" : {{ \"revokedKeyIds\":[], \"keys\":[ {{\"role\":\"root\",\"label\":\"root-1\",\"publicKey\":\"{}\",\"alg\":\"ed25519\",\"keyId\":\"{}\"}}, {{\"role\":\"catalog\",\"publicKey\":\"{}\",\"keyId\":\"{}\",\"alg\":\"ed25519\"}} ], \"expires\":\"{ROOT_EXPIRES}\", \"version\":1, \"repository\":\"{REPO}\", \"schemaVersion\":1, \"type\":\"keys\" }} }}",
        k1.public_key, k1.key_id, c1.public_key, c1.key_id
    );
    out.push(accepted(
        "reordered members and whitespace",
        &reordered,
        &v1,
    ));

    // Optional label omitted is a different, valid payload; explicit null is rejected.
    let mut unlabeled = v1.clone();
    unlabeled.keys[0].label = None;
    out.push(accepted(
        "optional label omitted",
        &sign(KEYS_DOMAIN_PREFIX, &unlabeled, &[&k.root1]),
        &unlabeled,
    ));
    out.push(doc_case(
        "optional label explicitly null",
        good.replacen("\"label\": \"root-1\"", "\"label\": null", 1),
        "malformed",
    ));

    // Unicode label written with escapes verifies against the raw canonical form.
    let mut uni = v1.clone();
    uni.keys[0].label = Some("Caf\u{e9} \u{1F3B5}/\u{FF5A}".into());
    let uni_doc = sign(KEYS_DOMAIN_PREFIX, &uni, &[&k.root1]);
    let escaped = uni_doc.replacen(
        "Caf\u{e9} \u{1F3B5}/\u{FF5A}",
        "Caf\\u00e9 \\ud83c\\udfb5\\/\\uff5a",
        1,
    );
    assert_ne!(escaped, uni_doc);
    out.push(accepted(
        "unicode label written with escapes",
        &escaped,
        &uni,
    ));

    let mut max = v1.clone();
    max.version = MAX_SAFE_INTEGER;
    out.push(accepted(
        "version 2^53-1",
        &sign(KEYS_DOMAIN_PREFIX, &max, &[&k.root1]),
        &max,
    ));

    let set_version = |v: &str| good.replacen("\"version\": 1,", &format!("\"version\": {v},"), 1);
    out.push(doc_case(
        "version 2^53",
        set_version("9007199254740992"),
        "malformed",
    ));
    out.push(doc_case("version negative", set_version("-1"), "malformed"));
    out.push(doc_case(
        "version as float",
        set_version("1.0"),
        "malformed",
    ));
    out.push(doc_case(
        "version with exponent",
        set_version("1e0"),
        "malformed",
    ));
    out.push(doc_case(
        "duplicate member",
        good.replacen("\"version\": 1,", "\"version\": 1, \"version\": 1,", 1),
        "malformed",
    ));
    out.push(doc_case(
        "duplicate signed object",
        good.replacen(
            "{\n  \"signed\":",
            &format!(
                "{{\n  \"signed\": {},\n  \"signed\":",
                serde_json::to_string(&v1).unwrap()
            ),
            1,
        ),
        "malformed",
    ));
    out.push(doc_case(
        "unknown field",
        good.replacen("\"version\": 1,", "\"version\": 1, \"extra\": true,", 1),
        "malformed",
    ));
    out.push(doc_case(
        "invalid UTF-8 in label",
        {
            let mut b = good.clone().into_bytes();
            let i = good.find("root-1").unwrap();
            b[i] = 0xff;
            b
        },
        "malformed",
    ));
    out.push(doc_case(
        "lone surrogate in label",
        good.replacen("root-1", "root\\ud800", 1),
        "malformed",
    ));
    out.push(doc_case(
        "trailing data",
        format!("{good} {{}}"),
        "malformed",
    ));
    out.push(doc_case(
        "schemaVersion 2",
        good.replacen("\"schemaVersion\": 1", "\"schemaVersion\": 2", 1),
        "malformed",
    ));
    out.push(doc_case(
        "non-UTC timestamp",
        good.replacen(ROOT_EXPIRES, "2031-01-01T00:00:00+00:00", 1),
        "malformed",
    ));
    out.push(doc_case(
        "not self-signed (rogue signer)",
        sign(KEYS_DOMAIN_PREFIX, &v1, &[&k.rogue]),
        "threshold",
    ));
    out.push(doc_case(
        "signed by its catalog key only",
        sign(KEYS_DOMAIN_PREFIX, &v1, &[&k.cat1]),
        "threshold",
    ));
    out.push(doc_case(
        "signed with the index domain prefix",
        sign_with_prefix(INDEX_DOMAIN_PREFIX, &v1, &k.root1),
        "threshold",
    ));

    // One key holding both roles.
    let mut dual = v1.clone();
    dual.keys = vec![
        key_entry(&k.root1, Role::Root, None),
        key_entry(&k.root1, Role::Catalog, None),
    ];
    out.push(doc_case(
        "same key as root and catalog",
        sign(KEYS_DOMAIN_PREFIX, &dual, &[&k.root1]),
        "malformed",
    ));

    // Active key listed in revokedKeyIds.
    let mut active_revoked = v1.clone();
    active_revoked
        .revoked_key_ids
        .push(key_id(&k.cat1.verifying_key()));
    out.push(doc_case(
        "active catalog key listed in revokedKeyIds",
        sign(KEYS_DOMAIN_PREFIX, &active_revoked, &[&k.root1]),
        "revoked_key",
    ));

    // Weak (small-order) and non-canonical public keys are refused at admission.
    let weak_entry = |raw: [u8; 32]| KeyEntry {
        key_id: sha256_hex(&raw)[..16].to_string(),
        alg: "ed25519".into(),
        public_key: b64(raw),
        role: Role::Catalog,
        label: None,
    };
    let mut identity = [0u8; 32];
    identity[0] = 1;
    let mut weak = v1.clone();
    weak.keys[1] = weak_entry(identity);
    out.push(doc_case(
        "small-order catalog key",
        sign(KEYS_DOMAIN_PREFIX, &weak, &[&k.root1]),
        "weak_key",
    ));
    if let Some(raw) = noncanonical_public_key() {
        let mut nc = v1.clone();
        nc.keys[1] = weak_entry(raw);
        out.push(doc_case(
            "non-canonical catalog key encoding",
            sign(KEYS_DOMAIN_PREFIX, &nc, &[&k.root1]),
            "weak_key",
        ));
    }
    out
}

fn scenarios(k: &Keys) -> Vec<Value> {
    let v1 = root_v1(k);
    let v2 = root_v2(k);
    let anchor = sign(KEYS_DOMAIN_PREFIX, &v1, &[&k.root1]);
    let now = ts(1, 0);
    let exp = ts(30, 0);
    let idx = |p: &IndexPayload, signer: &SigningKey| sign(INDEX_DOMAIN_PREFIX, p, &[signer]);
    let mut out = Vec::new();

    // 1. Index freshness, replay and rollback.
    let i1 = index_payload(&v1, 1, T0, &exp);
    let mut i1b = i1.clone();
    i1b.plugins[0].name = "Changed".into();
    let i2 = index_payload(&v1, 2, &ts(2, 0), &ts(32, 0));
    out.push(scenario(
        "index freshness and rollback",
        &anchor,
        vec![
            step_index("revision 1", idx(&i1, &k.cat1), &now, "accept"),
            step_index(
                "same revision, identical content (refresh)",
                idx(&i1, &k.cat1),
                &now,
                "accept",
            ),
            step_index(
                "same revision, different content",
                idx(&i1b, &k.cat1),
                &now,
                "digest_mismatch",
            ),
            step_index("revision 2", idx(&i2, &k.cat1), &ts(3, 0), "accept"),
            step_index(
                "replay of revision 1",
                idx(&i1, &k.cat1),
                &ts(3, 0),
                "rollback",
            ),
        ],
    ));

    // 2. Root rotation chain, incl. invalid transitions.
    let v2_doc = sign(KEYS_DOMAIN_PREFIX, &v2, &[&k.root1, &k.root2]);
    let mut v2_other = v2.clone();
    v2_other.keys[1].label = Some("other".into());
    let v3 = root_payload(
        3,
        vec![
            key_entry(&k.root3, Role::Root, None),
            key_entry(&k.cat2, Role::Catalog, None),
        ],
        vec![&k.root1, &k.cat1, &k.root2],
    );
    let mut v3_readmit = v3.clone();
    v3_readmit
        .revoked_key_ids
        .retain(|id| *id != key_id(&k.cat1.verifying_key()));
    let mut v3_listed = v3.clone();
    v3_listed.keys.push(key_entry(&k.cat1, Role::Catalog, None));
    let i_v2 = index_payload(&v2, 1, T0, &exp);
    let mut i_stale = i_v2.clone();
    i_stale.keys_version = 1;
    i_stale.keys_digest = payload_digest(KEYS_DOMAIN_PREFIX, &v1).unwrap();
    out.push(scenario(
        "root rotation",
        &anchor,
        vec![
            step_root(
                "v2 signed by current root only",
                sign(KEYS_DOMAIN_PREFIX, &v2, &[&k.root1]),
                "threshold",
            ),
            step_root(
                "v2 signed by new root only",
                sign(KEYS_DOMAIN_PREFIX, &v2, &[&k.root2]),
                "threshold",
            ),
            step_root(
                "v2 signed by catalog keys",
                sign(KEYS_DOMAIN_PREFIX, &v2, &[&k.cat1, &k.cat2]),
                "threshold",
            ),
            step_root(
                "v3 skipping v2",
                sign(KEYS_DOMAIN_PREFIX, &v3, &[&k.root1, &k.root3]),
                "version_gap",
            ),
            step_root("v2 signed by current and new root", &v2_doc, "accept"),
            step_root("v2 again, identical", &v2_doc, "accept"),
            step_root(
                "v2 again, different content",
                sign(KEYS_DOMAIN_PREFIX, &v2_other, &[&k.root1, &k.root2]),
                "digest_mismatch",
            ),
            step_root("v1 after v2", &anchor, "rollback"),
            step_index(
                "index signed by revoked catalog key",
                idx(&i_v2, &k.cat1),
                &now,
                "threshold",
            ),
            step_index(
                "index bound to the previous root",
                idx(&i_stale, &k.cat2),
                &now,
                "keys_binding",
            ),
            step_index(
                "index bound to v2 signed by new catalog key",
                idx(&i_v2, &k.cat2),
                &now,
                "accept",
            ),
            step_root(
                "v3 signed by revoked root1 and new root3",
                sign(KEYS_DOMAIN_PREFIX, &v3, &[&k.root1, &k.root3]),
                "threshold",
            ),
            step_root(
                "v3 dropping a revocation",
                sign(KEYS_DOMAIN_PREFIX, &v3_readmit, &[&k.root2, &k.root3]),
                "revoked_key",
            ),
            step_root(
                "v3 listing a revoked key",
                sign(KEYS_DOMAIN_PREFIX, &v3_listed, &[&k.root2, &k.root3]),
                "revoked_key",
            ),
            step_root(
                "v3 signed by root2 and root3",
                sign(KEYS_DOMAIN_PREFIX, &v3, &[&k.root2, &k.root3]),
                "accept",
            ),
            step_index(
                "index still bound to v2 after v3",
                idx(&i_v2, &k.cat2),
                &now,
                "keys_binding",
            ),
        ],
    ));

    // 3. Domain separation: a signature for one document type never verifies the other.
    let i1_keys_prefix = sign_with_prefix(KEYS_DOMAIN_PREFIX, &i1, &k.cat1);
    out.push(scenario(
        "domain prefix swap",
        &anchor,
        vec![
            step_index(
                "index signed with the keys prefix",
                i1_keys_prefix,
                &now,
                "threshold",
            ),
            step_root(
                "root v2 signed with the index prefix",
                {
                    let a = sign_with_prefix(INDEX_DOMAIN_PREFIX, &v2, &k.root1);
                    let b: Value =
                        serde_json::from_str(&sign_with_prefix(INDEX_DOMAIN_PREFIX, &v2, &k.root2))
                            .unwrap();
                    let mut a: Value = serde_json::from_str(&a).unwrap();
                    a["signatures"]
                        .as_array_mut()
                        .unwrap()
                        .push(b["signatures"][0].clone());
                    a.to_string()
                },
                "threshold",
            ),
        ],
    ));

    // 4. Index policy checks.
    let with = |f: &dyn Fn(&mut IndexPayload)| {
        let mut p = index_payload(&v1, 1, T0, &exp);
        f(&mut p);
        idx(&p, &k.cat1)
    };
    let good_i1 = idx(&i1, &k.cat1);
    out.push(scenario(
        "index policy",
        &anchor,
        vec![
            step_index(
                "wrong channel",
                with(&|p| p.channel = "beta".into()),
                &now,
                "wrong_channel",
            ),
            step_index(
                "wrong repository",
                with(&|p| p.repository = "other-repo".into()),
                &now,
                "wrong_repository",
            ),
            step_index("expired", idx(&i1, &k.cat1), &ts(30, 0), "expired"),
            step_index(
                "validity window over 35 days",
                with(&|p| p.expires = ts(35, 1)),
                &now,
                "validity_too_long",
            ),
            step_index(
                "signed by the root key",
                idx(&i1, &k.root1),
                &now,
                "threshold",
            ),
            step_index(
                "signed by an unknown key",
                idx(&i1, &k.rogue),
                &now,
                "threshold",
            ),
            step_index(
                "duplicate plugin id",
                with(&|p| p.plugins.push(plugin("org.example.a"))),
                &now,
                "malformed",
            ),
            step_index(
                "artifact path traversal",
                with(&|p| p.plugins[0].url = "dist/../../evil.wasm".into()),
                &now,
                "malformed",
            ),
            step_index(
                "off-origin artifact URL",
                with(&|p| {
                    p.plugins[0].url = "https://evil.example/org.example.a-1.0.0.wasm".into()
                }),
                &now,
                "malformed",
            ),
            step_index(
                "bare wildcard allowlist",
                with(&|p| p.plugins[0].allowlist = vec!["*".into()]),
                &now,
                "malformed",
            ),
            step_index(
                "undeclared namespace in requiredHostImports",
                with(&|p| p.plugins[0].required_host_imports = vec!["wasi/fd_write".into()]),
                &now,
                "malformed",
            ),
            step_index(
                "revocation with empty versions",
                with(&|p| {
                    p.revoked = vec![Revocation {
                        id: "org.example.a".into(),
                        versions: vec![],
                        reason: "bad".into(),
                        revoked_at: T0.into(),
                    }]
                }),
                &now,
                "malformed",
            ),
            step_index(
                "artifact size over the cap",
                with(&|p| p.plugins[0].size = MAX_ARTIFACT_BYTES + 1),
                &now,
                "malformed",
            ),
            step_index(
                "size 2^53",
                good_i1.replacen("\"size\": 1234", "\"size\": 9007199254740992", 1),
                &now,
                "malformed",
            ),
            step_index(
                "unknown field in plugin entry",
                good_i1.replacen("\"size\": 1234", "\"size\": 1234, \"extra\": 1", 1),
                &now,
                "malformed",
            ),
            step_index("valid", &good_i1, &now, "accept"),
        ],
    ));

    // 5. Clock rollback cannot revive an expired root: time never runs back past generatedAt.
    let late_root = {
        let mut r = v1.clone();
        r.expires = ts(10, 0);
        r
    };
    let late_anchor = sign(KEYS_DOMAIN_PREFIX, &late_root, &[&k.root1]);
    let early = index_payload(&late_root, 1, &ts(5, 0), &ts(20, 0));
    let late = index_payload(&late_root, 2, &ts(10, 3600), &ts(20, 0));
    out.push(scenario(
        "clock rollback",
        &late_anchor,
        vec![
            step_index(
                "index accepted while root is valid",
                idx(&early, &k.cat1),
                &ts(6, 0),
                "accept",
            ),
            step_index(
                "index generated after root expiry, device clock behind (within skew)",
                idx(&late, &k.cat1),
                &ts(9, 72000),
                "expired",
            ),
            step_index(
                "older generatedAt than last seen",
                idx(&index_payload(&late_root, 3, &ts(4, 0), &ts(9, 0)), &k.cat1),
                &ts(6, 0),
                "rollback",
            ),
        ],
    ));
    out.extend(lifecycle_scenarios(k));
    out
}

fn state_b64(s: &TrustState) -> String {
    b64(serde_json::to_vec(s).unwrap())
}

fn step(name: &str, op: &str, fields: Value) -> Value {
    let mut v = fields;
    v["name"] = json!(name);
    v["op"] = json!(op);
    v
}

/// Mixed-order catalog key (valid point, not small-order, canonical) and an index signature with
/// a small-order R: cofactorless `verify` accepts it, `verify_strict` must not.
fn strict_only_forgery(k: &Keys) -> (String, String) {
    use curve25519_dalek::constants::{ED25519_BASEPOINT_POINT, EIGHT_TORSION};
    use curve25519_dalek::scalar::Scalar;
    use sha2::Sha512;
    let a = Scalar::from_bytes_mod_order([9u8; 32]);
    let torsion = EIGHT_TORSION[1];
    let point = ED25519_BASEPOINT_POINT * a + torsion;
    let a_bytes = point.compress().to_bytes();
    let vk = VerifyingKey::from_bytes(&a_bytes).unwrap();
    assert!(!vk.is_weak());
    let entry = KeyEntry {
        key_id: key_id(&vk),
        alg: "ed25519".into(),
        public_key: b64(a_bytes),
        role: Role::Catalog,
        label: Some("mixed-order".into()),
    };
    let root = root_payload(
        1,
        vec![key_entry(&k.root1, Role::Root, None), entry.clone()],
        vec![],
    );
    let anchor = sign(KEYS_DOMAIN_PREFIX, &root, &[&k.root1]);
    for variant in 0..256i64 {
        let p = index_payload(&root, 1, &ts(0, variant), &ts(30, 0));
        let msg = signing_message(INDEX_DOMAIN_PREFIX, &p).unwrap();
        for r in EIGHT_TORSION {
            let r_bytes = r.compress().to_bytes();
            let h = Sha512::new()
                .chain_update(r_bytes)
                .chain_update(a_bytes)
                .chain_update(&msg)
                .finalize();
            let kk = Scalar::from_bytes_mod_order_wide(&h.into());
            if (-(torsion * kk)).compress() != r.compress() {
                continue;
            }
            let mut sig = [0u8; 64];
            sig[..32].copy_from_slice(&r_bytes);
            sig[32..].copy_from_slice((kk * a).as_bytes());
            let sig = Signature::from_bytes(&sig);
            use ed25519_dalek::Verifier;
            assert!(vk.verify(&msg, &sig).is_ok() && vk.verify_strict(&msg, &sig).is_err());
            let doc = SignedDocument {
                signed: &p,
                signatures: vec![SignatureEntry {
                    key_id: entry.key_id.clone(),
                    alg: "ed25519".into(),
                    sig: b64(sig.to_bytes()),
                }],
            };
            return (anchor, serde_json::to_string(&doc).unwrap());
        }
    }
    panic!("no strict-only forgery found");
}

fn lifecycle_scenarios(k: &Keys) -> Vec<Value> {
    let v1 = root_v1(k);
    let v2 = root_v2(k);
    let anchor = sign(KEYS_DOMAIN_PREFIX, &v1, &[&k.root1]);
    let v2_doc = sign(KEYS_DOMAIN_PREFIX, &v2, &[&k.root1, &k.root2]);
    let v3 = root_payload(
        3,
        vec![
            key_entry(&k.root3, Role::Root, None),
            key_entry(&k.cat2, Role::Catalog, None),
        ],
        vec![&k.root1, &k.cat1, &k.root2],
    );
    let v3_doc = sign(KEYS_DOMAIN_PREFIX, &v3, &[&k.root2, &k.root3]);
    let mut v3_other = v3.clone();
    v3_other.keys[0].label = Some("other".into());
    let idx = |p: &IndexPayload, signer: &SigningKey| b64(sign(INDEX_DOMAIN_PREFIX, p, &[signer]));
    let i1 = index_payload(&v1, 1, T0, &ts(30, 0));
    let i3 = index_payload(&v3, 2, &ts(1, 0), &ts(31, 0));
    let pin = TrustState::from_anchor(anchor.as_bytes(), CHANNEL).unwrap();
    let other_channel = TrustState {
        channel: "beta".into(),
        ..pin.clone()
    };
    let other_root = TrustState {
        root_digest: "0".repeat(64),
        ..pin.clone()
    };
    let half_index = TrustState {
        index_revision: 4,
        ..pin.clone()
    };
    let rev0_authorized = TrustState {
        authorized: vec![Authorized {
            id: "org.example.a".into(),
            version: "1.0.0".into(),
            sha256: sha256_hex(b"org.example.a"),
        }],
        ..pin.clone()
    };
    let rev0_clock_floor = TrustState {
        clock_floor: Some(ts(1, 0)),
        ..pin.clone()
    };
    let floor_past_expiry = TrustState {
        index_revision: 1,
        index_digest: Some(sha256_hex(b"idx")),
        last_generated_at: Some(T0.into()),
        index_expires: Some(ts(10, 0)),
        clock_floor: Some(ts(11, 0)),
        ..pin.clone()
    };
    let unsafe_int_state = serde_json::to_string(&pin).unwrap().replacen(
        "\"indexRevision\":0",
        "\"indexRevision\":9007199254740992",
        1,
    );

    let mut out = Vec::new();
    out.push(scenario("restart, skipped roots, corrupted state", &anchor, vec![
        step("index revision 1", "index", json!({ "documentB64": idx(&i1, &k.cat1), "now": ts(1, 0), "expect": "accept" })),
        step("restart from persisted state", "restart", json!({ "expect": "accept" })),
        step("published roots v1, v3, v2 (any order; older ignored, newer applied in sequence)", "roots",
            json!({ "documentsB64": [b64(&anchor), b64(&v3_doc), b64(&v2_doc)], "expect": "accept" })),
        step("index still bound to v1 after advancing (signed by a current catalog key)", "index", json!({ "documentB64": idx(&i1, &k.cat2), "now": ts(2, 0), "expect": "keys_binding" })),
        step("index bound to v3", "index", json!({ "documentB64": idx(&i3, &k.cat2), "now": ts(2, 0), "expect": "accept" })),
        step("restart from persisted state", "restart", json!({ "expect": "accept" })),
        step("published root at the saved version with other content", "roots",
            json!({ "documentsB64": [b64(sign(KEYS_DOMAIN_PREFIX, &v3_other, &[&k.root2, &k.root3]))], "expect": "digest_mismatch" })),
        step("unreadable state resets to the pin", "restore", json!({ "stateB64": b64("{not json"), "expect": "corrupt_state" })),
        step("after a reset an older index verifies again (accepted trade-off, within its validity)", "index",
            json!({ "documentB64": idx(&i1, &k.cat1), "now": ts(2, 0), "expect": "accept" })),
        step("state for another channel", "restore", json!({ "stateB64": state_b64(&other_channel), "expect": "corrupt_state" })),
        step("state whose root digest does not match", "restore", json!({ "stateB64": state_b64(&other_root), "expect": "corrupt_state" })),
        step("state with an inconsistent index checkpoint", "restore", json!({ "stateB64": state_b64(&half_index), "expect": "corrupt_state" })),
        step("state with revision 0 and non-empty authorized", "restore", json!({ "stateB64": state_b64(&rev0_authorized), "expect": "corrupt_state" })),
        step("state with revision 0 and clockFloor", "restore", json!({ "stateB64": state_b64(&rev0_clock_floor), "expect": "corrupt_state" })),
        step("state with clockFloor beyond indexExpires", "restore", json!({ "stateB64": state_b64(&floor_past_expiry), "expect": "corrupt_state" })),
        step("state with integer 2^53", "restore", json!({ "stateB64": b64(unsafe_int_state), "expect": "corrupt_state" })),
        step("valid persisted pin state", "restore", json!({ "stateB64": state_b64(&pin), "expect": "accept" })),
    ]));

    let sha = sha256_hex("org.example.a".as_bytes());
    let wrong_sha = "0".repeat(64);
    let status = |name: &str, expect: &str| {
        step(
            name,
            "status",
            json!({ "id": "org.example.a", "version": "1.0.0", "sha256": sha, "expect": expect }),
        )
    };
    let fresh = |name: &str, now: String, expect: &str| {
        step(name, "fresh", json!({ "now": now, "expect": expect }))
    };
    let mut future = index_payload(&v1, 2, &ts(3, 3601), &ts(33, 0));
    future.generated_at =
        format_timestamp(parse_timestamp(&ts(2, 0)).unwrap() + Duration::hours(25));
    let mut revoking_other_ver = index_payload(&v1, 2, &ts(2, 120), &ts(32, 0));
    revoking_other_ver.revoked = vec![Revocation {
        id: "org.example.a".into(),
        versions: vec!["0.9.0".into()],
        reason: "old version only".into(),
        revoked_at: ts(2, 120),
    }];
    let mut revoking = index_payload(&v1, 3, &ts(3, 0), &ts(33, 0));
    revoking.revoked = vec![Revocation {
        id: "org.example.a".into(),
        versions: vec!["1.0.0".into()],
        reason: "compromised".into(),
        revoked_at: ts(3, 0),
    }];
    let mut delisting = index_payload(&v1, 4, &ts(4, 0), &ts(34, 0));
    delisting.plugins = vec![plugin("org.example.b")];
    out.push(scenario("expiry, offline use, future dating, revocation", &anchor, vec![
        step("index revision 1", "index", json!({ "documentB64": idx(&i1, &k.cat1), "now": ts(1, 0), "expect": "accept" })),
        fresh("fresh before expiry", ts(29, 0), "true"),
        status("installed plugin allowed", "allowed"),
        step("installed plugin digest mismatch", "status", json!({ "id": "org.example.a", "version": "1.0.0", "sha256": wrong_sha, "expect": "not_listed" })),
        fresh("expired: no new installs", ts(31, 0), "false"),
        fresh("clock rolled back after observing expiry: still expired", ts(20, 0), "false"),
        status("installed plugin keeps working offline", "allowed"),
        step("index dated 25 h ahead of the device clock", "index", json!({ "documentB64": idx(&future, &k.cat1), "now": ts(2, 0), "expect": "future_dated" })),
        step("index revoking only another version leaves 1.0.0 allowed", "index", json!({ "documentB64": idx(&revoking_other_ver, &k.cat1), "now": ts(2, 0), "expect": "accept" })),
        status("1.0.0 stays allowed when only 0.9.0 is revoked", "allowed"),
        step("0.9.0 is revoked", "status", json!({ "id": "org.example.a", "version": "0.9.0", "sha256": sha, "expect": "revoked" })),
        step("index dated 24 h ahead, revoking 1.0.0", "index", json!({ "documentB64": idx(&revoking, &k.cat1), "now": ts(2, 0), "expect": "accept" })),
        fresh("a newer valid index lifts the expiry", ts(20, 0), "true"),
        status("revocation applies without any download", "revoked"),
        step("index delisting the plugin", "index", json!({ "documentB64": idx(&delisting, &k.cat1), "now": ts(5, 0), "expect": "accept" })),
        status("delisted plugin is disabled", "not_listed"),
    ]));

    let (mixed_anchor, forged) = strict_only_forgery(k);
    let diff = torsion_differentials(k);
    out.push(scenario("strict verification", &mixed_anchor, vec![
        step(
            "small-order R accepted by cofactorless verify, rejected by verify_strict",
            "index",
            json!({ "documentB64": b64(forged), "now": ts(1, 0), "expect": "threshold" }),
        ),
        step(
            "mixed-order R (canonical, not small-order): cofactored verification accepts, verify_strict rejects",
            "index",
            json!({ "documentB64": b64(diff.mixed_r), "now": ts(1, 0), "expect": "threshold" }),
        ),
        step(
            "mixed-order key, [k]A keeps a torsion component: cofactored verification accepts, verify_strict rejects",
            "index",
            json!({ "documentB64": b64(diff.torsion_k), "now": ts(1, 0), "expect": "threshold" }),
        ),
        step(
            "mixed-order key whose torsion component vanishes ([k]T = 0): verify_strict accepts",
            "index",
            json!({ "documentB64": b64(diff.valid), "now": ts(1, 0), "expect": "accept" }),
        ),
    ]));
    out
}

/// Index documents signed for the mixed-order catalog key of [`strict_only_forgery`] where
/// cofactored (`[8]([S]B - [k]A - R) = 0`) and cofactorless (dalek `verify_strict`) verification
/// disagree, using only canonical, non-small-order points (plus one both accept).
struct Differentials {
    mixed_r: String,
    torsion_k: String,
    valid: String,
}

fn torsion_differentials(k: &Keys) -> Differentials {
    use curve25519_dalek::constants::{ED25519_BASEPOINT_POINT as B, EIGHT_TORSION};
    use curve25519_dalek::edwards::{CompressedEdwardsY, EdwardsPoint};
    use curve25519_dalek::scalar::Scalar;
    use curve25519_dalek::traits::IsIdentity;
    use sha2::Sha512;
    let a = Scalar::from_bytes_mod_order([9u8; 32]);
    let torsion = EIGHT_TORSION[1];
    let a_point = B * a + torsion;
    let a_bytes = a_point.compress().to_bytes();
    let vk = VerifyingKey::from_bytes(&a_bytes).unwrap();
    let key = key_id(&vk);
    let root = root_payload(
        1,
        vec![
            key_entry(&k.root1, Role::Root, None),
            KeyEntry {
                key_id: key.clone(),
                alg: "ed25519".into(),
                public_key: b64(a_bytes),
                role: Role::Catalog,
                label: Some("mixed-order".into()),
            },
        ],
        vec![],
    );
    // A cofactored verifier (e.g. BouncyCastle's rfc8032 verify, RFC 8032 §5.1.7 with the cofactor).
    let cofactored = |msg: &[u8], sig: &[u8; 64]| -> bool {
        let Some(r) = CompressedEdwardsY(sig[..32].try_into().unwrap()).decompress() else {
            return false;
        };
        let s: Option<Scalar> = Scalar::from_canonical_bytes(sig[32..].try_into().unwrap()).into();
        let Some(s) = s else { return false };
        let h = Sha512::new()
            .chain_update(&sig[..32])
            .chain_update(a_bytes)
            .chain_update(msg)
            .finalize();
        let kk = Scalar::from_bytes_mod_order_wide(&h.into());
        (B * s - a_point * kk - r).mul_by_cofactor().is_identity()
    };
    // Searches deterministic (generatedAt, nonce) variants for a signature whose R is `r_of(nonce)`.
    let find = |label: &str, r_of: &dyn Fn(Scalar) -> EdwardsPoint, want_strict: bool| -> String {
        for variant in 0..4096i64 {
            let p = index_payload(&root, 1, &ts(0, 600 + variant), &ts(30, 0));
            let msg = signing_message(INDEX_DOMAIN_PREFIX, &p).unwrap();
            let nonce = Scalar::from_bytes_mod_order(
                Sha512::new()
                    .chain_update(label)
                    .chain_update(variant.to_le_bytes())
                    .finalize()[..32]
                    .try_into()
                    .unwrap(),
            );
            let r = r_of(nonce);
            let r_bytes = r.compress().to_bytes();
            let h = Sha512::new()
                .chain_update(r_bytes)
                .chain_update(a_bytes)
                .chain_update(&msg)
                .finalize();
            let kk = Scalar::from_bytes_mod_order_wide(&h.into());
            let mut raw = [0u8; 64];
            raw[..32].copy_from_slice(&r_bytes);
            raw[32..].copy_from_slice((nonce + kk * a).as_bytes());
            let sig = Signature::from_bytes(&raw);
            let strict = vk.verify_strict(&msg, &sig).is_ok();
            if r.is_small_order() || strict != want_strict || !cofactored(&msg, &raw) {
                continue;
            }
            let doc = SignedDocument {
                signed: &p,
                signatures: vec![SignatureEntry {
                    key_id: key.clone(),
                    alg: "ed25519".into(),
                    sig: b64(raw),
                }],
            };
            return serde_json::to_string(&doc).unwrap();
        }
        panic!("no differential vector found for {label}");
    };
    Differentials {
        mixed_r: find("mixed-r", &|n| B * n + EIGHT_TORSION[2], false),
        torsion_k: find("torsion-k", &|n| B * n, false),
        valid: find("valid", &|n| B * n, true),
    }
}

pub fn generate() -> Value {
    let k = keys();
    let mut key_list = Map::new();
    for (name, key) in [
        ("root1", &k.root1),
        ("root2", &k.root2),
        ("root3", &k.root3),
        ("catalog1", &k.cat1),
        ("catalog2", &k.cat2),
        ("rogue", &k.rogue),
    ] {
        key_list.insert(
            name.into(),
            json!({
                "seedB64": b64(key.to_bytes()),
                "keyId": key_id(&key.verifying_key()),
                "publicKey": b64(key.verifying_key().to_bytes()),
            }),
        );
    }
    json!({
        "format": "vehicoule-catalog-vectors-v1",
        "note": "Generated by `vehicoule-catalog gen-test-vectors`. Public TEST keys only. Every verifier (Rust, Kotlin) must reproduce each verdict; error codes are the stable `code` strings. Documents are base64 so invalid encodings can be represented. Scenario ops: root (one transition), roots (advance over published roots), index (verify at `now`), restart (persist state as JSON and restore it), restore (restore the given state; on corrupt_state reset to the anchor), fresh (observe `now`, then may the index authorize new installs?), status (install decision for id/version/sha256). Accepted steps advance the state; rejected steps leave it unchanged.",
        "keys": key_list,
        "canonicalJson": canonical_cases(),
        "rootDocuments": document_cases(&k),
        "scenarios": scenarios(&k),
    })
}

fn bytes_of(v: &Value, field: &str) -> Result<Vec<u8>, String> {
    B64.decode(v[field].as_str().ok_or(format!("missing {field}"))?)
        .map_err(|e| e.to_string())
}

/// Verdict of a state transition; on success the state advances.
fn verdict_into(r: Result<TrustState, VerifyError>, state: &mut TrustState) -> String {
    match r {
        Ok(s) => {
            *state = s;
            "accept".into()
        }
        Err(e) => e.code.to_string(),
    }
}

fn verdict<T>(r: &Result<T, VerifyError>) -> &str {
    match r {
        Ok(_) => "accept",
        Err(e) => e.code,
    }
}

/// Executes every vector; returns the number of checks or the first mismatch.
pub fn run(vectors: &Value) -> Result<usize, String> {
    let mut n = 0;
    let fail = |name: &str, want: &str, got: String| {
        Err(format!("vector {name:?}: expected {want}, got {got}"))
    };
    for c in vectors["canonicalJson"].as_array().ok_or("canonicalJson")? {
        let name = c["name"].as_str().unwrap_or("?");
        let want = c["expect"].as_str().unwrap_or("?");
        let got = parse_strict_value(&bytes_of(c, "inputB64")?).and_then(|v| canonical_json(&v));
        let got = match got {
            Ok(s) => s,
            Err(e) => e.code.to_string(),
        };
        if got != want {
            return fail(name, want, got);
        }
        n += 1;
    }
    for c in vectors["rootDocuments"].as_array().ok_or("rootDocuments")? {
        let name = c["name"].as_str().unwrap_or("?");
        let want = c["expect"].as_str().unwrap_or("?");
        let doc = bytes_of(c, "documentB64")?;
        let r = TrustState::from_anchor(&doc, CHANNEL);
        if verdict(&r) != want {
            return fail(name, want, format!("{r:?}"));
        }
        if let Ok(state) = r {
            let canon =
                signing_message(KEYS_DOMAIN_PREFIX, &state.root).map_err(|e| e.to_string())?;
            if c["digest"].as_str() != Some(state.root_digest.as_str())
                || bytes_of(c, "canonicalB64")? != canon[KEYS_DOMAIN_PREFIX.len()..]
            {
                return fail(
                    name,
                    "matching canonical bytes and digest",
                    state.root_digest,
                );
            }
        }
        n += 1;
    }
    for s in vectors["scenarios"].as_array().ok_or("scenarios")? {
        let sname = s["name"].as_str().unwrap_or("?");
        let anchor = bytes_of(s, "anchorB64")?;
        let channel = s["channel"].as_str().unwrap_or("");
        let pin = TrustState::from_anchor(&anchor, channel)
            .map_err(|e| format!("scenario {sname:?}: anchor rejected: {e}"))?;
        let mut state = pin.clone();
        for step in s["steps"].as_array().ok_or("steps")? {
            let name = format!("{sname} / {}", step["name"].as_str().unwrap_or("?"));
            let want = step["expect"].as_str().unwrap_or("?");
            let now =
                || parse_timestamp(step["now"].as_str().unwrap_or("")).map_err(|e| e.to_string());
            let got: String = match step["op"].as_str() {
                Some("root") => verdict_into(
                    state.update_root(&bytes_of(step, "documentB64")?),
                    &mut state,
                ),
                Some("roots") => {
                    let docs: Vec<Vec<u8>> = step["documentsB64"]
                        .as_array()
                        .ok_or("documentsB64")?
                        .iter()
                        .map(|d| {
                            B64.decode(d.as_str().unwrap_or(""))
                                .map_err(|e| e.to_string())
                        })
                        .collect::<Result<_, _>>()?;
                    let refs: Vec<&[u8]> = docs.iter().map(Vec::as_slice).collect();
                    verdict_into(state.advance_roots(&refs), &mut state)
                }
                Some("index") => verdict_into(
                    verify_index(&state, &bytes_of(step, "documentB64")?, now()?).map(|(s, _)| s),
                    &mut state,
                ),
                Some("restart") => {
                    let saved = serde_json::to_vec(&state).map_err(|e| e.to_string())?;
                    verdict_into(TrustState::restore(&saved, &anchor, channel), &mut state)
                }
                Some("restore") => {
                    let r = TrustState::restore(&bytes_of(step, "stateB64")?, &anchor, channel);
                    if r.is_err() {
                        state = pin.clone(); // corrupted state: reset to the pin
                    }
                    verdict_into(r, &mut state)
                }
                Some("fresh") => {
                    state = state.observe(now()?).map_err(|e| e.to_string())?;
                    state
                        .index_is_fresh(now()?)
                        .map_err(|e| e.to_string())?
                        .to_string()
                }
                Some("status") => match state.install_status(
                    step["id"].as_str().unwrap_or(""),
                    step["version"].as_str().unwrap_or(""),
                    step["sha256"].as_str().unwrap_or(""),
                ) {
                    InstallStatus::Allowed => "allowed".into(),
                    InstallStatus::Revoked { .. } => "revoked".into(),
                    InstallStatus::NotListed => "not_listed".into(),
                },
                other => return Err(format!("unknown op {other:?}")),
            };
            if got != want {
                return fail(&name, want, got);
            }
            n += 1;
        }
    }
    Ok(n)
}
