import Foundation
import OwoKit
import OwoSpeakCore
import SpeakCameraContract

public extension SpeakErrorCode {
    /// Concise human-readable label rendered on the native-minimal pill.
    var userFacingShortLabel: String {
        switch self {
        case .hardMuteUnavailable: return "Audio busy"
        case .overlayLeaseInvalid: return "Session reset"
        case .audioCaptureFailed: return "Mic unavailable"
        case .asrFailed: return "Speech failed"
        case .vaultFailed: return "Save failed"
        case .permissionDenied: return "Permission needed"
        }
    }

    /// Compact uppercase label rendered on the pixel-biome pill.
    var userFacingFunLabel: String {
        switch self {
        case .hardMuteUnavailable: return "AUDIO BUSY"
        case .overlayLeaseInvalid: return "RESET"
        case .audioCaptureFailed: return "NO MIC"
        case .asrFailed: return "ASR ERR"
        case .vaultFailed: return "SAVE ERR"
        case .permissionDenied: return "ALLOW MIC"
        }
    }
}

public extension CameraOverlayState {
    /// Builds a canonically normalized and clamped `CameraOverlayState` from live controller state.
    static func from(
        speakState: SpeakState,
        activeMeeting: MeetingSession?,
        enabled: Bool,
        skin: String,
        biome: String,
        palette: String,
        reduceMotion: Bool,
        nativeMinimalOnly: Bool = false,
        catalog: BiomeCatalog? = nil
    ) -> CameraOverlayState {
        let recording = speakState.isListening
        let meeting = recording && (activeMeeting != nil)
        let elapsedSec: UInt32
        if case .listening(_, let elapsedMs, _) = speakState {
            elapsedSec = UInt32(min(UInt64(UInt32.max), elapsedMs / 1_000))
        } else {
            elapsedSec = 0
        }
        return CameraOverlayState.build(
            enabled: enabled,
            recording: recording,
            meeting: meeting,
            elapsedSec: elapsedSec,
            skin: skin,
            biome: biome,
            palette: palette,
            reduceMotion: reduceMotion,
            nativeMinimalOnly: nativeMinimalOnly,
            catalog: catalog
        )
    }
}

/// Supported built-in `SpeakSkin` identifiers.
public enum SpeakSkinID: String, Sendable, Equatable, Codable, CaseIterable {
    case nativeMinimal = "native-minimal"
    case pixelBiome = "pixel-biome"

    public var displayMode: String {
        switch self {
        case .nativeMinimal: return "boring"
        case .pixelBiome: return "fun"
        }
    }
}

/// Canonical Fun biome slugs matching `owo-core/crates/owo-mux/src/palette.rs`.
public enum SpeakBiomeID: String, Sendable, Equatable, Codable, CaseIterable {
    case ancientTemple = "ancient-temple"
    case space = "space"
    case christmas = "christmas"
    case cozyStudio = "cozy-studio"
    case deepOcean = "deep-ocean"
    case sakuraShrine = "sakura-shrine"
    case cyberArcade = "cyber-arcade"
    case enchantedForest = "enchanted-forest"
    case fourthOfJuly = "fourth-of-july"
    case halloween = "halloween"

    public var shortTag: String {
        switch self {
        case .ancientTemple: return "TEMPLE"
        case .space: return "SPACE"
        case .christmas: return "XMAS"
        case .cozyStudio: return "STUDIO"
        case .deepOcean: return "OCEAN"
        case .sakuraShrine: return "SAKURA"
        case .cyberArcade: return "ARCADE"
        case .enchantedForest: return "FOREST"
        case .fourthOfJuly: return "JULY 4"
        case .halloween: return "SPOOKY"
        }
    }

    public static func resolve(_ raw: String?) -> SpeakBiomeID {
        guard let raw else { return .ancientTemple }
        return SpeakBiomeID(rawValue: raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .ancientTemple
    }
}

/// Canonical minimal palette slugs mirrored from `OwoKit.BiomeCatalog`.
public enum SpeakBoringPaletteID: String, Sendable, Equatable, Codable, CaseIterable {
    case slateDark = "slate-dark"
    case graphite = "graphite"
    case paperLight = "paper-light"
    case nordClean = "nord-clean"
    case highContrast = "high-contrast"

    public static func resolve(_ raw: String?) -> SpeakBoringPaletteID {
        guard let raw else { return .slateDark }
        return SpeakBoringPaletteID(rawValue: raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .slateDark
    }
}

/// Thin Speak color adapter over `OwoKit.BiomeCatalog` (canonical + custom user biome packs).
public struct SpeakThemeTokens: Sendable, Equatable {
    public let bg: RGBA8Color
    public let panel: RGBA8Color
    public let panel2: RGBA8Color
    public let border: RGBA8Color
    public let borderHi: RGBA8Color
    public let text: RGBA8Color
    public let muted: RGBA8Color
    public let accent: RGBA8Color
    public let accent2: RGBA8Color
    public let ok: RGBA8Color
    public let warn: RGBA8Color
    public let err: RGBA8Color
    public let idle: RGBA8Color
    public let glow: RGBA8Color
    public let borderPx: Double
    public let isLight: Bool

    public init(from descriptor: BiomeDescriptor) {
        let p = descriptor.palette
        self.bg = RGBA8Color(p.bg)
        self.panel = RGBA8Color(p.panel)
        self.panel2 = RGBA8Color(p.panel2)
        self.border = RGBA8Color(p.border)
        self.borderHi = RGBA8Color(p.borderHi)
        self.text = RGBA8Color(p.text)
        self.muted = RGBA8Color(p.muted)
        self.accent = RGBA8Color(p.accent)
        self.accent2 = RGBA8Color(p.accent2)
        self.ok = RGBA8Color(p.ok)
        self.warn = RGBA8Color(p.warn)
        self.err = RGBA8Color(p.err)
        self.idle = RGBA8Color(p.idle)
        self.glow = RGBA8Color(p.glow)
        self.borderPx = p.borderPx
        self.isLight = p.isLight
    }

    public static func resolve(
        biome rawID: String?,
        colorScheme: String? = nil,
        customPalette: [String: Any]? = nil,
        catalog: BiomeCatalog? = nil
    ) -> SpeakThemeTokens {
        if let catalog {
            return SpeakThemeTokens(
                from: catalog.resolve(
                    biome: rawID,
                    colorScheme: colorScheme,
                    customPalette: customPalette
                )
            )
        }
        let schemeNorm = colorScheme?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let isCanonicalScheme = schemeNorm == nil
            || schemeNorm?.isEmpty == true
            || schemeNorm == BiomeCatalog.customColorSchemeID
            || BiomeCatalog.canonicalColorScheme(for: schemeNorm) != nil
        if BiomeCatalog.canonicalDescriptor(for: rawID) != nil && isCanonicalScheme {
            return SpeakThemeTokens(
                from: BiomeCatalog.shared.resolve(
                    biome: rawID,
                    colorScheme: colorScheme,
                    customPalette: customPalette
                )
            )
        }
        return SpeakThemeTokens(
            from: BiomeCatalog.load().resolve(
                biome: rawID,
                colorScheme: colorScheme,
                customPalette: customPalette
            )
        )
    }

    public static func boring(_ palette: SpeakBoringPaletteID) -> SpeakThemeTokens {
        SpeakThemeTokens(from: BiomeCatalog.shared.resolve(palette.rawValue))
    }

    public static func fun(_ biome: SpeakBiomeID) -> SpeakThemeTokens {
        SpeakThemeTokens(from: BiomeCatalog.shared.resolve(biome.rawValue))
    }
}

/// Compile-time (`-DNATIVE_MINIMAL_ONLY`) and runtime guard enforcing enterprise Boring-only mode.
public struct SpeakSkinGuard: Sendable, Equatable {
    public let runtimeNativeMinimalOnly: Bool

    public static var isCompileTimeNativeMinimalOnly: Bool {
        SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly
    }

    public init(
        runtimeNativeMinimalOnly: Bool = false,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) {
        let envFlag = environment["OWO_SPEAK_NATIVE_MINIMAL_ONLY"]
        let envEnforced = (envFlag == "1" || envFlag?.lowercased() == "true")
        self.runtimeNativeMinimalOnly = runtimeNativeMinimalOnly || envEnforced
    }

    public var isEnforced: Bool {
        SpeakDisplayPolicy.isEnforced(runtimeNativeMinimalOnly: runtimeNativeMinimalOnly)
    }

    /// Resolves a requested skin or `BiomePack` slug subject to `NATIVE_MINIMAL_ONLY` and safe fallback rules.
    public func resolveSkinID(_ requested: String?, catalog: BiomeCatalog? = nil) -> SpeakSkinID {
        if isEnforced {
            return .nativeMinimal
        }
        guard let requested else {
            return .nativeMinimal
        }
        let lower = requested.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if let parsed = SpeakSkinID(rawValue: lower) {
            return parsed
        }
        let activeCatalog = SpeakDisplayPolicy.resolveCatalogForLookup([lower], explicit: catalog)
        return activeCatalog.isPixel(lower) ? .pixelBiome : .nativeMinimal
    }
}

/// 8-bit sRGB color token used by deterministic offscreen and live `SpeakSkin` rendering.
public struct RGBA8Color: Sendable, Equatable {
    public let r: UInt8
    public let g: UInt8
    public let b: UInt8
    public let a: UInt8

    public init(r: UInt8, g: UInt8, b: UInt8, a: UInt8 = 255) {
        self.r = r
        self.g = g
        self.b = b
        self.a = a
    }

    public init(_ color: BiomeRGBA8) {
        self.r = color.r
        self.g = color.g
        self.b = color.b
        self.a = color.a
    }

    public func withAlpha(_ alpha: UInt8) -> RGBA8Color {
        RGBA8Color(r: r, g: g, b: b, a: alpha)
    }

    public func scaledAlpha(_ factor: Double) -> RGBA8Color {
        guard factor.isFinite else { return RGBA8Color(r: r, g: g, b: b, a: 0) }
        let clamped = min(max(factor, 0.0), 1.0)
        let scaled = UInt8((Double(a) * clamped).rounded())
        return RGBA8Color(r: r, g: g, b: b, a: scaled)
    }
}

/// Docked vertical anchor for the floating `OwO Speak` pill (`speak.position` config key).
public enum SpeakPanelPosition: String, Sendable, Equatable, Codable {
    case bottom
    case top

    public static func resolve(_ raw: String?) -> SpeakPanelPosition {
        guard let raw else { return .bottom }
        return SpeakPanelPosition(rawValue: raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) ?? .bottom
    }
}

/// Horizontal text alignment inside a `SpeakDrawPrimitive.text` bounding rect.
public enum SpeakTextAlignment: Sendable, Equatable {
    case left
    case center
    case right
}

/// Pure declarative render primitive produced by any `SpeakSkin` (zero side effects, zero arbitrary code).
public enum SpeakDrawPrimitive: Sendable, Equatable {
    case fillRoundedRect(x: Double, y: Double, width: Double, height: Double, radius: Double, color: RGBA8Color)
    case strokeRoundedRect(x: Double, y: Double, width: Double, height: Double, radius: Double, lineWidth: Double, color: RGBA8Color)
    case fillRect(x: Double, y: Double, width: Double, height: Double, color: RGBA8Color)
    case strokeRect(x: Double, y: Double, width: Double, height: Double, lineWidth: Double, color: RGBA8Color)
    case strokeArc(cx: Double, cy: Double, radius: Double, startAngle: Double, endAngle: Double, lineWidth: Double, color: RGBA8Color)
    case strokeLine(x1: Double, y1: Double, x2: Double, y2: Double, lineWidth: Double, color: RGBA8Color)
    case text(
        x: Double,
        y: Double,
        width: Double,
        height: Double,
        content: String,
        fontSize: Double,
        monospace: Bool,
        bold: Bool = false,
        alignment: SpeakTextAlignment = .left,
        color: RGBA8Color
    )

    public func scaledAlpha(_ factor: Double) -> SpeakDrawPrimitive {
        guard factor < 0.999 else { return self }
        switch self {
        case .fillRoundedRect(let x, let y, let w, let h, let r, let c):
            return .fillRoundedRect(x: x, y: y, width: w, height: h, radius: r, color: c.scaledAlpha(factor))
        case .strokeRoundedRect(let x, let y, let w, let h, let r, let lw, let c):
            return .strokeRoundedRect(x: x, y: y, width: w, height: h, radius: r, lineWidth: lw, color: c.scaledAlpha(factor))
        case .fillRect(let x, let y, let w, let h, let c):
            return .fillRect(x: x, y: y, width: w, height: h, color: c.scaledAlpha(factor))
        case .strokeRect(let x, let y, let w, let h, let lw, let c):
            return .strokeRect(x: x, y: y, width: w, height: h, lineWidth: lw, color: c.scaledAlpha(factor))
        case .strokeArc(let cx, let cy, let r, let sa, let ea, let lw, let c):
            return .strokeArc(cx: cx, cy: cy, radius: r, startAngle: sa, endAngle: ea, lineWidth: lw, color: c.scaledAlpha(factor))
        case .strokeLine(let x1, let y1, let x2, let y2, let lw, let c):
            return .strokeLine(x1: x1, y1: y1, x2: x2, y2: y2, lineWidth: lw, color: c.scaledAlpha(factor))
        case .text(let x, let y, let w, let h, let content, let fs, let mono, let bold, let align, let c):
            return .text(
                x: x, y: y, width: w, height: h, content: content,
                fontSize: fs, monospace: mono, bold: bold, alignment: align, color: c.scaledAlpha(factor)
            )
        }
    }
}

/// Pure, skin-invariant layout geometry for the `OwO Speak` pill (`v2-master.md` §3.4 Strict Layout Invariant).
///
/// Every skin (`native-minimal`, `pixel-biome`, and custom skins) receives the EXACT same `LayoutRect` bounds
/// and interactive hit-targets so switching skins never shifts controls or hit-tests.
public struct SpeakSkinLayout: Sendable, Equatable {
    public static let canonicalWidth: UInt32 = 320
    public static let canonicalHeight: UInt32 = 64

    public let width: Double
    public let height: Double
    public let pillContainer: LayoutRect
    public let statusBadge: LayoutRect
    public let waveformBars: [LayoutRect]
    public let primaryLabel: LayoutRect
    public let cancelButton: LayoutRect

    public init(width: UInt32 = canonicalWidth, height: UInt32 = canonicalHeight) {
        let w = Double(width)
        let h = Double(height)
        self.width = w
        self.height = h

        let pad: Double = 6.0
        self.pillContainer = LayoutRect(
            id: "pill_container",
            x: pad,
            y: pad,
            width: max(32.0, w - pad * 2.0),
            height: max(24.0, h - pad * 2.0),
            kind: "container"
        )

        let badgeSize: Double = 24.0
        self.statusBadge = LayoutRect(
            id: "status_badge",
            x: pillContainer.x + 12.0,
            y: pillContainer.y + (pillContainer.height - badgeSize) / 2.0,
            width: badgeSize,
            height: badgeSize,
            kind: "indicator"
        )

        let cancelSize: Double = 26.0
        self.cancelButton = LayoutRect(
            id: "cancel_button",
            x: pillContainer.x + pillContainer.width - cancelSize - 10.0,
            y: pillContainer.y + (pillContainer.height - cancelSize) / 2.0,
            width: cancelSize,
            height: cancelSize,
            kind: "button"
        )

        let waveStartX = statusBadge.x + statusBadge.width + 12.0
        let waveBarW: Double = 8.0
        let waveGap: Double = 4.0
        let waveMaxH: Double = max(12.0, pillContainer.height - 20.0)
        var bars: [LayoutRect] = []
        bars.reserveCapacity(8)
        for idx in 0..<8 {
            let bx = waveStartX + Double(idx) * (waveBarW + waveGap)
            bars.append(LayoutRect(
                id: "waveform_bar_\(idx)",
                x: bx,
                y: pillContainer.y + (pillContainer.height - waveMaxH) / 2.0,
                width: waveBarW,
                height: waveMaxH,
                kind: "meter"
            ))
        }
        self.waveformBars = bars

        let labelStartX = waveStartX + 8.0 * (waveBarW + waveGap) + 8.0
        let labelW = max(24.0, cancelButton.x - labelStartX - 8.0)
        self.primaryLabel = LayoutRect(
            id: "primary_label",
            x: labelStartX,
            y: pillContainer.y + (pillContainer.height - 20.0) / 2.0,
            width: labelW,
            height: 20.0,
            kind: "label"
        )
    }

    public var allRects: [LayoutRect] {
        [pillContainer, statusBadge] + waveformBars + [primaryLabel, cancelButton]
    }

    public func rect(forTargetID id: String) -> LayoutRect? {
        allRects.first { $0.id == id }
    }

    /// Hit-tests interactive targets front-to-back (`cancel_button` -> `status_badge` -> `pill_container`).
    public func hitTest(x: Double, y: Double) -> LayoutRect? {
        if cancelButton.contains(x: x, y: y) { return cancelButton }
        if statusBadge.contains(x: x, y: y) { return statusBadge }
        if pillContainer.contains(x: x, y: y) { return pillContainer }
        return nil
    }

    public static let minimizedWidth: Double = 76.0
    public static let minimizedHeight: Double = 10.0
    public static let hoverActionsWidth: Double = 204.0
    public static let hoverActionsHeight: Double = 32.0
    public static let expandedWidth: Double = Double(canonicalWidth)
    public static let expandedHeight: Double = Double(canonicalHeight)
    public static let minimizedHitStripWidth: Double = 100.0
    public static let minimizedHitStripHeight: Double = 24.0
    public static let hoverDictateButtonID = "hover_dictate_btn"
    public static let hoverMeetingButtonID = "hover_meeting_btn"

    /// Canonical target `(width, height)` for each of the 3 Wispr Flow-style pill presentation modes.
    public static func targetSize(for mode: SpeakPillPresentationMode) -> (width: Double, height: Double) {
        switch mode {
        case .minimized:
            return (minimizedWidth, minimizedHeight)
        case .hoverActions:
            return (hoverActionsWidth, hoverActionsHeight)
        case .expanded:
            return (expandedWidth, expandedHeight)
        }
    }

    /// Drawn container `(width, height)` inside the `320×64` logical canvas (expanded uses `pillContainer` `308×52`).
    public static func drawnContainerSize(for mode: SpeakPillPresentationMode) -> (width: Double, height: Double) {
        switch mode {
        case .minimized:
            return (minimizedWidth, minimizedHeight)
        case .hoverActions:
            return (hoverActionsWidth, hoverActionsHeight)
        case .expanded:
            return (expandedWidth - 12.0, expandedHeight - 12.0)
        }
    }

    /// Target corner radius for each mode across Boring (`isFun == false`) and Fun (`isFun == true`).
    public static func cornerRadius(for mode: SpeakPillPresentationMode, isFun: Bool) -> Double {
        switch mode {
        case .minimized:
            return isFun ? 2.0 : 5.0
        case .hoverActions:
            return isFun ? 4.0 : 16.0
        case .expanded:
            return isFun ? 0.0 : 26.0
        }
    }

    /// Computes a horizontally centered pill rect pinned to the bottom (or top) edge of `pillContainer`.
    public func anchoredPillRect(
        width: Double,
        height: Double,
        anchor: SpeakPanelPosition = .bottom
    ) -> LayoutRect {
        let w = min(pillContainer.width, max(24.0, width))
        let h = min(pillContainer.height, max(6.0, height))
        let cx = (self.width - w) / 2.0
        let cy: Double
        switch anchor {
        case .bottom:
            cy = pillContainer.y + pillContainer.height - h
        case .top:
            cy = pillContainer.y
        }
        return LayoutRect(id: "pill_container", x: cx, y: cy, width: w, height: h, kind: "container")
    }

    /// Exact drawn pill container rect for any of the 3 states (identical across Boring & Fun).
    public func pillRect(
        for mode: SpeakPillPresentationMode,
        anchor: SpeakPanelPosition = .bottom
    ) -> LayoutRect {
        switch mode {
        case .expanded:
            return pillContainer
        case .minimized:
            return anchoredPillRect(width: Self.minimizedWidth, height: Self.minimizedHeight, anchor: anchor)
        case .hoverActions:
            return anchoredPillRect(width: Self.hoverActionsWidth, height: Self.hoverActionsHeight, anchor: anchor)
        }
    }

    /// Interpolated drawn pill rect during a smooth morph frame.
    public func morphPillRect(for morph: SpeakPillMorphSnapshot) -> LayoutRect {
        if morph.isSettled && morph.mode == .expanded {
            return pillContainer
        }
        return anchoredPillRect(width: morph.drawnWidth, height: morph.drawnHeight, anchor: morph.anchor)
    }

    /// Skin-invariant `Dictate` & `Meeting` button rects inside the `204×32` `.hoverActions` pill.
    public func hoverActionButtons(
        anchor: SpeakPanelPosition = .bottom
    ) -> (dictate: LayoutRect, meeting: LayoutRect) {
        hoverActionButtons(inside: pillRect(for: .hoverActions, anchor: anchor))
    }

    /// Computes the two action buttons inside an arbitrary hover-actions container rect (supports smooth morphing).
    public func hoverActionButtons(
        inside container: LayoutRect
    ) -> (dictate: LayoutRect, meeting: LayoutRect) {
        let padX: Double = 4.0
        let padY: Double = 4.0
        let gap: Double = 4.0
        let btnW = max(24.0, (container.width - padX * 2.0 - gap) / 2.0)
        let btnH = max(12.0, container.height - padY * 2.0)
        let dictate = LayoutRect(
            id: Self.hoverDictateButtonID,
            x: container.x + padX,
            y: container.y + padY,
            width: btnW,
            height: btnH,
            kind: "button"
        )
        let meeting = LayoutRect(
            id: Self.hoverMeetingButtonID,
            x: container.x + padX + btnW + gap,
            y: container.y + padY,
            width: btnW,
            height: btnH,
            kind: "button"
        )
        return (dictate, meeting)
    }

    /// Generous invisible hover/hit strip for each mode so approaching the tiny `76×10` bar feels effortless
    /// while everything outside stays click-through.
    public func hoverTriggerRect(
        for mode: SpeakPillPresentationMode,
        anchor: SpeakPanelPosition = .bottom
    ) -> LayoutRect {
        switch mode {
        case .minimized:
            let bar = pillRect(for: .minimized, anchor: anchor)
            let w = Self.minimizedHitStripWidth
            let h = Self.minimizedHitStripHeight
            return LayoutRect(
                id: "hover_trigger",
                x: (bar.centerX - w / 2.0).rounded(),
                y: (bar.centerY - h / 2.0).rounded(),
                width: w,
                height: h,
                kind: "container"
            )
        case .hoverActions:
            let pill = pillRect(for: .hoverActions, anchor: anchor)
            let pad: Double = 6.0
            return LayoutRect(
                id: "hover_trigger",
                x: pill.x - pad,
                y: pill.y - pad,
                width: pill.width + pad * 2.0,
                height: pill.height + pad * 2.0,
                kind: "container"
            )
        case .expanded:
            return LayoutRect(
                id: "hover_trigger",
                x: 0.0,
                y: 0.0,
                width: width,
                height: height,
                kind: "container"
            )
        }
    }

    /// Mode-aware hit-testing in canonical `320×64` canvas coordinates (returns `nil` outside active pill/strip).
    public func hitTest(
        x: Double,
        y: Double,
        mode: SpeakPillPresentationMode,
        anchor: SpeakPanelPosition = .bottom
    ) -> LayoutRect? {
        switch mode {
        case .expanded:
            return hitTest(x: x, y: y)
        case .hoverActions:
            let pill = pillRect(for: .hoverActions, anchor: anchor)
            let buttons = hoverActionButtons(inside: pill)
            if buttons.dictate.contains(x: x, y: y) { return buttons.dictate }
            if buttons.meeting.contains(x: x, y: y) { return buttons.meeting }
            if pill.contains(x: x, y: y) { return pill }
            return nil
        case .minimized:
            let trigger = hoverTriggerRect(for: .minimized, anchor: anchor)
            if trigger.contains(x: x, y: y) {
                return pillRect(for: .minimized, anchor: anchor)
            }
            return nil
        }
    }

    /// Computes a horizontally centered compact capsule rect anchored to the bottom of `pillContainer`.
    public func collapsedRect(width: Double = SpeakSkinLayout.minimizedWidth, height: Double = SpeakSkinLayout.minimizedHeight) -> LayoutRect {
        anchoredPillRect(width: width, height: height, anchor: .bottom)
    }
}

/// Pure, skin-invariant layout geometry for Variant C — Minimal Pinnable Studio Window (`660x462`, `172px` rail).
///
/// Identical geometry, row heights, and hit targets across Boring (`NativeMinimalSkin`) and Fun (`PixelBiomeSkin`).
public struct SpeakStudioLayout: Sendable, Equatable {
    public static let canonicalWidth: UInt32 = 660
    public static let canonicalHeight: UInt32 = 462
    public static let railWidth: Double = 172.0
    public static let headerHeight: Double = 40.0
    public static let brandHeaderHeight: Double = 52.0
    public static let navRowHeight: Double = 32.0
    public static let navRowGap: Double = 4.0
    public static let dockHeight: Double = 88.0
    public static let recordRowHeight: Double = 56.0
    public static let navigationOrder: [SpeakPanelTab] = [.dictations, .meetings, .snippets, .settings]

    public let width: Double
    public let height: Double
    public let windowContainer: LayoutRect
    public let leftRail: LayoutRect
    public let brandHeader: LayoutRect
    public let navItems: [LayoutRect]
    public let dockDictationButton: LayoutRect
    public let dockMeetingButton: LayoutRect
    public let topHeader: LayoutRect
    public let pinButton: LayoutRect
    public let closeButton: LayoutRect
    public let contentPane: LayoutRect

    public init(width: UInt32 = canonicalWidth, height: UInt32 = canonicalHeight) {
        let w = Double(width)
        let h = Double(height)
        self.width = w
        self.height = h
        self.windowContainer = LayoutRect(id: "studio_window", x: 0, y: 0, width: w, height: h, kind: "container")

        let railW = min(Self.railWidth, max(120.0, w * 0.4))
        self.leftRail = LayoutRect(id: "left_rail", x: 0, y: 0, width: railW, height: h, kind: "container")
        self.brandHeader = LayoutRect(id: "brand_header", x: 12, y: 12, width: railW - 24, height: Self.brandHeaderHeight - 12, kind: "header")

        let navTop = Self.brandHeaderHeight + 10.0
        var items: [LayoutRect] = []
        items.reserveCapacity(Self.navigationOrder.count)
        for (idx, tab) in Self.navigationOrder.enumerated() {
            let y = navTop + Double(idx) * (Self.navRowHeight + Self.navRowGap)
            items.append(LayoutRect(
                id: "nav_\(tab.rawValue)",
                x: 10,
                y: y,
                width: railW - 20,
                height: Self.navRowHeight,
                kind: "button"
            ))
        }
        self.navItems = items

        let dockTop = max(navTop + Double(Self.navigationOrder.count) * (Self.navRowHeight + Self.navRowGap) + 8.0, h - Self.dockHeight)
        let btnW = railW - 20.0
        let btnH = 32.0
        self.dockDictationButton = LayoutRect(
            id: "dock_dictation",
            x: 10,
            y: dockTop + 8.0,
            width: btnW,
            height: btnH,
            kind: "button"
        )
        self.dockMeetingButton = LayoutRect(
            id: "dock_meeting",
            x: 10,
            y: dockTop + 8.0 + btnH + 8.0,
            width: btnW,
            height: btnH,
            kind: "button"
        )

        let paneW = max(120.0, w - railW)
        self.topHeader = LayoutRect(id: "top_header", x: railW, y: 0, width: paneW, height: Self.headerHeight, kind: "header")
        let closeW = 28.0
        let pinW = 58.0
        let btnY = (Self.headerHeight - 24.0) / 2.0
        self.closeButton = LayoutRect(
            id: "header_close",
            x: w - 12.0 - closeW,
            y: btnY,
            width: closeW,
            height: 24.0,
            kind: "button"
        )
        self.pinButton = LayoutRect(
            id: "header_pin",
            x: closeButton.x - 6.0 - pinW,
            y: btnY,
            width: pinW,
            height: 24.0,
            kind: "button"
        )
        self.contentPane = LayoutRect(
            id: "content_pane",
            x: railW,
            y: Self.headerHeight,
            width: paneW,
            height: max(40.0, h - Self.headerHeight),
            kind: "container"
        )
    }

    public var allRects: [LayoutRect] {
        [windowContainer, leftRail, brandHeader]
            + navItems
            + [dockDictationButton, dockMeetingButton, topHeader, pinButton, closeButton, contentPane]
    }
}

/// Explicit 3-state Wispr Flow-style floating pill presentation mode.
public enum SpeakPillPresentationMode: String, Sendable, Equatable, Codable, CaseIterable {
    /// Quiet idle dark capsule (`76 × 10` pt).
    case minimized
    /// Idle + pointer hovered compact quick-action pill (`204 × 32` pt) with Dictate & Meeting buttons.
    case hoverActions = "hover_actions"
    /// Full live pill (`320 × 64` pt) for Listening, Transcribing, Done, Error, or Active Meeting.
    case expanded

    public static func resolve(_ raw: String?) -> SpeakPillPresentationMode? {
        guard let raw else { return nil }
        switch raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "minimized", "collapsed", "bar":
            return .minimized
        case "hover", "hover_actions", "hover-actions", "actions":
            return .hoverActions
        case "expanded", "full":
            return .expanded
        default:
            return nil
        }
    }
}

/// Pure frame snapshot describing the pill's current animated geometry & opacity across all 3 states.
public struct SpeakPillMorphSnapshot: Sendable, Equatable {
    public let mode: SpeakPillPresentationMode
    public let fromMode: SpeakPillPresentationMode
    public let progress: Double
    public let width: Double
    public let height: Double
    public let drawnWidth: Double
    public let drawnHeight: Double
    public let cornerRadius: Double
    public let contentAlpha: Double
    public let anchor: SpeakPanelPosition
    public let hoveredActionID: String?

    public var isSettled: Bool {
        progress >= 1.0 && fromMode == mode
    }

    public init(
        mode: SpeakPillPresentationMode,
        fromMode: SpeakPillPresentationMode? = nil,
        progress: Double = 1.0,
        width: Double,
        height: Double,
        drawnWidth: Double,
        drawnHeight: Double,
        cornerRadius: Double,
        contentAlpha: Double = 1.0,
        anchor: SpeakPanelPosition = .bottom,
        hoveredActionID: String? = nil
    ) {
        self.mode = mode
        self.fromMode = fromMode ?? mode
        self.progress = min(max(progress, 0.0), 1.0)
        self.width = width
        self.height = height
        self.drawnWidth = drawnWidth
        self.drawnHeight = drawnHeight
        self.cornerRadius = cornerRadius
        self.contentAlpha = min(max(contentAlpha, 0.0), 1.0)
        self.anchor = anchor
        self.hoveredActionID = hoveredActionID
    }

    public static func settled(
        mode: SpeakPillPresentationMode,
        isFun: Bool,
        anchor: SpeakPanelPosition = .bottom,
        hoveredActionID: String? = nil
    ) -> SpeakPillMorphSnapshot {
        let target = SpeakSkinLayout.targetSize(for: mode)
        let drawn = SpeakSkinLayout.drawnContainerSize(for: mode)
        let radius = SpeakSkinLayout.cornerRadius(for: mode, isFun: isFun)
        return SpeakPillMorphSnapshot(
            mode: mode,
            fromMode: mode,
            progress: 1.0,
            width: target.width,
            height: target.height,
            drawnWidth: drawn.width,
            drawnHeight: drawn.height,
            cornerRadius: radius,
            contentAlpha: 1.0,
            anchor: anchor,
            hoveredActionID: hoveredActionID
        )
    }
}

/// Pure deterministic cubic ease-out (`180ms` hover / `200ms` expand, `0ms` under `reduceMotion`) morph interpolator.
public struct SpeakPillMorphAnimator: Sendable, Equatable {
    public static let hoverMorphDurationMs: UInt64 = 180
    public static let expandMorphDurationMs: UInt64 = 200

    public private(set) var targetMode: SpeakPillPresentationMode
    public private(set) var fromMode: SpeakPillPresentationMode
    public private(set) var isFun: Bool
    public private(set) var anchor: SpeakPanelPosition
    public private(set) var hoveredActionID: String?
    public private(set) var lastTimestampMs: UInt64

    private var startWidth: Double
    private var startHeight: Double
    private var startDrawnWidth: Double
    private var startDrawnHeight: Double
    private var startRadius: Double
    private var startedAtMs: UInt64
    private var durationMs: UInt64

    public init(
        initialMode: SpeakPillPresentationMode = .minimized,
        isFun: Bool = false,
        anchor: SpeakPanelPosition = .bottom,
        nowMs: UInt64 = 0
    ) {
        let target = SpeakSkinLayout.targetSize(for: initialMode)
        let drawn = SpeakSkinLayout.drawnContainerSize(for: initialMode)
        let radius = SpeakSkinLayout.cornerRadius(for: initialMode, isFun: isFun)
        self.targetMode = initialMode
        self.fromMode = initialMode
        self.isFun = isFun
        self.anchor = anchor
        self.hoveredActionID = nil
        self.lastTimestampMs = nowMs
        self.startWidth = target.width
        self.startHeight = target.height
        self.startDrawnWidth = drawn.width
        self.startDrawnHeight = drawn.height
        self.startRadius = radius
        self.startedAtMs = nowMs
        self.durationMs = 0
    }

    public static func durationMs(
        from previous: SpeakPillPresentationMode,
        to next: SpeakPillPresentationMode,
        reduceMotion: Bool
    ) -> UInt64 {
        guard !reduceMotion, previous != next else { return 0 }
        if previous == .expanded || next == .expanded {
            return expandMorphDurationMs
        }
        return hoverMorphDurationMs
    }

    public static func easeOutCubic(_ linearT: Double) -> Double {
        let u = min(max(linearT, 0.0), 1.0)
        let inv = 1.0 - u
        return 1.0 - inv * inv * inv
    }

    public func isAnimating(at nowMs: UInt64) -> Bool {
        guard durationMs > 0 else { return false }
        let elapsed = nowMs >= startedAtMs ? (nowMs - startedAtMs) : 0
        return elapsed < durationMs
    }

    public mutating func setStyle(isFun: Bool, anchor: SpeakPanelPosition, reduceMotion: Bool, nowMs: UInt64) {
        self.isFun = isFun
        self.anchor = anchor
        if reduceMotion {
            snap(to: targetMode, nowMs: nowMs)
        }
    }

    public mutating func setHoveredActionID(_ id: String?) {
        self.hoveredActionID = id
    }

    public mutating func snap(to mode: SpeakPillPresentationMode, nowMs: UInt64) {
        let target = SpeakSkinLayout.targetSize(for: mode)
        let drawn = SpeakSkinLayout.drawnContainerSize(for: mode)
        let radius = SpeakSkinLayout.cornerRadius(for: mode, isFun: isFun)
        self.fromMode = mode
        self.targetMode = mode
        self.startWidth = target.width
        self.startHeight = target.height
        self.startDrawnWidth = drawn.width
        self.startDrawnHeight = drawn.height
        self.startRadius = radius
        self.startedAtMs = nowMs
        self.durationMs = 0
        self.lastTimestampMs = nowMs
    }

    public mutating func transition(
        to nextMode: SpeakPillPresentationMode,
        nowMs: UInt64,
        reduceMotion: Bool
    ) {
        if reduceMotion {
            snap(to: nextMode, nowMs: nowMs)
            return
        }
        guard nextMode != targetMode else {
            lastTimestampMs = nowMs
            return
        }
        let current = snapshot(at: nowMs)
        self.fromMode = current.mode
        self.startWidth = current.width
        self.startHeight = current.height
        self.startDrawnWidth = current.drawnWidth
        self.startDrawnHeight = current.drawnHeight
        self.startRadius = current.cornerRadius
        self.targetMode = nextMode
        self.startedAtMs = nowMs
        self.durationMs = Self.durationMs(from: current.mode, to: nextMode, reduceMotion: false)
        self.lastTimestampMs = nowMs
    }

    public mutating func snapshot(at nowMs: UInt64) -> SpeakPillMorphSnapshot {
        lastTimestampMs = nowMs
        let snap = evaluate(at: nowMs)
        if snap.isSettled && durationMs > 0 {
            durationMs = 0
            fromMode = targetMode
        }
        return snap
    }

    public func evaluate(at nowMs: UInt64) -> SpeakPillMorphSnapshot {
        let endSize = SpeakSkinLayout.targetSize(for: targetMode)
        let endDrawn = SpeakSkinLayout.drawnContainerSize(for: targetMode)
        let endRadius = SpeakSkinLayout.cornerRadius(for: targetMode, isFun: isFun)

        guard durationMs > 0 else {
            return SpeakPillMorphSnapshot(
                mode: targetMode,
                fromMode: targetMode,
                progress: 1.0,
                width: endSize.width,
                height: endSize.height,
                drawnWidth: endDrawn.width,
                drawnHeight: endDrawn.height,
                cornerRadius: endRadius,
                contentAlpha: 1.0,
                anchor: anchor,
                hoveredActionID: hoveredActionID
            )
        }

        let elapsed = nowMs >= startedAtMs ? (nowMs - startedAtMs) : 0
        if elapsed >= durationMs {
            return SpeakPillMorphSnapshot(
                mode: targetMode,
                fromMode: targetMode,
                progress: 1.0,
                width: endSize.width,
                height: endSize.height,
                drawnWidth: endDrawn.width,
                drawnHeight: endDrawn.height,
                cornerRadius: endRadius,
                contentAlpha: 1.0,
                anchor: anchor,
                hoveredActionID: hoveredActionID
            )
        }

        let linear = Double(elapsed) / Double(durationMs)
        let eased = Self.easeOutCubic(linear)
        let lerp: (Double, Double) -> Double = { a, b in a + (b - a) * eased }
        let contentAlpha: Double
        if targetMode == .minimized {
            contentAlpha = max(0.0, 1.0 - eased / 0.35)
        } else {
            contentAlpha = min(1.0, max(0.0, (eased - 0.30) / 0.70))
        }

        return SpeakPillMorphSnapshot(
            mode: targetMode,
            fromMode: fromMode,
            progress: eased,
            width: lerp(startWidth, endSize.width),
            height: lerp(startHeight, endSize.height),
            drawnWidth: lerp(startDrawnWidth, endDrawn.width),
            drawnHeight: lerp(startDrawnHeight, endDrawn.height),
            cornerRadius: lerp(startRadius, endRadius),
            contentAlpha: contentAlpha,
            anchor: anchor,
            hoveredActionID: hoveredActionID
        )
    }
}

/// Legacy 2-state compact vs full presentation alias (maps to `SpeakPillPresentationMode`).
public enum SpeakPillPresentation: String, Sendable, Equatable, Codable {
    case collapsed
    case full

    public var mode: SpeakPillPresentationMode {
        switch self {
        case .collapsed: return .minimized
        case .full: return .expanded
        }
    }
}

public struct SpeakCollapsedSpec: Sendable, Equatable {
    public let width: Double
    public let height: Double
    public let idleMotif: String
    public let hintText: String

    public init(
        width: Double = SpeakSkinLayout.minimizedWidth,
        height: Double = SpeakSkinLayout.minimizedHeight,
        idleMotif: String,
        hintText: String = "⌘⇧D"
    ) {
        self.width = width
        self.height = height
        self.idleMotif = idleMotif
        self.hintText = hintText
    }
}

public struct SpeakFullSpec: Sendable, Equatable {
    public let cornerStyle: String
    public let showSubLabel: Bool

    public init(cornerStyle: String, showSubLabel: Bool) {
        self.cornerStyle = cornerStyle
        self.showSubLabel = showSubLabel
    }
}

public enum SpeakGettingReadyMotif: String, Sendable, Equatable, CaseIterable {
    case emberIgnition = "ember-ignition"
    case orbitalLock = "orbital-lock"
    case hollyChime = "holly-chime"
    case filamentGlow = "filament-glow"
    case sonarRipple = "sonar-ripple"
    case petalBurst = "petal-burst"
    case scanlineSurge = "scanline-surge"
    case fireflyRise = "firefly-rise"
    case fireworkBurst = "firework-burst"
    case spiritFlare = "spirit-flare"
    case cleanHalo = "clean-halo"
}

public enum SpeakSpeakingMotif: String, Sendable, Equatable, CaseIterable {
    case templeTorches = "temple-torches"
    case starTelemetry = "star-telemetry"
    case sleighBells = "sleigh-bells"
    case warmVuMeter = "warm-vu-meter"
    case depthBars = "depth-bars"
    case blossomWaves = "blossom-waves"
    case neonEqualizer = "neon-equalizer"
    case canopyPulse = "canopy-pulse"
    case sparkColumns = "spark-columns"
    case lanternBars = "lantern-bars"
    case studioSmooth = "studio-smooth"
}

public enum SpeakFinishingMotif: String, Sendable, Equatable, CaseIterable {
    case templeSeal = "temple-seal"
    case warpFlash = "warp-flash"
    case giftSparkle = "gift-sparkle"
    case vinylChime = "vinyl-chime"
    case bubbleCascade = "bubble-cascade"
    case petalDrift = "petal-drift"
    case comboClear = "combo-clear"
    case sporeBloom = "spore-bloom"
    case finaleStarburst = "finale-starburst"
    case spectralSweep = "spectral-sweep"
    case crispCheck = "crisp-check"
}

/// Edge/corner-only frame motif style for Fun biome virtual camera overlays (never obscures the caller's face).
public enum CameraOverlayFrameStyle: String, Sendable, Equatable, CaseIterable {
    case sandstoneBrackets = "sandstone-brackets"
    case spaceHudReticle = "space-hud-reticle"
    case hollyFrost = "holly-frost"
    case brassStudio = "brass-studio"
    case portholeKelp = "porthole-kelp"
    case toriiSakura = "torii-sakura"
    case neonCrtDoubleBevel = "neon-crt-double-bevel"
    case mossyVine = "mossy-vine"
    case starRivet = "star-rivet"
    case cornerCobwebs = "corner-cobwebs"
}

/// Distinct corner ornament detail paired with each Fun biome's `CameraOverlayFrameStyle`.
public enum CameraOverlayCornerAccent: String, Sendable, Equatable, CaseIterable {
    case templeCarving = "temple-carving"
    case orbitalCrosshair = "orbital-crosshair"
    case hollyBerry = "holly-berry"
    case warmBrassStud = "warm-brass-stud"
    case portholeBolt = "porthole-bolt"
    case sakuraPetal = "sakura-petal"
    case neonScanline = "neon-scanline"
    case fireflyLeaf = "firefly-leaf"
    case patriotStar = "patriot-star"
    case spiderWeb = "spider-web"
}

/// Explicit per-biome camera overlay specification for every one of the 10 built-in Fun biomes.
public struct CameraOverlayBiomeSpec: Sendable, Equatable {
    public let biome: SpeakBiomeID
    public let frameStyle: CameraOverlayFrameStyle
    public let cornerAccent: CameraOverlayCornerAccent
    public let borderColor: RGBA8Color
    public let badgeTag: String
    public let idleCornerAlpha: Double
    public let activeBadgeColor: RGBA8Color

    public init(
        biome: SpeakBiomeID,
        frameStyle: CameraOverlayFrameStyle,
        cornerAccent: CameraOverlayCornerAccent,
        borderColor: RGBA8Color,
        badgeTag: String,
        idleCornerAlpha: Double,
        activeBadgeColor: RGBA8Color
    ) {
        self.biome = biome
        self.frameStyle = frameStyle
        self.cornerAccent = cornerAccent
        self.borderColor = borderColor
        self.badgeTag = badgeTag
        self.idleCornerAlpha = min(max(idleCornerAlpha, 0.0), 1.0)
        self.activeBadgeColor = activeBadgeColor
    }

    public static func fun(_ biome: SpeakBiomeID) -> CameraOverlayBiomeSpec {
        let tokens = SpeakThemeTokens.fun(biome)
        switch biome {
        case .ancientTemple:
            return CameraOverlayBiomeSpec(
                biome: biome,
                frameStyle: .sandstoneBrackets,
                cornerAccent: .templeCarving,
                borderColor: tokens.borderHi,
                badgeTag: biome.shortTag,
                idleCornerAlpha: 0.65,
                activeBadgeColor: tokens.accent
            )
        case .space:
            return CameraOverlayBiomeSpec(
                biome: biome,
                frameStyle: .spaceHudReticle,
                cornerAccent: .orbitalCrosshair,
                borderColor: tokens.borderHi,
                badgeTag: biome.shortTag,
                idleCornerAlpha: 0.62,
                activeBadgeColor: tokens.accent
            )
        case .christmas:
            return CameraOverlayBiomeSpec(
                biome: biome,
                frameStyle: .hollyFrost,
                cornerAccent: .hollyBerry,
                borderColor: tokens.borderHi,
                badgeTag: biome.shortTag,
                idleCornerAlpha: 0.68,
                activeBadgeColor: tokens.accent
            )
        case .cozyStudio:
            return CameraOverlayBiomeSpec(
                biome: biome,
                frameStyle: .brassStudio,
                cornerAccent: .warmBrassStud,
                borderColor: tokens.borderHi,
                badgeTag: biome.shortTag,
                idleCornerAlpha: 0.64,
                activeBadgeColor: tokens.accent
            )
        case .deepOcean:
            return CameraOverlayBiomeSpec(
                biome: biome,
                frameStyle: .portholeKelp,
                cornerAccent: .portholeBolt,
                borderColor: tokens.borderHi,
                badgeTag: biome.shortTag,
                idleCornerAlpha: 0.64,
                activeBadgeColor: tokens.accent
            )
        case .sakuraShrine:
            return CameraOverlayBiomeSpec(
                biome: biome,
                frameStyle: .toriiSakura,
                cornerAccent: .sakuraPetal,
                borderColor: tokens.borderHi,
                badgeTag: biome.shortTag,
                idleCornerAlpha: 0.66,
                activeBadgeColor: tokens.accent
            )
        case .cyberArcade:
            return CameraOverlayBiomeSpec(
                biome: biome,
                frameStyle: .neonCrtDoubleBevel,
                cornerAccent: .neonScanline,
                borderColor: tokens.borderHi,
                badgeTag: biome.shortTag,
                idleCornerAlpha: 0.70,
                activeBadgeColor: tokens.accent
            )
        case .enchantedForest:
            return CameraOverlayBiomeSpec(
                biome: biome,
                frameStyle: .mossyVine,
                cornerAccent: .fireflyLeaf,
                borderColor: tokens.borderHi,
                badgeTag: biome.shortTag,
                idleCornerAlpha: 0.65,
                activeBadgeColor: tokens.accent
            )
        case .fourthOfJuly:
            return CameraOverlayBiomeSpec(
                biome: biome,
                frameStyle: .starRivet,
                cornerAccent: .patriotStar,
                borderColor: tokens.borderHi,
                badgeTag: biome.shortTag,
                idleCornerAlpha: 0.66,
                activeBadgeColor: tokens.accent
            )
        case .halloween:
            return CameraOverlayBiomeSpec(
                biome: biome,
                frameStyle: .cornerCobwebs,
                cornerAccent: .spiderWeb,
                borderColor: tokens.borderHi,
                badgeTag: biome.shortTag,
                idleCornerAlpha: 0.68,
                activeBadgeColor: tokens.accent
            )
        }
    }

    /// Exhaustive map of all 10 built-in Fun biomes to their camera overlay specifications.
    public static let allFunSpecs: [SpeakBiomeID: CameraOverlayBiomeSpec] = Dictionary(
        uniqueKeysWithValues: SpeakBiomeID.allCases.map { ($0, fun($0)) }
    )

    /// Resolves a camera overlay spec for any canonical or custom user pixel biome descriptor.
    public static func forDescriptor(_ descriptor: BiomeDescriptor) -> CameraOverlayBiomeSpec {
        if let builtin = SpeakBiomeID(rawValue: descriptor.id) {
            return fun(builtin)
        }
        let tokens = SpeakThemeTokens(from: descriptor)
        let rawTag = descriptor.shortLabel.trimmingCharacters(in: .whitespacesAndNewlines)
        let tag = String((rawTag.isEmpty ? descriptor.name : rawTag).prefix(10)).uppercased()
        return CameraOverlayBiomeSpec(
            biome: .ancientTemple,
            frameStyle: .sandstoneBrackets,
            cornerAccent: .templeCarving,
            borderColor: tokens.borderHi,
            badgeTag: tag.isEmpty ? "CUSTOM" : tag,
            idleCornerAlpha: 0.65,
            activeBadgeColor: tokens.accent
        )
    }
}

/// Enterprise / Boring camera overlay token specification (zero OwO/Buddy/biome chrome, transparent when idle).
public struct CameraOverlayEnterpriseSpec: Sendable, Equatable {
    public let palette: SpeakBoringPaletteID
    public let pillFill: RGBA8Color
    public let pillBorder: RGBA8Color
    public let textColor: RGBA8Color
    public let recordingDotColor: RGBA8Color
    public let dictatingDotColor: RGBA8Color
    public let idleTransparent: Bool

    public static func from(
        tokens: SpeakThemeTokens,
        palette: SpeakBoringPaletteID = .slateDark
    ) -> CameraOverlayEnterpriseSpec {
        CameraOverlayEnterpriseSpec(
            palette: palette,
            pillFill: tokens.panel.withAlpha(tokens.isLight ? 236 : 224),
            pillBorder: tokens.borderHi.withAlpha(tokens.isLight ? 210 : 195),
            textColor: tokens.text,
            recordingDotColor: tokens.err,
            dictatingDotColor: tokens.accent,
            idleTransparent: true
        )
    }

    public static func boring(_ palette: SpeakBoringPaletteID) -> CameraOverlayEnterpriseSpec {
        from(tokens: SpeakThemeTokens.boring(palette), palette: palette)
    }

    public static let allBoringSpecs: [SpeakBoringPaletteID: CameraOverlayEnterpriseSpec] = Dictionary(
        uniqueKeysWithValues: SpeakBoringPaletteID.allCases.map { ($0, boring($0)) }
    )
}

/// Data-driven visual & animation specification for every Fun biome and Boring palette.
public struct SpeakBiomeVisualSpec: Sendable, Equatable {
    public let slug: String
    public let collapsed: SpeakCollapsedSpec
    public let full: SpeakFullSpec
    public let gettingReady: SpeakGettingReadyMotif
    public let speaking: SpeakSpeakingMotif
    public let finishing: SpeakFinishingMotif
    public let cameraOverlay: CameraOverlayBiomeSpec?

    public static func fun(_ biome: SpeakBiomeID) -> SpeakBiomeVisualSpec {
        let cam = CameraOverlayBiomeSpec.fun(biome)
        switch biome {
        case .ancientTemple:
            return SpeakBiomeVisualSpec(
                slug: biome.rawValue,
                collapsed: SpeakCollapsedSpec(idleMotif: "temple-ember"),
                full: SpeakFullSpec(cornerStyle: "stone-bracket", showSubLabel: true),
                gettingReady: .emberIgnition,
                speaking: .templeTorches,
                finishing: .templeSeal,
                cameraOverlay: cam
            )
        case .space:
            return SpeakBiomeVisualSpec(
                slug: biome.rawValue,
                collapsed: SpeakCollapsedSpec(idleMotif: "star-blip"),
                full: SpeakFullSpec(cornerStyle: "orbital-bevel", showSubLabel: true),
                gettingReady: .orbitalLock,
                speaking: .starTelemetry,
                finishing: .warpFlash,
                cameraOverlay: cam
            )
        case .christmas:
            return SpeakBiomeVisualSpec(
                slug: biome.rawValue,
                collapsed: SpeakCollapsedSpec(idleMotif: "twin-lights"),
                full: SpeakFullSpec(cornerStyle: "holly-studs", showSubLabel: true),
                gettingReady: .hollyChime,
                speaking: .sleighBells,
                finishing: .giftSparkle,
                cameraOverlay: cam
            )
        case .cozyStudio:
            return SpeakBiomeVisualSpec(
                slug: biome.rawValue,
                collapsed: SpeakCollapsedSpec(idleMotif: "hearth-glow"),
                full: SpeakFullSpec(cornerStyle: "brass-rivet", showSubLabel: true),
                gettingReady: .filamentGlow,
                speaking: .warmVuMeter,
                finishing: .vinylChime,
                cameraOverlay: cam
            )
        case .deepOcean:
            return SpeakBiomeVisualSpec(
                slug: biome.rawValue,
                collapsed: SpeakCollapsedSpec(idleMotif: "sonar-ping"),
                full: SpeakFullSpec(cornerStyle: "porthole-stud", showSubLabel: true),
                gettingReady: .sonarRipple,
                speaking: .depthBars,
                finishing: .bubbleCascade,
                cameraOverlay: cam
            )
        case .sakuraShrine:
            return SpeakBiomeVisualSpec(
                slug: biome.rawValue,
                collapsed: SpeakCollapsedSpec(idleMotif: "sakura-petal"),
                full: SpeakFullSpec(cornerStyle: "torii-bracket", showSubLabel: true),
                gettingReady: .petalBurst,
                speaking: .blossomWaves,
                finishing: .petalDrift,
                cameraOverlay: cam
            )
        case .cyberArcade:
            return SpeakBiomeVisualSpec(
                slug: biome.rawValue,
                collapsed: SpeakCollapsedSpec(idleMotif: "neon-pulse"),
                full: SpeakFullSpec(cornerStyle: "crt-notch", showSubLabel: true),
                gettingReady: .scanlineSurge,
                speaking: .neonEqualizer,
                finishing: .comboClear,
                cameraOverlay: cam
            )
        case .enchantedForest:
            return SpeakBiomeVisualSpec(
                slug: biome.rawValue,
                collapsed: SpeakCollapsedSpec(idleMotif: "firefly-glow"),
                full: SpeakFullSpec(cornerStyle: "moss-corner", showSubLabel: true),
                gettingReady: .fireflyRise,
                speaking: .canopyPulse,
                finishing: .sporeBloom,
                cameraOverlay: cam
            )
        case .fourthOfJuly:
            return SpeakBiomeVisualSpec(
                slug: biome.rawValue,
                collapsed: SpeakCollapsedSpec(idleMotif: "july-spark"),
                full: SpeakFullSpec(cornerStyle: "star-rivet", showSubLabel: true),
                gettingReady: .fireworkBurst,
                speaking: .sparkColumns,
                finishing: .finaleStarburst,
                cameraOverlay: cam
            )
        case .halloween:
            return SpeakBiomeVisualSpec(
                slug: biome.rawValue,
                collapsed: SpeakCollapsedSpec(idleMotif: "lantern-flicker"),
                full: SpeakFullSpec(cornerStyle: "iron-spike", showSubLabel: true),
                gettingReady: .spiritFlare,
                speaking: .lanternBars,
                finishing: .spectralSweep,
                cameraOverlay: cam
            )
        }
    }

    public static func boring(_ palette: SpeakBoringPaletteID) -> SpeakBiomeVisualSpec {
        SpeakBiomeVisualSpec(
            slug: palette.rawValue,
            collapsed: SpeakCollapsedSpec(idleMotif: "minimal-breath"),
            full: SpeakFullSpec(cornerStyle: "capsule-hairline", showSubLabel: false),
            gettingReady: .cleanHalo,
            speaking: .studioSmooth,
            finishing: .crispCheck,
            cameraOverlay: nil
        )
    }

    /// Ease-out progress in `0...1` for a bounded state-entry transition (`nil` once finished or when `reduceMotion`).
    public static func entryProgress(phaseMs: UInt64, durationMs: UInt64, reduceMotion: Bool) -> Double? {
        guard !reduceMotion, durationMs > 0, phaseMs < durationMs else { return nil }
        let linear = Double(phaseMs) / Double(durationMs)
        return 1.0 - (1.0 - linear) * (1.0 - linear)
    }

    /// Left-to-right warm-up bar wave during the first `280ms` of `.listening` so pressing `⌘⇧D` feels alive immediately.
    public static func listeningWarmupBand(index: Int, phaseMs: UInt64, reduceMotion: Bool) -> Float {
        guard let progress = entryProgress(phaseMs: phaseMs, durationMs: 280, reduceMotion: reduceMotion) else {
            return 0.0
        }
        let waveCenter = progress * 8.5 - 0.5
        let dist = abs(Double(index) - waveCenter)
        let envelope = max(0.0, 1.0 - dist / 2.2) * (1.0 - progress * 0.65)
        return Float(0.18 + envelope * 0.54)
    }

    /// Celebratory left-to-right ripple boost across bars during the first `350ms` of `.done`.
    public static func doneRippleBoost(index: Int, phaseMs: UInt64, reduceMotion: Bool) -> Float {
        guard !reduceMotion, phaseMs < 350 else { return 0.0 }
        let localStart = Double(index) * 32.0
        let elapsed = Double(phaseMs) - localStart
        guard elapsed >= 0.0, elapsed < 190.0 else { return 0.0 }
        let u = elapsed / 190.0
        return Float(sin(u * Double.pi) * 0.42)
    }
}

/// Decoupled presentation boundary for `OwO Speak`'s floating `NSPanel` and offscreen capture renderer.
///
/// Skins consume ONLY `SpeakState` + `SpeakSkinLayout` + `phaseMs` and NEVER touch ASR, XPC, audio, or vault internals.
public protocol SpeakSkin: Sendable {
    var id: SpeakSkinID { get }
    var displayMode: String { get }
    var usesPixelAssets: Bool { get }
    var prefersVibrancy: Bool { get }
    var reduceMotion: Bool { get }
    var isLightAppearance: Bool { get }
    var themeTokens: SpeakThemeTokens { get }
    var visualSpec: SpeakBiomeVisualSpec { get }
    func renderPrimitives(state: SpeakState, layout: SpeakSkinLayout, phaseMs: UInt64) -> [SpeakDrawPrimitive]
    func renderPrimitives(
        state: SpeakState,
        layout: SpeakSkinLayout,
        phaseMs: UInt64,
        presentation: SpeakPillPresentation
    ) -> [SpeakDrawPrimitive]
    func renderPrimitives(
        state: SpeakState,
        layout: SpeakSkinLayout,
        phaseMs: UInt64,
        morph: SpeakPillMorphSnapshot
    ) -> [SpeakDrawPrimitive]
}

public extension SpeakSkin {
    var reduceMotion: Bool { false }
    var isLightAppearance: Bool { false }
    var chromeStyle: String { id == .pixelBiome ? "pixel" : "minimal" }
    var slotMode: String { id == .pixelBiome ? "habitat" : "metrics" }
    var colorSchemeSlug: String? {
        if let minimal = self as? NativeMinimalSkin {
            return minimal.customDescriptor?.colorScheme ?? minimal.palette.rawValue
        }
        return nil
    }
    var themeTokens: SpeakThemeTokens { .boring(.slateDark) }
    var visualSpec: SpeakBiomeVisualSpec { .boring(.slateDark) }

    func renderPrimitives(state: SpeakState, layout: SpeakSkinLayout) -> [SpeakDrawPrimitive] {
        renderPrimitives(state: state, layout: layout, phaseMs: 0, mode: .expanded)
    }

    func renderPrimitives(
        state: SpeakState,
        layout: SpeakSkinLayout,
        phaseMs: UInt64,
        presentation: SpeakPillPresentation
    ) -> [SpeakDrawPrimitive] {
        renderPrimitives(state: state, layout: layout, phaseMs: phaseMs, mode: presentation.mode)
    }

    func renderPrimitives(
        state: SpeakState,
        layout: SpeakSkinLayout,
        phaseMs: UInt64,
        mode: SpeakPillPresentationMode,
        anchor: SpeakPanelPosition = .bottom,
        hoveredActionID: String? = nil
    ) -> [SpeakDrawPrimitive] {
        renderPrimitives(
            state: state,
            layout: layout,
            phaseMs: phaseMs,
            morph: SpeakPillMorphSnapshot.settled(
                mode: mode,
                isFun: usesPixelAssets,
                anchor: anchor,
                hoveredActionID: hoveredActionID
            )
        )
    }

    func renderPrimitives(
        state: SpeakState,
        layout: SpeakSkinLayout,
        phaseMs: UInt64,
        morph: SpeakPillMorphSnapshot
    ) -> [SpeakDrawPrimitive] {
        renderPrimitives(state: state, layout: layout, phaseMs: phaseMs)
    }
}

/// Zero-pixel Boring/Enterprise default skin (`v2-master.md` §3.2 `native-minimal`) themed by
/// all canonical minimal palettes (including `high-contrast`) and custom minimal biome packs.
public struct NativeMinimalSkin: SpeakSkin {
    public let id: SpeakSkinID = .nativeMinimal
    public let displayMode: String = "boring"
    public let usesPixelAssets: Bool = false
    public let prefersVibrancy: Bool = true
    public let palette: SpeakBoringPaletteID
    public let reduceMotion: Bool
    public let customDescriptor: BiomeDescriptor?

    public var isLightAppearance: Bool {
        themeTokens.isLight
    }

    public var themeTokens: SpeakThemeTokens {
        if let customDescriptor {
            return SpeakThemeTokens(from: customDescriptor)
        }
        return SpeakThemeTokens.boring(palette)
    }

    public var visualSpec: SpeakBiomeVisualSpec {
        SpeakBiomeVisualSpec.boring(palette)
    }

    public init(
        palette: SpeakBoringPaletteID = .slateDark,
        reduceMotion: Bool = false,
        customDescriptor: BiomeDescriptor? = nil
    ) {
        self.palette = palette
        self.reduceMotion = reduceMotion
        self.customDescriptor = customDescriptor
    }

    public func renderPrimitives(state: SpeakState, layout: SpeakSkinLayout, phaseMs: UInt64) -> [SpeakDrawPrimitive] {
        renderPrimitives(state: state, layout: layout, phaseMs: phaseMs, mode: .expanded)
    }

    public func renderPrimitives(
        state: SpeakState,
        layout: SpeakSkinLayout,
        phaseMs: UInt64,
        presentation: SpeakPillPresentation
    ) -> [SpeakDrawPrimitive] {
        renderPrimitives(state: state, layout: layout, phaseMs: phaseMs, mode: presentation.mode)
    }

    public func renderPrimitives(
        state: SpeakState,
        layout: SpeakSkinLayout,
        phaseMs: UInt64,
        morph: SpeakPillMorphSnapshot
    ) -> [SpeakDrawPrimitive] {
        let tokens = themeTokens
        let effectivePhaseMs = reduceMotion ? 0 : phaseMs
        let tSec = Double(effectivePhaseMs) / 1_000.0

        if morph.mode == .minimized {
            return renderMinimizedOrCollapsing(layout: layout, morph: morph)
        }
        if morph.mode == .hoverActions {
            return renderHoverActions(layout: layout, tokens: tokens, morph: morph)
        }
        if !morph.isSettled {
            return renderMorphingToExpanded(
                state: state,
                layout: layout,
                tokens: tokens,
                phaseMs: effectivePhaseMs,
                tSec: tSec,
                morph: morph
            )
        }
        return renderExpandedFull(
            state: state,
            layout: layout,
            tokens: tokens,
            effectivePhaseMs: effectivePhaseMs,
            tSec: tSec
        )
    }

    private func renderMinimizedOrCollapsing(
        layout: SpeakSkinLayout,
        morph: SpeakPillMorphSnapshot
    ) -> [SpeakDrawPrimitive] {
        let r = layout.morphPillRect(for: morph)
        let radius = min(morph.cornerRadius, r.height / 2.0)
        // Sleek Wispr Flow obsidian dark bar (#0B0D12) + crisp 1px rgba(255,255,255,0.24) outline. Zero text clutter.
        let obsidian = RGBA8Color(r: 0x0B, g: 0x0D, b: 0x12, a: 245)
        let outline = RGBA8Color(r: 255, g: 255, b: 255, a: 61)
        return [
            .fillRoundedRect(x: r.x, y: r.y, width: r.width, height: r.height, radius: radius, color: obsidian),
            .strokeRoundedRect(x: r.x + 0.5, y: r.y + 0.5, width: max(1.0, r.width - 1.0), height: max(1.0, r.height - 1.0), radius: max(0.5, radius - 0.5), lineWidth: 1.0, color: outline),
        ]
    }

    private func renderHoverActions(
        layout: SpeakSkinLayout,
        tokens: SpeakThemeTokens,
        morph: SpeakPillMorphSnapshot
    ) -> [SpeakDrawPrimitive] {
        let r = layout.morphPillRect(for: morph)
        let radius = min(morph.cornerRadius, r.height / 2.0)
        let surfaceAlpha: UInt8 = tokens.isLight ? 242 : 232
        let topHairline = tokens.isLight
            ? RGBA8Color(r: 255, g: 255, b: 255, a: 170)
            : RGBA8Color(r: 255, g: 255, b: 255, a: 36)

        var prims: [SpeakDrawPrimitive] = [
            .fillRoundedRect(
                x: r.x, y: r.y, width: r.width, height: r.height,
                radius: radius, color: tokens.panel.withAlpha(surfaceAlpha)
            ),
            .strokeRoundedRect(
                x: r.x + 0.5, y: r.y + 0.5,
                width: max(1.0, r.width - 1.0), height: max(1.0, r.height - 1.0),
                radius: max(0.5, radius - 0.5),
                lineWidth: 1.0,
                color: tokens.borderHi.withAlpha(tokens.isLight ? 210 : 185)
            ),
        ]
        if r.width > radius * 2.0 + 4.0 {
            prims.append(.strokeLine(
                x1: r.x + radius,
                y1: r.y + 1.0,
                x2: r.x + r.width - radius,
                y2: r.y + 1.0,
                lineWidth: 1.0,
                color: topHairline
            ))
        }

        guard morph.contentAlpha > 0.05 else { return prims }
        let buttons = layout.hoverActionButtons(inside: r)
        let entries: [(LayoutRect, String, RGBA8Color)] = [
            (buttons.dictate, "Dictate", tokens.accent),
            (buttons.meeting, "Meeting", tokens.accent2),
        ]
        var contentPrims: [SpeakDrawPrimitive] = []
        for (btn, title, dotColor) in entries {
            let isHot = (morph.hoveredActionID == btn.id)
            let btnRadius = min(12.0, btn.height / 2.0)
            let fill = isHot ? tokens.accent.withAlpha(235) : tokens.panel2.withAlpha(220)
            let border = isHot ? tokens.accent : tokens.border.withAlpha(200)
            let labelColor = isHot ? RGBA8Color(r: 0x0B, g: 0x0D, b: 0x12) : tokens.text
            let pipColor = isHot ? RGBA8Color(r: 0x0B, g: 0x0D, b: 0x12, a: 220) : dotColor

            contentPrims.append(.fillRoundedRect(
                x: btn.x, y: btn.y, width: btn.width, height: btn.height,
                radius: btnRadius, color: fill
            ))
            contentPrims.append(.strokeRoundedRect(
                x: btn.x + 0.5, y: btn.y + 0.5,
                width: max(1.0, btn.width - 1.0), height: max(1.0, btn.height - 1.0),
                radius: max(0.5, btnRadius - 0.5), lineWidth: 1.0, color: border
            ))
            if btn.width >= 56.0 {
                contentPrims.append(.fillRoundedRect(
                    x: btn.x + 10.0, y: btn.centerY - 2.5,
                    width: 5.0, height: 5.0, radius: 2.5, color: pipColor
                ))
            }
            contentPrims.append(.text(
                x: btn.x + 8.0,
                y: btn.y,
                width: max(12.0, btn.width - 10.0),
                height: btn.height,
                content: title,
                fontSize: 11.5,
                monospace: false,
                bold: true,
                alignment: .center,
                color: labelColor
            ))
        }
        prims.append(contentsOf: contentPrims.map { $0.scaledAlpha(morph.contentAlpha) })
        return prims
    }

    private func renderMorphingToExpanded(
        state: SpeakState,
        layout: SpeakSkinLayout,
        tokens: SpeakThemeTokens,
        phaseMs: UInt64,
        tSec: Double,
        morph: SpeakPillMorphSnapshot
    ) -> [SpeakDrawPrimitive] {
        let r = layout.morphPillRect(for: morph)
        let radius = min(morph.cornerRadius, r.height / 2.0)
        let surfaceAlpha: UInt8 = tokens.isLight ? 236 : 216
        var prims: [SpeakDrawPrimitive] = [
            .fillRoundedRect(
                x: r.x, y: r.y, width: r.width, height: r.height,
                radius: radius, color: tokens.panel.withAlpha(surfaceAlpha)
            ),
            .strokeRoundedRect(
                x: r.x, y: r.y, width: r.width, height: r.height,
                radius: radius, lineWidth: 1.0, color: tokens.borderHi.withAlpha(tokens.isLight ? 210 : 185)
            ),
        ]
        if r.width >= layout.pillContainer.width - 14.0 && r.height >= layout.pillContainer.height - 8.0 && morph.contentAlpha > 0.20 {
            let fullPrims = renderExpandedFull(
                state: state,
                layout: layout,
                tokens: tokens,
                effectivePhaseMs: phaseMs,
                tSec: tSec
            )
            // Skip the first 3 shell primitives so the morphing capsule owns the outer frame.
            prims.append(contentsOf: fullPrims.dropFirst(3).map { $0.scaledAlpha(morph.contentAlpha) })
        }
        return prims
    }

    private func renderExpandedFull(
        state: SpeakState,
        layout: SpeakSkinLayout,
        tokens: SpeakThemeTokens,
        effectivePhaseMs: UInt64,
        tSec: Double
    ) -> [SpeakDrawPrimitive] {
        let capsuleRadius = layout.pillContainer.height / 2.0
        let accent = accentColor(for: state, tokens: tokens)
        let bands = animatedBands(for: state, phaseMs: effectivePhaseMs, tSec: tSec)
        let wakeProgress = state.isListening
            ? SpeakBiomeVisualSpec.entryProgress(phaseMs: effectivePhaseMs, durationMs: 300, reduceMotion: reduceMotion)
            : nil
        let doneProgress: Double?
        if case .done = state {
            doneProgress = SpeakBiomeVisualSpec.entryProgress(phaseMs: effectivePhaseMs, durationMs: 350, reduceMotion: reduceMotion)
        } else {
            doneProgress = nil
        }

        let surfaceAlpha: UInt8 = tokens.isLight ? 236 : 216
        let topHairline = tokens.isLight
            ? RGBA8Color(r: 255, g: 255, b: 255, a: 170)
            : RGBA8Color(r: 255, g: 255, b: 255, a: 36)
        let borderColor: RGBA8Color
        if let wp = wakeProgress {
            let alpha = UInt8(min(255, 185 + Int((1.0 - wp) * 70)))
            borderColor = accent.withAlpha(alpha)
        } else if let dp = doneProgress {
            let alpha = UInt8(min(255, 185 + Int((1.0 - dp) * 70)))
            borderColor = tokens.ok.withAlpha(alpha)
        } else {
            borderColor = tokens.borderHi.withAlpha(tokens.isLight ? 210 : 185)
        }

        var prims: [SpeakDrawPrimitive] = [
            // Translucent macOS capsule matching vibrancyView corner radius (26px).
            .fillRoundedRect(
                x: layout.pillContainer.x,
                y: layout.pillContainer.y,
                width: layout.pillContainer.width,
                height: layout.pillContainer.height,
                radius: capsuleRadius,
                color: tokens.panel.withAlpha(surfaceAlpha)
            ),
            .strokeRoundedRect(
                x: layout.pillContainer.x,
                y: layout.pillContainer.y,
                width: layout.pillContainer.width,
                height: layout.pillContainer.height,
                radius: capsuleRadius,
                lineWidth: (wakeProgress != nil || doneProgress != nil) ? 1.5 : 1.0,
                color: borderColor
            ),
            // Crisp 1px top specular hairline highlight inside the capsule rim.
            .strokeLine(
                x1: layout.pillContainer.x + capsuleRadius,
                y1: layout.pillContainer.y + 1.0,
                x2: layout.pillContainer.x + layout.pillContainer.width - capsuleRadius,
                y2: layout.pillContainer.y + 1.0,
                lineWidth: 1.0,
                color: topHairline
            ),
        ]

        // State-reactive vector icon inside `status_badge` (24x24).
        appendStatusIcon(
            into: &prims,
            state: state,
            rect: layout.statusBadge,
            accent: accent,
            tokens: tokens,
            tSec: tSec,
            wakeProgress: wakeProgress,
            doneProgress: doneProgress
        )

        // Sleek centered 4px rounded waveform bars inside identical 8px `waveform_bar_*` rects.
        let barW = 4.0
        let shimmerCrest = (tSec * 6.5).truncatingRemainder(dividingBy: 8.0)
        for (idx, barRect) in layout.waveformBars.enumerated() {
            let bx = barRect.x + (barRect.width - barW) / 2.0
            let trackH = 8.0
            let trackY = barRect.y + (barRect.height - trackH) / 2.0
            prims.append(.fillRoundedRect(
                x: bx,
                y: trackY,
                width: barW,
                height: trackH,
                radius: 2.0,
                color: tokens.border.withAlpha(tokens.isLight ? 120 : 85)
            ))

            let level = Double(bands[idx])
            let barH = max(4.0, min(barRect.height, barRect.height * max(0.14, level)))
            let by = barRect.y + (barRect.height - barH) / 2.0
            let isHotPeak = level > 0.72 && state.isListening
            let isTranscribeCrest = (state.kindName == "transcribing") && !reduceMotion && abs(Double(idx) - shimmerCrest) < 1.1
            let isDoneFlash = (doneProgress != nil) && SpeakBiomeVisualSpec.doneRippleBoost(index: idx, phaseMs: effectivePhaseMs, reduceMotion: reduceMotion) > 0.14
            let barColor = (isHotPeak || isTranscribeCrest) ? tokens.accent2 : (isDoneFlash ? tokens.ok : accent)
            let barAlpha: UInt8 = state == .idle ? 170 : 255
            prims.append(.fillRoundedRect(
                x: bx,
                y: by,
                width: barW,
                height: barH,
                radius: 2.0,
                color: barColor.withAlpha(barAlpha)
            ))
        }

        let isActiveState: Bool
        switch state {
        case .listening, .transcribing, .done, .error: isActiveState = true
        case .idle: isActiveState = false
        }
        prims.append(.text(
            x: layout.primaryLabel.x,
            y: layout.primaryLabel.y,
            width: layout.primaryLabel.width,
            height: layout.primaryLabel.height,
            content: labelText(for: state),
            fontSize: 12.5,
            monospace: false,
            bold: isActiveState,
            alignment: .left,
            color: tokens.text
        ))

        // Circular subtle cancel button with optically dead-centered `×`.
        prims.append(.fillRoundedRect(
            x: layout.cancelButton.x,
            y: layout.cancelButton.y,
            width: layout.cancelButton.width,
            height: layout.cancelButton.height,
            radius: layout.cancelButton.width / 2.0,
            color: tokens.panel2.withAlpha(220)
        ))
        prims.append(.strokeRoundedRect(
            x: layout.cancelButton.x,
            y: layout.cancelButton.y,
            width: layout.cancelButton.width,
            height: layout.cancelButton.height,
            radius: layout.cancelButton.width / 2.0,
            lineWidth: 1.0,
            color: tokens.border.withAlpha(210)
        ))
        prims.append(.text(
            x: layout.cancelButton.x,
            y: layout.cancelButton.y,
            width: layout.cancelButton.width,
            height: layout.cancelButton.height,
            content: "×",
            fontSize: 15.0,
            monospace: false,
            bold: false,
            alignment: .center,
            color: tokens.text.withAlpha(220)
        ))

        return prims
    }

    private func appendStatusIcon(
        into prims: inout [SpeakDrawPrimitive],
        state: SpeakState,
        rect: LayoutRect,
        accent: RGBA8Color,
        tokens: SpeakThemeTokens,
        tSec: Double,
        wakeProgress: Double?,
        doneProgress: Double?
    ) {
        let cx = rect.centerX
        let cy = rect.centerY
        let half = rect.width / 2.0

        switch state {
        case .idle:
            let breath = 0.5 + 0.5 * sin(tSec * 2.2)
            let ringAlpha = UInt8(75 + Int(breath * 65))
            prims.append(.fillRoundedRect(
                x: rect.x, y: rect.y, width: rect.width, height: rect.height,
                radius: half, color: tokens.panel2.withAlpha(220)
            ))
            prims.append(.strokeRoundedRect(
                x: rect.x, y: rect.y, width: rect.width, height: rect.height,
                radius: half, lineWidth: 1.0, color: tokens.accent.withAlpha(ringAlpha)
            ))
            // Minimal centered microphone glyph.
            prims.append(.fillRoundedRect(
                x: cx - 2.5, y: cy - 6.0, width: 5.0, height: 8.0, radius: 2.5, color: tokens.text.withAlpha(225)
            ))
            prims.append(.strokeArc(
                cx: cx, cy: cy - 1.0, radius: 4.8,
                startAngle: 0.15, endAngle: Double.pi - 0.15,
                lineWidth: 1.4, color: tokens.text.withAlpha(210)
            ))
            prims.append(.strokeLine(
                x1: cx, y1: cy + 3.8, x2: cx, y2: cy + 6.4, lineWidth: 1.4, color: tokens.text.withAlpha(210)
            ))
            prims.append(.strokeLine(
                x1: cx - 3.0, y1: cy + 6.4, x2: cx + 3.0, y2: cy + 6.4, lineWidth: 1.4, color: tokens.text.withAlpha(210)
            ))

        case .listening:
            let pulse = 0.5 + 0.5 * sin(tSec * 5.2)
            let haloRadius = 8.0 + pulse * 3.5
            let haloAlpha = UInt8(60 + Int((1.0 - pulse) * 115))
            prims.append(.fillRoundedRect(
                x: rect.x, y: rect.y, width: rect.width, height: rect.height,
                radius: half, color: accent.withAlpha(42)
            ))
            if let wp = wakeProgress {
                let wakeR = 6.5 + wp * 6.5
                let wakeAlpha = UInt8(max(0, Int((1.0 - wp) * 220)))
                prims.append(.strokeRoundedRect(
                    x: cx - wakeR, y: cy - wakeR, width: wakeR * 2.0, height: wakeR * 2.0,
                    radius: wakeR, lineWidth: 1.8, color: tokens.accent2.withAlpha(wakeAlpha)
                ))
            }
            prims.append(.strokeRoundedRect(
                x: cx - haloRadius, y: cy - haloRadius, width: haloRadius * 2.0, height: haloRadius * 2.0,
                radius: haloRadius, lineWidth: 1.5, color: accent.withAlpha(haloAlpha)
            ))
            let coreR = 5.2 + pulse * 0.8
            prims.append(.fillRoundedRect(
                x: cx - coreR, y: cy - coreR, width: coreR * 2.0, height: coreR * 2.0,
                radius: coreR, color: accent
            ))
            prims.append(.fillRoundedRect(
                x: cx - 2.0, y: cy - 2.4, width: 2.0, height: 2.0,
                radius: 1.0, color: RGBA8Color(r: 255, g: 255, b: 255, a: 185)
            ))

        case .transcribing:
            let angle = tSec * 4.8
            prims.append(.fillRoundedRect(
                x: rect.x, y: rect.y, width: rect.width, height: rect.height,
                radius: half, color: accent.withAlpha(32)
            ))
            prims.append(.strokeRoundedRect(
                x: cx - 7.5, y: cy - 7.5, width: 15.0, height: 15.0,
                radius: 7.5, lineWidth: 1.8, color: accent.withAlpha(64)
            ))
            prims.append(.strokeArc(
                cx: cx, cy: cy, radius: 7.5,
                startAngle: angle, endAngle: angle + Double.pi * 1.25,
                lineWidth: 2.2, color: accent
            ))
            // Orbiting trailing dots for fluid progress feedback.
            for dotIdx in 0..<2 {
                let dotAngle = angle - Double(dotIdx + 1) * 0.55
                let dx = cx + cos(dotAngle) * 7.5
                let dy = cy + sin(dotAngle) * 7.5
                let dotAlpha: UInt8 = dotIdx == 0 ? 190 : 110
                prims.append(.fillRoundedRect(
                    x: dx - 1.4, y: dy - 1.4, width: 2.8, height: 2.8,
                    radius: 1.4, color: tokens.accent.withAlpha(dotAlpha)
                ))
            }

        case .done:
            let pulse = 0.5 + 0.5 * sin(tSec * 4.0)
            let glowAlpha = UInt8(65 + Int(pulse * 75))
            if let dp = doneProgress {
                let burstR = half + dp * 3.5
                let burstAlpha = UInt8(max(0, Int((1.0 - dp) * 210)))
                prims.append(.strokeRoundedRect(
                    x: cx - burstR, y: cy - burstR, width: burstR * 2.0, height: burstR * 2.0,
                    radius: burstR, lineWidth: 1.8, color: accent.withAlpha(burstAlpha)
                ))
            }
            prims.append(.strokeRoundedRect(
                x: rect.x, y: rect.y, width: rect.width, height: rect.height,
                radius: half, lineWidth: 1.5, color: accent.withAlpha(glowAlpha)
            ))
            prims.append(.fillRoundedRect(
                x: rect.x + 2.0, y: rect.y + 2.0, width: rect.width - 4.0, height: rect.height - 4.0,
                radius: half - 2.0, color: accent
            ))
            let checkCol = RGBA8Color(r: 255, g: 255, b: 255, a: 250)
            prims.append(.strokeLine(x1: cx - 4.2, y1: cy + 0.2, x2: cx - 1.2, y2: cy + 3.4, lineWidth: 2.0, color: checkCol))
            prims.append(.strokeLine(x1: cx - 1.2, y1: cy + 3.4, x2: cx + 4.5, y2: cy - 3.2, lineWidth: 2.0, color: checkCol))

        case .error:
            let pulse = 0.5 + 0.5 * sin(tSec * 5.0)
            let glowAlpha = UInt8(75 + Int(pulse * 95))
            prims.append(.strokeRoundedRect(
                x: rect.x, y: rect.y, width: rect.width, height: rect.height,
                radius: half, lineWidth: 1.5, color: accent.withAlpha(glowAlpha)
            ))
            prims.append(.fillRoundedRect(
                x: rect.x + 2.0, y: rect.y + 2.0, width: rect.width - 4.0, height: rect.height - 4.0,
                radius: half - 2.0, color: accent
            ))
            let fg = RGBA8Color(r: 255, g: 255, b: 255, a: 250)
            prims.append(.strokeLine(x1: cx, y1: cy - 4.5, x2: cx, y2: cy + 1.0, lineWidth: 2.0, color: fg))
            prims.append(.fillRoundedRect(x: cx - 1.1, y: cy + 3.0, width: 2.2, height: 2.2, radius: 1.1, color: fg))
        }
    }

    private func accentColor(for state: SpeakState, tokens: SpeakThemeTokens) -> RGBA8Color {
        switch state {
        case .idle: return tokens.idle
        case .listening: return tokens.accent
        case .transcribing: return tokens.accent2
        case .done: return tokens.ok
        case .error: return tokens.err
        }
    }

    private func animatedBands(for state: SpeakState, phaseMs: UInt64, tSec: Double) -> [Float] {
        switch state {
        case .listening(let rmsBands, _, _):
            let normalized = SpeakState.normalizedBands(rmsBands)
            return (0..<8).map { idx in
                max(normalized[idx], SpeakBiomeVisualSpec.listeningWarmupBand(index: idx, phaseMs: phaseMs, reduceMotion: reduceMotion))
            }
        case .transcribing:
            return (0..<8).map { idx in
                let wave = 0.5 + 0.5 * sin(tSec * 6.5 - Double(idx) * 0.65)
                return Float(0.22 + wave * 0.62)
            }
        case .done:
            let settle = 0.5 + 0.5 * sin(tSec * 4.2)
            return (0..<8).map { idx in
                let arch = 1.0 - abs(Double(idx) - 3.5) / 4.5
                let base = Float(0.24 + arch * (0.16 + settle * 0.14))
                let boost = SpeakBiomeVisualSpec.doneRippleBoost(index: idx, phaseMs: phaseMs, reduceMotion: reduceMotion)
                return min(1.0, base + boost)
            }
        case .idle:
            return (0..<8).map { idx in
                let breath = 0.5 + 0.5 * sin(tSec * 2.0 + Double(idx) * 0.45)
                return Float(0.14 + breath * 0.10)
            }
        case .error:
            let pulse = 0.5 + 0.5 * sin(tSec * 5.0)
            return [Float](repeating: Float(0.16 + pulse * 0.08), count: 8)
        }
    }

    private func labelText(for state: SpeakState) -> String {
        switch state {
        case .idle: return "Ready"
        case .listening(_, let elapsedMs, _): return String(format: "%.1fs", Double(elapsedMs) / 1000.0)
        case .transcribing: return "Transcribing"
        case .done(let chars, let inserted): return (!inserted && chars > 0) ? "Copied!" : "\(chars) chars"
        case .error(let code, _): return code.userFacingShortLabel
        }
    }
}

/// Fun Variant `#16` `pixel-biome` skin adapter themed by all canonical & custom pixel biomes.
/// Strictly presentation-only: zero coupling to ASR, XPC, audio capture, or vault modules.
public struct PixelBiomeSkin: SpeakSkin {
    public let id: SpeakSkinID = .pixelBiome
    public let displayMode: String = "fun"
    public let usesPixelAssets: Bool = true
    public let prefersVibrancy: Bool = false
    public let biome: SpeakBiomeID
    public let reduceMotion: Bool
    public let customDescriptor: BiomeDescriptor?

    public var themeTokens: SpeakThemeTokens {
        if let customDescriptor {
            return SpeakThemeTokens(from: customDescriptor)
        }
        return SpeakThemeTokens.fun(biome)
    }

    public var visualSpec: SpeakBiomeVisualSpec {
        SpeakBiomeVisualSpec.fun(biome)
    }

    public init(
        biome: SpeakBiomeID = .ancientTemple,
        reduceMotion: Bool = false,
        customDescriptor: BiomeDescriptor? = nil
    ) {
        self.biome = biome
        self.reduceMotion = reduceMotion
        self.customDescriptor = customDescriptor
    }

    public func renderPrimitives(state: SpeakState, layout: SpeakSkinLayout, phaseMs: UInt64) -> [SpeakDrawPrimitive] {
        renderPrimitives(state: state, layout: layout, phaseMs: phaseMs, mode: .expanded)
    }

    public func renderPrimitives(
        state: SpeakState,
        layout: SpeakSkinLayout,
        phaseMs: UInt64,
        presentation: SpeakPillPresentation
    ) -> [SpeakDrawPrimitive] {
        renderPrimitives(state: state, layout: layout, phaseMs: phaseMs, mode: presentation.mode)
    }

    public func renderPrimitives(
        state: SpeakState,
        layout: SpeakSkinLayout,
        phaseMs: UInt64,
        morph: SpeakPillMorphSnapshot
    ) -> [SpeakDrawPrimitive] {
        let tokens = themeTokens
        let spec = visualSpec
        let effectivePhaseMs = reduceMotion ? 0 : phaseMs
        let tSec = Double(effectivePhaseMs) / 1_000.0

        if morph.mode == .minimized {
            return renderMinimizedOrCollapsing(layout: layout, tokens: tokens, morph: morph)
        }
        if morph.mode == .hoverActions {
            return renderHoverActions(layout: layout, tokens: tokens, morph: morph)
        }
        if !morph.isSettled {
            return renderMorphingToExpanded(
                state: state,
                layout: layout,
                tokens: tokens,
                spec: spec,
                effectivePhaseMs: effectivePhaseMs,
                tSec: tSec,
                morph: morph
            )
        }
        return renderExpandedFull(
            state: state,
            layout: layout,
            tokens: tokens,
            spec: spec,
            effectivePhaseMs: effectivePhaseMs,
            tSec: tSec
        )
    }

    private func renderMinimizedOrCollapsing(
        layout: SpeakSkinLayout,
        tokens: SpeakThemeTokens,
        morph: SpeakPillMorphSnapshot
    ) -> [SpeakDrawPrimitive] {
        let r = layout.morphPillRect(for: morph)
        let radius = min(morph.cornerRadius, r.height / 2.0)
        // Sleek dark biome bar (`tokens.bg`) + crisp subtle 1px biome accent/border outline. Zero text clutter.
        return [
            .fillRoundedRect(x: r.x, y: r.y, width: r.width, height: r.height, radius: radius, color: tokens.bg.withAlpha(248)),
            .strokeRoundedRect(
                x: r.x + 0.5, y: r.y + 0.5,
                width: max(1.0, r.width - 1.0), height: max(1.0, r.height - 1.0),
                radius: max(0.5, radius - 0.5), lineWidth: 1.0, color: tokens.borderHi.withAlpha(140)
            ),
        ]
    }

    private func renderHoverActions(
        layout: SpeakSkinLayout,
        tokens: SpeakThemeTokens,
        morph: SpeakPillMorphSnapshot
    ) -> [SpeakDrawPrimitive] {
        let r = layout.morphPillRect(for: morph)
        let radius = min(morph.cornerRadius, r.height / 2.0)
        let bw = min(tokens.borderPx, 2.0)

        var prims: [SpeakDrawPrimitive] = [
            .fillRoundedRect(
                x: r.x + 2.0, y: r.y + 2.0, width: r.width, height: r.height,
                radius: radius, color: RGBA8Color(r: 0, g: 0, b: 0, a: 135)
            ),
            .fillRoundedRect(
                x: r.x, y: r.y, width: r.width, height: r.height,
                radius: radius, color: tokens.panel.withAlpha(252)
            ),
            .strokeRoundedRect(
                x: r.x + bw / 2.0, y: r.y + bw / 2.0,
                width: max(1.0, r.width - bw), height: max(1.0, r.height - bw),
                radius: max(0.5, radius - bw / 2.0), lineWidth: bw, color: tokens.border
            ),
        ]
        if r.width > bw * 2.0 + 4.0 {
            prims.append(.fillRect(
                x: r.x + bw, y: r.y + bw,
                width: r.width - bw * 2.0, height: 1.0,
                color: tokens.borderHi.withAlpha(195)
            ))
        }

        guard morph.contentAlpha > 0.05 else { return prims }
        let buttons = layout.hoverActionButtons(inside: r)
        let entries: [(LayoutRect, String, RGBA8Color)] = [
            (buttons.dictate, "Dictate", tokens.accent),
            (buttons.meeting, "Meeting", tokens.accent2),
        ]
        var contentPrims: [SpeakDrawPrimitive] = []
        for (btn, title, pipColor) in entries {
            let isHot = (morph.hoveredActionID == btn.id)
            let btnRadius = min(2.0, btn.height / 2.0)
            let fill = isHot ? tokens.accent.withAlpha(235) : tokens.panel2
            let border = isHot ? tokens.accent : tokens.borderHi.withAlpha(175)
            let labelColor = isHot ? tokens.bg : tokens.text
            let dotCol = isHot ? tokens.bg : pipColor

            contentPrims.append(.fillRoundedRect(
                x: btn.x, y: btn.y, width: btn.width, height: btn.height,
                radius: btnRadius, color: fill
            ))
            contentPrims.append(.strokeRoundedRect(
                x: btn.x + 0.5, y: btn.y + 0.5,
                width: max(1.0, btn.width - 1.0), height: max(1.0, btn.height - 1.0),
                radius: max(0.5, btnRadius - 0.5), lineWidth: 1.0, color: border
            ))
            if btn.width >= 56.0 {
                contentPrims.append(.fillRect(
                    x: btn.x + 8.0, y: btn.centerY - 2.0,
                    width: 4.0, height: 4.0, color: dotCol
                ))
            }
            contentPrims.append(.text(
                x: btn.x + 7.0,
                y: btn.y,
                width: max(12.0, btn.width - 9.0),
                height: btn.height,
                content: title,
                fontSize: 10.5,
                monospace: true,
                bold: true,
                alignment: .center,
                color: labelColor
            ))
        }
        prims.append(contentsOf: contentPrims.map { $0.scaledAlpha(morph.contentAlpha) })
        return prims
    }

    private func renderMorphingToExpanded(
        state: SpeakState,
        layout: SpeakSkinLayout,
        tokens: SpeakThemeTokens,
        spec: SpeakBiomeVisualSpec,
        effectivePhaseMs: UInt64,
        tSec: Double,
        morph: SpeakPillMorphSnapshot
    ) -> [SpeakDrawPrimitive] {
        let r = layout.morphPillRect(for: morph)
        let radius = min(morph.cornerRadius, r.height / 2.0)
        let bw = tokens.borderPx
        var prims: [SpeakDrawPrimitive] = [
            .fillRoundedRect(
                x: r.x + 3.0, y: r.y + 3.0, width: r.width, height: r.height,
                radius: radius, color: RGBA8Color(r: 0, g: 0, b: 0, a: 140)
            ),
            .fillRoundedRect(
                x: r.x, y: r.y, width: r.width, height: r.height,
                radius: radius, color: tokens.panel.withAlpha(252)
            ),
            .strokeRoundedRect(
                x: r.x + bw / 2.0, y: r.y + bw / 2.0,
                width: max(1.0, r.width - bw), height: max(1.0, r.height - bw),
                radius: radius, lineWidth: bw, color: tokens.border
            ),
        ]
        if r.width >= layout.pillContainer.width - 14.0 && r.height >= layout.pillContainer.height - 8.0 && morph.contentAlpha > 0.20 {
            let fullPrims = renderExpandedFull(
                state: state,
                layout: layout,
                tokens: tokens,
                spec: spec,
                effectivePhaseMs: effectivePhaseMs,
                tSec: tSec
            )
            // Skip the first 8 shell/bevel primitives so the morphing card owns the outer frame.
            prims.append(contentsOf: fullPrims.dropFirst(8).map { $0.scaledAlpha(morph.contentAlpha) })
        }
        return prims
    }

    private func renderExpandedFull(
        state: SpeakState,
        layout: SpeakSkinLayout,
        tokens: SpeakThemeTokens,
        spec: SpeakBiomeVisualSpec,
        effectivePhaseMs: UInt64,
        tSec: Double
    ) -> [SpeakDrawPrimitive] {
        let accent = accentColor(for: state, tokens: tokens)
        let bands = animatedBands(for: state, phaseMs: effectivePhaseMs, tSec: tSec)
        let wakeProgress = state.isListening
            ? SpeakBiomeVisualSpec.entryProgress(phaseMs: effectivePhaseMs, durationMs: 300, reduceMotion: reduceMotion)
            : nil
        let doneProgress: Double?
        if case .done = state {
            doneProgress = SpeakBiomeVisualSpec.entryProgress(phaseMs: effectivePhaseMs, durationMs: 350, reduceMotion: reduceMotion)
        } else {
            doneProgress = nil
        }

        let p = layout.pillContainer
        let bw = tokens.borderPx
        let outerBorder: RGBA8Color
        if let wp = wakeProgress {
            outerBorder = tokens.accent.withAlpha(UInt8(min(255, 190 + Int((1.0 - wp) * 65))))
        } else if let dp = doneProgress {
            outerBorder = tokens.ok.withAlpha(UInt8(min(255, 190 + Int((1.0 - dp) * 65))))
        } else {
            outerBorder = tokens.border
        }

        var prims: [SpeakDrawPrimitive] = [
            // Variant #16 hard 4px pixel drop shadow (matching palette.rs shadow_dx=4, shadow_dy=4, alpha=140).
            .fillRect(
                x: p.x + 4.0,
                y: p.y + 4.0,
                width: p.width,
                height: p.height,
                color: RGBA8Color(r: 0, g: 0, b: 0, a: 140)
            ),
            // Solid pixel card background.
            .fillRect(
                x: p.x,
                y: p.y,
                width: p.width,
                height: p.height,
                color: tokens.panel.withAlpha(252)
            ),
            // Subtle lower-deck pixel shading band for 16-bit panel depth.
            .fillRect(
                x: p.x + bw,
                y: p.y + p.height - 15.0,
                width: p.width - bw * 2.0,
                height: 15.0 - bw,
                color: tokens.bg.withAlpha(90)
            ),
            // Crisp outer pixel border.
            .strokeRect(
                x: p.x + bw / 2.0,
                y: p.y + bw / 2.0,
                width: p.width - bw,
                height: p.height - bw,
                lineWidth: bw,
                color: outerBorder
            ),
            // 1px top & left inner highlight bevel.
            .fillRect(x: p.x + bw, y: p.y + bw, width: p.width - bw * 2.0, height: 1.0, color: tokens.borderHi.withAlpha(210)),
            .fillRect(x: p.x + bw, y: p.y + bw, width: 1.0, height: p.height - bw * 2.0, color: tokens.borderHi.withAlpha(180)),
            // 1px bottom & right inner shadow bevel.
            .fillRect(x: p.x + bw, y: p.y + p.height - bw - 1.0, width: p.width - bw * 2.0, height: 1.0, color: tokens.bg.withAlpha(210)),
            .fillRect(x: p.x + p.width - bw - 1.0, y: p.y + bw, width: 1.0, height: p.height - bw * 2.0, color: tokens.bg.withAlpha(210)),
        ]

        // Biome-specific pixel corner accents + subtle twinkle.
        appendBiomeCornerOrnaments(into: &prims, pill: p, tokens: tokens, phaseMs: effectivePhaseMs)

        // Biome-specific getting-ready (`0..300ms`) or finishing (`0..350ms`) pixel motif overlay.
        if let wp = wakeProgress {
            appendGettingReadyMotif(into: &prims, motif: spec.gettingReady, pill: p, badge: layout.statusBadge, tokens: tokens, progress: wp)
        } else if let dp = doneProgress {
            appendFinishingMotif(into: &prims, motif: spec.finishing, pill: p, badge: layout.statusBadge, tokens: tokens, progress: dp)
        }

        // Expressive 24x24 pixel mini-buddy inside identical `status_badge` rect.
        appendPixelBuddy(into: &prims, state: state, rect: layout.statusBadge, accent: accent, tokens: tokens, phaseMs: effectivePhaseMs)

        // Stepped 4px-wide pixel equalizer bars with 3px bricks + 1px dark gap + biome-tuned peak caps.
        let barW = 4.0
        let brickPitch = 4.0
        let brickH = 3.0
        let maxBricks = max(1, Int((layout.waveformBars.first?.height ?? 32.0) / brickPitch))
        let shimmerCrest = (tSec * 7.0).truncatingRemainder(dividingBy: 8.0)
        for (idx, barRect) in layout.waveformBars.enumerated() {
            let bx = barRect.x + (barRect.width - barW) / 2.0
            let wellHeight = Double(maxBricks) * brickPitch - 1.0
            let wellTop = barRect.y + ((barRect.height - wellHeight) / 2.0).rounded()

            prims.append(.fillRect(
                x: bx - 1.0,
                y: wellTop - 1.0,
                width: barW + 2.0,
                height: wellHeight + 2.0,
                color: tokens.bg.withAlpha(145)
            ))

            let level = Double(bands[idx])
            let activeBricks = max(1, min(maxBricks, Int((level * Double(maxBricks)).rounded())))
            let isTranscribeCrest = (state.kindName == "transcribing") && !reduceMotion && abs(Double(idx) - shimmerCrest) < 1.1
            for step in 0..<maxBricks {
                let by = wellTop + Double(maxBricks - 1 - step) * brickPitch
                if step < activeBricks {
                    let isPeakCap = (step == activeBricks - 1) && (activeBricks >= 3) && (state != .idle)
                    let brickColor: RGBA8Color
                    if isPeakCap {
                        brickColor = (state.kindName == "transcribing" || isTranscribeCrest)
                            ? tokens.accent
                            : speakingPeakColor(motif: spec.speaking, index: idx, tokens: tokens)
                    } else if isTranscribeCrest {
                        brickColor = tokens.text.withAlpha(220)
                    } else if state == .idle {
                        brickColor = tokens.borderHi.withAlpha(190)
                    } else {
                        brickColor = accent
                    }
                    prims.append(.fillRect(x: bx, y: by, width: barW, height: brickH, color: brickColor))
                } else {
                    prims.append(.fillRect(x: bx, y: by, width: barW, height: brickH, color: tokens.panel2.withAlpha(95)))
                }
            }
        }

        // Crisp `0xProto-Bold` primary label + compact muted biome/hint sub-label.
        prims.append(.text(
            x: layout.primaryLabel.x,
            y: layout.primaryLabel.y - 4.0,
            width: layout.primaryLabel.width,
            height: 14.0,
            content: labelText(for: state),
            fontSize: 11.0,
            monospace: true,
            bold: true,
            alignment: .left,
            color: tokens.text
        ))
        prims.append(.text(
            x: layout.primaryLabel.x,
            y: layout.primaryLabel.y + 11.0,
            width: layout.primaryLabel.width,
            height: 10.0,
            content: subLabelText(for: state),
            fontSize: 7.5,
            monospace: true,
            bold: false,
            alignment: .left,
            color: tokens.muted
        ))

        // Beveled pixel `X` cancel button optically dead-centered.
        let cb = layout.cancelButton
        prims.append(.fillRect(x: cb.x, y: cb.y, width: cb.width, height: cb.height, color: tokens.panel2))
        prims.append(.fillRect(x: cb.x + 1.0, y: cb.y + 1.0, width: cb.width - 2.0, height: 1.0, color: tokens.borderHi.withAlpha(200)))
        prims.append(.fillRect(x: cb.x + 1.0, y: cb.y + 1.0, width: 1.0, height: cb.height - 2.0, color: tokens.borderHi.withAlpha(170)))
        prims.append(.fillRect(x: cb.x + 1.0, y: cb.y + cb.height - 2.0, width: cb.width - 2.0, height: 1.0, color: tokens.bg.withAlpha(220)))
        prims.append(.fillRect(x: cb.x + cb.width - 2.0, y: cb.y + 1.0, width: 1.0, height: cb.height - 2.0, color: tokens.bg.withAlpha(220)))
        prims.append(.strokeRect(x: cb.x + 0.5, y: cb.y + 0.5, width: cb.width - 1.0, height: cb.height - 1.0, lineWidth: 1.0, color: tokens.border))
        prims.append(.text(
            x: cb.x,
            y: cb.y,
            width: cb.width,
            height: cb.height,
            content: "X",
            fontSize: 12.0,
            monospace: true,
            bold: true,
            alignment: .center,
            color: tokens.text
        ))

        return prims
    }

    private func appendGettingReadyMotif(
        into prims: inout [SpeakDrawPrimitive],
        motif: SpeakGettingReadyMotif,
        pill p: LayoutRect,
        badge: LayoutRect,
        tokens: SpeakThemeTokens,
        progress: Double
    ) {
        let fadeAlpha = UInt8(max(0, Int((1.0 - progress) * 225)))
        let expand = 2.0 + progress * 6.0
        prims.append(.strokeRect(
            x: badge.x - expand, y: badge.y - expand,
            width: badge.width + expand * 2.0, height: badge.height + expand * 2.0,
            lineWidth: 1.5, color: tokens.accent2.withAlpha(fadeAlpha)
        ))
        switch motif {
        case .scanlineSurge:
            let sx = p.x + 8.0 + progress * (p.width - 24.0)
            prims.append(.fillRect(x: sx, y: p.y + 4.0, width: 8.0, height: p.height - 8.0, color: tokens.accent2.withAlpha(fadeAlpha / 2)))
        case .orbitalLock:
            prims.append(.strokeRect(x: p.x + 3.0, y: p.y + 3.0, width: p.width - 6.0, height: p.height - 6.0, lineWidth: 1.0, color: tokens.accent2.withAlpha(fadeAlpha)))
        case .sonarRipple:
            let ring2 = expand + 3.0
            prims.append(.strokeRect(x: badge.x - ring2, y: badge.y - ring2, width: badge.width + ring2 * 2.0, height: badge.height + ring2 * 2.0, lineWidth: 1.0, color: tokens.accent.withAlpha(fadeAlpha)))
        case .emberIgnition, .petalBurst, .fireflyRise, .fireworkBurst, .spiritFlare, .hollyChime, .filamentGlow, .cleanHalo:
            let dy = progress * 5.0
            for i in 0..<3 {
                let px = badge.centerX - 8.0 + Double(i) * 8.0
                prims.append(.fillRect(x: px, y: badge.y - dy + Double(i % 2) * 2.0, width: 2.0, height: 2.0, color: tokens.accent.withAlpha(fadeAlpha)))
            }
        }
    }

    private func appendFinishingMotif(
        into prims: inout [SpeakDrawPrimitive],
        motif: SpeakFinishingMotif,
        pill p: LayoutRect,
        badge: LayoutRect,
        tokens: SpeakThemeTokens,
        progress: Double
    ) {
        let fadeAlpha = UInt8(max(0, Int((1.0 - progress) * 220)))
        let spread = 1.5 + progress * 5.0
        prims.append(.strokeRect(
            x: badge.x - spread, y: badge.y - spread,
            width: badge.width + spread * 2.0, height: badge.height + spread * 2.0,
            lineWidth: 1.5, color: tokens.ok.withAlpha(fadeAlpha)
        ))
        let sweepX = p.x + 6.0 + progress * (p.width - 20.0)
        switch motif {
        case .warpFlash, .comboClear, .spectralSweep:
            prims.append(.fillRect(x: sweepX, y: p.y + 3.0, width: 10.0, height: p.height - 6.0, color: tokens.ok.withAlpha(fadeAlpha / 2)))
        case .templeSeal, .giftSparkle, .vinylChime, .bubbleCascade, .petalDrift, .sporeBloom, .finaleStarburst, .crispCheck:
            for i in 0..<4 {
                let sx = p.x + 36.0 + Double(i) * 62.0 + progress * 8.0
                let sy = p.y + (i % 2 == 0 ? 5.0 : p.height - 9.0)
                prims.append(.fillRect(x: sx, y: sy, width: 3.0, height: 3.0, color: (i % 2 == 0 ? tokens.ok : tokens.accent2).withAlpha(fadeAlpha)))
            }
        }
    }

    private func speakingPeakColor(motif: SpeakSpeakingMotif, index: Int, tokens: SpeakThemeTokens) -> RGBA8Color {
        switch motif {
        case .neonEqualizer, .sparkColumns, .sleighBells:
            return (index % 2 == 0) ? tokens.accent2 : tokens.text
        case .templeTorches, .warmVuMeter, .lanternBars:
            return tokens.warn
        case .starTelemetry, .depthBars, .blossomWaves, .canopyPulse, .studioSmooth:
            return tokens.accent2
        }
    }

    private func appendBiomeCornerOrnaments(
        into prims: inout [SpeakDrawPrimitive],
        pill p: LayoutRect,
        tokens: SpeakThemeTokens,
        phaseMs: UInt64
    ) {
        let twinkleOn = !reduceMotion && ((phaseMs / 450) % 2 == 1)
        let primaryStud = twinkleOn ? tokens.accent2 : tokens.accent
        let secondaryStud = twinkleOn ? tokens.accent : tokens.accent2

        // 4 corner 4x4 pixel brackets in borderHi + 2x2 biome accent studs.
        let corners: [(Double, Double, Double)] = [
            (p.x, p.y, 1.0),
            (p.x + p.width - 4.0, p.y, -1.0),
            (p.x, p.y + p.height - 4.0, 1.0),
            (p.x + p.width - 4.0, p.y + p.height - 4.0, -1.0),
        ]
        for (idx, (cx, cy, dx)) in corners.enumerated() {
            let studCol = (idx % 2 == 0) ? primaryStud : secondaryStud
            prims.append(.fillRect(x: cx, y: cy, width: 4.0, height: 4.0, color: tokens.borderHi))
            prims.append(.fillRect(x: cx + 1.0, y: cy + 1.0, width: 2.0, height: 2.0, color: studCol))
            // Biome signature pixel accent pip stepping inward from each corner.
            let pipX = dx > 0 ? (cx + 5.0) : (cx - 3.0)
            prims.append(.fillRect(x: pipX, y: cy + 1.0, width: 2.0, height: 2.0, color: studCol.withAlpha(210)))
        }
    }

    private func appendPixelBuddy(
        into prims: inout [SpeakDrawPrimitive],
        state: SpeakState,
        rect: LayoutRect,
        accent: RGBA8Color,
        tokens: SpeakThemeTokens,
        phaseMs: UInt64
    ) {
        let tSec = Double(phaseMs) / 1_000.0
        let pulsePhase = 0.5 + 0.5 * sin(tSec * 5.5)

        // Pulsing outer pixel ring around `status_badge` during active states.
        switch state {
        case .listening:
            let ringAlpha = UInt8(120 + Int(pulsePhase * 135))
            prims.append(.strokeRect(
                x: rect.x - 1.5, y: rect.y - 1.5, width: rect.width + 3.0, height: rect.height + 3.0,
                lineWidth: 2.0, color: accent.withAlpha(ringAlpha)
            ))
        case .done, .error:
            let ringAlpha = UInt8(110 + Int(pulsePhase * 120))
            prims.append(.strokeRect(
                x: rect.x - 1.0, y: rect.y - 1.0, width: rect.width + 2.0, height: rect.height + 2.0,
                lineWidth: 1.5, color: accent.withAlpha(ringAlpha)
            ))
        case .transcribing:
            let ringAlpha = UInt8(90 + Int(pulsePhase * 125))
            prims.append(.strokeRect(
                x: rect.x - 1.0, y: rect.y - 1.0, width: rect.width + 2.0, height: rect.height + 2.0,
                lineWidth: 1.5, color: tokens.accent2.withAlpha(ringAlpha)
            ))
        case .idle:
            break
        }

        // Recessed tile backing.
        prims.append(.fillRect(x: rect.x, y: rect.y, width: rect.width, height: rect.height, color: tokens.panel2))
        prims.append(.strokeRect(x: rect.x + 0.5, y: rect.y + 0.5, width: rect.width - 1.0, height: rect.height - 1.0, lineWidth: 1.0, color: tokens.border))

        // 1px vertical pixel bob during idle / listening when motion is enabled.
        let bobY: Double
        if reduceMotion {
            bobY = 0.0
        } else {
            switch state {
            case .idle: bobY = ((phaseMs / 650) % 2 == 1) ? -1.0 : 0.0
            case .listening: bobY = ((phaseMs / 240) % 2 == 1) ? -1.0 : 0.0
            case .transcribing, .done, .error: bobY = 0.0
            }
        }

        let ox = rect.x + 4.0
        let oy = rect.y + 5.0 + bobY
        let bodyColor = (state == .idle) ? tokens.accent : accent

        // Pixel mini-buddy ears (left & right 3x3 nubs).
        prims.append(.fillRect(x: ox + 1.0, y: oy - 2.0, width: 3.0, height: 3.0, color: bodyColor))
        prims.append(.fillRect(x: ox + 12.0, y: oy - 2.0, width: 3.0, height: 3.0, color: bodyColor))
        // Pixel mini-buddy head/body (16x12) + subtle top crown glint.
        prims.append(.fillRect(x: ox, y: oy + 1.0, width: 16.0, height: 11.0, color: bodyColor))
        prims.append(.fillRect(x: ox + 2.0, y: oy + 1.0, width: 12.0, height: 2.0, color: tokens.text.withAlpha(70)))
        // Cute cheek blushes.
        prims.append(.fillRect(x: ox + 1.0, y: oy + 8.0, width: 2.0, height: 2.0, color: tokens.accent2.withAlpha(200)))
        prims.append(.fillRect(x: ox + 13.0, y: oy + 8.0, width: 2.0, height: 2.0, color: tokens.accent2.withAlpha(200)))

        // State-reactive pixel face!
        let eyeCol = tokens.bg
        switch state {
        case .idle:
            let blinking = !reduceMotion && (phaseMs % 3_200 >= 3_040)
            if blinking {
                prims.append(.fillRect(x: ox + 3.0, y: oy + 6.0, width: 3.0, height: 1.0, color: eyeCol))
                prims.append(.fillRect(x: ox + 10.0, y: oy + 6.0, width: 3.0, height: 1.0, color: eyeCol))
            } else {
                prims.append(.fillRect(x: ox + 4.0, y: oy + 4.0, width: 2.0, height: 3.0, color: eyeCol))
                prims.append(.fillRect(x: ox + 10.0, y: oy + 4.0, width: 2.0, height: 3.0, color: eyeCol))
            }
            // Tiny serene pixel mouth.
            prims.append(.fillRect(x: ox + 7.0, y: oy + 8.0, width: 2.0, height: 1.0, color: eyeCol))

        case .listening(let rmsBands, _, _):
            // Alert wide eyes + waveform-gated, phase-animated speaking mouth.
            prims.append(.fillRect(x: ox + 3.0, y: oy + 4.0, width: 2.0, height: 3.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 11.0, y: oy + 4.0, width: 2.0, height: 3.0, color: eyeCol))
            switch Self.listeningMouthShape(rmsBands: rmsBands, phaseMs: phaseMs, reduceMotion: reduceMotion) {
            case .closed:
                prims.append(.fillRect(x: ox + 7.0, y: oy + 8.0, width: 2.0, height: 1.0, color: eyeCol))
            case .medium:
                prims.append(.fillRect(x: ox + 7.0, y: oy + 8.0, width: 2.0, height: 2.0, color: eyeCol))
            case .wide:
                prims.append(.fillRect(x: ox + 6.0, y: oy + 8.0, width: 4.0, height: 3.0, color: eyeCol))
            }

        case .transcribing:
            // Animated thinking dots cycling left-to-right.
            let activeDot = reduceMotion ? 1 : Int((phaseMs / 180) % 3)
            for dotIdx in 0..<3 {
                let dy = (dotIdx == activeDot) ? (oy + 5.0) : (oy + 6.0)
                let col = (dotIdx == activeDot) ? tokens.text : eyeCol
                prims.append(.fillRect(x: ox + 3.0 + Double(dotIdx) * 4.0, y: dy, width: 2.0, height: 2.0, color: col))
            }

        case .done:
            // Happy `^ ^` pixel eyes + smile!
            prims.append(.fillRect(x: ox + 3.0, y: oy + 5.0, width: 1.0, height: 2.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 4.0, y: oy + 4.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 5.0, y: oy + 5.0, width: 1.0, height: 2.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 10.0, y: oy + 5.0, width: 1.0, height: 2.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 11.0, y: oy + 4.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 12.0, y: oy + 5.0, width: 1.0, height: 2.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 6.0, y: oy + 8.0, width: 4.0, height: 1.0, color: eyeCol))

        case .error:
            // `x x` pixel eyes + flat frown.
            prims.append(.fillRect(x: ox + 3.0, y: oy + 4.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 5.0, y: oy + 4.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 4.0, y: oy + 5.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 3.0, y: oy + 6.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 5.0, y: oy + 6.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 10.0, y: oy + 4.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 12.0, y: oy + 4.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 11.0, y: oy + 5.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 10.0, y: oy + 6.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 12.0, y: oy + 6.0, width: 1.0, height: 1.0, color: eyeCol))
            prims.append(.fillRect(x: ox + 6.0, y: oy + 9.0, width: 4.0, height: 1.0, color: eyeCol))
        }
    }

    public enum MascotMouthShape: Equatable, Sendable {
        case closed
        case medium
        case wide
    }

    public static func listeningMouthShape(
        rmsBands: [Float],
        phaseMs: UInt64 = 160,
        reduceMotion: Bool
    ) -> MascotMouthShape {
        let energy = SpeakState.normalizedBands(rmsBands).max() ?? 0.0
        if energy < 0.12 {
            return .closed
        }
        if reduceMotion {
            return .medium
        }
        guard (phaseMs / 160) % 2 == 1 else {
            return .closed
        }
        return energy >= 0.42 ? .wide : .medium
    }

    private func accentColor(for state: SpeakState, tokens: SpeakThemeTokens) -> RGBA8Color {
        switch state {
        case .idle: return tokens.accent
        case .listening: return tokens.accent
        case .transcribing: return tokens.accent2
        case .done: return tokens.ok
        case .error: return tokens.err
        }
    }

    private func animatedBands(for state: SpeakState, phaseMs: UInt64, tSec: Double) -> [Float] {
        switch state {
        case .listening(let rmsBands, _, _):
            let normalized = SpeakState.normalizedBands(rmsBands)
            return (0..<8).map { idx in
                max(normalized[idx], SpeakBiomeVisualSpec.listeningWarmupBand(index: idx, phaseMs: phaseMs, reduceMotion: reduceMotion))
            }
        case .transcribing:
            return (0..<8).map { idx in
                let wave = 0.5 + 0.5 * sin(tSec * 7.0 - Double(idx) * 0.72)
                return Float(0.25 + wave * 0.65)
            }
        case .done:
            let pulse = 0.5 + 0.5 * sin(tSec * 4.5)
            return (0..<8).map { idx in
                let arch = 1.0 - abs(Double(idx) - 3.5) / 4.2
                let base = Float(0.25 + arch * (0.20 + pulse * 0.18))
                let boost = SpeakBiomeVisualSpec.doneRippleBoost(index: idx, phaseMs: phaseMs, reduceMotion: reduceMotion)
                return min(1.0, base + boost)
            }
        case .idle:
            return (0..<8).map { idx in
                let breath = 0.5 + 0.5 * sin(tSec * 2.2 + Double(idx) * 0.55)
                return Float(0.14 + breath * 0.14)
            }
        case .error:
            let pulse = 0.5 + 0.5 * sin(tSec * 5.0)
            return [Float](repeating: Float(0.16 + pulse * 0.12), count: 8)
        }
    }

    private func labelText(for state: SpeakState) -> String {
        switch state {
        case .idle: return "OWO"
        case .listening(_, let elapsedMs, _): return String(format: "REC %.1fs", Double(elapsedMs) / 1000.0)
        case .transcribing: return "ANE..."
        case .done(let chars, let inserted): return (!inserted && chars > 0) ? "COPIED!" : "OK \(chars)c"
        case .error(let code, _): return code.userFacingFunLabel
        }
    }

    private func subLabelText(for state: SpeakState) -> String {
        switch state {
        case .idle: return "\(biome.shortTag) · ⌘⇧D"
        case .listening: return "ESC CANCEL"
        case .transcribing: return "LOCAL ANE"
        case .done: return biome.shortTag
        case .error(let code, _):
            return code == .permissionDenied ? "OPEN SETTINGS" : "CHECK AUDIO"
        }
    }
}

/// Atomic snapshot of active overlay appearance tokens read under `SpeakSkinRegistry`'s lock.
public struct SpeakOverlayAppearanceSnapshot: Sendable, Equatable {
    public let skinID: SpeakSkinID
    public let displayBiome: String
    public let palette: String
    public let reduceMotion: Bool
    public let isNativeMinimalOnlyEnforced: Bool
}

/// Resolves and switches active `SpeakSkin` instances, unified `display.biome` packs, and `reduceMotion`
/// subject to `NATIVE_MINIMAL_ONLY`.
public final class SpeakSkinRegistry: @unchecked Sendable {
    private let lock = NSLock()
    public let skinGuard: SpeakSkinGuard
    private var configNativeMinimalOnly: Bool = false
    private var activeSkinID: SpeakSkinID
    private var activeBiome: SpeakBiomeID
    private var activePalette: SpeakBoringPaletteID
    private var activePaletteSlug: String
    private var activeCustomMinimalDescriptor: BiomeDescriptor?
    private var activeCustomPixelDescriptor: BiomeDescriptor?
    private var reduceMotion: Bool

    public init(
        initialSkin: String? = nil,
        initialBiome: String? = nil,
        initialPalette: String? = nil,
        reduceMotion: Bool = false,
        skinGuard: SpeakSkinGuard = SpeakSkinGuard()
    ) {
        self.skinGuard = skinGuard
        let normalizedBiome = initialBiome?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let normalizedSkin = initialSkin?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let biomeCandidate = normalizedBiome ?? normalizedSkin
        let catalog = BiomeCatalog.load()
        let loadedDesc = biomeCandidate.flatMap { catalog.descriptor(for: $0) }
        let customDesc = loadedDesc.flatMap { BiomeCatalog.canonicalIDSet.contains($0.id) ? nil : $0 }
        self.activeCustomMinimalDescriptor = (customDesc?.isMinimal == true) ? customDesc : nil
        self.activeCustomPixelDescriptor = (customDesc?.isPixel == true) ? customDesc : nil
        self.activeBiome = SpeakBiomeID.resolve(biomeCandidate)
        let resolvedPalette = biomeCandidate.flatMap(SpeakBoringPaletteID.init(rawValue:))
            ?? SpeakBoringPaletteID.resolve(initialPalette)
        self.activePalette = resolvedPalette
        let trimmedInitialPalette = initialPalette?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if let customMin = self.activeCustomMinimalDescriptor {
            self.activePaletteSlug = customMin.colorScheme ?? customMin.id
        } else if trimmedInitialPalette == BiomeCatalog.customColorSchemeID {
            self.activePaletteSlug = BiomeCatalog.customColorSchemeID
        } else if let trimmedInitialPalette, catalog.colorScheme(for: trimmedInitialPalette) != nil {
            self.activePaletteSlug = trimmedInitialPalette
        } else {
            self.activePaletteSlug = resolvedPalette.rawValue
        }
        self.activeSkinID = skinGuard.resolveSkinID(initialSkin ?? normalizedBiome)
        self.reduceMotion = reduceMotion
    }

    public var isNativeMinimalOnlyEnforced: Bool {
        lock.withLock { SpeakDisplayPolicy.isEnforced(runtimeNativeMinimalOnly: skinGuard.runtimeNativeMinimalOnly || configNativeMinimalOnly) }
    }

    /// Live closure capturing compile-time, env, CLI, and runtime `speak.native_minimal_only` enforcement.
    public func makeNativeMinimalOnlyProvider() -> @Sendable () -> Bool {
        { [weak self] in
            self?.isNativeMinimalOnlyEnforced ?? SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly
        }
    }

    /// Effective unified `BiomePack` slug (automatically clamped to `currentPalette` under `NATIVE_MINIMAL_ONLY`).
    public var currentDisplayBiome: String {
        overlayAppearanceSnapshot().displayBiome
    }

    public var currentBiome: SpeakBiomeID {
        lock.withLock { activeBiome }
    }

    public var currentPalette: SpeakBoringPaletteID {
        lock.withLock { activePalette }
    }

    public var isReduceMotionEnabled: Bool {
        lock.withLock { reduceMotion }
    }

    public func overlayAppearanceSnapshot(catalog explicitCatalog: BiomeCatalog? = nil) -> SpeakOverlayAppearanceSnapshot {
        let raw = lock.withLock { () -> (String, String, String, Bool, Bool, [BiomeDescriptor]) in
            let enforced = effectiveGuardLocked().isEnforced
            let rawBiome: String
            if activeSkinID == .pixelBiome {
                rawBiome = activeCustomPixelDescriptor?.id ?? activeBiome.rawValue
            } else if let customMin = activeCustomMinimalDescriptor {
                rawBiome = customMin.id
            } else {
                rawBiome = activePaletteSlug == BiomeCatalog.customColorSchemeID
                    ? BiomeCatalog.defaultBiomeID
                    : activePaletteSlug
            }
            var customs: [BiomeDescriptor] = []
            if let minD = activeCustomMinimalDescriptor, !BiomeCatalog.canonicalIDSet.contains(minD.id) {
                customs.append(minD)
            }
            if let pixD = activeCustomPixelDescriptor, !BiomeCatalog.canonicalIDSet.contains(pixD.id) {
                customs.append(pixD)
            }
            return (activeSkinID.rawValue, rawBiome, activePaletteSlug, reduceMotion, enforced, customs)
        }
        let lookupCatalog: BiomeCatalog?
        if let explicitCatalog {
            lookupCatalog = explicitCatalog
        } else if !raw.5.isEmpty {
            lookupCatalog = BiomeCatalog(customDescriptors: raw.5)
        } else {
            lookupCatalog = nil
        }
        let resolved = SpeakDisplayPolicy.normalizeAndClampAppearance(
            skin: raw.0,
            biome: raw.1,
            palette: raw.2,
            nativeMinimalOnly: raw.4,
            catalog: lookupCatalog
        )
        return SpeakOverlayAppearanceSnapshot(
            skinID: SpeakSkinID(rawValue: resolved.skin) ?? .nativeMinimal,
            displayBiome: resolved.biome,
            palette: resolved.palette,
            reduceMotion: raw.3,
            isNativeMinimalOnlyEnforced: resolved.isNativeMinimalOnlyEnforced
        )
    }

    public var currentSkin: any SpeakSkin {
        let snap = lock.withLock { () -> (SpeakSkinID, SpeakBiomeID, SpeakBoringPaletteID, BiomeDescriptor?, Bool, SpeakSkinGuard) in
            let g = effectiveGuardLocked()
            let effectiveID: SpeakSkinID = g.isEnforced ? .nativeMinimal : activeSkinID
            let custom = (effectiveID == .pixelBiome) ? activeCustomPixelDescriptor : activeCustomMinimalDescriptor
            return (effectiveID, activeBiome, activePalette, custom, reduceMotion, g)
        }
        return Self.makeSkin(
            for: snap.0,
            biome: snap.1,
            palette: snap.2,
            customDescriptor: snap.3,
            reduceMotion: snap.4,
            skinGuard: snap.5
        )
    }

    @discardableResult
    public func setConfigNativeMinimalOnly(_ enforced: Bool) -> any SpeakSkin {
        let snap = lock.withLock { () -> (SpeakSkinID, SpeakBiomeID, SpeakBoringPaletteID, BiomeDescriptor?, Bool, SpeakSkinGuard) in
            // Preserve `activeSkinID` so toggling `speak.native_minimal_only` true -> false restores the underlying skin cleanly.
            configNativeMinimalOnly = enforced
            let g = effectiveGuardLocked()
            let effectiveID: SpeakSkinID = g.isEnforced ? .nativeMinimal : activeSkinID
            let custom = (effectiveID == .pixelBiome) ? activeCustomPixelDescriptor : activeCustomMinimalDescriptor
            return (effectiveID, activeBiome, activePalette, custom, reduceMotion, g)
        }
        return Self.makeSkin(
            for: snap.0,
            biome: snap.1,
            palette: snap.2,
            customDescriptor: snap.3,
            reduceMotion: snap.4,
            skinGuard: snap.5
        )
    }

    @discardableResult
    public func selectSkin(_ requested: String) -> any SpeakSkin {
        let catalog = BiomeCatalog.load()
        let snap = lock.withLock { () -> (SpeakSkinID, SpeakBiomeID, SpeakBoringPaletteID, BiomeDescriptor?, Bool, SpeakSkinGuard) in
            let g = effectiveGuardLocked()
            let lower = requested.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            if let minimalPack = SpeakBoringPaletteID(rawValue: lower) {
                activePalette = minimalPack
                activePaletteSlug = minimalPack.rawValue
                activeCustomMinimalDescriptor = nil
                activeCustomPixelDescriptor = nil
                activeSkinID = .nativeMinimal
            } else if let pixelPack = SpeakBiomeID(rawValue: lower) {
                if !g.isEnforced {
                    activeBiome = pixelPack
                }
                activeCustomPixelDescriptor = nil
                activeSkinID = g.resolveSkinID(SpeakSkinID.pixelBiome.rawValue)
            } else if let custom = catalog.descriptor(for: lower), !BiomeCatalog.canonicalIDSet.contains(custom.id) {
                if custom.isMinimal {
                    activeCustomMinimalDescriptor = custom
                    activeCustomPixelDescriptor = nil
                    activePaletteSlug = custom.colorScheme ?? custom.id
                    activeSkinID = .nativeMinimal
                } else {
                    activeCustomPixelDescriptor = custom
                    activeSkinID = g.resolveSkinID(SpeakSkinID.pixelBiome.rawValue)
                }
            } else {
                activeCustomPixelDescriptor = nil
                activeSkinID = g.resolveSkinID(requested)
            }
            let effectiveID: SpeakSkinID = g.isEnforced ? .nativeMinimal : activeSkinID
            let custom = (effectiveID == .pixelBiome) ? activeCustomPixelDescriptor : activeCustomMinimalDescriptor
            return (effectiveID, activeBiome, activePalette, custom, reduceMotion, g)
        }
        return Self.makeSkin(
            for: snap.0,
            biome: snap.1,
            palette: snap.2,
            customDescriptor: snap.3,
            reduceMotion: snap.4,
            skinGuard: snap.5
        )
    }

    @discardableResult
    public func applyConfig(
        _ config: SpeakRuntimeConfig,
        explicitSkinOverride: String? = nil,
        catalog: BiomeCatalog = BiomeCatalog.load()
    ) -> any SpeakSkin {
        let snap = lock.withLock { () -> (SpeakSkinID, SpeakBiomeID, SpeakBoringPaletteID, BiomeDescriptor?, Bool, SpeakSkinGuard) in
            configNativeMinimalOnly = config.nativeMinimalOnly
            let lowerBiome = config.displayBiome.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            let lowerScheme = config.displayColorScheme.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            let lowerPalette = config.displayPalette.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()

            // Always resolve the active Biome #1 minimal color scheme + WCAG-validated custom minimal descriptor
            // so clamping ANY pixel biome under NATIVE_MINIMAL_ONLY uses the exact configured color_scheme/custom_palette.
            let schemeCandidate = (lowerScheme != BiomeCatalog.defaultBiomeID && !lowerScheme.isEmpty)
                ? lowerScheme
                : lowerPalette
            if schemeCandidate == BiomeCatalog.customColorSchemeID,
               let rawCustom = config.displayCustomPalette
            {
                let customAny = BiomeCatalog.jsonObjectToAny(rawCustom)
                let resolvedCustom = catalog.resolve(
                    biome: BiomeCatalog.defaultBiomeID,
                    colorScheme: BiomeCatalog.customColorSchemeID,
                    customPalette: customAny
                )
                if resolvedCustom.colorScheme == BiomeCatalog.customColorSchemeID {
                    activeCustomMinimalDescriptor = resolvedCustom
                    activePalette = SpeakBoringPaletteID.resolve(lowerPalette)
                    activePaletteSlug = BiomeCatalog.customColorSchemeID
                } else {
                    activeCustomMinimalDescriptor = nil
                    activePalette = .slateDark
                    activePaletteSlug = BiomeCatalog.defaultColorSchemeID
                }
            } else if let builtIn = SpeakBoringPaletteID(rawValue: schemeCandidate) {
                activePalette = builtIn
                activePaletteSlug = builtIn.rawValue
                activeCustomMinimalDescriptor = nil
            } else if let customScheme = catalog.colorScheme(for: schemeCandidate) {
                activeCustomMinimalDescriptor = catalog.resolve(
                    biome: BiomeCatalog.defaultBiomeID,
                    colorScheme: customScheme.id
                )
                activePalette = SpeakBoringPaletteID.resolve(lowerPalette)
                activePaletteSlug = customScheme.id
            } else {
                activePalette = SpeakBoringPaletteID.resolve(lowerPalette)
                activePaletteSlug = activePalette.rawValue
                activeCustomMinimalDescriptor = nil
            }

            if lowerBiome == BiomeCatalog.defaultBiomeID {
                activeCustomPixelDescriptor = nil
            } else if let minimalPack = SpeakBoringPaletteID(rawValue: lowerBiome) {
                activePalette = minimalPack
                activePaletteSlug = minimalPack.rawValue
                activeCustomMinimalDescriptor = nil
                activeCustomPixelDescriptor = nil
            } else if let pixelPack = SpeakBiomeID(rawValue: lowerBiome) {
                activeBiome = pixelPack
                activeCustomPixelDescriptor = nil
            } else if let custom = catalog.descriptor(for: lowerBiome) {
                if custom.isMinimal {
                    activeCustomMinimalDescriptor = custom
                    activeCustomPixelDescriptor = nil
                    activePaletteSlug = custom.id
                } else {
                    activeCustomPixelDescriptor = custom
                }
            } else {
                activeBiome = SpeakBiomeID.resolve(config.displayBiome)
                activeCustomPixelDescriptor = nil
            }

            reduceMotion = config.reduceMotion
            let g = effectiveGuardLocked()
            let requestedID: SpeakSkinID
            if let explicitSkinOverride {
                let rawExplicit = explicitSkinOverride.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
                if let parsed = SpeakSkinID(rawValue: rawExplicit) {
                    requestedID = parsed
                } else {
                    requestedID = catalog.isPixel(rawExplicit) ? .pixelBiome : .nativeMinimal
                }
            } else if activeCustomPixelDescriptor != nil {
                requestedID = .pixelBiome
            } else {
                requestedID = catalog.isPixel(lowerBiome) ? .pixelBiome : .nativeMinimal
            }
            activeSkinID = requestedID
            let effectiveID: SpeakSkinID = g.isEnforced ? .nativeMinimal : requestedID
            let custom = (effectiveID == .pixelBiome) ? activeCustomPixelDescriptor : activeCustomMinimalDescriptor
            return (effectiveID, activeBiome, activePalette, custom, reduceMotion, g)
        }
        return Self.makeSkin(
            for: snap.0,
            biome: snap.1,
            palette: snap.2,
            customDescriptor: snap.3,
            reduceMotion: snap.4,
            skinGuard: snap.5
        )
    }

    private func effectiveGuardLocked() -> SpeakSkinGuard {
        SpeakSkinGuard(runtimeNativeMinimalOnly: skinGuard.runtimeNativeMinimalOnly || configNativeMinimalOnly, environment: [:])
    }

    public static func makeSkin(
        for id: SpeakSkinID,
        biome: SpeakBiomeID = .ancientTemple,
        palette: SpeakBoringPaletteID = .slateDark,
        customDescriptor: BiomeDescriptor? = nil,
        reduceMotion: Bool = false,
        skinGuard: SpeakSkinGuard = SpeakSkinGuard()
    ) -> any SpeakSkin {
        if skinGuard.isEnforced {
            let minCustom = customDescriptor?.isMinimal == true ? customDescriptor : nil
            return NativeMinimalSkin(palette: palette, reduceMotion: reduceMotion, customDescriptor: minCustom)
        }
        switch id {
        case .nativeMinimal:
            let minCustom = customDescriptor?.isMinimal == true ? customDescriptor : nil
            return NativeMinimalSkin(palette: palette, reduceMotion: reduceMotion, customDescriptor: minCustom)
        case .pixelBiome:
            let pixCustom = customDescriptor?.isPixel == true ? customDescriptor : nil
            return PixelBiomeSkin(biome: biome, reduceMotion: reduceMotion, customDescriptor: pixCustom)
        }
    }
}
