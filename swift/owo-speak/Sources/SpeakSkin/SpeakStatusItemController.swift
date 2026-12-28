import AppKit
import CoreGraphics
import Foundation
import OwoSpeakCore

/// Pure presentation snapshot for the menu-bar `NSStatusItem`.
public struct SpeakStatusBarPresentation: Sendable, Equatable {
    public enum IndicatorKind: String, Sendable, Equatable {
        case idle
        case listening
        case meeting
    }

    public let indicator: IndicatorKind
    public let compactTimerText: String?
    public let isFunSkin: Bool
    public let reduceMotion: Bool
    public let accentColor: RGBA8Color
    public let dictationMenuTitle: String
    public let meetingMenuTitle: String
    public let openWindowMenuTitle: String

    public static func formatMMSS(elapsedMs: UInt64) -> String {
        let totalSeconds = elapsedMs / 1_000
        let minutes = totalSeconds / 60
        let seconds = totalSeconds % 60
        return String(format: "%02llu:%02llu", minutes, seconds)
    }

    public static func resolve(
        state: SpeakState,
        activeMeeting: MeetingSession?,
        skin: any SpeakSkin
    ) -> SpeakStatusBarPresentation {
        let isFun = skin.usesPixelAssets
        let isMeeting = activeMeeting != nil && state.isListening
        let isDictating = activeMeeting == nil && state.isListening
        let indicator: IndicatorKind
        let timerText: String?
        if isMeeting {
            indicator = .meeting
            if case .listening(_, let elapsedMs, _) = state {
                timerText = formatMMSS(elapsedMs: elapsedMs)
            } else {
                timerText = "00:00"
            }
        } else if isDictating {
            indicator = .listening
            timerText = nil
        } else {
            indicator = .idle
            timerText = nil
        }

        return SpeakStatusBarPresentation(
            indicator: indicator,
            compactTimerText: timerText,
            isFunSkin: isFun,
            reduceMotion: skin.reduceMotion,
            accentColor: skin.themeTokens.accent,
            dictationMenuTitle: isDictating ? "End Dictation (⌘⇧D)" : "Start Dictation (⌘⇧D)",
            meetingMenuTitle: isMeeting ? "End Meeting" : "Start Meeting",
            openWindowMenuTitle: "Open OwO Speak"
        )
    }
}

/// Top-bar `NSStatusItem` controller for `OwO Speak.app` (`LSUIElement = true`).
///
/// Left-click toggles the Variant C Pinnable Studio Window; right-click opens the minimal 4-item rescue menu.
@MainActor
public final class SpeakStatusItemController: NSObject {
    public static let pulseIntervalMs = 500
    public static let glyphSize = NSSize(width: 16, height: 16)

    private var statusItem: NSStatusItem?
    private var currentSkin: any SpeakSkin
    private var currentState: SpeakState = .idle
    private var activeMeeting: MeetingSession?
    private var pulseHigh: Bool = true
    private var pulseTimer: DispatchSourceTimer?

    public var onUIEvent: (@MainActor (SpeakInteractionEvent) -> Void)?
    public var onToggleStudioWindow: @MainActor () -> Void
    public var onOpenStudioWindow: @MainActor () -> Void
    public var onToggleDictation: @MainActor () -> Void
    public var onToggleMeeting: @MainActor () -> Void
    public var onQuit: @MainActor () -> Void

    public private(set) var currentPresentation: SpeakStatusBarPresentation
    public private(set) var currentGlyphImage: NSImage

    public init(
        skin: any SpeakSkin,
        installStatusItem: Bool = true,
        onUIEvent: (@MainActor (SpeakInteractionEvent) -> Void)? = nil,
        onToggleStudioWindow: @escaping @MainActor () -> Void = {},
        onOpenStudioWindow: @escaping @MainActor () -> Void = {},
        onToggleDictation: @escaping @MainActor () -> Void = {},
        onToggleMeeting: @escaping @MainActor () -> Void = {},
        onQuit: @escaping @MainActor () -> Void = {}
    ) {
        self.currentSkin = skin
        self.onUIEvent = onUIEvent
        self.onToggleStudioWindow = onToggleStudioWindow
        self.onOpenStudioWindow = onOpenStudioWindow
        self.onToggleDictation = onToggleDictation
        self.onToggleMeeting = onToggleMeeting
        self.onQuit = onQuit
        let initialPresentation = SpeakStatusBarPresentation.resolve(state: .idle, activeMeeting: nil, skin: skin)
        self.currentPresentation = initialPresentation
        self.currentGlyphImage = Self.renderGlyphImage(presentation: initialPresentation, pulseHigh: true)
        super.init()

        if installStatusItem {
            let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
            if let button = item.button {
                button.target = self
                button.action = #selector(handleStatusButtonClick(_:))
                button.sendAction(on: [.leftMouseUp, .rightMouseUp])
                button.imagePosition = .imageLeading
                button.toolTip = "OwO Speak"
            }
            self.statusItem = item
            renderStatusButton()
        }
    }

    deinit {
        pulseTimer?.cancel()
    }

    public func apply(state: SpeakState, activeMeeting: MeetingSession?) {
        currentState = state
        self.activeMeeting = activeMeeting
        refreshPresentation()
    }

    public func apply(skin: any SpeakSkin) {
        currentSkin = skin
        refreshPresentation()
    }

    public func remove() {
        stopPulseTimer()
        if let item = statusItem {
            NSStatusBar.system.removeStatusItem(item)
            statusItem = nil
        }
    }

    /// Triggers the primary left-click behavior (toggles the Pinnable Studio Window).
    public func triggerLeftClick() {
        onToggleStudioWindow()
    }

    /// Builds the minimal 4-item rescue menu (`Start/End Dictation (⌘⇧D)`, `Start/End Meeting`, `Open OwO Speak`, `Quit`).
    public func buildRescueMenu() -> NSMenu {
        let menu = NSMenu(title: "OwO Speak")
        menu.autoenablesItems = false

        let dictationSelector = (currentPresentation.indicator == .listening)
            ? #selector(handleMenuStopDictation(_:))
            : #selector(handleMenuStartDictation(_:))
        let dictationItem = NSMenuItem(
            title: currentPresentation.dictationMenuTitle,
            action: dictationSelector,
            keyEquivalent: ""
        )
        dictationItem.target = self
        dictationItem.isEnabled = (currentPresentation.indicator != .meeting)
        menu.addItem(dictationItem)

        let meetingSelector = (currentPresentation.indicator == .meeting)
            ? #selector(handleMenuStopMeeting(_:))
            : #selector(handleMenuStartMeeting(_:))
        let meetingItem = NSMenuItem(
            title: currentPresentation.meetingMenuTitle,
            action: meetingSelector,
            keyEquivalent: ""
        )
        meetingItem.target = self
        meetingItem.isEnabled = (currentPresentation.indicator != .listening)
        menu.addItem(meetingItem)

        let openItem = NSMenuItem(
            title: currentPresentation.openWindowMenuTitle,
            action: #selector(handleMenuOpen(_:)),
            keyEquivalent: ""
        )
        openItem.target = self
        menu.addItem(openItem)

        let quitItem = NSMenuItem(
            title: "Quit",
            action: #selector(handleMenuQuit(_:)),
            keyEquivalent: ""
        )
        quitItem.target = self
        menu.addItem(quitItem)

        return menu
    }

    /// Programmatically renders a crisp `16x16` minimalist monochrome waveform glyph for the top menu bar.
    public static func renderGlyphImage(
        presentation: SpeakStatusBarPresentation,
        pulseHigh: Bool
    ) -> NSImage {
        let size = glyphSize
        let isTemplate = (presentation.indicator == .idle)
        let image = NSImage(size: size, flipped: true) { _ in
            guard let ctx = NSGraphicsContext.current?.cgContext else { return false }
            let fg: NSColor = isTemplate ? .black : .labelColor
            ctx.setFillColor(fg.cgColor)

            // Five 2 pt strokes on whole pixels. Lower the active wave one point
            // and shorten its shoulder so the recording badge stays separate.
            let heights: [CGFloat] = isTemplate ? [4, 10, 14, 8, 4] : [4, 10, 12, 6, 4]
            let midY: CGFloat = isTemplate ? 8 : 9
            for (index, height) in heights.enumerated() {
                let rect = CGRect(x: CGFloat(1 + index * 3), y: midY - height / 2, width: 2, height: height)
                ctx.addPath(CGPath(roundedRect: rect, cornerWidth: 1, cornerHeight: 1, transform: nil))
                ctx.fillPath()
            }

            switch presentation.indicator {
            case .idle:
                break
            case .listening:
                let a = presentation.accentColor
                let dotColor = NSColor(
                    srgbRed: CGFloat(a.r) / 255.0,
                    green: CGFloat(a.g) / 255.0,
                    blue: CGFloat(a.b) / 255.0,
                    alpha: 1.0
                )
                ctx.setFillColor(dotColor.cgColor)
                ctx.fillEllipse(in: CGRect(x: 11.0, y: 1.0, width: 4.5, height: 4.5))
            case .meeting:
                let alpha: CGFloat = (presentation.reduceMotion || pulseHigh) ? 1.0 : 0.42
                let red = NSColor(srgbRed: 0.96, green: 0.25, blue: 0.25, alpha: alpha)
                ctx.setFillColor(red.cgColor)
                ctx.fillEllipse(in: CGRect(x: 10.5, y: 0.5, width: 5.0, height: 5.0))
            }
            return true
        }
        image.isTemplate = isTemplate
        return image
    }

    private func refreshPresentation() {
        let next = SpeakStatusBarPresentation.resolve(
            state: currentState,
            activeMeeting: activeMeeting,
            skin: currentSkin
        )
        currentPresentation = next
        syncPulseTimer()
        renderStatusButton()
    }

    private func syncPulseTimer() {
        guard currentPresentation.indicator == .meeting, !currentPresentation.reduceMotion else {
            stopPulseTimer()
            pulseHigh = true
            return
        }
        guard pulseTimer == nil else { return }
        pulseHigh = true
        pulseTimer = SpeakDetachedDispatch.makeMainRepeatingTimer(intervalMs: Self.pulseIntervalMs) { [weak self] in
            guard let self else { return }
            self.pulseHigh.toggle()
            self.renderStatusButton()
        }
    }

    private func stopPulseTimer() {
        pulseTimer?.cancel()
        pulseTimer = nil
    }

    private func renderStatusButton() {
        let image = Self.renderGlyphImage(presentation: currentPresentation, pulseHigh: pulseHigh)
        currentGlyphImage = image
        guard let button = statusItem?.button else { return }
        button.image = image
        if let timer = currentPresentation.compactTimerText {
            let font = NSFont.monospacedDigitSystemFont(ofSize: 12, weight: .medium)
            let attrs: [NSAttributedString.Key: Any] = [
                .font: font,
                .foregroundColor: NSColor.labelColor,
            ]
            button.attributedTitle = NSAttributedString(string: " \(timer)", attributes: attrs)
        } else {
            button.title = ""
        }
    }

    @objc private func handleStatusButtonClick(_ sender: NSStatusBarButton) {
        let event = NSApp.currentEvent
        let isRightClick = event?.type == .rightMouseUp
            || (event?.type == .leftMouseUp && event?.modifierFlags.contains(.control) == true)
        if isRightClick {
            let menu = buildRescueMenu()
            menu.popUp(positioning: nil, at: NSPoint(x: 0, y: sender.bounds.height + 4), in: sender)
        } else {
            triggerLeftClick()
        }
    }

    @objc private func handleMenuStartDictation(_ sender: Any?) {
        if let onUIEvent {
            onUIEvent(.uiStartDictation(target: "menubar:dictation"))
            return
        }
        onToggleDictation()
    }

    @objc private func handleMenuStopDictation(_ sender: Any?) {
        if let onUIEvent {
            onUIEvent(.uiStopDictation)
            return
        }
        onToggleDictation()
    }

    @objc private func handleMenuStartMeeting(_ sender: Any?) {
        if let onUIEvent {
            onUIEvent(.uiStartMeeting(title: "Local Meeting", target: "menubar:meeting"))
            return
        }
        onToggleMeeting()
    }

    @objc private func handleMenuStopMeeting(_ sender: Any?) {
        if let onUIEvent {
            onUIEvent(.uiStopMeeting)
            return
        }
        onToggleMeeting()
    }

    @objc private func handleMenuOpen(_ sender: Any?) {
        onOpenStudioWindow()
    }

    @objc private func handleMenuQuit(_ sender: Any?) {
        onQuit()
    }
}
