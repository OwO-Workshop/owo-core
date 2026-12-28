"""Identity resolution, unified DR signing, and the injectable CodesignAdapter seam."""

from __future__ import annotations

import os
import plistlib
import re
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import List, Optional, Sequence, Tuple

from owo_packaging.dr import (
    dr_contains_identifier,
    extract_dr_ou_unique,
    missing_unified_dr_token,
    unified_dr_expression,
)
from owo_packaging.errors import fail
from owo_packaging.registry import canonical_identifier_for_basename

IDENTIFIER_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
RUNTIME_FLAG_RE = re.compile(
    r"^CodeDirectory .*flags=0x[0-9a-fA-F]+\(([^)]*,)?runtime(,[^)]*)?\)"
)


@dataclass
class ResolvedIdentity:
    """A Keychain or ad-hoc identity ready for codesign."""

    identity: str
    cn: str
    team_id: str
    is_adhoc: bool
    is_apple: bool


@dataclass
class SignOptions:
    """Caller-controlled signing flags shared by CLI, packagers, and heal."""

    identifier: str = ""
    identity: str = ""
    team_id: str = ""
    entitlements: str = ""
    entitlements_if_missing: str = ""
    timestamp_mode: str = "auto"
    allow_adhoc: bool = False
    dry_run: bool = False


class CodesignAdapter:
    """Seam over macOS codesign, security, openssl, xattr, and plutil."""

    def which(self, name: str) -> Optional[str]:
        return shutil.which(name)

    def run(
        self,
        args: Sequence[str],
        *,
        input_text: Optional[str] = None,
        check: bool = False,
    ) -> subprocess.CompletedProcess:
        return subprocess.run(
            list(args),
            input=input_text,
            capture_output=True,
            text=True,
            check=check,
        )


def _is_dev_id_cn(cn: str) -> bool:
    return cn == "Developer ID Application" or cn.startswith("Developer ID Application:")


def _is_apple_signing_cn(cn: str) -> bool:
    return (
        _is_dev_id_cn(cn)
        or cn == "Apple Development"
        or cn.startswith("Apple Development:")
    )


def _extract_team_id_from_cn(cn: str) -> str:
    if not _is_dev_id_cn(cn):
        return ""
    match = re.search(r"\(([A-Z0-9]{10})\)\s*$", cn)
    return match.group(1) if match else ""


def _parse_subject_ou(subject_line: str) -> str:
    subj_line = re.sub(r"^subject\s*=\s*", "", subject_line.strip())
    delim = "/" if subj_line.startswith("/") else ","
    raw = subj_line[1:] if delim == "/" else subj_line
    parts: List[str] = []
    buf: List[str] = []
    in_quotes = False
    esc = False
    for ch in raw:
        if esc:
            buf.append(ch)
            esc = False
        elif ch == "\\":
            esc = True
        elif delim == "," and ch == '"':
            in_quotes = not in_quotes
        elif not in_quotes and (ch == delim or (delim == "," and ch == "+")):
            parts.append("".join(buf).strip())
            buf = []
        else:
            buf.append(ch)
    if buf:
        parts.append("".join(buf).strip())
    for rdn in parts:
        match = re.fullmatch(r"OU\s*=\s*([A-Z0-9]{10})", rdn)
        if match:
            return match.group(1)
    return ""


def _extract_team_id_from_cert(adapter: CodesignAdapter, sha1: str, cn: str) -> str:
    if not adapter.which("security") or not adapter.which("openssl"):
        return ""
    cert = adapter.run(["security", "find-certificate", "-a", "-Z", "-p", "-c", cn])
    if cert.returncode != 0 or not cert.stdout.strip():
        return ""
    pem_for_sha = ""
    current_sha = ""
    pem_lines: List[str] = []
    in_pem = False
    for line in cert.stdout.splitlines(keepends=True):
        match = re.match(r"^SHA-1 hash:\s*([0-9A-Fa-f]{40})\b", line)
        if match:
            current_sha = match.group(1).upper()
            pem_lines = []
            in_pem = False
            continue
        if "-----BEGIN CERTIFICATE-----" in line:
            in_pem = True
            pem_lines = [line]
        elif in_pem:
            pem_lines.append(line)
            if "-----END CERTIFICATE-----" in line:
                in_pem = False
                if current_sha == sha1.upper():
                    pem_for_sha = "".join(pem_lines)
                    break
    if not pem_for_sha:
        return ""
    subj = adapter.run(
        ["openssl", "x509", "-noout", "-subject", "-nameopt", "RFC2253"],
        input_text=pem_for_sha,
    )
    if subj.returncode != 0:
        return ""
    return _parse_subject_ou(subj.stdout)


def _list_keychain_identities(adapter: CodesignAdapter) -> List[Tuple[str, str]]:
    if not adapter.which("security"):
        return []
    proc = adapter.run(["security", "find-identity", "-v", "-p", "codesigning"])
    if proc.returncode != 0:
        return []
    seen = set()
    out: List[Tuple[str, str]] = []
    for line in proc.stdout.splitlines():
        match = re.match(r'^\s*\d+\)\s+([0-9A-Fa-f]{40})\s+"([^"]+)"', line)
        if match:
            pair = (match.group(1).upper(), match.group(2))
            if pair not in seen:
                seen.add(pair)
                out.append(pair)
    return out


def _match_prefix(identities: List[Tuple[str, str]], prefix: str) -> List[Tuple[str, str]]:
    return [
        (sha1, cn)
        for sha1, cn in identities
        if cn == prefix or cn.startswith(prefix + ":") or cn.startswith(prefix + " ")
    ]


def _filter_by_team(
    adapter: CodesignAdapter,
    identities: List[Tuple[str, str]],
    team: str,
    *,
    allow_missing_ou: bool = False,
) -> List[Tuple[str, str]]:
    if not team:
        return identities
    exact: List[Tuple[str, str]] = []
    missing_ou: List[Tuple[str, str]] = []
    for sha1, cn in identities:
        found = _extract_team_id_from_cert(adapter, sha1, cn) or _extract_team_id_from_cn(cn)
        if found == team:
            exact.append((sha1, cn))
        elif allow_missing_ou and not found:
            missing_ou.append((sha1, cn))
    return exact if exact else missing_ou


def _select_single(candidates: List[Tuple[str, str]], label: str) -> Tuple[str, str]:
    unique_by_sha = {}
    for sha1, cn in candidates:
        unique_by_sha.setdefault(sha1, cn)
    if len(unique_by_sha) == 1:
        sha1, cn = next(iter(unique_by_sha.items()))
        return sha1, cn
    listed = "; ".join(f"{sha1} ({cn})" for sha1, cn in unique_by_sha.items())
    fail(
        f"ambiguous signing identity for '{label}'",
        f"multiple valid Keychain identities matched: {listed}",
        "pass --team-id <TEAM_ID> or set OWO_CODESIGN_IDENTITY to a specific 40-char SHA-1.",
    )
    raise AssertionError("unreachable")


def resolve_identity(adapter: CodesignAdapter, options: SignOptions) -> ResolvedIdentity:
    """Resolve the signing identity using the codesign-owo.sh precedence order."""
    requested = (options.identity or "").strip()
    if not requested:
        requested = os.environ.get("OWO_CODESIGN_IDENTITY", "").strip() or os.environ.get(
            "OWO_DEV_CERT", ""
        ).strip()
    raw_requested = options.identity or os.environ.get("OWO_CODESIGN_IDENTITY", "") or os.environ.get(
        "OWO_DEV_CERT", ""
    )
    team_override = (
        options.team_id
        or os.environ.get("OWO_TEAM_ID", "")
        or os.environ.get("OWO_DEVELOPMENT_TEAM", "")
        or os.environ.get("APPLE_TEAM_ID", "")
    ).strip()
    if team_override and not re.fullmatch(r"[A-Za-z0-9]+", team_override):
        fail(
            f"invalid Team ID '{team_override}'",
            "Team ID must be alphanumeric.",
            "pass a valid Apple Team ID (subject.OU) via --team-id or OWO_TEAM_ID.",
            2,
        )
    if team_override and not re.fullmatch(r"[A-Za-z0-9]{10}", team_override):
        fail(
            f"invalid Team ID '{team_override}'",
            "OWO_TEAM_ID / --team-id must be a 10-character alphanumeric Apple Team ID.",
            "pass a 10-character Apple Team ID (subject.OU).",
            2,
        )
    if raw_requested and not requested:
        fail(
            "signing identity is whitespace-only",
            "explicit --identity / OWO_CODESIGN_IDENTITY / OWO_DEV_CERT cannot be blank whitespace.",
            "unset the variable for Keychain auto-detection or pass a valid certificate identity.",
        )
    if requested == "-":
        if not options.allow_adhoc:
            fail(
                "ad-hoc signing identity '-' is disallowed by default",
                "ad-hoc signatures break macOS TCC and Keychain grant stability across rebuilds.",
                "use a Developer ID Application or Apple Development certificate, or pass --allow-adhoc explicitly for CI smoke checks.",
            )
        return ResolvedIdentity("-", "-", "", True, False)

    identities = _list_keychain_identities(adapter)
    if requested:
        req_upper = requested.upper()
        if re.fullmatch(r"[0-9A-F]{40}", req_upper):
            matches = [(sha1, cn) for sha1, cn in identities if sha1 == req_upper]
        else:
            exact = [(sha1, cn) for sha1, cn in identities if cn == requested]
            matches = exact if exact else _match_prefix(identities, requested)
        matches = _filter_by_team(adapter, matches, team_override, allow_missing_ou=True)
        if not matches:
            fail(
                f"signing identity '{requested}' not found in Keychain",
                "no valid codesigning certificate matched the requested identity (or --team-id filter).",
                "check `security find-identity -v -p codesigning`, unlock your Keychain, or unset OWO_CODESIGN_IDENTITY / OWO_DEV_CERT.",
            )
        sha1, cn = _select_single(matches, requested)
    else:
        dev_id_matches = _filter_by_team(
            adapter,
            _match_prefix(identities, "Developer ID Application"),
            team_override,
            allow_missing_ou=True,
        )
        if dev_id_matches:
            sha1, cn = _select_single(dev_id_matches, "Developer ID Application")
        else:
            apple_dev_matches = _filter_by_team(
                adapter,
                _match_prefix(identities, "Apple Development"),
                team_override,
                allow_missing_ou=True,
            )
            if apple_dev_matches:
                sha1, cn = _select_single(apple_dev_matches, "Apple Development")
            elif options.allow_adhoc:
                return ResolvedIdentity("-", "-", "", True, False)
            else:
                fail(
                    "no Developer ID Application or Apple Development signing identity found",
                    "refusing to silently fall back to ad-hoc '-' or self-signed 'OwO Dev'.",
                    "install and unlock a Developer ID Application or Apple Development certificate in Keychain, set OWO_CODESIGN_IDENTITY, or pass --allow-adhoc for CI smoke checks.",
                )
                raise AssertionError("unreachable")

    is_apple = _is_apple_signing_cn(cn)
    if cn == "OwO Dev" and not options.allow_adhoc:
        fail(
            "self-signed identity 'OwO Dev' is disallowed by default",
            "self-signed certificates break macOS TCC and Keychain grant stability across rebuilds.",
            "use a Developer ID Application or Apple Development certificate, or pass --allow-adhoc explicitly for local smoke checks.",
        )
    team_id = (
        team_override
        or _extract_team_id_from_cert(adapter, sha1, cn)
        or _extract_team_id_from_cn(cn)
    )
    if is_apple and not team_id:
        fail(
            f"unable to extract Apple Team ID (subject.OU) for '{cn}'",
            "the unified Dev <-> Prod Designated Requirement requires certificate leaf[subject.OU].",
            "pass --team-id <TEAM_ID> or export OWO_TEAM_ID=<TEAM_ID>.",
        )
    return ResolvedIdentity(sha1, cn, team_id, False, is_apple)


def resolve_identifier(target: Path, explicit: str) -> str:
    """Return the canonical signing identifier for a target path."""
    if explicit:
        identifier = explicit
    else:
        identifier = canonical_identifier_for_basename(target.name.rstrip("/"))
    if not IDENTIFIER_RE.fullmatch(identifier):
        fail(
            f"invalid signing identifier '{identifier}'",
            "identifier must match ^[A-Za-z0-9][A-Za-z0-9._-]*$.",
            "pass a canonical reverse-DNS identifier such as dev.owo.mux.",
            2,
        )
    return identifier


def _timestamp_arg(options: SignOptions, resolved: ResolvedIdentity) -> str:
    if options.timestamp_mode == "on":
        return "--timestamp"
    if options.timestamp_mode == "off":
        return "--timestamp=none"
    if resolved.cn == "Developer ID Application" or resolved.cn.startswith(
        "Developer ID Application:"
    ):
        return "--timestamp"
    return "--timestamp=none"


def _entitlements_present(adapter: CodesignAdapter, target: Path) -> bool:
    proc = adapter.run(["codesign", "-d", "--entitlements", "-", "--xml", "--", str(target)])
    return proc.returncode == 0 and "<plist" in (proc.stdout or "")


def build_codesign_command(
    adapter: CodesignAdapter,
    target: Path,
    identifier: str,
    resolved: ResolvedIdentity,
    options: SignOptions,
) -> Tuple[List[str], bool, str]:
    """Return the codesign argv, whether unified DR is expected, and the requirements arg."""
    if (not resolved.is_adhoc) and resolved.is_apple and resolved.team_id:
        dr_expr = unified_dr_expression(identifier, resolved.team_id)
        expect_unified = True
    else:
        dr_expr = f'identifier "{identifier}"'
        expect_unified = False
    requirements_arg = f"=designated => {dr_expr}"
    cmd = [
        "codesign",
        "--force",
        "--sign",
        resolved.identity,
        "--options",
        "runtime",
        _timestamp_arg(options, resolved),
        "--identifier",
        identifier,
        "--requirements",
        requirements_arg,
    ]
    if options.entitlements:
        cmd.extend(["--entitlements", options.entitlements])
    elif options.entitlements_if_missing:
        if target.exists() and _entitlements_present(adapter, target):
            cmd.append("--preserve-metadata=entitlements")
        else:
            cmd.extend(["--entitlements", options.entitlements_if_missing])
    else:
        cmd.append("--preserve-metadata=entitlements")
    cmd.extend(["--", str(target)])
    return cmd, expect_unified, requirements_arg


def _require_entitlements_file(path: str, flag: str) -> None:
    if not path:
        return
    entitlements = Path(path)
    if not entitlements.is_file():
        fail(
            f"entitlements file not found: {path}",
            f"explicit {flag} path does not exist or is not a regular file.",
            f"provide a valid entitlements .plist file or omit {flag}.",
        )


def extract_dvv_team_id(dvv_out: str) -> str:
    """Return TeamIdentifier from codesign -dvv output."""
    for line in dvv_out.splitlines():
        if line.startswith("TeamIdentifier="):
            return line.split("=", 1)[1].strip()
    return ""


def preflight_sign(
    adapter: CodesignAdapter,
    target: Path,
    options: SignOptions,
) -> Tuple[str, ResolvedIdentity]:
    """Resolve identifier, identity, and entitlements before mutating a bundle."""
    if not adapter.which("codesign"):
        fail(
            "codesign not found",
            "macOS codesign tool is missing from PATH.",
            "run on macOS with Xcode Command Line Tools installed.",
        )
    identifier = resolve_identifier(target, options.identifier)
    resolved = resolve_identity(adapter, options)
    _require_entitlements_file(options.entitlements, "--entitlements")
    _require_entitlements_file(options.entitlements_if_missing, "--entitlements-if-missing")
    return identifier, resolved


def sign_target(
    adapter: CodesignAdapter,
    target: Path,
    options: SignOptions,
) -> ResolvedIdentity:
    """Sign one binary or bundle and fail closed on verification errors."""
    identifier, resolved = preflight_sign(adapter, target, options)
    cmd, expect_unified, requirements_arg = build_codesign_command(
        adapter, target, identifier, resolved, options
    )
    if options.dry_run:
        print(
            f"dry-run: identity={resolved.identity} cn={resolved.cn} "
            f"team_id={resolved.team_id or 'none'} identifier={identifier}"
        )
        print(f"dry-run: dr={requirements_arg}")
        print("dry-run: cmd=" + " ".join(cmd))
        return resolved
    if not target.exists():
        fail(
            f"signing target not found: {target}",
            "path does not exist on disk.",
            "build or stage the binary/.app bundle before invoking scripts/codesign-owo.sh.",
        )
    if adapter.which("xattr"):
        xattr = adapter.run(["xattr", "-crs", "--", str(target)])
        if xattr.returncode != 0:
            fail(
                f"failed to strip extended attributes on '{target}'",
                "xattr -crs exited non-zero.",
                f"verify write permissions on '{target}' and retry.",
            )
    signed = adapter.run(cmd)
    if signed.returncode != 0:
        fail(
            f"codesign failed for '{target}'",
            f"signing with identity '{resolved.cn}' ({resolved.identity}) failed.",
            "unlock Keychain or check certificate validity via 'security find-identity -v -p codesigning'.",
        )
    verify_signed_target(adapter, target, identifier, resolved, expect_unified)
    print(
        f"ok: signed & verified {target} (id={identifier}, identity={resolved.cn}, "
        f"team={resolved.team_id or 'adhoc'}, runtime=yes)"
    )
    return resolved


def verify_signed_target(
    adapter: CodesignAdapter,
    target: Path,
    identifier: str,
    resolved: ResolvedIdentity,
    expect_unified: bool,
) -> None:
    """Verify signature, runtime flag, identifier, and unified DR subject.OU."""
    verify = adapter.run(["codesign", "--verify", "--deep", "--strict", "-v", "--", str(target)])
    if verify.returncode != 0:
        fail(
            f"codesign verification failed for '{target}'",
            "signed artifact failed 'codesign --verify --deep --strict -v'.",
            "re-check bundle layout, nested executables, Designated Requirement subject.OU, and certificate chain.",
        )
    dvv = adapter.run(["codesign", "-dvv", "--", str(target)])
    if dvv.returncode != 0:
        fail(
            f"failed to inspect signature metadata for '{target}'",
            "codesign -dvv exited non-zero.",
            f"inspect '{target}' manually with 'codesign -dvv'.",
        )
    dvv_out = (dvv.stderr or "") + (dvv.stdout or "")
    dr = adapter.run(["codesign", "-d", "-r-", "--", str(target)])
    if dr.returncode != 0:
        fail(
            f"failed to inspect Designated Requirement for '{target}'",
            "codesign -d -r- exited non-zero.",
            f"inspect '{target}' manually with 'codesign -d -r-'.",
        )
    dr_out = dr.stdout or ""
    if f"Identifier={identifier}" not in dvv_out.splitlines() and f"Identifier={identifier}" not in dvv_out:
        # codesign -dvv writes Identifier= on its own line; accept exact line match first.
        if not any(line == f"Identifier={identifier}" for line in dvv_out.splitlines()):
            fail(
                f"signed identifier mismatch for '{target}'",
                f"codesign -dvv did not report Identifier={identifier}.",
                "ensure scripts/codesign-owo.sh stamps --identifier explicitly.",
            )
    if not any(RUNTIME_FLAG_RE.match(line) for line in dvv_out.splitlines()):
        fail(
            f"Hardened Runtime flag missing on '{target}'",
            "codesign -dvv did not report 'runtime' in CodeDirectory flags.",
            "ensure --sign precedes --options runtime on macOS 15.7+.",
        )
    if not dr_contains_identifier(dr_out, identifier):
        fail(
            f"Designated Requirement missing canonical identifier on '{target}'",
            f"codesign -d -r- output did not contain identifier '{identifier}': {dr_out}",
            "re-sign via scripts/codesign-owo.sh.",
        )
    if expect_unified:
        missing = missing_unified_dr_token(dr_out, resolved.team_id)
        if missing:
            fail(
                f"Designated Requirement missing unified Dev <-> Prod token '{missing}' on '{target}'",
                f"codesign -d -r- output: {dr_out}",
                "re-sign via scripts/codesign-owo.sh with a valid Apple Team ID.",
            )
        if re.search(r"\bcdhash\b", dr_out, flags=re.IGNORECASE):
            fail(
                f"Designated Requirement unexpectedly pins cdhash on '{target}'",
                f"codesign -d -r- output: {dr_out}",
                "re-sign via scripts/codesign-owo.sh with a valid Apple signing certificate.",
            )
        dvv_team_id = extract_dvv_team_id(dvv_out)
        if not dvv_team_id or dvv_team_id == "not set":
            fail(
                f"missing TeamIdentifier on '{target}'",
                f"codesign -dvv reported '{dvv_team_id or 'empty'}' instead of Apple Team ID '{resolved.team_id}'.",
                "re-sign with a valid Developer ID Application or Apple Development certificate.",
            )
        dr_ou = extract_dr_ou_unique(dr_out)
        if not dr_ou or dr_ou != dvv_team_id or dr_ou != resolved.team_id:
            fail(
                f"Designated Requirement subject.OU mismatch on '{target}'",
                f"DR subject.OU='{dr_ou or 'none'}' does not match TeamIdentifier='{dvv_team_id}' (expected '{resolved.team_id}').",
                "ensure X.509 subject.OU is extracted and re-sign via scripts/codesign-owo.sh.",
            )


def nested_sign_order(app_dir: Path) -> List[Path]:
    """Return inside-out signing targets: nested children first, outer bundle last."""
    order: List[Path] = []
    frameworks = app_dir / "Contents" / "Frameworks"
    if frameworks.is_dir():
        order.extend(sorted(p for p in frameworks.iterdir() if p.exists()))
    helpers = app_dir / "Contents" / "Helpers"
    if helpers.is_dir():
        order.extend(sorted(p for p in helpers.glob("*.app")))
    xpc = app_dir / "Contents" / "XPCServices"
    if xpc.is_dir():
        order.extend(sorted(p for p in xpc.glob("*.xpc")))
    sysx = app_dir / "Contents" / "Library" / "SystemExtensions"
    if sysx.is_dir():
        order.extend(sorted(p for p in sysx.glob("*.systemextension")))
    order.append(app_dir)
    return order


def sign_app_inside_out(
    adapter: CodesignAdapter,
    app_dir: Path,
    options: SignOptions,
    child_options: Optional[dict] = None,
) -> None:
    """Sign nested children first, then the outer .app."""
    child_options = child_options or {}
    targets = nested_sign_order(app_dir)
    if len(targets) >= 2 and targets[-1] != app_dir:
        fail(
            "inside-out signing order is invalid",
            "the outer .app was not last in the signing sequence.",
            "sign Frameworks, Helpers, XPCServices, and SystemExtensions before the outer .app.",
        )
    for target in targets:
        child = child_options.get(str(target), {})
        child_opts = SignOptions(
            identifier=child.get("identifier", options.identifier if target == app_dir else ""),
            identity=options.identity,
            team_id=options.team_id,
            entitlements=child.get("entitlements", options.entitlements if target == app_dir else ""),
            entitlements_if_missing=options.entitlements_if_missing if target == app_dir else "",
            timestamp_mode=options.timestamp_mode,
            allow_adhoc=options.allow_adhoc,
            dry_run=options.dry_run,
        )
        if target != app_dir and not child_opts.identifier:
            child_opts.identifier = canonical_identifier_for_basename(target.name)
        sign_target(adapter, target, child_opts)


def load_entitlements(path: Path) -> dict:
    """Load an entitlements plist or fail closed."""
    if not path.is_file():
        fail(
            f"entitlements file not found: {path}",
            "explicit entitlements path does not exist or is not a regular file.",
            "provide a valid entitlements .plist file or omit --entitlements to preserve existing entitlements.",
        )
    try:
        data = plistlib.loads(path.read_bytes())
    except Exception as exc:  # noqa: BLE001 - plist parse must fail closed
        fail(
            f"malformed entitlements plist '{path}'",
            f"XML plist parse failed: {exc}",
            "repair the XML syntax of the entitlements plist.",
        )
        raise AssertionError("unreachable")
    if not isinstance(data, dict):
        fail(
            f"invalid entitlements root type on '{path}'",
            "entitlements root must be a plist <dict>.",
            "replace the entitlements file with a top-level <dict>.",
        )
    return data
