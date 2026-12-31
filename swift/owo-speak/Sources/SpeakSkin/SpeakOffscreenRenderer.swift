import CoreGraphics
import CoreText
import Darwin
import Foundation
import ImageIO
import OwoKit
import OwoSpeakCore
import SpeakCameraContract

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
              pixelW <= SpeakConstants.maxCapturePixelDimension,
              pixelH <= SpeakConstants.maxCapturePixelDimension,
              pixelW * pixelH <= SpeakConstants.maxCaptureTotalPixels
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

    /// Renders deterministic CoreGraphics primitives for the Variant C `660x462` Studio Window (`surface: "speak-panel"`)
    /// strictly from `SpeakStudioRenderState` so AppKit and offscreen capture stay structurally identical.
    public static func renderStudioPanelPrimitives(
        layout: SpeakStudioLayout,
        renderState: SpeakStudioRenderState
    ) -> [SpeakDrawPrimitive] {
        let chrome = renderState.chrome
        let tokens = chrome.theme.tokens
        let isFun = chrome.theme.usesPixelAssets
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

        prims.append(.text(
            x: layout.brandHeader.x, y: layout.brandHeader.y,
            width: layout.brandHeader.width, height: 20,
            content: chrome.brandTitle, fontSize: 14, monospace: isFun, bold: true, alignment: .left, color: tokens.text
        ))

        let statusColor: RGBA8Color
        switch chrome.statusBadgeTone {
        case .meeting, .error: statusColor = tokens.err
        case .listening: statusColor = tokens.accent
        case .idle, .transcribing, .done: statusColor = tokens.muted
        }
        prims.append(.text(
            x: layout.brandHeader.x, y: layout.brandHeader.y + 21,
            width: layout.brandHeader.width, height: 16,
            content: chrome.statusBadgeText, fontSize: 11, monospace: isFun, bold: chrome.isStatusBadgeBold,
            alignment: .left, color: statusColor
        ))

        for (idx, item) in chrome.navItems.enumerated() where idx < layout.navItems.count {
            let rect = layout.navItems[idx]
            if item.isActive {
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
                content: item.title, fontSize: 12.5, monospace: isFun, bold: item.isActive, alignment: .left,
                color: item.isActive ? tokens.text : tokens.muted
            ))
        }

        // Persistent 2-button dock
        prims.append(.fillRoundedRect(
            x: layout.dockDictationButton.x, y: layout.dockDictationButton.y,
            width: layout.dockDictationButton.width, height: layout.dockDictationButton.height,
            radius: controlRadius, color: chrome.isDictating ? tokens.accent : tokens.panel2
        ))
        prims.append(.strokeRoundedRect(
            x: layout.dockDictationButton.x, y: layout.dockDictationButton.y,
            width: layout.dockDictationButton.width, height: layout.dockDictationButton.height,
            radius: controlRadius, lineWidth: tokens.borderPx, color: chrome.isDictating ? tokens.accent : tokens.border
        ))
        let dictTextColor: RGBA8Color = chrome.isDictating
            ? RGBA8Color(r: 0x0F, g: 0x11, b: 0x17)
            : (chrome.canToggleDictation ? tokens.text : tokens.muted)
        prims.append(.text(
            x: layout.dockDictationButton.x + 6, y: layout.dockDictationButton.y + 7,
            width: layout.dockDictationButton.width - 12, height: 18,
            content: chrome.dictationButtonTitle, fontSize: 11, monospace: isFun, bold: true, alignment: .center,
            color: dictTextColor
        ))

        prims.append(.fillRoundedRect(
            x: layout.dockMeetingButton.x, y: layout.dockMeetingButton.y,
            width: layout.dockMeetingButton.width, height: layout.dockMeetingButton.height,
            radius: controlRadius, color: chrome.isRecordingMeeting ? tokens.err : tokens.panel2
        ))
        prims.append(.strokeRoundedRect(
            x: layout.dockMeetingButton.x, y: layout.dockMeetingButton.y,
            width: layout.dockMeetingButton.width, height: layout.dockMeetingButton.height,
            radius: controlRadius, lineWidth: tokens.borderPx, color: chrome.isRecordingMeeting ? tokens.err : tokens.border
        ))
        let mtgTextColor: RGBA8Color = chrome.isRecordingMeeting
            ? RGBA8Color(r: 255, g: 255, b: 255)
            : (chrome.canToggleMeeting ? tokens.text : tokens.muted)
        prims.append(.text(
            x: layout.dockMeetingButton.x + 6, y: layout.dockMeetingButton.y + 7,
            width: layout.dockMeetingButton.width - 12, height: 18,
            content: chrome.meetingButtonTitle, fontSize: 11, monospace: isFun, bold: true, alignment: .center,
            color: mtgTextColor
        ))

        prims.append(.text(
            x: layout.topHeader.x + 16, y: 10, width: 180, height: 20,
            content: chrome.headerTitle, fontSize: 13.5, monospace: isFun, bold: true, alignment: .left, color: tokens.text
        ))
        if chrome.headerFeedbackTone != .none, !chrome.headerFeedbackText.isEmpty {
            let feedbackColor = (chrome.headerFeedbackTone == .error) ? tokens.err : tokens.ok
            prims.append(.text(
                x: layout.topHeader.x + 196,
                y: 11,
                width: max(40, layout.pinButton.x - layout.topHeader.x - 204),
                height: 18,
                content: chrome.headerFeedbackText,
                fontSize: 11,
                monospace: isFun,
                bold: false,
                alignment: .right,
                color: feedbackColor
            ))
        }
        prims.append(.fillRoundedRect(
            x: layout.pinButton.x, y: layout.pinButton.y,
            width: layout.pinButton.width, height: layout.pinButton.height,
            radius: controlRadius, color: chrome.isPinned ? tokens.accent : tokens.panel2
        ))
        prims.append(.strokeRoundedRect(
            x: layout.pinButton.x, y: layout.pinButton.y,
            width: layout.pinButton.width, height: layout.pinButton.height,
            radius: controlRadius, lineWidth: tokens.borderPx, color: chrome.isPinned ? tokens.accent : tokens.border
        ))
        prims.append(.text(
            x: layout.pinButton.x, y: layout.pinButton.y + 4,
            width: layout.pinButton.width, height: 16,
            content: chrome.pinButtonTitle, fontSize: 11, monospace: isFun, bold: chrome.isPinned,
            alignment: .center, color: chrome.isPinned ? RGBA8Color(r: 0x0F, g: 0x11, b: 0x17) : tokens.text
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

        let paneX = layout.contentPane.x + 14
        let paneW = layout.contentPane.width - 28
        var rowY = layout.contentPane.y + 12

        switch chrome.selectedTab {
        case .dictations:
            appendStudioRecordsTab(
                &prims,
                tabState: renderState.dictationsTab,
                paneX: paneX,
                startY: rowY,
                paneW: paneW,
                tokens: tokens,
                isFun: isFun,
                radius: controlRadius
            )
        case .meetings:
            appendStudioRecordsTab(
                &prims,
                tabState: renderState.meetingsTab,
                paneX: paneX,
                startY: rowY,
                paneW: paneW,
                tokens: tokens,
                isFun: isFun,
                radius: controlRadius
            )
        case .snippets:
            appendStudioSnippetsTab(
                &prims,
                tabState: renderState.snippetsTab,
                paneX: paneX,
                startY: rowY,
                paneW: paneW,
                tokens: tokens,
                isFun: isFun,
                radius: controlRadius
            )
        case .settings:
            let settings = renderState.settingsTab
            rowY = layout.contentPane.y + 10
            let rowH: Double = 29
            let rowStep: Double = 33

            for row in settings.settingValueRows {
                prims.append(.fillRoundedRect(x: paneX, y: rowY, width: paneW, height: rowH, radius: controlRadius, color: tokens.panel))
                prims.append(.strokeRoundedRect(x: paneX, y: rowY, width: paneW, height: rowH, radius: controlRadius, lineWidth: tokens.borderPx, color: tokens.border))
                prims.append(.text(x: paneX + 12, y: rowY + 6, width: 210, height: 17, content: row.title, fontSize: 11.5, monospace: isFun, bold: false, alignment: .left, color: tokens.text))
                prims.append(.text(x: paneX + 226, y: rowY + 6, width: paneW - 238, height: 17, content: row.valueLabel, fontSize: 11, monospace: isFun, bold: true, alignment: .right, color: tokens.accent))
                rowY += rowStep
            }

            for permRow in settings.permissionRows {
                prims.append(.fillRoundedRect(x: paneX, y: rowY, width: paneW, height: rowH, radius: controlRadius, color: tokens.panel))
                prims.append(.strokeRoundedRect(x: paneX, y: rowY, width: paneW, height: rowH, radius: controlRadius, lineWidth: tokens.borderPx, color: tokens.border))
                prims.append(.text(x: paneX + 12, y: rowY + 6, width: 168, height: 17, content: permRow.title, fontSize: 11.5, monospace: isFun, bold: false, alignment: .left, color: tokens.text))
                let actionButtonW: Double = permRow.actionTitle == nil ? 0 : 80
                let statusW = max(60, paneW - 196 - actionButtonW)
                prims.append(.text(
                    x: paneX + 184,
                    y: rowY + 6,
                    width: statusW,
                    height: 17,
                    content: permRow.status,
                    fontSize: 10.5,
                    monospace: isFun,
                    bold: false,
                    alignment: .right,
                    color: tokens.text
                ))
                if let actionTitle = permRow.actionTitle {
                    let btnX = paneX + paneW - 80
                    prims.append(.fillRoundedRect(x: btnX, y: rowY + 4, width: 72, height: 21, radius: controlRadius, color: tokens.panel2))
                    prims.append(.strokeRoundedRect(x: btnX, y: rowY + 4, width: 72, height: 21, radius: controlRadius, lineWidth: tokens.borderPx, color: tokens.borderHi))
                    prims.append(.text(x: btnX, y: rowY + 6, width: 72, height: 17, content: actionTitle, fontSize: 10.5, monospace: isFun, bold: false, alignment: .center, color: tokens.text))
                }
                rowY += rowStep
            }

            let vault = settings.vaultRow
            prims.append(.fillRoundedRect(x: paneX, y: rowY, width: paneW, height: rowH, radius: controlRadius, color: tokens.panel))
            prims.append(.strokeRoundedRect(x: paneX, y: rowY, width: paneW, height: rowH, radius: controlRadius, lineWidth: tokens.borderPx, color: tokens.border))
            prims.append(.text(
                x: paneX + 12,
                y: rowY + 6,
                width: max(60, paneW - 92),
                height: 17,
                content: vault.displayPath,
                fontSize: 11,
                monospace: true,
                bold: false,
                alignment: .left,
                color: tokens.muted
            ))
            let revealX = paneX + paneW - 72
            prims.append(.fillRoundedRect(x: revealX, y: rowY + 4, width: 64, height: 21, radius: controlRadius, color: tokens.panel2))
            prims.append(.strokeRoundedRect(x: revealX, y: rowY + 4, width: 64, height: 21, radius: controlRadius, lineWidth: tokens.borderPx, color: tokens.border))
            prims.append(.text(
                x: revealX,
                y: rowY + 6,
                width: 64,
                height: 17,
                content: vault.actionTitle,
                fontSize: 10.5,
                monospace: isFun,
                bold: false,
                alignment: .center,
                color: tokens.text
            ))
        }

        // Outer window frame border
        prims.append(.strokeRoundedRect(
            x: tokens.borderPx / 2.0, y: tokens.borderPx / 2.0,
            width: layout.width - tokens.borderPx, height: layout.height - tokens.borderPx,
            radius: outerRadius, lineWidth: tokens.borderPx, color: tokens.border
        ))
        return prims
    }

    private static func appendStudioRecordsTab(
        _ prims: inout [SpeakDrawPrimitive],
        tabState: SpeakStudioRecordsTabState,
        paneX: Double,
        startY: Double,
        paneW: Double,
        tokens: SpeakThemeTokens,
        isFun: Bool,
        radius: Double
    ) {
        var rowY = startY
        if let banner = tabState.recordingBannerText {
            prims.append(.fillRoundedRect(x: paneX, y: rowY, width: paneW, height: 34, radius: radius, color: tokens.panel))
            prims.append(.strokeRoundedRect(x: paneX, y: rowY, width: paneW, height: 34, radius: radius, lineWidth: tokens.borderPx, color: tokens.err))
            prims.append(.fillRoundedRect(x: paneX + 12, y: rowY + 12, width: 10, height: 10, radius: isFun ? 0 : 5, color: tokens.err))
            prims.append(.text(
                x: paneX + 30, y: rowY + 8, width: paneW - 44, height: 18,
                content: banner, fontSize: 12.5, monospace: true, bold: true, alignment: .left, color: tokens.err
            ))
            rowY += 44
        }

        if let emptyMessage = tabState.emptyMessage {
            prims.append(.text(
                x: paneX + 4, y: rowY + 16, width: paneW - 8, height: 22,
                content: emptyMessage, fontSize: 12, monospace: isFun, bold: false, alignment: .left, color: tokens.muted
            ))
            return
        }

        let maxRows = tabState.recordingBannerText != nil ? 4 : 5
        for row in tabState.rows.prefix(maxRows) {
            appendStudioRecordCard(
                &prims,
                x: paneX,
                y: rowY,
                width: paneW,
                title: row.displayText,
                subtitle: row.metadataText,
                isExpanded: row.isExpanded,
                tokens: tokens,
                isFun: isFun,
                radius: radius
            )
            rowY += SpeakStudioLayout.recordRowHeight + 8
        }
    }

    private static func appendStudioSnippetsTab(
        _ prims: inout [SpeakDrawPrimitive],
        tabState: SpeakStudioSnippetsTabState,
        paneX: Double,
        startY: Double,
        paneW: Double,
        tokens: SpeakThemeTokens,
        isFun: Bool,
        radius: Double
    ) {
        var rowY = startY
        // Inline Add bar matching AppKit buildSnippetsView
        prims.append(.fillRoundedRect(x: paneX, y: rowY, width: paneW, height: 40, radius: radius, color: tokens.panel))
        prims.append(.strokeRoundedRect(x: paneX, y: rowY, width: paneW, height: 40, radius: radius, lineWidth: tokens.borderPx, color: tokens.border))
        prims.append(.text(x: paneX + 10, y: rowY + 11, width: 120, height: 18, content: "Trigger", fontSize: 11.5, monospace: isFun, bold: false, alignment: .left, color: tokens.muted))
        prims.append(.text(x: paneX + 140, y: rowY + 11, width: max(40, paneW - 210), height: 18, content: "Expansion", fontSize: 11.5, monospace: isFun, bold: false, alignment: .left, color: tokens.muted))
        prims.append(.fillRoundedRect(x: paneX + paneW - 62, y: rowY + 7, width: 54, height: 26, radius: radius, color: tokens.accent))
        prims.append(.text(x: paneX + paneW - 62, y: rowY + 12, width: 54, height: 16, content: "Add", fontSize: 11.5, monospace: isFun, bold: true, alignment: .center, color: RGBA8Color(r: 0x0F, g: 0x11, b: 0x17)))
        rowY += 50

        if let emptyMessage = tabState.emptyMessage {
            prims.append(.text(
                x: paneX + 4, y: rowY + 12, width: paneW - 8, height: 22,
                content: emptyMessage, fontSize: 12, monospace: isFun, bold: false, alignment: .left, color: tokens.muted
            ))
            return
        }

        for snippet in tabState.rows.prefix(5) {
            let h = SpeakStudioLayout.recordRowHeight
            prims.append(.fillRoundedRect(x: paneX, y: rowY, width: paneW, height: h, radius: radius, color: tokens.panel))
            prims.append(.strokeRoundedRect(x: paneX, y: rowY, width: paneW, height: h, radius: radius, lineWidth: tokens.borderPx, color: tokens.border))
            prims.append(.text(
                x: paneX + 10, y: rowY + 8, width: max(40, paneW - 134), height: 18,
                content: snippet.trigger, fontSize: 12.5, monospace: true, bold: true, alignment: .left, color: tokens.accent
            ))
            prims.append(.text(
                x: paneX + 10, y: rowY + 28, width: max(40, paneW - 134), height: 18,
                content: snippet.expansion, fontSize: 12, monospace: isFun, bold: false, alignment: .left, color: tokens.text
            ))
            prims.append(.fillRoundedRect(x: paneX + paneW - 116, y: rowY + 14, width: 50, height: 26, radius: radius, color: tokens.panel2))
            prims.append(.text(x: paneX + paneW - 116, y: rowY + 19, width: 50, height: 16, content: "Copy", fontSize: 11, monospace: isFun, bold: false, alignment: .center, color: tokens.text))
            prims.append(.fillRoundedRect(x: paneX + paneW - 60, y: rowY + 14, width: 52, height: 26, radius: radius, color: tokens.panel2))
            prims.append(.text(x: paneX + paneW - 60, y: rowY + 19, width: 52, height: 16, content: "Delete", fontSize: 11, monospace: isFun, bold: false, alignment: .center, color: tokens.err))
            rowY += h + 8
        }
    }

    private static func appendStudioRecordCard(
        _ prims: inout [SpeakDrawPrimitive],
        x: Double,
        y: Double,
        width: Double,
        title: String,
        subtitle: String,
        isExpanded: Bool,
        tokens: SpeakThemeTokens,
        isFun: Bool,
        radius: Double
    ) {
        let h = SpeakStudioLayout.recordRowHeight
        prims.append(.fillRoundedRect(x: x, y: y, width: width, height: h, radius: radius, color: isExpanded ? tokens.panel2 : tokens.panel))
        prims.append(.strokeRoundedRect(x: x, y: y, width: width, height: h, radius: radius, lineWidth: tokens.borderPx, color: isExpanded ? tokens.borderHi : tokens.border))
        prims.append(.text(
            x: x + 10, y: y + 8, width: max(40, width - 134), height: 20,
            content: title, fontSize: 12, monospace: isFun, bold: false, alignment: .left, color: tokens.text
        ))
        prims.append(.text(
            x: x + 10, y: y + 32, width: max(40, width - 134), height: 15,
            content: subtitle, fontSize: 10.5, monospace: isFun, bold: false, alignment: .left, color: tokens.muted
        ))
        prims.append(.fillRoundedRect(x: x + width - 116, y: y + 14, width: 50, height: 26, radius: radius, color: tokens.panel2))
        prims.append(.text(x: x + width - 116, y: y + 19, width: 50, height: 16, content: "Copy", fontSize: 11, monospace: isFun, bold: false, alignment: .center, color: tokens.text))
        prims.append(.fillRoundedRect(x: x + width - 60, y: y + 14, width: 52, height: 26, radius: radius, color: tokens.panel2))
        prims.append(.text(x: x + width - 60, y: y + 19, width: 52, height: 16, content: "Delete", fontSize: 11, monospace: isFun, bold: false, alignment: .center, color: tokens.err))
    }

    /// Renders the Variant C Studio Window (`surface: "speak-panel"`) into a deterministic CoreGraphics RGBA8 PNG byte buffer
    /// strictly from `SpeakStudioRenderState`.
    public static func renderStudioPanelPNGBytes(
        renderState: SpeakStudioRenderState,
        width: UInt32 = SpeakStudioLayout.canonicalWidth,
        height: UInt32 = SpeakStudioLayout.canonicalHeight,
        scale: Double = 2.0
    ) throws -> (pngData: Data, layout: SpeakStudioLayout, renderMs: UInt64) {
        let startNs = Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        let pixelW = Int((Double(width) * scale).rounded())
        let pixelH = Int((Double(height) * scale).rounded())
        guard pixelW >= 1, pixelH >= 1,
              pixelW <= SpeakConstants.maxCapturePixelDimension,
              pixelH <= SpeakConstants.maxCapturePixelDimension,
              pixelW * pixelH <= SpeakConstants.maxCaptureTotalPixels
        else {
            throw OwoCtlError.invalidParams("capture pixel dimensions \(pixelW)x\(pixelH) exceed hard memory cap")
        }

        let layout = SpeakStudioLayout(width: width, height: height)
        let primitives = renderStudioPanelPrimitives(layout: layout, renderState: renderState)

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
        studioRenderState: SpeakStudioRenderState? = nil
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

        // Validate explicit external `--out` path BEFORE rendering so unsafe paths fail closed with zero disk work.
        if let requestedOutPath = request.outPath {
            _ = try CaptureStagingStore.validateOutPath(requestedOutPath)
        }
        let pngData: Data
        let layoutRects: [LayoutRect]?
        let renderMs: UInt64
        var effectiveSkinID = skin.id
        var effectiveDisplayMode = skin.displayMode
        if isStudioPanel {
            let effectiveRenderState = studioRenderState ?? SpeakStudioRenderState.project(
                snapshot: SpeakStudioDaemonSnapshot(
                    speakState: state,
                    theme: SpeakStudioThemeState(from: skin)
                )
            )
            effectiveSkinID = effectiveRenderState.chrome.theme.skinID
            effectiveDisplayMode = effectiveSkinID.displayMode
            let rendered = try renderStudioPanelPNGBytes(
                renderState: effectiveRenderState,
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

        // Unified 3-step capture staging -> PNG validation -> atomic 0600 promotion (`CHARTER.md` §9).
        let effectiveRoot = capturesRoot ?? CaptureStagingStore.defaultCapturesRoot()
        let persisted = try CaptureStagingStore.stageValidateAndPromote(
            pngData: pngData,
            capturesRoot: effectiveRoot,
            prefix: isStudioPanel ? "speak-panel" : "speak",
            requestedOutPath: request.outPath
        )

        return CaptureResult(
            pngPath: persisted.url.path,
            width: width,
            height: height,
            scale: scale,
            sha256: persisted.validated.sha256,
            skin: effectiveSkinID.rawValue,
            displayMode: effectiveDisplayMode,
            chromeStyle: skin.chromeStyle,
            slotMode: skin.slotMode,
            colorScheme: skin.colorSchemeSlug,
            renderMs: renderMs,
            layoutRects: layoutRects
        )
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
        let rawLine = CTLineCreateWithAttributedString(attrStr)
        var ascent: CGFloat = 0
        var descent: CGFloat = 0
        var leading: CGFloat = 0
        var typographicWidth = CGFloat(CTLineGetTypographicBounds(rawLine, &ascent, &descent, &leading))
        let line: CTLine
        if (alignment == .left || alignment == .right),
           typographicWidth > rect.width,
           rect.width > 0,
           let ellipsisAttr = CFAttributedStringCreate(nil, "…" as CFString, attrs as CFDictionary),
           let truncated = CTLineCreateTruncatedLine(rawLine, Double(rect.width), .end, CTLineCreateWithAttributedString(ellipsisAttr))
        {
            line = truncated
            typographicWidth = CGFloat(CTLineGetTypographicBounds(line, &ascent, &descent, &leading))
        } else {
            line = rawLine
        }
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
        case .right:
            drawX = max(rect.minX, rect.maxX - typographicWidth)
            baselineY = rect.midY + (ascent - descent) / 2.0
        }

        ctx.saveGState()
        if alignment == .left || alignment == .right {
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
