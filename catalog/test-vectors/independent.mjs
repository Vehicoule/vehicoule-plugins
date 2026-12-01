// Independent oracle for the canonical JSON profile v1 and catalog signatures.
// Written without the Rust code: its own canonicalizer (UTF-8 byte key order, JSON.stringify
// string escaping) and Node's Ed25519. Output: independent.json, checked by `cargo test`.
// Run: node catalog/test-vectors/independent.mjs  (inside the nix devShell)
import { createHash, createPrivateKey, createPublicKey, sign } from 'node:crypto';
import { writeFileSync } from 'node:fs';

function canon(v) {
  if (v === null) throw new Error('null not allowed');
  if (typeof v === 'boolean') return String(v);
  if (typeof v === 'number') {
    if (!Number.isSafeInteger(v) || Object.is(v, -0)) throw new Error('integer profile');
    return String(v);
  }
  if (typeof v === 'string') return JSON.stringify(v);
  if (Array.isArray(v)) return '[' + v.map(canon).join(',') + ']';
  const keys = Object.keys(v).sort((a, b) => Buffer.compare(Buffer.from(a, 'utf8'), Buffer.from(b, 'utf8')));
  return '{' + keys.map((k) => JSON.stringify(k) + ':' + canon(v[k])).join(',') + '}';
}

const sha256 = (b) => createHash('sha256').update(b).digest('hex');
const key = (seedByte) => {
  const priv = createPrivateKey({
    key: Buffer.concat([Buffer.from('302e020100300506032b657004220420', 'hex'), Buffer.alloc(32, seedByte)]),
    format: 'der', type: 'pkcs8',
  });
  const pub = createPublicKey(priv).export({ format: 'der', type: 'spki' }).subarray(-32);
  return { priv, pub, keyId: sha256(pub).slice(0, 16), b64: pub.toString('base64') };
};
const root1 = key(1), cat1 = key(4);

function signed(prefix, payload, k) {
  const canonical = Buffer.from(canon(payload), 'utf8');
  const msg = Buffer.concat([Buffer.from(prefix, 'utf8'), canonical]);
  const sig = sign(null, msg, k.priv).toString('base64');
  const doc = { signatures: [{ sig, alg: 'ed25519', keyId: k.keyId }], signed: payload };
  return { document: Buffer.from(JSON.stringify(doc, null, 1), 'utf8'), canonical, digest: sha256(msg), sig };
}

const root = {
  type: 'keys', schemaVersion: 1, repository: 'vehicoule-test', version: 1, expires: '2031-01-01T00:00:00Z',
  keys: [
    { keyId: root1.keyId, alg: 'ed25519', publicKey: root1.b64, role: 'root', label: 'Café \u{1F3B5}   / "q" \\' },
    { keyId: cat1.keyId, alg: 'ed25519', publicKey: cat1.b64, role: 'catalog' },
  ],
  revokedKeyIds: [],
};
const r = signed('vehicoule-catalog-keys-v1\n', root, root1);
const index = {
  type: 'index', schemaVersion: 1, repository: 'vehicoule-test', channel: 'team', revision: 1,
  generatedAt: '2030-01-01T00:00:00Z', expires: '2030-01-31T00:00:00Z', keysVersion: 1, keysDigest: r.digest,
  plugins: [{
    id: 'org.example.a', name: 'Test über Plugin', version: '1.0.0', contractVersion: '1.0', minHostVersion: '0.1.0',
    universes: ['music'], capabilities: ['lyrics'], allowlist: ['example.org', '*.example.net'],
    requiredHostImports: ['extism:host/env/alloc'], sha256: sha256('org.example.a'), size: 1234,
    url: 'dist/org.example.a-1.0.0.wasm',
  }],
  revoked: [],
};
const i = signed('vehicoule-catalog-index-v1\n', index, cat1);
const out = {
  note: 'Computed by independent.mjs (Node canonicalizer + Node Ed25519), not by the Rust code. Test seeds: root [1;32], catalog [4;32].',
  root: { documentB64: r.document.toString('base64'), canonicalB64: r.canonical.toString('base64'), digest: r.digest, sig: r.sig },
  index: { documentB64: i.document.toString('base64'), canonicalB64: i.canonical.toString('base64'), digest: i.digest, sig: i.sig },
};
writeFileSync(new URL('./independent.json', import.meta.url), JSON.stringify(out, null, 2) + '\n');
console.log('wrote independent.json', r.digest, i.digest);
