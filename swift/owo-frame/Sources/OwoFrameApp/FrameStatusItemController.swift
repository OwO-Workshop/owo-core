import AppKit
import CoreGraphics
import Foundation
import OwoFrameCore

/// Pure presentation snapshot for the `OwO Frame` top-bar `NSStatusItem`.
public struct FrameStatusBarPresentation: Sendable, Equatable {
    public let accessibilityTrusted: Bool
    public let hotkeyConflict: Bool
    public let connectedToOwod: Bool
    public let agentInputEnabled: Bool

    public init(
        accessibilityTrusted: Bool,
        hotkeyConflict: Bool,
        connectedToOwod: Bool,
        agentInputEnabled: Bool = false
    ) {
        self.accessibilityTrusted = accessibilityTrusted
        self.hotkeyConflict = hotkeyConflict
        self.connectedToOwod = connectedToOwod
        self.agentInputEnabled = agentInputEnabled
    }

    public var needsAlertDot: Bool {
        !accessibilityTrusted || hotkeyConflict
    }

    public var statusTitle: String {
        if !accessibilityTrusted {
            return "Accessibility Required"
        }
        if hotkeyConflict {
            return "Hotkey Conflict (Quit Rectangle Pro?)"
        }
        return "OwO Frame • Ready"
    }

    public var toolTip: String {
        if !accessibilityTrusted {
            return "OwO Frame — Accessibility Required"
        }
        if hotkeyConflict {
            return "OwO Frame — Hotkey Conflict (Quit Rectangle Pro?)"
        }
        return "OwO Frame"
    }
}

/// Native AppKit `NSStatusItem` controller for `OwO Frame.app` (`LSUIElement = true`).
///
/// Opens a clean `NSMenu` on left or right click. Uses `installStatusItem: false` in headless tests.
@MainActor
public final class FrameStatusItemController: NSObject {
    public static let glyphSize = NSSize(width: 16, height: 16)

    private var statusItem: NSStatusItem?

    public var onSnap: @MainActor (SnapZone) -> Void
    public var onToggleAgentInput: @MainActor (Bool) -> Void
    public var onGrantAccessibility: @MainActor () -> Void
    public var onRetryHotkeys: @MainActor () -> Void
    public var onQuit: @MainActor () -> Void

    public private(set) var currentPresentation: FrameStatusBarPresentation
    public private(set) var currentGlyphImage: NSImage

    public init(
        installStatusItem: Bool = true,
        accessibilityTrusted: Bool = true,
        hotkeyConflict: Bool = false,
        connectedToOwod: Bool = false,
        agentInputEnabled: Bool = false,
        onSnap: @escaping @MainActor (SnapZone) -> Void = { _ in },
        onToggleAgentInput: @escaping @MainActor (Bool) -> Void = { _ in },
        onGrantAccessibility: @escaping @MainActor () -> Void = {},
        onRetryHotkeys: @escaping @MainActor () -> Void = {},
        onQuit: @escaping @MainActor () -> Void = {}
    ) {
        self.onSnap = onSnap
        self.onToggleAgentInput = onToggleAgentInput
        self.onGrantAccessibility = onGrantAccessibility
        self.onRetryHotkeys = onRetryHotkeys
        self.onQuit = onQuit
        let initial = FrameStatusBarPresentation(
            accessibilityTrusted: accessibilityTrusted,
            hotkeyConflict: hotkeyConflict,
            connectedToOwod: connectedToOwod,
            agentInputEnabled: agentInputEnabled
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
            }
            self.statusItem = item
            renderStatusButton()
        }
    }

    public func apply(
        accessibilityTrusted: Bool,
        hotkeyConflict: Bool,
        connectedToOwod: Bool,
        agentInputEnabled: Bool? = nil
    ) {
        currentPresentation = FrameStatusBarPresentation(
            accessibilityTrusted: accessibilityTrusted,
            hotkeyConflict: hotkeyConflict,
            connectedToOwod: connectedToOwod,
            agentInputEnabled: agentInputEnabled ?? currentPresentation.agentInputEnabled
        )
        renderStatusButton()
    }

    public func remove() {
        if let item = statusItem {
            NSStatusBar.system.removeStatusItem(item)
            statusItem = nil
        }
    }

    // MARK: - Testable Action Triggers

    public func triggerSnap(_ zone: SnapZone) {
        onSnap(zone)
    }

    public func triggerToggleAgentInput() {
        onToggleAgentInput(!currentPresentation.agentInputEnabled)
    }

    public func triggerGrantAccessibility() {
        onGrantAccessibility()
    }

    public func triggerRetryHotkeys() {
        onRetryHotkeys()
    }

    public func triggerQuit() {
        onQuit()
    }

    /// Builds the `NSMenu` displayed on left or right click.
    public func buildMenu() -> NSMenu {
        let menu = NSMenu(title: "OwO Frame")
        menu.autoenablesItems = false

        let statusItem = NSMenuItem(title: currentPresentation.statusTitle, action: nil, keyEquivalent: "")
        statusItem.isEnabled = false
        menu.addItem(statusItem)

        if !currentPresentation.accessibilityTrusted {
            let grantItem = NSMenuItem(
                title: "Grant Accessibility…",
                action: #selector(handleGrantAccessibility(_:)),
                keyEquivalent: ""
            )
            grantItem.target = self
            menu.addItem(grantItem)
        }

        if currentPresentation.hotkeyConflict {
            let retryItem = NSMenuItem(
                title: "Retry Hotkeys",
                action: #selector(handleRetryHotkeys(_:)),
                keyEquivalent: ""
            )
            retryItem.target = self
            menu.addItem(retryItem)
        }

        menu.addItem(.separator())

        let snapEntries: [(zone: SnapZone, title: String, key: String)] = [
            (.left, "Left Half", String(UnicodeScalar(NSLeftArrowFunctionKey)!)),
            (.right, "Right Half", String(UnicodeScalar(NSRightArrowFunctionKey)!)),
            (.maximize, "Maximize", "\r"),
            (.top, "Top Half", String(UnicodeScalar(NSUpArrowFunctionKey)!)),
            (.bottom, "Bottom Half", String(UnicodeScalar(NSDownArrowFunctionKey)!)),
        ]
        for entry in snapEntries {
            let item = NSMenuItem(
                title: entry.title,
                action: #selector(handleSnapMenuItem(_:)),
                keyEquivalent: entry.key
            )
            item.keyEquivalentModifierMask = [.control, .option]
            item.representedObject = entry.zone.rawValue
            item.target = self
            menu.addItem(item)
        }

        menu.addItem(.separator())

        let agentInputItem = NSMenuItem(
            title: "Allow Agent Input",
            action: #selector(handleToggleAgentInput(_:)),
            keyEquivalent: ""
        )
        agentInputItem.state = currentPresentation.agentInputEnabled ? .on : .off
        agentInputItem.target = self
        menu.addItem(agentInputItem)

        menu.addItem(.separator())

        let quitItem = NSMenuItem(
            title: "Quit OwO Frame",
            action: #selector(handleQuit(_:)),
            keyEquivalent: "q"
        )
        quitItem.target = self
        menu.addItem(quitItem)

        return menu
    }

    /// Renders a crisp `16x16` monochrome template window-frame icon (`isTemplate = true` when healthy;
    /// subtle amber alert dot when Accessibility is missing or a hotkey conflict is detected).
    public static func renderGlyphImage(presentation: FrameStatusBarPresentation) -> NSImage {
        let isTemplate = !presentation.needsAlertDot
        let image = NSImage(size: glyphSize, flipped: true) { _ in
            guard let ctx = NSGraphicsContext.current?.cgContext else { return false }

            let fg: NSColor = isTemplate ? .black : .labelColor
            ctx.setStrokeColor(fg.cgColor)
            ctx.setFillColor(fg.cgColor)

            // Outer window frame.
            let frameRect = CGRect(x: 1.5, y: 2.5, width: 13.0, height: 11.0)
            let framePath = CGPath(roundedRect: frameRect, cornerWidth: 2.0, cornerHeight: 2.0, transform: nil)
            ctx.setLineWidth(1.3)
            ctx.addPath(framePath)
            ctx.strokePath()

            // Titlebar divider + vertical split pane indicator.
            ctx.setLineWidth(1.1)
            ctx.move(to: CGPoint(x: 1.8, y: 5.5))
            ctx.addLine(to: CGPoint(x: 14.2, y: 5.5))
            ctx.move(to: CGPoint(x: 8.0, y: 5.5))
            ctx.addLine(to: CGPoint(x: 8.0, y: 13.2))
            ctx.strokePath()

            // Subtle filled left pane accent.
            let leftPane = CGRect(x: 2.6, y: 6.6, width: 4.3, height: 5.8)
            let leftPath = CGPath(roundedRect: leftPane, cornerWidth: 0.6, cornerHeight: 0.6, transform: nil)
            ctx.addPath(leftPath)
            ctx.fillPath()

            if presentation.needsAlertDot {
                let amber = NSColor(srgbRed: 0.95, green: 0.64, blue: 0.14, alpha: 1.0)
                ctx.setFillColor(amber.cgColor)
                ctx.fillEllipse(in: CGRect(x: 11.2, y: 0.8, width: 4.2, height: 4.2))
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
        button.toolTip = currentPresentation.toolTip
    }

    @objc private func handleStatusButtonClick(_ sender: NSStatusBarButton) {
        let menu = buildMenu()
        menu.popUp(positioning: nil, at: NSPoint(x: 0, y: sender.bounds.height + 4), in: sender)
    }

    @objc private func handleSnapMenuItem(_ sender: NSMenuItem) {
        guard let raw = sender.representedObject as? String,
              let zone = SnapZone(rawValue: raw)
        else { return }
        triggerSnap(zone)
    }

    @objc private func handleToggleAgentInput(_ sender: Any?) {
        triggerToggleAgentInput()
    }

    @objc private func handleGrantAccessibility(_ sender: Any?) {
        triggerGrantAccessibility()
    }

    @objc private func handleRetryHotkeys(_ sender: Any?) {
        triggerRetryHotkeys()
    }

    @objc private func handleQuit(_ sender: Any?) {
        triggerQuit()
    }
}
