import CoreGraphics
import CoreImage
import CoreVideo
import Foundation
import Metal
import OwoKit
import OwoSpeakCore
import SpeakCameraContract

/// Activation readiness status for an embedded CMIO Camera System Extension.
public enum CameraExtensionStatus: String, Sendable, Equatable, Hashable, Codable {
    case notInstalled = "not_installed"
    case activating
    case activationFailed = "activation_failed"
    case restartRequired = "restart_required"
    case needsApproval = "needs_approval"
    case active = "active"
    case unsupportedLocation = "unsupported_location"
    case devBuildNoExtension = "dev_build_no_extension"
}

/// Pure eligibility guard verifying `/Applications/` install location and embedded `.systemextension` bundle presence.
public struct CameraExtensionActivationGuard: Sendable, Equatable {
    public let applicationsPrefix: String

    public init(applicationsPrefix: String = "/Applications/") {
        self.applicationsPrefix = applicationsPrefix.hasSuffix("/") ? applicationsPrefix : (applicationsPrefix + "/")
    }

    /// Returns `true` when `bundleURL` contains the expected camera system extension directory.
    public static func hasEmbeddedSystemExtension(
        in bundleURL: URL,
        fileManager: FileManager = .default
    ) -> Bool {
        let sysExtDir = bundleURL
            .appendingPathComponent("Contents", isDirectory: true)
            .appendingPathComponent("Library", isDirectory: true)
            .appendingPathComponent("SystemExtensions", isDirectory: true)
        let extensionURL = sysExtDir.appendingPathComponent(
            "\(CameraBridgeConstants.extensionBundleIdentifier).systemextension", isDirectory: true
        )
        var directory: ObjCBool = false
        return fileManager.fileExists(atPath: extensionURL.path, isDirectory: &directory) && directory.boolValue
    }

    /// Returns `true` when `bundleURL` is a `.app` bundle residing inside `applicationsPrefix` (default `/Applications/`).
    public func isInstalledInApplications(_ bundleURL: URL) -> Bool {
        let path = bundleURL.standardizedFileURL.path
        guard bundleURL.pathExtension == "app",
              path.hasPrefix(applicationsPrefix),
              !path.split(separator: "/").contains("..")
        else {
            return false
        }
        return true
    }

    /// Evaluates current camera extension activation eligibility from bundle location, embedded extension presence, and runtime flags.
    public func evaluate(
        bundleURL: URL,
        isExtensionActive: Bool = false,
        needsUserApproval: Bool = false,
        fileManager: FileManager = .default
    ) -> CameraExtensionStatus {
        guard Self.hasEmbeddedSystemExtension(in: bundleURL, fileManager: fileManager) else {
            return .devBuildNoExtension
        }
        guard isInstalledInApplications(bundleURL) else {
            return .unsupportedLocation
        }
        if isExtensionActive {
            return .active
        }
        if needsUserApproval {
            return .needsApproval
        }
        return .notInstalled
    }

    /// Convenience helper evaluating `Bundle.main.bundleURL`.
    public static func evaluateCurrentBundle(
        isExtensionActive: Bool = false,
        needsUserApproval: Bool = false
    ) -> CameraExtensionStatus {
        CameraExtensionActivationGuard().evaluate(
            bundleURL: Bundle.main.bundleURL,
            isExtensionActive: isExtensionActive,
            needsUserApproval: needsUserApproval
        )
    }

    /// Returns `true` when user action can initiate or complete extension activation.
    public static func canActivate(_ status: CameraExtensionStatus) -> Bool {
        status == .notInstalled || status == .needsApproval || status == .activationFailed
    }
}

/// Pure, cached Metal-backed CoreImage compositor for `OwO Speak` virtual camera overlays.
///
/// Renders declarative `[SpeakDrawPrimitive]` (reusing `SpeakThemeTokens` + `SpeakOffscreenRenderer.draw(primitives:in:)`)
/// into a cached transparent `CIImage` ONLY when `CameraOverlayState` or frame dimensions change
/// (zero per-frame CoreText re-rasterization), and performs zero-work passthrough when disabled or Boring idle.
public final class CameraOverlayCompositor: @unchecked Sendable {
    private struct CacheKey: Equatable, Hashable {
        let state: CameraOverlayState
        let width: Int
        let height: Int
    }

    private let lock = NSLock()
    private let ciContext: CIContext
    private let colorSpace = CGColorSpaceCreateDeviceRGB()
    public let skinGuard: SpeakSkinGuard
    private let nativeMinimalOnlyProvider: @Sendable () -> Bool

    private var cachedKey: CacheKey?
    private var cachedOverlayImage: CIImage?
    private var _overlayRenderCount: UInt64 = 0
    private var _cacheHitCount: UInt64 = 0
    private var _passthroughCount: UInt64 = 0

    public init(
        skinGuard: SpeakSkinGuard = SpeakSkinGuard(),
        nativeMinimalOnlyProvider: (@Sendable () -> Bool)? = nil
    ) {
        self.skinGuard = skinGuard
        self.nativeMinimalOnlyProvider = nativeMinimalOnlyProvider ?? { skinGuard.isEnforced }
        if let device = MTLCreateSystemDefaultDevice() {
            self.ciContext = CIContext(mtlDevice: device, options: [.cacheIntermediates: false])
        } else {
            self.ciContext = CIContext(options: [.useSoftwareRenderer: false, .cacheIntermediates: false])
        }
    }

    /// Live `NATIVE_MINIMAL_ONLY` enforcement state combining compile-time, env/CLI guard, and runtime config.
    public var isNativeMinimalOnlyEnforced: Bool {
        SpeakDisplayPolicy.isEnforced(runtimeNativeMinimalOnly: skinGuard.runtimeNativeMinimalOnly || nativeMinimalOnlyProvider())
    }

    public var overlayRenderCount: UInt64 { lock.withLock { _overlayRenderCount } }
    public var cacheHitCount: UInt64 { lock.withLock { _cacheHitCount } }
    public var passthroughCount: UInt64 { lock.withLock { _passthroughCount } }

    public func clearCache() {
        lock.withLock {
            cachedKey = nil
            cachedOverlayImage = nil
        }
    }

    /// Returns `true` when the given `CameraOverlayState` requires zero pixels drawn (disabled or minimal idle).
    public func isPassthrough(state: CameraOverlayState) -> Bool {
        Self.isPassthrough(state: state, nativeMinimalOnly: isNativeMinimalOnlyEnforced)
    }

    public static func isPassthrough(
        state: CameraOverlayState,
        skinGuard: SpeakSkinGuard = SpeakSkinGuard(),
        nativeMinimalOnly: Bool = false
    ) -> Bool {
        guard state.enabled else { return true }
        let enforced = SpeakDisplayPolicy.isEnforced(runtimeNativeMinimalOnly: skinGuard.runtimeNativeMinimalOnly || nativeMinimalOnly)
        if enforced || state.skin == SpeakDisplayPolicy.nativeMinimalSkinSlug {
            return !state.recording && !state.meeting
        }
        return false
    }

    /// Composites the cached transparent overlay directly onto `pixelBuffer` via Metal `CIContext`.
    /// Returns `false` (leaving `pixelBuffer` 100% unmodified) on zero-work passthrough.
    @discardableResult
    public func composite(onto pixelBuffer: CVPixelBuffer, state: CameraOverlayState) -> Bool {
        let enforced = isNativeMinimalOnlyEnforced
        // Fast-path passthrough BEFORE catalog resolution so idle/disabled frames do zero disk I/O.
        guard !Self.isPassthrough(state: state, nativeMinimalOnly: enforced) else {
            lock.withLock { _passthroughCount += 1 }
            return false
        }
        let catalog = SpeakDisplayPolicy.resolveCatalogForLookup([state.biome, state.palette], explicit: nil)
        let normalized = normalizedState(state, nativeMinimalOnly: enforced, catalog: catalog)
        guard !Self.isPassthrough(state: normalized, nativeMinimalOnly: enforced) else {
            lock.withLock { _passthroughCount += 1 }
            return false
        }

        let width = CVPixelBufferGetWidth(pixelBuffer)
        let height = CVPixelBufferGetHeight(pixelBuffer)
        guard width > 0, height > 0 else { return false }

        guard let overlayImage = resolveOverlayImage(
            for: normalized,
            width: width,
            height: height,
            nativeMinimalOnly: enforced,
            catalog: catalog
        ) else {
            return false
        }

        let bounds = CGRect(x: 0, y: 0, width: width, height: height)
        let composited = overlayImage.composited(over: CIImage(cvPixelBuffer: pixelBuffer))
        ciContext.render(composited, to: pixelBuffer, bounds: bounds, colorSpace: colorSpace)
        return true
    }

    /// Composites `source` onto a distinct `destination` `CVPixelBuffer` with zero intermediate copy.
    /// Returns `false` on passthrough without touching `destination`.
    @discardableResult
    public func composite(
        source: CVPixelBuffer,
        destination: CVPixelBuffer,
        state: CameraOverlayState
    ) -> Bool {
        let enforced = isNativeMinimalOnlyEnforced
        guard !Self.isPassthrough(state: state, nativeMinimalOnly: enforced) else {
            lock.withLock { _passthroughCount += 1 }
            return false
        }
        let catalog = SpeakDisplayPolicy.resolveCatalogForLookup([state.biome, state.palette], explicit: nil)
        let normalized = normalizedState(state, nativeMinimalOnly: enforced, catalog: catalog)
        guard !Self.isPassthrough(state: normalized, nativeMinimalOnly: enforced) else {
            lock.withLock { _passthroughCount += 1 }
            return false
        }

        let width = CVPixelBufferGetWidth(destination)
        let height = CVPixelBufferGetHeight(destination)
        guard width > 0, height > 0 else { return false }

        guard let overlayImage = resolveOverlayImage(
            for: normalized,
            width: width,
            height: height,
            nativeMinimalOnly: enforced,
            catalog: catalog
        ) else {
            return false
        }

        let bounds = CGRect(x: 0, y: 0, width: width, height: height)
        let composited = overlayImage.composited(over: CIImage(cvPixelBuffer: source))
        ciContext.render(composited, to: destination, bounds: bounds, colorSpace: colorSpace)
        return true
    }

    /// Renders only the transparent overlay into a standalone `CGImage` (for deterministic pixel-diff testing).
    public func renderOverlayCGImage(
        state: CameraOverlayState,
        width: Int = 1280,
        height: Int = 720,
        catalog explicitCatalog: BiomeCatalog? = nil
    ) -> CGImage? {
        let enforced = isNativeMinimalOnlyEnforced
        let catalog = SpeakDisplayPolicy.resolveCatalogForLookup([state.biome, state.palette], explicit: explicitCatalog)
        let normalized = normalizedState(state, nativeMinimalOnly: enforced, catalog: catalog)
        guard !Self.isPassthrough(state: normalized, nativeMinimalOnly: enforced), width > 0, height > 0 else {
            return nil
        }
        let primitives = Self.overlayPrimitives(
            for: normalized,
            width: width,
            height: height,
            nativeMinimalOnly: enforced,
            catalog: catalog
        )
        return Self.rasterizePrimitivesToCGImage(primitives: primitives, width: width, height: height, colorSpace: colorSpace)
    }

    // MARK: - Declarative Primitive Generation

    public static func formatElapsedMMSS(_ elapsedSec: UInt32) -> String {
        let mins = elapsedSec / 60
        let secs = elapsedSec % 60
        return String(format: "%02u:%02u", mins, secs)
    }

    /// Pure declarative primitive generator for any `CameraOverlayState` and frame resolution.
    ///
    /// Invariants:
    /// - Disabled or Enterprise Boring idle -> `[]` (zero pixels).
    /// - Enterprise Boring active -> subtle top-left pill (`"REC MM:SS"` or `"DICTATING"`), zero OwO/Buddy/biome chrome.
    /// - Fun biomes -> strictly edge/corner-only motifs leaving the central 60%×60% region completely clear.
    public static func overlayPrimitives(
        for state: CameraOverlayState,
        width: Int = 1280,
        height: Int = 720,
        skinGuard: SpeakSkinGuard = SpeakSkinGuard(),
        nativeMinimalOnly: Bool = false,
        catalog explicitCatalog: BiomeCatalog? = nil
    ) -> [SpeakDrawPrimitive] {
        guard state.enabled, width > 0, height > 0 else { return [] }

        let catalog = SpeakDisplayPolicy.resolveCatalogForLookup([state.biome, state.palette], explicit: explicitCatalog)
        let enforced = SpeakDisplayPolicy.isEnforced(runtimeNativeMinimalOnly: skinGuard.runtimeNativeMinimalOnly || nativeMinimalOnly)
        let normalized = SpeakDisplayPolicy.normalizeAndClamp(state, nativeMinimalOnly: enforced, catalog: catalog)
        let effectiveSkin = SpeakSkinID(rawValue: normalized.skin) ?? .nativeMinimal
        let w = Double(width)
        let h = Double(height)
        let scale = max(0.5, min(w / 1280.0, h / 720.0))

        switch effectiveSkin {
        case .nativeMinimal:
            return renderEnterpriseBoringPrimitives(state: normalized, scale: scale, catalog: catalog)
        case .pixelBiome:
            return renderFunBiomePrimitives(state: normalized, width: w, height: h, scale: scale, catalog: catalog)
        }
    }

    private static func renderEnterpriseBoringPrimitives(
        state: CameraOverlayState,
        scale s: Double,
        catalog: BiomeCatalog
    ) -> [SpeakDrawPrimitive] {
        guard state.recording || state.meeting else { return [] }

        let targetBiome: String
        let targetScheme: String?
        if state.biome != BiomeCatalog.defaultBiomeID && catalog.isMinimal(state.biome) {
            targetBiome = state.biome
            targetScheme = nil
        } else {
            targetBiome = BiomeCatalog.defaultBiomeID
            targetScheme = (state.palette != BiomeCatalog.defaultBiomeID && state.palette != BiomeCatalog.customColorSchemeID)
                ? state.palette
                : BiomeCatalog.defaultColorSchemeID
        }
        let tokens = SpeakThemeTokens.resolve(biome: targetBiome, colorScheme: targetScheme, catalog: catalog)
        let spec = CameraOverlayEnterpriseSpec.from(
            tokens: tokens,
            palette: SpeakBoringPaletteID.resolve(targetScheme ?? targetBiome)
        )

        let x = (24.0 * s).rounded()
        let y = (20.0 * s).rounded()
        let pillH = (32.0 * s).rounded()
        let isMeeting = state.meeting
        let label = isMeeting ? "REC \(formatElapsedMMSS(state.elapsedSec))" : "DICTATING"
        let pillW = ((isMeeting ? 132.0 : 124.0) * s).rounded()
        let radius = pillH / 2.0

        let dotPulse = (!state.reduceMotion && isMeeting && (state.elapsedSec % 2 == 1))
        let dotBase = isMeeting ? spec.recordingDotColor : spec.dictatingDotColor
        let dotColor = dotPulse ? dotBase.withAlpha(175) : dotBase
        let dotSize = max(6.0, (8.0 * s).rounded())
        let dotX = x + (12.0 * s).rounded()
        let dotY = y + (pillH - dotSize) / 2.0

        return [
            .fillRoundedRect(x: x, y: y, width: pillW, height: pillH, radius: radius, color: spec.pillFill),
            .strokeRoundedRect(
                x: x + 0.5, y: y + 0.5,
                width: max(1.0, pillW - 1.0), height: max(1.0, pillH - 1.0),
                radius: max(0.5, radius - 0.5),
                lineWidth: max(1.0, 1.0 * s),
                color: spec.pillBorder
            ),
            .fillRoundedRect(
                x: dotX, y: dotY,
                width: dotSize, height: dotSize,
                radius: dotSize / 2.0,
                color: dotColor
            ),
            .text(
                x: dotX + dotSize + (8.0 * s).rounded(),
                y: y + (6.0 * s).rounded(),
                width: pillW - (dotSize + 26.0 * s),
                height: pillH - (12.0 * s).rounded(),
                content: label,
                fontSize: max(10.0, 12.0 * s),
                monospace: isMeeting,
                bold: true,
                alignment: .left,
                color: spec.textColor
            ),
        ]
    }

    private static func renderFunBiomePrimitives(
        state: CameraOverlayState,
        width w: Double,
        height h: Double,
        scale s: Double,
        catalog: BiomeCatalog
    ) -> [SpeakDrawPrimitive] {
        let descriptor = catalog.resolve(state.biome)
        let spec = CameraOverlayBiomeSpec.forDescriptor(descriptor)
        let tokens = SpeakThemeTokens(from: descriptor)
        let isActive = state.recording || state.meeting
        let cornerAlpha = isActive ? 1.0 : spec.idleCornerAlpha

        // Strictly outer-corner geometry (<= 11% of min frame dimension) so center 60%x60% is 100% clear.
        let margin = max(10.0, (16.0 * s).rounded())
        let span = min(min(w, h) * 0.11, (72.0 * s).rounded())
        let thickness = max(2.0, (4.0 * s).rounded())

        var cornerPrims: [SpeakDrawPrimitive] = []
        appendBiomeCorners(
            into: &cornerPrims,
            spec: spec,
            tokens: tokens,
            width: w,
            height: h,
            margin: margin,
            span: span,
            thickness: thickness,
            scale: s
        )

        var prims = cornerPrims.map { $0.scaledAlpha(cornerAlpha) }

        // Subtle bottom-right biome tag tucked inside the bottom-right corner margin.
        let tagW = (84.0 * s).rounded()
        let tagH = (22.0 * s).rounded()
        let tagX = w - margin - tagW - (6.0 * s).rounded()
        let tagY = h - margin - tagH - (6.0 * s).rounded()
        let tagAlpha = isActive ? 0.92 : max(0.55, spec.idleCornerAlpha)
        prims.append(.fillRect(
            x: tagX, y: tagY, width: tagW, height: tagH,
            color: tokens.panel.withAlpha(215).scaledAlpha(tagAlpha)
        ))
        prims.append(.strokeRect(
            x: tagX + 0.5, y: tagY + 0.5, width: max(1.0, tagW - 1.0), height: max(1.0, tagH - 1.0),
            lineWidth: max(1.0, 1.5 * s),
            color: spec.borderColor.scaledAlpha(tagAlpha)
        ))
        prims.append(.text(
            x: tagX + 4.0, y: tagY + 2.0, width: tagW - 8.0, height: tagH - 4.0,
            content: spec.badgeTag,
            fontSize: max(9.0, 10.5 * s),
            monospace: true,
            bold: true,
            alignment: .center,
            color: tokens.text.scaledAlpha(tagAlpha)
        ))

        // Active status pill in top-left corner when recording dictation or meeting.
        if isActive {
            let isMeeting = state.meeting
            let label = isMeeting ? "REC \(formatElapsedMMSS(state.elapsedSec))" : "DICTATING"
            let badgeX = margin + (10.0 * s).rounded()
            let badgeY = margin + (10.0 * s).rounded()
            let badgeW = ((isMeeting ? 136.0 : 128.0) * s).rounded()
            let badgeH = (28.0 * s).rounded()
            let badgeAccent = isMeeting ? tokens.err : spec.activeBadgeColor
            let dotDim = (!state.reduceMotion && isMeeting && (state.elapsedSec % 2 == 1))
            let dotSize = max(6.0, (8.0 * s).rounded())

            prims.append(.fillRect(
                x: badgeX, y: badgeY, width: badgeW, height: badgeH,
                color: tokens.panel.withAlpha(235)
            ))
            prims.append(.strokeRect(
                x: badgeX + 0.5, y: badgeY + 0.5, width: max(1.0, badgeW - 1.0), height: max(1.0, badgeH - 1.0),
                lineWidth: max(1.5, 2.0 * s),
                color: badgeAccent
            ))
            prims.append(.fillRect(
                x: badgeX + (10.0 * s).rounded(),
                y: badgeY + (badgeH - dotSize) / 2.0,
                width: dotSize,
                height: dotSize,
                color: dotDim ? badgeAccent.withAlpha(155) : badgeAccent
            ))
            prims.append(.text(
                x: badgeX + dotSize + (18.0 * s).rounded(),
                y: badgeY + (4.0 * s).rounded(),
                width: badgeW - (dotSize + 24.0 * s),
                height: badgeH - (8.0 * s).rounded(),
                content: label,
                fontSize: max(10.0, 11.5 * s),
                monospace: true,
                bold: true,
                alignment: .left,
                color: tokens.text
            ))
        }

        return prims
    }

    private static func appendBiomeCorners(
        into prims: inout [SpeakDrawPrimitive],
        spec: CameraOverlayBiomeSpec,
        tokens: SpeakThemeTokens,
        width w: Double,
        height h: Double,
        margin m: Double,
        span: Double,
        thickness t: Double,
        scale s: Double
    ) {
        // Four corner anchor origins with inward direction vectors (dx, dy) in {+1, -1}.
        let corners: [(x: Double, y: Double, dx: Double, dy: Double)] = [
            (m, m, 1.0, 1.0),
            (w - m, m, -1.0, 1.0),
            (m, h - m, 1.0, -1.0),
            (w - m, h - m, -1.0, -1.0),
        ]

        func hBar(cx: Double, cy: Double, dx: Double, dy: Double, len: Double, thick: Double, col: RGBA8Color) {
            let rx = dx > 0 ? cx : (cx - len)
            let ry = dy > 0 ? cy : (cy - thick)
            prims.append(.fillRect(x: rx, y: ry, width: len, height: thick, color: col))
        }

        func vBar(cx: Double, cy: Double, dx: Double, dy: Double, len: Double, thick: Double, col: RGBA8Color) {
            let rx = dx > 0 ? cx : (cx - thick)
            let ry = dy > 0 ? cy : (cy - len)
            prims.append(.fillRect(x: rx, y: ry, width: thick, height: len, color: col))
        }

        func cornerBox(cx: Double, cy: Double, dx: Double, dy: Double, ox: Double, oy: Double, bw: Double, bh: Double, col: RGBA8Color) {
            let rx = dx > 0 ? (cx + ox) : (cx - ox - bw)
            let ry = dy > 0 ? (cy + oy) : (cy - oy - bh)
            prims.append(.fillRect(x: rx, y: ry, width: bw, height: bh, color: col))
        }

        for c in corners {
            switch spec.frameStyle {
            case .sandstoneBrackets:
                // Ancient Temple: stepped carved sandstone L-brackets + gold glyph studs.
                hBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t * 1.4, col: spec.borderColor)
                vBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t * 1.4, col: spec.borderColor)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: 0, oy: 0, bw: t * 3.0, bh: t * 3.0, col: tokens.border)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: t, oy: t, bw: t * 1.2, bh: t * 1.2, col: tokens.accent)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: span * 0.55, oy: t * 1.8, bw: t * 1.5, bh: t, col: tokens.accent2)

            case .spaceHudReticle:
                // Space: crisp cyan HUD reticle L-lines + corner crosshair + telemetry tick marks.
                let lw = max(1.5, 2.0 * s)
                prims.append(.strokeLine(x1: c.x, y1: c.y, x2: c.x + c.dx * span, y2: c.y, lineWidth: lw, color: spec.borderColor))
                prims.append(.strokeLine(x1: c.x, y1: c.y, x2: c.x, y2: c.y + c.dy * span, lineWidth: lw, color: spec.borderColor))
                let arcR = span * 0.34
                let aStart = (c.dx > 0 ? (c.dy > 0 ? 0.0 : 1.5 * Double.pi) : (c.dy > 0 ? 0.5 * Double.pi : Double.pi))
                prims.append(.strokeArc(
                    cx: c.x + c.dx * (t * 2.5),
                    cy: c.y + c.dy * (t * 2.5),
                    radius: arcR * 0.45,
                    startAngle: aStart,
                    endAngle: aStart + 0.5 * Double.pi,
                    lineWidth: lw,
                    color: tokens.accent2
                ))
                prims.append(.strokeLine(
                    x1: c.x + c.dx * (span * 0.65), y1: c.y + c.dy * (t * 1.4),
                    x2: c.x + c.dx * (span * 0.65), y2: c.y + c.dy * (t * 3.2),
                    lineWidth: max(1.0, 1.5 * s),
                    color: tokens.accent
                ))

            case .hollyFrost:
                // Christmas: pine/wood trim + holly green leaf blocks + crimson berry pips + frost accent.
                hBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t, col: tokens.accent2)
                vBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t, col: tokens.accent2)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: t * 1.4, oy: t * 1.4, bw: t * 2.4, bh: t * 1.4, col: tokens.accent2)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: t * 1.4, oy: t * 3.2, bw: t * 1.4, bh: t * 2.2, col: tokens.accent2)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: t * 1.2, oy: t * 1.2, bw: t * 1.3, bh: t * 1.3, col: tokens.accent)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: t * 3.0, oy: t * 2.6, bw: t * 1.1, bh: t * 1.1, col: tokens.text)

            case .brassStudio:
                // Cozy Studio: double-ruled warm brass corners + rounded brass rivet studs.
                hBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t, col: spec.borderColor)
                vBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t, col: spec.borderColor)
                hBar(cx: c.x + c.dx * (t * 2.0), cy: c.y + c.dy * (t * 2.0), dx: c.dx, dy: c.dy, len: span * 0.62, thick: max(1.5, t * 0.5), col: tokens.accent)
                vBar(cx: c.x + c.dx * (t * 2.0), cy: c.y + c.dy * (t * 2.0), dx: c.dx, dy: c.dy, len: span * 0.62, thick: max(1.5, t * 0.5), col: tokens.accent)
                let rivetR = max(3.0, t * 1.1)
                prims.append(.fillRoundedRect(
                    x: c.x + c.dx * (t * 3.2) - rivetR / 2.0,
                    y: c.y + c.dy * (t * 3.2) - rivetR / 2.0,
                    width: rivetR, height: rivetR, radius: rivetR / 2.0,
                    color: tokens.accent2
                ))

            case .portholeKelp:
                // Deep Ocean: curved porthole rim arc + bolted teal rivets + gentle kelp edge line.
                let lw = max(2.0, 2.5 * s)
                let arcCenterX = c.x + c.dx * (span * 0.45)
                let arcCenterY = c.y + c.dy * (span * 0.45)
                let arcR = span * 0.45
                let startAngle: Double
                switch (c.dx > 0, c.dy > 0) {
                case (true, true): startAngle = Double.pi
                case (false, true): startAngle = 1.5 * Double.pi
                case (true, false): startAngle = 0.5 * Double.pi
                case (false, false): startAngle = 0.0
                }
                prims.append(.strokeArc(
                    cx: arcCenterX, cy: arcCenterY, radius: arcR,
                    startAngle: startAngle, endAngle: startAngle + 0.5 * Double.pi,
                    lineWidth: lw, color: spec.borderColor
                ))
                prims.append(.strokeLine(
                    x1: c.x + c.dx * (span * 0.45), y1: c.y,
                    x2: c.x + c.dx * span, y2: c.y,
                    lineWidth: lw, color: tokens.border
                ))
                prims.append(.strokeLine(
                    x1: c.x, y1: c.y + c.dy * (span * 0.45),
                    x2: c.x, y2: c.y + c.dy * span,
                    lineWidth: lw, color: tokens.border
                ))
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: t * 2.2, oy: t * 2.2, bw: t * 1.2, bh: t * 1.2, col: tokens.accent2)

            case .toriiSakura:
                // Sakura Shrine: torii double-beam corner cap + vermilion post + sakura petal accents.
                hBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t * 1.2, col: tokens.border)
                hBar(cx: c.x + c.dx * t, cy: c.y + c.dy * (t * 2.2), dx: c.dx, dy: c.dy, len: span * 0.72, thick: max(1.5, t * 0.7), col: spec.borderColor)
                vBar(cx: c.x + c.dx * (t * 1.6), cy: c.y, dx: c.dx, dy: c.dy, len: span * 0.88, thick: t, col: tokens.border)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: span * 0.42, oy: t * 3.8, bw: t * 1.4, bh: t * 1.4, col: tokens.accent)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: span * 0.62, oy: t * 2.0, bw: t, bh: t, col: tokens.ok)

            case .neonCrtDoubleBevel:
                // Cyber Arcade: neon magenta outer bevel + electric cyan inner bevel + pixel scan ticks.
                hBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t * 1.1, col: tokens.accent)
                vBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t * 1.1, col: tokens.accent)
                hBar(cx: c.x + c.dx * (t * 2.0), cy: c.y + c.dy * (t * 2.0), dx: c.dx, dy: c.dy, len: span * 0.72, thick: max(2.0, t * 0.75), col: tokens.accent2)
                vBar(cx: c.x + c.dx * (t * 2.0), cy: c.y + c.dy * (t * 2.0), dx: c.dx, dy: c.dy, len: span * 0.72, thick: max(2.0, t * 0.75), col: tokens.accent2)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: span * 0.80, oy: t * 2.0, bw: t * 1.2, bh: t * 0.75, col: tokens.ok)

            case .mossyVine:
                // Enchanted Forest: organic layered moss blocks + diagonal vine stroke + glowing firefly pips.
                hBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span * 0.92, thick: t * 1.1, col: tokens.border)
                vBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span * 0.92, thick: t * 1.1, col: tokens.border)
                prims.append(.strokeLine(
                    x1: c.x + c.dx * (t * 1.5), y1: c.y + c.dy * (span * 0.55),
                    x2: c.x + c.dx * (span * 0.55), y2: c.y + c.dy * (t * 1.5),
                    lineWidth: max(1.5, 2.0 * s),
                    color: spec.borderColor
                ))
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: t * 1.2, oy: t * 1.2, bw: t * 1.6, bh: t * 1.6, col: tokens.accent)
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: span * 0.48, oy: span * 0.34, bw: t, bh: t, col: tokens.accent2)

            case .starRivet:
                // Fourth of July: crimson + cobalt double corner bars + gold star-rivet cross.
                hBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t, col: tokens.accent)
                vBar(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, len: span, thick: t, col: tokens.borderHi)
                let sx = c.x + c.dx * (t * 3.0)
                let sy = c.y + c.dy * (t * 3.0)
                let arm = max(4.0, t * 1.5)
                let lw = max(1.5, 2.0 * s)
                prims.append(.strokeLine(x1: sx - arm, y1: sy, x2: sx + arm, y2: sy, lineWidth: lw, color: tokens.accent2))
                prims.append(.strokeLine(x1: sx, y1: sy - arm, x2: sx, y2: sy + arm, lineWidth: lw, color: tokens.accent2))
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: span * 0.72, oy: t * 1.8, bw: t, bh: t, col: tokens.text)

            case .cornerCobwebs:
                // Halloween: radial spiderweb spokes + concentric web strands tucked strictly into the corner.
                let lw = max(1.2, 1.5 * s)
                let webCol = tokens.muted
                prims.append(.strokeLine(x1: c.x, y1: c.y, x2: c.x + c.dx * span, y2: c.y, lineWidth: lw, color: spec.borderColor))
                prims.append(.strokeLine(x1: c.x, y1: c.y, x2: c.x, y2: c.y + c.dy * span, lineWidth: lw, color: spec.borderColor))
                prims.append(.strokeLine(x1: c.x, y1: c.y, x2: c.x + c.dx * (span * 0.82), y2: c.y + c.dy * (span * 0.36), lineWidth: lw, color: webCol))
                prims.append(.strokeLine(x1: c.x, y1: c.y, x2: c.x + c.dx * (span * 0.36), y2: c.y + c.dy * (span * 0.82), lineWidth: lw, color: webCol))
                prims.append(.strokeLine(x1: c.x, y1: c.y, x2: c.x + c.dx * (span * 0.66), y2: c.y + c.dy * (span * 0.66), lineWidth: lw, color: webCol))
                // Concentric web cross-strands connecting the spokes.
                for ring in [0.35, 0.68] {
                    prims.append(.strokeLine(
                        x1: c.x + c.dx * (span * ring), y1: c.y,
                        x2: c.x + c.dx * (span * ring * 0.66), y2: c.y + c.dy * (span * ring * 0.66),
                        lineWidth: max(1.0, 1.2 * s), color: webCol
                    ))
                    prims.append(.strokeLine(
                        x1: c.x + c.dx * (span * ring * 0.66), y1: c.y + c.dy * (span * ring * 0.66),
                        x2: c.x, y2: c.y + c.dy * (span * ring),
                        lineWidth: max(1.0, 1.2 * s), color: webCol
                    ))
                }
                cornerBox(cx: c.x, cy: c.y, dx: c.dx, dy: c.dy, ox: t, oy: t, bw: t * 1.4, bh: t * 1.4, col: tokens.accent2)
            }
        }
    }

    // MARK: - Cache & Rasterization

    private func normalizedState(
        _ state: CameraOverlayState,
        nativeMinimalOnly: Bool,
        catalog: BiomeCatalog
    ) -> CameraOverlayState {
        SpeakDisplayPolicy.normalizeAndClamp(
            state,
            nativeMinimalOnly: nativeMinimalOnly,
            catalog: catalog
        )
    }

    private func resolveOverlayImage(
        for state: CameraOverlayState,
        width: Int,
        height: Int,
        nativeMinimalOnly: Bool,
        catalog: BiomeCatalog
    ) -> CIImage? {
        let key = CacheKey(state: state, width: width, height: height)
        if let hit = lock.withLock({ () -> CIImage? in
            if cachedKey == key, let img = cachedOverlayImage {
                _cacheHitCount += 1
                return img
            }
            return nil
        }) {
            return hit
        }

        let primitives = Self.overlayPrimitives(
            for: state,
            width: width,
            height: height,
            nativeMinimalOnly: nativeMinimalOnly,
            catalog: catalog
        )
        guard let cgImage = Self.rasterizePrimitivesToCGImage(
            primitives: primitives,
            width: width,
            height: height,
            colorSpace: colorSpace
        ) else {
            return nil
        }
        let image = CIImage(cgImage: cgImage)
        lock.withLock {
            cachedKey = key
            cachedOverlayImage = image
            _overlayRenderCount += 1
        }
        return image
    }

    private static func rasterizePrimitivesToCGImage(
        primitives: [SpeakDrawPrimitive],
        width: Int,
        height: Int,
        colorSpace: CGColorSpace
    ) -> CGImage? {
        let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue
        guard let ctx = CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: width * 4,
            space: colorSpace,
            bitmapInfo: bitmapInfo
        ) else {
            return nil
        }
        ctx.translateBy(x: 0.0, y: CGFloat(height))
        ctx.scaleBy(x: 1.0, y: -1.0)
        ctx.clear(CGRect(x: 0, y: 0, width: width, height: height))
        SpeakOffscreenRenderer.draw(primitives: primitives, in: ctx)
        return ctx.makeImage()
    }
}
