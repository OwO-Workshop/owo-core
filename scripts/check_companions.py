"""Compare Tier 5 declarations with committed companion sources, offline."""
import argparse
from collections import Counter
import json
from pathlib import Path
import re
import subprocess
import sys


SOURCES = {
    "speak": "Sources/OwoSpeakCore/SpeakController.swift",
    "macros": "Sources/OwoMacros/Core/MacroDispatcher.swift",
    "harness": "tools/mcp/src/tools.rs",
    "print": "src/service.rs",
    "osrs": "src/service.rs",
}
RUST_MANIFESTS = {
    "print": ("print_ability_manifest", "cmd"),
    "osrs": ("osrs_ability_manifest", "command_spec"),
}
REPO_ROOT = Path(__file__).resolve().parents[1]
INVENTORY = REPO_ROOT / "spec/control-parity/inventory.json"
MONOREPO_ROOTS = {
    "speak": "swift/owo-speak",
    "macros": "swift/owo-macros",
    "print": "apps/owo-print",
    "osrs": "apps/owo-osrs",
}
EXTERNAL_SERVICES = ("harness",)


def _rust_fn_body(text, fn_name):
    """Extract a Rust function's brace-delimited body with comments stripped."""
    match = re.search(rf"\bfn\s+{re.escape(fn_name)}\b", text)
    if not match:
        return None
    i, n = match.end(), len(text)
    out = []
    depth = 0
    started = False
    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "/":
            end = text.find("\n", i + 2)
            i = n if end == -1 else end + 1
            if started:
                out.append("\n")
            continue
        if ch == "/" and nxt == "*":
            end = text.find("*/", i + 2)
            if end == -1:
                return None
            i = end + 2
            continue
        if ch == '"':
            j = i + 1
            while j < n:
                if text[j] == "\\":
                    j += 2
                    continue
                if text[j] == '"':
                    j += 1
                    break
                j += 1
            if started:
                out.append(text[i:j])
            i = j
            continue
        if ch == "{":
            depth += 1
            started = True
        elif ch == "}":
            depth -= 1
            if started and depth == 0:
                return "".join(out)
        if started:
            out.append(ch)
        i += 1
    return None


def declarations(service, text):
    if service in RUST_MANIFESTS:
        fn_name, helper = RUST_MANIFESTS[service]
        body = _rust_fn_body(text, fn_name)
        if body is None or re.search(r"\bCommandSpec\s*\{", body):
            raise ValueError(f"{service}: inspect changed command declarations in {SOURCES[service]}")
        constructor = rf"(?<![.:])\b{re.escape(helper)}\s*\("
        pattern = constructor + r'\s*"' + re.escape(service) + r'\.([a-z0-9_]+)"'
    else:
        harness = service == "harness"
        constructor = r"\bServiceToolDef\s*\{" if harness else r"\bCommandSpec\s*\("
        prefix = "owo_harness_" if harness else service + "."
        pattern = constructor + r'\s*name:\s*"' + re.escape(prefix) + r'([a-z0-9_]+)"'
        body = text
    verbs = re.findall(pattern, body)
    if not verbs or len(verbs) != len(re.findall(constructor, body)):
        raise ValueError(f"{service}: inspect changed command declarations in {SOURCES[service]}")
    return [service + "." + verb for verb in verbs]


def compare(snapshot, revision, actions):
    errors = []
    if snapshot["source"] != revision:
        errors.append(f"source changed from {snapshot['source']} to {revision}")
    expected, found = Counter(snapshot["actions"]), Counter(actions)
    for name in sorted(expected.keys() | found.keys()):
        if expected[name] != 1 or found[name] != 1:
            errors.append(f"{name}: inventory={expected[name]}, declarations={found[name]}")
    return errors


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, *args], text=True)


def _read_monorepo_source(subdir, rel_path):
    root_resolved = REPO_ROOT.resolve()
    parts = (*Path(subdir).parts, *Path(rel_path).parts)
    if any(part in ("", ".", "..") for part in parts):
        raise ValueError(f"invalid monorepo source path: {subdir}/{rel_path}")
    cur = REPO_ROOT
    for part in parts:
        cur = cur / part
        if cur.is_symlink():
            raise ValueError(f"symlinked monorepo source path: {subdir}/{rel_path}")
    if not cur.is_file():
        raise ValueError(f"missing monorepo source: {subdir}/{rel_path}")
    if cur.resolve() != root_resolved.joinpath(*parts):
        raise ValueError(f"monorepo source resolves unexpectedly: {subdir}/{rel_path}")
    return cur.read_text(encoding="utf-8")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--monorepo",
        action="store_true",
        help="validate all in-repo monorepo products directly against their workspace paths",
    )
    for service in EXTERNAL_SERVICES:
        parser.add_argument("--" + service, type=Path)
    args = parser.parse_args(argv)
    external_selected = [
        (service, SOURCES[service], getattr(args, service))
        for service in EXTERNAL_SERVICES
        if getattr(args, service) is not None
    ]
    if not args.monorepo and not external_selected:
        flags = ", ".join(["--monorepo", *("--" + s for s in EXTERNAL_SERVICES)])
        parser.error("pass --monorepo and/or an external companion repo flag: " + flags)
    services = json.loads(INVENTORY.read_text(encoding="utf-8"))["services"]
    checks = []
    if args.monorepo:
        for service, subdir in MONOREPO_ROOTS.items():
            checks.append((service, subdir, _read_monorepo_source(subdir, SOURCES[service])))
    for service, path, repo in external_selected:
        revision = git(repo, "rev-parse", "--verify", "HEAD").strip()
        checks.append((service, revision, git(repo, "show", f"{revision}:{path}")))
    failed = False
    for service, source_ref, text in checks:
        snapshot, = (entry for entry in services if entry["service"] == service)
        actions = declarations(service, text)
        errors = compare(snapshot, source_ref, actions)
        print(f"{service} {source_ref} {len(actions)} declared-only")
        for error in errors:
            print(f"{service}: {error}", file=sys.stderr)
            failed = True
    if failed:
        sys.exit("Review changed routes and replay evidence before updating inventory.json.")


if __name__ == "__main__":
    try:
        main()
    except (KeyError, ValueError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(f"Companion comparison failed: {error}")
