import AppKit
import CoreGraphics
import Foundation

/// Pure presentation snapshot for the `OwO Macros` top-bar `NSStatusItem`.
public struct MacrosStatusBarPresentation: Sendable, Equatable {
    public enum IndicatorKind: String, Sendable, Equatable {
        case idle
        case paused
        case wootingConnected
        case recording
    }

    public let indicator: IndicatorKind
    public let isPaused: Bool
    public let openWindowMenuTitle: String
    public let pauseMenuTitle: String

    public static func resolve(
        isPaused: Bool,
        isRecording: Bool,
        wootingConnected: Bool
    ) -> MacrosStatusBarPresentation {
        let indicator: IndicatorKind
        if isRecording {
            indicator = .recording
        } else if isPaused {
            indicator = .paused
        } else if wootingConnected {
            indicator = .wootingConnected
        } else {
            indicator = .idle
        }
        return MacrosStatusBarPresentation(
            indicator: indicator,
            isPaused: isPaused,
            openWindowMenuTitle: "Open OwO Macros",
            pauseMenuTitle: isPaused ? "Resume Macros" : "Pause Macros"
        )
    }
}

/// Top-bar `NSStatusItem` controller for `OwO Macros.app` (`LSUIElement = true`).
///
/// Renders a crisp `16x16` monochrome template keypad glyph (with a subtle status dot when
/// recording a keybind or when a Wooting UwU keypad is connected). Left-click toggles the
/// Studio Window; right-click opens the minimal 3-item menu (`Open OwO Macros`,
/// `Pause / Resume Macros`, `Quit`).
@MainActor
public final class MacrosStatusItemController: NSObject {
    public static let glyphSize = NSSize(width: 16, height: 16)

    private var statusItem: NSStatusItem?

    public var onToggleStudioWindow: @MainActor () -> Void
    public var onOpenStudioWindow: @MainActor () -> Void
    public var onTogglePause: @MainActor () -> Void
    public var onQuit: @MainActor () -> Void

    public private(set) var currentPresentation: MacrosStatusBarPresentation
    public private(set) var currentGlyphImage: NSImage

    public init(
        installStatusItem: Bool = true,
        onToggleStudioWindow: @escaping @MainActor () -> Void = {},
        onOpenStudioWindow: @escaping @MainActor () -> Void = {},
        onTogglePause: @escaping @MainActor () -> Void = {},
        onQuit: @escaping @MainActor () -> Void = {}
    ) {
        self.onToggleStudioWindow = onToggleStudioWindow
        self.onOpenStudioWindow = onOpenStudioWindow
        self.onTogglePause = onTogglePause
        self.onQuit = onQuit
        let initial = MacrosStatusBarPresentation.resolve(
            isPaused: false,
            isRecording: false,
            wootingConnected: false
        )
        self.currentPresentation = initial
        self.currentGlyphImage = Self.renderGlyphImage(presentation: initial)
        super.init()

        if installStatusItem {
            let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
            if let button = item.button {
                button.target = self
                button.action = #selector(handleStatusButtonClick(_:))
                button.sendAction(on: [.leftMouseUp, .rightMouseUp])
                button.toolTip = "OwO Macros"
            }
            self.statusItem = item
            renderStatusButton()
        }
    }

    public func apply(isPaused: Bool, isRecording: Bool, wootingConnected: Bool) {
        let next = MacrosStatusBarPresentation.resolve(
            isPaused: isPaused,
            isRecording: isRecording,
            wootingConnected: wootingConnected
        )
        currentPresentation = next
        renderStatusButton()
    }

    public func remove() {
        if let item = statusItem {
            NSStatusBar.system.removeStatusItem(item)
            statusItem = nil
        }
    }

    /// Triggers the primary left-click behavior (toggles the Studio Window).
    public func triggerLeftClick() {
        onToggleStudioWindow()
    }

    /// Builds the minimal 3-item menu (`Open OwO Macros`, `Pause/Resume Macros`, `Quit`).
    public func buildMenu() -> NSMenu {
        let menu = NSMenu(title: "OwO Macros")
        menu.autoenablesItems = false

        let openItem = NSMenuItem(
            title: currentPresentation.openWindowMenuTitle,
            action: #selector(handleMenuOpen(_:)),
            keyEquivalent: ""
        )
        openItem.target = self
        menu.addItem(openItem)

        let pauseItem = NSMenuItem(
            title: currentPresentation.pauseMenuTitle,
            action: #selector(handleMenuTogglePause(_:)),
            keyEquivalent: ""
        )
        pauseItem.target = self
        menu.addItem(pauseItem)

        let quitItem = NSMenuItem(
            title: "Quit",
            action: #selector(handleMenuQuit(_:)),
            keyEquivalent: ""
        )
        quitItem.target = self
        menu.addItem(quitItem)

        return menu
    }

    /// Renders a crisp `16x16` keypad silhouette (3 primary keys + bottom-left menu key).
    /// Uses monochrome template mode when idle/paused and adds a subtle dot when recording or UwU connected.
    public static func renderGlyphImage(presentation: MacrosStatusBarPresentation) -> NSImage {
        let isTemplate = (presentation.indicator == .idle || presentation.indicator == .paused)
        let image = NSImage(size: glyphSize, flipped: true) { _ in
            guard let ctx = NSGraphicsContext.current?.cgContext else { return false }

            let alpha: CGFloat = (presentation.indicator == .paused) ? 0.55 : 1.0
            let fg: NSColor = isTemplate
                ? NSColor.black.withAlphaComponent(alpha)
                : NSColor.labelColor.withAlphaComponent(alpha)

            // Outer keypad housing outline.
            let frameRect = CGRect(x: 1.25, y: 2.75, width: 13.5, height: 10.5)
            let framePath = CGPath(roundedRect: frameRect, cornerWidth: 2.2, cornerHeight: 2.2, transform: nil)
            ctx.setStrokeColor(fg.cgColor)
            ctx.setLineWidth(1.3)
            ctx.addPath(framePath)
            ctx.strokePath()

            // Three main keypad switches (matching Wooting UwU 3-key top row) + bottom-left menu key.
            ctx.setFillColor(fg.cgColor)
            let keys: [CGRect] = [
                CGRect(x: 3.1, y: 4.8, width: 2.6, height: 3.6),
                CGRect(x: 6.7, y: 4.8, width: 2.6, height: 3.6),
                CGRect(x: 10.3, y: 4.8, width: 2.6, height: 3.6),
                CGRect(x: 3.1, y: 9.6, width: 3.6, height: 1.7),
            ]
            for rect in keys {
                let path = CGPath(roundedRect: rect, cornerWidth: 0.7, cornerHeight: 0.7, transform: nil)
                ctx.addPath(path)
                ctx.fillPath()
            }

            switch presentation.indicator {
            case .idle, .paused:
                break
            case .recording:
                let dotColor = NSColor(srgbRed: 0.96, green: 0.34, blue: 0.28, alpha: 1.0)
                ctx.setFillColor(dotColor.cgColor)
                ctx.fillEllipse(in: CGRect(x: 11.0, y: 0.8, width: 4.4, height: 4.4))
            case .wootingConnected:
                let dotColor = NSColor(srgbRed: 0.30, green: 0.84, blue: 0.58, alpha: 1.0)
                ctx.setFillColor(dotColor.cgColor)
                ctx.fillEllipse(in: CGRect(x: 11.4, y: 1.0, width: 3.8, height: 3.8))
            }
            return true
        }
        image.isTemplate = isTemplate
        return image
    }

    private func renderStatusButton() {
        let image = Self.renderGlyphImage(presentation: currentPresentation)
        currentGlyphImage = image
        guard let button = statusItem?.button else { return }
        button.image = image
        button.toolTip = currentPresentation.isPaused ? "OwO Macros (Paused)" : "OwO Macros"
    }

    @objc private func handleStatusButtonClick(_ sender: NSStatusBarButton) {
        let event = NSApp.currentEvent
        let isRightClick = event?.type == .rightMouseUp
            || (event?.type == .leftMouseUp && event?.modifierFlags.contains(.control) == true)
        if isRightClick {
            let menu = buildMenu()
            menu.popUp(positioning: nil, at: NSPoint(x: 0, y: sender.bounds.height + 4), in: sender)
        } else {
            triggerLeftClick()
        }
    }

    @objc private func handleMenuOpen(_ sender: Any?) {
        onOpenStudioWindow()
    }

    @objc private func handleMenuTogglePause(_ sender: Any?) {
        onTogglePause()
    }

    @objc private func handleMenuQuit(_ sender: Any?) {
        onQuit()
    }
}
