import CoreGraphics
import CoreText
import CryptoKit
import Darwin
import Foundation
import ImageIO
import OwoSpeakCore

/// Adapter B (Headless Offscreen Capture): renders any `SpeakSkin` + `SpeakState` directly to an
/// atomic `0600` PNG with zero `NSWindow`, zero Screen Recording TCC, and zero focus steal.
public enum SpeakOffscreenRenderer {
    public enum CaptureError: Error, Sendable, Equatable, CustomStringConvertible {
        case contextCreationFailed
        case imageCreationFailed
        case pngEncodingFailed

        public var description: String {
            switch self {
            case .contextCreationFailed: return "failed to allocate offscreen RGBA8 CGContext"
            case .imageCreationFailed: return "failed to snapshot CGImage from offscreen context"
            case .pngEncodingFailed: return "failed to encode PNG via ImageIO"
            }
        }
    }

    public static let pillSurface = "speak"
    public static let studioPanelSurface = "speak-panel"
    public static let supportedCaptureSurfaces: Set<String> = [pillSurface, studioPanelSurface]

    /// Renders `SpeakDrawPrimitive` list into a deterministic CoreGraphics RGBA8 PNG byte buffer.
    public static func renderPNGBytes(
        skin: any SpeakSkin,
        state: SpeakState,
        width: UInt32 = SpeakSkinLayout.canonicalWidth,
        height: UInt32 = SpeakSkinLayout.canonicalHeight,
        scale: Double = 2.0,
        phaseMs: UInt64 = 0,
        presentation: SpeakPillPresentation = .full
    ) throws -> (pngData: Data, layout: SpeakSkinLayout, renderMs: UInt64) {
        try renderPNGBytes(
            skin: skin,
            state: state,
            width: width,
            height: height,
            scale: scale,
            phaseMs: phaseMs,
            mode: presentation.mode
        )
    }

    /// Renders any of the 3 pill presentation modes (`.minimized`, `.hoverActions`, `.expanded`) into a deterministic RGBA8 PNG.
    public static func renderPNGBytes(
        skin: any SpeakSkin,
        state: SpeakState,
        width: UInt32 = SpeakSkinLayout.canonicalWidth,
        height: UInt32 = SpeakSkinLayout.canonicalHeight,
        scale: Double = 2.0,
        phaseMs: UInt64 = 0,
        mode: SpeakPillPresentationMode,
        anchor: SpeakPanelPosition = .bottom,
        hoveredActionID: String? = nil
    ) throws -> (pngData: Data, layout: SpeakSkinLayout, renderMs: UInt64) {
        let startNs = Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        let pixelW = Int((Double(width) * scale).rounded())
        let pixelH = Int((Double(height) * scale).rounded())
        guard pixelW >= 1, pixelH >= 1,
              pixelW <= OwoCtlConstants.maxCapturePixelDimension,
              pixelH <= OwoCtlConstants.maxCapturePixelDimension,
              pixelW * pixelH <= OwoCtlConstants.maxCaptureTotalPixels
        else {
            throw OwoCtlError.invalidParams("capture pixel dimensions \(pixelW)x\(pixelH) exceed hard memory cap")
        }

        let layout = SpeakSkinLayout(width: width, height: height)
        let primitives = skin.renderPrimitives(
            state: state,
            layout: layout,
            phaseMs: phaseMs,
            mode: mode,
            anchor: anchor,
            hoveredActionID: hoveredActionID
        )

        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue
        guard let ctx = CGContext(
            data: nil,
            width: pixelW,
            height: pixelH,
            bitsPerComponent: 8,
            bytesPerRow: pixelW * 4,
            space: colorSpace,
            bitmapInfo: bitmapInfo
        ) else {
            throw CaptureError.contextCreationFailed
        }

        // Top-left logical coordinate system matching `LayoutRect` (`y` increases downward).
        ctx.translateBy(x: 0.0, y: CGFloat(pixelH))
        ctx.scaleBy(x: CGFloat(scale), y: -CGFloat(scale))
        ctx.clear(CGRect(x: 0, y: 0, width: Double(width), height: Double(height)))

        draw(primitives: primitives, in: ctx)

        guard let cgImage = ctx.makeImage() else {
            throw CaptureError.imageCreationFailed
        }

        let mutableData = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(mutableData, "public.png" as CFString, 1, nil) else {
            throw CaptureError.pngEncodingFailed
        }
        CGImageDestinationAddImage(dest, cgImage, nil)
        guard CGImageDestinationFinalize(dest) else {
            throw CaptureError.pngEncodingFailed
        }

        let endNs = Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        let elapsedMs = (endNs >= startNs) ? ((endNs - startNs) / 1_000_000) : 0
        return (mutableData as Data, layout, elapsedMs)
    }

    /// Shared primitive rasterizer used by both offscreen PNG capture (Adapter B) and live `NSPanel` (Adapter A).
    public static func draw(primitives: [SpeakDrawPrimitive], in ctx: CGContext) {
        for prim in primitives {
            switch prim {
            case .fillRoundedRect(let x, let y, let w, let h, let radius, let color):
                let rect = CGRect(x: x, y: y, width: w, height: h)
                let path = CGPath(
                    roundedRect: rect,
                    cornerWidth: min(radius, w / 2.0),
                    cornerHeight: min(radius, h / 2.0),
                    transform: nil
                )
                ctx.setFillColor(cgColor(color))
                ctx.addPath(path)
                ctx.fillPath()

            case .strokeRoundedRect(let x, let y, let w, let h, let radius, let lineWidth, let color):
                let rect = CGRect(x: x, y: y, width: w, height: h)
                let path = CGPath(
                    roundedRect: rect,
                    cornerWidth: min(radius, w / 2.0),
                    cornerHeight: min(radius, h / 2.0),
                    transform: nil
                )
                ctx.setStrokeColor(cgColor(color))
                ctx.setLineWidth(lineWidth)
                ctx.addPath(path)
                ctx.strokePath()

            case .fillRect(let x, let y, let w, let h, let color):
                ctx.setFillColor(cgColor(color))
                ctx.fill(CGRect(x: x, y: y, width: w, height: h))

            case .strokeRect(let x, let y, let w, let h, let lineWidth, let color):
                ctx.setStrokeColor(cgColor(color))
                ctx.setLineWidth(lineWidth)
                ctx.stroke(CGRect(x: x, y: y, width: w, height: h))

            case .strokeArc(let cx, let cy, let radius, let startAngle, let endAngle, let lineWidth, let color):
                ctx.saveGState()
                ctx.setStrokeColor(cgColor(color))
                ctx.setLineWidth(lineWidth)
                ctx.setLineCap(.round)
                ctx.addArc(
                    center: CGPoint(x: cx, y: cy),
                    radius: CGFloat(radius),
                    startAngle: CGFloat(startAngle),
                    endAngle: CGFloat(endAngle),
                    clockwise: false
                )
                ctx.strokePath()
                ctx.restoreGState()

            case .strokeLine(let x1, let y1, let x2, let y2, let lineWidth, let color):
                ctx.saveGState()
                ctx.setStrokeColor(cgColor(color))
                ctx.setLineWidth(lineWidth)
                ctx.setLineCap(.round)
                ctx.move(to: CGPoint(x: x1, y: y1))
                ctx.addLine(to: CGPoint(x: x2, y: y2))
                ctx.strokePath()
                ctx.restoreGState()

            case .text(let x, let y, let w, let h, let content, let fontSize, let monospace, let bold, let alignment, let color):
                drawText(
                    content,
                    in: CGRect(x: x, y: y, width: w, height: h),
                    fontSize: fontSize,
                    monospace: monospace,
                    bold: bold,
                    alignment: alignment,
                    color: color,
                    ctx: ctx
                )
            }
        }
    }

    /// Renders deterministic CoreGraphics primitives for the Variant C `660x462` Studio Window (`surface: "speak-panel"`).
    public static func renderStudioPanelPrimitives(
        skin: any SpeakSkin,
        layout: SpeakStudioLayout,
        snapshot: SpeakStudioCaptureSnapshot
    ) -> [SpeakDrawPrimitive] {
        let tokens = skin.themeTokens
        let isFun = skin.usesPixelAssets
        let outerRadius: Double = isFun ? 0.0 : 10.0
        let controlRadius: Double = isFun ? 0.0 : 6.0

        var prims: [SpeakDrawPrimitive] = []
        prims.append(.fillRoundedRect(
            x: 0, y: 0, width: layout.width, height: layout.height,
            radius: outerRadius, color: tokens.bg
        ))
        prims.append(.fillRect(
            x: layout.leftRail.x, y: layout.leftRail.y,
            width: layout.leftRail.width, height: layout.leftRail.height,
            color: tokens.panel
        ))
        prims.append(.fillRect(
            x: layout.topHeader.x, y: layout.topHeader.y,
            width: layout.topHeader.width, height: layout.topHeader.height,
            color: tokens.panel
        ))
        prims.append(.fillRect(
            x: layout.leftRail.width, y: 0, width: tokens.borderPx, height: layout.height,
            color: tokens.border
        ))
        prims.append(.fillRect(
            x: layout.topHeader.x, y: layout.topHeader.height - tokens.borderPx,
            width: layout.topHeader.width, height: tokens.borderPx,
            color: tokens.border
        ))

        let brandText = isFun ? "OWO SPEAK" : "Speak"
        prims.append(.text(
            x: layout.brandHeader.x, y: layout.brandHeader.y,
            width: layout.brandHeader.width, height: 20,
            content: brandText, fontSize: 14, monospace: isFun, bold: true, alignment: .left, color: tokens.text
        ))

        let isMeeting = snapshot.activeMeeting != nil && snapshot.state.isListening
        let isDictating = snapshot.activeMeeting == nil && snapshot.state.isListening
        let statusText: String
        let statusColor: RGBA8Color
        if isMeeting {
            let mmss: String
            if case .listening(_, let elapsedMs, _) = snapshot.state {
                mmss = SpeakStatusBarPresentation.formatMMSS(elapsedMs: elapsedMs)
            } else {
                mmss = "00:00"
            }
            statusText = isFun ? "MEETING \(mmss)" : "Meeting \(mmss)"
            statusColor = tokens.err
        } else if isDictating {
            statusText = isFun ? "LISTENING" : "Listening"
            statusColor = tokens.accent
        } else {
            statusText = isFun ? "READY" : "Ready"
            statusColor = tokens.muted
        }
        prims.append(.text(
            x: layout.brandHeader.x, y: layout.brandHeader.y + 21,
            width: layout.brandHeader.width, height: 16,
            content: statusText, fontSize: 11, monospace: isFun, bold: isMeeting, alignment: .left, color: statusColor
        ))

        for (idx, tab) in SpeakStudioLayout.navigationOrder.enumerated() {
            let rect = layout.navItems[idx]
            let active = (tab == snapshot.selectedTab)
            if active {
                prims.append(.fillRoundedRect(
                    x: rect.x, y: rect.y, width: rect.width, height: rect.height,
                    radius: controlRadius, color: tokens.panel2
                ))
                prims.append(.strokeRoundedRect(
                    x: rect.x, y: rect.y, width: rect.width, height: rect.height,
                    radius: controlRadius, lineWidth: tokens.borderPx, color: tokens.borderHi
                ))
            }
            prims.append(.text(
                x: rect.x + 10, y: rect.y + 6, width: rect.width - 16, height: 20,
                content: tabTitle(tab), fontSize: 12.5, monospace: isFun, bold: active, alignment: .left,
                color: active ? tokens.text : tokens.muted
            ))
        }

        // Persistent 2-button dock
        let dictTitle = isDictating ? "End Dictation" : "Start Dictation (⌘⇧D)"
        prims.append(.fillRoundedRect(
            x: layout.dockDictationButton.x, y: layout.dockDictationButton.y,
            width: layout.dockDictationButton.width, height: layout.dockDictationButton.height,
            radius: controlRadius, color: isDictating ? tokens.accent : tokens.panel2
        ))
        prims.append(.strokeRoundedRect(
            x: layout.dockDictationButton.x, y: layout.dockDictationButton.y,
            width: layout.dockDictationButton.width, height: layout.dockDictationButton.height,
            radius: controlRadius, lineWidth: tokens.borderPx, color: isDictating ? tokens.accent : tokens.border
        ))
        prims.append(.text(
            x: layout.dockDictationButton.x + 6, y: layout.dockDictationButton.y + 7,
            width: layout.dockDictationButton.width - 12, height: 18,
            content: dictTitle, fontSize: 11, monospace: isFun, bold: true, alignment: .center,
            color: isDictating ? RGBA8Color(r: 0x0F, g: 0x11, b: 0x17) : tokens.text
        ))

        let mtgTitle = isMeeting ? "End Meeting" : "Start Meeting"
        prims.append(.fillRoundedRect(
            x: layout.dockMeetingButton.x, y: layout.dockMeetingButton.y,
            width: layout.dockMeetingButton.width, height: layout.dockMeetingButton.height,
            radius: controlRadius, color: isMeeting ? tokens.err : tokens.panel2
        ))
        prims.append(.strokeRoundedRect(
            x: layout.dockMeetingButton.x, y: layout.dockMeetingButton.y,
            width: layout.dockMeetingButton.width, height: layout.dockMeetingButton.height,
            radius: controlRadius, lineWidth: tokens.borderPx, color: isMeeting ? tokens.err : tokens.border
        ))
        prims.append(.text(
            x: layout.dockMeetingButton.x + 6, y: layout.dockMeetingButton.y + 7,
            width: layout.dockMeetingButton.width - 12, height: 18,
            content: mtgTitle, fontSize: 11, monospace: isFun, bold: true, alignment: .center,
            color: isMeeting ? RGBA8Color(r: 255, g: 255, b: 255) : tokens.text
        ))

        // Top header title + Pin + Close
        let headerTitle = isFun ? tabTitle(snapshot.selectedTab).uppercased() : tabTitle(snapshot.selectedTab)
        prims.append(.text(
            x: layout.topHeader.x + 16, y: 10, width: 180, height: 20,
            content: headerTitle, fontSize: 13.5, monospace: isFun, bold: true, alignment: .left, color: tokens.text
        ))
        prims.append(.fillRoundedRect(
            x: layout.pinButton.x, y: layout.pinButton.y,
            width: layout.pinButton.width, height: layout.pinButton.height,
            radius: controlRadius, color: snapshot.isPinned ? tokens.accent : tokens.panel2
        ))
        prims.append(.strokeRoundedRect(
            x: layout.pinButton.x, y: layout.pinButton.y,
            width: layout.pinButton.width, height: layout.pinButton.height,
            radius: controlRadius, lineWidth: tokens.borderPx, color: snapshot.isPinned ? tokens.accent : tokens.border
        ))
        prims.append(.text(
            x: layout.pinButton.x, y: layout.pinButton.y + 4,
            width: layout.pinButton.width, height: 16,
            content: snapshot.isPinned ? "Pinned" : "Pin", fontSize: 11, monospace: isFun, bold: snapshot.isPinned,
            alignment: .center, color: snapshot.isPinned ? RGBA8Color(r: 0x0F, g: 0x11, b: 0x17) : tokens.text
        ))
        prims.append(.fillRoundedRect(
            x: layout.closeButton.x, y: layout.closeButton.y,
            width: layout.closeButton.width, height: layout.closeButton.height,
            radius: controlRadius, color: tokens.panel2
        ))
        prims.append(.strokeRoundedRect(
            x: layout.closeButton.x, y: layout.closeButton.y,
            width: layout.closeButton.width, height: layout.closeButton.height,
            radius: controlRadius, lineWidth: tokens.borderPx, color: tokens.border
        ))
        prims.append(.text(
            x: layout.closeButton.x, y: layout.closeButton.y + 3,
            width: layout.closeButton.width, height: 18,
            content: "×", fontSize: 13, monospace: isFun, bold: true, alignment: .center, color: tokens.muted
        ))

        // Content pane preview rows
        let paneX = layout.contentPane.x + 14
        let paneW = layout.contentPane.width - 28
        var rowY = layout.contentPane.y + 14
        switch snapshot.selectedTab {
        case .dictations:
            for rec in snapshot.dictations.prefix(5) {
                appendStudioRecordCard(&prims, x: paneX, y: rowY, width: paneW, title: rec.text, tokens: tokens, isFun: isFun, radius: controlRadius)
                rowY += SpeakStudioLayout.recordRowHeight + 8
            }
        case .meetings:
            for rec in snapshot.meetings.prefix(5) {
                appendStudioRecordCard(&prims, x: paneX, y: rowY, width: paneW, title: rec.text, tokens: tokens, isFun: isFun, radius: controlRadius)
                rowY += SpeakStudioLayout.recordRowHeight + 8
            }
        case .snippets:
            for snippet in snapshot.snippets.prefix(5) {
                appendStudioRecordCard(&prims, x: paneX, y: rowY, width: paneW, title: "\(snippet.trigger) -> \(snippet.expansion)", tokens: tokens, isFun: isFun, radius: controlRadius)
                rowY += SpeakStudioLayout.recordRowHeight + 8
            }
        case .settings:
            var settingRows: [(String, String)] = [
                ("Pill Position", snapshot.config.panelPosition == "top" ? "Top" : "Bottom"),
                ("Auto-Paste", snapshot.config.autoPaste ? "On" : "Off"),
                ("Encrypt Vault (.owoe)", snapshot.config.encrypt ? "On" : "Off"),
                ("Compute Engine", snapshot.config.computeMode == .cpuAndGPU ? "GPU" : "Apple ANE"),
            ]
            let activeThemeSlug = (snapshot.isNativeMinimalOnlyEnforced && SpeakRuntimeConfig.isPixelBiome(snapshot.config.displayBiome))
                ? snapshot.config.displayPalette
                : snapshot.config.displayBiome
            settingRows.append(("Theme", SpeakRuntimeConfig.displayName(forBiome: activeThemeSlug)))
            settingRows.append(("Camera Overlay", snapshot.config.cameraOverlay ? "On" : "Off"))
            settingRows.append(("Virtual Camera", snapshot.cameraExtensionStatus.label(permissions: snapshot.permissions)))
            for (k, v) in settingRows {
                prims.append(.fillRoundedRect(x: paneX, y: rowY, width: paneW, height: 38, radius: controlRadius, color: tokens.panel))
                prims.append(.strokeRoundedRect(x: paneX, y: rowY, width: paneW, height: 38, radius: controlRadius, lineWidth: tokens.borderPx, color: tokens.border))
                prims.append(.text(x: paneX + 12, y: rowY + 10, width: 220, height: 18, content: k, fontSize: 12, monospace: isFun, bold: false, alignment: .left, color: tokens.text))
                prims.append(.text(x: paneX + 152, y: rowY + 10, width: paneW - 164, height: 18, content: v, fontSize: 11.5, monospace: isFun, bold: true, alignment: .center, color: tokens.accent))
                rowY += 46
            }
            // Permissions summary parity row (Mic, Speech, Camera, Accessibility)
            prims.append(.fillRoundedRect(x: paneX, y: rowY, width: paneW, height: 38, radius: controlRadius, color: tokens.panel))
            prims.append(.strokeRoundedRect(x: paneX, y: rowY, width: paneW, height: 38, radius: controlRadius, lineWidth: tokens.borderPx, color: tokens.border))
            let permItems: [(String, Bool, Double)] = [
                ("Mic", snapshot.permissions.micGranted, 12),
                ("Speech", snapshot.permissions.speechGranted, 76),
                ("Camera", snapshot.permissions.cameraGranted, 158),
                ("Accessibility", snapshot.permissions.accessibilityTrusted, 240),
            ]
            for (name, granted, offsetX) in permItems {
                prims.append(.fillRoundedRect(
                    x: paneX + offsetX, y: rowY + 15, width: 8, height: 8,
                    radius: isFun ? 0 : 4, color: granted ? tokens.ok : tokens.warn
                ))
                prims.append(.text(
                    x: paneX + offsetX + 12, y: rowY + 11, width: 92, height: 16,
                    content: name, fontSize: 11, monospace: isFun, bold: false, alignment: .left, color: tokens.text
                ))
            }
        }

        // Outer window frame border
        prims.append(.strokeRoundedRect(
            x: tokens.borderPx / 2.0, y: tokens.borderPx / 2.0,
            width: layout.width - tokens.borderPx, height: layout.height - tokens.borderPx,
            radius: outerRadius, lineWidth: tokens.borderPx, color: tokens.border
        ))
        return prims
    }

    private static func tabTitle(_ tab: SpeakPanelTab) -> String {
        switch tab {
        case .dictations: return "Dictations"
        case .meetings: return "Meetings"
        case .snippets: return "Snippets"
        case .settings: return "Settings"
        }
    }

    private static func appendStudioRecordCard(
        _ prims: inout [SpeakDrawPrimitive],
        x: Double,
        y: Double,
        width: Double,
        title: String,
        tokens: SpeakThemeTokens,
        isFun: Bool,
        radius: Double
    ) {
        let h = SpeakStudioLayout.recordRowHeight
        prims.append(.fillRoundedRect(x: x, y: y, width: width, height: h, radius: radius, color: tokens.panel))
        prims.append(.strokeRoundedRect(x: x, y: y, width: width, height: h, radius: radius, lineWidth: tokens.borderPx, color: tokens.border))
        prims.append(.text(
            x: x + 10, y: y + 10, width: max(40, width - 134), height: 20,
            content: title, fontSize: 12, monospace: isFun, bold: false, alignment: .left, color: tokens.text
        ))
        prims.append(.fillRoundedRect(x: x + width - 116, y: y + 14, width: 50, height: 26, radius: radius, color: tokens.panel2))
        prims.append(.text(x: x + width - 116, y: y + 19, width: 50, height: 16, content: "Copy", fontSize: 11, monospace: isFun, bold: false, alignment: .center, color: tokens.text))
        prims.append(.fillRoundedRect(x: x + width - 60, y: y + 14, width: 52, height: 26, radius: radius, color: tokens.panel2))
        prims.append(.text(x: x + width - 60, y: y + 19, width: 52, height: 16, content: "Delete", fontSize: 11, monospace: isFun, bold: false, alignment: .center, color: tokens.err))
    }

    /// Renders the Variant C Studio Window (`surface: "speak-panel"`) into a deterministic CoreGraphics RGBA8 PNG byte buffer.
    public static func renderStudioPanelPNGBytes(
        skin: any SpeakSkin,
        snapshot: SpeakStudioCaptureSnapshot = SpeakStudioCaptureSnapshot(),
        width: UInt32 = SpeakStudioLayout.canonicalWidth,
        height: UInt32 = SpeakStudioLayout.canonicalHeight,
        scale: Double = 2.0
    ) throws -> (pngData: Data, layout: SpeakStudioLayout, renderMs: UInt64) {
        let startNs = Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        let pixelW = Int((Double(width) * scale).rounded())
        let pixelH = Int((Double(height) * scale).rounded())
        guard pixelW >= 1, pixelH >= 1,
              pixelW <= OwoCtlConstants.maxCapturePixelDimension,
              pixelH <= OwoCtlConstants.maxCapturePixelDimension,
              pixelW * pixelH <= OwoCtlConstants.maxCaptureTotalPixels
        else {
            throw OwoCtlError.invalidParams("capture pixel dimensions \(pixelW)x\(pixelH) exceed hard memory cap")
        }

        let layout = SpeakStudioLayout(width: width, height: height)
        let primitives = renderStudioPanelPrimitives(skin: skin, layout: layout, snapshot: snapshot)

        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue
        guard let ctx = CGContext(
            data: nil,
            width: pixelW,
            height: pixelH,
            bitsPerComponent: 8,
            bytesPerRow: pixelW * 4,
            space: colorSpace,
            bitmapInfo: bitmapInfo
        ) else {
            throw CaptureError.contextCreationFailed
        }

        ctx.translateBy(x: 0.0, y: CGFloat(pixelH))
        ctx.scaleBy(x: CGFloat(scale), y: -CGFloat(scale))
        ctx.clear(CGRect(x: 0, y: 0, width: Double(width), height: Double(height)))

        draw(primitives: primitives, in: ctx)

        guard let cgImage = ctx.makeImage() else {
            throw CaptureError.imageCreationFailed
        }

        let mutableData = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(mutableData, "public.png" as CFString, 1, nil) else {
            throw CaptureError.pngEncodingFailed
        }
        CGImageDestinationAddImage(dest, cgImage, nil)
        guard CGImageDestinationFinalize(dest) else {
            throw CaptureError.pngEncodingFailed
        }

        let endNs = Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        let elapsedMs = (endNs >= startNs) ? ((endNs - startNs) / 1_000_000) : 0
        return (mutableData as Data, layout, elapsedMs)
    }

    /// Executes `speak.capture`: validates request & confined `.png` path (zero `..`/symlinks),
    /// renders offscreen PNG (`surface: "speak"` or `"speak-panel"`), writes atomically with `0600` permissions, and returns `CaptureResult`.
    public static func capture(
        request: CaptureRequest,
        skin: any SpeakSkin,
        state: SpeakState,
        capturesRoot: URL? = nil,
        phaseMs: UInt64 = 0,
        presentation: SpeakPillPresentation = .full,
        mode: SpeakPillPresentationMode? = nil,
        anchor: SpeakPanelPosition = .bottom,
        studioSnapshot: SpeakStudioCaptureSnapshot? = nil
    ) throws -> CaptureResult {
        let isStudioPanel = (request.surface == studioPanelSurface)
        let defaultWidth = isStudioPanel ? SpeakStudioLayout.canonicalWidth : SpeakSkinLayout.canonicalWidth
        let defaultHeight = isStudioPanel ? SpeakStudioLayout.canonicalHeight : SpeakSkinLayout.canonicalHeight
        try request.validate(
            allowedSurfaces: supportedCaptureSurfaces,
            defaultWidth: defaultWidth,
            defaultHeight: defaultHeight
        )
        let width = request.width ?? defaultWidth
        let height = request.height ?? defaultHeight
        let scale = request.scale ?? 2.0

        let outURL = try resolveSafeOutputURL(
            requestedPath: request.outPath,
            capturesRoot: capturesRoot,
            defaultPrefix: isStudioPanel ? "speak-panel" : "speak"
        )
        let pngData: Data
        let layoutRects: [LayoutRect]?
        let renderMs: UInt64
        if isStudioPanel {
            let effectiveSnapshot = studioSnapshot ?? SpeakStudioCaptureSnapshot(state: state)
            let rendered = try renderStudioPanelPNGBytes(
                skin: skin,
                snapshot: effectiveSnapshot,
                width: width,
                height: height,
                scale: scale
            )
            pngData = rendered.pngData
            layoutRects = request.includeLayoutRects ? rendered.layout.allRects : nil
            renderMs = rendered.renderMs
        } else {
            let rendered = try renderPNGBytes(
                skin: skin,
                state: state,
                width: width,
                height: height,
                scale: scale,
                phaseMs: phaseMs,
                mode: mode ?? presentation.mode,
                anchor: anchor
            )
            pngData = rendered.pngData
            layoutRects = request.includeLayoutRects ? rendered.layout.allRects : nil
            renderMs = rendered.renderMs
        }

        // Parent directory inside `capturesRoot` is already verified 0700; never chmod external directories.
        try SpeakVault.atomicWrite0600(data: pngData, to: outURL, ensureSecureParent: true)
        let digest = SHA256.hash(data: pngData).map { String(format: "%02x", $0) }.joined()

        return CaptureResult(
            pngPath: outURL.path,
            width: width,
            height: height,
            scale: scale,
            sha256: digest,
            skin: skin.id.rawValue,
            displayMode: skin.displayMode,
            renderMs: renderMs,
            layoutRects: layoutRects
        )
    }

    /// Confines capture writes strictly inside `capturesRoot` (`~/.owo/global/captures/`),
    /// enforcing `.png` extension and refusing `..` traversal or any symlink component.
    public static func resolveSafeOutputURL(
        requestedPath: String?,
        capturesRoot: URL?,
        defaultPrefix: String = "speak"
    ) throws -> URL {
        let defaultRoot = (capturesRoot ?? SpeakPathPolicy.resolveOWOHome()
            .appendingPathComponent("global", isDirectory: true)
            .appendingPathComponent("captures", isDirectory: true))
            .standardizedFileURL
        try SpeakPathPolicy.ensureSecureDirectory(defaultRoot.path)

        let canonicalRoot = defaultRoot.resolvingSymlinksInPath().path
        let rootPrefix = canonicalRoot.hasSuffix("/") ? canonicalRoot : (canonicalRoot + "/")

        let candidate: URL
        if let requestedPath {
            try OwoCtlValidators.validateSafePath(requestedPath)
            guard requestedPath.lowercased().hasSuffix(".png") else {
                throw OwoCtlError.invalidPath(path: requestedPath, reason: "capture output must end with .png")
            }
            if requestedPath.hasPrefix("/") {
                candidate = URL(fileURLWithPath: requestedPath, isDirectory: false).standardizedFileURL
            } else {
                candidate = defaultRoot.appendingPathComponent(requestedPath, isDirectory: false).standardizedFileURL
            }
        } else {
            candidate = defaultRoot.appendingPathComponent("\(defaultPrefix)-\(UUID().uuidString.lowercased()).png", isDirectory: false)
        }

        try SpeakPathPolicy.refuseSymlinksOnAncestors(candidate.path)

        // Ensure candidate stays strictly inside `capturesRoot` (prevents arbitrary file overwrite & chmod).
        let candidateParentCanonical = candidate.deletingLastPathComponent().resolvingSymlinksInPath().path
        let candidateCanonical = (candidateParentCanonical as NSString).appendingPathComponent(candidate.lastPathComponent)
        guard candidateCanonical.hasPrefix(rootPrefix) else {
            throw OwoCtlError.invalidPath(
                path: candidate.path,
                reason: "capture path must reside within captures root '\(canonicalRoot)'"
            )
        }
        return candidate
    }

    private static func cgColor(_ c: RGBA8Color) -> CGColor {
        CGColor(
            srgbRed: CGFloat(c.r) / 255.0,
            green: CGFloat(c.g) / 255.0,
            blue: CGFloat(c.b) / 255.0,
            alpha: CGFloat(c.a) / 255.0
        )
    }

    private static func resolveFont(size: Double, monospace: Bool, bold: Bool) -> CTFont {
        let cgSize = CGFloat(size)
        if monospace {
            let preferred = bold ? "0xProto-Bold" : "0xProto-Regular"
            let desc = CTFontDescriptorCreateWithNameAndSize(preferred as CFString, cgSize)
            if let matched = CTFontDescriptorCreateMatchingFontDescriptor(desc, nil) {
                return CTFontCreateWithFontDescriptor(matched, cgSize, nil)
            }
            let fallback = bold ? "Menlo-Bold" : "Menlo-Regular"
            return CTFontCreateWithName(fallback as CFString, cgSize, nil)
        }
        let base = CTFontCreateUIFontForLanguage(.system, cgSize, nil)
            ?? CTFontCreateWithName("HelveticaNeue" as CFString, cgSize, nil)
        if bold, let boldFont = CTFontCreateCopyWithSymbolicTraits(base, cgSize, nil, .boldTrait, .boldTrait) {
            return boldFont
        }
        return base
    }

    private static func drawText(
        _ content: String,
        in rect: CGRect,
        fontSize: Double,
        monospace: Bool,
        bold: Bool,
        alignment: SpeakTextAlignment,
        color: RGBA8Color,
        ctx: CGContext
    ) {
        let font = resolveFont(size: fontSize, monospace: monospace, bold: bold)
        let attrs: [CFString: Any] = [
            kCTFontAttributeName: font,
            kCTForegroundColorAttributeName: cgColor(color),
        ]
        guard let attrStr = CFAttributedStringCreate(nil, content as CFString, attrs as CFDictionary) else {
            return
        }
        let line = CTLineCreateWithAttributedString(attrStr)
        var ascent: CGFloat = 0
        var descent: CGFloat = 0
        var leading: CGFloat = 0
        let typographicWidth = CGFloat(CTLineGetTypographicBounds(line, &ascent, &descent, &leading))
        let glyphBounds = CTLineGetBoundsWithOptions(line, .useGlyphPathBounds)

        let drawX: CGFloat
        let baselineY: CGFloat
        switch alignment {
        case .center:
            if !glyphBounds.isEmpty {
                drawX = rect.midX - glyphBounds.midX
                baselineY = rect.midY + glyphBounds.midY
            } else {
                drawX = rect.midX - typographicWidth / 2.0
                baselineY = rect.midY + (ascent - descent) / 2.0
            }
        case .left:
            drawX = rect.minX
            baselineY = rect.midY + (ascent - descent) / 2.0
        }

        ctx.saveGState()
        if alignment == .left {
            ctx.clip(to: rect.insetBy(dx: 0, dy: -2.0))
        }
        // Flip locally so CoreText glyphs render upright in our top-left flipped CGContext.
        ctx.translateBy(x: drawX, y: baselineY)
        ctx.scaleBy(x: 1.0, y: -1.0)
        ctx.textPosition = .zero
        CTLineDraw(line, ctx)
        ctx.restoreGState()
    }
}
