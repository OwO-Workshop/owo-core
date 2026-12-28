"""Heal installed OwO binaries and .app bundles onto the unified Dev <-> Prod DR."""

from __future__ import annotations

import os
from pathlib import Path
from typing import List

from owo_packaging.codesign import (
    CodesignAdapter,
    ResolvedIdentity,
    SignOptions,
    extract_dvv_team_id,
    resolve_identity,
    sign_target,
)
from owo_packaging.dr import extract_dr_ou_unique, missing_unified_dr_token
from owo_packaging.errors import fail
from owo_packaging.registry import (
    HEAL_APP_RELATIVE,
    HEAL_RELEASE_RELATIVE,
    canonical_identifier_for_basename,
)


def _refuse_symlink(path: Path) -> None:
    if path.is_symlink():
        fail(
            f"refusing to heal symlink target '{path}'",
            "installed OwO artifacts must be real files or .app directories.",
            "reinstall or re-activate the canonical OwO release before healing.",
        )


def heal_installed(
    adapter: CodesignAdapter,
    options: SignOptions,
    owo_home: str = "",
    apps_dir: str = "",
) -> None:
    """Re-sign legacy DR-mismatched installed targets after fail-closed preflight."""
    resolved = resolve_identity(adapter, options)
    if resolved.is_adhoc or (not resolved.is_apple) or not resolved.team_id:
        fail(
            "--heal-installed requires a valid Apple signing certificate",
            f"refusing to heal installed OwO targets with ad-hoc or non-Apple identity '{resolved.cn}'.",
            "unlock a Developer ID Application or Apple Development certificate in Keychain and retry.",
        )
    heal_home = Path(owo_home or os.environ.get("OWO_HOME") or (Path.home() / ".owo"))
    heal_apps = Path(apps_dir or "/Applications")
    releases_dir = heal_home / "global" / "releases"
    current_rel = releases_dir / "current"
    current_real = None
    if current_rel.is_dir():
        releases_real = releases_dir.resolve()
        current_real = current_rel.resolve()
        try:
            current_real.relative_to(releases_real)
        except ValueError:
            fail(
                f"refusing to heal release outside '{releases_real}'",
                f"current release resolved to '{current_real}'.",
                f"repair '{releases_dir}/current' before healing.",
            )
        for sub in ("bin", "libexec"):
            if (current_real / sub).is_symlink():
                fail(
                    f"refusing to heal symlinked directory '{current_real / sub}'",
                    "installed release subdirectories must be real directories.",
                    "re-activate the canonical release before healing.",
                )

    preflight = [
        heal_apps / "OwO Mux.app",
        heal_apps / "OwO Mux.app" / "Contents",
        heal_apps / "OwO Mux.app" / "Contents" / "Helpers",
        heal_apps / "OwO Mux.app" / "Contents" / "Library",
        heal_apps / "OwO Mux.app" / "Contents" / "Library" / "SystemExtensions",
        heal_apps / "OwO Speak.app",
        heal_apps / "OwO Speak.app" / "Contents",
        heal_apps / "OwO Speak.app" / "Contents" / "XPCServices",
        heal_apps / "OwO Speak.app" / "Contents" / "Library",
        heal_apps / "OwO Speak.app" / "Contents" / "Library" / "SystemExtensions",
    ]
    for path in preflight:
        _refuse_symlink(path)

    candidates: List[Path] = [heal_apps / rel for rel in HEAL_APP_RELATIVE]
    if current_real is not None:
        candidates.extend(current_real / rel for rel in HEAL_RELEASE_RELATIVE)

    for cand in candidates:
        _refuse_symlink(cand)
        if cand.exists() and (cand / "Contents" / "Library" / "SystemExtensions").is_dir():
            fail(
                f"refusing to heal bundle containing SystemExtensions: '{cand}'",
                "in-place re-signing of SystemExtension bundles is disallowed.",
                "rebuild and install via the official signed bundle pipeline.",
            )

    healed = 0
    already_ok = 0
    skipped = 0
    for cand in candidates:
        if not cand.exists():
            skipped += 1
            continue
        cand_id = canonical_identifier_for_basename(cand.name)
        dvv = adapter.run(["codesign", "-dvv", "--", str(cand)])
        dvv_out = (dvv.stderr or "") + (dvv.stdout or "")
        dr = adapter.run(["codesign", "-d", "-r-", "--", str(cand)])
        dr_out = dr.stdout or ""
        existing_team = extract_dvv_team_id(dvv_out)
        existing_dr_ou = extract_dr_ou_unique(dr_out)
        verify = adapter.run(["codesign", "--verify", "--deep", "--strict", "-v", "--", str(cand)])
        runtime_ok = "runtime" in dvv_out
        ident_ok = any(line == f"Identifier={cand_id}" for line in dvv_out.splitlines())
        if (
            verify.returncode == 0
            and ident_ok
            and runtime_ok
            and existing_team == resolved.team_id
            and existing_dr_ou
            and existing_dr_ou == resolved.team_id
            and not missing_unified_dr_token(dr_out, resolved.team_id)
            and "cdhash" not in dr_out.lower()
        ):
            already_ok += 1
            continue
        if not existing_team or existing_team == "not set":
            fail(
                f"refusing to heal unsigned or ad-hoc target '{cand}'",
                "installed artifact has no Apple TeamIdentifier to verify ownership.",
                f"reinstall or explicitly sign '{cand}' via scripts/codesign-owo.sh.",
            )
        if existing_team != resolved.team_id:
            fail(
                f"refusing cross-team heal for '{cand}'",
                f"installed TeamIdentifier='{existing_team}' does not match active signing Team ID '{resolved.team_id}'.",
                f"sign with the owning Team ID certificate or pass --team-id '{existing_team}'.",
            )
        strict = adapter.run(["codesign", "--verify", "--deep", "--strict", "--", str(cand)])
        if strict.returncode != 0:
            fail(
                f"refusing to heal tampered artifact '{cand}'",
                "on-disk cryptographic seal failed 'codesign --verify --deep --strict'.",
                f"rebuild and reinstall '{cand}' cleanly rather than re-signing in place.",
            )
        if options.dry_run:
            print(
                f"dry-run: heal {cand} (id={cand_id} existing_team={existing_team} "
                f"existing_dr_ou={existing_dr_ou or 'none'} -> team={resolved.team_id})"
            )
            healed += 1
        else:
            child_opts = SignOptions(
                identifier=cand_id,
                identity=options.identity,
                team_id=options.team_id,
                timestamp_mode=options.timestamp_mode,
                allow_adhoc=False,
                dry_run=False,
            )
            sign_target(adapter, cand, child_opts)
            healed += 1
    print(
        f"ok: heal-installed complete (healed={healed} already_ok={already_ok} "
        f"skipped={skipped} team={resolved.team_id})"
    )
