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
INVENTORY = Path(__file__).resolve().parents[1] / "spec/control-parity/inventory.json"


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


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    for service in SOURCES:
        parser.add_argument("--" + service, type=Path)
    args = parser.parse_args(argv)
    selected = [
        (service, path, getattr(args, service))
        for service, path in SOURCES.items()
        if getattr(args, service) is not None
    ]
    if not selected:
        parser.error("pass at least one companion repo flag: " + ", ".join("--" + s for s in SOURCES))
    services = json.loads(INVENTORY.read_text())["services"]
    failed = False
    for service, path, repo in selected:
        snapshot, = (entry for entry in services if entry["service"] == service)
        revision = git(repo, "rev-parse", "--verify", "HEAD").strip()
        actions = declarations(service, git(repo, "show", f"{revision}:{path}"))
        errors = compare(snapshot, revision, actions)
        print(f"{service} {revision} {len(actions)} declared-only")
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
