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
}
INVENTORY = Path(__file__).resolve().parents[1] / "spec/control-parity/inventory.json"


def declarations(service, text):
    if service == "print":
        body = re.sub(r"\bfn\s+cmd\s*\(", "", text)
        constructor = r"\bcmd\s*\("
        pattern = constructor + r'\s*"print\.([a-z0-9_]+)"'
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
