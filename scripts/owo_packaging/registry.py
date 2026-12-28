"""Single declarative registry for OwO product identity, layout, signing, and zones."""

from __future__ import annotations

from dataclasses import dataclass, field
from pathlib import Path
from typing import Dict, Iterable, Optional, Tuple

from owo_packaging.errors import fail

WORKSPACE_ROOT = Path(__file__).resolve().parent.parent.parent


@dataclass(frozen=True)
class NestedChild:
    """A nested helper, XPC service, or System Extension signed before its parent."""

    kind: str
    relative_path: str
    identifier: str
    executable: str
    zone: str
    entitlements_rel: Optional[str] = None


@dataclass(frozen=True)
class Product:
    """One packagable OwO .app and the policy that assembly, signing, and lint must share."""

    product_id: str
    bundle_name: str
    identifier: str
    executable: str
    display_name: str
    service_id: str
    manifest_rel: str
    zone: str
    default_sign: bool
    check_default_no_sign: bool
    plist_template_rel: Optional[str] = None
    icon_rel: Optional[str] = None
    entitlements_rel: Optional[str] = None
    required_plist_keys: Tuple[str, ...] = ()
    required_true_keys: Tuple[str, ...] = ()
    usage_keys: Tuple[str, ...] = ()
    rewrite_bundle_executable_rel: bool = False
    stamp_build_commit: bool = False
    macho_system_linkage: bool = False
    copy_fonts: bool = False
    plugin_jar: bool = False
    apple_events_entitlement: bool = False
    children: Tuple[NestedChild, ...] = ()
    extra_manifest_checks: Tuple[str, ...] = ()
    generated_plist: bool = False
    lsuielement: Optional[bool] = None
    high_resolution: Optional[bool] = None


PTY_CHILD = NestedChild(
    kind="helper_app",
    relative_path="Contents/Helpers/OwO Pty.app",
    identifier="dev.owo.ptyd",
    executable="owo-ptyd",
    zone="B1",
)

SPEAK_XPC = NestedChild(
    kind="xpc",
    relative_path="Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc",
    identifier="dev.owo-workshop.owo-core-xpc",
    executable="owo-core-xpc",
    zone="B1",
)

SPEAK_SYSX = NestedChild(
    kind="systemextension",
    relative_path=(
        "Contents/Library/SystemExtensions/"
        "dev.owo-workshop.owo-speak.camera-extension.systemextension"
    ),
    identifier="dev.owo-workshop.owo-speak.camera-extension",
    executable="dev.owo-workshop.owo-speak.camera-extension",
    zone="B1_SYSX",
    entitlements_rel="swift/owo-speak/Packaging/OwOSpeakCameraExtension.entitlements",
)

PRODUCTS: Dict[str, Product] = {
    "mux": Product(
        product_id="mux",
        bundle_name="OwO Mux.app",
        identifier="dev.owo.mux",
        executable="owo-mux",
        display_name="OwO Mux",
        service_id="mux",
        manifest_rel="crates/owo-mux/owo-component.json",
        zone="B1",
        default_sign=False,
        check_default_no_sign=True,
        icon_rel="crates/owo-mux/assets/AppIcon.icns",
        usage_keys=(
            "NSAppleEventsUsageDescription",
            "NSDesktopFolderUsageDescription",
            "NSDocumentsFolderUsageDescription",
            "NSDownloadsFolderUsageDescription",
        ),
        required_true_keys=("NSHighResolutionCapable",),
        rewrite_bundle_executable_rel=True,
        macho_system_linkage=True,
        copy_fonts=True,
        apple_events_entitlement=True,
        children=(PTY_CHILD,),
        generated_plist=True,
        high_resolution=True,
    ),
    "buddy": Product(
        product_id="buddy",
        bundle_name="OwO Buddy.app",
        identifier="dev.owo.buddy",
        executable="owo-buddy-app",
        display_name="OwO Buddy",
        service_id="buddy",
        manifest_rel="crates/owo-buddyd/owo-component.json",
        zone="B1",
        default_sign=True,
        check_default_no_sign=True,
        icon_rel="crates/owo-buddyd/assets/AppIcon.icns",
        required_true_keys=("LSUIElement", "NSHighResolutionCapable"),
        rewrite_bundle_executable_rel=True,
        generated_plist=True,
        lsuielement=True,
        high_resolution=True,
    ),
    "print": Product(
        product_id="print",
        bundle_name="OwO Print.app",
        identifier="dev.owo.printd",
        executable="owo-printd",
        display_name="OwO Print",
        service_id="print",
        manifest_rel="apps/owo-print/owo-component.json",
        zone="B2",
        default_sign=True,
        check_default_no_sign=True,
        plist_template_rel="apps/owo-print/packaging/Info.plist",
        usage_keys=("NSLocalNetworkUsageDescription",),
        required_true_keys=("LSUIElement",),
        extra_manifest_checks=("associated_bundle_identifiers",),
    ),
    "osrs": Product(
        product_id="osrs",
        bundle_name="OwO OSRS.app",
        identifier="dev.owo.osrsd",
        executable="owo-osrsd",
        display_name="OwO OSRS",
        service_id="osrs",
        manifest_rel="apps/owo-osrs/owo-component.json",
        zone="B1",
        default_sign=True,
        check_default_no_sign=True,
        plist_template_rel="apps/owo-osrs/packaging/Info.plist",
        required_true_keys=("LSUIElement",),
        plugin_jar=True,
        extra_manifest_checks=("associated_bundle_identifiers", "on_demand", "run_at_load"),
    ),
    "macros": Product(
        product_id="macros",
        bundle_name="OwO Macros.app",
        identifier="dev.owo.macrosd",
        executable="owo-macrosd",
        display_name="OwO Macros",
        service_id="macros",
        manifest_rel="swift/owo-macros/owo-component.json",
        zone="B1_MACROS_HOST",
        default_sign=True,
        check_default_no_sign=True,
        plist_template_rel="swift/owo-macros/Packaging/Info.plist",
        icon_rel="swift/owo-macros/Packaging/AppIcon.icns",
        entitlements_rel="swift/owo-macros/Packaging/OwOMacros.entitlements",
        usage_keys=("NSMicrophoneUsageDescription", "NSAppleEventsUsageDescription"),
        required_true_keys=("LSUIElement", "NSHighResolutionCapable"),
    ),
    "frame": Product(
        product_id="frame",
        bundle_name="OwO Frame.app",
        identifier="dev.owo.frame",
        executable="owo-frame",
        display_name="OwO Frame",
        service_id="frame",
        manifest_rel="swift/owo-frame/owo-component.json",
        zone="B1",
        default_sign=True,
        check_default_no_sign=True,
        plist_template_rel="swift/owo-frame/Packaging/Info.plist",
        icon_rel="swift/owo-frame/Packaging/AppIcon.icns",
        entitlements_rel="swift/owo-frame/Packaging/OwoFrame.entitlements",
        usage_keys=("NSScreenCaptureUsageDescription",),
        required_true_keys=("LSUIElement", "NSHighResolutionCapable"),
    ),
    "speak": Product(
        product_id="speak",
        bundle_name="OwO Speak.app",
        identifier="dev.owo-workshop.owo-speak",
        executable="owo-speak",
        display_name="OwO Speak",
        service_id="speak",
        manifest_rel="swift/owo-speak/owo-component.json",
        zone="B1_SPEAK_HOST",
        default_sign=True,
        check_default_no_sign=True,
        plist_template_rel="swift/owo-speak/Packaging/Info.plist",
        icon_rel="swift/owo-speak/Packaging/AppIcon.icns",
        entitlements_rel="swift/owo-speak/Packaging/OwOSpeak-Dev.entitlements",
        usage_keys=(
            "NSCameraUsageDescription",
            "NSMicrophoneUsageDescription",
            "NSSpeechRecognitionUsageDescription",
            "NSSystemExtensionUsageDescription",
        ),
        required_true_keys=("LSUIElement",),
        stamp_build_commit=True,
        children=(SPEAK_XPC,),
    ),
}

STANDALONE_IDENTIFIERS = {
    "owod": "dev.owo.owod",
    "owo": "dev.owo.cli",
    "owo-ptyd": "dev.owo.ptyd",
    "owo-authd": "dev.owo.authd",
    "owo-hw-broker": "dev.owo.hw-broker",
    "owo-stats": "dev.owo.stats",
    "owo-buddyd": "dev.owo.buddyd",
    "owo-updater": "dev.owo.updater",
    "owo-ssh-bridge": "dev.owo.ssh-bridge",
    "owo-auth-probe": "dev.owo.auth-probe",
    "owo-mux": "dev.owo.mux",
    "owo-buddy-app": "dev.owo.buddy",
    "owo-macrosd": "dev.owo.macrosd",
    "owo-speak": "dev.owo-workshop.owo-speak",
    "owo-speakd": "dev.owo-workshop.owo-speak",
    "owo-frame": "dev.owo.frame",
    "owo-printd": "dev.owo.printd",
    "owo-osrsd": "dev.owo.osrsd",
    "owo-core-xpc": "dev.owo-workshop.owo-core-xpc",
    "dev.owo-workshop.owo-speak.camera-extension": (
        "dev.owo-workshop.owo-speak.camera-extension"
    ),
}

ZONE_BY_IDENTIFIER = {
    "dev.owo.ssh-bridge": "B2",
    "dev.owo.printd": "B2",
    "dev.owo-workshop.owo-speak": "B1_SPEAK_HOST",
    "dev.owo.macrosd": "B1_MACROS_HOST",
    "dev.owo-workshop.owo-speak.camera-extension": "B1_SYSX",
}

HEAL_APP_RELATIVE = (
    "OwO Mux.app/Contents/Helpers/OwO Pty.app",
    "OwO Mux.app",
    "OwO Buddy.app",
    "OwO Macros.app",
    "OwO Speak.app/Contents/XPCServices/dev.owo-workshop.owo-core-xpc.xpc",
    "OwO Speak.app",
    "OwO Frame.app",
    "OwO Print.app",
    "OwO OSRS.app",
)

HEAL_RELEASE_RELATIVE = (
    "bin/owo",
    "bin/owod",
    "libexec/owo-ptyd",
    "libexec/owo-authd",
    "libexec/owo-hw-broker",
    "libexec/owo-stats",
    "libexec/owo-buddyd",
    "libexec/owo-updater",
    "libexec/owo-ssh-bridge",
    "libexec/owo-auth-probe",
)


def product(product_id: str) -> Product:
    """Return one registered product or fail closed."""
    try:
        return PRODUCTS[product_id]
    except KeyError:
        fail(
            f"unknown product '{product_id}'",
            "the packaging registry has no entry for that product id.",
            "pass --product mux|buddy|print|osrs|macros|frame|speak.",
            2,
        )
        raise


def canonical_identifier_for_basename(basename: str) -> str:
    """Map a canonical binary or bundle basename to its signing identifier."""
    for item in PRODUCTS.values():
        if basename == item.bundle_name or basename == item.executable:
            return item.identifier
        for child in item.children:
            child_base = Path(child.relative_path).name
            if basename == child_base or basename == child.executable:
                return child.identifier
    if basename in STANDALONE_IDENTIFIERS:
        return STANDALONE_IDENTIFIERS[basename]
    if basename == "OwO Pty.app":
        return "dev.owo.ptyd"
    if basename == "dev.owo-workshop.owo-core-xpc.xpc":
        return "dev.owo-workshop.owo-core-xpc"
    if basename == "dev.owo-workshop.owo-speak.camera-extension.systemextension":
        return "dev.owo-workshop.owo-speak.camera-extension"
    fail(
        f"unknown signing target '{basename}'",
        "refusing to infer a code-signing identifier from an unmapped or temporary filename.",
        "stage under the canonical binary/.app name or pass --identifier <canonical-id> explicitly.",
    )
    raise AssertionError("unreachable")


def zone_for_path(path: Path, identifier: str = "") -> str:
    """Return the entitlement zone for a signed artifact path or identifier."""
    text = str(path)
    if text.endswith(".systemextension") or ".systemextension/" in text:
        return "B1_SYSX"
    if identifier in ZONE_BY_IDENTIFIER:
        return ZONE_BY_IDENTIFIER[identifier]
    name = path.name
    if name in ("owo-ssh-bridge", "OwO Print.app", "owo-printd"):
        return "B2"
    if name in ("OwO Speak.app", "owo-speak"):
        return "B1_SPEAK_HOST"
    if name in ("OwO Macros.app", "owo-macrosd"):
        return "B1_MACROS_HOST"
    return "B1"


def all_canonical_targets() -> Iterable[Tuple[str, str]]:
    """Yield every canonical basename and identifier pair used by signing tests."""
    seen = set()
    for item in PRODUCTS.values():
        for basename, ident in (
            (item.bundle_name, item.identifier),
            (item.executable, item.identifier),
        ):
            if basename not in seen:
                seen.add(basename)
                yield basename, ident
        for child in item.children:
            child_base = Path(child.relative_path).name
            for basename, ident in (
                (child_base, child.identifier),
                (child.executable, child.identifier),
            ):
                if basename not in seen:
                    seen.add(basename)
                    yield basename, ident
    for basename, ident in STANDALONE_IDENTIFIERS.items():
        if basename not in seen:
            seen.add(basename)
            yield basename, ident
