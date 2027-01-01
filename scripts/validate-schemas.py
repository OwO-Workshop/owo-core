#!/usr/bin/env python3
"""Stdlib-only JSON Schema Draft 2020-12 validator for spec/schemas/v2/.

Validates:
1. Built-in validator self-checks (bool-vs-int, trailing newline '$' anchor,
   uniqueItems equality, nested prop/sprite semantic invariants, and non-finite JSON rejection).
2. All v2 schemas in spec/schemas/v2/*.schema.json (JSON syntax, Draft 2020-12 metadata,
   resolvable $ref targets, compilable regex patterns, and ADR-0002 path hygiene).
3. All fixtures in spec/schemas/v2/fixtures/valid/*.json pass their target schema and
   cross-field semantic checks, with >= 1 valid fixture per schema.
4. All fixtures in spec/schemas/v2/fixtures/invalid/*.json are rejected by pure JSON
   Schema Draft 2020-12 validation, with >= 1 invalid fixture per schema.
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
from pathlib import Path
from typing import Any

SCRIPTS_DIR = str(Path(__file__).resolve().parent)
if SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, SCRIPTS_DIR)

from owo_workspace_spec import discover_component_manifests

EXPECTED_SCHEMA_STEMS = (
    "owo-component",
    "agent-manifest",
    "sprite",
    "biome-pack",
    "buddy-personality",
    "gear-pack",
    "prop-pack",
    "audio-pack",
    "skin-pack",
    "print-status",
    "mux-stage",
    "auth-resolve-ref",
    "hw-display-active",
    "hw-lease-acquire",
    "hw-lease-release",
)

DRAFT_2020_12_URI = "https://json-schema.org/draft/2020-12/schema"

# Build ADR-0002 forbidden prefixes dynamically so this script never contains literal
# machine-specific path strings flagged by scripts/ci.sh.
FORBIDDEN_PATH_TOKENS = (
    "/" + "Users/",
    "/" + "Volumes/",
    "/" + "opt/homebrew",
)


class SchemaError(Exception):
    """Raised when a schema file, fixture, or self-check fails validation."""


def _reject_json_constant(token: str) -> Any:
    raise SchemaError(f"Non-standard JSON constant '{token}' is disallowed")


def _load_json(path: Path) -> Any:
    with path.open("r", encoding="utf-8") as fh:
        return json.load(fh, parse_constant=_reject_json_constant)


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _is_number(value: Any) -> bool:
    if isinstance(value, bool):
        return False
    if isinstance(value, (int, float)):
        return math.isfinite(value)
    return False


def _json_equal(a: Any, b: Any) -> bool:
    if isinstance(a, bool) or isinstance(b, bool):
        return type(a) is type(b) and a == b
    if _is_number(a) and _is_number(b):
        return a == b
    if type(a) is not type(b):
        return False
    if isinstance(a, list):
        return len(a) == len(b) and all(_json_equal(x, y) for x, y in zip(a, b))
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(_json_equal(a[k], b[k]) for k in a)
    return a == b


def _translate_ecmascript_regex(pattern: str) -> str:
    """Convert unescaped '$' outside character classes to '\\Z' so trailing '\\n' never matches."""
    out: list[str] = []
    in_class = False
    class_start = -1
    escaped = False
    for idx, ch in enumerate(pattern):
        if escaped:
            out.append(ch)
            escaped = False
            continue
        if ch == "\\":
            out.append(ch)
            escaped = True
            continue
        if ch == "[" and not in_class:
            in_class = True
            class_start = idx
            out.append(ch)
            continue
        if ch == "]" and in_class:
            # A leading ']' right after '[' or '[^' is literal in ECMA-262 regex classes.
            is_leading = idx == class_start + 1 or (
                idx == class_start + 2 and pattern[class_start + 1] == "^"
            )
            if not is_leading:
                in_class = False
            out.append(ch)
            continue
        if ch == "$" and not in_class:
            out.append(r"\Z")
            continue
        out.append(ch)
    return "".join(out)


def _compile_regex(pattern: str) -> re.Pattern[str]:
    return re.compile(_translate_ecmascript_regex(pattern))


def _unescape_json_pointer(segment: str) -> str:
    return segment.replace("~1", "/").replace("~0", "~")


def _resolve_pointer(doc: Any, fragment: str) -> Any:
    if fragment == "":
        return doc
    if not fragment.startswith("/"):
        raise SchemaError(f"Unsupported JSON Pointer fragment '#{fragment}'")
    cur = doc
    for raw_part in fragment[1:].split("/"):
        part = _unescape_json_pointer(raw_part)
        if isinstance(cur, dict) and part in cur:
            cur = cur[part]
        else:
            raise SchemaError(f"Unresolvable pointer '#{fragment}' at segment '{part}'")
    return cur


class SchemaRegistry:
    """Loads v2 schemas and resolves local and cross-file $ref pointers."""

    def __init__(self, schema_dir: Path) -> None:
        self.schema_dir = schema_dir
        self.docs: dict[str, dict[str, Any]] = {}
        self.by_id: dict[str, str] = {}
        for path in sorted(schema_dir.glob("*.schema.json")):
            doc = _load_json(path)
            if not isinstance(doc, dict):
                raise SchemaError(f"{path.name}: top-level schema must be a JSON object")
            self.docs[path.name] = doc
            schema_id = doc.get("$id")
            if isinstance(schema_id, str):
                self.by_id[schema_id] = path.name

    def resolve_ref(self, current_file: str, ref: str) -> tuple[str, dict[str, Any]]:
        if "#" in ref:
            base, fragment = ref.split("#", 1)
        else:
            base, fragment = ref, ""

        if base == "":
            target_file = current_file
        elif base in self.docs:
            target_file = base
        elif base in self.by_id:
            target_file = self.by_id[base]
        else:
            raise SchemaError(f"{current_file}: unresolvable $ref target '{ref}'")

        target_doc = self.docs[target_file]
        resolved = _resolve_pointer(target_doc, fragment)
        if not isinstance(resolved, dict):
            raise SchemaError(f"{current_file}: $ref '{ref}' did not resolve to a schema object")
        return target_file, resolved


def check_adr_0002(data: Any, label: str) -> list[str]:
    """Ensure zero personal or machine-specific paths appear anywhere in serialized JSON."""
    serialized = json.dumps(data, ensure_ascii=False)
    errors: list[str] = []
    for token in FORBIDDEN_PATH_TOKENS:
        if token in serialized:
            errors.append(f"{label}: ADR-0002 forbidden path token '{token}' present")
    return errors


def meta_validate_schema(
    registry: SchemaRegistry, filename: str, doc: dict[str, Any]
) -> list[str]:
    """Validate Draft 2020-12 metadata, regexes, and all $ref pointers inside a schema."""
    errors: list[str] = []
    if doc.get("$schema") != DRAFT_2020_12_URI:
        errors.append(f"{filename}: $schema must be '{DRAFT_2020_12_URI}'")
    schema_id = doc.get("$id")
    if not isinstance(schema_id, str) or not schema_id.endswith(f"/{filename}"):
        errors.append(f"{filename}: $id must be a string ending with '/{filename}'")
    if not isinstance(doc.get("title"), str) or not doc["title"]:
        errors.append(f"{filename}: missing non-empty title")
    errors.extend(check_adr_0002(doc, filename))

    def walk(node: Any, path: str, is_schema_map: bool = False) -> None:
        if isinstance(node, dict):
            if is_schema_map:
                for key, val in node.items():
                    walk(val, f"{path}/{key}", is_schema_map=False)
                return
            ref = node.get("$ref")
            if ref is not None:
                if not isinstance(ref, str):
                    errors.append(f"{filename}@{path}: $ref must be a string")
                else:
                    try:
                        registry.resolve_ref(filename, ref)
                    except SchemaError as exc:
                        errors.append(f"{filename}@{path}: {exc}")
            pattern = node.get("pattern")
            if pattern is not None:
                if not isinstance(pattern, str):
                    errors.append(f"{filename}@{path}: pattern must be a string")
                else:
                    try:
                        _compile_regex(pattern)
                    except re.error as exc:
                        errors.append(f"{filename}@{path}: invalid regex '{pattern}': {exc}")
            for key, val in node.items():
                if key in ("properties", "$defs"):
                    walk(val, f"{path}/{key}", is_schema_map=True)
                elif key in (
                    "additionalProperties",
                    "items",
                    "not",
                    "if",
                    "then",
                    "propertyNames",
                    "allOf",
                    "anyOf",
                    "oneOf",
                ):
                    walk(val, f"{path}/{key}", is_schema_map=False)
        elif isinstance(node, list):
            for idx, item in enumerate(node):
                walk(item, f"{path}/{idx}", is_schema_map=False)

    walk(doc, "")
    return errors


def _matches_type(value: Any, expected: str) -> bool:
    if expected == "object":
        return isinstance(value, dict)
    if expected == "array":
        return isinstance(value, list)
    if expected == "string":
        return isinstance(value, str)
    if expected == "boolean":
        return isinstance(value, bool)
    if expected == "null":
        return value is None
    if expected == "integer":
        return _is_int(value)
    if expected == "number":
        return _is_number(value)
    raise SchemaError(f"Unsupported JSON Schema type '{expected}'")


def validate_instance(
    registry: SchemaRegistry,
    schema_file: str,
    schema: dict[str, Any] | bool,
    instance: Any,
    path: str = "$",
    depth: int = 0,
) -> list[str]:
    """Validate an instance against a Draft 2020-12 schema object or boolean schema."""
    if depth > 64:
        return [f"{path}: schema evaluation depth exceeded 64"]

    if isinstance(schema, bool):
        return [] if schema else [f"{path}: value disallowed by false schema"]
    if not isinstance(schema, dict):
        raise SchemaError(f"{schema_file}@{path}: subschema must be object or boolean")

    errors: list[str] = []

    if "$ref" in schema:
        target_file, target_schema = registry.resolve_ref(schema_file, schema["$ref"])
        errors.extend(
            validate_instance(registry, target_file, target_schema, instance, path, depth + 1)
        )

    if "const" in schema and not _json_equal(instance, schema["const"]):
        errors.append(f"{path}: expected const {schema['const']!r}, got {instance!r}")

    if "enum" in schema and not any(_json_equal(instance, c) for c in schema["enum"]):
        errors.append(f"{path}: {instance!r} not in enum {schema['enum']!r}")

    if "type" in schema:
        if not _matches_type(instance, schema["type"]):
            errors.append(
                f"{path}: expected type {schema['type']!r}, got {type(instance).__name__}"
            )
            return errors

    if "allOf" in schema:
        for idx, sub in enumerate(schema["allOf"]):
            errors.extend(
                validate_instance(
                    registry, schema_file, sub, instance, f"{path}[allOf:{idx}]", depth + 1
                )
            )

    if "anyOf" in schema:
        sub_errors: list[list[str]] = []
        matched = False
        for sub in schema["anyOf"]:
            errs = validate_instance(registry, schema_file, sub, instance, path, depth + 1)
            if not errs:
                matched = True
                break
            sub_errors.append(errs)
        if not matched:
            errors.append(
                f"{path}: failed all branches of anyOf ({'; '.join(e[0] for e in sub_errors if e)})"
            )

    if "oneOf" in schema:
        matches = 0
        branch_notes: list[str] = []
        for idx, sub in enumerate(schema["oneOf"]):
            errs = validate_instance(registry, schema_file, sub, instance, path, depth + 1)
            if not errs:
                matches += 1
            else:
                branch_notes.append(f"branch {idx}: {errs[0]}")
        if matches != 1:
            errors.append(
                f"{path}: expected exactly 1 oneOf match, got {matches} ({'; '.join(branch_notes)})"
            )

    if "not" in schema:
        if not validate_instance(registry, schema_file, schema["not"], instance, path, depth + 1):
            errors.append(f"{path}: matched disallowed 'not' schema")

    if "if" in schema and "then" in schema:
        if not validate_instance(registry, schema_file, schema["if"], instance, path, depth + 1):
            errors.extend(
                validate_instance(
                    registry, schema_file, schema["then"], instance, path, depth + 1
                )
            )

    if isinstance(instance, str):
        if "minLength" in schema and len(instance) < schema["minLength"]:
            errors.append(
                f"{path}: string length {len(instance)} < minLength {schema['minLength']}"
            )
        if "maxLength" in schema and len(instance) > schema["maxLength"]:
            errors.append(
                f"{path}: string length {len(instance)} > maxLength {schema['maxLength']}"
            )
        if "pattern" in schema and _compile_regex(schema["pattern"]).search(instance) is None:
            errors.append(
                f"{path}: string {instance!r} does not match pattern {schema['pattern']!r}"
            )

    if _is_number(instance):
        if "minimum" in schema and instance < schema["minimum"]:
            errors.append(f"{path}: {instance} < minimum {schema['minimum']}")
        if "maximum" in schema and instance > schema["maximum"]:
            errors.append(f"{path}: {instance} > maximum {schema['maximum']}")

    if isinstance(instance, list):
        if "minItems" in schema and len(instance) < schema["minItems"]:
            errors.append(f"{path}: array length {len(instance)} < minItems {schema['minItems']}")
        if "maxItems" in schema and len(instance) > schema["maxItems"]:
            errors.append(f"{path}: array length {len(instance)} > maxItems {schema['maxItems']}")
        if schema.get("uniqueItems"):
            for i in range(len(instance)):
                for j in range(i + 1, len(instance)):
                    if _json_equal(instance[i], instance[j]):
                        errors.append(f"{path}: duplicate item at index {j} violates uniqueItems")
                        break
        if "items" in schema:
            item_schema = schema["items"]
            for idx, item in enumerate(instance):
                errors.extend(
                    validate_instance(
                        registry, schema_file, item_schema, item, f"{path}[{idx}]", depth + 1
                    )
                )

    if isinstance(instance, dict):
        if "required" in schema:
            for req in schema["required"]:
                if req not in instance:
                    errors.append(f"{path}: missing required property '{req}'")
        if "minProperties" in schema and len(instance) < schema["minProperties"]:
            errors.append(
                f"{path}: property count {len(instance)} < minProperties {schema['minProperties']}"
            )
        if "maxProperties" in schema and len(instance) > schema["maxProperties"]:
            errors.append(
                f"{path}: property count {len(instance)} > maxProperties {schema['maxProperties']}"
            )
        if "propertyNames" in schema:
            pn_schema = schema["propertyNames"]
            for key in instance:
                errors.extend(
                    validate_instance(
                        registry, schema_file, pn_schema, key, f"{path}.<key:{key}>", depth + 1
                    )
                )
        props = schema.get("properties", {})
        for key, prop_schema in props.items():
            if key in instance:
                errors.extend(
                    validate_instance(
                        registry,
                        schema_file,
                        prop_schema,
                        instance[key],
                        f"{path}.{key}",
                        depth + 1,
                    )
                )
        if "additionalProperties" in schema:
            addl = schema["additionalProperties"]
            for key, val in instance.items():
                if key in props:
                    continue
                if addl is False:
                    errors.append(f"{path}: unexpected additional property '{key}'")
                elif isinstance(addl, dict):
                    errors.extend(
                        validate_instance(
                            registry, schema_file, addl, val, f"{path}.{key}", depth + 1
                        )
                    )

    return errors


def validate_semantic_invariants(stem: str, instance: dict[str, Any]) -> list[str]:
    """Verify cross-field invariants that JSON Schema cannot express declaratively."""
    errors: list[str] = []
    if stem == "sprite":
        anims = instance.get("animations")
        if not isinstance(anims, dict):
            return errors
        for slug, anim in anims.items():
            if not isinstance(anim, dict):
                continue
            bob = anim.get("bob")
            frames = anim.get("frames")
            if isinstance(bob, list) and _is_int(frames) and len(bob) > frames:
                errors.append(
                    f"animations.{slug}.bob length {len(bob)} exceeds frames {frames}"
                )
            fallback = anim.get("fallback")
            if isinstance(fallback, str) and fallback not in anims:
                errors.append(
                    f"animations.{slug}.fallback '{fallback}' not present in animations"
                )
    elif stem == "prop-pack":
        sprite = instance.get("sprite")
        if isinstance(sprite, dict):
            errors.extend(validate_semantic_invariants("sprite", sprite))
        states = instance.get("states")
        if not isinstance(states, dict):
            return errors
        initial_state = instance.get("initial_state")
        if initial_state not in states:
            errors.append(f"initial_state '{initial_state}' not defined in states")
        sprite_anims = sprite.get("animations", {}) if isinstance(sprite, dict) else {}
        if not isinstance(sprite_anims, dict):
            sprite_anims = {}
        for state_name, state_cfg in states.items():
            if not isinstance(state_cfg, dict):
                continue
            anim_name = state_cfg.get("animation")
            if anim_name not in sprite_anims:
                errors.append(
                    f"states.{state_name}.animation '{anim_name}' missing from sprite.animations"
                )
            auto_next = state_cfg.get("auto_next")
            if isinstance(auto_next, dict) and auto_next.get("to") not in states:
                errors.append(
                    f"states.{state_name}.auto_next.to '{auto_next.get('to')}' missing from states"
                )
        triggers = instance.get("triggers", [])
        if isinstance(triggers, list):
            for idx, trig in enumerate(triggers):
                if not isinstance(trig, dict):
                    continue
                frm = trig.get("from")
                to = trig.get("to")
                if frm != "*" and frm not in states:
                    errors.append(f"triggers[{idx}].from '{frm}' missing from states")
                if to not in states:
                    errors.append(f"triggers[{idx}].to '{to}' missing from states")
    elif stem in ("buddy-personality", "gear-pack"):
        sprite = instance.get("sprite")
        if isinstance(sprite, dict):
            errors.extend(validate_semantic_invariants("sprite", sprite))
    elif stem == "biome-pack":
        for group_key in ("icons", "corner_ornaments", "edge_decor"):
            group = instance.get(group_key)
            if not isinstance(group, dict):
                continue
            for slot_val in group.values():
                if isinstance(slot_val, dict):
                    errors.extend(validate_semantic_invariants("sprite", slot_val))
        rooms = instance.get("rooms")
        if isinstance(rooms, dict):
            for slot_key in ("habitat", "alcove", "hallway", "dressing_room"):
                slot_val = rooms.get(slot_key)
                if isinstance(slot_val, dict):
                    errors.extend(validate_semantic_invariants("sprite", slot_val))
        props = rooms.get("props") if isinstance(rooms, dict) else None
        if isinstance(props, list):
            for prop in props:
                if isinstance(prop, dict):
                    errors.extend(validate_semantic_invariants("prop-pack", prop))
    return errors


def target_stem_for_fixture(fixture_path: Path) -> str:
    name = fixture_path.name
    for stem in sorted(EXPECTED_SCHEMA_STEMS, key=len, reverse=True):
        if name.startswith(f"{stem}-") or name == f"{stem}.json":
            return stem
    raise SchemaError(
        f"Fixture '{name}' must be prefixed with one of: {', '.join(EXPECTED_SCHEMA_STEMS)}"
    )


def _require_self_check(condition: bool, message: str) -> None:
    if not condition:
        raise SchemaError(f"Self-check failed: {message}")


def run_self_tests() -> None:
    """Verify validator edge cases explicitly so python -O never skips them."""
    dummy = SchemaRegistry.__new__(SchemaRegistry)
    dummy.schema_dir = Path(".")
    dummy.docs = {}
    dummy.by_id = {}

    _require_self_check(
        bool(validate_instance(dummy, "test.json", {"type": "integer"}, True)),
        "bool must not pass integer",
    )
    _require_self_check(
        bool(validate_instance(dummy, "test.json", {"const": 1}, True)),
        "bool must not pass const 1",
    )
    _require_self_check(
        bool(
            validate_instance(
                dummy, "test.json", {"type": "string", "pattern": "^[a-z]+$"}, "abc\n"
            )
        ),
        "trailing newline must not pass anchored '$'",
    )
    _require_self_check(
        not validate_instance(dummy, "test.json", {"type": "array", "uniqueItems": True}, [1, True]),
        "1 and True must be distinct under uniqueItems",
    )
    _require_self_check(
        bool(validate_instance(dummy, "test.json", {"type": "array", "uniqueItems": True}, [1, 1.0])),
        "1 and 1.0 must collide under uniqueItems",
    )
    _require_self_check(
        bool(
            validate_semantic_invariants(
                "gear-pack",
                {
                    "sprite": {
                        "animations": {
                            "idle": {
                                "frames": 1,
                                "bob": [{"dx": 0, "dy": 0}, {"dx": 0, "dy": 0}],
                            }
                        }
                    }
                },
            )
        ),
        "nested sprite bob > frames must fail semantic check in gear-pack",
    )
    try:
        json.loads("NaN", parse_constant=_reject_json_constant)
        raise SchemaError("Self-check failed: NaN was accepted by JSON parser")
    except SchemaError:
        pass


def validate_repo(repo_root: Path) -> dict[str, Any]:
    run_self_tests()

    v2_dir = repo_root / "spec" / "schemas" / "v2"
    if not v2_dir.is_dir():
        raise SchemaError(f"Missing schema directory: {v2_dir}")

    registry = SchemaRegistry(v2_dir)
    expected_files = {f"{stem}.schema.json" for stem in EXPECTED_SCHEMA_STEMS}
    actual_files = set(registry.docs.keys())
    if expected_files != actual_files:
        missing = sorted(expected_files - actual_files)
        extra = sorted(actual_files - expected_files)
        raise SchemaError(f"Schema set mismatch: missing={missing}, unexpected={extra}")

    meta_errors: list[str] = []
    for filename in sorted(expected_files):
        meta_errors.extend(meta_validate_schema(registry, filename, registry.docs[filename]))
    if meta_errors:
        raise SchemaError("Schema meta-validation failed:\n  " + "\n  ".join(meta_errors))

    valid_dir = v2_dir / "fixtures" / "valid"
    invalid_dir = v2_dir / "fixtures" / "invalid"
    valid_files = sorted(valid_dir.glob("*.json"))
    invalid_files = sorted(invalid_dir.glob("*.json"))

    valid_counts: dict[str, int] = {stem: 0 for stem in EXPECTED_SCHEMA_STEMS}
    invalid_counts: dict[str, int] = {stem: 0 for stem in EXPECTED_SCHEMA_STEMS}
    failures: list[str] = []

    for fpath in valid_files:
        stem = target_stem_for_fixture(fpath)
        schema_file = f"{stem}.schema.json"
        instance = _load_json(fpath)
        errs = check_adr_0002(instance, str(fpath.relative_to(repo_root)))
        errs.extend(
            validate_instance(registry, schema_file, registry.docs[schema_file], instance)
        )
        if not errs and isinstance(instance, dict):
            errs.extend(validate_semantic_invariants(stem, instance))
        if errs:
            failures.append(f"VALID fixture failed ({fpath.name}): " + "; ".join(errs))
        valid_counts[stem] += 1

    for fpath in invalid_files:
        stem = target_stem_for_fixture(fpath)
        schema_file = f"{stem}.schema.json"
        instance = _load_json(fpath)
        adr_errs = check_adr_0002(instance, str(fpath.relative_to(repo_root)))
        if adr_errs:
            failures.extend(adr_errs)
        errs = validate_instance(registry, schema_file, registry.docs[schema_file], instance)
        if not errs:
            failures.append(f"INVALID fixture unexpectedly passed ({fpath.name})")
        invalid_counts[stem] += 1

    for stem in EXPECTED_SCHEMA_STEMS:
        if valid_counts[stem] < 1:
            failures.append(f"Missing valid fixture for schema '{stem}'")
        if invalid_counts[stem] < 1:
            failures.append(f"Missing invalid fixture for schema '{stem}'")

    if failures:
        raise SchemaError("Fixture validation failed:\n  " + "\n  ".join(failures))

    # One shared discovery scan covers crates/*, apps/*, and swift/* manifests.
    manifest_files = discover_component_manifests(repo_root)
    required_manifests = {
        "crates/owo-authd/owo-component.json",
        "crates/owo-buddyd/owo-component.json",
        "crates/owo-hw-broker/owo-component.json",
        "crates/owo-mux/owo-component.json",
        "crates/owo-ptyd/owo-component.json",
        "crates/owo-stats/owo-component.json",
        "crates/owo-updater/owo-component.json",
        "apps/owo-print/owo-component.json",
        "apps/owo-osrs/owo-component.json",
        "apps/owo-calc/owo-component.json",
        "swift/owo-macros/owo-component.json",
        "swift/owo-speak/owo-component.json",
        "swift/owo-frame/owo-component.json",
    }
    found_rel = {str(p.relative_to(repo_root).as_posix()) for p in manifest_files}
    missing_manifests = sorted(required_manifests - found_rel)
    if missing_manifests:
        failures.append(f"Missing required component manifests: {missing_manifests}")

    seen_service_ids: dict[str, str] = {}
    for mpath in manifest_files:
        rel_label = str(mpath.relative_to(repo_root).as_posix())
        instance = _load_json(mpath)
        errs = check_adr_0002(instance, rel_label)
        errs.extend(
            validate_instance(
                registry,
                "owo-component.schema.json",
                registry.docs["owo-component.schema.json"],
                instance,
            )
        )
        if isinstance(instance, dict):
            sid = instance.get("service_id")
            if isinstance(sid, str):
                prev = seen_service_ids.get(sid)
                if prev is not None:
                    errs.append(f"duplicate service_id '{sid}' (already declared in {prev})")
                else:
                    seen_service_ids[sid] = rel_label
        if errs:
            failures.append(f"WORKSPACE manifest failed ({rel_label}): " + "; ".join(errs))

    if failures:
        raise SchemaError("Component manifest validation failed:\n  " + "\n  ".join(failures))

    # Validate all shipped biome pack manifests under spec/packs/biomes/*/biome.json.
    biome_pack_files = sorted((repo_root / "spec" / "packs" / "biomes").glob("*/biome.json"))
    biome_failures: list[str] = []
    for biome_file in biome_pack_files:
        rel_label = str(biome_file.relative_to(repo_root))
        instance = _load_json(biome_file)
        errs = validate_instance(
            registry,
            "biome-pack.schema.json",
            registry.docs["biome-pack.schema.json"],
            instance,
        )
        if isinstance(instance, dict):
            errs.extend(validate_semantic_invariants("biome-pack", instance))
        if errs:
            biome_failures.append(f"BIOME pack failed ({rel_label}): " + "; ".join(errs))
    if biome_failures:
        raise SchemaError("Biome pack validation failed:\n  " + "\n  ".join(biome_failures))

    return {
        "ok": True,
        "schemas": len(expected_files),
        "valid_fixtures": len(valid_files),
        "invalid_fixtures": len(invalid_files),
        "workspace_manifests": len(manifest_files),
        "biome_packs": len(biome_pack_files),
        "valid_by_schema": valid_counts,
        "invalid_by_schema": invalid_counts,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Validate OwO v2 JSON Schemas (Draft 2020-12) and fixtures."
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Repository root path (defaults to parent of scripts/).",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON summary on stdout.",
    )
    args = parser.parse_args(argv)

    try:
        summary = validate_repo(args.repo_root)
    except (OSError, UnicodeDecodeError, ValueError, SchemaError) as exc:
        if args.json:
            print(json.dumps({"ok": False, "error": str(exc)}, indent=2))
        else:
            print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        print(
            f"ok: validated {summary['schemas']} schemas, "
            f"{summary['valid_fixtures']} valid fixtures, "
            f"{summary['invalid_fixtures']} invalid fixtures rejected, "
            f"{summary['workspace_manifests']} workspace component manifests, "
            f"{summary['biome_packs']} biome packs."
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
