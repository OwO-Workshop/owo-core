import AppKit
import CoreGraphics
import Foundation
import OwoKit
import OwoSpeakCore
import SpeakCameraContract

/// Borderless `NSPanel` subclass that accepts key/main focus for Snippets text fields while keeping `660x462` geometry exact.
@MainActor
private final class SpeakStudioPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
}

@MainActor
private final class FlippedStudioView: NSView {
    override var isFlipped: Bool { true }
}

/// Thin AppKit adapter for Variant C — Minimal Pinnable Studio Window (`660x462`, `172px` left rail).
///
/// Consumes pure `Equatable` `SpeakStudioRenderState` projected by `SpeakStudioStore` and routes
/// every user intent back through `SpeakStudioStore` -> `SpeakStudioBackend`.
@MainActor
public final class SpeakStudioWindowController: NSObject, NSTextFieldDelegate, NSWindowDelegate {
    public let layout: SpeakStudioLayout
    public let store: SpeakStudioStore

    private let panel: SpeakStudioPanel
    private let isPanelVisibleOverride: (@MainActor () -> Bool)?
    private let isAppActiveProvider: @MainActor () -> Bool
    private let rootView: FlippedStudioView
    private let leftRailView: FlippedStudioView
    private let dividerView: NSView
    private let topHeaderView: FlippedStudioView
    private let headerDividerView: NSView
    private let contentHostView: FlippedStudioView

    private let brandTitleLabel: NSTextField
    private let statusBadgeLabel: NSTextField
    private var navButtons: [SpeakPanelTab: NSButton] = [:]
    private let dockDictationButton: NSButton
    private let dockMeetingButton: NSButton

    private let headerTitleLabel: NSTextField
    private let headerFeedbackLabel: NSTextField
    private let pinButton: NSButton
    private let closeButton: NSButton

    private var snippetTriggerField: NSTextField?
    private var snippetExpansionField: NSTextField?
    private var positionControl: NSSegmentedControl?
    private var autoPasteToggle: NSButton?
    private var encryptToggle: NSButton?
    private var computeControl: NSSegmentedControl?
    private var themePopup: NSPopUpButton?
    private var cameraOverlayToggle: NSButton?

    private var lastRenderState: SpeakStudioRenderState?

    public var windowFrame: NSRect { panel.frame }
    public var windowLevel: NSWindow.Level { panel.level }
    public var hidesOnDeactivate: Bool { panel.hidesOnDeactivate }
    public var isPanelVisible: Bool { panel.isVisible }
    public var isVisible: Bool { store.renderState.chrome.isVisible }
    public var windowContentView: NSView? { panel.contentView }

    public init(
        store: SpeakStudioStore,
        layout: SpeakStudioLayout = SpeakStudioLayout(),
        isPanelVisible: (@MainActor () -> Bool)? = nil,
        isAppActive: @escaping @MainActor () -> Bool = { NSApp?.isActive == true }
    ) {
        self.store = store
        self.layout = layout
        self.isPanelVisibleOverride = isPanelVisible
        self.isAppActiveProvider = isAppActive

        let initialChrome = store.renderState.chrome
        let contentRect = NSRect(x: 0, y: 0, width: layout.width, height: layout.height)
        let panel = SpeakStudioPanel(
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
        panel.collectionBehavior = [.moveToActiveSpace, .fullScreenAuxiliary]

        let rootView = FlippedStudioView(frame: contentRect)
        rootView.wantsLayer = true
        rootView.layer?.masksToBounds = true

        let leftRailView = FlippedStudioView(frame: Self.nsRect(layout.leftRail))
        leftRailView.wantsLayer = true

        let dividerView = NSView(frame: NSRect(x: layout.leftRail.width, y: 0, width: 1, height: layout.height))
        dividerView.wantsLayer = true

        let topHeaderView = FlippedStudioView(frame: Self.nsRect(layout.topHeader))
        topHeaderView.wantsLayer = true

        let headerDividerView = NSView(
            frame: NSRect(
                x: layout.topHeader.x,
                y: layout.topHeader.height - 1,
                width: layout.topHeader.width,
                height: 1
            )
        )
        headerDividerView.wantsLayer = true

        let contentHostView = FlippedStudioView(frame: Self.nsRect(layout.contentPane))
        contentHostView.wantsLayer = true

        let brandTitleLabel = Self.makeLabel(frame: NSRect(
            x: layout.brandHeader.x,
            y: layout.brandHeader.y,
            width: layout.brandHeader.width,
            height: 20
        ))
        let statusBadgeLabel = Self.makeLabel(frame: NSRect(
            x: layout.brandHeader.x,
            y: layout.brandHeader.y + 21,
            width: layout.brandHeader.width,
            height: 16
        ))

        let dockDictationButton = Self.makeActionButton(
            title: initialChrome.dictationButtonTitle,
            frame: Self.nsRect(layout.dockDictationButton)
        )
        let dockMeetingButton = Self.makeActionButton(
            title: initialChrome.meetingButtonTitle,
            frame: Self.nsRect(layout.dockMeetingButton)
        )

        let headerTitleLabel = Self.makeLabel(frame: NSRect(
            x: 16,
            y: 10,
            width: 180,
            height: 20
        ))
        let headerFeedbackLabel = Self.makeLabel(frame: NSRect(
            x: 196,
            y: 11,
            width: max(40, layout.pinButton.x - layout.topHeader.x - 204),
            height: 18
        ))
        headerFeedbackLabel.alignment = .right
        headerFeedbackLabel.lineBreakMode = .byTruncatingTail
        headerFeedbackLabel.maximumNumberOfLines = 1

        let pinFrame = NSRect(
            x: layout.pinButton.x - layout.topHeader.x,
            y: layout.pinButton.y,
            width: layout.pinButton.width,
            height: layout.pinButton.height
        )
        let closeFrame = NSRect(
            x: layout.closeButton.x - layout.topHeader.x,
            y: layout.closeButton.y,
            width: layout.closeButton.width,
            height: layout.closeButton.height
        )
        let pinButton = Self.makeActionButton(title: initialChrome.pinButtonTitle, frame: pinFrame)
        let closeButton = Self.makeActionButton(title: "×", frame: closeFrame)

        self.panel = panel
        self.rootView = rootView
        self.leftRailView = leftRailView
        self.dividerView = dividerView
        self.topHeaderView = topHeaderView
        self.headerDividerView = headerDividerView
        self.contentHostView = contentHostView
        self.brandTitleLabel = brandTitleLabel
        self.statusBadgeLabel = statusBadgeLabel
        self.dockDictationButton = dockDictationButton
        self.dockMeetingButton = dockMeetingButton
        self.headerTitleLabel = headerTitleLabel
        self.headerFeedbackLabel = headerFeedbackLabel
        self.pinButton = pinButton
        self.closeButton = closeButton

        super.init()

        leftRailView.addSubview(brandTitleLabel)
        leftRailView.addSubview(statusBadgeLabel)

        for (idx, item) in initialChrome.navItems.enumerated() {
            let rect = layout.navItems[idx]
            let btn = Self.makeActionButton(title: item.title, frame: Self.nsRect(rect))
            btn.alignment = .left
            btn.tag = idx
            btn.target = self
            btn.action = #selector(handleNavTap(_:))
            leftRailView.addSubview(btn)
            navButtons[item.tab] = btn
        }

        dockDictationButton.target = self
        dockDictationButton.action = #selector(handleDockDictationTap(_:))
        dockMeetingButton.target = self
        dockMeetingButton.action = #selector(handleDockMeetingTap(_:))
        leftRailView.addSubview(dockDictationButton)
        leftRailView.addSubview(dockMeetingButton)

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
        panel.delegate = self
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(recheckPermissions),
            name: NSWindow.didBecomeKeyNotification,
            object: panel
        )

        if let visible = (NSScreen.main ?? NSScreen.screens.first)?.visibleFrame {
            let x = (visible.midX - layout.width / 2.0).rounded()
            let y = (visible.midY - layout.height / 2.0).rounded()
            panel.setFrameOrigin(NSPoint(x: x, y: y))
        }

        store.onRenderStateChanged = { [weak self] next in
            self?.render(next: next)
        }
        render(next: store.renderState, forceContentRebuild: true)
    }

    deinit {
        NotificationCenter.default.removeObserver(self)
    }

    public func open(tab: SpeakPanelTab? = nil, activateApp: Bool = true) {
        store.open(tab: tab)
        panel.level = store.renderState.chrome.windowLevel
        if activateApp {
            NSApp?.activate(ignoringOtherApps: true)
        }
        panel.makeKeyAndOrderFront(nil)
    }

    public func close() {
        store.setVisible(false)
        panel.orderOut(nil)
    }

    public func toggle(activateApp: Bool = true) {
        let panelVisible = isPanelVisibleOverride?() ?? panel.isVisible
        if panelVisible && (isAppActiveProvider() || store.renderState.chrome.isPinned) {
            close()
        } else {
            open(tab: nil, activateApp: activateApp)
        }
    }

    public func windowWillClose(_ notification: Notification) {
        if store.renderState.chrome.isVisible {
            store.setVisible(false)
        }
    }

    @discardableResult
    public func togglePin() -> NSWindow.Level {
        let nextLevel = store.togglePin()
        panel.level = nextLevel
        return nextLevel
    }

    public func apply(state: SpeakState, activeMeeting: MeetingSession?) {
        store.apply(state: state, activeMeeting: activeMeeting)
    }

    public func apply(skin: any SpeakSkin) {
        store.apply(skin: skin)
    }

    public func apply(
        config: SpeakRuntimeConfig,
        isNativeMinimalOnlyEnforced: Bool,
        isSyncedToOwod: Bool? = nil,
        appliedConfigRev: UInt64? = nil
    ) {
        store.apply(
            config: config,
            isNativeMinimalOnlyEnforced: isNativeMinimalOnlyEnforced,
            isSyncedToOwod: isSyncedToOwod,
            appliedConfigRev: appliedConfigRev
        )
    }

    public func applyConnection(isSyncedToOwod: Bool) {
        store.applyConnection(isSyncedToOwod: isSyncedToOwod)
    }

    public func refreshCameraExtensionStatus() {
        store.refreshLiveStatus()
    }

    // MARK: - Pure Render-State Diffing

    private func render(next: SpeakStudioRenderState, forceContentRebuild: Bool = false) {
        let previous = lastRenderState
        let chrome = next.chrome
        let theme = chrome.theme
        let tokens = theme.tokens
        let isFun = theme.usesPixelAssets
        let cornerRadius: CGFloat = isFun ? 0.0 : 10.0
        let controlRadius: CGFloat = isFun ? 0.0 : 6.0

        if forceContentRebuild || previous?.chrome != chrome {
            panel.level = chrome.windowLevel
            panel.appearance = NSAppearance(named: chrome.isLightAppearance ? .aqua : .darkAqua)

            rootView.layer?.backgroundColor = Self.cgColor(tokens.bg)
            rootView.layer?.cornerRadius = cornerRadius
            rootView.layer?.borderWidth = CGFloat(tokens.borderPx)
            rootView.layer?.borderColor = Self.cgColor(tokens.border)

            leftRailView.layer?.backgroundColor = Self.cgColor(tokens.panel)
            topHeaderView.layer?.backgroundColor = Self.cgColor(tokens.panel)
            contentHostView.layer?.backgroundColor = Self.cgColor(tokens.bg)
            dividerView.layer?.backgroundColor = Self.cgColor(tokens.border)
            headerDividerView.layer?.backgroundColor = Self.cgColor(tokens.border)

            brandTitleLabel.stringValue = chrome.brandTitle
            brandTitleLabel.font = Self.headerFont(size: 14, monospace: isFun)
            brandTitleLabel.textColor = Self.nsColor(tokens.text)

            statusBadgeLabel.stringValue = chrome.statusBadgeText
            statusBadgeLabel.font = Self.bodyFont(size: 11, monospace: isFun, bold: chrome.isStatusBadgeBold)
            statusBadgeLabel.textColor = Self.nsColor(Self.statusBadgeColor(tone: chrome.statusBadgeTone, tokens: tokens))

            for item in chrome.navItems {
                guard let btn = navButtons[item.tab] else { continue }
                btn.title = "  \(item.title)"
                Self.styleButton(
                    btn,
                    fill: item.isActive ? tokens.panel2 : RGBA8Color(r: 0, g: 0, b: 0, a: 0),
                    border: item.isActive ? tokens.borderHi : RGBA8Color(r: 0, g: 0, b: 0, a: 0),
                    borderWidth: item.isActive ? CGFloat(tokens.borderPx) : 0,
                    textColor: item.isActive ? tokens.text : tokens.muted,
                    font: Self.bodyFont(size: 12.5, monospace: isFun, bold: item.isActive),
                    cornerRadius: controlRadius
                )
            }

            dockDictationButton.title = chrome.dictationButtonTitle
            dockDictationButton.isEnabled = chrome.canToggleDictation
            Self.styleButton(
                dockDictationButton,
                fill: chrome.isDictating ? tokens.accent : tokens.panel2,
                border: chrome.isDictating ? tokens.accent : tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: chrome.isDictating ? RGBA8Color(r: 0x0F, g: 0x11, b: 0x17) : tokens.text,
                font: Self.bodyFont(size: 11.5, monospace: isFun, bold: true),
                cornerRadius: controlRadius
            )

            dockMeetingButton.title = chrome.meetingButtonTitle
            dockMeetingButton.isEnabled = chrome.canToggleMeeting
            Self.styleButton(
                dockMeetingButton,
                fill: chrome.isRecordingMeeting ? tokens.err : tokens.panel2,
                border: chrome.isRecordingMeeting ? tokens.err : tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: chrome.isRecordingMeeting ? RGBA8Color(r: 255, g: 255, b: 255) : tokens.text,
                font: Self.bodyFont(size: 11.5, monospace: isFun, bold: true),
                cornerRadius: controlRadius
            )

            headerTitleLabel.stringValue = chrome.headerTitle
            headerTitleLabel.font = Self.headerFont(size: 13.5, monospace: isFun)
            headerTitleLabel.textColor = Self.nsColor(tokens.text)

            headerFeedbackLabel.stringValue = chrome.headerFeedbackText
            switch chrome.headerFeedbackTone {
            case .error:
                headerFeedbackLabel.textColor = Self.nsColor(tokens.err)
            case .ok:
                headerFeedbackLabel.textColor = Self.nsColor(tokens.ok)
            case .none:
                headerFeedbackLabel.textColor = Self.nsColor(tokens.muted)
            }
            headerFeedbackLabel.font = Self.bodyFont(size: 11, monospace: isFun, bold: false)

            pinButton.title = chrome.pinButtonTitle
            Self.styleButton(
                pinButton,
                fill: chrome.isPinned ? tokens.accent : tokens.panel2,
                border: chrome.isPinned ? tokens.accent : tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: chrome.isPinned ? RGBA8Color(r: 0x0F, g: 0x11, b: 0x17) : tokens.text,
                font: Self.bodyFont(size: 11, monospace: isFun, bold: chrome.isPinned),
                cornerRadius: controlRadius
            )
            Self.styleButton(
                closeButton,
                fill: tokens.panel2,
                border: tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: tokens.muted,
                font: Self.bodyFont(size: 13, monospace: isFun, bold: true),
                cornerRadius: controlRadius
            )
        }

        let contentChanged: Bool
        if forceContentRebuild || previous == nil
            || previous?.chrome.selectedTab != chrome.selectedTab
            || previous?.chrome.theme != chrome.theme
        {
            contentChanged = true
        } else if let prev = previous {
            switch chrome.selectedTab {
            case .dictations: contentChanged = prev.dictationsTab != next.dictationsTab
            case .meetings: contentChanged = prev.meetingsTab != next.meetingsTab
            case .snippets: contentChanged = prev.snippetsTab != next.snippetsTab
            case .settings: contentChanged = prev.settingsTab != next.settingsTab
            }
        } else {
            contentChanged = true
        }

        lastRenderState = next

        if contentChanged {
            rebuildContentPane(state: next, tokens: tokens, isFun: isFun, controlRadius: controlRadius)
        }
    }

    private func rebuildContentPane(
        state: SpeakStudioRenderState,
        tokens: SpeakThemeTokens,
        isFun: Bool,
        controlRadius: CGFloat
    ) {
        let settingsOffset = (contentHostView.subviews.first as? NSScrollView)
            .flatMap { $0.identifier?.rawValue == "settings" ? $0.contentView.bounds.origin : nil }
        for subview in contentHostView.subviews {
            subview.removeFromSuperview()
        }
        snippetTriggerField = nil
        snippetExpansionField = nil
        positionControl = nil
        autoPasteToggle = nil
        encryptToggle = nil
        computeControl = nil
        themePopup = nil
        cameraOverlayToggle = nil

        switch state.chrome.selectedTab {
        case .dictations:
            buildRecordsList(
                tabState: state.dictationsTab,
                isMeetingTab: false,
                tokens: tokens,
                isFun: isFun,
                controlRadius: controlRadius
            )
        case .meetings:
            buildRecordsList(
                tabState: state.meetingsTab,
                isMeetingTab: true,
                tokens: tokens,
                isFun: isFun,
                controlRadius: controlRadius
            )
        case .snippets:
            buildSnippetsView(
                tabState: state.snippetsTab,
                tokens: tokens,
                isFun: isFun,
                controlRadius: controlRadius
            )
        case .settings:
            buildSettingsView(
                tabState: state.settingsTab,
                tokens: tokens,
                isFun: isFun,
                controlRadius: controlRadius
            )
            if let scroll = contentHostView.subviews.first as? NSScrollView {
                let initialY = state.settingsTab.scrollToPermissionsOnOpen
                    ? max(0, scroll.documentView?.bounds.height ?? 0) - scroll.bounds.height
                    : 0
                scroll.contentView.scroll(to: settingsOffset ?? NSPoint(x: 0, y: max(0, initialY)))
                scroll.reflectScrolledClipView(scroll.contentView)
            }
        }
    }

    private func buildRecordsList(
        tabState: SpeakStudioRecordsTabState,
        isMeetingTab: Bool,
        tokens: SpeakThemeTokens,
        isFun: Bool,
        controlRadius: CGFloat
    ) {
        let paneW = contentHostView.bounds.width
        let paneH = contentHostView.bounds.height
        var topOffset: CGFloat = 12

        if let bannerText = tabState.recordingBannerText {
            let banner = FlippedStudioView(frame: NSRect(x: 14, y: topOffset, width: paneW - 28, height: 34))
            banner.wantsLayer = true
            banner.layer?.backgroundColor = Self.cgColor(tokens.panel)
            banner.layer?.cornerRadius = controlRadius
            banner.layer?.borderWidth = CGFloat(tokens.borderPx)
            banner.layer?.borderColor = Self.cgColor(tokens.err)

            let dot = NSView(frame: NSRect(x: 12, y: 12, width: 10, height: 10))
            dot.wantsLayer = true
            dot.layer?.backgroundColor = Self.cgColor(tokens.err)
            dot.layer?.cornerRadius = isFun ? 0 : 5
            banner.addSubview(dot)

            let label = Self.makeLabel(frame: NSRect(x: 30, y: 8, width: banner.bounds.width - 44, height: 18))
            label.stringValue = bannerText
            label.font = Self.bodyFont(size: 12.5, monospace: true, bold: true)
            label.textColor = Self.nsColor(tokens.err)
            banner.addSubview(label)

            contentHostView.addSubview(banner)
            topOffset += 44
        }

        if let emptyMessage = tabState.emptyMessage {
            let emptyLabel = Self.makeLabel(frame: NSRect(x: 18, y: topOffset + 20, width: paneW - 36, height: 40))
            emptyLabel.stringValue = emptyMessage
            emptyLabel.font = Self.bodyFont(size: 12.5, monospace: isFun, bold: false)
            emptyLabel.textColor = Self.nsColor(tokens.muted)
            emptyLabel.maximumNumberOfLines = 2
            contentHostView.addSubview(emptyLabel)
            return
        }

        let scroll = NSScrollView(frame: NSRect(x: 0, y: topOffset, width: paneW, height: max(40, paneH - topOffset)))
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.borderType = .noBorder

        let docView = FlippedStudioView(frame: NSRect(x: 0, y: 0, width: paneW, height: 10))
        let rowW = paneW - 28
        var y: CGFloat = 0

        for rowState in tabState.rows {
            let textW = rowW - 134
            let bodyFont = Self.bodyFont(size: 12.5, monospace: isFun, bold: false)
            let rowH: CGFloat
            if rowState.isExpanded {
                let measured = (rowState.displayText as NSString).boundingRect(
                    with: NSSize(width: textW, height: 220),
                    options: [.usesLineFragmentOrigin, .usesFontLeading],
                    attributes: [.font: bodyFont]
                ).height
                rowH = max(CGFloat(SpeakStudioLayout.recordRowHeight), min(240, ceil(measured) + 34))
            } else {
                rowH = CGFloat(SpeakStudioLayout.recordRowHeight)
            }

            let row = FlippedStudioView(frame: NSRect(x: 14, y: y, width: rowW, height: rowH))
            row.wantsLayer = true
            row.layer?.backgroundColor = Self.cgColor(rowState.isExpanded ? tokens.panel2 : tokens.panel)
            row.layer?.cornerRadius = controlRadius
            row.layer?.borderWidth = CGFloat(tokens.borderPx)
            row.layer?.borderColor = Self.cgColor(rowState.isExpanded ? tokens.borderHi : tokens.border)

            let selectBtn = NSButton(frame: NSRect(x: 0, y: 0, width: rowW - 124, height: rowH))
            selectBtn.isBordered = false
            selectBtn.title = ""
            selectBtn.identifier = NSUserInterfaceItemIdentifier(rowState.id)
            selectBtn.target = self
            selectBtn.action = #selector(handleSelectRecordTap(_:))
            row.addSubview(selectBtn)

            let textLabel = Self.makeLabel(frame: NSRect(x: 10, y: 8, width: textW, height: rowH - 28))
            textLabel.stringValue = rowState.displayText
            textLabel.font = bodyFont
            textLabel.textColor = Self.nsColor(tokens.text)
            textLabel.lineBreakMode = rowState.isExpanded ? .byWordWrapping : .byTruncatingTail
            textLabel.maximumNumberOfLines = rowState.isExpanded ? 0 : 1
            row.addSubview(textLabel)

            let metaLabel = Self.makeLabel(frame: NSRect(x: 10, y: rowH - 20, width: textW, height: 15))
            metaLabel.stringValue = rowState.metadataText
            metaLabel.font = Self.bodyFont(size: 10.5, monospace: isFun, bold: false)
            metaLabel.textColor = Self.nsColor(tokens.muted)
            row.addSubview(metaLabel)

            let copyBtn = Self.makeActionButton(title: "Copy", frame: NSRect(x: rowW - 116, y: 14, width: 50, height: 26))
            copyBtn.identifier = NSUserInterfaceItemIdentifier(rowState.id)
            copyBtn.target = self
            copyBtn.action = isMeetingTab ? #selector(handleCopyMeetingTap(_:)) : #selector(handleCopyDictationTap(_:))
            Self.styleButton(
                copyBtn,
                fill: tokens.panel2,
                border: tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: tokens.text,
                font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
                cornerRadius: controlRadius
            )
            row.addSubview(copyBtn)

            let deleteBtn = Self.makeActionButton(title: "Delete", frame: NSRect(x: rowW - 60, y: 14, width: 52, height: 26))
            deleteBtn.identifier = NSUserInterfaceItemIdentifier(rowState.id)
            deleteBtn.target = self
            deleteBtn.action = isMeetingTab ? #selector(handleDeleteMeetingTap(_:)) : #selector(handleDeleteDictationTap(_:))
            Self.styleButton(
                deleteBtn,
                fill: tokens.panel2,
                border: tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: tokens.err,
                font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
                cornerRadius: controlRadius
            )
            row.addSubview(deleteBtn)

            docView.addSubview(row)
            y += rowH + 8
        }

        docView.frame = NSRect(x: 0, y: 0, width: paneW, height: max(scroll.bounds.height, y + 8))
        scroll.documentView = docView
        contentHostView.addSubview(scroll)
    }

    private func buildSnippetsView(
        tabState: SpeakStudioSnippetsTabState,
        tokens: SpeakThemeTokens,
        isFun: Bool,
        controlRadius: CGFloat
    ) {
        let paneW = contentHostView.bounds.width
        let paneH = contentHostView.bounds.height

        let addBar = FlippedStudioView(frame: NSRect(x: 14, y: 12, width: paneW - 28, height: 40))
        addBar.wantsLayer = true
        addBar.layer?.backgroundColor = Self.cgColor(tokens.panel)
        addBar.layer?.cornerRadius = controlRadius
        addBar.layer?.borderWidth = CGFloat(tokens.borderPx)
        addBar.layer?.borderColor = Self.cgColor(tokens.border)

        let triggerField = NSTextField(frame: NSRect(x: 8, y: 8, width: 124, height: 24))
        triggerField.placeholderString = "Trigger"
        triggerField.font = Self.bodyFont(size: 12, monospace: isFun, bold: false)
        triggerField.focusRingType = .none
        triggerField.delegate = self

        let expansionField = NSTextField(frame: NSRect(x: 140, y: 8, width: addBar.bounds.width - 210, height: 24))
        expansionField.placeholderString = "Expansion"
        expansionField.font = Self.bodyFont(size: 12, monospace: isFun, bold: false)
        expansionField.focusRingType = .none
        expansionField.delegate = self

        let addBtn = Self.makeActionButton(
            title: "Add",
            frame: NSRect(x: addBar.bounds.width - 62, y: 7, width: 54, height: 26)
        )
        addBtn.target = self
        addBtn.action = #selector(handleAddSnippetTap(_:))
        Self.styleButton(
            addBtn,
            fill: tokens.accent,
            border: tokens.accent,
            borderWidth: CGFloat(tokens.borderPx),
            textColor: RGBA8Color(r: 0x0F, g: 0x11, b: 0x17),
            font: Self.bodyFont(size: 11.5, monospace: isFun, bold: true),
            cornerRadius: controlRadius
        )

        addBar.addSubview(triggerField)
        addBar.addSubview(expansionField)
        addBar.addSubview(addBtn)
        contentHostView.addSubview(addBar)
        snippetTriggerField = triggerField
        snippetExpansionField = expansionField

        let listTop: CGFloat = 62
        if let emptyMessage = tabState.emptyMessage {
            let emptyLabel = Self.makeLabel(frame: NSRect(x: 18, y: listTop + 16, width: paneW - 36, height: 36))
            emptyLabel.stringValue = emptyMessage
            emptyLabel.font = Self.bodyFont(size: 12.5, monospace: isFun, bold: false)
            emptyLabel.textColor = Self.nsColor(tokens.muted)
            contentHostView.addSubview(emptyLabel)
            return
        }

        let scroll = NSScrollView(frame: NSRect(x: 0, y: listTop, width: paneW, height: max(40, paneH - listTop)))
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.borderType = .noBorder

        let docView = FlippedStudioView(frame: NSRect(x: 0, y: 0, width: paneW, height: 10))
        let rowW = paneW - 28
        let rowH: CGFloat = CGFloat(SpeakStudioLayout.recordRowHeight)
        var y: CGFloat = 0

        for snippet in tabState.rows {
            let row = FlippedStudioView(frame: NSRect(x: 14, y: y, width: rowW, height: rowH))
            row.wantsLayer = true
            row.layer?.backgroundColor = Self.cgColor(tokens.panel)
            row.layer?.cornerRadius = controlRadius
            row.layer?.borderWidth = CGFloat(tokens.borderPx)
            row.layer?.borderColor = Self.cgColor(tokens.border)

            let textW = rowW - 134
            let trigLabel = Self.makeLabel(frame: NSRect(x: 10, y: 8, width: textW, height: 18))
            trigLabel.stringValue = snippet.trigger
            trigLabel.font = Self.bodyFont(size: 12.5, monospace: true, bold: true)
            trigLabel.textColor = Self.nsColor(tokens.accent)
            trigLabel.lineBreakMode = .byTruncatingTail
            row.addSubview(trigLabel)

            let expLabel = Self.makeLabel(frame: NSRect(x: 10, y: 28, width: textW, height: 18))
            expLabel.stringValue = snippet.expansion
            expLabel.font = Self.bodyFont(size: 12, monospace: isFun, bold: false)
            expLabel.textColor = Self.nsColor(tokens.text)
            expLabel.lineBreakMode = .byTruncatingTail
            row.addSubview(expLabel)

            let copyBtn = Self.makeActionButton(title: "Copy", frame: NSRect(x: rowW - 116, y: 14, width: 50, height: 26))
            copyBtn.identifier = NSUserInterfaceItemIdentifier(snippet.id)
            copyBtn.target = self
            copyBtn.action = #selector(handleCopySnippetTap(_:))
            Self.styleButton(
                copyBtn,
                fill: tokens.panel2,
                border: tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: tokens.text,
                font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
                cornerRadius: controlRadius
            )
            row.addSubview(copyBtn)

            let deleteBtn = Self.makeActionButton(title: "Delete", frame: NSRect(x: rowW - 60, y: 14, width: 52, height: 26))
            deleteBtn.identifier = NSUserInterfaceItemIdentifier(snippet.id)
            deleteBtn.target = self
            deleteBtn.action = #selector(handleDeleteSnippetTap(_:))
            Self.styleButton(
                deleteBtn,
                fill: tokens.panel2,
                border: tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: tokens.err,
                font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
                cornerRadius: controlRadius
            )
            row.addSubview(deleteBtn)

            docView.addSubview(row)
            y += rowH + 8
        }

        docView.frame = NSRect(x: 0, y: 0, width: paneW, height: max(scroll.bounds.height, y + 8))
        scroll.documentView = docView
        contentHostView.addSubview(scroll)
    }

    private func buildSettingsView(
        tabState: SpeakStudioSettingsTabState,
        tokens: SpeakThemeTokens,
        isFun: Bool,
        controlRadius: CGFloat
    ) {
        let paneW = contentHostView.bounds.width
        let paneH = contentHostView.bounds.height
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: paneW, height: paneH))
        scroll.identifier = NSUserInterfaceItemIdentifier("settings")
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.borderType = .noBorder

        let docView = FlippedStudioView(frame: NSRect(x: 0, y: 0, width: paneW, height: paneH))
        let rowW = paneW - 28
        var y: CGFloat = 14
        let rowH: CGFloat = 38

        func addRow(title: String, labelWidth: CGFloat = 200, control: NSView) {
            let row = FlippedStudioView(frame: NSRect(x: 14, y: y, width: rowW, height: rowH))
            row.wantsLayer = true
            row.layer?.backgroundColor = Self.cgColor(tokens.panel)
            row.layer?.cornerRadius = controlRadius
            row.layer?.borderWidth = CGFloat(tokens.borderPx)
            row.layer?.borderColor = Self.cgColor(tokens.border)

            let label = Self.makeLabel(frame: NSRect(x: 12, y: 10, width: labelWidth, height: 18))
            label.stringValue = title
            label.font = Self.bodyFont(size: 12.5, monospace: isFun, bold: false)
            label.textColor = Self.nsColor(tokens.text)
            row.addSubview(label)
            row.addSubview(control)
            docView.addSubview(row)
            y += rowH + 8
        }

        let posSeg = NSSegmentedControl(labels: ["Top", "Bottom"], trackingMode: .selectOne, target: self, action: #selector(handlePositionChanged(_:)))
        posSeg.frame = NSRect(x: rowW - 156, y: 7, width: 144, height: 24)
        positionControl = posSeg
        addRow(title: "Pill Position", control: posSeg)

        let autoToggle = NSButton(checkboxWithTitle: "", target: self, action: #selector(handleAutoPasteChanged(_:)))
        autoToggle.frame = NSRect(x: rowW - 34, y: 9, width: 22, height: 20)
        autoPasteToggle = autoToggle
        addRow(title: "Auto-Paste", control: autoToggle)

        let encToggle = NSButton(checkboxWithTitle: "", target: self, action: #selector(handleEncryptChanged(_:)))
        encToggle.frame = NSRect(x: rowW - 34, y: 9, width: 22, height: 20)
        encryptToggle = encToggle
        addRow(title: "Encrypt Vault (.owoe)", control: encToggle)

        let compSeg = NSSegmentedControl(labels: ["Apple ANE", "GPU"], trackingMode: .selectOne, target: self, action: #selector(handleComputeUnitsChanged(_:)))
        compSeg.frame = NSRect(x: rowW - 176, y: 7, width: 164, height: 24)
        computeControl = compSeg
        addRow(title: "Compute Engine", control: compSeg)

        let biomePopup = NSPopUpButton(frame: NSRect(x: rowW - 186, y: 6, width: 174, height: 26), pullsDown: false)
        biomePopup.target = self
        biomePopup.action = #selector(handleDisplayBiomeChanged(_:))
        for option in tabState.availableThemeOptions {
            let item = NSMenuItem(title: option.displayName, action: nil, keyEquivalent: "")
            item.representedObject = option.slug
            biomePopup.menu?.addItem(item)
        }
        themePopup = biomePopup
        addRow(title: "Theme", control: biomePopup)

        let camToggle = NSButton(checkboxWithTitle: "", target: self, action: #selector(handleCameraOverlayChanged(_:)))
        camToggle.frame = NSRect(x: rowW - 34, y: 9, width: 22, height: 20)
        camToggle.setAccessibilityLabel("Camera Overlay")
        cameraOverlayToggle = camToggle
        addRow(title: "Camera Overlay", control: camToggle)

        syncSettingsControls(from: tabState)

        for permRow in tabState.permissionRows {
            let area = FlippedStudioView(frame: NSRect(x: 153, y: 0, width: rowW - 165, height: rowH))
            let width = area.bounds.width
            let label = Self.makeLabel(frame: NSRect(x: 0, y: 10, width: width - (permRow.actionTitle == nil ? 0 : 92), height: 18))
            label.stringValue = permRow.status
            label.alignment = .right
            label.font = Self.bodyFont(size: 11, monospace: isFun, bold: false)
            label.textColor = Self.nsColor(tokens.text)
            area.addSubview(label)
            if let action = permRow.actionTitle {
                let button = Self.makeActionButton(title: action, frame: NSRect(x: width - 84, y: 6, width: 84, height: 26))
                button.identifier = NSUserInterfaceItemIdentifier(permRow.target.rawValue)
                button.setAccessibilityLabel("\(permRow.title) · \(action)")
                button.target = self
                button.action = #selector(handleSetup(_:))
                Self.styleButton(
                    button,
                    fill: tokens.panel2,
                    border: tokens.borderHi,
                    borderWidth: CGFloat(tokens.borderPx),
                    textColor: tokens.text,
                    font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
                    cornerRadius: controlRadius
                )
                area.addSubview(button)
            }
            addRow(title: permRow.title, labelWidth: 138, control: area)
        }

        let vaultRow = FlippedStudioView(frame: NSRect(x: 14, y: y, width: rowW, height: 38))
        vaultRow.wantsLayer = true
        vaultRow.layer?.backgroundColor = Self.cgColor(tokens.panel)
        vaultRow.layer?.cornerRadius = controlRadius
        vaultRow.layer?.borderWidth = CGFloat(tokens.borderPx)
        vaultRow.layer?.borderColor = Self.cgColor(tokens.border)

        let pathLbl = Self.makeLabel(frame: NSRect(x: 12, y: 10, width: rowW - 96, height: 18))
        pathLbl.stringValue = tabState.vaultRow.displayPath
        pathLbl.font = Self.bodyFont(size: 11.5, monospace: true, bold: false)
        pathLbl.textColor = Self.nsColor(tokens.muted)
        pathLbl.lineBreakMode = .byTruncatingMiddle
        vaultRow.addSubview(pathLbl)

        let revealBtn = Self.makeActionButton(title: tabState.vaultRow.actionTitle, frame: NSRect(x: rowW - 72, y: 6, width: 62, height: 26))
        revealBtn.target = self
        revealBtn.action = #selector(handleRevealVaultTap(_:))
        Self.styleButton(
            revealBtn,
            fill: tokens.panel2,
            border: tokens.border,
            borderWidth: CGFloat(tokens.borderPx),
            textColor: tokens.text,
            font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
            cornerRadius: controlRadius
        )
        vaultRow.addSubview(revealBtn)
        docView.addSubview(vaultRow)
        y += 52

        docView.frame = NSRect(x: 0, y: 0, width: paneW, height: max(scroll.bounds.height, y))
        scroll.documentView = docView
        contentHostView.addSubview(scroll)
    }

    private func syncSettingsControls(from tabState: SpeakStudioSettingsTabState) {
        positionControl?.selectedSegment = (tabState.panelPosition == .top) ? 0 : 1
        autoPasteToggle?.state = tabState.autoPaste ? .on : .off
        encryptToggle?.state = tabState.encrypt ? .on : .off
        computeControl?.selectedSegment = (tabState.computeMode == .cpuAndGPU) ? 1 : 0
        if let popup = themePopup,
           let idx = popup.itemArray.firstIndex(where: { ($0.representedObject as? String) == tabState.activeThemeSlug })
        {
            popup.selectItem(at: idx)
        }
        cameraOverlayToggle?.state = tabState.cameraOverlay ? .on : .off
    }

    // MARK: - Actions

    @objc private func handleNavTap(_ sender: NSButton) {
        let order = SpeakStudioLayout.navigationOrder
        guard sender.tag >= 0, sender.tag < order.count else { return }
        store.selectTab(order[sender.tag])
    }

    @objc private func handleDockDictationTap(_ sender: Any?) {
        store.toggleDictation()
    }

    @objc private func handleDockMeetingTap(_ sender: Any?) {
        store.toggleMeeting()
    }

    @objc private func handlePinTap(_ sender: Any?) {
        _ = togglePin()
    }

    @objc private func handleCloseTap(_ sender: Any?) {
        close()
    }

    @objc private func handleSelectRecordTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        store.toggleRecordSelection(id: id)
    }

    @objc private func handleCopyDictationTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        _ = store.copyDictation(id: id)
    }

    @objc private func handleDeleteDictationTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        store.submitDeleteDictation(id: id)
    }

    @objc private func handleCopyMeetingTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        _ = store.copyMeeting(id: id)
    }

    @objc private func handleDeleteMeetingTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        store.submitDeleteMeeting(id: id)
    }

    @objc private func handleAddSnippetTap(_ sender: Any?) {
        let trigger = snippetTriggerField?.stringValue ?? ""
        let expansion = snippetExpansionField?.stringValue ?? ""
        Task {
            guard await store.addSnippet(trigger: trigger, expansion: expansion) != nil,
                  snippetTriggerField?.stringValue == trigger,
                  snippetExpansionField?.stringValue == expansion else { return }
            snippetTriggerField?.stringValue = ""
            snippetExpansionField?.stringValue = ""
        }
    }

    @objc private func handleCopySnippetTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        _ = store.copySnippet(id: id)
    }

    @objc private func handleDeleteSnippetTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        store.submitDeleteSnippet(id: id)
    }

    @objc private func handlePositionChanged(_ sender: NSSegmentedControl) {
        let requested = (sender.selectedSegment == 0) ? "top" : "bottom"
        // Keep AppKit control displaying authoritative LKG until Control plane confirms.
        syncSettingsControls(from: store.renderState.settingsTab)
        store.submitSettingUpdate(key: "speak.position", value: .string(requested))
    }

    @objc private func handleAutoPasteChanged(_ sender: NSButton) {
        let requested = (sender.state == .on)
        syncSettingsControls(from: store.renderState.settingsTab)
        store.submitSettingUpdate(key: "speak.auto_paste", value: .bool(requested))
    }

    @objc private func handleEncryptChanged(_ sender: NSButton) {
        let requested = (sender.state == .on)
        syncSettingsControls(from: store.renderState.settingsTab)
        store.submitSettingUpdate(key: "speak.encrypt", value: .bool(requested))
    }

    @objc private func handleComputeUnitsChanged(_ sender: NSSegmentedControl) {
        let raw = (sender.selectedSegment == 1)
            ? CoreMLANEASREngine.ComputeMode.cpuAndGPU.rawValue
            : CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue
        syncSettingsControls(from: store.renderState.settingsTab)
        store.submitSettingUpdate(key: "speak.compute_units", value: .string(raw))
    }

    @objc private func handleDisplayBiomeChanged(_ sender: NSPopUpButton) {
        guard let slug = sender.selectedItem?.representedObject as? String else { return }
        let option = store.renderState.settingsTab.availableThemeOptions.first { $0.slug == slug }
        guard option?.isSelectable ?? true else { return }
        syncSettingsControls(from: store.renderState.settingsTab)
        store.submitDisplayBiomeUpdate(slug)
    }

    @objc private func handleCameraOverlayChanged(_ sender: NSButton) {
        let enabled = sender.state == .on
        syncSettingsControls(from: store.renderState.settingsTab)
        store.submitSetOverlay(enabled)
    }

    @objc private func recheckPermissions() {
        if store.renderState.chrome.selectedTab == .settings {
            store.refreshLiveStatus()
        }
    }

    @objc private func handleSetup(_ sender: NSButton) {
        guard let raw = sender.identifier?.rawValue, let target = SpeakSetupTarget(rawValue: raw) else { return }
        store.submitRequestSetup(target)
    }

    @objc private func handleRevealVaultTap(_ sender: Any?) {
        store.revealVault()
    }

    public func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
        if commandSelector == #selector(NSResponder.insertNewline(_:)), control === snippetExpansionField {
            handleAddSnippetTap(nil)
            return true
        }
        return false
    }

    // MARK: - Formatting & Styling Helpers

    private static func statusBadgeColor(tone: SpeakStudioStatusTone, tokens: SpeakThemeTokens) -> RGBA8Color {
        switch tone {
        case .meeting, .error: return tokens.err
        case .listening: return tokens.accent
        case .idle, .transcribing, .done: return tokens.muted
        }
    }

    private static func nsRect(_ rect: LayoutRect) -> NSRect {
        NSRect(x: rect.x, y: rect.y, width: rect.width, height: rect.height)
    }

    private static func nsColor(_ c: RGBA8Color) -> NSColor {
        NSColor(
            srgbRed: CGFloat(c.r) / 255.0,
            green: CGFloat(c.g) / 255.0,
            blue: CGFloat(c.b) / 255.0,
            alpha: CGFloat(c.a) / 255.0
        )
    }

    private static func cgColor(_ c: RGBA8Color) -> CGColor {
        nsColor(c).cgColor
    }

    private static func makeLabel(frame: NSRect) -> NSTextField {
        let lbl = NSTextField(labelWithString: "")
        lbl.frame = frame
        lbl.isBezeled = false
        lbl.drawsBackground = false
        lbl.isEditable = false
        lbl.isSelectable = false
        return lbl
    }

    private static func makeActionButton(title: String, frame: NSRect) -> NSButton {
        let btn = NSButton(frame: frame)
        btn.title = title
        btn.isBordered = false
        btn.wantsLayer = true
        return btn
    }

    private static func styleButton(
        _ btn: NSButton,
        fill: RGBA8Color,
        border: RGBA8Color,
        borderWidth: CGFloat,
        textColor: RGBA8Color,
        font: NSFont,
        cornerRadius: CGFloat
    ) {
        btn.wantsLayer = true
        btn.layer?.backgroundColor = cgColor(fill)
        btn.layer?.borderColor = cgColor(border)
        btn.layer?.borderWidth = borderWidth
        btn.layer?.cornerRadius = cornerRadius
        let style = NSMutableParagraphStyle()
        style.alignment = btn.alignment
        btn.attributedTitle = NSAttributedString(
            string: btn.title,
            attributes: [
                .font: font,
                .foregroundColor: nsColor(textColor),
                .paragraphStyle: style,
            ]
        )
    }

    private static func headerFont(size: CGFloat, monospace: Bool) -> NSFont {
        bodyFont(size: size, monospace: monospace, bold: true)
    }

    private static func bodyFont(size: CGFloat, monospace: Bool, bold: Bool) -> NSFont {
        if monospace {
            if let proto = NSFont(name: bold ? "0xProto-Bold" : "0xProto-Regular", size: size) {
                return proto
            }
            return NSFont.monospacedSystemFont(ofSize: size, weight: bold ? .bold : .regular)
        }
        return NSFont.systemFont(ofSize: size, weight: bold ? .semibold : .regular)
    }
}

/// Defers `SpeakStudioWindowController` (and `NSPanel`/AppKit layer) allocation until the first `open` or `toggle`.
/// Factories read live state/skin/config on instantiation, so updates before instantiation are no-ops.
@MainActor
public final class LazySpeakStudioWindowHost {
    private var factory: (@MainActor () -> SpeakStudioWindowController)?
    private var controller: SpeakStudioWindowController?

    public init(factory: (@MainActor () -> SpeakStudioWindowController)? = nil) {
        self.factory = factory
    }

    public var isInstantiated: Bool {
        controller != nil
    }

    public var isVisible: Bool {
        controller?.isVisible ?? false
    }

    public var currentController: SpeakStudioWindowController? {
        controller
    }

    public func setFactory(_ factory: @escaping @MainActor () -> SpeakStudioWindowController) {
        self.factory = factory
    }

    public func open(tab: SpeakPanelTab? = nil, activateApp: Bool = true) {
        guard let controller = getOrCreateController() else { return }
        controller.open(tab: tab, activateApp: activateApp)
    }

    public func toggle(activateApp: Bool = true) {
        guard let controller = getOrCreateController() else { return }
        controller.toggle(activateApp: activateApp)
    }

    public func close() {
        controller?.close()
    }

    public func apply(state: SpeakState, activeMeeting: MeetingSession?) {
        controller?.apply(state: state, activeMeeting: activeMeeting)
    }

    public func apply(skin: any SpeakSkin) {
        controller?.apply(skin: skin)
    }

    public func apply(
        config: SpeakRuntimeConfig,
        isNativeMinimalOnlyEnforced: Bool,
        isSyncedToOwod: Bool? = nil,
        appliedConfigRev: UInt64? = nil
    ) {
        controller?.apply(
            config: config,
            isNativeMinimalOnlyEnforced: isNativeMinimalOnlyEnforced,
            isSyncedToOwod: isSyncedToOwod,
            appliedConfigRev: appliedConfigRev
        )
    }

    public func applyConnection(isSyncedToOwod: Bool) {
        controller?.applyConnection(isSyncedToOwod: isSyncedToOwod)
    }

    public func refreshCameraExtensionStatus() {
        controller?.refreshCameraExtensionStatus()
    }

    public func reset() {
        controller?.close()
        controller = nil
        factory = nil
    }

    private func getOrCreateController() -> SpeakStudioWindowController? {
        if let controller {
            return controller
        }
        guard let factory else { return nil }
        let created = factory()
        controller = created
        return created
    }
}
