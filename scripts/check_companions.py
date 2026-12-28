"""Compare Tier 5 declarations with structured ability dumps, offline."""
from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

SCRIPTS_DIR = str(Path(__file__).resolve().parent)
if SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, SCRIPTS_DIR)

from owo_workspace_spec import (
    EXTERNAL_SERVICES,
    HARNESS_SOURCE,
    INVENTORY,
    REPO_ROOT,
    WORKSPACE_PRODUCTS,
    SpecError,
    compare_actions,
    dump_workspace_abilities,
    harness_declarations,
    inventory_by_service,
    service_control_actions,
)


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, *args], text=True)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--monorepo",
        action="store_true",
        help="validate all in-repo monorepo products from structured ability dumps",
    )
    for service in EXTERNAL_SERVICES:
        parser.add_argument("--" + service, type=Path)
    args = parser.parse_args(argv)
    external_selected = [
        (service, getattr(args, service))
        for service in EXTERNAL_SERVICES
        if getattr(args, service) is not None
    ]
    if not args.monorepo and not external_selected:
        flags = ", ".join(["--monorepo", *("--" + s for s in EXTERNAL_SERVICES)])
        parser.error("pass --monorepo and/or an external companion repo flag: " + flags)
    services = inventory_by_service(json.loads(INVENTORY.read_text(encoding="utf-8")))
    failed = False
    if args.monorepo:
        for service, spec in WORKSPACE_PRODUCTS.items():
            if service not in services:
                print(f"{service}: missing from inventory.json", file=sys.stderr)
                failed = True
                continue
            snapshot = services[service]
            actions = service_control_actions(
                service, dump_workspace_abilities(service, REPO_ROOT)
            )
            errors = []
            if snapshot["source"] != spec["root"]:
                errors.append(f"source changed from {snapshot['source']} to {spec['root']}")
            errors.extend(compare_actions(snapshot["actions"], actions))
            print(f"{service} {spec['root']} {len(actions)} declared-only")
            for error in errors:
                print(f"{service}: {error}", file=sys.stderr)
                failed = True
    for service, repo in external_selected:
        revision = git(repo, "rev-parse", "--verify", "HEAD").strip()
        text = git(repo, "show", f"{revision}:{HARNESS_SOURCE}")
        snapshot = services[service]
        actions = harness_declarations(text)
        errors = []
        if snapshot["source"] != revision:
            errors.append(f"source changed from {snapshot['source']} to {revision}")
        errors.extend(compare_actions(snapshot["actions"], actions))
        print(f"{service} {revision} {len(actions)} declared-only")
        for error in errors:
            print(f"{service}: {error}", file=sys.stderr)
            failed = True
    if failed:
        sys.exit("Review changed routes and replay evidence before updating inventory.json.")


if __name__ == "__main__":
    try:
        main()
    except (KeyError, ValueError, OSError, SpecError, subprocess.CalledProcessError) as error:
        sys.exit(f"Companion comparison failed: {error}")
