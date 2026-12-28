"""Single-source workspace manifest, ability, debt, spec-artifact, and handoff helpers."""
from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
INVENTORY = REPO_ROOT / "spec/control-parity/inventory.json"
DEBT_FILE = REPO_ROOT / "spec/control-parity/debt-ed089b7.txt"
CONTROL_PARITY = REPO_ROOT / "crates/owo-mux/tests/control_parity.rs"
SPEC_ARTIFACT_DIR = REPO_ROOT / "spec/artifact"
SCHEMA_DIR = REPO_ROOT / "spec/schemas/v2"
MANIFEST_ROOTS = ("crates", "apps", "swift")
WORKSPACE_PRODUCTS = {
    "speak": {
        "root": "swift/owo-speak",
        "kind": "swift",
        "package": "swift/owo-speak",
        "product": "owo-speak",
        "args": ["--manifest"],
    },
    "macros": {
        "root": "swift/owo-macros",
        "kind": "swift",
        "package": "swift/owo-macros",
        "product": "owo-macrosd",
        "args": ["--manifest"],
    },
    "frame": {
        "root": "swift/owo-frame",
        "kind": "swift",
        "package": "swift/owo-frame",
        "product": "owo-frame",
        "args": ["--manifest"],
    },
    "print": {
        "root": "apps/owo-print",
        "kind": "rust-dump",
        "package": "owo-printd",
        "test": "ability_manifest_dump",
    },
    "osrs": {
        "root": "apps/owo-osrs",
        "kind": "rust-dump",
        "package": "owo-osrsd",
        "test": "ability_manifest_dump",
    },
}
EXTERNAL_SERVICES = ("harness",)
HARNESS_SOURCE = "tools/mcp/src/tools.rs"
LINK_RE = re.compile(r"\[[^\]]*\]\(([^)]+)\)")
BACKTICK_PATH_RE = re.compile(r"`((?:\.\./|\./)?(?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+)`")
SERVICE_ID_RE = re.compile(
    r"""service_id["'\s:=]+["']([a-z0-9][a-z0-9-]{0,31})["']"""
)
CASE_RE = re.compile(r'\("([a-z0-9_.]+)",')
FORBIDDEN_ABS = re.compile("(^/" + "Users/|^/" + "Volumes/|^/" + "opt/homebrew)")


class SpecError(Exception):
    """Fail-closed workspace spec/lint error."""


def discover_component_manifests(repo_root: Path | None = None) -> list[Path]:
    root = repo_root or REPO_ROOT
    found: list[Path] = []
    for name in MANIFEST_ROOTS:
        base = root / name
        if not base.is_dir():
            continue
        found.extend(sorted(base.glob("*/owo-component.json")))
    return found


def load_inventory(path: Path | None = None) -> dict:
    inventory_path = path or INVENTORY
    return json.loads(inventory_path.read_text(encoding="utf-8"))


def inventory_by_service(inventory: dict) -> dict[str, dict]:
    by_service: dict[str, dict] = {}
    for entry in inventory["services"]:
        service = entry["service"]
        if service in by_service:
            raise SpecError(f"duplicate inventory service {service}")
        by_service[service] = entry
    return by_service


def command_names_from_ability(payload: object) -> list[str]:
    if isinstance(payload, dict) and "abilities" in payload:
        payload = payload["abilities"]
    if isinstance(payload, dict) and "commands" in payload:
        commands = payload["commands"]
    elif isinstance(payload, list):
        commands = payload
    else:
        raise SpecError("ability dump missing commands[]")
    names: list[str] = []
    for item in commands:
        if not isinstance(item, dict) or not isinstance(item.get("name"), str):
            raise SpecError("ability dump command missing string name")
        names.append(item["name"])
    if not names:
        raise SpecError("ability dump declared zero commands")
    if len(names) != len(set(names)):
        raise SpecError("ability dump contains duplicate command names")
    return names


LIFECYCLE_PREFIXES = ("lifecycle.", "update.")


def service_control_actions(service: str, names: list[str]) -> list[str]:
    """Keep Control actions whose prefix matches service_id; allow lifecycle/update extras."""
    kept: list[str] = []
    unexpected: list[str] = []
    for name in names:
        if name.startswith(service + "."):
            kept.append(name)
        elif name.startswith(LIFECYCLE_PREFIXES):
            continue
        else:
            unexpected.append(name)
    if unexpected:
        raise SpecError(
            f"{service}: dump contains commands outside {service}.* / lifecycle.* / update.*: "
            + ", ".join(unexpected)
        )
    if not kept:
        raise SpecError(f"{service}: dump declared zero {service}.* commands")
    return kept


def compare_actions(expected: list[str], found: list[str]) -> list[str]:
    errors: list[str] = []
    expected_set, found_set = set(expected), set(found)
    for name in sorted(expected_set | found_set):
        if expected.count(name) != 1 or found.count(name) != 1:
            errors.append(
                f"{name}: inventory={expected.count(name)}, declarations={found.count(name)}"
            )
    return errors


def _run(cmd: list[str], cwd: Path, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    merged = os.environ.copy()
    if env:
        merged.update(env)
    return subprocess.run(
        cmd,
        cwd=cwd,
        env=merged,
        text=True,
        capture_output=True,
        check=False,
    )


def dump_rust_abilities(service: str, repo_root: Path | None = None) -> list[str]:
    root = repo_root or REPO_ROOT
    spec = WORKSPACE_PRODUCTS[service]
    with tempfile.TemporaryDirectory() as tmp:
        dump_path = Path(tmp) / f"{service}.json"
        proc = _run(
            [
                "cargo",
                "test",
                "--locked",
                "-p",
                spec["package"],
                "--test",
                spec["test"],
                "--",
                "--exact",
                f"dump_{service}_ability_manifest",
                "--nocapture",
            ],
            cwd=root,
            env={"OWO_ABILITY_DUMP": str(dump_path)},
        )
        if proc.returncode != 0 or not dump_path.is_file():
            raise SpecError(
                f"{service}: structured ability dump failed: {proc.stderr or proc.stdout}"
            )
        payload = json.loads(dump_path.read_text(encoding="utf-8"))
    return command_names_from_ability(payload)


def _swift_binary(spec: dict, repo_root: Path) -> Path:
    package = repo_root / spec["package"]
    product = spec["product"]
    candidates = [
        package / ".build/debug" / product,
        package / ".build/release" / product,
        repo_root / "target/debug" / product,
    ]
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    build = _run(
        ["swift", "build", "--package-path", str(package), "--product", product],
        cwd=repo_root,
    )
    if build.returncode != 0:
        raise SpecError(f"{product}: swift build failed: {build.stderr or build.stdout}")
    built = package / ".build/debug" / product
    if not built.is_file():
        raise SpecError(f"{product}: built binary missing at {built}")
    return built


def dump_swift_abilities(service: str, repo_root: Path | None = None) -> list[str]:
    root = repo_root or REPO_ROOT
    spec = WORKSPACE_PRODUCTS[service]
    binary = _swift_binary(spec, root)
    proc = _run([str(binary), *spec["args"]], cwd=root)
    if proc.returncode != 0:
        raise SpecError(f"{service}: {' '.join(spec['args'])} failed: {proc.stderr or proc.stdout}")
    try:
        payload = json.loads(proc.stdout)
    except json.JSONDecodeError as err:
        raise SpecError(f"{service}: --manifest stdout is not JSON: {err}") from err
    return command_names_from_ability(payload)


def dump_workspace_abilities(service: str, repo_root: Path | None = None) -> list[str]:
    spec = WORKSPACE_PRODUCTS[service]
    if spec["kind"] == "rust-dump":
        return dump_rust_abilities(service, repo_root)
    if spec["kind"] == "swift":
        return dump_swift_abilities(service, repo_root)
    raise SpecError(f"{service}: unknown dump kind {spec['kind']}")


def harness_declarations(text: str) -> list[str]:
    constructor = r"\bServiceToolDef\s*\{"
    pattern = constructor + r'\s*name:\s*"owo_harness_([a-z0-9_]+)"'
    verbs = re.findall(pattern, text)
    if not verbs or len(verbs) != len(re.findall(constructor, text)):
        raise SpecError("harness: inspect changed command declarations in tools/mcp/src/tools.rs")
    return ["harness." + verb for verb in verbs]


def load_debt(path: Path | None = None) -> list[str]:
    debt_path = path or DEBT_FILE
    rows = [line.strip() for line in debt_path.read_text(encoding="utf-8").splitlines() if line.strip()]
    if rows != sorted(rows):
        raise SpecError(f"{debt_path.name} must stay sorted")
    if len(rows) != len(set(rows)):
        raise SpecError(f"{debt_path.name} contains duplicate routes")
    return rows


def registered_cases(path: Path | None = None) -> list[str]:
    text = (path or CONTROL_PARITY).read_text(encoding="utf-8")
    marker = "const CASES"
    if marker not in text:
        raise SpecError("control_parity.rs missing CASES")
    body = text.split(marker, 1)[1].split("];", 1)[0]
    return CASE_RE.findall(body)


def check_debt_disjoint(debt: list[str] | None = None, cases: list[str] | None = None) -> None:
    debt_set = set(debt if debt is not None else load_debt())
    case_set = set(cases if cases is not None else registered_cases())
    overlap = sorted(debt_set & case_set)
    if overlap:
        raise SpecError("parity debt overlaps executable CASES: " + ", ".join(overlap))


def _git_show_debt(root: Path, rev: str) -> str | None:
    proc = _run(
        ["git", "-C", str(root), "show", f"{rev}:spec/control-parity/debt-ed089b7.txt"],
        cwd=root,
    )
    if proc.returncode == 0:
        return proc.stdout
    return None


def _ensure_origin_main(root: Path) -> None:
    if _git_show_debt(root, "origin/main") is not None:
        return
    if _git_show_debt(root, "main") is not None:
        return
    _run(
        ["git", "-C", str(root), "fetch", "--no-tags", "origin", "main:refs/remotes/origin/main"],
        cwd=root,
    )


def check_debt_monotonic(repo_root: Path | None = None) -> None:
    root = repo_root or REPO_ROOT
    current = load_debt(root / "spec/control-parity/debt-ed089b7.txt")
    _ensure_origin_main(root)
    baseline_text = _git_show_debt(root, "origin/main")
    if baseline_text is None:
        baseline_text = _git_show_debt(root, "main")
    if baseline_text is None:
        raise SpecError(
            "parity debt baseline missing: fetch origin/main before checking monotonic debt"
        )
    baseline = [line.strip() for line in baseline_text.splitlines() if line.strip()]
    extra = sorted(set(current) - set(baseline))
    if extra:
        raise SpecError("parity debt grew: " + ", ".join(extra))
    if len(current) > len(baseline):
        raise SpecError(
            f"parity debt count grew from {len(baseline)} to {len(current)}"
        )


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    digest.update(path.read_bytes())
    return digest.hexdigest()


def spec_artifact_files(repo_root: Path | None = None) -> list[Path]:
    root = repo_root or REPO_ROOT
    files = sorted((root / "spec/schemas/v2").glob("*.schema.json"))
    version = root / "crates/owo-ctl/src/lib.rs"
    files.append(version)
    return files


def render_spec_artifact(repo_root: Path | None = None) -> dict:
    root = repo_root or REPO_ROOT
    entries = []
    for path in spec_artifact_files(root):
        rel = path.relative_to(root).as_posix()
        if FORBIDDEN_ABS.search(rel) or rel.startswith("/"):
            raise SpecError(f"ADR-0002 path in spec artifact: {rel}")
        entries.append({"path": rel, "sha256": sha256_file(path)})
    protocol = "2.0.0"
    lib = (root / "crates/owo-ctl/src/lib.rs").read_text(encoding="utf-8")
    match = re.search(r'PROTOCOL_VERSION_STR: &str = "([^"]+)"', lib)
    if match:
        protocol = match.group(1)
    payload = {
        "schema_version": 1,
        "protocol_version": protocol,
        "files": entries,
    }
    canonical = json.dumps(payload, indent=2, sort_keys=True) + "\n"
    payload["digest"] = hashlib.sha256(canonical.encode("utf-8")).hexdigest()
    return payload


def write_spec_artifact(repo_root: Path | None = None) -> Path:
    root = repo_root or REPO_ROOT
    artifact_dir = root / "spec/artifact"
    artifact_dir.mkdir(parents=True, exist_ok=True)
    payload = render_spec_artifact(root)
    manifest_path = artifact_dir / "manifest.json"
    manifest_path.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    sums = artifact_dir / "SHA256SUMS"
    lines = [f"{item['sha256']}  {item['path']}" for item in payload["files"]]
    lines.append(f"{payload['digest']}  spec/artifact/manifest.json")
    sums.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return manifest_path


def check_spec_artifact(repo_root: Path | None = None) -> None:
    root = repo_root or REPO_ROOT
    manifest_path = root / "spec/artifact/manifest.json"
    if not manifest_path.is_file():
        raise SpecError("missing spec/artifact/manifest.json")
    committed = json.loads(manifest_path.read_text(encoding="utf-8"))
    expected = render_spec_artifact(root)
    if committed.get("files") != expected["files"] or committed.get("digest") != expected["digest"]:
        raise SpecError("spec artifact digest drift; regenerate spec/artifact from spec/schemas/v2")
    if committed.get("protocol_version") != expected["protocol_version"]:
        raise SpecError("spec artifact protocol_version drift")


def _iter_handoff_files(repo_root: Path) -> list[Path]:
    files: list[Path] = []
    for rel in (
        "AGENTS.md",
        "CHARTER.md",
        "GLOSSARY.md",
        "docs/new-product-guide.md",
        "spec/control-parity/README.md",
    ):
        path = repo_root / rel
        if path.is_file():
            files.append(path)
    files.extend(sorted(repo_root.glob("docs/**/*.md")))
    files.extend(sorted(repo_root.glob("apps/*/AGENTS.md")))
    files.extend(sorted(repo_root.glob("swift/*/AGENTS.md")))
    files.extend(sorted(repo_root.glob("crates/*/AGENTS.md")))
    # Preserve order while dropping duplicates.
    seen: set[Path] = set()
    unique: list[Path] = []
    for path in files:
        resolved = path.resolve()
        if resolved not in seen:
            seen.add(resolved)
            unique.append(path)
    return unique


def lint_handoff(repo_root: Path | None = None) -> list[str]:
    root = repo_root or REPO_ROOT
    errors: list[str] = []
    declared_ids = set()
    for manifest in discover_component_manifests(root):
        data = json.loads(manifest.read_text(encoding="utf-8"))
        sid = data.get("service_id")
        if isinstance(sid, str):
            declared_ids.add(sid)
    declared_ids.update({"owod", "control", "service", "harness"})
    adr_files = {path.name for path in (root / "docs/adr").glob("*.md")} if (root / "docs/adr").is_dir() else set()

    for path in _iter_handoff_files(root):
        rel = path.relative_to(root).as_posix()
        for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
            for match in LINK_RE.finditer(line):
                target = match.group(1).split("#", 1)[0].strip()
                if not target or "://" in target or target.startswith("mailto:"):
                    continue
                resolved = (path.parent / target).resolve()
                try:
                    resolved.relative_to(root.resolve())
                except ValueError:
                    errors.append(f"{rel}:{lineno}: link escapes repo: {target}")
                    continue
                if not resolved.exists():
                    errors.append(f"{rel}:{lineno}: broken link {target}")
            for match in BACKTICK_PATH_RE.finditer(line):
                target = match.group(1)
                if target.startswith("http") or "*" in target:
                    continue
                if not target.endswith((".md", ".json", ".py", ".sh", ".rs")):
                    continue
                candidates = [path.parent / target, root / target]
                parts = path.relative_to(root).parts
                if len(parts) >= 2 and parts[0] in {"apps", "swift", "crates"}:
                    candidates.append(root / parts[0] / parts[1] / target)
                if not any(candidate.exists() for candidate in candidates):
                    errors.append(f"{rel}:{lineno}: missing path {target}")
            if path.name == "AGENTS.md" or path.name.endswith("guide.md"):
                for match in SERVICE_ID_RE.finditer(line):
                    sid = match.group(1)
                    if sid not in declared_ids and "example" not in line.lower() and sid != "synth":
                        errors.append(f"{rel}:{lineno}: undeclared service_id {sid}")
            numbered_adrs = {
                name[:4] for name in adr_files if len(name) >= 5 and name[:4].isdigit() and name[4] == "-"
            }
            if numbered_adrs and "ADR-" in line:
                for adr in re.findall(r"ADR-(\d{4})", line):
                    if adr not in numbered_adrs:
                        errors.append(f"{rel}:{lineno}: ADR-{adr} is not present under docs/adr")
    readme = root / "spec/control-parity/README.md"
    if readme.is_file():
        text = readme.read_text(encoding="utf-8")
        if "--speak" in text or "--macros" in text:
            errors.append("spec/control-parity/README.md: retired --speak/--macros flags are still documented")
    return errors


def main(argv: list[str] | None = None) -> int:
    args = argv if argv is not None else sys.argv[1:]
    if not args or args[0] in {"-h", "--help"}:
        print("usage: owo_workspace_spec.py discover|debt|artifact|artifact-write|handoff")
        return 2
    cmd = args[0]
    try:
        if cmd == "discover":
            for path in discover_component_manifests():
                print(path.relative_to(REPO_ROOT).as_posix())
        elif cmd == "debt":
            check_debt_disjoint()
            check_debt_monotonic()
            print(f"debt {len(load_debt())} disjoint from {len(registered_cases())} CASES")
        elif cmd == "artifact-write":
            print(write_spec_artifact())
        elif cmd == "artifact":
            check_spec_artifact()
            print("spec artifact fresh")
        elif cmd == "handoff":
            errors = lint_handoff()
            if errors:
                raise SpecError("handoff lint failed:\n  " + "\n  ".join(errors))
            print("handoff lint passed")
        else:
            raise SpecError(f"unknown command {cmd}")
    except SpecError as err:
        print(err, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
