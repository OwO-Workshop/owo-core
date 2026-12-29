import AppKit
import Foundation
import OwoCtlSwift
import OwoMacros

/// Exact Variant C Pinnable Studio Window layout matching `OwO Speak` (`660x462`, `172px` left rail).
public struct MacrosStudioLayout: Sendable, Equatable {
    public let width: CGFloat = 660
    public let height: CGFloat = 462
    public let leftRailWidth: CGFloat = 172
    public let topHeaderHeight: CGFloat = 42

    public init() {}

    public var leftRail: CGRect { CGRect(x: 0, y: 0, width: leftRailWidth, height: height) }
    public var topHeader: CGRect { CGRect(x: leftRailWidth, y: 0, width: width - leftRailWidth, height: topHeaderHeight) }
    public var contentPane: CGRect {
        CGRect(x: leftRailWidth, y: topHeaderHeight, width: width - leftRailWidth, height: height - topHeaderHeight)
    }
    public var brandHeader: CGRect { CGRect(x: 14, y: 14, width: leftRailWidth - 28, height: 38) }

    public var navItems: [CGRect] {
        (0..<MacrosPanelTab.allCases.count).map { idx in
            CGRect(x: 10, y: 68 + CGFloat(idx) * 34, width: leftRailWidth - 20, height: 30)
        }
    }

    public var dockRecordButton: CGRect { CGRect(x: 12, y: height - 76, width: leftRailWidth - 24, height: 30) }
    public var dockPauseButton: CGRect { CGRect(x: 12, y: height - 40, width: leftRailWidth - 24, height: 30) }

    public var pinButton: CGRect { CGRect(x: width - 92, y: 8, width: 54, height: 26) }
    public var closeButton: CGRect { CGRect(x: width - 32, y: 8, width: 24, height: 26) }
}

@MainActor
private final class MacrosStudioPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
}

@MainActor
private final class FlippedMacrosView: NSView {
    override var isFlipped: Bool { true }
}

private final class StudioFieldCell: NSTextFieldCell {
    override func drawingRect(forBounds rect: NSRect) -> NSRect {
        super.drawingRect(forBounds: rect.insetBy(dx: 5, dy: 4))
    }
}

/// Thin AppKit diff-and-render adapter for Variant C — Minimal Pinnable Studio Window
/// (`660x462`, `172px` left rail). Pure AppKit, zero SwiftUI, zero WebViews, zero network calls.
@MainActor
public final class MacrosStudioWindowController: NSObject, NSWindowDelegate, NSTextFieldDelegate, NSTextViewDelegate {
    public let layout: MacrosStudioLayout
    public let store: MacrosStudioStore

    private let panel: MacrosStudioPanel
    private let panelVisibleOverride: (@MainActor () -> Bool)?
    private let appActiveOverride: (@MainActor () -> Bool)?
    private let rootView: FlippedMacrosView
    private let leftRailView: FlippedMacrosView
    private let dividerView: NSView
    private let topHeaderView: FlippedMacrosView
    private let headerDividerView: NSView
    private let contentHostView: FlippedMacrosView

    private let brandTitleLabel: NSTextField
    private let syncBadgeLabel: NSTextField
    private var navButtons: [MacrosPanelTab: NSButton] = [:]
    private let dockRecordButton: NSButton
    private let dockPauseButton: NSButton

    private let headerTitleLabel: NSTextField
    private let headerFeedbackLabel: NSTextField
    private let pinButton: NSButton
    private let closeButton: NSButton

    // Macros tab sub-containers so list/banner updates never tear down live editor inputs.
    private var macrosListHost: FlippedMacrosView?
    private var macrosEditorHost: FlippedMacrosView?
    private var addNameField: NSTextField?
    private var addRecordButton: NSButton?
    private var addGesturePopup: NSPopUpButton?
    private var addActionTargetField: NSTextField?
    private var addShellCwdField: NSTextField?
    private var addShellScriptView: NSTextView?
    private var lastKeyReadoutLabel: NSTextField?

    private var lastState: MacrosStudioRenderState?
    private var isSyncingControls = false

    public var windowFrame: NSRect { panel.frame }
    public var windowLevel: NSWindow.Level { panel.level }
    public var isVisible: Bool { store.renderState.chrome.isVisible }
    public var hidesOnDeactivate: Bool { panel.hidesOnDeactivate }
    public var currentTheme: MacrosBiomePalette { store.renderState.chrome.theme }
    public var effectiveAppearanceName: NSAppearance.Name? { panel.appearance?.name }

    public init(
        store: MacrosStudioStore,
        layout: MacrosStudioLayout = MacrosStudioLayout(),
        isPanelVisible: (@MainActor () -> Bool)? = nil,
        isAppActive: (@MainActor () -> Bool)? = nil
    ) {
        self.store = store
        self.layout = layout
        self.panelVisibleOverride = isPanelVisible
        self.appActiveOverride = isAppActive

        let initialChrome = store.renderState.chrome
        let contentRect = NSRect(x: 0, y: 0, width: layout.width, height: layout.height)
        let panel = MacrosStudioPanel(
            contentRect: contentRect,
            styleMask: [.borderless],
            backing: .buffered,
            defer: true
        )
        panel.level = initialChrome.windowLevel
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = true
        panel.isMovableByWindowBackground = true
        panel.isReleasedWhenClosed = false
        panel.hidesOnDeactivate = false
        panel.appearance = NSAppearance(named: initialChrome.isLightAppearance ? .aqua : .darkAqua)
        panel.collectionBehavior = [.moveToActiveSpace, .fullScreenAuxiliary]

        let rootView = FlippedMacrosView(frame: contentRect)
        rootView.wantsLayer = true
        rootView.layer?.masksToBounds = true

        let leftRailView = FlippedMacrosView(frame: layout.leftRail)
        leftRailView.wantsLayer = true

        let dividerView = NSView(frame: NSRect(x: layout.leftRailWidth, y: 0, width: 1, height: layout.height))
        dividerView.wantsLayer = true

        let topHeaderView = FlippedMacrosView(frame: layout.topHeader)
        topHeaderView.wantsLayer = true

        let headerDividerView = NSView(
            frame: NSRect(x: layout.topHeader.minX, y: layout.topHeaderHeight - 1, width: layout.topHeader.width, height: 1)
        )
        headerDividerView.wantsLayer = true

        let contentHostView = FlippedMacrosView(frame: layout.contentPane)
        contentHostView.wantsLayer = true

        let brandTitleLabel = Self.makeLabel(frame: NSRect(x: 14, y: 14, width: layout.leftRailWidth - 28, height: 19))
        let syncBadgeLabel = Self.makeLabel(frame: NSRect(x: 14, y: 35, width: layout.leftRailWidth - 28, height: 15))
        let dockRecordButton = Self.makeButton(title: initialChrome.dockRecordTitle, frame: layout.dockRecordButton)
        let dockPauseButton = Self.makeButton(title: initialChrome.dockPauseTitle, frame: layout.dockPauseButton)

        let headerTitleLabel = Self.makeLabel(frame: NSRect(x: 16, y: 11, width: 150, height: 20))
        let headerFeedbackLabel = Self.makeLabel(
            frame: NSRect(x: 170, y: 12, width: max(40, layout.pinButton.minX - layout.topHeader.minX - 178), height: 18)
        )
        headerFeedbackLabel.alignment = .right

        let pinButton = Self.makeButton(
            title: initialChrome.pinButtonTitle,
            frame: NSRect(
                x: layout.pinButton.minX - layout.topHeader.minX,
                y: layout.pinButton.minY,
                width: layout.pinButton.width,
                height: layout.pinButton.height
            )
        )
        let closeButton = Self.makeButton(
            title: "×",
            frame: NSRect(
                x: layout.closeButton.minX - layout.topHeader.minX,
                y: layout.closeButton.minY,
                width: layout.closeButton.width,
                height: layout.closeButton.height
            )
        )

        self.panel = panel
        self.rootView = rootView
        self.leftRailView = leftRailView
        self.dividerView = dividerView
        self.topHeaderView = topHeaderView
        self.headerDividerView = headerDividerView
        self.contentHostView = contentHostView
        self.brandTitleLabel = brandTitleLabel
        self.syncBadgeLabel = syncBadgeLabel
        self.dockRecordButton = dockRecordButton
        self.dockPauseButton = dockPauseButton
        self.headerTitleLabel = headerTitleLabel
        self.headerFeedbackLabel = headerFeedbackLabel
        self.pinButton = pinButton
        self.closeButton = closeButton

        super.init()

        panel.delegate = self

        leftRailView.addSubview(brandTitleLabel)
        leftRailView.addSubview(syncBadgeLabel)

        for (idx, tab) in MacrosStudioStore.navigationOrder.enumerated() {
            let btn = Self.makeButton(title: "  \(tab.title)", frame: layout.navItems[idx])
            btn.alignment = .left
            btn.tag = idx
            btn.target = self
            btn.action = #selector(handleNavTap(_:))
            leftRailView.addSubview(btn)
            navButtons[tab] = btn
        }

        dockRecordButton.target = self
        dockRecordButton.action = #selector(handleDockRecordTap(_:))
        dockPauseButton.target = self
        dockPauseButton.action = #selector(handleDockPauseTap(_:))
        leftRailView.addSubview(dockRecordButton)
        leftRailView.addSubview(dockPauseButton)

        pinButton.target = self
        pinButton.action = #selector(handlePinTap(_:))
        closeButton.target = self
        closeButton.action = #selector(handleCloseTap(_:))
        topHeaderView.addSubview(headerTitleLabel)
        topHeaderView.addSubview(headerFeedbackLabel)
        topHeaderView.addSubview(pinButton)
        topHeaderView.addSubview(closeButton)

        rootView.addSubview(leftRailView)
        rootView.addSubview(topHeaderView)
        rootView.addSubview(contentHostView)
        rootView.addSubview(dividerView)
        rootView.addSubview(headerDividerView)
        panel.contentView = rootView

        if let visible = (NSScreen.main ?? NSScreen.screens.first)?.visibleFrame {
            let x = (visible.midX - layout.width / 2.0).rounded()
            let y = (visible.midY - layout.height / 2.0).rounded()
            panel.setFrameOrigin(NSPoint(x: x, y: y))
        }

        store.onRenderStateChanged = { [weak self] next in
            self?.render(next: next)
        }
        render(next: store.renderState, forceRebuild: true)
    }

    public func open(tab: MacrosPanelTab? = nil, activateApp: Bool = true) {
        if let tab {
            store.selectTab(tab)
        }
        store.setVisible(true)
        if activateApp {
            NSApp?.activate(ignoringOtherApps: true)
        }
        panel.makeKeyAndOrderFront(nil)
    }

    public func close() {
        store.setVisible(false)
        panel.orderOut(nil)
    }

    public func windowWillClose(_ notification: Notification) {
        if store.renderState.chrome.isVisible {
            store.setVisible(false)
        }
    }

    public func toggle(activateApp: Bool = true) {
        let panelVisible = panelVisibleOverride?() ?? panel.isVisible
        let appActive = appActiveOverride?() ?? (NSApp?.isActive ?? false)
        if panelVisible && (appActive || store.renderState.chrome.isPinned) {
            close()
        } else {
            open(tab: nil, activateApp: activateApp)
        }
    }

    @discardableResult
    public func togglePin() -> NSWindow.Level {
        store.togglePin()
    }

    public func applyTheme(biome: String?) {
        store.applyTheme(biome: biome)
    }

    // MARK: - Diff & Render

    private func render(next: MacrosStudioRenderState, forceRebuild: Bool = false) {
        let prev = lastState
        lastState = next
        let theme = next.chrome.theme

        if forceRebuild || prev?.chrome != next.chrome {
            renderChrome(next.chrome)
        }

        let tabChanged = forceRebuild || prev?.chrome.selectedTab != next.chrome.selectedTab
        let themeChanged = forceRebuild || prev?.chrome.theme != theme

        switch next.chrome.selectedTab {
        case .macros:
            renderMacrosTab(next: next.macrosTab, prev: prev?.macrosTab, theme: theme, tabChanged: tabChanged, themeChanged: themeChanged)
        case .keypad:
            renderKeypadTab(next: next.keypadTab, prev: prev?.keypadTab, theme: theme, tabChanged: tabChanged, themeChanged: themeChanged)
        case .settings:
            renderSettingsTab(next: next.settingsTab, prev: prev?.settingsTab, theme: theme, tabChanged: tabChanged, themeChanged: themeChanged)
        }
    }

    private func renderChrome(_ chrome: MacrosStudioChromeState) {
        let theme = chrome.theme
        let pixelChrome = theme.usesPixelChrome
        let borderW = CGFloat(theme.borderPx)
        let controlRadius = theme.controlCornerRadius

        panel.level = chrome.windowLevel
        panel.appearance = NSAppearance(named: chrome.isLightAppearance ? .aqua : .darkAqua)

        rootView.layer?.backgroundColor = theme.bg.cgColor
        rootView.layer?.cornerRadius = theme.windowCornerRadius
        rootView.layer?.borderWidth = borderW
        rootView.layer?.borderColor = theme.border.cgColor

        leftRailView.layer?.backgroundColor = theme.panel.cgColor
        topHeaderView.layer?.backgroundColor = theme.panel.cgColor
        contentHostView.layer?.backgroundColor = theme.bg.cgColor
        dividerView.layer?.backgroundColor = theme.border.cgColor
        headerDividerView.layer?.backgroundColor = theme.border.cgColor

        brandTitleLabel.stringValue = chrome.brandTitle
        brandTitleLabel.font = Self.uiFont(size: 14, monospace: pixelChrome, weight: .semibold)
        brandTitleLabel.textColor = theme.text.nsColor

        syncBadgeLabel.stringValue = chrome.syncBadgeText
        syncBadgeLabel.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium)
        switch chrome.syncBadgeTone {
        case .paused: syncBadgeLabel.textColor = theme.warn.nsColor
        case .synced: syncBadgeLabel.textColor = theme.ok.nsColor
        case .standalone: syncBadgeLabel.textColor = theme.muted.nsColor
        }

        for item in chrome.navItems {
            guard let btn = navButtons[item.tab] else { continue }
            Self.styleButton(
                btn,
                fill: item.isActive ? theme.panel2.nsColor : .clear,
                border: item.isActive ? theme.borderHi.nsColor : .clear,
                borderWidth: item.isActive ? borderW : 0,
                textColor: item.isActive ? theme.text.nsColor : theme.muted.nsColor,
                font: Self.uiFont(size: 12.5, monospace: pixelChrome, weight: item.isActive ? .semibold : .regular),
                cornerRadius: controlRadius
            )
        }

        dockRecordButton.title = chrome.dockRecordTitle
        Self.styleButton(
            dockRecordButton,
            fill: chrome.isDockRecordActive ? theme.accent.nsColor : theme.panel2.nsColor,
            border: chrome.isDockRecordActive ? theme.accent.nsColor : theme.border.nsColor,
            borderWidth: borderW,
            textColor: chrome.isDockRecordActive ? theme.accentInk.nsColor : theme.text.nsColor,
            font: Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .semibold),
            cornerRadius: controlRadius
        )

        dockPauseButton.title = chrome.dockPauseTitle
        Self.styleButton(
            dockPauseButton,
            fill: chrome.isDockPauseActive ? theme.err.nsColor : theme.panel2.nsColor,
            border: chrome.isDockPauseActive ? theme.err.nsColor : theme.border.nsColor,
            borderWidth: borderW,
            textColor: chrome.isDockPauseActive ? theme.err.contrastingInk.nsColor : theme.text.nsColor,
            font: Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .semibold),
            cornerRadius: controlRadius
        )

        headerTitleLabel.stringValue = chrome.headerTitle
        headerTitleLabel.font = Self.uiFont(size: 13.5, monospace: pixelChrome, weight: .semibold)
        headerTitleLabel.textColor = theme.text.nsColor

        headerFeedbackLabel.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .regular)
        headerFeedbackLabel.stringValue = chrome.feedbackText
        switch chrome.feedbackTone {
        case .error:
            headerFeedbackLabel.textColor = theme.labelInk(theme.err, on: theme.panel).nsColor
        case .ok:
            headerFeedbackLabel.textColor = theme.ok.nsColor
        case .none:
            headerFeedbackLabel.textColor = theme.muted.nsColor
        }

        pinButton.title = chrome.pinButtonTitle
        Self.styleButton(
            pinButton,
            fill: chrome.isPinned ? theme.accent.nsColor : theme.panel2.nsColor,
            border: chrome.isPinned ? theme.accent.nsColor : theme.border.nsColor,
            borderWidth: borderW,
            textColor: chrome.isPinned ? theme.accentInk.nsColor : theme.text.nsColor,
            font: Self.uiFont(size: 11, monospace: pixelChrome, weight: chrome.isPinned ? .semibold : .regular),
            cornerRadius: controlRadius
        )
        Self.styleButton(
            closeButton,
            fill: theme.panel2.nsColor,
            border: theme.border.nsColor,
            borderWidth: borderW,
            textColor: theme.labelInk(theme.muted, on: theme.panel2).nsColor,
            font: Self.uiFont(size: 13, monospace: pixelChrome, weight: .semibold),
            cornerRadius: controlRadius
        )
    }

    private func clearContentHost() {
        isSyncingControls = true
        defer { isSyncingControls = false }
        macrosListHost = nil
        macrosEditorHost = nil
        addNameField = nil
        addRecordButton = nil
        addGesturePopup = nil
        addActionTargetField = nil
        addShellCwdField = nil
        addShellScriptView = nil
        lastKeyReadoutLabel = nil
        for subview in contentHostView.subviews {
            subview.removeFromSuperview()
        }
    }

    // MARK: - Tab 1: Macros

    private func renderMacrosTab(
        next: MacrosTabRenderState,
        prev: MacrosTabRenderState?,
        theme: MacrosBiomePalette,
        tabChanged: Bool,
        themeChanged: Bool
    ) {
        let paneW = contentHostView.bounds.width
        let paneH = contentHostView.bounds.height
        let addBarHeight: CGFloat = next.editor.showsShellScriptEditor ? 168 : 80
        let listHostFrame = NSRect(x: 0, y: 0, width: paneW, height: max(60, paneH - addBarHeight - 8))
        let editorHostFrame = NSRect(x: 0, y: paneH - addBarHeight - 8, width: paneW, height: addBarHeight + 8)

        let listHost: FlippedMacrosView
        let editorHost: FlippedMacrosView
        if tabChanged || macrosListHost == nil || macrosEditorHost == nil {
            clearContentHost()
            let lh = FlippedMacrosView(frame: listHostFrame)
            let eh = FlippedMacrosView(frame: editorHostFrame)
            contentHostView.addSubview(lh)
            contentHostView.addSubview(eh)
            macrosListHost = lh
            macrosEditorHost = eh
            listHost = lh
            editorHost = eh
        } else {
            listHost = macrosListHost!
            editorHost = macrosEditorHost!
            listHost.frame = listHostFrame
            editorHost.frame = editorHostFrame
        }

        let needsListRebuild = tabChanged
            || themeChanged
            || prev?.permissionBanner != next.permissionBanner
            || prev?.rows != next.rows
            || prev?.emptyMessage != next.emptyMessage
            || prev?.editor.showsShellScriptEditor != next.editor.showsShellScriptEditor

        if needsListRebuild {
            rebuildMacrosList(in: listHost, state: next, theme: theme)
        }

        let editorStructureChanged = tabChanged
            || themeChanged
            || prev?.editor.mode != next.editor.mode
            || prev?.editor.draftActionKind != next.editor.draftActionKind

        if editorStructureChanged {
            rebuildMacrosEditor(in: editorHost, editor: next.editor, theme: theme)
        } else if prev?.editor != next.editor {
            updateMacrosEditorInPlace(editor: next.editor, theme: theme)
        }
    }

    private func rebuildMacrosList(
        in host: FlippedMacrosView,
        state: MacrosTabRenderState,
        theme: MacrosBiomePalette
    ) {
        for subview in host.subviews {
            subview.removeFromSuperview()
        }

        let paneW = host.bounds.width
        let paneH = host.bounds.height
        let rowW = paneW - 28
        let pixelChrome = theme.usesPixelChrome
        let borderW = CGFloat(theme.borderPx)
        let radius = theme.controlCornerRadius
        var listTopY: CGFloat = 10

        if let bannerState = state.permissionBanner {
            let bannerH: CGFloat = 42
            let banner = FlippedMacrosView(frame: NSRect(x: 14, y: 10, width: rowW, height: bannerH))
            banner.wantsLayer = true
            banner.layer?.backgroundColor = theme.panel2.cgColor
            banner.layer?.cornerRadius = radius
            banner.layer?.borderWidth = borderW
            banner.layer?.borderColor = theme.warn.cgColor

            let dot = NSView(frame: NSRect(x: 10, y: 16, width: 9, height: 9))
            dot.wantsLayer = true
            dot.layer?.cornerRadius = pixelChrome ? 0 : 4.5
            dot.layer?.backgroundColor = theme.warn.cgColor
            banner.addSubview(dot)

            let buttonsWidth: CGFloat = bannerState.showRelaunchButton ? 154 : (bannerState.showAllowButton ? 140 : 80)
            let bannerText = Self.makeLabel(frame: NSRect(x: 24, y: 12, width: max(80, rowW - buttonsWidth - 32), height: 18))
            bannerText.stringValue = bannerState.summaryText
            bannerText.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .semibold)
            bannerText.textColor = theme.text.nsColor
            bannerText.lineBreakMode = .byTruncatingTail
            banner.addSubview(bannerText)

            if bannerState.showRelaunchButton {
                let relaunchBtn = Self.makeButton(title: "Relaunch", frame: NSRect(x: rowW - 148, y: 8, width: 68, height: 26))
                relaunchBtn.target = self
                relaunchBtn.action = #selector(handleRelaunchAppTap(_:))
                Self.styleButton(
                    relaunchBtn,
                    fill: theme.accent.nsColor,
                    border: theme.accent.nsColor,
                    borderWidth: borderW,
                    textColor: theme.accentInk.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .semibold),
                    cornerRadius: radius
                )
                banner.addSubview(relaunchBtn)
            } else if bannerState.showAllowButton {
                let allowBtn = Self.makeButton(title: "Allow", frame: NSRect(x: rowW - 134, y: 8, width: 54, height: 26))
                allowBtn.identifier = NSUserInterfaceItemIdentifier(bannerState.primaryPermissionId.rawValue)
                allowBtn.target = self
                allowBtn.action = #selector(handlePermissionAllowTap(_:))
                Self.styleButton(
                    allowBtn,
                    fill: theme.accent.nsColor,
                    border: theme.accent.nsColor,
                    borderWidth: borderW,
                    textColor: theme.accentInk.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .semibold),
                    cornerRadius: radius
                )
                banner.addSubview(allowBtn)
            }

            let settingsBtn = Self.makeButton(title: "Settings", frame: NSRect(x: rowW - 74, y: 8, width: 66, height: 26))
            settingsBtn.identifier = NSUserInterfaceItemIdentifier(bannerState.primaryPermissionId.rawValue)
            settingsBtn.target = self
            settingsBtn.action = #selector(handlePermissionSettingsTap(_:))
            Self.styleButton(
                settingsBtn,
                fill: theme.panel.nsColor,
                border: theme.borderHi.nsColor,
                borderWidth: borderW,
                textColor: theme.text.nsColor,
                font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium),
                cornerRadius: radius
            )
            banner.addSubview(settingsBtn)

            host.addSubview(banner)
            listTopY = 10 + bannerH + 8
        }

        let listHeight = max(40, paneH - listTopY)
        let scroll = NSScrollView(frame: NSRect(x: 0, y: listTopY, width: paneW, height: listHeight))
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.borderType = .noBorder

        let docView = FlippedMacrosView(frame: NSRect(x: 0, y: 0, width: paneW, height: 10))
        var y: CGFloat = 0

        if let emptyMessage = state.emptyMessage {
            let empty = Self.makeLabel(frame: NSRect(x: 16, y: 14, width: rowW, height: 34))
            empty.stringValue = emptyMessage
            empty.font = Self.uiFont(size: 12, monospace: pixelChrome, weight: .regular)
            empty.textColor = theme.muted.nsColor
            empty.maximumNumberOfLines = 2
            docView.addSubview(empty)
            y = 54
        } else {
            for rowState in state.rows {
                let rowH: CGFloat = 54
                let row = FlippedMacrosView(frame: NSRect(x: 14, y: y, width: rowW, height: rowH))
                row.wantsLayer = true
                row.layer?.backgroundColor = (rowState.isEditingTarget ? theme.panel2 : theme.panel).cgColor
                row.layer?.cornerRadius = radius
                row.layer?.borderWidth = borderW
                row.layer?.borderColor = ((rowState.isRecordingTarget || rowState.isEditingTarget) ? theme.accent : theme.border).cgColor

                let check = NSButton(checkboxWithTitle: "", target: self, action: #selector(handleToggleMacroEnabled(_:)))
                check.frame = NSRect(x: 8, y: 18, width: 18, height: 18)
                check.state = rowState.enabled ? .on : .off
                check.contentTintColor = theme.accent.nsColor
                check.identifier = NSUserInterfaceItemIdentifier(rowState.id)
                row.addSubview(check)

                let nameLabel = Self.makeLabel(frame: NSRect(x: 28, y: 7, width: 124, height: 18))
                nameLabel.stringValue = rowState.name
                nameLabel.font = Self.uiFont(size: 12.5, monospace: pixelChrome, weight: .semibold)
                nameLabel.textColor = rowState.enabled ? theme.text.nsColor : theme.labelInk(theme.muted, on: theme.panel2).nsColor
                nameLabel.lineBreakMode = .byTruncatingTail
                row.addSubview(nameLabel)

                let badgePill = FlippedMacrosView(frame: NSRect(x: 156, y: 6, width: 102, height: 19))
                badgePill.wantsLayer = true
                badgePill.layer?.backgroundColor = theme.panel2.cgColor
                badgePill.layer?.cornerRadius = pixelChrome ? 0 : 4
                badgePill.layer?.borderWidth = 1
                badgePill.layer?.borderColor = theme.borderHi.cgColor

                let badgeLabel = Self.makeLabel(frame: NSRect(x: 4, y: 2, width: 94, height: 15))
                badgeLabel.stringValue = rowState.badgeText
                badgeLabel.font = NSFont.monospacedSystemFont(ofSize: 10, weight: .medium)
                badgeLabel.textColor = theme.labelInk(theme.accent, on: theme.panel2).nsColor
                badgeLabel.lineBreakMode = .byTruncatingTail
                badgePill.addSubview(badgeLabel)
                row.addSubview(badgePill)

                let actionLabel = Self.makeLabel(frame: NSRect(x: 28, y: 29, width: 230, height: 16))
                actionLabel.stringValue = rowState.actionSummary
                actionLabel.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .regular)
                actionLabel.textColor = theme.labelInk(theme.muted, on: theme.panel2).nsColor
                actionLabel.lineBreakMode = .byTruncatingTail
                row.addSubview(actionLabel)

                let editBtn = Self.makeButton(title: "Edit", frame: NSRect(x: rowW - 196, y: 14, width: 38, height: 24))
                editBtn.identifier = NSUserInterfaceItemIdentifier(rowState.id)
                editBtn.target = self
                editBtn.action = #selector(handleEditMacroTap(_:))
                Self.styleButton(
                    editBtn,
                    fill: rowState.isEditingTarget ? theme.accent.nsColor : theme.panel2.nsColor,
                    border: rowState.isEditingTarget ? theme.accent.nsColor : theme.border.nsColor,
                    borderWidth: borderW,
                    textColor: rowState.isEditingTarget ? theme.accentInk.nsColor : theme.text.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium),
                    cornerRadius: radius
                )
                row.addSubview(editBtn)

                let recBtn = Self.makeButton(
                    title: rowState.recordButtonTitle,
                    frame: NSRect(x: rowW - 154, y: 14, width: 42, height: 24)
                )
                recBtn.identifier = NSUserInterfaceItemIdentifier(rowState.id)
                recBtn.target = self
                recBtn.action = #selector(handleRecordForMacroTap(_:))
                Self.styleButton(
                    recBtn,
                    fill: rowState.isRecordingTarget ? theme.accent.nsColor : theme.panel2.nsColor,
                    border: rowState.isRecordingTarget ? theme.accent.nsColor : theme.border.nsColor,
                    borderWidth: borderW,
                    textColor: rowState.isRecordingTarget ? theme.accentInk.nsColor : theme.text.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium),
                    cornerRadius: radius
                )
                row.addSubview(recBtn)

                let runBtn = Self.makeButton(title: "Run", frame: NSRect(x: rowW - 108, y: 14, width: 36, height: 24))
                runBtn.identifier = NSUserInterfaceItemIdentifier(rowState.id)
                runBtn.target = self
                runBtn.action = #selector(handleRunMacroTap(_:))
                Self.styleButton(
                    runBtn,
                    fill: theme.panel2.nsColor,
                    border: theme.border.nsColor,
                    borderWidth: borderW,
                    textColor: theme.text.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium),
                    cornerRadius: radius
                )
                row.addSubview(runBtn)

                let copyBtn = Self.makeButton(title: "Copy", frame: NSRect(x: rowW - 68, y: 14, width: 38, height: 24))
                copyBtn.identifier = NSUserInterfaceItemIdentifier(rowState.id)
                copyBtn.target = self
                copyBtn.action = #selector(handleCopyMacroTap(_:))
                Self.styleButton(
                    copyBtn,
                    fill: theme.panel2.nsColor,
                    border: theme.border.nsColor,
                    borderWidth: borderW,
                    textColor: theme.text.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium),
                    cornerRadius: radius
                )
                row.addSubview(copyBtn)

                let delBtn = Self.makeButton(title: "×", frame: NSRect(x: rowW - 26, y: 14, width: 20, height: 24))
                delBtn.identifier = NSUserInterfaceItemIdentifier(rowState.id)
                delBtn.target = self
                delBtn.action = #selector(handleDeleteMacroTap(_:))
                Self.styleButton(
                    delBtn,
                    fill: theme.panel2.nsColor,
                    border: theme.border.nsColor,
                    borderWidth: borderW,
                    textColor: theme.labelInk(theme.err, on: theme.panel2).nsColor,
                    font: Self.uiFont(size: 12, monospace: pixelChrome, weight: .bold),
                    cornerRadius: radius
                )
                row.addSubview(delBtn)

                docView.addSubview(row)
                y += rowH + 6
            }
        }

        docView.frame = NSRect(x: 0, y: 0, width: paneW, height: max(listHeight, y + 6))
        scroll.documentView = docView
        host.addSubview(scroll)
    }

    private func rebuildMacrosEditor(
        in host: FlippedMacrosView,
        editor: MacroEditorRenderState,
        theme: MacrosBiomePalette
    ) {
        isSyncingControls = true
        defer { isSyncingControls = false }

        addNameField = nil
        addRecordButton = nil
        addGesturePopup = nil
        addActionTargetField = nil
        addShellCwdField = nil
        addShellScriptView = nil
        for subview in host.subviews {
            subview.removeFromSuperview()
        }

        let paneW = host.bounds.width
        let rowW = paneW - 28
        let addBarHeight: CGFloat = editor.showsShellScriptEditor ? 168 : 80
        let pixelChrome = theme.usesPixelChrome
        let borderW = CGFloat(theme.borderPx)
        let radius = theme.controlCornerRadius

        let addBox = FlippedMacrosView(frame: NSRect(x: 14, y: 0, width: rowW, height: addBarHeight))
        addBox.wantsLayer = true
        addBox.layer?.backgroundColor = theme.panel.cgColor
        addBox.layer?.cornerRadius = radius
        addBox.layer?.borderWidth = borderW
        addBox.layer?.borderColor = (editor.isEditing ? theme.accent : theme.border).cgColor

        let isEditing = editor.isEditing
        let nameW: CGFloat = isEditing ? 116 : 152
        let recX: CGFloat = 8 + nameW + 6
        let recW: CGFloat = isEditing ? 88 : 110
        let gestX: CGFloat = recX + recW + 6
        let gestW: CGFloat = isEditing ? 72 : 84

        let nameField = Self.makeTextField(
            placeholder: "Macro name",
            value: editor.draftName,
            frame: NSRect(x: 8, y: 8, width: nameW, height: 24),
            theme: theme
        )
        nameField.delegate = self

        let recKeyBtn = Self.makeButton(title: editor.recordButtonTitle, frame: NSRect(x: recX, y: 8, width: recW, height: 24))
        recKeyBtn.target = self
        recKeyBtn.action = #selector(handleAddRowRecordTap(_:))
        Self.styleButton(
            recKeyBtn,
            fill: editor.isRecordButtonActive ? theme.accent.nsColor : theme.panel2.nsColor,
            border: editor.hasRecordedTrigger ? theme.ok.nsColor : theme.border.nsColor,
            borderWidth: borderW,
            textColor: editor.isRecordButtonActive ? theme.accentInk.nsColor : theme.text.nsColor,
            font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
            cornerRadius: radius
        )

        let gesturePopup = NSPopUpButton(frame: NSRect(x: gestX, y: 7, width: gestW, height: 26), pullsDown: false)
        gesturePopup.addItems(withTitles: ["Tap", "Double", "Hold"])
        gesturePopup.selectItem(at: Self.gesturePopupIndex(for: editor.draftGesture))
        Self.stylePopup(gesturePopup, theme: theme)
        gesturePopup.target = self
        gesturePopup.action = #selector(handleGestureChanged(_:))

        if editor.showsCancelButton {
            let cancelBtn = Self.makeButton(title: "Cancel", frame: NSRect(x: rowW - 150, y: 8, width: 52, height: 24))
            cancelBtn.target = self
            cancelBtn.action = #selector(handleCancelEditTap(_:))
            Self.styleButton(
                cancelBtn,
                fill: theme.panel2.nsColor,
                border: theme.border.nsColor,
                borderWidth: borderW,
                textColor: theme.labelInk(theme.muted, on: theme.panel2).nsColor,
                font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
                cornerRadius: radius
            )
            addBox.addSubview(cancelBtn)
        }

        let submitFrame = isEditing
            ? NSRect(x: rowW - 94, y: 8, width: 86, height: 24)
            : NSRect(x: rowW - 76, y: 8, width: 68, height: 24)
        let submitBtn = Self.makeButton(title: editor.submitButtonTitle, frame: submitFrame)
        submitBtn.target = self
        submitBtn.action = #selector(handleAddMacroTap(_:))
        Self.styleButton(
            submitBtn,
            fill: theme.accent.nsColor,
            border: theme.accent.nsColor,
            borderWidth: borderW,
            textColor: theme.accentInk.nsColor,
            font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .semibold),
            cornerRadius: radius
        )

        let actionPopup = NSPopUpButton(frame: NSRect(x: 8, y: 40, width: 114, height: 26), pullsDown: false)
        actionPopup.addItems(withTitles: MacroDraftActionKind.allCases.map(\.title))
        actionPopup.selectItem(at: editor.draftActionKind.rawValue)
        Self.stylePopup(actionPopup, theme: theme)
        actionPopup.target = self
        actionPopup.action = #selector(handleActionKindChanged(_:))

        addBox.addSubview(nameField)
        addBox.addSubview(recKeyBtn)
        addBox.addSubview(gesturePopup)
        addBox.addSubview(submitBtn)
        addBox.addSubview(actionPopup)

        if editor.showsShellScriptEditor {
            let cwdField = Self.makeTextField(
                placeholder: "Working directory (optional)",
                value: editor.draftShellCwd,
                frame: NSRect(x: 128, y: 41, width: rowW - 136, height: 24),
                theme: theme
            )
            cwdField.delegate = self
            addBox.addSubview(cwdField)
            self.addShellCwdField = cwdField

            let scriptFrame = NSRect(x: 8, y: 72, width: rowW - 16, height: 88)
            let scriptScroll = NSScrollView(frame: scriptFrame)
            scriptScroll.hasVerticalScroller = true
            scriptScroll.hasHorizontalScroller = false
            scriptScroll.autohidesScrollers = true
            scriptScroll.borderType = .noBorder
            scriptScroll.drawsBackground = true
            scriptScroll.backgroundColor = theme.panel2.nsColor
            scriptScroll.wantsLayer = true
            scriptScroll.layer?.cornerRadius = radius
            scriptScroll.layer?.borderWidth = borderW
            scriptScroll.layer?.borderColor = theme.border.cgColor

            let contentSize = scriptScroll.contentSize
            let textView = NSTextView(frame: NSRect(x: 0, y: 0, width: contentSize.width, height: contentSize.height))
            textView.minSize = NSSize(width: 0, height: contentSize.height)
            textView.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
            textView.isVerticallyResizable = true
            textView.isHorizontallyResizable = false
            textView.autoresizingMask = [.width]
            textView.textContainer?.containerSize = NSSize(width: contentSize.width, height: CGFloat.greatestFiniteMagnitude)
            textView.textContainer?.widthTracksTextView = true
            textView.textContainerInset = NSSize(width: 5, height: 5)
            textView.isEditable = true
            textView.isSelectable = true
            textView.isRichText = false
            textView.importsGraphics = false
            textView.allowsUndo = true
            textView.isAutomaticQuoteSubstitutionEnabled = false
            textView.isAutomaticDashSubstitutionEnabled = false
            textView.isAutomaticTextReplacementEnabled = false
            textView.isAutomaticSpellingCorrectionEnabled = false
            textView.font = NSFont.monospacedSystemFont(ofSize: 11.5, weight: .regular)
            textView.textColor = theme.text.nsColor
            textView.backgroundColor = theme.panel2.nsColor
            textView.insertionPointColor = theme.accent.nsColor
            textView.string = editor.draftActionTarget
            textView.delegate = self

            scriptScroll.documentView = textView
            addBox.addSubview(scriptScroll)
            self.addShellScriptView = textView
        } else {
            let targetField = Self.makeTextField(
                placeholder: editor.actionTargetPlaceholder,
                value: editor.draftActionTarget,
                frame: NSRect(x: 128, y: 41, width: rowW - 136, height: 24),
                theme: theme
            )
            targetField.delegate = self
            addBox.addSubview(targetField)
            self.addActionTargetField = targetField
        }

        host.addSubview(addBox)
        self.addNameField = nameField
        self.addRecordButton = recKeyBtn
        self.addGesturePopup = gesturePopup
    }

    private func updateMacrosEditorInPlace(editor: MacroEditorRenderState, theme: MacrosBiomePalette) {
        isSyncingControls = true
        defer { isSyncingControls = false }

        if let nameField = addNameField, nameField.stringValue != editor.draftName {
            nameField.stringValue = editor.draftName
        }
        if let targetField = addActionTargetField, targetField.stringValue != editor.draftActionTarget {
            targetField.stringValue = editor.draftActionTarget
        }
        if let scriptView = addShellScriptView, scriptView.string != editor.draftActionTarget {
            scriptView.string = editor.draftActionTarget
        }
        if let cwdField = addShellCwdField, cwdField.stringValue != editor.draftShellCwd {
            cwdField.stringValue = editor.draftShellCwd
        }
        let expectedGestureIdx = Self.gesturePopupIndex(for: editor.draftGesture)
        if let gesturePopup = addGesturePopup, gesturePopup.indexOfSelectedItem != expectedGestureIdx {
            gesturePopup.selectItem(at: expectedGestureIdx)
        }
        if let addRecBtn = addRecordButton {
            addRecBtn.title = editor.recordButtonTitle
            Self.styleButton(
                addRecBtn,
                fill: editor.isRecordButtonActive ? theme.accent.nsColor : theme.panel2.nsColor,
                border: editor.hasRecordedTrigger ? theme.ok.nsColor : theme.border.nsColor,
                borderWidth: CGFloat(theme.borderPx),
                textColor: editor.isRecordButtonActive ? theme.accentInk.nsColor : theme.text.nsColor,
                font: Self.uiFont(size: 11, monospace: theme.usesPixelChrome, weight: .medium),
                cornerRadius: theme.controlCornerRadius
            )
        }
    }

    // MARK: - Tab 2: Keypad

    private func renderKeypadTab(
        next: KeypadTabRenderState,
        prev: KeypadTabRenderState?,
        theme: MacrosBiomePalette,
        tabChanged: Bool,
        themeChanged: Bool
    ) {
        let structuralChanged = tabChanged
            || themeChanged
            || prev?.wootingCard != next.wootingCard
            || prev?.presetSummaryText != next.presetSummaryText
            || prev?.accessibilityRow != next.accessibilityRow
            || prev?.inputMonitoringRow != next.inputMonitoringRow

        if !structuralChanged {
            if prev?.lastKeyEventText != next.lastKeyEventText {
                lastKeyReadoutLabel?.stringValue = next.lastKeyEventText
            }
            return
        }

        clearContentHost()

        let paneW = contentHostView.bounds.width
        let cardW = paneW - 28
        let pixelChrome = theme.usesPixelChrome
        let borderW = CGFloat(theme.borderPx)
        let radius = theme.controlCornerRadius
        var y: CGFloat = 14

        let deviceCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 92), theme: theme)
        let statusDot = NSView(frame: NSRect(x: 12, y: 16, width: 10, height: 10))
        statusDot.wantsLayer = true
        statusDot.layer?.cornerRadius = pixelChrome ? 0 : 5
        statusDot.layer?.backgroundColor = (next.wootingCard.isConnected ? theme.ok : theme.muted).cgColor
        deviceCard.addSubview(statusDot)

        let title = Self.makeLabel(frame: NSRect(x: 28, y: 12, width: 240, height: 18))
        title.stringValue = next.wootingCard.title
        title.font = Self.uiFont(size: 13, monospace: pixelChrome, weight: .semibold)
        title.textColor = theme.text.nsColor
        deviceCard.addSubview(title)

        let statusBadge = Self.makeLabel(frame: NSRect(x: cardW - 120, y: 12, width: 108, height: 18))
        statusBadge.alignment = .right
        statusBadge.stringValue = next.wootingCard.statusBadgeText
        statusBadge.font = Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .semibold)
        statusBadge.textColor = (next.wootingCard.isConnected ? theme.ok : theme.muted).nsColor
        deviceCard.addSubview(statusBadge)

        let detail = Self.makeLabel(frame: NSRect(x: 12, y: 36, width: cardW - 24, height: 16))
        detail.stringValue = next.wootingCard.detailText
        detail.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .regular)
        detail.textColor = theme.muted.nsColor
        deviceCard.addSubview(detail)

        let seizeCheck = NSButton(
            checkboxWithTitle: "Exclusive Seize (prevent UwU keys typing into apps)",
            target: self,
            action: #selector(handleSeizeToggle(_:))
        )
        seizeCheck.frame = NSRect(x: 12, y: 60, width: cardW - 24, height: 20)
        seizeCheck.state = next.wootingCard.seizeEnabled ? .on : .off
        seizeCheck.font = Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .regular)
        seizeCheck.contentTintColor = theme.accent.nsColor
        seizeCheck.attributedTitle = NSAttributedString(
            string: seizeCheck.title, attributes: [.foregroundColor: theme.text.nsColor]
        )
        deviceCard.addSubview(seizeCheck)

        contentHostView.addSubview(deviceCard)
        y += 104

        let presetCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 52), theme: theme)
        let presetLabel = Self.makeLabel(frame: NSRect(x: 12, y: 17, width: cardW - 210, height: 18))
        presetLabel.stringValue = next.presetSummaryText
        presetLabel.font = Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .regular)
        presetLabel.textColor = theme.text.nsColor
        presetCard.addSubview(presetLabel)

        let resetBtn = Self.makeButton(
            title: "Reset UwU Defaults",
            frame: NSRect(x: cardW - 192, y: 12, width: 180, height: 28)
        )
        resetBtn.target = self
        resetBtn.action = #selector(handleResetWootingDefaultsTap(_:))
        Self.styleButton(
            resetBtn,
            fill: theme.panel2.nsColor,
            border: theme.borderHi.nsColor,
            borderWidth: borderW,
            textColor: theme.text.nsColor,
            font: Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .semibold),
            cornerRadius: radius
        )
        presetCard.addSubview(resetBtn)
        contentHostView.addSubview(presetCard)
        y += 64

        let tccCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 92), theme: theme)
        addPermissionRow(in: tccCard, y: 12, width: cardW, row: next.accessibilityRow, theme: theme)
        addPermissionRow(in: tccCard, y: 50, width: cardW, row: next.inputMonitoringRow, theme: theme)
        contentHostView.addSubview(tccCard)
        y += 104

        let liveCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 54), theme: theme)
        let liveTitle = Self.makeLabel(frame: NSRect(x: 12, y: 8, width: 160, height: 15))
        liveTitle.stringValue = "LAST KEY EVENT"
        liveTitle.font = Self.uiFont(size: 10, monospace: pixelChrome, weight: .semibold)
        liveTitle.textColor = theme.muted.nsColor
        liveCard.addSubview(liveTitle)

        let readout = Self.makeLabel(frame: NSRect(x: 12, y: 26, width: cardW - 24, height: 20))
        readout.stringValue = next.lastKeyEventText
        readout.font = NSFont.monospacedSystemFont(ofSize: 12.5, weight: .medium)
        readout.textColor = theme.text.nsColor
        liveCard.addSubview(readout)
        self.lastKeyReadoutLabel = readout
        contentHostView.addSubview(liveCard)
    }

    private func addPermissionRow(
        in card: NSView,
        y: CGFloat,
        width: CGFloat,
        row: KeypadPermissionRowRenderState,
        theme: MacrosBiomePalette
    ) {
        let pixelChrome = theme.usesPixelChrome
        let permIdentifier = NSUserInterfaceItemIdentifier(row.permissionId.rawValue)
        let dot = NSView(frame: NSRect(x: 12, y: y + 9, width: 9, height: 9))
        dot.wantsLayer = true
        dot.layer?.cornerRadius = pixelChrome ? 0 : 4.5
        dot.layer?.backgroundColor = (row.isGranted ? theme.ok : theme.warn).cgColor
        card.addSubview(dot)

        let controlsWidth: CGFloat = row.showRelaunchButton ? 158 : (row.showAllowButton ? 148 : 112)
        let label = Self.makeLabel(frame: NSRect(x: 28, y: y + 5, width: max(80, width - controlsWidth - 36), height: 18))
        label.stringValue = row.title
        label.font = Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .medium)
        label.textColor = theme.text.nsColor
        label.lineBreakMode = .byTruncatingTail
        card.addSubview(label)

        if row.showRelaunchButton || row.showAllowButton {
            let primaryBtn: NSButton
            if row.showRelaunchButton {
                primaryBtn = Self.makeButton(title: "Relaunch", frame: NSRect(x: width - 156, y: y + 1, width: 68, height: 26))
                primaryBtn.action = #selector(handleRelaunchAppTap(_:))
            } else {
                primaryBtn = Self.makeButton(title: "Allow", frame: NSRect(x: width - 144, y: y + 1, width: 56, height: 26))
                primaryBtn.identifier = permIdentifier
                primaryBtn.action = #selector(handlePermissionAllowTap(_:))
            }
            primaryBtn.target = self
            Self.styleButton(
                primaryBtn,
                fill: theme.accent.nsColor,
                border: theme.accent.nsColor,
                borderWidth: CGFloat(theme.borderPx),
                textColor: theme.accentInk.nsColor,
                font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .semibold),
                cornerRadius: theme.controlCornerRadius
            )
            card.addSubview(primaryBtn)

            let settingsBtn = Self.makeButton(title: "Settings", frame: NSRect(x: width - 82, y: y + 1, width: 70, height: 26))
            settingsBtn.identifier = permIdentifier
            settingsBtn.target = self
            settingsBtn.action = #selector(handlePermissionSettingsTap(_:))
            Self.styleButton(
                settingsBtn,
                fill: theme.panel2.nsColor,
                border: theme.borderHi.nsColor,
                borderWidth: CGFloat(theme.borderPx),
                textColor: theme.text.nsColor,
                font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
                cornerRadius: theme.controlCornerRadius
            )
            card.addSubview(settingsBtn)
        } else {
            let btn = Self.makeButton(title: row.singleButtonTitle ?? "Settings", frame: NSRect(x: width - 104, y: y + 1, width: 92, height: 26))
            btn.identifier = permIdentifier
            btn.target = self
            btn.action = #selector(handlePermissionSettingsTap(_:))
            Self.styleButton(
                btn,
                fill: theme.panel2.nsColor,
                border: (row.isGranted ? theme.ok : theme.borderHi).nsColor,
                borderWidth: CGFloat(theme.borderPx),
                textColor: (row.isGranted ? theme.ok : theme.text).nsColor,
                font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
                cornerRadius: theme.controlCornerRadius
            )
            card.addSubview(btn)
        }
    }

    // MARK: - Tab 3: Settings

    private func renderSettingsTab(
        next: SettingsTabRenderState,
        prev: SettingsTabRenderState?,
        theme: MacrosBiomePalette,
        tabChanged: Bool,
        themeChanged: Bool
    ) {
        guard tabChanged || themeChanged || prev != next else { return }
        clearContentHost()

        let paneW = contentHostView.bounds.width
        let cardW = paneW - 28
        let pixelChrome = theme.usesPixelChrome
        var y: CGFloat = 14

        let timingCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 176), theme: theme)
        addTimingSliderRow(
            in: timingCard,
            y: 14,
            width: cardW,
            title: "Chord Window",
            valueMs: next.chordWindowMs,
            minMs: 10,
            maxMs: 200,
            tag: 1,
            theme: theme
        )
        addTimingSliderRow(
            in: timingCard,
            y: 68,
            width: cardW,
            title: "Double-Tap Window",
            valueMs: next.doubleTapWindowMs,
            minMs: 100,
            maxMs: 600,
            tag: 2,
            theme: theme
        )
        addTimingSliderRow(
            in: timingCard,
            y: 122,
            width: cardW,
            title: "Hold Threshold",
            valueMs: next.holdThresholdMs,
            minMs: 200,
            maxMs: 2_000,
            tag: 3,
            theme: theme
        )
        contentHostView.addSubview(timingCard)
        y += 190

        let hasError = (next.configSync.pendingErrorText != nil)
        let vaultCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: hasError ? 136 : 114), theme: theme)
        let syncTitle = Self.makeLabel(frame: NSRect(x: 12, y: 12, width: cardW - 24, height: 18))
        syncTitle.stringValue = next.configSync.titleText
        syncTitle.font = Self.uiFont(size: 12, monospace: pixelChrome, weight: .semibold)
        syncTitle.textColor = (next.configSync.isSynced ? theme.ok : theme.text).nsColor
        vaultCard.addSubview(syncTitle)

        let themeTitle = Self.makeLabel(frame: NSRect(x: 12, y: 36, width: cardW - 24, height: 16))
        themeTitle.stringValue = next.themeLabelText
        themeTitle.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium)
        themeTitle.textColor = theme.accent.nsColor
        vaultCard.addSubview(themeTitle)

        let pathLabel = Self.makeLabel(frame: NSRect(x: 12, y: 66, width: cardW - 140, height: 18))
        pathLabel.stringValue = next.vaultDisplayPath
        pathLabel.font = NSFont.monospacedSystemFont(ofSize: 11.5, weight: .regular)
        pathLabel.textColor = theme.muted.nsColor
        pathLabel.lineBreakMode = .byTruncatingMiddle
        vaultCard.addSubview(pathLabel)

        let revealBtn = Self.makeButton(title: "Reveal Folder", frame: NSRect(x: cardW - 118, y: 62, width: 106, height: 26))
        revealBtn.target = self
        revealBtn.action = #selector(handleRevealVaultTap(_:))
        Self.styleButton(
            revealBtn,
            fill: theme.panel2.nsColor,
            border: theme.borderHi.nsColor,
            borderWidth: CGFloat(theme.borderPx),
            textColor: theme.text.nsColor,
            font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
            cornerRadius: theme.controlCornerRadius
        )
        vaultCard.addSubview(revealBtn)

        if let pendingErr = next.configSync.pendingErrorText {
            let errLabel = Self.makeLabel(frame: NSRect(x: 12, y: 100, width: cardW - 24, height: 18))
            errLabel.stringValue = pendingErr
            errLabel.font = Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium)
            errLabel.textColor = theme.labelInk(theme.err, on: theme.panel).nsColor
            errLabel.lineBreakMode = .byTruncatingTail
            vaultCard.addSubview(errLabel)
        }
        contentHostView.addSubview(vaultCard)
    }

    private func addTimingSliderRow(
        in card: NSView,
        y: CGFloat,
        width: CGFloat,
        title: String,
        valueMs: UInt64,
        minMs: Double,
        maxMs: Double,
        tag: Int,
        theme: MacrosBiomePalette
    ) {
        let label = Self.makeLabel(frame: NSRect(x: 12, y: y, width: 200, height: 18))
        label.stringValue = title
        label.font = Self.uiFont(size: 12, monospace: theme.usesPixelChrome, weight: .medium)
        label.textColor = theme.text.nsColor
        card.addSubview(label)

        let valueLabel = Self.makeLabel(frame: NSRect(x: width - 90, y: y, width: 78, height: 18))
        valueLabel.alignment = .right
        valueLabel.stringValue = "\(valueMs) ms"
        valueLabel.font = NSFont.monospacedDigitSystemFont(ofSize: 11.5, weight: .semibold)
        valueLabel.textColor = theme.accent.nsColor
        card.addSubview(valueLabel)

        let slider = NSSlider(
            value: Double(valueMs),
            minValue: minMs,
            maxValue: maxMs,
            target: self,
            action: #selector(handleTimingSliderChanged(_:))
        )
        slider.frame = NSRect(x: 12, y: y + 22, width: width - 24, height: 20)
        slider.trackFillColor = theme.accent.nsColor
        slider.isContinuous = false
        slider.tag = tag
        card.addSubview(slider)
    }

    // MARK: - Explicit Draft Input Delegates

    public func controlTextDidChange(_ obj: Notification) {
        guard !isSyncingControls, let field = obj.object as? NSTextField else { return }
        if field === addNameField {
            store.updateDraftName(field.stringValue)
        } else if field === addActionTargetField {
            store.updateDraftTarget(field.stringValue)
        } else if field === addShellCwdField {
            store.updateDraftShellCwd(field.stringValue)
        }
    }

    public func textDidChange(_ notification: Notification) {
        guard !isSyncingControls, let textView = notification.object as? NSTextView, textView === addShellScriptView else { return }
        store.updateDraftTarget(textView.string)
    }

    // MARK: - Actions

    @objc private func handleNavTap(_ sender: NSButton) {
        let order = MacrosStudioStore.navigationOrder
        guard sender.tag >= 0, sender.tag < order.count else { return }
        store.selectTab(order[sender.tag])
    }

    @objc private func handlePinTap(_ sender: Any?) {
        _ = togglePin()
    }

    @objc private func handleCloseTap(_ sender: Any?) {
        close()
    }

    @objc private func handleDockRecordTap(_ sender: Any?) {
        store.toggleDockRecording()
    }

    @objc private func handleDockPauseTap(_ sender: Any?) {
        _ = store.togglePaused()
    }

    @objc private func handleToggleMacroEnabled(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        // Keep checkbox controlled by authoritative renderState until the backend confirms.
        if let row = store.renderState.macrosTab.rows.first(where: { $0.id == id }) {
            sender.state = row.enabled ? .on : .off
        }
        _ = store.toggleEnabled(id: id)
    }

    @objc private func handleEditMacroTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        if store.renderState.macrosTab.editor.editingBindingId == id {
            store.cancelEditing()
        } else {
            _ = store.beginEditing(id: id)
        }
    }

    @objc private func handleCancelEditTap(_ sender: Any?) {
        store.cancelEditing()
    }

    @objc private func handleRecordForMacroTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        if store.renderState.macrosTab.rows.first(where: { $0.id == id })?.isRecordingTarget == true {
            _ = store.stopRecording()
        } else {
            _ = store.beginRecording(forBindingId: id)
        }
    }

    @objc private func handleRunMacroTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        _ = store.runMacro(id: id)
    }

    @objc private func handleCopyMacroTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        _ = store.copyMacro(id: id)
    }

    @objc private func handleDeleteMacroTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        _ = store.deleteMacro(id: id)
    }

    @objc private func handleAddRowRecordTap(_ sender: Any?) {
        if store.renderState.macrosTab.editor.isRecordButtonActive {
            _ = store.stopRecording()
        } else {
            _ = store.beginRecording(forBindingId: nil)
        }
    }

    @objc private func handleGestureChanged(_ sender: NSPopUpButton) {
        store.selectDraftGesture(Self.gesture(forPopupIndex: sender.indexOfSelectedItem))
    }

    @objc private func handleActionKindChanged(_ sender: NSPopUpButton) {
        let kind = MacroDraftActionKind(rawValue: sender.indexOfSelectedItem) ?? .owoAction
        store.selectDraftActionKind(kind)
    }

    @objc private func handleAddMacroTap(_ sender: Any?) {
        _ = store.saveEditedBinding()
    }

    @objc private func handleSeizeToggle(_ sender: NSButton) {
        let requested = (sender.state == .on)
        // Revert optimistic AppKit toggle until the backend confirms the authoritative config.
        sender.state = store.renderState.keypadTab.wootingCard.seizeEnabled ? .on : .off
        _ = store.submitSettingUpdate(
            key: MacroLKGConfig.seizeWootingUwUKey,
            value: .bool(requested)
        )
    }

    @objc private func handleResetWootingDefaultsTap(_ sender: Any?) {
        _ = store.resetWootingUwUDefaults()
    }

    @objc private func handlePermissionAllowTap(_ sender: NSButton) {
        let perm = sender.identifier.flatMap { MacroPermissionId(rawValue: $0.rawValue) } ?? .accessibility
        _ = store.requestPermission(perm, mode: .auto)
    }

    @objc private func handlePermissionSettingsTap(_ sender: NSButton) {
        let perm = sender.identifier.flatMap { MacroPermissionId(rawValue: $0.rawValue) } ?? .accessibility
        _ = store.requestPermission(perm, mode: .openSettings)
    }

    @objc private func handleRelaunchAppTap(_ sender: Any?) {
        _ = store.relaunchApp()
    }

    @objc private func handleTimingSliderChanged(_ sender: NSSlider) {
        let requestedValue = Int64(sender.doubleValue.rounded())
        let key: String
        let authoritativeValue: UInt64
        switch sender.tag {
        case 1:
            key = MacroLKGConfig.chordWindowKey
            authoritativeValue = store.renderState.settingsTab.chordWindowMs
        case 2:
            key = MacroLKGConfig.doubleTapWindowKey
            authoritativeValue = store.renderState.settingsTab.doubleTapWindowMs
        case 3:
            key = MacroLKGConfig.holdThresholdKey
            authoritativeValue = store.renderState.settingsTab.holdThresholdMs
        default:
            return
        }
        // Keep slider controlled by authoritative renderState until owod confirms.
        sender.doubleValue = Double(authoritativeValue)
        _ = store.submitSettingUpdate(key: key, value: .int(requestedValue))
    }

    @objc private func handleRevealVaultTap(_ sender: Any?) {
        store.revealVault()
    }

    // MARK: - AppKit Helpers

    private static func gesturePopupIndex(for gesture: GestureKind) -> Int {
        switch gesture {
        case .doubleTap: return 1
        case .hold: return 2
        default: return 0
        }
    }

    private static func gesture(forPopupIndex idx: Int) -> GestureKind {
        switch idx {
        case 1: return .doubleTap
        case 2: return .hold
        default: return .singleTap
        }
    }

    private static func uiFont(size: CGFloat, monospace: Bool, weight: NSFont.Weight) -> NSFont {
        monospace
            ? NSFont.monospacedSystemFont(ofSize: size, weight: weight)
            : NSFont.systemFont(ofSize: size, weight: weight)
    }

    private static func makeCard(frame: NSRect, theme: MacrosBiomePalette) -> FlippedMacrosView {
        let view = FlippedMacrosView(frame: frame)
        view.wantsLayer = true
        view.layer?.backgroundColor = theme.panel.cgColor
        view.layer?.cornerRadius = theme.controlCornerRadius
        view.layer?.borderWidth = CGFloat(theme.borderPx)
        view.layer?.borderColor = theme.border.cgColor
        return view
    }

    private static func makeLabel(frame: NSRect) -> NSTextField {
        let field = NSTextField(frame: frame)
        field.isEditable = false
        field.isSelectable = false
        field.isBezeled = false
        field.drawsBackground = false
        field.usesSingleLineMode = false
        field.cell?.wraps = false
        field.cell?.isScrollable = false
        return field
    }

    private static func styleEditorSurface(_ view: NSView, theme: MacrosBiomePalette) {
        view.wantsLayer = true
        view.layer?.backgroundColor = theme.panel2.cgColor
        view.layer?.cornerRadius = theme.controlCornerRadius
        view.layer?.borderColor = theme.border.cgColor
        view.layer?.borderWidth = CGFloat(theme.borderPx)
    }

    private static func stylePopup(_ popup: NSPopUpButton, theme: MacrosBiomePalette) {
        popup.isBordered = false
        popup.font = uiFont(size: 11, monospace: theme.usesPixelChrome, weight: .medium)
        popup.contentTintColor = theme.text.nsColor
        styleEditorSurface(popup, theme: theme)
    }

    private static func makeTextField(
        placeholder: String,
        value: String,
        frame: NSRect,
        theme: MacrosBiomePalette
    ) -> NSTextField {
        let field = NSTextField(frame: frame)
        field.cell = StudioFieldCell(textCell: "")
        field.isEditable = true
        field.isSelectable = true
        field.usesSingleLineMode = true
        field.placeholderAttributedString = NSAttributedString(
            string: placeholder, attributes: [.foregroundColor: theme.labelInk(theme.muted, on: theme.panel2).nsColor]
        )
        field.stringValue = value
        field.font = uiFont(size: 11.5, monospace: theme.usesPixelChrome, weight: .regular)
        field.textColor = theme.text.nsColor
        field.isBezeled = false
        field.drawsBackground = false
        styleEditorSurface(field, theme: theme)
        return field
    }

    private static func makeButton(title: String, frame: NSRect) -> NSButton {
        let btn = NSButton(frame: frame)
        btn.title = title
        btn.isBordered = false
        btn.wantsLayer = true
        btn.setButtonType(.momentaryPushIn)
        return btn
    }

    private static func styleButton(
        _ button: NSButton,
        fill: NSColor,
        border: NSColor,
        borderWidth: CGFloat = 1,
        textColor: NSColor,
        font: NSFont,
        cornerRadius: CGFloat = 6
    ) {
        button.wantsLayer = true
        button.layer?.backgroundColor = fill.cgColor
        button.layer?.cornerRadius = cornerRadius
        button.layer?.borderWidth = (border == .clear) ? 0 : borderWidth
        button.layer?.borderColor = border.cgColor
        let paragraph = NSMutableParagraphStyle()
        paragraph.alignment = button.alignment
        button.attributedTitle = NSAttributedString(
            string: button.title,
            attributes: [
                .font: font,
                .foregroundColor: textColor,
                .paragraphStyle: paragraph,
            ]
        )
    }
}

/// Lazy `@MainActor` host for `MacrosStudioWindowController` that defers AppKit panel/view
/// construction until the user first opens or toggles the Studio window.
@MainActor
public final class MacrosStudioWindowHost {
    public typealias ControllerFactory = @MainActor (MacrosStudioStore) -> MacrosStudioWindowController

    private let makeController: ControllerFactory
    private var store: MacrosStudioStore?
    private var controller: MacrosStudioWindowController?
    private var pendingOpen = false
    private var pendingTab: MacrosPanelTab?

    public init(
        makeController: @escaping ControllerFactory = { MacrosStudioWindowController(store: $0) }
    ) {
        self.makeController = makeController
    }

    public var isWindowInstantiated: Bool {
        controller != nil
    }

    public var isWindowVisible: Bool {
        controller?.isVisible ?? pendingOpen
    }

    public func attach(store: MacrosStudioStore, activatePendingOpen: Bool = true) {
        if let existing = self.store, existing !== store {
            controller?.close()
            controller = nil
        }
        self.store = store
        if pendingOpen {
            pendingOpen = false
            let tab = pendingTab
            pendingTab = nil
            ensureController(for: store).open(tab: tab, activateApp: activatePendingOpen)
        }
    }

    public func openWindow(tab: MacrosPanelTab?, activateApp: Bool = true) {
        guard let store else {
            pendingOpen = true
            pendingTab = tab
            return
        }
        ensureController(for: store).open(tab: tab, activateApp: activateApp)
    }

    public func toggleWindow(activateApp: Bool = true) {
        if let controller {
            controller.toggle(activateApp: activateApp)
            return
        }
        guard let store else {
            pendingOpen.toggle()
            if !pendingOpen {
                pendingTab = nil
            }
            return
        }
        ensureController(for: store).toggle(activateApp: activateApp)
    }

    public func closeWindow() {
        pendingOpen = false
        pendingTab = nil
        controller?.close()
    }

    private func ensureController(for store: MacrosStudioStore) -> MacrosStudioWindowController {
        if let controller {
            return controller
        }
        let created = makeController(store)
        self.controller = created
        return created
    }
}
