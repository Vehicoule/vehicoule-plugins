#!/usr/bin/env python3
"""Self-contained Draft 2020-12 JSON Schema validator for Vehicoule Plugin Contract v1.

Validates:
1. Meta-schema integrity of every file in `contract/schemas/*.json` (keywords, types, regexes).
2. Full `$ref` resolution (local and cross-file JSON Pointers, with cycle detection).
3. Real repository manifests, signed catalog documents, and representative Contract 1.0/1.1
   request/response envelopes against the schemas.
4. Negative samples to ensure schema validation is non-vacuous.

Requires only Python 3 standard library so it runs identically in CI and the Nix devShell.
"""

from __future__ import annotations

import datetime
import json
import pathlib
import re
import sys
import urllib.parse
from typing import Any

DRAFT_2020_12 = "https://json-schema.org/draft/2020-12/schema"
VALID_TYPES = {"null", "boolean", "object", "array", "number", "integer", "string"}
SUPPORTED_FORMATS = {"date-time", "uri"}
RFC3339_RE = re.compile(
    r"^\d{4}-\d{2}-\d{2}[Tt]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2})\Z",
    re.ASCII,
)


def _compile_ecma_pattern(pattern: str) -> re.Pattern[str]:
    """Compile a JSON Schema regex pattern with ASCII semantics and strict end-of-string `$`."""
    # In Python regex, `$` matches before a trailing newline; ECMA-262 `$` matches only at end-of-string.
    rewritten: list[str] = []
    in_class = False
    i = 0
    while i < len(pattern):
        ch = pattern[i]
        if ch == "\\" and i + 1 < len(pattern):
            rewritten.append(pattern[i : i + 2])
            i += 2
            continue
        if ch == "[":
            in_class = True
            rewritten.append(ch)
        elif ch == "]":
            in_class = False
            rewritten.append(ch)
        elif ch == "$" and not in_class:
            rewritten.append(r"\Z")
        else:
            rewritten.append(ch)
        i += 1
    return re.compile("".join(rewritten), re.ASCII)
ALLOWED_SCHEMA_KEYWORDS = {
    "$schema",
    "$id",
    "$defs",
    "$ref",
    "$comment",
    "title",
    "description",
    "default",
    "type",
    "const",
    "enum",
    "pattern",
    "format",
    "minLength",
    "maxLength",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "minItems",
    "maxItems",
    "uniqueItems",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
}


class SchemaStore:
    def __init__(self, schema_dir: pathlib.Path) -> None:
        self.by_name: dict[str, dict[str, Any]] = {}
        self.by_id: dict[str, str] = {}
        for path in sorted(schema_dir.glob("*.json")):
            with path.open("r", encoding="utf-8") as f:
                doc = json.load(f)
            if not isinstance(doc, dict):
                raise ValueError(f"{path}: root must be a JSON object")
            if doc.get("$schema") != DRAFT_2020_12:
                raise ValueError(f"{path}: $schema must be {DRAFT_2020_12!r}")
            schema_id = doc.get("$id")
            if not isinstance(schema_id, str) or not schema_id.startswith("https://"):
                raise ValueError(f"{path}: missing or invalid $id")
            if schema_id in self.by_id:
                raise ValueError(f"{path}: duplicate $id {schema_id!r}")
            self.by_name[path.name] = doc
            self.by_id[schema_id] = path.name
        if not self.by_name:
            raise ValueError(f"no schemas found in {schema_dir}")

    def resolve_ref(self, current_file: str, ref: str) -> tuple[str, Any]:
        if "#" in ref:
            target, fragment = ref.split("#", 1)
        else:
            target, fragment = ref, ""

        if target == "":
            target_file = current_file
        elif target in self.by_name:
            target_file = target
        elif target in self.by_id:
            target_file = self.by_id[target]
        else:
            raise ValueError(f"{current_file}: unresolved $ref target {ref!r}")

        node: Any = self.by_name[target_file]
        if fragment:
            if not fragment.startswith("/"):
                raise ValueError(f"{current_file}: unsupported $ref fragment {ref!r}")
            for raw_seg in fragment[1:].split("/"):
                seg = raw_seg.replace("~1", "/").replace("~0", "~")
                if isinstance(node, dict) and seg in node:
                    node = node[seg]
                elif isinstance(node, list) and seg.isdigit() and int(seg) < len(node):
                    node = node[int(seg)]
                else:
                    raise ValueError(f"{current_file}: broken JSON pointer in $ref {ref!r}")
        return target_file, node

    def check_all_schemas(self) -> int:
        ref_count = 0
        for name, doc in self.by_name.items():
            ref_count += self._check_schema_node(name, doc, f"{name}#", set())
        return ref_count

    def _check_schema_node(
        self,
        current_file: str,
        node: Any,
        location: str,
        active_refs: set[tuple[str, str]],
    ) -> int:
        if isinstance(node, bool):
            return 0
        if not isinstance(node, dict):
            raise ValueError(f"{location}: schema must be an object or boolean")

        ref_count = 0
        unknown = set(node.keys()) - ALLOWED_SCHEMA_KEYWORDS
        if unknown:
            raise ValueError(f"{location}: unknown schema keywords {sorted(unknown)}")

        if "$ref" in node:
            ref = node["$ref"]
            if not isinstance(ref, str) or not ref:
                raise ValueError(f"{location}: $ref must be a non-empty string")
            key = (current_file, ref)
            if key in active_refs:
                raise ValueError(f"{location}: cyclic $ref {ref!r}")
            target_file, target_node = self.resolve_ref(current_file, ref)
            ref_count += 1
            if not isinstance(target_node, (dict, bool)):
                raise ValueError(f"{location}: $ref {ref!r} does not target a schema")
            # Validate target reachability without infinite recursion.
            self._check_schema_node(target_file, target_node, f"{target_file}({ref})", active_refs | {key})

        if "type" in node:
            t = node["type"]
            if isinstance(t, str):
                if t not in VALID_TYPES:
                    raise ValueError(f"{location}: invalid type {t!r}")
            elif isinstance(t, list) and t and all(isinstance(x, str) and x in VALID_TYPES for x in t):
                pass
            else:
                raise ValueError(f"{location}: invalid type specification {t!r}")

        if "pattern" in node:
            if not isinstance(node["pattern"], str):
                raise ValueError(f"{location}: pattern must be a string")
            try:
                _compile_ecma_pattern(node["pattern"])
            except re.error as exc:
                raise ValueError(f"{location}: invalid regex pattern {node['pattern']!r}: {exc}") from exc

        if "format" in node:
            fmt = node["format"]
            if not isinstance(fmt, str) or fmt not in SUPPORTED_FORMATS:
                raise ValueError(f"{location}: unsupported format {fmt!r}")

        for int_kw in ("minLength", "maxLength", "minItems", "maxItems"):
            if int_kw in node:
                val = node[int_kw]
                if isinstance(val, bool) or not isinstance(val, int) or val < 0:
                    raise ValueError(f"{location}: {int_kw} must be a non-negative integer")

        for num_kw in ("minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"):
            if num_kw in node:
                val = node[num_kw]
                if isinstance(val, bool) or not isinstance(val, (int, float)):
                    raise ValueError(f"{location}: {num_kw} must be a number")

        if "required" in node:
            req = node["required"]
            if not isinstance(req, list) or not all(isinstance(x, str) for x in req):
                raise ValueError(f"{location}: required must be an array of strings")

        if "enum" in node:
            if not isinstance(node["enum"], list) or not node["enum"]:
                raise ValueError(f"{location}: enum must be a non-empty array")

        if "uniqueItems" in node and not isinstance(node["uniqueItems"], bool):
            raise ValueError(f"{location}: uniqueItems must be a boolean")

        for map_kw in ("$defs", "properties"):
            if map_kw in node:
                mapping = node[map_kw]
                if not isinstance(mapping, dict):
                    raise ValueError(f"{location}: {map_kw} must be an object")
                for k, v in mapping.items():
                    ref_count += self._check_schema_node(current_file, v, f"{location}/{map_kw}/{k}", active_refs)

        for sub_kw in ("items", "additionalProperties", "not", "if", "then", "else"):
            if sub_kw in node:
                ref_count += self._check_schema_node(current_file, node[sub_kw], f"{location}/{sub_kw}", active_refs)

        for list_kw in ("allOf", "anyOf", "oneOf"):
            if list_kw in node:
                subs = node[list_kw]
                if not isinstance(subs, list) or not subs:
                    raise ValueError(f"{location}: {list_kw} must be a non-empty array")
                for idx, sub in enumerate(subs):
                    ref_count += self._check_schema_node(current_file, sub, f"{location}/{list_kw}[{idx}]", active_refs)

        return ref_count

    def validate(self, schema_ref: str, instance: Any) -> list[str]:
        target_file, schema = self.resolve_ref("", schema_ref)
        return self._validate_node(target_file, schema, instance, "$")

    def _validate_node(self, current_file: str, schema: Any, instance: Any, path: str) -> list[str]:
        if schema is True:
            return []
        if schema is False:
            return [f"{path}: disallowed by false schema"]

        errors: list[str] = []

        if "$ref" in schema:
            target_file, target_schema = self.resolve_ref(current_file, schema["$ref"])
            errors.extend(self._validate_node(target_file, target_schema, instance, path))

        if "type" in schema:
            expected = schema["type"]
            allowed = [expected] if isinstance(expected, str) else expected
            if not any(_matches_type(instance, t) for t in allowed):
                errors.append(f"{path}: expected type {expected!r}, got {type(instance).__name__}")
                return errors

        if "const" in schema:
            if not _json_equal(instance, schema["const"]):
                errors.append(f"{path}: expected const {schema['const']!r}, got {instance!r}")

        if "enum" in schema:
            if not any(_json_equal(instance, opt) for opt in schema["enum"]):
                errors.append(f"{path}: value {instance!r} not in enum {schema['enum']!r}")

        if isinstance(instance, str):
            if "minLength" in schema and len(instance) < schema["minLength"]:
                errors.append(f"{path}: string shorter than minLength {schema['minLength']}")
            if "maxLength" in schema and len(instance) > schema["maxLength"]:
                errors.append(f"{path}: string longer than maxLength {schema['maxLength']}")
            if "pattern" in schema and _compile_ecma_pattern(schema["pattern"]).search(instance) is None:
                errors.append(f"{path}: {instance!r} does not match pattern {schema['pattern']!r}")
            if "format" in schema:
                fmt = schema["format"]
                if fmt == "date-time":
                    if not _is_rfc3339(instance):
                        errors.append(f"{path}: {instance!r} is not a valid date-time")
                elif fmt == "uri":
                    if not _is_uri(instance):
                        errors.append(f"{path}: {instance!r} is not a valid uri")
                else:
                    raise ValueError(f"{path}: unsupported schema format {fmt!r}")

        if isinstance(instance, (int, float)) and not isinstance(instance, bool):
            if "minimum" in schema and instance < schema["minimum"]:
                errors.append(f"{path}: {instance} < minimum {schema['minimum']}")
            if "maximum" in schema and instance > schema["maximum"]:
                errors.append(f"{path}: {instance} > maximum {schema['maximum']}")
            if "exclusiveMinimum" in schema and instance <= schema["exclusiveMinimum"]:
                errors.append(f"{path}: {instance} <= exclusiveMinimum {schema['exclusiveMinimum']}")
            if "exclusiveMaximum" in schema and instance >= schema["exclusiveMaximum"]:
                errors.append(f"{path}: {instance} >= exclusiveMaximum {schema['exclusiveMaximum']}")

        if isinstance(instance, list):
            if "minItems" in schema and len(instance) < schema["minItems"]:
                errors.append(f"{path}: array shorter than minItems {schema['minItems']}")
            if "maxItems" in schema and len(instance) > schema["maxItems"]:
                errors.append(f"{path}: array longer than maxItems {schema['maxItems']}")
            if schema.get("uniqueItems"):
                encoded = [json.dumps(item, sort_keys=True) for item in instance]
                if len(set(encoded)) != len(encoded):
                    errors.append(f"{path}: array items must be unique")
            if "items" in schema:
                for idx, item in enumerate(instance):
                    errors.extend(self._validate_node(current_file, schema["items"], item, f"{path}[{idx}]"))

        if isinstance(instance, dict):
            for req in schema.get("required", []):
                if req not in instance:
                    errors.append(f"{path}: missing required property {req!r}")
            props = schema.get("properties", {})
            for key, val in instance.items():
                if key in props:
                    errors.extend(self._validate_node(current_file, props[key], val, f"{path}.{key}"))
                elif "additionalProperties" in schema:
                    add = schema["additionalProperties"]
                    if add is False:
                        errors.append(f"{path}: unexpected additional property {key!r}")
                    elif isinstance(add, dict):
                        errors.extend(self._validate_node(current_file, add, val, f"{path}.{key}"))

        if "allOf" in schema:
            for sub in schema["allOf"]:
                errors.extend(self._validate_node(current_file, sub, instance, path))

        if "anyOf" in schema:
            if not any(not self._validate_node(current_file, sub, instance, path) for sub in schema["anyOf"]):
                errors.append(f"{path}: value did not satisfy anyOf")

        if "oneOf" in schema:
            matches = sum(1 for sub in schema["oneOf"] if not self._validate_node(current_file, sub, instance, path))
            if matches != 1:
                errors.append(f"{path}: value matched {matches} branches of oneOf (expected 1)")

        if "not" in schema:
            if not self._validate_node(current_file, schema["not"], instance, path):
                errors.append(f"{path}: value matched forbidden 'not' schema")

        if "if" in schema:
            if not self._validate_node(current_file, schema["if"], instance, path):
                if "then" in schema:
                    errors.extend(self._validate_node(current_file, schema["then"], instance, path))
            elif "else" in schema:
                errors.extend(self._validate_node(current_file, schema["else"], instance, path))

        return errors


def _matches_type(value: Any, typ: str) -> bool:
    if typ == "null":
        return value is None
    if typ == "boolean":
        return isinstance(value, bool)
    if typ == "integer":
        return isinstance(value, int) and not isinstance(value, bool)
    if typ == "number":
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    if typ == "string":
        return isinstance(value, str)
    if typ == "array":
        return isinstance(value, list)
    if typ == "object":
        return isinstance(value, dict)
    return False


def _json_equal(a: Any, b: Any) -> bool:
    if isinstance(a, bool) != isinstance(b, bool):
        return False
    return a == b


def _is_rfc3339(value: str) -> bool:
    if RFC3339_RE.match(value) is None:
        return False
    try:
        dt = datetime.datetime.fromisoformat(value.replace("Z", "+00:00").replace("z", "+00:00"))
        return dt.tzinfo is not None
    except ValueError:
        return False


def _is_uri(value: str) -> bool:
    if any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value):
        return False
    parsed = urllib.parse.urlsplit(value)
    return bool(parsed.scheme) and bool(parsed.netloc or parsed.path)


def assert_valid(store: SchemaStore, schema_ref: str, instance: Any, label: str) -> None:
    errs = store.validate(schema_ref, instance)
    if errs:
        joined = "\n  ".join(errs)
        raise AssertionError(f"{label} failed {schema_ref}:\n  {joined}")


def assert_invalid(store: SchemaStore, schema_ref: str, instance: Any, label: str) -> None:
    errs = store.validate(schema_ref, instance)
    if not errs:
        raise AssertionError(f"{label} unexpectedly passed {schema_ref}")


def main() -> int:
    repo_root = pathlib.Path(__file__).resolve().parent.parent
    store = SchemaStore(repo_root / "contract" / "schemas")
    ref_count = store.check_all_schemas()

    # 1. Validate checked-in plugin manifests and signed catalog documents.
    checked = 0
    manifest_paths = sorted((repo_root / "plugins").glob("*/manifest.json"))
    if not manifest_paths:
        raise AssertionError("expected at least one plugins/*/manifest.json")
    for manifest_path in manifest_paths:
        assert_valid(
            store,
            "manifest.schema.json",
            json.loads(manifest_path.read_text(encoding="utf-8")),
            str(manifest_path.relative_to(repo_root)),
        )
        checked += 1

    keys_paths = [
        repo_root / "catalog" / "trust-anchor.json",
        repo_root / "catalog" / "keys.json",
        *sorted((repo_root / "catalog" / "root").glob("*.keys.json")),
    ]
    for keys_path in keys_paths:
        assert_valid(
            store,
            "catalog-keys.schema.json",
            json.loads(keys_path.read_text(encoding="utf-8")),
            str(keys_path.relative_to(repo_root)),
        )
        checked += 1

    index_path = repo_root / "catalog" / "index.json"
    index_doc = json.loads(index_path.read_text(encoding="utf-8"))
    assert_valid(store, "catalog-index.schema.json", index_doc, "catalog/index.json")
    checked += 1

    # 2. Validate representative InvokeRequest envelopes for all 11 Contract v1.1 methods.
    request_samples = [
        {"contractVersion": "1.0", "method": "manifest", "params": {}},
        {"contractVersion": "1.0", "method": "search", "params": {"query": "Queen", "universe": "music", "kind": "track", "limit": 5}},
        {"contractVersion": "1.0", "method": "candidates", "params": {"title": "Bohemian Rhapsody", "artists": ["Queen"], "limit": 10}},
        {"contractVersion": "1.0", "method": "resolve", "params": {"providerId": "BSTsnWoslP4"}},
        {"contractVersion": "1.0", "method": "lyrics", "params": {"title": "Bohemian Rhapsody", "artists": ["Queen"], "durationMs": 354000}},
        {"contractVersion": "1.0", "method": "lyricsSearch", "params": {"lyricQuery": "caught in a landslide", "limit": 5}},
        {"contractVersion": "1.0", "method": "warmUp", "params": {}},
        {"contractVersion": "1.1", "method": "catalogHome", "params": {"universe": "music"}},
        {"contractVersion": "1.1", "method": "catalogAlbum", "params": {"providerId": "MPREb_ram123456"}},
        {"contractVersion": "1.1", "method": "catalogArtist", "params": {"providerId": "UC_kRDKYrUlrbtrSiyu5Tflg"}},
        {"contractVersion": "1.1", "method": "catalogPlaylist", "params": {"providerId": "PL1234567890"}},
    ]
    for sample in request_samples:
        assert_valid(store, "invoke-request.schema.json", sample, f"request:{sample['method']}")
        checked += 1

    # 3. Validate representative InvokeResponse envelopes and method outputs.
    response_samples = [
        {"contractVersion": "1.1", "ok": True, "result": {"shelves": []}},
        {
            "contractVersion": "1.0",
            "ok": False,
            "error": {
                "code": "rate_limited",
                "message": "Upstream rate limit exceeded",
                "retryAfterMs": 30000,
                "providerCode": "HTTP_429",
                "retryable": True,
            },
        },
    ]
    for idx, sample in enumerate(response_samples):
        assert_valid(store, "invoke-response.schema.json", sample, f"response:{idx}")
        checked += 1

    output_samples = [
        (
            "candidates.schema.json#/$defs/output",
            {
                "candidates": [
                    {
                        "providerId": "BSTsnWoslP4",
                        "title": "Bohemian Rhapsody",
                        "artists": ["Queen"],
                        "artworkUrl": "https://lh3.googleusercontent.com/queen=w544-h544-l90-rj",
                        "editionHints": {"live": False},
                    }
                ]
            },
        ),
        (
            "resolve.schema.json#/$defs/output",
            {
                "providerId": "BSTsnWoslP4",
                "streams": [{"url": "https://rr1.googlevideo.com/videoplayback", "mime": "audio/webm", "codec": "opus"}],
            },
        ),
        (
            "search.schema.json#/$defs/output",
            {
                "query": "Queen Bohemian Rhapsody",
                "items": [
                    {
                        "providerId": "BSTsnWoslP4",
                        "kind": "track",
                        "title": "Bohemian Rhapsody",
                        "artists": ["Queen"],
                        "artworkUrl": "https://lh3.googleusercontent.com/queen=w544-h544-l90-rj",
                    }
                ],
            },
        ),
        (
            "lyrics.schema.json#/$defs/output",
            {
                "providerId": "lrclib:1234",
                "trackName": "Bohemian Rhapsody",
                "artistName": "Queen",
                "instrumental": False,
                "syncedLyrics": "[00:00.00] Is this the real life?",
            },
        ),
        (
            "lyrics-search.schema.json#/$defs/output",
            {
                "query": "caught in a landslide",
                "candidates": [
                    {
                        "providerId": "BSTsnWoslP4",
                        "title": "Bohemian Rhapsody",
                        "artists": ["Queen"],
                        "editionHints": {},
                    }
                ],
            },
        ),
        ("warm-up.schema.json#/$defs/output", {"warmed": True, "cached": False}),
        (
            "catalog.schema.json#/$defs/homeOutput",
            {
                "shelves": [
                    {
                        "title": "Featured picks",
                        "items": [
                            {
                                "providerId": "MPREb_ram123456",
                                "kind": "album",
                                "title": "Random Access Memories",
                                "artworkUrl": "https://lh3.googleusercontent.com/ram=w544-h544-l90-rj",
                            }
                        ],
                    }
                ]
            },
        ),
        (
            "catalog.schema.json#/$defs/albumOutput",
            {
                "providerId": "MPREb_ram123456",
                "title": "Random Access Memories",
                "artists": ["Daft Punk"],
                "tracks": [{"providerId": "IluRBvnYMoY", "title": "Give Life Back to Music", "artists": ["Daft Punk"]}],
            },
        ),
        (
            "catalog.schema.json#/$defs/artistOutput",
            {
                "providerId": "UC_kRDKYrUlrbtrSiyu5Tflg",
                "name": "Daft Punk",
                "topTracks": [],
                "shelves": [],
            },
        ),
        (
            "catalog.schema.json#/$defs/playlistOutput",
            {
                "providerId": "PL1234567890",
                "title": "Late Night Synth",
                "tracks": [],
            },
        ),
    ]
    for schema_ref, sample in output_samples:
        assert_valid(store, schema_ref, sample, f"output:{schema_ref}")
        checked += 1

    # 4. Negative checks: verify validator catches real contract violations.
    bad_index = json.loads(json.dumps(index_doc))
    bad_index["unexpectedTopLevel"] = True
    assert_invalid(store, "catalog-index.schema.json", bad_index, "closed-index-extra-field")
    assert_invalid(
        store,
        "invoke-request.schema.json",
        {"contractVersion": "1.00", "method": "manifest", "params": {}},
        "non-canonical-contract-version",
    )
    assert_invalid(
        store,
        "invoke-request.schema.json",
        {"contractVersion": "1.1", "method": "catalogAlbum", "params": {}},
        "missing-album-provider-id",
    )
    assert_invalid(
        store,
        "invoke-request.schema.json",
        {"contractVersion": "1.0\n", "method": "manifest", "params": {}},
        "trailing-newline-contract-version",
    )
    bad_keys = json.loads((repo_root / "catalog" / "keys.json").read_text(encoding="utf-8"))
    bad_keys["signed"]["expires"] = "2027-01-01T00:00:00"
    assert_invalid(store, "catalog-keys.schema.json", bad_keys, "naive-datetime-without-tz")
    assert_invalid(
        store,
        "invoke-response.schema.json",
        {"contractVersion": "1.0", "ok": False},
        "error-response-missing-error",
    )
    checked += 6

    print(
        f"validate-schemas: {len(store.by_name)} schemas, {ref_count} $ref checks, "
        f"{checked} document validations passed"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
